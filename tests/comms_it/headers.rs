//! Headers another app or an agent gives a mail through `comms.communication.create` (comms-headers): an allow-list,
//! one line each, a one-click unsubscribe that is a real address, and nothing the platform's own message path sets.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn make(k: &Kernel, who: &Ctx, headers: Value, key: &str) -> Result<Receipt, Error> {
    let values = json!({"recipients": "pat@customer.test", "subject": format!("Offer {key}"), "content": "<p>Our offer</p>", "headers": headers});
    k.invoke(who, Invocation::new("comms.communication.create", json!({"values": values})).key(key.to_string())).await
}

pub(super) async fn mail_headers(t: &T, users: &HashMap<String, Ctx>, smtp: &Smtp) {
    let (k, alice, bob, dave) = (&t.k, &users["alice"], &users["bob"], &users["dave"]);

    // the_pair_arrives_on_the_sent_message (names in any case, kept as given)
    let pair = json!({"list-unsubscribe": "<https://shop.example.com/u/abc>, <mailto:unsubscribe@shop.example.com?subject=stop>", "List-Unsubscribe-Post": "List-Unsubscribe=One-Click", "LIST-ID": "offers.shop.example.com"});
    let sent = make(k, alice, pair, "hdr-1").await.expect("alice's mail with an unsubscribe is queued");
    let id = uid(&sent.result);
    t.drain().await;
    assert_eq!(t.comm(id).await["status"], json!("Sent"));
    let raw = smtp.mails().iter().rev().find(|m| m.data.contains("Subject: Offer hdr-1")).expect("the mail arrived").data.clone();
    assert_eq!(header(&raw, "List-Unsubscribe").as_deref(), Some("<https://shop.example.com/u/abc>, <mailto:unsubscribe@shop.example.com?subject=stop>"));
    assert_eq!(header(&raw, "List-Unsubscribe-Post").as_deref(), Some("List-Unsubscribe=One-Click"));
    assert_eq!(header(&raw, "List-Id").as_deref(), Some("offers.shop.example.com"));
    // stored with the communication, shown in its detail to whoever may read it, not in the list
    let detail = t.ok(alice, "GET", &format!("/communications/{id}"), &[], Value::Null).await;
    assert_eq!(detail["headers"]["List-Unsubscribe-Post"], json!("List-Unsubscribe=One-Click"), "{detail}");
    refused(t.call(Some(bob), "GET", &format!("/communications/{id}"), &[], Value::Null).await, "not found");
    // they do not change afterwards
    refused(k.update(alice, "Communication", id, obj(json!({"headers": {"List-Id": "other"}})), None).await, "invalid");

    // Reply-To, In-Reply-To and References are the fields that carry them: one header on the message, the same checks
    let threaded = make(k, alice, json!({"Reply-To": "Help <help@acme.test>", "In-Reply-To": "<order-88@customer.test>", "References": "<start-88@customer.test> <order-88@customer.test>"}), "hdr-2").await.unwrap();
    let stored = k.get(alice, "Communication", uid(&threaded.result), true).await.unwrap();
    assert_eq!((stored["reply_to_address"].clone(), stored["in_reply_to"].clone()), (json!("Help <help@acme.test>"), json!("order-88@customer.test")));
    assert_eq!(stored["mail_references"], json!("start-88@customer.test order-88@customer.test"));
    assert!(stored["headers"].is_null(), "moved into the fields, not kept twice: {stored:?}");
    t.drain().await;
    let raw = smtp.mails().iter().rev().find(|m| m.data.contains("Subject: Offer hdr-2")).unwrap().data.clone();
    assert_eq!(raw.matches("\r\nReply-To:").count(), 1, "one Reply-To");
    assert_eq!(header(&raw, "In-Reply-To").as_deref(), Some("<order-88@customer.test>"));
    let clash = json!({"recipients": "pat@customer.test", "subject": "Clash", "content": "x", "reply_to_address": "a@acme.test", "headers": {"Reply-To": "b@acme.test"}});
    refused(k.invoke(alice, Invocation::new("comms.communication.create", json!({"values": clash})).key("hdr-clash".to_string())).await, "invalid");

    // an_injected_newline_is_refused, in a value and in a name
    for (i, bad) in [
        json!({"List-Id": "offers.example.com\r\nBcc: spy@evil.test"}),
        json!({"List-Id": "offers.example.com\nX-Y: z"}),
        json!({"List-Unsubscribe": "<https://x.example.com/u>\r\nBcc: spy@evil.test"}),
        json!({"Precedence": "bulk\u{0}"}),
        json!({"List-Id\r\nBcc: spy@evil.test": "x"}),
    ]
    .into_iter()
    .enumerate()
    {
        refused(make(k, alice, bad, &format!("nl-{i}")).await, "invalid");
    }
    // an_unlisted_name_is_refused_naming_it, in any case, and the platform's own can never be given
    for name in [
        "From",
        "To",
        "Cc",
        "Bcc",
        "Date",
        "Message-ID",
        "DKIM-Signature",
        "Return-Path",
        "Subject",
        "Content-Type",
        "Received",
        "Feedback-ID",
        "X-Custom",
        "from",
    ] {
        let r = make(k, alice, json!({ name: "x@acme.test" }), &format!("name-{name}")).await;
        match r {
            Err(Error::Validation(f)) => assert!(f.iter().any(|e| e.message.contains(&format!("'{name}'"))), "{name}: {f:?}"),
            other => panic!("{name} was not refused by name: {other:?}"),
        }
    }
    // an_over_long_value_is_refused: 998 bytes pass, 999 do not
    assert!(make(k, alice, json!({"List-Id": "a".repeat(998)}), "long-ok").await.is_ok());
    refused(make(k, alice, json!({"List-Id": "a".repeat(999)}), "long-bad").await, "invalid");
    refused(make(k, alice, json!({"List-Id": ""}), "empty").await, "invalid");
    refused(make(k, alice, json!({"List-Id": 5}), "number").await, "invalid");
    refused(make(k, alice, json!("List-Id: x"), "not-object").await, "invalid");
    refused(make(k, alice, json!({"list-id": "a", "List-Id": "b"}), "twice").await, "invalid");
    // a List-Unsubscribe is a real address: <https://…> with a host name, or <mailto:…>
    for (i, bad) in [
        "http://shop.example.com/u",
        "<http://shop.example.com/u>",
        "<https://10.0.0.1/u>",
        "<https://localhost/u>",
        "<https://u:p@shop.example.com/u>",
        "<https://shop.example.com:8443/u>",
        "<javascript:alert(1)>",
        "<mailto:not an address>",
        "<https://shop.example.com/u>,",
        "<https://shop.example.com/u> junk",
        "",
        "<https://a.example.com/>, <https://b.example.com/>, <https://c.example.com/>, <https://d.example.com/>, <https://e.example.com/>",
    ]
    .into_iter()
    .enumerate()
    {
        refused(make(k, alice, json!({"List-Unsubscribe": bad}), &format!("lu-{i}")).await, "invalid");
    }
    refused(
        make(k, alice, json!({"List-Unsubscribe": "<mailto:u@shop.example.com>", "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"}), "post-mailto").await,
        "invalid",
    );
    refused(make(k, alice, json!({"List-Unsubscribe-Post": "List-Unsubscribe=One-Click"}), "post-alone").await, "invalid");
    refused(make(k, alice, json!({"List-Unsubscribe": "<https://shop.example.com/u>", "List-Unsubscribe-Post": "yes"}), "post-bad").await, "invalid");
    // only those who may create a communication
    refused(make(k, dave, json!({"List-Id": "x"}), "no-role").await, "forbidden");
}

