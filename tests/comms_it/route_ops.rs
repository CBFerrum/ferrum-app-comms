//! Calendar, Meet and mail-settings writes are declared operations (comms-routes-2): what a route does, a person's agent
//! does through the gate, with the same checks and the same refusal words, once per key.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn op(k: &Kernel, who: &Ctx, cap: &str, input: Value, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(cap, input).key(key.to_string())).await
}

fn soon(hours: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::hours(hours)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub(super) async fn route_operations(t: &T, users: &HashMap<String, Ctx>) {
    let (k, mgr, alice, bob, carol) = (&t.k, &users["mgr"], &users["alice"], &users["bob"], &users["carol"]);

    // a_shared_calendar_event_is_made_as_its_owner_by_who_may_change
    let edit_cal = uid(&t.ok(alice, "POST", "/calendar/calendars", &[], json!({"name": "Ops desk"})).await);
    t.ok(
        alice,
        "PATCH",
        &format!("/calendar/calendars/{edit_cal}"),
        &[],
        json!({"shares": [{"person": "bob@acme.test", "level": "Edit"}, {"person": "carol@acme.test", "level": "Details"}]}),
    )
    .await;
    let event = json!({"subject": "Desk cover", "starts_at": soon(20), "ends_at": soon(21)}).to_string();
    let made =
        op(k, bob, "comms.calendar_event.schedule", json!({"params": {"event": event, "calendar": edit_cal}}), "sched-1").await.expect("bob may make changes");
    let made_id = uid(&made.result);
    let doc = k.get(alice, "CalendarEvent", made_id, false).await.unwrap();
    assert_eq!(doc["owner"], json!("alice@acme.test"), "its owner is the organizer");
    assert_eq!(doc["created_by"], json!(bob.user.to_string()), "and bob made it");
    // guard: the share level is checked: a viewer is refused with the route's words
    let viewer = op(k, carol, "comms.calendar_event.schedule", json!({"params": {"event": event, "calendar": edit_cal}}), "sched-2").await;
    assert!(matches!(&viewer, Err(Error::Forbidden(m)) if m.contains("not add to it")), "{viewer:?}");
    op(k, bob, "comms.calendar_event.change", json!({"params": {"event": made_id, "changes": json!({"subject": "Desk cover (am)"}).to_string()}}), "chg-1")
        .await
        .expect("bob changes it");
    let subject: String = t.scalar("select subject from e_calendar_event where tenant_id = $1 and id = $2", Some(made_id)).await;
    assert_eq!(subject, "Desk cover (am)");
    refused(op(k, carol, "comms.calendar_event.change", json!({"params": {"event": made_id, "changes": "{}"}}), "chg-2").await, "forbidden");
    refused(op(k, carol, "comms.calendar_event.remove", json!({"params": {"event": made_id}}), "rm-1").await, "forbidden");

    // only_a_guest_answers_an_invitation
    let invite = uid(&Value::Object(
        k.insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Review", "starts_at": soon(30), "ends_at": soon(31), "attendees": [{"email": "bob@acme.test"}]})),
        )
        .await
        .unwrap(),
    ));
    op(k, bob, "comms.calendar_event.rsvp", json!({"id": invite, "params": {"response": "Accepted"}}), "rsvp-1").await.expect("a guest answers");
    let response: String =
        t.scalar(&format!("select response from {} where tenant_id = $1 and parent_id = $2", "e_calendar_event__attendees"), Some(invite)).await;
    assert_eq!(response, "Accepted");
    refused(op(k, carol, "comms.calendar_event.rsvp", json!({"id": invite, "params": {"response": "Accepted"}}), "rsvp-2").await, "not found");
    refused(op(k, alice, "comms.calendar_event.rsvp", json!({"id": invite, "params": {"response": "Accepted"}}), "rsvp-3").await, "invalid");

    // only_the_organizer_decides_a_proposal
    let proposed = op(k, bob, "comms.calendar_event.propose_time", json!({"id": invite, "params": {"start": soon(40), "end": soon(41)}}), "prop-1")
        .await
        .expect("a guest proposes");
    let proposal = proposed.result["proposal"].as_str().or_else(|| proposed.result["id"].as_str()).map(str::to_string).expect("the proposal's id");
    refused(
        op(k, bob, "comms.calendar_event.decide_proposal", json!({"id": invite, "params": {"proposal": proposal, "action": "accept"}}), "dec-1").await,
        "forbidden",
    );
    op(k, alice, "comms.calendar_event.decide_proposal", json!({"id": invite, "params": {"proposal": proposal, "action": "accept"}}), "dec-2")
        .await
        .expect("the organizer decides");

    // a_refresh_fetches_after_the_commit: nothing is fetched by the operation itself; the job does it
    let sub_cal = uid(&Value::Object(
        k.insert(
            &Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap()),
            "Calendar",
            obj(json!({"calendar_name": "Feed", "owner": "alice@acme.test", "is_subscription": true, "feed_label": "example.test", "counts_busy": false})),
        )
        .await
        .unwrap(),
    ));
    let queued = op(k, alice, "comms.calendar.refresh", json!({"id": sub_cal}), "refresh-1").await.expect("refresh queued");
    assert_eq!(queued.result["queued"], json!(true));
    let jobs: i64 =
        t.scalar("select count(*) from job where tenant_id = $1 and kind = 'comms.calendar.refresh' and payload->>'calendar' = $2::text", Some(sub_cal)).await;
    assert_eq!(jobs, 1, "one job, after the commit");
    op(k, alice, "comms.calendar.refresh", json!({"id": sub_cal}), "refresh-2").await.unwrap();
    let jobs: i64 =
        t.scalar("select count(*) from job where tenant_id = $1 and kind = 'comms.calendar.refresh' and payload->>'calendar' = $2::text", Some(sub_cal)).await;
    assert_eq!(jobs, 1, "one at a time");
    refused(op(k, bob, "comms.calendar.refresh", json!({"id": sub_cal}), "refresh-3").await, "not found");

    // a_feed_token_is_shown_once_and_only_for_its_person
    let feed = op(k, carol, "comms.calendar_feed.renew", json!({"params": {}}), "feed-1").await.expect("a feed address");
    let token = feed.result["token"].as_str().expect("shown once").to_string();
    let again = op(k, carol, "comms.calendar_feed.renew", json!({"params": {}}), "feed-1").await.unwrap();
    assert!(
        again.repeated && again.result.get("token").is_none_or(|v| v.as_str() != Some(token.as_str())),
        "a repeat does not show it again: {}",
        again.result
    );
    let theirs: i64 = t.scalar("select count(*) from e_calendar_feed where tenant_id = $1 and person = 'carol@acme.test' and $2::uuid is null", None).await;
    assert_eq!(theirs, 1);
    op(k, bob, "comms.calendar_feed.stop", json!({"params": {}}), "feed-2").await.unwrap();
    let still: i64 = t.scalar("select count(*) from e_calendar_feed where tenant_id = $1 and person = 'carol@acme.test' and $2::uuid is null", None).await;
    assert_eq!(still, 1, "bob's stop is bob's own: carol's feed stays");

    // hours_are_the_callers_own
    let hours = json!({"days": ["MO", "TU"], "from": "09:00", "to": "17:00", "timezone": "Asia/Kolkata", "person": "alice@acme.test"}).to_string();
    op(k, bob, "comms.calendar.set_hours", json!({"params": {"hours": hours}}), "hours-1").await.expect("bob sets hours");
    let bobs: i64 = t.scalar("select count(*) from comms_calendar_hours where tenant_id = $1 and person = 'bob@acme.test' and $2::uuid is null", None).await;
    let alices: i64 =
        t.scalar("select count(*) from comms_calendar_hours where tenant_id = $1 and person = 'alice@acme.test' and $2::uuid is null", None).await;
    assert_eq!((bobs, alices), (1, 0), "a person's own row, whatever the body names");

    // only_a_host_changes_the_guest_link
    let room = op(k, alice, "comms.meeting.start_room", json!({"params": {"title": "Stand-up"}}), "room-1").await.expect("a room");
    let room_id = uid(&room.result);
    op(k, alice, "comms.meeting.set_guest_link", json!({"params": {"room": room_id, "on": true}}), "gl-1").await.expect("its host makes a guest link");
    let link = op(k, bob, "comms.meeting.set_guest_link", json!({"params": {"room": room_id, "on": false}}), "gl-2").await;
    assert!(matches!(&link, Err(Error::Forbidden(m)) if m.contains("only a host")), "{link:?}");

    // a_segment_is_its_speakers
    async fn say(k: &Kernel, who: &Ctx, room: Uuid, text: &str, key: &str) -> Result<Receipt, Error> {
        op(k, who, "comms.meeting.say", json!({"params": {"kind": "room", "source": room, "segment": "s1", "text": text}}), key).await
    }
    say(k, alice, room_id, "hello all", "say-1").await.expect("alice says");
    say(k, bob, room_id, "hi", "say-2").await.expect("bob says his own s1");
    say(k, alice, room_id, "hello everyone", "say-3").await.unwrap();
    let words: Vec<String> = {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let w = sqlx::query_scalar("select text from comms_transcript where tenant_id = $1 order by speaker_name")
            .bind(t.tenant)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w
    };
    assert!(words.contains(&"hello everyone".to_string()) && words.contains(&"hi".to_string()) && words.len() == 2, "{words:?}");

    // only_a_manager_changes_domain_senders
    refused(op(k, alice, "comms.comms_settings.add_sender", json!({"params": {"sender": "spam.example", "kind": "block"}}), "snd-1").await, "forbidden");
    op(k, mgr, "comms.comms_settings.add_sender", json!({"params": {"sender": "spam.example", "kind": "block"}}), "snd-2").await.expect("a manager blocks");
    refused(op(k, alice, "comms.comms_settings.remove_sender", json!({"params": {"who": "spam.example"}}), "snd-3").await, "forbidden");
    op(k, mgr, "comms.comms_settings.remove_sender", json!({"params": {"who": "spam.example"}}), "snd-4").await.expect("and unblocks");

    // seen_needs_sight_of_the_mail
    let mail = uid(&t.ok(alice, "POST", "/send", &[], json!({"recipients": "pat@customer.test", "subject": "Route ops", "content": "<p>x</p>"})).await);
    op(k, alice, "comms.communication.mark_seen", json!({"params": {"communication": mail, "seen": false}}), "seen-1").await.expect("her own mail");
    refused(op(k, carol, "comms.communication.mark_seen", json!({"params": {"communication": mail, "seen": true}}), "seen-2").await, "not found");

    // the_same_key_changes_once
    let first = op(
        k,
        alice,
        "comms.calendar_event.schedule",
        json!({"params": {"event": json!({"subject": "Once", "starts_at": soon(50), "ends_at": soon(51)}).to_string(), "calendar": edit_cal}}),
        "once",
    )
    .await
    .unwrap();
    let second = op(
        k,
        alice,
        "comms.calendar_event.schedule",
        json!({"params": {"event": json!({"subject": "Once", "starts_at": soon(50), "ends_at": soon(51)}).to_string(), "calendar": edit_cal}}),
        "once",
    )
    .await
    .unwrap();
    assert!(!first.repeated && second.repeated);
    let n: i64 = t.scalar("select count(*) from e_calendar_event where tenant_id = $1 and subject = 'Once' and calendar = $2", Some(edit_cal)).await;
    assert_eq!(n, 1, "one event for one key");
}
