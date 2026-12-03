//! Inbound routes (S2-C2): a message becomes another app's record through that app's own operation. The target of the
//! action routes is a small package of the test's own (`routetest`: a note with a `take` action that keeps what it was
//! given); records of `create` routes are ERP's customers. Texts arrive as the platform stores them (rows of the message
//! log and the event that announces them).

use super::*;
use ferrum_app_comms::routes;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{DocHook, HookCtx};

const PACKAGE: &str = r#"package: routetest
version: 0.1.0
label: Route Test
description: A target for inbound routes, only in tests.
depends: [core]
roles:
  - name: Route Tester
    description: Takes messages through a route.
    permissions:
      - {entity: RouteNote, read: true, write: true, create: true}
"#;

const NOTE: &str = r#"- name: RouteNote
  label: Route Note
  kind: master
  agent: {money: false, decides: false, sends: false}
  module: setup
  title_field: subject
  fields:
    - {name: subject, type: data, max_length: 1000, in_list: true}
    - {name: sender, type: data, max_length: 320}
    - {name: words, type: text}
    - {name: taken, type: int, default: 0}
    - {name: given, type: text}
  actions:
    - name: take
      label: Take a Message
      permission: write
      hidden: true
      params:
        - {name: from, label: From, type: data, required: true}
        - {name: text, label: Text, type: text, required: true}
        - {name: subject, label: Subject, type: data}
        - {name: token, label: Token, type: data}
        - {name: recipient, label: Recipient, type: data}
        - {name: communication, label: Message, type: data}
        - {name: reference_entity, label: Threaded on, type: data}
        - {name: reference_id, label: Record, type: data}
        - {name: channel, label: Channel, type: data}
      contract:
        agent: {money: false, destructive: false, decides: false}
        effect: transactional_action
        returns: {type: object, properties: {entity: {type: string}, id: {type: string}}}
        completion: The message is kept on the note
"#;

/// The test target's package, for the catalog.
pub(super) fn package() -> Vec<ferrum_meta::Package> {
    ferrum_meta::catalog::load_embedded(&[("routetest", "package.yaml", PACKAGE), ("routetest", "entities/note.yaml", NOTE)]).expect("the test package")
}

/// What `take` does: a write of its own first (which stands only when it succeeds), then it keeps what it was given.
pub(super) struct NoteHook;

#[async_trait]
impl DocHook for NoteHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name != "take" {
            return Ok(None);
        }
        let sys = Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
        hc.kernel.insert_tx(&sys, hc.tx, "RouteNote", obj(json!({"subject": "side note"}))).await?;
        if params["text"].as_str().is_some_and(|t| t.contains("REFUSE")) {
            return Err(Error::invalid("the fixture refuses this one"));
        }
        let given: Map<String, Value> = params.as_object().unwrap().iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
        let id = doc["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let taken = doc["taken"].as_i64().unwrap_or(0) + 1;
        let patch = obj(json!({"taken": taken, "sender": params["from"], "words": params["text"], "given": Value::Object(given).to_string()}));
        hc.kernel.set_values_tx(&sys, hc.tx, "RouteNote", id, patch).await?;
        Ok(Some(json!({"entity": "RouteNote", "id": id})))
    }
}

async fn route(k: &Kernel, who: &Ctx, values: Value) -> Result<Doc, Error> {
    k.insert(who, "InboundRoute", obj(values)).await
}