/// Importance and a read receipt (comms-12): the builder sets the headers, the receipt names the sender's own address.
pub(super) async fn mail_importance(t: &T, users: &HashMap<String, Ctx>, smtp: &Smtp) {
    let (k, alice) = (&t.k, &users["alice"]);
    let create = |extra: Value, key: &'static str| async move {
        let mut values = json!({"recipients": "pat@customer.test", "subject": format!("Priority {key}"), "content": "<p>Hello</p>"});
        values.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        k.invoke(alice, Invocation::new("comms.communication.create", json!({"values": values})).key(key.to_string())).await
    };
    let arrived = |key: &str| {
        let subject = format!("Subject: Priority {key}");
        smtp.mails().iter().rev().find(|m| m.data.contains(&subject)).unwrap_or_else(|| panic!("{key} arrived")).data.clone()
    };

    // a_record_mail_marked_high_goes_out_with_importance_and_priority, an_agent_sets_both_through_the_create_capability
    create(json!({"importance": "High", "request_receipt": true}), "pri-high").await.unwrap();
    // a_low_one_and_one_asking_nothing
    create(json!({"importance": "Low"}), "pri-low").await.unwrap();
    create(json!({"importance": "Normal"}), "pri-normal").await.unwrap();
    create(json!({}), "pri-none").await.unwrap();
    create(json!({"request_receipt": true}), "pri-receipt").await.unwrap();
    t.drain().await;
    let high = arrived("pri-high");
    assert_eq!((header(&high, "Importance").as_deref(), header(&high, "X-Priority").as_deref()), (Some("high"), Some("1")));
    assert_eq!(header(&high, "Disposition-Notification-To").as_deref(), Some("<sales@acme.test>"), "the receipt names the sender's own address");
    let low = arrived("pri-low");
    assert_eq!(
        (header(&low, "Importance").as_deref(), header(&low, "X-Priority").as_deref(), header(&low, "Disposition-Notification-To")),
        (Some("low"), Some("5"), None)
    );
    // mail_without_either_is_unchanged
    for key in ["pri-normal", "pri-none"] {
        let raw = arrived(key);
        assert!(["Importance", "X-Priority", "Disposition-Notification-To"].iter().all(|h| header(&raw, h).is_none()), "{key}: neither header");
    }
    let receipt = arrived("pri-receipt");
    assert_eq!((header(&receipt, "Importance"), header(&receipt, "Disposition-Notification-To").as_deref()), (None, Some("<sales@acme.test>")));
    // a choice outside the list is refused
    refused(create(json!({"importance": "Urgent"}), "pri-bad").await, "invalid");
}

