//! Recordings, voicemail's keeping, retention, erasure and dial-in (S14-15; design C2.5 "Recording", "Dial-in", C2.6).

use super::{CALLER, SECRET, T, obj, sip_event, uid};
use ferrum_kernel::Error;
use ferrum_kernel::vault::{New, Rule, Scope, Vault, Zeroizing};
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn all(t: &T, vault: &Vault, line: Uuid) {
    // The meeting engine's scratch bucket beside Egress: the stand-in answers its signed requests too.
    // SAFETY: the one test in this process.
    unsafe {
        std::env::set_var("FERRUM_MEET_RECORDINGS", "true");
        std::env::set_var("FERRUM_MEET_EGRESS_BUCKET", "calls");
        std::env::set_var("FERRUM_MEET_EGRESS_ENDPOINT", &t.lk.url);
        std::env::set_var("FERRUM_MEET_EGRESS_REGION", "eu-west-1");
    }
    for (name, value) in [("meet.egress_s3_key", "AKIDCALLS"), ("meet.egress_s3_secret", "calls-bucket-secret")] {
        let rule = Rule { reveal: true, hosts: vec!["127.0.0.1".into()], ..Default::default() };
        vault.set(&t.k, Scope::Installation, name, New::Value(Zeroizing::new(value.as_bytes().to_vec())), rule).await.unwrap();
    }
    let call = answered(t, "SCL_2").await;
    record_refused_when_never(t, line, call).await;
    told_required_without_notice(t, line, call).await;
    recording_deleted_after_retention(t, call).await;
    erasure_deletes_call_recordings(t).await;
    let meetings = dialin_line(t).await;
    pin_unique_per_line(t, meetings).await;
    dialin_rule_removed_after_meeting(t).await;
    invitation_carries_dial_in(t).await;
}

/// A call that came in and Ana answered.
async fn answered(t: &T, sip_call: &str) -> Uuid {
    let room = format!("{}-pc-_{CALLER}_{sip_call}", t.acme.simple());
    t.told(SECRET, &sip_event("participant_joined", &room, sip_call, "sip_caller", "active")).await.unwrap();
    let call: Uuid = t.scalar(t.acme, &format!("select id from e_phone_call where tenant_id = $1 and sip_call_id = '{sip_call}'")).await;
    t.k.run_action(&t.ana, "PhoneCall", call, "answer", json!({})).await.unwrap();
    call
}

/// A line that never records refuses Record, whoever asks.
async fn record_refused_when_never(t: &T, _line: Uuid, call: Uuid) {
    let r = t.k.run_action(&t.ana, "PhoneCall", call, "record", json!({"told": true})).await;
    assert!(matches!(&r, Err(Error::Invalid(m)) if m == "this line does not record calls"), "{r:?}");
    assert!(t.lk.saw("StartRoomCompositeEgress").is_empty());
}

/// When Asked with no notice to play (no Ingress): the person says they told the other party, or nothing is recorded;
/// what they said is kept on the call.
async fn told_required_without_notice(t: &T, line: Uuid, call: Uuid) {
    t.k.update(&t.mgr, "PhoneLine", line, obj(json!({"record_calls": "When Asked"})), None).await.unwrap();
    let r = t.k.run_action(&t.ana, "PhoneCall", call, "record", json!({"told": false})).await;
    assert!(matches!(&r, Err(Error::Validation(_) | Error::Invalid(_))), "{r:?}");
    assert!(t.k.run_action(&t.raj, "PhoneCall", call, "record", json!({"told": true})).await.is_err(), "only who answered");
    assert_eq!(t.k.run_action(&t.ana, "PhoneCall", call, "record", json!({"told": true})).await.unwrap(), json!({"queued": true}));
    t.jobs().await;
    let started = t.lk.saw("StartRoomCompositeEgress");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["audio_only"], json!(true));
    let out = &started[0]["file_outputs"][0];
    assert!(out["filepath"].as_str().unwrap().starts_with(&format!("calls/{}/{}/", t.acme.simple(), call.simple())), "{out}");
    assert_eq!((out["s3"]["bucket"].clone(), out["s3"]["access_key"].clone()), (json!("calls"), json!("AKIDCALLS")));
    let (recording, consent): (String, String) = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_as("select recording, consent from e_phone_call where tenant_id = $1 and id = $2")
            .bind(t.acme)
            .bind(call)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!((recording.as_str(), consent.as_str()), ("Recording", "ana@acme.test said they told them"));
}