pub(super) async fn inbound_routes(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    let (k, tenant) = (&t.k, t.tenant);
    let (mgr, alice) = (&users["mgr"], &users["alice"]);
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let person = |email: &'static str, roles: &'static [&'static str]| async move {
        let id =
            k.create_user(admin, email, "Route Person", Some(PASSWORD), &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(), false).await.expect("user");
        k.load_ctx(tenant, id, None, "it".into()).await.unwrap()
    };
    let rita = person("rita@acme.test", &["Comms Manager", "Comms User", "Route Tester", "Sales User"]).await;
    let desk =
        k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Routes desk", "email_address": "desk@acme.test", "enable_outgoing": false}))).await.unwrap();
    let token =
        k.run_action(mgr, "EmailAccount", uid(&Value::Object(desk)), "rotate_inbound_token", json!({})).await.unwrap()["token"].as_str().unwrap().to_string();
    let post = |raw: String| {
        let token = token.clone();
        async move {
            let r = t.raw(t.request(None, "POST", &format!("/inbound/{token}"), &[], raw.into_bytes(), "message/rfc822")).await.unwrap();
            serde_json::from_slice::<Value>(&r.body).unwrap()
        }
    };
    let mail = |to: &str, id: &str, from: &str, extra: &str, body: &str| {
        format!("From: {from}\r\nTo: {to}\r\nSubject: S {id}\r\nMessage-ID: <{id}@cust.test>\r\n{extra}\r\n{body}\r\n")
    };
    let customers = |email: &'static str| async move {
        t.scalar::<i64>(&format!("select count(*) from e_customer where tenant_id = $1 and email = '{email}' and ($2::uuid is null or true)"), None).await
    };
    let note = |subject: &'static str| {
        let rita = rita.clone();
        async move { uid(&Value::Object(k.insert(&rita, "RouteNote", obj(json!({"subject": subject}))).await.unwrap())) }
    };
    let side_notes =
        || t.scalar::<i64>("select count(*) from e_route_note where tenant_id = $1 and subject = 'side note' and ($2::uuid is null or true)", None);
    let by_hand = |address: &str, entity: &str, op: &str, record: Option<Uuid>| {
        json!({"channel": "Email", "address": address, "target_entity": entity, "operation": op, "record": record.map(|r| r.to_string()),
               "mapping": if op == "create" { json!({"customer_name": "sender_name", "email": "sender"}) } else { Value::Null }})
    };

    // mail_to_a_route_makes_a_record_through_the_targets_create
    let made = route(k, &rita, by_hand("intake@acme.test", "Customer", "create", None)).await.expect("a manager makes a route");
    assert_eq!((made["run_as"].clone(), made["managed"].clone()), (json!(rita.user.to_string()), json!(false)), "it runs as whoever saved it");
    let first = post(mail("Intake <intake@acme.test>", "r1", "\"Nia New\" <nia@cust.test>", "", "hello")).await;
    assert_eq!(first["status"], json!("created"), "{first}");
    assert_eq!(customers("nia@cust.test").await, 1, "the target's own create made it");
    let c = t.comm(uid(&first)).await;
    assert_eq!(
        (c["routed_to"].clone(), c["reference_entity"].clone(), c["hidden_from_inbox"].clone(), c["route_error"].clone()),
        (json!("Customer"), json!("Customer"), json!(false), Value::Null),
        "{c:?}"
    );
    // the_same_mail_twice_makes_one_record
    assert_eq!(post(mail("intake@acme.test", "r1", "nia@cust.test", "", "hello")).await["status"], json!("duplicate"));
    let (one, two) =
        tokio::join!(post(mail("intake@acme.test", "r2", "twin@cust.test", "", "hello")), post(mail("intake@acme.test", "r2", "twin@cust.test", "", "hello")));
    let mut statuses = [one["status"].as_str().unwrap().to_string(), two["status"].as_str().unwrap().to_string()];
    statuses.sort();
    assert_eq!(statuses, ["created", "duplicate"]);
    assert_eq!(customers("twin@cust.test").await, 1, "one record");

    // an_action_route_gets_only_its_declared_params, and a_route_that_makes_records_takes_only_new_unautomatic_mail
    let n1 = note("Help address").await;
    route(k, &rita, by_hand("help@acme.test", "RouteNote", "take", Some(n1))).await.expect("an action route");
    let got = post(mail("Help <help+k3j9@acme.test>", "a1", "cu@cust.test", "Cc: boss@cust.test\r\nX-Spam: no\r\n", "It is smoking")).await;
    let taken = k.get(&rita, "RouteNote", n1, false).await.unwrap();
    assert_eq!(
        (taken["taken"].clone(), taken["sender"].clone(), taken["words"].clone()),
        (json!(1), json!("cu@cust.test"), json!("It is smoking")),
        "{taken:?}"
    );
    let given: Value = serde_json::from_str(taken["given"].as_str().unwrap()).unwrap();
    let names: Vec<&str> = given.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(!names.contains(&"cc") && !names.contains(&"to") && !names.contains(&"headers"), "only what the action declares: {names:?}");
    assert_eq!(
        (given["token"].clone(), given["recipient"].clone(), given["communication"].clone()),
        (json!("k3j9"), json!("help+k3j9@acme.test"), json!(uid(&got).to_string()))
    );
    let c = t.comm(uid(&got)).await;
    assert_eq!(
        (c["reference_entity"].clone(), c["reference_id"].clone(), c["routed_to"].clone()),
        (json!("RouteNote"), json!(n1.to_string()), json!("Route Note"))
    );
    // an_action_route_is_told_the_record_mail_threaded_it_on
    let n2 = note("Threaded on").await;
    k.insert(
        &sys,
        "Communication",
        obj(json!({"channel": "Email", "direction": "Sent", "status": "Sent", "message_id": "seed@acme.test", "thread_key": "seed@acme.test", "subject": "seed", "recipients": "cu@cust.test",
                   "content": "<p>x</p>", "reference_entity": "RouteNote", "reference_id": n2.to_string()})),
    )
    .await
    .unwrap();
    post(mail("help@acme.test", "a2", "cu@cust.test", "In-Reply-To: <seed@acme.test>\r\nReferences: <seed@acme.test>\r\n", "again")).await;
    let again = k.get(&rita, "RouteNote", n1, false).await.unwrap();
    let given: Value = serde_json::from_str(again["given"].as_str().unwrap()).unwrap();
    assert_eq!(
        (again["taken"].clone(), given["reference_entity"].clone(), given["reference_id"].clone()),
        (json!(2), json!("RouteNote"), json!(n2.to_string())),
        "{again:?}"
    );

    // a_failing_target_leaves_the_mail_stored_with_its_error
    let writes = side_notes().await;
    let failing = t.comm(uid(&post(mail("help@acme.test", "a3", "cu@cust.test", "", "REFUSE this")).await)).await;
    assert_eq!(
        (failing["status"].clone(), failing["direction"].clone(), failing["routed_to"].clone(), failing["hidden_from_inbox"].clone()),
        (json!("Received"), json!("Received"), Value::Null, json!(false))
    );
    assert!(failing["route_error"].as_str().is_some_and(|e| e.contains("the fixture refuses this one")), "{}", failing["route_error"]);
    assert_eq!(side_notes().await, writes, "its write was undone");
    let after = post(mail("help@acme.test", "a4", "cu@cust.test", "", "fine again")).await;
    assert_eq!(t.comm(uid(&after)).await["route_error"], Value::Null, "the next message is taken as before");

    // overlapping_routes_are_refused, and the address must be one of the workspace's
    refused(route(k, &rita, by_hand("intake@acme.test", "Customer", "create", None)).await, "conflict");
    refused(route(k, &rita, by_hand("int*@acme.test", "Customer", "create", None)).await, "conflict");
    refused(route(k, &rita, by_hand("help@elsewhere.test", "Customer", "create", None)).await, "invalid");
    refused(route(k, &rita, by_hand("a+b@acme.test", "Customer", "create", None)).await, "invalid");
    refused(route(k, &rita, by_hand("x@acme.test", "Nothing", "create", None)).await, "invalid");
    refused(route(k, &rita, by_hand("x@acme.test", "ChatChannel", "create", None)).await, "invalid");
    refused(route(k, &rita, by_hand("x@acme.test", "RouteNote", "nothing", Some(n1))).await, "invalid");
    // a_route_on_a_persons_mailbox_is_refused
    k.insert(&sys, "HostedMailbox", obj(json!({"email": "ann2@acme.test", "user_id": alice.user.to_string(), "account_id": "a2", "status": "Active"})))
        .await
        .unwrap();
    refused(route(k, &rita, by_hand("ann2@acme.test", "Customer", "create", None)).await, "conflict");
    refused(route(k, &rita, by_hand("an*@acme.test", "Customer", "create", None)).await, "conflict");

    // a_route_runs_with_its_savers_rights_now
    refused(route(k, alice, by_hand("mine@acme.test", "Customer", "create", None)).await, "forbidden");
    refused(route(k, mgr, by_hand("mine@acme.test", "RouteNote", "take", Some(n1))).await, "forbidden");
    let ted = person("ted@acme.test", &["Comms Manager", "Comms User", "Route Tester"]).await;
    route(k, &ted, by_hand("teds@acme.test", "RouteNote", "take", Some(n1))).await.expect("ted may");
    k.set_user_roles(admin, ted.user, &["Comms User".to_string()]).await.unwrap();
    let c = t.comm(uid(&post(mail("teds@acme.test", "t1", "cu@cust.test", "", "hi")).await)).await;
    assert_eq!(c["routed_to"], Value::Null, "{c:?}");
    assert!(c["route_error"].as_str().is_some(), "ted no longer has the right: {c:?}");

    // a_managed_route_is_refused_to_people
    let managed = route(k, &sys, by_hand("apps@acme.test", "RouteNote", "take", Some(n1))).await.expect("an app's route");
    assert_eq!((managed["managed"].clone(), managed["run_as"].clone()), (json!(true), Value::Null));
    refused(k.update(&rita, "InboundRoute", uid(&Value::Object(managed.clone())), obj(json!({"enabled": false})), None).await, "forbidden");
    refused(k.delete(&rita, "InboundRoute", uid(&Value::Object(managed)), None).await, "forbidden");

    // verified_only_ignores_unverified_senders
    route(
        k,
        &rita,
        json!({"channel": "Email", "address": "proof@acme.test", "target_entity": "Customer", "operation": "create", "verified_only": true,
                           "mapping": {"customer_name": "sender_name", "email": "sender"}}),
    )
    .await
    .unwrap();
    let plain = t.comm(uid(&post(mail("proof@acme.test", "v1", "unproven@cust.test", "", "hi")).await)).await;
    assert!(plain["route_error"].as_str().is_some_and(|e| e.contains("not verified")), "{plain:?}");
    assert_eq!(customers("unproven@cust.test").await, 0);
    let proven = "Authentication-Results: mx.acme.test; dkim=pass header.d=cust.test; dmarc=pass header.from=cust.test\r\n";
    post(mail("proof@acme.test", "v2", "proven@cust.test", proven, "hi")).await;
    assert_eq!(customers("proven@cust.test").await, 1);

    // twenty_an_hour_from_one_sender
    let n3 = note("Flood").await;
    route(k, &rita, by_hand("flood@acme.test", "RouteNote", "take", Some(n3))).await.unwrap();
    for i in 0..20 {
        let c = t.comm(uid(&post(mail("flood@acme.test", &format!("f{i}"), "loud@cust.test", "", "x")).await)).await;
        assert_eq!(c["route_error"], Value::Null, "{i}");
    }
    let over = t.comm(uid(&post(mail("flood@acme.test", "f20", "loud@cust.test", "", "x")).await)).await;
    assert!(over["route_error"].as_str().is_some_and(|e| e.contains("too many")), "{over:?}");
    assert_eq!(k.get(&rita, "RouteNote", n3, false).await.unwrap()["taken"], json!(20));

    // routes_filter_by_target_record_and_managed
    let listed = k
        .invoke(&rita, Invocation::new("comms.inbound_route.list", json!({"filters": [["record", "=", n3.to_string()]]})))
        .await
        .expect("a filter on the record");
    assert_eq!(listed.result.to_string().matches("flood@acme.test").count(), 1, "{:?}", listed.result);
    let apps = k.invoke(&rita, Invocation::new("comms.inbound_route.list", json!({"filters": [["managed", "=", true]]}))).await.expect("a filter on managed");
    assert!(apps.result.to_string().contains("apps@acme.test") && !apps.result.to_string().contains("flood@acme.test"), "{:?}", apps.result);

    // append_to_is_adopted_as_a_route_once
    k.insert(
        mgr,
        "EmailAccount",
        obj(json!({"account_name": "Old form", "email_address": "oldform@acme.test", "enable_outgoing": false, "append_to": "Customer", "append_to_mapping": {"customer_name": "sender_name", "email": "sender"}})),
    )
    .await
    .unwrap();
    assert_eq!(routes::adopt(k, tenant).await.unwrap(), 1);
    assert_eq!(routes::adopt(k, tenant).await.unwrap(), 0, "nothing left to adopt");
    assert_eq!(
        t.scalar::<i64>(
            "select count(*) from e_inbound_route where tenant_id = $1 and address = 'oldform@acme.test' and managed and ($2::uuid is null or true)",
            None
        )
        .await,
        1
    );
    assert_eq!(
        t.scalar::<i64>("select count(*) from e_email_account where tenant_id = $1 and append_to is not null and ($2::uuid is null or true)", None).await,
        0
    );
    post(mail("oldform@acme.test", "o1", "oldie@cust.test", "", "hi")).await;
    assert_eq!(customers("oldie@cust.test").await, 1, "the adopted route does what the account did");

    // ───────────── texts ─────────────
    let reply = |number: &'static str, words: &'static str, filed: Option<(&'static str, Uuid)>, sent_by: Option<Uuid>| async move {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        if let (Some((entity, record)), Some(user)) = (filed, sent_by) {
            sqlx::query("insert into message_send (tenant_id, id, template, channel, recipient, entity, record_id, state, direction, sent_by) values ($1, $2, 'x', 'text', $3, $4, $5, 'sent', 'out', $6)")
                    .bind(tenant)
                    .bind(Uuid::now_v7())
                    .bind(number)
                    .bind(entity)
                    .bind(record)
                    .bind(user)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
        }
        let send = Uuid::now_v7();
        sqlx::query("insert into message_send (tenant_id, id, template, channel, recipient, entity, record_id, state, direction, content) values ($1, $2, 'x', 'text', $3, $4, $5, 'delivered', 'in', $6)")
                .bind(tenant)
                .bind(send)
                .bind(number)
                .bind(filed.map(|f| f.0))
                .bind(filed.map(|f| f.1))
                .bind(json!({"text": words}))
                .execute(&mut *tx)
                .await
                .unwrap();
        let event = json!({"send": send, "channel": "text", "thread": null, "sent_by": sent_by, "simulated": false});
        ferrum_kernel::outbox::enqueue(&mut tx, tenant, ferrum_kernel::messages::RECEIVED_TOPIC, filed.map(|f| f.0), filed.map(|f| f.1), event).await.unwrap();
        tx.commit().await.unwrap();
        t.drain().await;
        send
    };
    let filed_on = |send: Uuid| async move {
        let row: (Option<String>, Option<Uuid>) = {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let r = sqlx::query_as("select entity, record_id from message_send where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(send)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            r
        };
        row
    };
    // an_unthreaded_text_becomes_a_record_through_the_text_route
    let text_route = route(
        k,
        &rita,
        json!({"channel": "Text", "target_entity": "Customer", "operation": "create", "mapping": {"customer_name": "sender", "email": "=texter@cust.test"}}),
    )
    .await
    .expect("the text route");
    let send = reply("+447700900123", "Hello from a phone", None, None).await;
    let (entity, record) = filed_on(send).await;
    assert_eq!(entity.as_deref(), Some("Customer"), "filed on the record the route made");
    assert!(record.is_some());
    assert_eq!(customers("texter@cust.test").await, 1);
    // an_unthreaded_text_is_filed_on_the_one_contact_with_that_number
    k.update(&rita, "InboundRoute", uid(&Value::Object(text_route)), obj(json!({"enabled": false})), None).await.unwrap();
    let contact = uid(&Value::Object(k.insert(&sys, "Contact", obj(json!({"first_name": "Tex", "phones": [{"phone": "+44 7700 911 555"}]}))).await.unwrap()));
    let send = reply("+447700911555", "It is Tex", None, None).await;
    assert_eq!(filed_on(send).await, (Some("Contact".to_string()), Some(contact)));
    // nobody to give it to: the managers hear of it
    let before = t.notifications(mgr, "Text from %").await;
    reply("+447700000001", "Who is this", None, None).await;
    assert_eq!(t.notifications(mgr, "Text from %").await, before + 1);
    // a_threaded_reply_tells_who_sent_the_last_message
    let n4 = note("Texted").await;
    reply("+447700922777", "Yes please", Some(("RouteNote", n4)), Some(alice.user)).await;
    assert_eq!(t.notifications(alice, "Reply from %").await, 1);
}
