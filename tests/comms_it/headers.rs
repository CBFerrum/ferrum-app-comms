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
    for name in ["From", "To", "Cc", "Bcc", "Date", "Message-ID", "DKIM-Signature", "Return-Path", "Subject", "Content-Type", "Received", "Feedback-ID", "X-Custom", "from"] {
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
    for (i, bad) in ["http://shop.example.com/u", "<http://shop.example.com/u>", "<https://10.0.0.1/u>", "<https://localhost/u>", "<https://u:p@shop.example.com/u>", "<https://shop.example.com:8443/u>", "<javascript:alert(1)>", "<mailto:not an address>", "<https://shop.example.com/u>,", "<https://shop.example.com/u> junk", "", "<https://a.example.com/>, <https://b.example.com/>, <https://c.example.com/>, <https://d.example.com/>, <https://e.example.com/>"]
        .into_iter()
        .enumerate()
    {
        refused(make(k, alice, json!({"List-Unsubscribe": bad}), &format!("lu-{i}")).await, "invalid");
    }
    refused(make(k, alice, json!({"List-Unsubscribe": "<mailto:u@shop.example.com>", "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"}), "post-mailto").await, "invalid");
    refused(make(k, alice, json!({"List-Unsubscribe-Post": "List-Unsubscribe=One-Click"}), "post-alone").await, "invalid");
    refused(make(k, alice, json!({"List-Unsubscribe": "<https://shop.example.com/u>", "List-Unsubscribe-Post": "yes"}), "post-bad").await, "invalid");
    // only those who may create a communication
    refused(make(k, dave, json!({"List-Id": "x"}), "no-role").await, "forbidden");
}