/// The recording's file in the platform's files, and the call's.
async fn recording_file(t: &T, call: Uuid) -> Option<Uuid> {
    t.scalar(t.acme, &format!("select file_id from comms_recording where tenant_id = $1 and call_id = '{call}' order by started_at desc limit 1")).await
}

/// LiveKit says the recording is done: a job moves it into the platform's files (attached to the call) and deletes it
/// from the scratch bucket; it is kept for the line's days and heard as the call's file; once its time is over, upkeep
/// removes the file and the call says so.
async fn recording_deleted_after_retention(t: &T, call: Uuid) {
    let egress: String = t.scalar(t.acme, &format!("select egress_id from comms_recording where tenant_id = $1 and call_id = '{call}'")).await;
    let room = format!("{}-pc-_{CALLER}_SCL_2", t.acme.simple());
    t.told(SECRET, &json!({"event": "egress_ended", "id": "EV_eg", "egressInfo": {"egressId": egress, "roomName": room, "status": "EGRESS_COMPLETE"}}))
        .await
        .unwrap();
    let days: f64 = t
        .scalar(
            t.acme,
            &format!("select extract(epoch from delete_after - now())::float8 / 86400 from comms_recording where tenant_id = $1 and call_id = '{call}'"),
        )
        .await;
    assert!((89.9..=90.0).contains(&days), "the line keeps 90 days: {days}");
    let object: String = t.scalar(t.acme, &format!("select object_key from comms_recording where tenant_id = $1 and call_id = '{call}'")).await;
    assert_eq!(recording_file(t, call).await, None, "nothing kept before the job");
    t.jobs().await;
    let signed = |m: &str| t.lk.bucket(m).iter().any(|p| p.starts_with(&format!("/calls/{object}?")) && p.contains("X-Amz-Signature="));
    assert!(signed("GET") && signed("DELETE"), "read once and deleted from the scratch bucket: {:?}", t.lk.bucket("DELETE"));
    let file = recording_file(t, call).await.expect("the recording is a platform file");
    let (entity, record, left): (Option<String>, Option<Uuid>, Option<String>) = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_as(
            "select f.entity, f.record_id, r.object_key from file_object f join comms_recording r on r.tenant_id = f.tenant_id and r.file_id = f.id \
             where f.tenant_id = $1 and f.id = $2",
        )
        .bind(t.acme)
        .bind(file)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!((entity.as_deref(), record, left), (Some("PhoneCall"), Some(call), None), "attached to its call, nothing left in the bucket");
    let state: String = t.scalar(t.acme, &format!("select recording from e_phone_call where tenant_id = $1 and id = '{call}'")).await;
    assert_eq!(state, "Kept");
    // One file for the call.
    let files: i64 = t.scalar(t.acme, &format!("select count(*) from file_object where tenant_id = $1 and record_id = '{call}'")).await;
    assert_eq!(files, 1);
    let heard = t.k.hooks.site("comms").unwrap().handle(&t.k, site(t, &t.raj, &format!("/phone/calls/{call}/recording"))).await.unwrap();
    assert_eq!(heard.status, 200);
    assert!(heard.headers.iter().any(|(h, v)| h == ferrum_kernel::hooks::STREAM_FILE_HEADER && *v == file.to_string()), "{:?}", heard.headers);
    // Its days are over: upkeep removes the file.
    t.exec(t.acme, "update comms_recording set delete_after = now() - interval '1 minute' where tenant_id = $1 and kind = 'call'").await;
    ferrum_app_comms::phone_upkeep(&t.k, t.acme).await.unwrap();
    let gone: i64 = t.scalar(t.acme, &format!("select count(*) from file_object where tenant_id = $1 and id = '{file}'")).await;
    assert_eq!(gone, 0, "the file is removed");
    assert_eq!(recording_file(t, call).await, None);
    let state: String = t.scalar(t.acme, &format!("select recording from e_phone_call where tenant_id = $1 and id = '{call}'")).await;
    assert_eq!(state, "Deleted");
}

