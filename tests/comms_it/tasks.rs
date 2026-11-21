//! A person's own tasks in Calendar (comms-14): made, completed, reopened and deleted through the entity's operations,
//! seen by their owner alone, reminding once per due time.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

async fn op(k: &Kernel, who: &Ctx, cap: &str, input: Value, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(format!("comms.calendar_task.{cap}"), input).key(key.to_string())).await
}

fn iso(d: chrono::DateTime<chrono::Utc>) -> String {
    d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(super) async fn calendar_tasks(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    let (k, alice, bob, dave) = (&t.k, &users["alice"], &users["bob"], &users["dave"]);
    let create = |who: &Ctx, values: Value, key: &str| {
        let (who, key) = (who.clone(), key.to_string());
        async move { op(k, &who, "create", json!({"values": values}), &key).await }
    };
    let count = |like: &'static str| async move {
        t.scalar::<i64>(&format!("select count(*) from e_calendar_task where tenant_id = $1 and subject like '{like}' and ($2::uuid is null or true)"), None)
            .await
    };
    let now = chrono::Utc::now();

    // a_person_makes_completes_reopens_and_deletes_a_task
    let made = create(
        alice,
        json!({"subject": "Ring the printer", "notes": "before noon", "due_at": iso(now + chrono::Duration::days(2)), "owner": "bob@acme.test"}),
        "task-1",
    )
    .await
    .unwrap();
    let id = uid(&made.result);
    let stored = k.get(alice, "CalendarTask", id, false).await.unwrap();
    assert_eq!((stored["owner"].clone(), stored["status"].clone()), (json!("alice@acme.test"), json!("Open")), "the owner is the caller, whatever was sent");
    assert!(stored["ical_uid"].as_str().is_some_and(|u| u.ends_with("@ferrum")));
    assert!(create(alice, json!({"subject": "Ring the printer", "notes": "before noon"}), "task-1").await.unwrap().repeated);
    let done = op(k, alice, "update", json!({"id": id, "values": {"status": "Done"}}), "task-done").await.unwrap();
    assert!(done.result["completed_at"].is_string(), "{:?}", done.result);
    let reopened = op(k, alice, "update", json!({"id": id, "values": {"status": "Open"}}), "task-reopen").await.unwrap();
    assert!(reopened.result["completed_at"].is_null(), "{:?}", reopened.result);

    // a_task_belongs_to_whoever_made_it_and_nobody_else_sees_it
    refused(k.get(bob, "CalendarTask", id, false).await, "not found");
    refused(op(k, bob, "update", json!({"id": id, "values": {"subject": "mine now"}}), "bob-update").await, "not found");
    refused(op(k, bob, "delete", json!({"id": id}), "bob-delete").await, "not found");
    refused(create(dave, json!({"subject": "no role"}), "dave-task").await, "forbidden");
    let theirs = t.call(Some(bob), "GET", "/calendar/tasks", &[], Value::Null).await.unwrap();
    assert!(!theirs.to_string().contains("Ring the printer"), "{theirs}");
    let mine = t.call(Some(alice), "GET", "/calendar/tasks", &[], Value::Null).await.unwrap();
    assert!(mine["tasks"].as_array().unwrap().iter().any(|x| uid(x) == id));
    refused(t.call(Some(dave), "GET", "/calendar/tasks", &[], Value::Null).await, "forbidden");

    // a_reminder_needs_a_due_time
    refused(create(alice, json!({"subject": "No time", "remind_minutes_before": 10}), "no-time").await, "invalid");

    // a_task_points_only_at_a_record_its_owner_can_read
    let event = uid(&Value::Object(
        k.insert(alice, "CalendarEvent", obj(json!({"subject": "Printer visit", "starts_at": iso(now + chrono::Duration::days(1)), "ends_at": iso(now + chrono::Duration::days(1) + chrono::Duration::hours(1))})))
            .await
            .unwrap(),
    ));
    let linked = create(alice, json!({"subject": "Prepare for the visit", "reference_entity": "CalendarEvent", "reference_id": event.to_string()}), "linked")
        .await
        .unwrap();
    assert_eq!(linked.result["reference_id"], json!(event.to_string()));
    refused(create(bob, json!({"subject": "Peek", "reference_entity": "CalendarEvent", "reference_id": event.to_string()}), "peek").await, "invalid");
    refused(
        create(alice, json!({"subject": "Lost", "reference_entity": "CalendarEvent", "reference_id": Uuid::new_v4().to_string()}), "lost").await,
        "invalid",
    );
    refused(create(alice, json!({"subject": "Half", "reference_entity": "CalendarEvent"}), "half").await, "invalid");
    refused(create(alice, json!({"subject": "Nowhere", "reference_entity": "NoSuchThing", "reference_id": event.to_string()}), "nowhere").await, "invalid");

    // a_due_task_reminds_once: run upkeep twice, and twice at once
    let due = create(alice, json!({"subject": "Pay the courier", "due_at": iso(now + chrono::Duration::minutes(20)), "remind_minutes_before": 60}), "due")
        .await
        .unwrap();
    let due_id = uid(&due.result);
    let imap = FakeImap::default();
    t.maintenance(&imap).await;
    t.maintenance(&imap).await;
    tokio::join!(t.maintenance(&imap), t.maintenance(&imap));
    assert_eq!(t.notifications(alice, "Task due: Pay the courier").await, 1, "one notification for one due time");
    let kind: String = t
        .scalar(
            "select reference_entity from notification where tenant_id = $1 and title = 'Task due: Pay the courier' and ($2::uuid is null or true) limit 1",
            None,
        )
        .await;
    assert_eq!(kind, "CalendarTask");
    assert_eq!(t.notifications(bob, "Task due: %").await, 0, "only the owner is told");

    // moving_the_due_time_reminds_again
    op(k, alice, "update", json!({"id": due_id, "values": {"due_at": iso(now + chrono::Duration::minutes(30))}}), "move-due").await.unwrap();
    t.maintenance(&imap).await;
    assert_eq!(t.notifications(alice, "Task due: Pay the courier").await, 2);

    // a_done_task_does_not_remind
    let finished = create(
        alice,
        json!({"subject": "Already finished", "due_at": iso(now + chrono::Duration::minutes(10)), "remind_minutes_before": 30, "status": "Done"}),
        "finished",
    )
    .await
    .unwrap();
    let _ = finished;
    t.maintenance(&imap).await;
    assert_eq!(t.notifications(alice, "Task due: Already finished").await, 0);
    // ... nor one whose time passed long ago
    create(alice, json!({"subject": "Long past", "due_at": iso(now - chrono::Duration::hours(3)), "remind_minutes_before": 30}), "past").await.unwrap();
    t.maintenance(&imap).await;
    assert_eq!(t.notifications(alice, "Task due: Long past").await, 0);

    // the_list_shows_open_tasks_by_due_time
    create(alice, json!({"subject": "Sooner", "due_at": iso(now + chrono::Duration::hours(5))}), "sooner").await.unwrap();
    create(alice, json!({"subject": "Whenever"}), "whenever").await.unwrap();
    let open = t.call(Some(alice), "GET", "/calendar/tasks", &[("status", "Open")], Value::Null).await.unwrap();
    let order: Vec<String> = open["tasks"].as_array().unwrap().iter().map(|x| x["subject"].as_str().unwrap().to_string()).collect();
    let at = |name: &str| order.iter().position(|s| s == name).unwrap_or_else(|| panic!("{name} in {order:?}"));
    assert!(at("Pay the courier") < at("Sooner") && at("Sooner") < at("Ring the printer"), "{order:?}");
    assert!(at("Ring the printer") < at("Whenever"), "tasks with no due time are last: {order:?}");
    assert!(!order.contains(&"Already finished".to_string()));
    let finished_list = t.call(Some(alice), "GET", "/calendar/tasks", &[("status", "Done")], Value::Null).await.unwrap();
    assert!(finished_list.to_string().contains("Already finished"));
    refused(t.call(Some(alice), "GET", "/calendar/tasks", &[("status", "Maybe")], Value::Null).await, "invalid");
    assert_eq!(count("Whenever").await, 1);

    // deleting
    assert_eq!(op(k, alice, "delete", json!({"id": id}), "task-delete").await.unwrap().result["deleted"], json!(true));
    refused(k.get(alice, "CalendarTask", id, false).await, "not found");

    // erasing_a_person_takes_their_tasks
    let ivan = k.create_user(admin, "ivan@acme.test", "Ivan Gone", Some(PASSWORD), &["Comms User".to_string()], false).await.expect("user");
    let ivan = k.load_ctx(t.tenant, ivan, None, "it".into()).await.unwrap();
    create(&ivan, json!({"subject": "Ivan's private errand", "notes": "his own words"}), "ivan-1").await.unwrap();
    assert!(k.personal_data(admin, "ivan@acme.test").await.unwrap().to_string().contains("Ivan's private errand"), "in his copy");
    k.erase_personal_data(admin, "ivan@acme.test", "Request 14").await.unwrap();
    assert_eq!(count("Ivan%").await, 0, "his tasks are emptied of their words");
}
