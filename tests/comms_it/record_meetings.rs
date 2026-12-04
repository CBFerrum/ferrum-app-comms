//! A meeting that belongs to another app's record is a record with operations (comms-meetings, I-5): opened once for a
//! record, moved, linked, ended after the commit, and read for who was in it. Another app's call through `call_tx` is the
//! gate's call as the person, so the tests call the gate as a Comms Manager (who holds create and write) the same way.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

fn stamp(minutes: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn open_input(record: Uuid, host: Uuid, from: i64, to: i64) -> Value {
    json!({"params": {"reference_entity": "Class", "reference_id": record.to_string(), "title": "Lesson", "starts_at": stamp(from), "ends_at": stamp(to), "host": host.to_string()}})
}

async fn op(k: &Kernel, who: &Ctx, cap: &str, input: Value, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(format!("comms.record_meeting.{cap}"), input).key(key.to_string())).await
}

/// A query (no key): the same answer for the same input.
async fn ask(k: &Kernel, who: &Ctx, cap: &str, input: Value) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(format!("comms.record_meeting.{cap}"), input)).await
}

fn sent(livekit: &Egress, method: &str) -> Vec<Value> {
    livekit.calls.lock().unwrap().iter().filter(|(p, _, _)| p.ends_with(method)).map(|(_, _, b)| b.clone()).collect()
}

