//! What became of a mail another app sent, and whether an account can send (comms-mail-out, I-4): one
//! `comms.mail_settled` event for each final state an outgoing mail reaches, carrying no address and no subject; an
//! account's `sender` answer; and what an app's create may carry (purpose, files, an invitation).

use super::*;
use ferrum_kernel::capability::Invocation;

/// The `comms.mail_settled` events of one communication, oldest first.
async fn events(t: &T, comm: Uuid) -> Vec<Value> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let rows: Vec<Value> =
        sqlx::query_scalar("select payload from outbox where tenant_id = $1 and topic = 'comms.mail_settled' and record_id = $2 order by created_at")
            .bind(t.tenant)
            .bind(comm)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    rows
}

pub(super) async fn mail_out(t: &T, users: &HashMap<String, Ctx>, smtp: &Smtp) {
    let (k, mgr, alice) = (&t.k, &users["mgr"], &users["alice"]);
    smtp.set_mode(Mode::Accept);
    let queue = |to: &'static str, subject: &'static str, purpose: &'static str| async move {
        let made = k
            .insert(
                alice,
                "Communication",
                obj(json!({"channel": "Email", "direction": "Sent", "recipients": to, "subject": subject, "content": "<p>x</p>", "purpose": purpose})),
            )
            .await
            .unwrap();
        uid(&Value::Object(made))
    };

    // a_sent_mail_settles_once
    let before = smtp.count();
    let sent = queue("settle@globex.test", "Settle once", "Transactional").await;
    t.drain().await;
    assert_eq!(smtp.count(), before + 1);
    let doc = t.comm(sent).await;
    assert_eq!(doc["status"], json!("Sent"), "{doc:?}");
    let told = events(t, sent).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!((told[0]["status"].clone(), told[0]["message_id"].clone()), (json!("Sent"), doc["message_id"].clone()));
    // the_event_carries_no_address_or_subject: its keys are exactly the six
    let mut keys: Vec<&str> = told[0].as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["communication", "error", "message_id", "reference_entity", "reference_id", "status"], "{told:?}");
    assert!(!told[0].to_string().contains("settle@globex.test") && !told[0].to_string().contains("Settle once"), "{told:?}");
    // The send job runs again for it (made due by hand): the mail goes again, and nothing is told twice.
    t.exec("update e_communication set status = 'Queued', next_attempt_at = now() - interval '1 minute' where tenant_id = $1 and id = $2", Some(sent)).await;
    t.maintenance(&FakeImap::default()).await;
    assert_eq!(smtp.count(), before + 2, "the second run sent it again");
    assert_eq!(events(t, sent).await.len(), 1, "but the state was settled once");

    // a_given_up_mail_settles_failed_with_its_error
    smtp.set_mode(Mode::Permanent);
    let bounced = queue("nobody@globex.test", "Bounces", "Transactional").await;
    t.drain().await;
    smtp.set_mode(Mode::Accept);
    let told = events(t, bounced).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["status"], json!("Failed"));
    assert!(told[0]["error"].as_str().is_some_and(|e| !e.is_empty()), "{told:?}");

    // a_withheld_mail_settles_withheld
    k.record_consent(mgr, "stopped@globex.test", ferrum_kernel::retention::Purpose::Marketing, false, "Unsubscribed").await.expect("withdrawn");
    let held = queue("stopped@globex.test", "Offer", "Marketing").await;
    t.drain().await;
    assert_eq!(t.comm(held).await["status"], json!("Withheld"));
    let told = events(t, held).await;
    assert_eq!((told.len(), told[0]["status"].clone()), (1, json!("Withheld")), "{told:?}");

    // recorded_mail_settles_nothing: mail a person's mailbox only records is already Sent when it is made
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    let recorded = uid(&Value::Object(
        k.insert(&sys, "Communication", obj(json!({"channel": "Email", "direction": "Sent", "status": "Sent", "recipients": "rec@globex.test", "subject": "Recorded", "content": "<p>x</p>"})))
            .await
            .unwrap(),
    ));
    t.drain().await;
    assert!(events(t, recorded).await.is_empty());

    // sender_says_why_an_account_cannot_send
    let ask = |who: &Ctx, account: Uuid| {
        let who = who.clone();
        async move { k.invoke(&who, Invocation::new("comms.email_account.sender", json!({"id": account}))).await }
    };
    let off = uid(&Value::Object(
        k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Quiet", "email_address": "quiet@acme.test", "enable_outgoing": false}))).await.unwrap(),
    ));
    let said = ask(mgr, off).await.expect("a manager asks").result;
    assert_eq!((said["can_send"].clone(), said["address"].clone()), (json!(false), json!("quiet@acme.test")), "{said}");
    assert!(said["why_not"].as_str().is_some_and(|w| w.contains("does not send")), "{said}");
    assert!(said["domain_verified"].is_boolean());
    let on = uid(&Value::Object(
        k.insert(
            mgr,
            "EmailAccount",
            obj(json!({"account_name": "Loud", "email_address": "loud@acme.test", "enable_outgoing": true, "smtp_host": "127.0.0.1", "smtp_port": 2525, "smtp_security": "None"})),
        )
        .await
        .unwrap(),
    ));
    let said = ask(mgr, on).await.unwrap().result;
    assert_eq!((said["can_send"].clone(), said["why_not"].clone()), (json!(true), Value::Null), "{said}");
    refused(ask(alice, on).await, "forbidden");

    // an_apps_create_takes_purpose_attachments_and_ics (a system context through the gate is what a call_tx reaches the create as)
    let file = uid(&k.store_file(alice, None, "plan.txt", "text/plain", b"the plan").await.unwrap());
    let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:x@y\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let values = |extra: Value| {
        let mut v = json!({"channel": "Email", "direction": "Sent", "recipients": "app@globex.test", "subject": "From an app", "content": "<p>x</p>",
                           "purpose": "Marketing", "attachments": [{"id": file}]});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let by_app = k
        .invoke(&sys, Invocation::new("comms.communication.create", json!({"values": values(json!({"ics": ics}))})).key("mail-out-app".to_string()))
        .await
        .expect("an app's create");
    let stored = k.get(&sys, "Communication", uid(&by_app.result), false).await.unwrap();
    assert_eq!(stored["purpose"], json!("Marketing"));
    assert_eq!(stored["attachments"].as_array().map(Vec::len), Some(1), "{stored:?}");
    assert_eq!(stored["ics"], json!(ics), "an app's invitation is kept");
    let by_person = k
        .invoke(alice, Invocation::new("comms.communication.create", json!({"values": values(json!({"ics": ics}))})).key("mail-out-person".to_string()))
        .await
        .expect("a person's create");
    assert!(k.get(&sys, "Communication", uid(&by_person.result), false).await.unwrap()["ics"].is_null(), "a person's invitation text is not taken");
}
