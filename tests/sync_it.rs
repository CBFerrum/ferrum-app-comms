//! A person's Google calendar kept in step with Ferrum through her own sign-in, and other apps reading busy times and
//! writing events (S2-C3, interface I-6), against a stand-in provider of Google's shape (tests/outside). Each test has
//! its own workspace and provider; the database is `FERRUM_COMMS_SYNC_TEST_DATABASE_URL` (emptied first).

mod outside;

use outside::*;

fn at(hours: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::hours(hours)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

async fn ann_event(w: &World, subject: &str, calendar: Option<Uuid>, extra: Value) -> Uuid {
    let mut v = json!({"subject": subject, "starts_at": at(30), "ends_at": at(31)});
    if let Some(c) = calendar {
        v["calendar"] = json!(c);
    }
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    uid(&w.k.insert(&w.ann, "CalendarEvent", obj(v)).await.expect("Ann's event"))
}

/// The sync's next pull reads the window whole again (as the 30-day full pass does).
async fn forget_cursor(w: &World, calendar: Uuid) {
    w.exec("delete from comms_calendar_cursor where tenant_id = $1 and calendar_id = $2", calendar).await;
}

#[test]
fn a_pulled_event_is_copied_once() {
    run(async {
        let w = World::new("sync-once").await;
        w.provider.put("g-a", google_event("Dentist", 5));
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        assert_eq!(w.copies(cal).await, 1);
        // Read whole again, twice: the link's unique keys find it; nothing is copied twice.
        forget_cursor(&w, cal).await;
        w.sync(cal, "s1").await;
        forget_cursor(&w, cal).await;
        w.sync(cal, "s2").await;
        assert_eq!(w.copies(cal).await, 1, "one copy");
        assert_eq!(w.links(cal).await, 1, "one link");
        let state: String = w.scalar("select sync_state from e_calendar where tenant_id = $1 and id = $2", cal).await;
        assert_eq!(state, "Active");
    });
}

#[test]
fn our_own_write_coming_back_changes_nothing() {
    run(async {
        let w = World::new("sync-echo").await;
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let e = ann_event(&w, "Planning", None, json!({})).await;
        w.settle().await;
        assert_eq!(w.provider.count("POST", "/events/import"), 1, "pushed once");
        let version: i64 = w.scalar("select version::bigint from e_calendar_event where tenant_id = $1 and id = $2", e).await;
        // The provider gives the event back on the next pull: its content hashes as agreed, so nothing changes.
        w.sync(cal, "echo").await;
        let after: i64 = w.scalar("select version::bigint from e_calendar_event where tenant_id = $1 and id = $2", e).await;
        assert_eq!(after, version, "the echo did not write the event");
        assert_eq!(w.provider.count("PATCH", "/events/"), 0, "nor was anything written back");
        assert_eq!(w.copies(cal).await, 0, "and our own event is not copied as an outside one");
    });
}

#[test]
fn a_lost_link_is_found_by_our_key() {
    run(async {
        let w = World::new("sync-lost").await;
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let e = ann_event(&w, "Review", None, json!({})).await;
        w.settle().await;
        w.exec("delete from comms_calendar_link where tenant_id = $1 and calendar_id = $2", cal).await;
        forget_cursor(&w, cal).await;
        w.sync(cal, "lost").await;
        let event: Uuid = w.scalar("select event_id from comms_calendar_link where tenant_id = $1 and calendar_id = $2", cal).await;
        assert_eq!(event, e, "the pulled item's own key named our event");
        assert_eq!(w.copies(cal).await, 0, "not taken for an outside event");
        assert_eq!(w.provider.live().len(), 1, "and not written there twice");
    });
}

#[test]
fn an_invitation_by_mail_and_by_sync_is_one_event() {
    run(async {
        let w = World::new("sync-invite").await;
        let sys = Ctx::system(w.ws.tenant, w.k.registry.schema(w.ws.tenant).await.unwrap());
        let by_mail =
            w.k.insert(
                &sys,
                "CalendarEvent",
                obj(json!({"subject": "Kickoff", "starts_at": at(50), "ends_at": at(51), "owner": w.ann.email, "ical_uid": "kick-1@partner.example"})),
            )
            .await
            .unwrap();
        let mut item = google_event("Kickoff", 50);
        item["iCalUID"] = json!("kick-1@partner.example");
        item["organizer"] = json!({"self": false});
        w.provider.put("g-kick", item);
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        let n: i64 =
            w.scalar("select count(*) from e_calendar_event where tenant_id = $1 and ical_uid = 'kick-1@partner.example' and $2::uuid is not null", cal).await;
        assert_eq!(n, 1, "one event");
        let linked: Uuid = w.scalar("select event_id from comms_calendar_link where tenant_id = $1 and calendar_id = $2", cal).await;
        assert_eq!(linked, uid(&by_mail));
    });
}

#[test]
fn a_local_edit_is_pushed_and_not_pulled_back() {
    run(async {
        let w = World::new("sync-edit").await;
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let e = ann_event(&w, "Standup", None, json!({})).await;
        w.settle().await;
        w.k.update(&w.ann, "CalendarEvent", e, obj(json!({"subject": "Standup, moved"})), None).await.unwrap();
        w.settle().await;
        assert_eq!(w.provider.live()[0].body["summary"], json!("Standup, moved"), "pushed");
        let version: i64 = w.scalar("select version::bigint from e_calendar_event where tenant_id = $1 and id = $2", e).await;
        w.sync(cal, "after-edit").await;
        let after: i64 = w.scalar("select version::bigint from e_calendar_event where tenant_id = $1 and id = $2", e).await;
        assert_eq!(after, version, "the pushed change coming back is not applied again");
        // The link agrees with what was pushed (its compare-and-set took the new hash).
        let hash: String = w.scalar("select content_hash from comms_calendar_link where tenant_id = $1 and event_id = $2", e).await;
        let patches = w.provider.count("PATCH", "/events/");
        w.sync(cal, "again").await;
        assert_eq!(w.provider.count("PATCH", "/events/"), patches, "nothing to push again");
        let still: String = w.scalar("select content_hash from comms_calendar_link where tenant_id = $1 and event_id = $2", e).await;
        assert_eq!(hash, still);
    });
}

#[test]
fn both_changed_the_newer_wins() {
    run(async {
        let w = World::new("sync-both").await;
        w.provider.put("g-b", google_event("Lunch", 8));
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        let copy: Uuid = w.scalar("select id from e_calendar_event where tenant_id = $1 and synced_from = $2", cal).await;
        // Changed there an hour ago, and here now: ours is newer and stays; the push writes it there.
        let mut older = google_event("Lunch there", 8);
        older["updated"] = json!((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        w.provider.put("g-b", older);
        w.exec("update e_calendar_event set subject = 'Lunch here', updated_at = now() where tenant_id = $1 and id = $2", copy).await;
        w.sync(cal, "both-1").await;
        let subject: String = w.scalar("select subject from e_calendar_event where tenant_id = $1 and id = $2", copy).await;
        assert_eq!(subject, "Lunch here");
        assert_eq!(w.provider.live()[0].body["summary"], json!("Lunch here"), "written there");
        // Changed there after the change here: theirs wins.
        w.exec("update e_calendar_event set subject = 'Lunch again here', updated_at = now() - interval '1 hour' where tenant_id = $1 and id = $2", copy).await;
        let mut newer = google_event("Lunch, final", 8);
        newer["updated"] = json!((chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339());
        w.provider.put("g-b", newer);
        w.sync(cal, "both-2").await;
        let subject: String = w.scalar("select subject from e_calendar_event where tenant_id = $1 and id = $2", copy).await;
        assert_eq!(subject, "Lunch, final");
    });
}

#[test]
fn removed_there_deletes_their_copy_and_keeps_ours_unpushed() {
    run(async {
        let w = World::new("sync-removed").await;
        w.provider.put("g-r", google_event("Gym", 12));
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let ours = ann_event(&w, "Board", None, json!({})).await;
        w.settle().await;
        assert_eq!(w.copies(cal).await, 1);
        let pushed = w.provider.live().into_iter().find(|e| e.body["summary"] == json!("Board")).expect("pushed").id;
        w.provider.remove("g-r");
        w.provider.remove(&pushed);
        w.sync(cal, "removed").await;
        assert_eq!(w.copies(cal).await, 0, "their copy is gone");
        let kept: i64 = w.scalar("select count(*) from e_calendar_event where tenant_id = $1 and id = $2", ours).await;
        assert_eq!(kept, 1, "ours stays here");
        let gone: bool = w.scalar("select gone_there from comms_calendar_link where tenant_id = $1 and event_id = $2", ours).await;
        assert!(gone);
        let imports = w.provider.count("POST", "/events/import");
        w.k.update(&w.ann, "CalendarEvent", ours, obj(json!({"subject": "Board, moved"})), None).await.unwrap();
        w.settle().await;
        assert_eq!(w.provider.count("POST", "/events/import"), imports, "removed there by its owner: never pushed again");
        assert_eq!(w.provider.count("PATCH", "/events/"), 0);
    });
}

#[test]
fn deleted_here_is_deleted_there() {
    run(async {
        let w = World::new("sync-deleted").await;
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let e = ann_event(&w, "One-off", None, json!({})).await;
        w.settle().await;
        assert_eq!(w.provider.live().len(), 1);
        w.k.delete(&w.ann, "CalendarEvent", e, None).await.unwrap();
        w.settle().await;
        assert_eq!(w.provider.live().len(), 0, "deleted there");
        assert_eq!(w.provider.count("DELETE", "/events/"), 1);
        assert_eq!(w.links(cal).await, 0);
    });
}

#[test]
fn a_series_goes_out_as_occurrences_in_the_window() {
    run(async {
        let w = World::new("sync-series").await;
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let e = ann_event(&w, "Weekly", None, json!({"recurrence": "FREQ=WEEKLY;COUNT=3"})).await;
        w.settle().await;
        let live = w.provider.live();
        assert_eq!(live.len(), 3, "three occurrences, each its own event");
        let key = format!("fe{}o", e.simple());
        assert!(live.iter().all(|x| x.body["iCalUID"].as_str().is_some_and(|u| u.starts_with(&key))), "{live:?}");
        assert!(live.iter().all(|x| x.body.get("recurrence").is_none()), "no rule goes out");
        assert_eq!(w.links(cal).await, 3);
    });
}

#[test]
fn a_reset_cursor_reads_the_window_again() {
    run(async {
        let w = World::new("sync-reset").await;
        w.provider.put("g-1", google_event("First", 3));
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        w.provider.put("g-2", google_event("Second", 4));
        w.provider.state.lock().unwrap().forget_cursor = true;
        w.sync(cal, "reset").await;
        assert_eq!(w.copies(cal).await, 2, "the whole window was read again");
        let state: String = w.scalar("select sync_state from e_calendar where tenant_id = $1 and id = $2", cal).await;
        assert_eq!(state, "Active");
        // Pages: two at a time, the cursor kept with each.
        w.provider.state.lock().unwrap().page_size = 1;
        w.provider.put("g-3", google_event("Third", 6));
        w.provider.put("g-4", google_event("Fourth", 7));
        forget_cursor(&w, cal).await;
        w.sync(cal, "pages").await;
        assert_eq!(w.copies(cal).await, 4);
    });
}

#[test]
fn a_lapsed_sign_in_marks_needs_reconnecting_and_keeps_busy() {
    run(async {
        let w = World::new("sync-lapsed").await;
        w.provider.put("g-l", google_event("Surgery", 20));
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        assert_eq!(w.copies(cal).await, 1);
        let mut tx = w.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("update conn_token set status = 'needs_reconnecting' where tenant_id = $1 and user_id = $2")
            .bind(w.ws.tenant)
            .bind(w.ann.user)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        w.sync(cal, "lapsed").await;
        let state: String = w.scalar("select sync_state from e_calendar where tenant_id = $1 and id = $2", cal).await;
        assert_eq!(state, "Needs Reconnecting");
        assert_eq!(w.copies(cal).await, 1, "the copies stay");
        let busy = w.k.invoke(&w.ann, Invocation::new("comms.calendar.busy", json!({"id": cal, "params": {"from": at(0), "to": at(48)}}))).await.unwrap();
        assert_eq!(busy.result["busy"].as_array().map(Vec::len), Some(1), "and still count: {}", busy.result);
    });
}

#[test]
fn busy_counts_synced_and_subscribed_calendars_that_count() {
    run(async {
        let w = World::new("sync-busy").await;
        w.provider.put("g-s", google_event("Synced", 2));
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        let sys = Ctx::system(w.ws.tenant, w.k.registry.schema(w.ws.tenant).await.unwrap());
        let me = w.ann.email.to_lowercase();
        let sub =
            |name: &str, counts: bool| obj(json!({"calendar_name": name, "owner": me, "is_subscription": true, "counts_busy": counts, "tone": "neutral"}));
        let counting = uid(&w.k.insert(&sys, "Calendar", sub("Club", true)).await.unwrap());
        let silent = uid(&w.k.insert(&sys, "Calendar", sub("Holidays", false)).await.unwrap());
        for (subject, calendar, hours) in [("Club night", counting, 5), ("Bank holiday", silent, 8)] {
            let v = json!({"subject": subject, "starts_at": at(hours), "ends_at": at(hours + 1), "owner": me, "calendar": calendar, "fetched": true});
            w.k.insert(&sys, "CalendarEvent", obj(v)).await.unwrap();
        }
        ann_event(&w, "Free time", None, json!({"free": true, "starts_at": at(11), "ends_at": at(12)})).await;
        ann_event(&w, "Called off", None, json!({"status": "Cancelled", "starts_at": at(14), "ends_at": at(15)})).await;
        let busy = w.k.invoke(&w.ann, Invocation::new("comms.calendar.busy", json!({"id": cal, "params": {"from": at(0), "to": at(24)}}))).await.unwrap();
        let spans = busy.result["busy"].as_array().cloned().unwrap_or_default();
        assert_eq!(spans.len(), 2, "the synced event and the counting subscription's, nothing else: {}", busy.result);
        assert_eq!(busy.result["owner"], json!(me));
        refused(
            w.k.invoke(&w.ann, Invocation::new("comms.calendar.busy", json!({"id": cal, "params": {"from": at(0), "to": at(24 * 70)}}))).await,
            "invalid",
            "at most 62 days",
        );
    });
}

async fn booked(w: &World, booking: Uuid, owner: &str, key: &str) -> Result<Receipt> {
    // Whole hours, so that the same call made twice (a repeat under its key) carries the same input.
    let hour = |h: i64| (chrono::Utc::now() + chrono::Duration::hours(h)).format("%Y-%m-%dT%H:00:00Z").to_string();
    let values = json!({"subject": "Booking: haircut", "starts_at": hour(26), "ends_at": hour(27), "owner": owner, "locked": true,
                        "reference_entity": "Booking", "reference_id": booking.to_string()});
    w.app_call(&w.ann, Invocation::new("comms.calendar_event.create", json!({"values": values})).key(key.to_string())).await
}

#[test]
fn an_apps_call_makes_a_locked_event_for_a_person() {
    run(async {
        let w = World::new("sync-app").await;
        let staff = w.ws.user("staff@sync-app.test", &["Comms User"]).await;
        let booking = Uuid::now_v7();
        let made = booked(&w, booking, &staff.email, &format!("booking:{booking}:event")).await.expect("the app writes the staff member's event");
        let event = uid(&made.result);
        let doc = w.k.get(&staff, "CalendarEvent", event, false).await.expect("in the staff member's calendar");
        assert_eq!(doc["owner"], json!(staff.email.to_lowercase()));
        assert_eq!(doc["locked"], json!(true));
        let again = booked(&w, booking, &staff.email, &format!("booking:{booking}:event")).await.unwrap();
        assert!(again.repeated && uid(&again.result) == event, "the same key makes it once");
        refused(booked(&w, Uuid::now_v7(), "nobody@sync-app.test", "booking:x:event").await, "invalid", "an active person");
    });
}

#[test]
fn people_cannot_change_a_locked_event() {
    run(async {
        let w = World::new("sync-locked").await;
        let booking = Uuid::now_v7();
        let event = uid(&booked(&w, booking, &w.ann.email, &format!("booking:{booking}:event")).await.unwrap().result);
        refused(w.k.update(&w.ann, "CalendarEvent", event, obj(json!({"subject": "Mine now"})), None).await, "forbidden", "kept by its record's app");
        refused(w.k.delete(&w.ann, "CalendarEvent", event, None).await, "forbidden", "kept by its record's app");
        // Its app changes it: a cancelled booking keeps its event, cancelled.
        let update = json!({"id": event, "values": {"status": "Cancelled"}});
        w.app_call(&w.ann, Invocation::new("comms.calendar_event.update", update).key(format!("booking:{booking}:event:v2")))
            .await
            .expect("the app changes it");
        let status: String = w.scalar("select status from e_calendar_event where tenant_id = $1 and id = $2", event).await;
        assert_eq!(status, "Cancelled");
    });
}

#[test]
fn disconnect_removes_the_copies_only() {
    run(async {
        let w = World::new("sync-disconnect").await;
        w.provider.put("g-d", google_event("Theirs", 9));
        let cal = w.connect("work@example.test", true).await;
        w.settle().await;
        let own = ann_event(&w, "Ours", Some(cal), json!({})).await;
        w.settle().await;
        assert_eq!(w.copies(cal).await, 1);
        let deletes = w.provider.count("DELETE", "/events/");
        let done = w.k.invoke(&w.ann, Invocation::new("comms.calendar.disconnect", json!({"id": cal})).key("bye".to_string())).await.expect("disconnected");
        assert_eq!(done.result["removed"], json!(1));
        assert_eq!(w.copies(cal).await, 0);
        assert_eq!(w.links(cal).await, 0, "its links went with it");
        let kept: i64 = w.scalar("select count(*) from e_calendar_event where tenant_id = $1 and id = $2", own).await;
        assert_eq!(kept, 1, "Ferrum's own event stays, in another calendar");
        let synced: i64 = w.scalar("select count(*) from e_calendar where tenant_id = $1 and id = $2 and connection is not null", cal).await;
        assert_eq!(synced, 0, "kept in step no more");
        w.settle().await;
        let gone: i64 = w.scalar("select count(*) from e_calendar where tenant_id = $1 and id = $2", cal).await;
        assert_eq!(gone, 0, "and removed by its job after the commit");
        assert_eq!(w.provider.count("DELETE", "/events/"), deletes, "the provider is untouched");
        assert_eq!(w.provider.live().len(), 2);
    });
}

#[test]
fn the_busy_changed_event_names_the_owner_and_span() {
    run(async {
        let w = World::new("sync-told").await;
        let item = google_event("Flight", 40);
        let (start, end) = (item["start"]["dateTime"].as_str().unwrap().to_string(), item["end"]["dateTime"].as_str().unwrap().to_string());
        w.provider.put("g-f", item);
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        let payload: Value = w
            .scalar("select payload from outbox where tenant_id = $1 and topic = 'comms.calendar_busy_changed' and record_id = $2 order by id limit 1", cal)
            .await;
        assert_eq!(payload["owner"], json!(w.ann.email.to_lowercase()));
        let t = |v: &Value| chrono::DateTime::parse_from_rfc3339(v.as_str().unwrap()).unwrap().timestamp();
        assert!(t(&payload["from"]) <= t(&json!(start)) && t(&payload["to"]) >= t(&json!(end)), "{payload}");
        assert_eq!(payload.as_object().unwrap().len(), 3, "owner and span only");
        // Nothing changed there: no second event.
        w.sync(cal, "quiet").await;
        let n: i64 = w.scalar("select count(*) from outbox where tenant_id = $1 and topic = 'comms.calendar_busy_changed' and record_id = $2", cal).await;
        assert_eq!(n, 1);
    });
}

#[test]
fn busy_leaves_out_the_callers_own_record() {
    run(async {
        let w = World::new("sync-except").await;
        let cal = w.connect("work@example.test", false).await;
        w.settle().await;
        let booking = Uuid::now_v7();
        booked(&w, booking, &w.ann.email, &format!("booking:{booking}:event")).await.unwrap();
        let ask = |params: Value| w.app_call(&w.ann, Invocation::new("comms.calendar.busy", json!({"id": cal, "params": params})));
        let all = ask(json!({"from": at(0), "to": at(48)})).await.unwrap();
        assert_eq!(all.result["busy"].as_array().map(Vec::len), Some(1));
        let mine = ask(json!({"from": at(0), "to": at(48), "except_entity": "Booking"})).await.unwrap();
        assert_eq!(mine.result["busy"].as_array().map(Vec::len), Some(0), "the caller's own bookings do not block it");
        let other = ask(json!({"from": at(0), "to": at(48), "except_entity": "Booking", "except_id": Uuid::now_v7().to_string()})).await.unwrap();
        assert_eq!(other.result["busy"].as_array().map(Vec::len), Some(1), "only the record named is left out");
        let this = ask(json!({"from": at(0), "to": at(48), "except_entity": "Booking", "except_id": booking.to_string()})).await.unwrap();
        assert_eq!(this.result["busy"].as_array().map(Vec::len), Some(0));
    });
}

/// Google's and Microsoft's descriptions ship with a placeholder client id: until an administrator puts in their own,
/// nothing connects through it (a calendar kept in step, the provider's calendars listed, a mailbox by sign-in); with
/// theirs, it does.
#[test]
fn a_shipped_client_id_refuses_to_connect_until_an_administrator_puts_in_their_own() {
    run(async {
        let w = World::new("sync-shipped").await;
        let kit = kit().await;
        let file = format!("{}/docs/connectors/google.json", env!("CARGO_MANIFEST_DIR"));
        let shipped: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        let shipped_id = shipped["auth"]["provider"]["client_id"].clone();
        assert!(shipped_id.as_str().is_some_and(|id| id.starts_with("set-your-")), "{shipped_id}");
        let input = |client: &Value| -> ferrum_kernel::connections::ConnectionInput {
            let mut d = w.provider.description("google.json");
            d["auth"]["provider"]["client_id"] = client.clone();
            serde_json::from_value(json!({"name": "comms_google", "label": "Google Calendar and Gmail", "description": d,
                "secrets": {"client_secret": "cs-test"}, "enabled": true}))
            .unwrap()
        };
        kit.k.save_connection_def(&w.ws.admin, Some(w.connection), &input(&shipped_id)).await.unwrap();
        let values = json!({"calendar_name": "work", "connection": "comms_google", "remote_id": "work@example.test", "counts_busy": true});
        refused(
            w.k.invoke(&w.ann, Invocation::new("comms.calendar.create", json!({"values": values.clone()})).key("connect:shipped")).await,
            "invalid",
            "own client id",
        );
        refused(
            w.k.insert(&w.ann, "EmailAccount", obj(json!({"account_name": "Ann's", "email_address": "ann@gmail.example", "connection": "comms_google"}))).await,
            "invalid",
            "own client id",
        );
        let site = |path: &str| ferrum_kernel::SiteRequest {
            tenant: w.ws.tenant,
            user: Some(w.ann.clone()),
            method: "GET".into(),
            path: path.into(),
            query: serde_json::from_value(json!({"connection": "comms_google"})).unwrap(),
            headers: serde_json::Map::new(),
            body: vec![],
            client_ip: "127.0.0.1".into(),
        };
        refused(w.k.hooks.site("comms").unwrap().handle(&w.k, site("/calendar/outside")).await, "invalid", "own client id");
        assert_eq!(w.provider.count("GET", "/calendars"), 0, "the provider was never asked");
        // The administrator puts in the workspace's own: it connects.
        kit.k.save_connection_def(&w.ws.admin, Some(w.connection), &input(&json!("ferrum-test"))).await.unwrap();
        let made = w.k.invoke(&w.ann, Invocation::new("comms.calendar.create", json!({"values": values})).key("connect:own")).await;
        assert!(made.is_ok(), "{made:?}");
    });
}

/// I-6: an app's `comms.calendar.busy` for a person needs no right of that person on the calendar (the platform grants
/// the declared query to the app, N2); the answer is busy times only. The same person asking directly is refused.
#[test]
fn an_apps_busy_needs_no_right_on_the_calendar() {
    run(async {
        let w = World::new("sync-busy-app").await;
        let cal = w.connect("work@example.test", false).await;
        ann_event(&w, "Dentist", None, json!({"starts_at": at(3), "ends_at": at(4)})).await;
        let bob = w.ws.user("bob@sync-busy-app.test", &["Comms User"]).await;
        let inv = || Invocation::new("comms.calendar.busy", json!({"id": cal, "params": {"from": at(0), "to": at(24)}}));
        assert!(w.k.invoke(&bob, inv()).await.is_err(), "Bob may not read Ann's calendar himself");
        let answer = w.app_call(&bob, inv()).await.expect("the app asks for Bob");
        let spans = answer.result["busy"].as_array().cloned().unwrap_or_default();
        assert_eq!(spans.len(), 1, "{}", answer.result);
        assert_eq!(answer.result["owner"], json!(w.ann.email.to_lowercase()));
        let keys = |v: &Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&answer.result), ["busy", "owner"], "busy times only, never the events");
        assert_eq!(keys(&spans[0]), ["end", "start"]);
    });
}