pub(super) async fn record_meetings(t: &T, users: &HashMap<String, Ctx>, livekit: &Egress) {
    let (k, tenant) = (&t.k, t.tenant);
    let (mgr, alice, bob) = (&users["mgr"], &users["alice"], &users["bob"]);
    let rows = |record: Uuid| async move {
        let one: i64 = t
            .scalar(&format!("select count(*) from e_record_meeting where tenant_id = $1 and reference_id = '{record}' and ($2::uuid is null or true)"), None)
            .await;
        let two: i64 =
            t.scalar(&format!("select count(*) from comms_meeting where tenant_id = $1 and source_id = '{record}' and ($2::uuid is null or true)"), None).await;
        (one, two)
    };

    // open_makes_one_meeting_for_a_record
    let record = Uuid::new_v4();
    let first = op(k, mgr, "open", open_input(record, alice.user, 5, 65), "meeting:1").await.expect("an app opens a meeting");
    assert_eq!(first.result["made"], json!(true), "{:?}", first.result);
    let id = uid(&first.result);
    let again = op(k, mgr, "open", open_input(record, alice.user, 30, 90), "meeting:1b").await.unwrap();
    assert_eq!((uid(&again.result), again.result["made"].clone()), (id, json!(false)), "the record's open meeting is answered");
    assert_eq!(again.result["starts_at"], first.result["starts_at"], "its times as they are");
    assert_eq!(rows(record).await, (1, 1), "one row in each table, the room's id is the record's");
    assert_eq!(t.scalar::<Option<Uuid>>("select created_by from comms_meeting where tenant_id = $1 and id = $2", Some(id)).await, Some(alice.user), "the host");

    // two_opens_at_once_make_one: the second waits on the record's advisory lock until the first commits
    let race = Uuid::new_v4();
    assert_eq!(
        t.scalar::<i64>(
            "select count(*) from pg_indexes where indexname = 'e_record_meeting_open' and $1::uuid is not null and ($2::uuid is null or true)",
            None
        )
        .await,
        1,
        "the unique index is the backstop"
    );
    let mut held = k.db.tenant_tx(tenant).await.unwrap();
    let won = k
        .invoke_tx(mgr, &mut held, &Invocation::new("comms.record_meeting.open", open_input(race, alice.user, 5, 65)).key("meeting:race-1".to_string()))
        .await
        .unwrap();
    assert_eq!(won.result["made"], json!(true));
    let (k2, mgr2, host) = (k.clone(), mgr.clone(), alice.user);
    let second = tokio::spawn(async move { op(&k2, &mgr2, "open", open_input(race, host, 5, 65), "meeting:race-2").await });
    loop {
        let waiting: i64 = t
            .scalar("select count(*) from pg_locks where locktype = 'advisory' and not granted and $1::uuid is not null and ($2::uuid is null or true)", None)
            .await;
        if waiting > 0 {
            break;
        }
        assert!(!second.is_finished(), "the second open must wait for the first");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    held.commit().await.unwrap();
    let lost = second.await.unwrap().expect("the second open");
    assert_eq!((uid(&lost.result), lost.result["made"].clone()), (uid(&won.result), json!(false)));
    assert_eq!(rows(race).await, (1, 1));

    // a_caller_that_rolls_back_leaves_no_meeting
    let undone = Uuid::new_v4();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    k.invoke_tx(mgr, &mut tx, &Invocation::new("comms.record_meeting.open", open_input(undone, alice.user, 5, 65)).key("meeting:undone".to_string()))
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(rows(undone).await, (0, 0));

    // a_meeting_ends_after_it_starts, and belongs to a record
    refused(op(k, mgr, "open", open_input(Uuid::new_v4(), alice.user, 60, 60), "meeting:bad-1").await, "invalid");
    let wrong = op(k, mgr, "open", open_input(Uuid::new_v4(), alice.user, 60, 30), "meeting:bad-2").await.unwrap_err();
    assert!(wrong.to_string().contains("a meeting ends after it starts"), "{wrong}");
    let mut nothing = open_input(Uuid::new_v4(), alice.user, 5, 65);
    nothing["params"]["reference_entity"] = json!("  ");
    let wrong = op(k, mgr, "open", nothing, "meeting:bad-3").await.unwrap_err();
    // The gate refuses a blank required parameter before the handler does (its own words name the parameter).
    assert!(wrong.to_string().contains("reference_entity"), "{wrong}");
    refused(op(k, mgr, "open", open_input(Uuid::new_v4(), Uuid::new_v4(), 5, 65), "meeting:bad-4").await, "invalid");

    // a_comms_user_cannot_open_one
    refused(op(k, alice, "open", open_input(Uuid::new_v4(), alice.user, 5, 65), "meeting:alice").await, "forbidden");

    // reschedule_keeps_guest_links_working
    let link = |email: &'static str| ask(k, mgr, "guest_link", json!({"id": id, "params": {"name": "Gus Guest", "email": email}}));
    let before = link("Gus@Mail.test").await.expect("a guest link").result;
    let moved = op(k, mgr, "reschedule", json!({"id": id, "params": {"starts_at": stamp(2000), "ends_at": stamp(2060)}}), "meeting:1:v2").await.unwrap();
    assert!(moved.result["ends_at"].is_string());
    let after = link("gus@mail.test").await.unwrap().result;
    assert_eq!(before["url"], after["url"], "the same link at the new time");
    assert_ne!(before["expires_at"], after["expires_at"], "which stops later");
    let token = after["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
    t.call(None, "POST", "/meet/guest", &[], json!({"token": token})).await.expect("the link admits at the new time");
    refused(op(k, mgr, "reschedule", json!({"id": id, "params": {"starts_at": stamp(60), "ends_at": stamp(60)}}), "meeting:1:v3").await, "invalid");
    let member = ask(k, bob, "member_link", json!({"id": id})).await.expect("a member's link").result;
    assert!(member["url"].as_str().is_some_and(|u| u.ends_with(&format!("/meet/room/{id}"))), "{member}");

    // attendance_lists_who_was_in
    let now = chrono::Utc::now().timestamp();
    *livekit.here.lock().unwrap() =
        vec![json!({"identity": format!("{}.ab12cd34", bob.user.simple()), "name": "Bob Shah", "joined_at": (now - 120).to_string()})];
    ferrum_app_comms::meetings::record_attendance(k, tenant, id).await.unwrap();
    livekit.here.lock().unwrap().clear();
    let seen = ask(k, mgr, "attendance", json!({"id": id})).await.unwrap().result;
    let people = seen["attendees"].as_array().unwrap();
    assert_eq!((people.len(), people[0]["user"].clone(), people[0]["joinings"].clone()), (1, json!(bob.user.to_string()), json!(1)), "{seen}");

    // end_closes_the_room_after_the_commit
    let room = format!("{}-room-{}", tenant.simple(), id.simple());
    let run = || async { while k.run_jobs_once(4).await.unwrap() > 0 {} };
    livekit.calls.lock().unwrap().clear();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let ended = k
        .invoke_tx(mgr, &mut tx, &Invocation::new("comms.record_meeting.end", json!({"id": id, "params": {}})).key("meeting:1:end".to_string()))
        .await
        .unwrap();
    assert!(ended.result["ended_at"].is_string());
    run().await;
    assert!(sent(livekit, "DeleteRoom").is_empty(), "nothing is closed before the commit");
    tx.commit().await.unwrap();
    run().await;
    assert_eq!(sent(livekit, "DeleteRoom").iter().filter(|b| b["room"] == json!(room)).count(), 1, "closed once, after the commit");
    assert!(!sent(livekit, "ListParticipants").is_empty(), "the last attendance was read first");
    let sql = format!(
        "select count(*) from job where tenant_id = $1 and kind = 'comms.meet_command' and payload->>'meeting' = '{id}' and ($2::uuid is null or true)"
    );
    let queued = || t.scalar::<i64>(&sql, None);
    assert_eq!(queued().await, 1);
    let twice = op(k, mgr, "end", json!({"id": id, "params": {}}), "meeting:1:end-again").await.unwrap();
    assert_eq!(twice.result["ended_at"], ended.result["ended_at"], "an ended meeting is answered unchanged");
    assert_eq!(queued().await, 1, "and nothing more is queued");
    assert_eq!(rows(record).await, (1, 1));
    assert!(
        t.scalar::<Option<chrono::DateTime<chrono::Utc>>>("select ended_at from comms_meeting where tenant_id = $1 and id = $2", Some(id)).await.is_some(),
        "the room row is ended with it"
    );

    // an_ended_meeting_gives_no_link
    let gone = ask(k, mgr, "guest_link", json!({"id": id, "params": {"email": "gus@mail.test"}})).await.unwrap_err();
    assert!(matches!(gone, Error::Conflict(_)) && gone.to_string().contains("the meeting has ended"), "{gone:?}");
    assert!(matches!(ask(k, mgr, "member_link", json!({"id": id})).await, Err(Error::Conflict(_))));
    refused(op(k, mgr, "reschedule", json!({"id": id, "params": {"starts_at": stamp(60), "ends_at": stamp(90)}}), "meeting:1:v4").await, "conflict");
    // (the bad address is refused before anything else for an open meeting)
    let other = uid(&op(k, mgr, "open", open_input(Uuid::new_v4(), alice.user, 5, 65), "meeting:other").await.unwrap().result);
    let bad = ask(k, mgr, "guest_link", json!({"id": other, "params": {"email": "not an address"}})).await.unwrap_err();
    assert!(bad.to_string().contains("the guest needs an email address"), "{bad}");

    // a_new_meeting_can_be_opened_after_the_last_ended
    let next = op(k, mgr, "open", open_input(record, alice.user, 5, 65), "meeting:1:second").await.unwrap();
    assert_eq!((next.result["made"].clone(), uid(&next.result) != id), (json!(true), true), "{:?}", next.result);
    assert_eq!(rows(record).await, (2, 2));
}

/// With no meeting server set up (the scenario has removed LiveKit's key and secret by now), nothing is opened.
pub(super) async fn record_meetings_without_a_server(t: &T, users: &HashMap<String, Ctx>) {
    let (k, mgr, alice) = (&t.k, &users["mgr"], &users["alice"]);
    let err = op(k, mgr, "open", open_input(Uuid::new_v4(), alice.user, 5, 65), "meeting:none").await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)) && err.to_string().contains("no meeting server is set up"), "{err:?}");
}
