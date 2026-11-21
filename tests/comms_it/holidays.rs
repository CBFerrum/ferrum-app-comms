//! Holiday calendars the workspace offers (comms-15): kept by a Comms Manager, added by anyone in Comms in one press.

use super::*;
use ferrum_app_comms::subscribe;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn press(k: &Kernel, who: &Ctx, entry: Uuid, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new("comms.holiday_calendar.subscribe", json!({"id": entry})).key(key.to_string())).await
}

pub(super) async fn holiday_calendars(t: &T, users: &HashMap<String, Ctx>) {
    let (k, mgr, alice, bob) = (&t.k, &users["mgr"], &users["alice"], &users["bob"]);
    let mine = |who: &Ctx, entry: Uuid| {
        let who = who.clone();
        async move {
            t.scalar::<i64>(
                &format!(
                    "select count(*) from e_calendar where tenant_id = $1 and owner = '{}' and holiday_calendar = '{entry}' and ($2::uuid is null or true)",
                    who.email.to_lowercase()
                ),
                None,
            )
            .await
        }
    };

    // a_manager_adds_a_holiday_calendar_and_a_member_cannot
    let entry = uid(&Value::Object(
        k.insert(
            mgr,
            "HolidayCalendar",
            obj(json!({"region": "Utopia", "address": "webcal://holidays.example.invalid/utopia.ics", "publisher": "The Utopian Office"})),
        )
        .await
        .unwrap(),
    ));
    let stored = k.get(mgr, "HolidayCalendar", entry, false).await.unwrap();
    assert_eq!(stored["address"], json!("https://holidays.example.invalid/utopia.ics"), "webcal:// is read as https://");
    refused(k.insert(alice, "HolidayCalendar", obj(json!({"region": "Mine", "address": "https://h.example.invalid/x.ics"}))).await, "forbidden");
    refused(k.update(alice, "HolidayCalendar", entry, obj(json!({"enabled": false})), None).await, "forbidden");
    refused(k.delete(alice, "HolidayCalendar", entry, None).await, "forbidden");
    assert!(k.get(alice, "HolidayCalendar", entry, false).await.is_ok(), "any member reads the list");

    // an_address_with_a_password_or_without_https_is_refused
    for (i, bad) in
        ["https://user:pw@h.example.invalid/x.ics", "http://h.example.invalid/x.ics", "ftp://h.example.invalid/x.ics", "not an address"].iter().enumerate()
    {
        refused(k.insert(mgr, "HolidayCalendar", obj(json!({"region": format!("Bad {i}"), "address": bad}))).await, "invalid");
    }
    refused(k.insert(mgr, "HolidayCalendar", obj(json!({"region": "Utopia", "address": "https://other.example.invalid/x.ics"}))).await, "conflict");

    // one_press_subscribes_and_upkeep_brings_the_days
    let first = press(k, alice, entry, "hol-1").await.unwrap();
    assert_eq!(first.result["entity"], json!("Calendar"));
    let cal = uid(&first.result);
    assert_eq!(first.result["name"], json!("Utopia"));
    assert_eq!(mine(alice, entry).await, 1);
    let waiting: String = t.scalar("select fetch_result from e_calendar where tenant_id = $1 and id = $2", Some(cal)).await;
    assert_eq!(waiting, "Waiting for its first fetch");
    assert_eq!(
        t.scalar::<i64>("select count(*) from e_calendar_event where tenant_id = $1 and calendar = $2", Some(cal)).await,
        0,
        "no days before the first fetch"
    );
    let listed = t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await;
    let row = listed["calendars"].as_array().unwrap().iter().find(|c| c["id"] == json!(cal.to_string())).unwrap().clone();
    assert_eq!((row["subscription"]["label"].clone(), row["subscription"]["holiday"].clone()), (json!("holidays.example.invalid"), json!(entry.to_string())));
    assert!(!listed.to_string().contains("utopia.ics"), "the address is not shown again: {listed}");
    assert_eq!(
        t.secret("Calendar", cal, "feed_url").await.as_deref(),
        Some("https://holidays.example.invalid/utopia.ics"),
        "kept in the person's own secret field"
    );
    // Upkeep tries it (the address does not exist: the failure is the subscription's own status, and nothing else stops).
    t.maintenance(&FakeImap::default()).await;
    let after: (String, i32) = {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let row = sqlx::query_as("select coalesce(fetch_result, ''), coalesce(fetch_failures, 0) from e_calendar where tenant_id = $1 and id = $2")
            .bind(t.tenant)
            .bind(cal)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        row
    };
    assert_ne!(after.0, "Waiting for its first fetch", "upkeep took it up: {after:?}");
    // The days come from the feed once it answers (a stand-in on this machine stands for the published address).
    let (feed, url) = Feed::start().await;
    feed.set(
        200,
        &[("content-type", "text/calendar")],
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u1\r\nDTSTART;VALUE=DATE:20270401\r\nDTEND;VALUE=DATE:20270402\r\nSUMMARY:Utopia Day\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    k.update(&sys, "Calendar", cal, obj(json!({"feed_url": url})), None).await.unwrap();
    subscribe::refresh(k, t.tenant, cal, true).await.unwrap().expect("the stand-in's feed is read");
    let seen = t.ok(alice, "GET", "/calendar/events", &[("from", "2027-04-01"), ("to", "2027-04-30")], Value::Null).await;
    assert!(seen["occurrences"].as_array().unwrap().iter().any(|o| o["subject"] == json!("Utopia Day") && o["calendar"] == json!(cal.to_string())), "{seen}");

    // a_second_press_and_two_at_once_make_one_subscription
    let again = press(k, alice, entry, "hol-2").await.unwrap();
    assert_eq!(uid(&again.result), cal, "a second press answers the first's calendar");
    assert!(press(k, alice, entry, "hol-1").await.unwrap().repeated);
    let (a, b) = tokio::join!(press(k, bob, entry, "bob-a"), press(k, bob, entry, "bob-b"));
    assert_eq!(uid(&a.unwrap().result), uid(&b.unwrap().result), "two presses at once make one calendar");
    assert_eq!(mine(bob, entry).await, 1);

    // a_disabled_entry_cannot_be_added
    k.update(mgr, "HolidayCalendar", entry, obj(json!({"enabled": false})), None).await.unwrap();
    let carol = &users["carol"];
    assert!(press(k, carol, entry, "carol-1").await.is_err(), "a disabled entry is not offered");
    assert_eq!(mine(carol, entry).await, 0);

    // removing_the_entry_keeps_peoples_subscriptions
    k.delete(mgr, "HolidayCalendar", entry, None).await.unwrap();
    let kept: i64 =
        t.scalar("select count(*) from e_calendar where tenant_id = $1 and id = $2 and is_subscription and holiday_calendar is null", Some(cal)).await;
    assert_eq!(kept, 1, "the subscription stays, no longer tied to the entry");
}