/// The other party asks to be erased, by their number: the calls forget it, and their recordings go at once.
async fn erasure_deletes_call_recordings(t: &T) {
    let call = answered(t, "SCL_3").await;
    t.k.run_action(&t.ana, "PhoneCall", call, "record", json!({"told": true})).await.unwrap();
    t.jobs().await;
    let egress: String = t.scalar(t.acme, &format!("select egress_id from comms_recording where tenant_id = $1 and call_id = '{call}'")).await;
    let room = format!("{}-pc-_{CALLER}_SCL_3", t.acme.simple());
    t.told(SECRET, &json!({"event": "egress_ended", "id": "EV_eg3", "egressInfo": {"egressId": egress, "roomName": room, "status": "EGRESS_COMPLETE"}}))
        .await
        .unwrap();
    t.jobs().await;
    let file = recording_file(t, call).await.expect("kept as a platform file");
    let person = ferrum_kernel::privacy::Person { email: "nobody@elsewhere.test".into(), phone: Some(CALLER.into()), ..Default::default() };
    t.k.erase_personal_data_of(&t.admin, &person, "they asked").await.unwrap();
    let number: Option<String> = t.scalar(t.acme, &format!("select other_number from e_phone_call where tenant_id = $1 and id = '{call}'")).await;
    assert_eq!(number, None);
    t.jobs().await;
    let gone: i64 = t.scalar(t.acme, &format!("select count(*) from file_object where tenant_id = $1 and id = '{file}'")).await;
    assert_eq!(gone, 0, "its file is removed after the erasure's commit");
    let left: i64 = t
        .scalar(
            t.acme,
            &format!("select count(*) from comms_recording where tenant_id = $1 and call_id = '{call}' and (object_key is not null or file_id is not null)"),
        )
        .await;
    assert_eq!(left, 0);
}

/// A Meetings line on the same trunk.
async fn dialin_line(t: &T) -> Uuid {
    let trunk: Uuid = t.scalar(t.acme, "select id from e_phone_trunk where tenant_id = $1").await;
    let line =
        t.k.insert(
            &t.mgr,
            "PhoneLine",
            obj(json!({"line_number": "+44 20 7946 0001", "label": "Dial-in", "trunk": trunk, "purpose": "Meetings", "enabled": true})),
        )
        .await
        .unwrap();
    t.k.run_action(&t.mgr, "PhoneTrunk", trunk, "sync", json!({})).await.unwrap();
    t.jobs().await;
    uid(&Value::Object(line))
}

fn meeting(t: &T, record: Uuid, hours: i64) -> ferrum_app_comms::meetings::NewMeeting<'static> {
    let start = chrono::Utc::now() + chrono::Duration::minutes(30);
    ferrum_app_comms::meetings::NewMeeting {
        entity: "Booking",
        record,
        title: "Consultation",
        starts_at: start,
        ends_at: start + chrono::Duration::hours(hours),
        host: t.ana.user,
    }
}

/// Each meeting gets its own PIN on the line; a PIN already given on the line is refused for another meeting.
async fn pin_unique_per_line(t: &T, line: Uuid) {
    for _ in 0..2 {
        ferrum_app_comms::meetings::create(&t.k, t.acme, meeting(t, Uuid::new_v4(), 1)).await.unwrap();
    }
    ferrum_app_comms::phone_upkeep(&t.k, t.acme).await.unwrap();
    let pins: Vec<String> = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_scalar("select pin from comms_dialin where tenant_id = $1 and line_id = $2 order by pin")
            .bind(t.acme)
            .bind(line)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(pins.len(), 2);
    assert_ne!(pins[0], pins[1]);
    assert!(pins.iter().all(|p| p.len() == 9 && p.bytes().all(|b| b.is_ascii_digit())));
    let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
    let again =
        sqlx::query("insert into comms_dialin (tenant_id, room, line_id, pin, expires_at) values ($1, 'another-room', $2, $3, now() + interval '1 hour')")
            .bind(t.acme)
            .bind(line)
            .bind(&pins[0])
            .execute(&mut *tx)
            .await;
    assert!(again.is_err(), "a PIN names one meeting on a line");
    drop(tx);
    let rules = t.lk.saw("CreateSIPDispatchRule");
    let direct: Vec<&Value> = rules.iter().filter(|r| r["rule"]["dispatch_rule_direct"].is_object()).collect();
    assert_eq!(direct.len(), 2);
    assert_eq!(direct[0]["trunk_ids"], json!(["ST_in"]));
    assert!(!rules.iter().any(|r| r["inbound_numbers"] == json!(["+442079460001"])), "a Meetings line takes no caller's rule");
}

