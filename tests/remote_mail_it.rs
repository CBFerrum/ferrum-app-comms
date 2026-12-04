//! A person's own mailbox read and sent through their sign-in (S2-C4), against the stand-in provider of Google's shape
//! (tests/outside): mail with known contacts kept, theirs alone, one Communication whatever path a message came by, sent
//! with its headers by the connection, never taken by an app's route, and a lapsed sign-in stopping the reads.

mod outside;

use outside::*;

fn raw(id: &str, from: &str, to: &str, subject: &str) -> String {
    format!("From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMessage-ID: <{id}@mail.example>\r\nDate: Thu, 3 Dec 2026 10:00:00 +0000\r\n\r\nHello.\r\n")
}

/// Ann's mailbox by sign-in, `known_only` as given.
async fn mailbox(w: &World, known_only: bool) -> Uuid {
    let values = json!({"account_name": format!("Ann's Gmail {known_only}"), "email_address": format!("ann{known_only}@gmail.example"),
                        "transport": "Connection", "connection": "comms_google", "known_only": known_only, "enable_outgoing": true});
    uid(&w.k.insert(&w.ann, "EmailAccount", obj(values)).await.expect("Ann connects her own mailbox"))
}

async fn contact(w: &World, email: &str) {
    w.k.insert(&w.ws.admin, "Contact", obj(json!({"first_name": "Known", "emails": [{"email": email}]}))).await.expect("a contact");
}

async fn round(w: &World) {
    w.exec("update e_email_account set last_polled_at = null where tenant_id = $1 and $2::uuid is not null", Uuid::nil()).await;
    ferrum_app_comms::maintenance(&w.k, w.ws.tenant).await.ok();
}

async fn stored(w: &World, id: &str) -> i64 {
    let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
    let n = sqlx::query_scalar("select count(*) from e_communication where tenant_id = $1 and message_id = $2")
        .bind(w.ws.tenant)
        .bind(format!("{id}@mail.example"))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    n
}

#[test]
fn known_only_keeps_mail_with_contacts() {
    run(async {
        let w = World::new("mail-known").await;
        contact(&w, "client@customer.example").await;
        {
            let mut st = w.provider.state.lock().unwrap();
            st.mail.push(("m1".into(), raw("known-1", "client@customer.example", "ann@gmail.example", "Order")));
            st.mail.push(("m2".into(), raw("stranger-1", "news@bulk.example", "ann@gmail.example", "Sale")));
        }
        mailbox(&w, true).await;
        round(&w).await;
        assert_eq!(stored(&w, "known-1").await, 1, "mail with a contact is kept");
        assert_eq!(stored(&w, "stranger-1").await, 0, "mail with nobody known is not");
    });
}