/// Another app's call through `Kernel::call_tx` runs the create as the system (the gate, on the person's behalf): the same
/// checks apply (comms-headers-fix). A system context through the gate is exactly what such a call reaches the create as.
pub(super) async fn mail_headers_as_the_system(t: &T) {
    let k = &t.k;
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    let make = |headers: Value, key: &'static str| {
        let sys = sys.clone();
        async move {
            let values = json!({"recipients": "pat@customer.test", "subject": format!("System {key}"), "content": "<p>x</p>", "headers": headers});
            k.invoke(&sys, Invocation::new("comms.communication.create", json!({"values": values})).key(key.to_string())).await
        }
    };
    for (i, bad) in [
        json!({"List-Id": "offers.example.com\r\nBcc: spy@evil.test"}),
        json!({"List-Id": "a\nb"}),
        json!({"From": "ceo@acme.test"}),
        json!({"Bcc": "spy@evil.test"}),
        json!({"Message-ID": "<x@evil.test>"}),
        json!({"X-Custom": "x"}),
        json!({"List-Unsubscribe": "<http://shop.example.com/u>"}),
    ]
    .into_iter()
    .enumerate()
    {
        let key: &'static str = Box::leak(format!("sys-{i}").into_boxed_str());
        refused(make(bad, key).await, "invalid");
    }
    let ok = make(json!({"list-unsubscribe": "<https://shop.example.com/u/1>", "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"}), "sys-ok")
        .await
        .expect("the platform's own pair passes the same checks");
    let stored = k.get(&sys, "Communication", uid(&ok.result), true).await.unwrap();
    assert_eq!(stored["headers"]["List-Unsubscribe"], json!("<https://shop.example.com/u/1>"));
}