/// When the meeting ends, its rule at the phone server and its PIN go.
async fn dialin_rule_removed_after_meeting(t: &T) {
    let made = ferrum_app_comms::meetings::create(&t.k, t.acme, meeting(t, Uuid::new_v4(), 2)).await.unwrap();
    ferrum_app_comms::phone_upkeep(&t.k, t.acme).await.unwrap();
    let room = format!("{}-room-{}", t.acme.simple(), made.id.simple());
    let rule: String = t.scalar(t.acme, &format!("select rule_id from comms_dialin where tenant_id = $1 and room = '{room}'")).await;
    let direct = t.lk.saw("CreateSIPDispatchRule");
    assert!(direct.iter().any(|r| r["rule"]["dispatch_rule_direct"]["room_name"] == json!(room)), "{direct:?}");
    ferrum_app_comms::meetings::end(&t.k, t.acme, made.id).await.unwrap();
    ferrum_app_comms::phone_upkeep(&t.k, t.acme).await.unwrap();
    assert!(t.lk.saw("DeleteSIPDispatchRule").iter().any(|r| r["sip_dispatch_rule_id"] == json!(rule)));
    let left: i64 = t.scalar(t.acme, &format!("select count(*) from comms_dialin where tenant_id = $1 and room = '{room}'")).await;
    assert_eq!(left, 0);
}

/// An event with its meeting here: once its PIN works, its outside guest gets the invitation again, carrying the number
/// and the PIN (the first invitation, sent before there was one, carries neither).
async fn invitation_carries_dial_in(t: &T) {
    let start = chrono::Utc::now() + chrono::Duration::hours(2);
    let values = json!({"subject": "Review", "starts_at": start.to_rfc3339(), "ends_at": (start + chrono::Duration::hours(1)).to_rfc3339(),
                        "attendees": [{"email": "guest@partner.test"}]});
    let event = uid(&Value::Object(t.k.insert(&t.ana, "CalendarEvent", obj(values)).await.unwrap()));
    t.exec(t.acme, &format!("update e_calendar_event set meeting_link = 'https://acme.test/meet/event/{event}' where tenant_id = $1 and id = '{event}'")).await;
    let mail = |n: i64| {
        format!(
            "select content from e_communication where tenant_id = $1 and reference_id = '{event}' and recipients = 'guest@partner.test' \
             order by created_at desc, id desc offset {n} limit 1"
        )
    };
    let first: String = t.scalar(t.acme, &mail(0)).await;
    assert!(!first.contains("Dial in"), "{first}");
    ferrum_app_comms::phone_upkeep(&t.k, t.acme).await.unwrap();
    t.jobs().await;
    let room = format!("{}-event-{}", t.acme.simple(), event.simple());
    let pin: String = t.scalar(t.acme, &format!("select pin from comms_dialin where tenant_id = $1 and room = '{room}' and rule_id is not null")).await;
    let number: String = t.scalar(t.acme, "select line_number from e_phone_line where tenant_id = $1 and purpose = 'Meetings'").await;
    let again: String = t.scalar(t.acme, &mail(0)).await;
    assert!(again.contains(&format!("Dial in: {number} PIN {pin}#")), "{again}");
}

fn site(t: &T, who: &ferrum_kernel::Ctx, path: &str) -> ferrum_kernel::SiteRequest {
    ferrum_kernel::SiteRequest {
        tenant: t.acme,
        user: Some(who.clone()),
        method: "GET".into(),
        path: path.into(),
        query: serde_json::Map::new(),
        headers: serde_json::Map::new(),
        body: vec![],
        client_ip: "127.0.0.1".into(),
    }
}