#[test]
fn a_connected_mailbox_is_its_owners_alone() {
    run(async {
        let w = World::new("mail-own").await;
        let bob = w.ws.user("bob@mail-own.test", &["Comms User"]).await;
        w.provider.state.lock().unwrap().mail.push(("m1".into(), raw("own-1", "client@customer.example", "ann@gmail.example", "Mine")));
        let account = mailbox(&w, false).await;
        round(&w).await;
        // guard: the if_owner rule: Bob sees neither her mailbox nor its mail
        refused(w.k.get(&bob, "EmailAccount", account, false).await, "not found", "");
        let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let comm: Uuid = sqlx::query_scalar("select id from e_communication where tenant_id = $1 and message_id = 'own-1@mail.example'")
            .bind(w.ws.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(w.k.get(&w.ann, "Communication", comm, false).await.is_ok(), "Ann reads her mail");
        refused(w.k.get(&bob, "Communication", comm, false).await, "not found", "");
        // Bob cannot make a mailbox read by someone else's sign-in either: Ann's is the only one there, so he is refused
        // until he signs in himself; then his is his own.
        refused(
            w.k.insert(&bob, "EmailAccount", obj(json!({"account_name": "Bob's", "email_address": "bob@gmail.example", "connection": "comms_google"}))).await,
            "invalid",
            "sign in to that provider yourself first",
        );
        w.sign_in(&bob).await;
        let his = uid(&w
            .k
            .insert(&bob, "EmailAccount", obj(json!({"account_name": "Bob's", "email_address": "bob@gmail.example", "connection": "comms_google"})))
            .await
            .unwrap());
        let owner: String = w.scalar("select owner from e_email_account where tenant_id = $1 and id = $2", his).await;
        assert_eq!(owner, "bob@mail-own.test");
    });
}

#[test]
fn mail_by_sync_and_by_imap_is_one_communication() {
    run(async {
        let w = World::new("mail-once").await;
        let text = raw("both-1", "client@customer.example", "ann@gmail.example", "Twice");
        // The same message came first by another path (IMAP stores it by its Message-ID, as here).
        let sys = Ctx::system(w.ws.tenant, w.k.registry.schema(w.ws.tenant).await.unwrap());
        let first = json!({"channel": "Email", "direction": "Received", "status": "Received", "subject": "Twice", "message_id": "both-1@mail.example",
                           "sender": "client@customer.example", "recipients": "ann@gmail.example"});
        w.k.insert(&sys, "Communication", obj(first)).await.expect("by the first path");
        w.provider.state.lock().unwrap().mail.push(("m1".into(), text));
        mailbox(&w, false).await;
        round(&w).await;
        assert_eq!(stored(&w, "both-1").await, 1, "guard: the Message-ID dedupe makes it one Communication");
    });
}

#[test]
fn sent_mail_goes_by_the_connection_with_its_headers() {
    run(async {
        let w = World::new("mail-send").await;
        let account = mailbox(&w, false).await;
        let values = json!({"recipients": "client@customer.example", "subject": "By my sign-in", "content": "<p>Hi</p>", "email_account": account,
                            "in_reply_to": "<order-1@customer.example>", "mail_references": "<order-1@customer.example>"});
        let made =
            w.k.invoke(&w.ann, Invocation::new("comms.communication.create", json!({"values": values})).key("send-1".to_string())).await.expect("queued");
        w.ws.drain().await;
        run_jobs(&w.k).await;
        let sent = w.provider.state.lock().unwrap().sent.clone();
        let (status, error): (String, Option<String>) = {
            let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
            let r = sqlx::query_as("select status, error from e_communication where tenant_id = $1 and id = $2")
                .bind(w.ws.tenant)
                .bind(uid(&made.result))
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            r
        };
        let calls = w.provider.state.lock().unwrap().calls.clone();
        assert_eq!(sent.len(), 1, "sent once, by the provider (the mail is {status}: {error:?}; the provider was asked {calls:?})");
        assert!(sent[0].contains("Subject: By my sign-in") && sent[0].contains("In-Reply-To: <order-1@customer.example>"), "{}", sent[0]);
        let status: String = w.scalar("select status from e_communication where tenant_id = $1 and id = $2", uid(&made.result)).await;
        assert_eq!(status, "Sent", "{error:?}");
    });
}

#[test]
fn routes_do_not_take_personal_mail() {
    run(async {
        // A route makes another app's records (Comms' own are never a route's): ERP's customers here.
        let w = World::with("mail-routes", &["comms", "booker", "erp"]).await;
        // A route takes mail to this address (as an app's would); a person's own mailbox is not the route's to take.
        mailbox(&w, false).await;
        let sys = Ctx::system(w.ws.tenant, w.k.registry.schema(w.ws.tenant).await.unwrap());
        let route =
            json!({"channel": "Email", "address": "annfalse@gmail.example", "target_entity": "Customer", "operation": "create", "keep_in_mailbox": false});
        w.k.insert(&sys, "InboundRoute", obj(route)).await.expect("a route on the mailbox's address");
        w.provider.state.lock().unwrap().mail.push(("m1".into(), raw("route-1", "client@customer.example", "annfalse@gmail.example", "Personal")));
        round(&w).await;
        let hidden: bool = {
            let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
            let v = sqlx::query_scalar(
                "select coalesce(hidden_from_inbox, false) from e_communication where tenant_id = $1 and message_id = 'route-1@mail.example'",
            )
            .bind(w.ws.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            v
        };
        assert!(!hidden, "kept in her mail, taken by no app");
        let tasks: i64 = w.scalar("select count(*) from e_calendar_task where tenant_id = $1 and $2::uuid is not null", Uuid::nil()).await;
        assert_eq!(tasks, 0, "the route made nothing of it");
    });
}

#[test]
fn a_lapsed_sign_in_stops_polling_and_says_so() {
    run(async {
        let w = World::new("mail-lapsed").await;
        let account = mailbox(&w, false).await;
        let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("update conn_token set status = 'needs_reconnecting' where tenant_id = $1 and user_id = $2")
            .bind(w.ws.tenant)
            .bind(w.ann.user)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.provider.state.lock().unwrap().mail.push(("m1".into(), raw("late-1", "client@customer.example", "ann@gmail.example", "Late")));
        let reads = w.provider.count("GET", "/gmail/");
        round(&w).await;
        assert_eq!(w.provider.count("GET", "/gmail/"), reads, "nothing is read");
        let said: String = w.scalar("select last_poll_error from e_email_account where tenant_id = $1 and id = $2", account).await;
        assert!(said.contains("reconnect"), "{said}");
    });
}

/// A member connects their own mailbox only through a provider description an administrator switched on, and its
/// servers are the description's: one of their own (a host, a port, a login) is refused even with their sign-in named.
#[test]
fn a_member_never_gives_a_mailbox_servers_of_their_own() {
    run(async {
        let w = World::new("mail-servers").await;
        let ask = |extra: Value| {
            let mut v = json!({"account_name": "Ann's", "email_address": "ann@gmail.example", "connection": "comms_google"});
            for (k, x) in extra.as_object().cloned().unwrap_or_default() {
                v[k] = x;
            }
            w.k.insert(&w.ann, "EmailAccount", obj(v))
        };
        let words = "takes its servers from the provider's description";
        refused(ask(json!({"smtp_host": "smtp.mine.example"})).await, "invalid", words);
        refused(ask(json!({"imap_host": "imap.mine.example", "imap_username": "ann"})).await, "invalid", words);
        refused(ask(json!({"smtp_port": 2525})).await, "invalid", words);
        refused(ask(json!({"smtp_password": "hunter2"})).await, "invalid", words);
        // The description switched off: nobody connects through it.
        let kit = kit().await;
        let input: ferrum_kernel::connections::ConnectionInput = serde_json::from_value(json!({
            "name": "comms_google", "label": "Google Calendar and Gmail", "description": w.provider.description("google.json"),
            "secrets": {"client_secret": "cs-test"}, "enabled": false,
        }))
        .unwrap();
        kit.k.save_connection_def(&w.ws.admin, Some(w.connection), &input).await.unwrap();
        refused(ask(json!({})).await, "invalid", "does not carry a mailbox for Comms");
        let none: i64 = w.scalar("select count(*) from e_email_account where tenant_id = $1 and $2::uuid is not null", Uuid::nil()).await;
        assert_eq!(none, 0, "no mailbox was made");
    });
}
