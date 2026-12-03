//! Spam for mail that arrives through an email account, and reporting it (comms-13): the workspace's one list of blocked
//! senders keeps mail as spam here too, an account may trust its provider's mark, nothing is dropped, and a person
//! reports or un-reports a message as an operation.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn op(k: &Kernel, who: &Ctx, cap: &str, id: Uuid, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(format!("comms.communication.{cap}"), json!({"id": id, "params": {}})).key(key.to_string())).await
}

pub(super) async fn account_spam(t: &T, users: &HashMap<String, Ctx>) {
    let (k, tenant) = (&t.k, t.tenant);
    let (mgr, bob, dave) = (&users["mgr"], &users["bob"], &users["dave"]);
    let desk = |name: &'static str, address: &'static str, trust: bool| async move {
        let account = uid(&Value::Object(
            k.insert(
                mgr,
                "EmailAccount",
                obj(json!({"account_name": name, "email_address": address, "enable_outgoing": false, "trust_spam_mark": trust,
                           "append_to": "Customer", "append_to_mapping": {"customer_name": "sender_name", "email": "sender"}})),
            )
            .await
            .unwrap(),
        ));
        let token = k.run_action(mgr, "EmailAccount", account, "rotate_inbound_token", json!({})).await.unwrap()["token"].as_str().unwrap().to_string();
        (account, token)
    };
    let (trusting, trusting_token) = desk("Spam desk", "spamdesk@acme.test", true).await;
    let (_plain, plain_token) = desk("Plain desk", "plaindesk@acme.test", false).await;
    let post = |token: &str, from: &str, id: &str, extra: &str| {
        let raw = format!("From: \"Some One\" <{from}>\r\nTo: desk@acme.test\r\nSubject: {id}\r\nMessage-ID: <{id}@s.test>\r\n{extra}\r\n\r\nHello.\r\n");
        let path = format!("/inbound/{token}");
        async move { serde_json::from_slice::<Value>(&t.raw(t.request(None, "POST", &path, &[], raw.into_bytes(), "message/rfc822")).await.unwrap().body).unwrap() }
    };
    let customers = |email: &'static str| async move {
        t.scalar::<i64>(&format!("select count(*) from e_customer where tenant_id = $1 and $2::uuid is null and email = '{email}'"), None).await
    };
    let block =
        |sender: &'static str, kind: &'static str| async move { t.ok(mgr, "POST", "/domain/senders", &[], json!({"sender": sender, "kind": kind})).await };

    // mail_from_a_blocked_sender_is_kept_as_spam_and_makes_no_record
    block("junk.test", "block").await;
    let fine = post(&trusting_token, "fan@fine.test", "spam-fine", "").await;
    assert_eq!(
        (t.comm(uid(&fine)).await["spam"].clone(), customers("fan@fine.test").await),
        (json!(false), 1),
        "mail from anyone else makes its record, as before"
    );
    let bad = post(&plain_token, "someone@junk.test", "spam-bad", "").await;
    assert_eq!(bad["status"], json!("created"), "{bad}");
    let bad_id = uid(&bad);
    let stored = t.comm(bad_id).await;
    assert_eq!((stored["spam"].clone(), stored["direction"].clone()), (json!(true), json!("Received")), "kept, not dropped: {stored:?}");
    assert_eq!(customers("someone@junk.test").await, 0, "no record was made of it");
    assert_eq!(post(&plain_token, "someone@junk.test", "spam-bad", "").await["status"], json!("duplicate"), "the message-id still decides duplicates");

    // an_allowed_sender_is_never_spam_even_with_the_providers_mark
    block("friend@junk.test", "allow").await;
    let friend = post(&trusting_token, "friend@junk.test", "spam-friend", "X-Spam-Flag: YES\r\n").await;
    assert_eq!(t.comm(uid(&friend)).await["spam"], json!(false), "the address decides before its domain, and before the mark");

    // the_providers_mark_counts_only_where_the_account_trusts_it
    let marked = post(&trusting_token, "new@other.test", "spam-marked", "X-Spam-Flag: YES\r\n").await;
    assert_eq!(t.comm(uid(&marked)).await["spam"], json!(true));
    assert_eq!(customers("new@other.test").await, 0, "a trusted mark makes no record");
    let status = post(&trusting_token, "newer@other.test", "spam-status", "X-Spam-Status: Yes, score=9.1\r\n").await;
    assert_eq!(t.comm(uid(&status)).await["spam"], json!(true), "the other header counts too");
    let unmarked = post(&trusting_token, "no@other.test", "spam-no", "X-Spam-Status: No, score=0.1\r\n").await;
    assert_eq!(t.comm(uid(&unmarked)).await["spam"], json!(false));
    let ignored = post(&plain_token, "ignored@other.test", "spam-ignored", "X-Spam-Flag: YES\r\n").await;
    assert_eq!(
        (t.comm(uid(&ignored)).await["spam"].clone(), customers("ignored@other.test").await),
        (json!(false), 1),
        "an account that does not trust the mark ignores it"
    );

    // a_message_filed_by_a_person_is_never_judged
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let cust: Uuid = t.scalar("select id from e_customer where tenant_id = $1 and $2::uuid is null order by created_at limit 1", None).await;
    let filed = ferrum_app_comms::inbound::file(
        k,
        &sys,
        b"From: someone@junk.test\r\nTo: x@acme.test\r\nSubject: filed\r\nMessage-ID: <spam-filed@s.test>\r\n\r\nChosen by a person.\r\n",
        ("Customer", cust),
    )
    .await
    .unwrap();
    let ferrum_app_comms::inbound::Ingested::Created(filed) = filed else { panic!("a new message") };
    assert_eq!(t.comm(filed).await["spam"], json!(false), "a person chose it");

    // spam_is_left_out_of_lists_and_shown_when_asked
    let account = trusting.to_string();
    let listed = |extra: &'static [(&'static str, &'static str)]| {
        let mut q: Vec<(&str, &str)> = vec![("email_account", account.as_str())];
        q.extend_from_slice(extra);
        async move { t.ok(mgr, "GET", "/communications", &q, Value::Null).await["communications"].as_array().unwrap().iter().map(uid).collect::<Vec<_>>() }
    };
    let (all, only) = (listed(&[]).await, listed(&[("spam", "1")]).await);
    assert!(!all.contains(&uid(&marked)) && all.contains(&uid(&unmarked)), "left out by default: {all:?}");
    assert!(only.contains(&uid(&marked)) && !only.contains(&uid(&unmarked)), "and shown with spam=1: {only:?}");

    // reporting_and_unreporting_are_operations
    let reported = op(k, mgr, "report_spam", uid(&unmarked), "spam-r1").await.expect("a manager reports it");
    assert_eq!((reported.result["spam"].clone(), reported.result["sender"].clone()), (json!(true), json!("no@other.test")), "{:?}", reported.result);
    assert_eq!(t.comm(uid(&unmarked)).await["spam"], json!(true));
    assert!(op(k, mgr, "report_spam", uid(&unmarked), "spam-r1").await.unwrap().repeated);
    assert!(op(k, mgr, "report_spam", uid(&unmarked), "spam-r2").await.is_err(), "already spam: nothing to report");
    let back = op(k, mgr, "not_spam", uid(&unmarked), "spam-n1").await.expect("and takes it back");
    assert_eq!(back.result["spam"], json!(false));
    assert!(back.result["note"].as_str().is_some_and(|n| n.contains("were not given")), "{:?}", back.result);
    assert!(op(k, mgr, "not_spam", uid(&unmarked), "spam-n2").await.is_err(), "not spam already");

    // only_those_who_may_write_the_message_report_it
    refused(op(k, bob, "report_spam", uid(&unmarked), "spam-bob").await, "not found");
    refused(op(k, dave, "report_spam", uid(&unmarked), "spam-dave").await, "forbidden");
    assert_eq!(t.comm(uid(&unmarked)).await["spam"], json!(false));
}
