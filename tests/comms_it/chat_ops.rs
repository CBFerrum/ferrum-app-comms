//! Chat's writes are declared operations (comms-routes): what a route does to a channel or a message, a member's agent
//! does through the gate, with the same rules, once per key.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn op(k: &Kernel, who: &Ctx, cap: &str, input: Value, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(cap, input).key(key.to_string())).await
}

pub(super) async fn chat_routes(t: &T, users: &HashMap<String, Ctx>) {
    let (k, alice, bob, carol, dave) = (&t.k, &users["alice"], &users["bob"], &users["carol"], &users["dave"]);
    let members = |ch: Uuid, who: &'static str| async move {
        t.scalar::<i64>(
            &format!("select count(*) from e_chat_channel__members where tenant_id = $1 and parent_id = $2 and lower(member::text) = '{who}'"),
            Some(ch),
        )
        .await
    };

    // a_public_channel_is_joined_and_left_through_its_operations
    let open = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "ops-routes", "type": "Public"})).await);
    refused(op(k, dave, "comms.chat_channel.join", json!({"id": open, "params": {}}), "join-dave").await, "forbidden");
    assert!(!op(k, bob, "comms.chat_channel.join", json!({"id": open, "params": {}}), "join-1").await.expect("bob joins a public channel").repeated);
    assert!(op(k, bob, "comms.chat_channel.join", json!({"id": open, "params": {}}), "join-1").await.unwrap().repeated, "a repeat under the key");
    assert_eq!(members(open, "bob@acme.test").await, 1, "joined once");
    op(k, bob, "comms.chat_channel.leave", json!({"id": open, "params": {}}), "leave-1").await.expect("and leaves");
    assert_eq!(members(open, "bob@acme.test").await, 0);
    refused(op(k, bob, "comms.chat_channel.leave", json!({"id": open, "params": {}}), "leave-2").await, "invalid");
    op(k, alice, "comms.chat_channel.update_settings", json!({"id": open, "params": {"archived": true}}), "arch-1").await.expect("its owner archives it");
    refused(op(k, bob, "comms.chat_channel.join", json!({"id": open, "params": {}}), "join-3").await, "invalid");

    // a_private_channel_does_not_exist_for_those_outside_it
    let private = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "ops-private", "type": "Private", "members": ["bob@acme.test"]})).await);
    for (cap, params) in [("join", json!({})), ("mark_read", json!({})), ("set_notify", json!({"level": "All"})), ("leave", json!({}))] {
        refused(op(k, carol, &format!("comms.chat_channel.{cap}"), json!({"id": private, "params": params}), &format!("outside-{cap}")).await, "not found");
    }

    // only_owners_change_settings_and_people
    refused(op(k, bob, "comms.chat_channel.update_settings", json!({"id": private, "params": {"topic": "mine"}}), "set-bob").await, "forbidden");
    refused(op(k, bob, "comms.chat_channel.change_members", json!({"id": private, "params": {"add": ["carol@acme.test"]}}), "add-bob").await, "forbidden");
    op(k, alice, "comms.chat_channel.update_settings", json!({"id": private, "params": {"topic": "Deploys", "post_policy": "Owners"}}), "set-1").await.unwrap();
    let view = t.ok(alice, "GET", &format!("/chat/channels/{private}"), &[], Value::Null).await;
    assert_eq!((view["topic"].clone(), view["post_policy"].clone()), (json!("Deploys"), json!("Owners")), "{view}");
    op(k, alice, "comms.chat_channel.update_settings", json!({"id": private, "params": {"topic": ""}}), "set-2").await.unwrap();
    assert!(t.ok(alice, "GET", &format!("/chat/channels/{private}"), &[], Value::Null).await["topic"].is_null(), "an empty topic clears it");
    refused(op(k, alice, "comms.chat_channel.update_settings", json!({"id": private, "params": {"type": "Secret"}}), "set-3").await, "invalid");
    op(k, alice, "comms.chat_channel.change_members", json!({"id": private, "params": {"add": ["carol@acme.test"]}}), "add-1").await.unwrap();
    assert_eq!(members(private, "carol@acme.test").await, 1);
    t.ok(carol, "GET", &format!("/chat/channels/{private}"), &[], Value::Null).await;
    refused(op(k, alice, "comms.chat_channel.change_members", json!({"id": private, "params": {"demote": ["alice@acme.test"]}}), "demote-1").await, "invalid");

    // the_read_marker_and_the_volume_are_each_members_own
    let said = uid(&t.ok(alice, "POST", &format!("/chat/channels/{private}/messages"), &[], json!({"body": "ship it"})).await);
    let read = op(k, bob, "comms.chat_channel.mark_read", json!({"id": private, "params": {}}), "read-1").await.unwrap();
    assert!(read.result["last_read_at"].is_string(), "{:?}", read.result);
    op(k, bob, "comms.chat_channel.mark_read", json!({"id": private, "params": {"unread_from": said}}), "read-2").await.expect("and unreads from a message");
    let quiet = op(k, bob, "comms.chat_channel.set_notify", json!({"id": private, "params": {"level": "Nothing"}}), "vol-1").await.unwrap();
    assert_eq!(quiet.result["notify_level"], json!("Nothing"));
    refused(op(k, bob, "comms.chat_channel.set_notify", json!({"id": private, "params": {"level": "Loud"}}), "vol-2").await, "invalid");
    assert_eq!(
        t.scalar::<i64>(
            &format!("select count(*) from e_chat_channel__members where tenant_id = $1 and parent_id = $2 and notify_level = 'Nothing'"),
            Some(private)
        )
        .await,
        1,
        "bob's alone"
    );

    // a_message_is_edited_by_its_sender_and_deleted_by_the_sender_or_an_owner
    let mine = uid(&op(
        k,
        bob,
        "comms.chat_channel.post",
        json!({"id": private, "params": {"body": "a reply", "parent": said, "mentions": ["alice@acme.test"]}}),
        "post-1",
    )
    .await
    .unwrap()
    .result);
    refused(op(k, carol, "comms.chat_message.edit", json!({"id": mine, "params": {"body": "hijack"}}), "edit-carol").await, "forbidden");
    op(k, bob, "comms.chat_message.edit", json!({"id": mine, "params": {"body": "fixed"}}), "edit-1").await.unwrap();
    let stored = k.get(bob, "ChatMessage", mine, false).await.unwrap();
    assert_eq!((stored["body"].clone(), stored["edited_at"].is_string()), (json!("fixed"), true), "{stored:?}");
    refused(op(k, carol, "comms.chat_message.retract", json!({"id": mine, "params": {}}), "ret-carol").await, "forbidden");
    let gone = op(k, alice, "comms.chat_message.retract", json!({"id": mine, "params": {}}), "ret-1").await.expect("an owner deletes it");
    assert_eq!(gone.result["deleted"], json!(true));
    assert_eq!(k.get(alice, "ChatMessage", mine, false).await.unwrap()["body"], json!(""), "its words are gone");

    // a_route_runs_under_the_screens_key_and_does_it_once
    let post = |key: &'static str| {
        let mut req = t.request(
            Some(bob),
            "POST",
            &format!("/chat/channels/{private}/messages"),
            &[],
            json!({"body": "once only"}).to_string().into_bytes(),
            "application/json",
        );
        req.headers.insert("idempotency-key".into(), json!(key));
        async move { t.raw(req).await.unwrap() }
    };
    assert_eq!(post("screen-1").await.status, 201);
    let again = post("screen-1").await;
    assert_eq!(again.status, 200, "{}", String::from_utf8_lossy(&again.body));
    assert_eq!(t.scalar::<i64>("select count(*) from e_chat_message where tenant_id = $1 and channel = $2 and body = 'once only'", Some(private)).await, 1);
}
