//! The waiting room (comms-8) and breakout rooms (comms-10), as sections of the scenario: they run after `meet_hosts`,
//! with the meeting server's stand-in (`Egress`) answering and recording what Comms sends it.

use super::*;
use ferrum_kernel::capability::{Invocation, Receipt};

fn b64(v: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v)
}

/// A pass's claims.
fn claims(jwt: &str) -> Value {
    serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(jwt.split('.').nth(1).unwrap()).unwrap()).unwrap()
}

/// `comms.meeting.{action}` as `who`, under `key`.
async fn control(k: &Kernel, who: &Ctx, action: &str, meeting: Uuid, params: Value, key: &str) -> Result<Receipt, Error> {
    k.invoke(who, Invocation::new(format!("comms.meeting.{action}"), json!({"id": meeting, "params": params})).key(key.to_string())).await
}

/// The public guest route from one address (the limits count per address).
async fn guest_from(t: &T, ip: &str, path: &str, body: Value) -> Result<Value, Error> {
    let mut req = t.request(None, "POST", path, &[], body.to_string().into_bytes(), "application/json");
    req.client_ip = ip.into();
    let r = t.raw(req).await?;
    assert!(r.status < 300, "{path}: {}", String::from_utf8_lossy(&r.body));
    Ok(serde_json::from_slice(&r.body).unwrap_or(Value::Null))
}

/// A room whose host is `host`, with the meeting record made (the host joined) and a guest link: its id, the record, the
/// link's token.
async fn room_with_link(t: &T, host: &Ctx, title: &str) -> (Uuid, Uuid, String) {
    let room = uid(&t.ok(host, "POST", "/meet/rooms", &[], json!({"title": title})).await);
    let path = t.ok(host, "POST", &format!("/meet/room/{room}/guest-link"), &[], Value::Null).await["guest_path"].as_str().unwrap().to_string();
    let joined = t.ok(host, "POST", &format!("/meet/room/{room}/token"), &[], Value::Null).await;
    (room, joined["meeting"].as_str().unwrap().parse().unwrap(), path.rsplit('/').next().unwrap().to_string())
}

pub(super) async fn meet_lobby(t: &T, users: &HashMap<String, Ctx>) {
    let (k, alice, bob, dave) = (&t.k, &users["alice"], &users["bob"], &users["dave"]);
    let (room, meeting, link) = room_with_link(t, alice, "Open house").await;
    let room_name = format!("{}-room-{}", t.tenant.simple(), room.simple());
    let knock = |ip: &'static str, body: Value| async move { guest_from(t, ip, "/meet/guest", body).await };
    let knocks = |who: &Ctx| {
        let path = format!("/meet/room/{room}/knocks");
        let who = who.clone();
        async move { t.call(Some(&who), "GET", &path, &[], Value::Null).await }
    };

    // with_the_lobby_off_a_guest_joins_as_before
    let sam = knock("203.0.113.10", json!({"token": link, "name": "Sam"})).await.unwrap();
    assert_eq!(claims(sam["token"].as_str().unwrap())["video"]["room"], json!(room_name), "{sam}");

    // the_switch_is_set_by_its_operation_only, by a host only
    k.update(alice, "Meeting", meeting, obj(json!({"lobby": "Guests"})), None).await.ok();
    assert_eq!(
        t.scalar::<Option<String>>("select lobby from e_meeting where tenant_id = $1 and id = $2", Some(meeting)).await.unwrap_or_default(),
        "Off",
        "a plain edit does not set it (the column keeps its default)"
    );
    for (who, key) in [(bob, "bob-lobby"), (dave, "dave-lobby")] {
        refused(control(k, who, "set_lobby", meeting, json!({"mode": "Guests"}), key).await, "forbidden");
    }
    refused(control(k, alice, "set_lobby", meeting, json!({"mode": "Everyone"}), "bad-mode").await, "invalid");
    let on = control(k, alice, "set_lobby", meeting, json!({"mode": "Guests"}), "lobby-on").await.unwrap();
    assert_eq!(on.result, json!({"lobby": "Guests"}));
    assert_eq!(t.ok(bob, "POST", &format!("/meet/room/{room}/token"), &[], Value::Null).await["lobby"], json!("Guests"), "the token answer tells it");

    // a_guest_gets_no_pass_until_a_host_admits_them
    let first = knock("203.0.113.11", json!({"token": link, "name": "Sam"})).await.unwrap();
    assert_eq!(first["waiting"], json!(true), "{first}");
    assert!(first.get("token").is_none(), "no pass while waiting: {first}");
    let held = first["knock"].as_str().unwrap().to_string();
    assert_eq!((first["title"].clone(), first["name"].clone()), (json!("Open house"), json!("Sam")));
    let again = knock("203.0.113.11", json!({"token": link, "name": "Sam", "knock": held})).await.unwrap();
    assert_eq!((again["waiting"].clone(), again.get("token").is_none()), (json!(true), true), "{again}");
    // only_a_host_sees_and_decides_who_waits
    let waiting = knocks(alice).await.unwrap();
    assert_eq!(waiting["knocks"].as_array().unwrap().len(), 1, "{waiting}");
    assert_eq!(waiting["knocks"][0]["name"], json!("Sam"));
    let id = waiting["knocks"][0]["id"].as_str().unwrap().to_string();
    assert!(!waiting.to_string().contains(held.split('.').nth(1).unwrap()), "the secret is never listed");
    refused(knocks(bob).await, "forbidden");
    refused(knocks(dave).await, "forbidden");
    for (who, key) in [(bob, "bob-admit"), (dave, "dave-admit")] {
        refused(control(k, who, "admit", meeting, json!({"knock": id}), key).await, "forbidden");
        refused(control(k, who, "refuse", meeting, json!({"knock": id}), &format!("{key}-r")).await, "forbidden");
    }
    assert_eq!(
        knock("203.0.113.11", json!({"token": link, "name": "Sam", "knock": held})).await.unwrap()["waiting"],
        json!(true),
        "still waiting after a refused admit"
    );
    let admitted = control(k, alice, "admit", meeting, json!({"knock": id}), "admit-1").await.unwrap();
    assert_eq!(admitted.result, json!({"knock": id, "state": "admitted"}));
    let pass = knock("203.0.113.11", json!({"token": link, "name": "Sam", "knock": held})).await.unwrap();
    assert_eq!(claims(pass["token"].as_str().unwrap())["video"]["room"], json!(room_name), "{pass}");

    // an_admission_gives_one_pass
    refused(knock("203.0.113.11", json!({"token": link, "name": "Sam", "knock": held})).await, "not found");
    let two = knock("203.0.113.12", json!({"token": link, "name": "Ann"})).await.unwrap();
    let two_knock = two["knock"].as_str().unwrap().to_string();
    let two_id: String =
        t.scalar::<Uuid>("select id from comms_meeting_knock where tenant_id = $1 and name = 'Ann' and ($2::uuid is null or true)", None).await.to_string();
    control(k, alice, "admit", meeting, json!({"knock": two_id}), "admit-2").await.unwrap();
    let (a, b) = tokio::join!(
        knock("203.0.113.12", json!({"token": link, "name": "Ann", "knock": two_knock})),
        knock("203.0.113.12", json!({"token": link, "name": "Ann", "knock": two_knock}))
    );
    assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|x| **x).count(), 1, "one pass for one admission: {a:?} {b:?}");

    // a_refused_guest_is_told_so_and_gets_no_pass
    let three = knock("203.0.113.13", json!({"token": link, "name": "Rex"})).await.unwrap();
    let three_knock = three["knock"].as_str().unwrap().to_string();
    let three_id: String =
        t.scalar::<Uuid>("select id from comms_meeting_knock where tenant_id = $1 and name = 'Rex' and ($2::uuid is null or true)", None).await.to_string();
    assert_eq!(
        control(k, alice, "refuse", meeting, json!({"knock": three_id}), "refuse-1").await.unwrap().result,
        json!({"knock": three_id, "state": "refused"})
    );
    refused(knock("203.0.113.13", json!({"token": link, "name": "Rex", "knock": three_knock})).await, "forbidden");
    refused(control(k, alice, "admit", meeting, json!({"knock": three_id}), "admit-after-refuse").await, "conflict");
    assert_eq!(
        control(k, alice, "refuse", meeting, json!({"knock": three_id}), "refuse-again").await.unwrap().result["state"],
        json!("refused"),
        "the same decision again is the answer"
    );

    // admit_and_refuse_at_once_decide_once
    knock("203.0.113.14", json!({"token": link, "name": "Kit"})).await.unwrap();
    let kit: String =
        t.scalar::<Uuid>("select id from comms_meeting_knock where tenant_id = $1 and name = 'Kit' and ($2::uuid is null or true)", None).await.to_string();
    let (x, y) = tokio::join!(
        control(k, alice, "admit", meeting, json!({"knock": kit}), "race-admit"),
        control(k, alice, "refuse", meeting, json!({"knock": kit}), "race-refuse")
    );
    assert_eq!([x.is_ok(), y.is_ok()].iter().filter(|r| **r).count(), 1, "one decision: {x:?} {y:?}");
    let state: String = t.scalar("select state from comms_meeting_knock where tenant_id = $1 and name = 'Kit' and ($2::uuid is null or true)", None).await;
    assert_eq!(state == "admitted", x.is_ok(), "the stored decision is the one that won");

    // a_wrong_knock_secret_gets_nothing
    let (id_part, _) = held.split_once('.').unwrap();
    for bad in [format!("{id_part}.{}", "x".repeat(43)), "nonsense".to_string(), format!("{}.{}", Uuid::new_v4().simple(), "y".repeat(43)), String::new()] {
        let r = knock("203.0.113.15", json!({"token": link, "name": "Sam", "knock": bad})).await;
        // An empty knock is a new knock; anything else is turned away alike.
        if bad.is_empty() { assert_eq!(r.unwrap()["waiting"], json!(true)) } else { refused(r, "not found") }
    }

    // a_knock_expires_after_ten_minutes
    let old = knock("203.0.113.16", json!({"token": link, "name": "Old"})).await.unwrap();
    t.exec(
        "update comms_meeting_knock set created_at = now() - interval '11 minutes' where tenant_id = $1 and name = 'Old' and ($2::uuid is null or true)",
        None,
    )
    .await;
    assert!(!knocks(alice).await.unwrap().to_string().contains("Old"), "an expired knock is not listed");
    refused(knock("203.0.113.16", json!({"token": link, "name": "Old", "knock": old["knock"]})).await, "not found");
    assert_eq!(
        t.scalar::<i64>("select count(*) from comms_meeting_knock where tenant_id = $1 and name = 'Old' and ($2::uuid is null or true)", None).await,
        0,
        "and it is gone"
    );

    // a_knock_of_another_meeting_is_not_found
    let (other, other_meeting, other_link) = room_with_link(t, alice, "Other house").await;
    control(k, alice, "set_lobby", other_meeting, json!({"mode": "Guests"}), "lobby-other").await.unwrap();
    let theirs = knock("203.0.113.17", json!({"token": other_link, "name": "Zed"})).await.unwrap();
    let zed: String =
        t.scalar::<Uuid>("select id from comms_meeting_knock where tenant_id = $1 and name = 'Zed' and ($2::uuid is null or true)", None).await.to_string();
    refused(knock("203.0.113.17", json!({"token": link, "name": "Zed", "knock": theirs["knock"]})).await, "not found");
    refused(control(k, alice, "admit", meeting, json!({"knock": zed}), "wrong-room").await, "not found");
    assert!(!knocks(alice).await.unwrap().to_string().contains("Zed"));
    let _ = other;

    // members_are_not_held
    assert!(t.ok(bob, "POST", &format!("/meet/room/{room}/token"), &[], Value::Null).await["token"].is_string());

    // turning_it_off_admits_nobody_by_itself
    let late = knock("203.0.113.18", json!({"token": link, "name": "Lee"})).await.unwrap();
    control(k, alice, "set_lobby", meeting, json!({"mode": "Off"}), "lobby-off").await.unwrap();
    assert_eq!(
        knock("203.0.113.18", json!({"token": link, "name": "Lee", "knock": late["knock"]})).await.unwrap()["waiting"],
        json!(true),
        "who waited keeps waiting"
    );
    assert!(knock("203.0.113.19", json!({"token": link, "name": "New"})).await.unwrap()["token"].is_string(), "a new guest is not held");
    control(k, alice, "set_lobby", meeting, json!({"mode": "Guests"}), "lobby-on-again").await.unwrap();

    // at_most_fifty_wait_for_one_room
    t.exec(
        &format!(
            "insert into comms_meeting_knock (tenant_id, id, room, name, secret_digest) select $1, gen_random_uuid(), '{room_name}', 'w' || g, 'x' from generate_series(1, 50) g where $2::uuid is null or true"
        ),
        None,
    )
    .await;
    assert!(matches!(knock("203.0.113.20", json!({"token": link, "name": "Late"})).await, Err(Error::Unavailable(_))));
    t.exec(&format!("delete from comms_meeting_knock where tenant_id = $1 and room = '{room_name}' and name like 'w%' and ($2::uuid is null or true)"), None)
        .await;

    // more_than_ten_knocks_a_minute_from_one_address_are_refused
    let mut last = Ok(Value::Null);
    for i in 0..11 {
        last = knock("203.0.113.99", json!({"token": link, "name": format!("Flood {i}")})).await;
        if i < 10 {
            assert!(last.is_ok(), "{i}: {last:?}");
        }
    }
    assert!(matches!(last, Err(Error::TooManyRequests(_))), "{last:?}");
    t.exec(
        &format!("delete from comms_meeting_knock where tenant_id = $1 and room = '{room_name}' and name like 'Flood%' and ($2::uuid is null or true)"),
        None,
    )
    .await;

    // an_event_guest_and_an_apps_meeting_guest_wait_alike (the three link shapes share the gate)
    let app_meeting = {
        use ferrum_app_comms::meetings as m;
        let start = chrono::Utc::now() + chrono::Duration::minutes(5);
        let made = m::create(
            k,
            t.tenant,
            m::NewMeeting {
                entity: "Booking",
                record: Uuid::new_v4(),
                title: "Fitting",
                starts_at: start,
                ends_at: start + chrono::Duration::hours(1),
                host: alice.user,
            },
        )
        .await
        .unwrap();
        let guest = m::guest_link(k, t.tenant, made.id, "Gus Guest", "gus@mail.test").await.unwrap();
        (made.id, guest.url.rsplit('/').next().unwrap().to_string())
    };
    let record = t.ok(alice, "POST", &format!("/meet/room/{}/token", app_meeting.0), &[], Value::Null).await["meeting"].as_str().unwrap().parse().unwrap();
    control(k, alice, "set_lobby", record, json!({"mode": "Guests"}), "lobby-app").await.unwrap();
    let held = knock("203.0.113.21", json!({"token": app_meeting.1})).await.unwrap();
    assert_eq!((held["waiting"].clone(), held.get("token").is_none()), (json!(true), true), "{held}");
    control(k, alice, "set_lobby", record, json!({"mode": "Off"}), "lobby-app-off").await.unwrap();
}

/// What the meeting server was sent, by method, bodies only.
fn sent(livekit: &Egress, method: &str) -> Vec<Value> {
    livekit.calls.lock().unwrap().iter().filter(|(p, _, _)| p.ends_with(method)).map(|(_, _, b)| b.clone()).collect()
}

pub(super) async fn meet_breakouts(t: &T, users: &HashMap<String, Ctx>, livekit: &Egress) {
    let (k, alice, bob, carol, mgr) = (&t.k, &users["alice"], &users["bob"], &users["carol"], &users["mgr"]);
    let run = || async { while t.k.run_jobs_once(4).await.unwrap() > 0 {} };
    let (room, meeting, link) = room_with_link(t, alice, "Workshop").await;
    let main = format!("{}-room-{}", t.tenant.simple(), room.simple());
    let token = |who: &Ctx, body: Value| {
        let who = who.clone();
        async move { t.call(Some(&who), "POST", &format!("/meet/room/{room}/breakout/token"), &[], body).await }
    };
    let state = |who: &Ctx| {
        let who = who.clone();
        async move { t.call(Some(&who), "GET", &format!("/meet/room/{room}/breakouts"), &[], Value::Null).await }
    };
    for who in [bob, carol, mgr] {
        t.ok(who, "POST", &format!("/meet/room/{room}/token"), &[], Value::Null).await;
    }
    let plan = json!({"rooms": 3, "seats": json!({ bob.user.simple().to_string(): 2 }).to_string(), "self_select": false});

    // only_a_host_opens_closes_and_broadcasts
    for (action, params) in [("open_breakouts", plan.clone()), ("close_breakouts", json!({})), ("broadcast", json!({"text": "hello"}))] {
        refused(control(k, bob, action, meeting, params, &format!("bob-{action}")).await, "forbidden");
    }
    refused(token(bob, json!({})).await, "invalid");
    assert_eq!(state(bob).await.unwrap()["open"], json!(false));

    // bad plans are refused whole
    for (bad, key) in [
        (json!({"rooms": 1}), "one"),
        (json!({"rooms": 21}), "many"),
        (json!({"rooms": 3, "seats": "{\"a\": 4}"}), "seat-room"),
        (json!({"rooms": 3, "seats": "{\"a b\": 1}"}), "seat-key"),
        (json!({"rooms": 3, "seats": "not json"}), "seat-json"),
    ] {
        refused(control(k, alice, "open_breakouts", meeting, bad, &format!("bad-{key}")).await, "invalid");
    }
    refused(control(k, alice, "broadcast", meeting, json!({"text": "early"}), "early").await, "invalid");

    // a_host_opens_rooms_and_everyone_is_poked
    let before = sent(livekit, "SendData").len();
    let opened = control(k, alice, "open_breakouts", meeting, plan.clone(), "open-1").await.unwrap();
    assert_eq!(opened.result, json!({"rooms": 3}));
    let again = control(k, alice, "open_breakouts", meeting, plan.clone(), "open-1").await.unwrap();
    assert!(again.repeated);
    run().await;
    let pokes = sent(livekit, "SendData")[before..].to_vec();
    assert_eq!(pokes.len(), 1, "one poke to the main room for one key, also on a repeat: {pokes:?}");
    assert_eq!((pokes[0]["room"].clone(), pokes[0]["topic"].clone()), (json!(main), json!("ferrum.breakouts")));
    assert_eq!(base64::engine::general_purpose::STANDARD.decode(pokes[0]["data"].as_str().unwrap()).unwrap(), b"{}", "a poke carries no instruction");
    // opening_twice_is_a_conflict
    refused(control(k, alice, "open_breakouts", meeting, plan.clone(), "open-2").await, "conflict");

    // what the screens read
    let seen = state(bob).await.unwrap();
    assert_eq!(
        (seen["open"].clone(), seen["seat"].clone(), seen["host"].clone(), seen["rooms"].as_array().unwrap().len()),
        (json!(true), json!(2), json!(false), 3),
        "{seen}"
    );
    assert!(seen.get("seats").is_none(), "only hosts see who sits where");
    assert!(state(alice).await.unwrap()["seats"].is_object());

    // a_seated_member_gets_a_pass_for_their_room_only
    let pass = token(bob, json!({})).await.unwrap();
    let c = claims(pass["token"].as_str().unwrap());
    assert_eq!((c["video"]["room"].clone(), pass["room"].clone()), (json!(format!("{main}-b2")), json!(2)));
    assert!(c["sub"].as_str().unwrap().starts_with(&bob.user.simple().to_string()));
    refused(token(bob, json!({"room": 1})).await, "forbidden");
    assert_eq!(claims(token(bob, json!({"room": 2})).await.unwrap()["token"].as_str().unwrap())["video"]["room"], json!(format!("{main}-b2")));
    // an_unseated_member_chooses_a_room_that_exists
    assert_eq!(claims(token(carol, json!({"room": 3})).await.unwrap()["token"].as_str().unwrap())["video"]["room"], json!(format!("{main}-b3")));
    refused(token(carol, json!({"room": 9})).await, "not found");
    refused(token(carol, json!({})).await, "invalid");
    // a_host_enters_any_room
    assert_eq!(claims(token(alice, json!({"room": 1})).await.unwrap()["token"].as_str().unwrap())["video"]["room"], json!(format!("{main}-b1")));
    refused(token(alice, json!({})).await, "invalid");
    // someone who may not join the main meeting gets nothing
    refused(t.call(Some(&users["dave"]), "POST", &format!("/meet/room/{room}/breakout/token"), &[], json!({"room": 1})).await, "forbidden");

    // a_guest_moves_with_the_pass_comms_signed
    let sam = guest_from(t, "203.0.113.30", "/meet/guest", json!({"token": link, "name": "Sam"})).await.unwrap();
    let main_pass = sam["token"].as_str().unwrap().to_string();
    let moved = guest_from(t, "203.0.113.30", "/meet/breakout", json!({"pass": main_pass, "room": 1})).await.unwrap();
    let (before_claims, after_claims) = (claims(&main_pass), claims(moved["token"].as_str().unwrap()));
    assert_eq!((after_claims["sub"].clone(), after_claims["name"].clone()), (before_claims["sub"].clone(), json!("Sam (guest)")));
    assert_eq!(after_claims["video"]["room"], json!(format!("{main}-b1")));
    assert_eq!(moved["room"], json!(1));
    // a_guest_returns_to_the_main_room_without_knocking_again (the waiting room is on, and is not asked again)
    let meeting_id = meeting;
    control(k, alice, "set_lobby", meeting_id, json!({"mode": "Guests"}), "lobby-for-breakouts").await.unwrap();
    let back = guest_from(t, "203.0.113.30", "/meet/breakout", json!({"pass": moved["token"], "back": true})).await.unwrap();
    assert_eq!(claims(back["token"].as_str().unwrap())["video"]["room"], json!(main));
    assert_eq!(claims(back["token"].as_str().unwrap())["sub"], before_claims["sub"]);
    control(k, alice, "set_lobby", meeting_id, json!({"mode": "Off"}), "lobby-for-breakouts-off").await.unwrap();
    // a main-room pass is not a way back, and a person in a room may move to another
    refused(guest_from(t, "203.0.113.30", "/meet/breakout", json!({"pass": main_pass, "back": true})).await, "not found");
    let hop = guest_from(t, "203.0.113.30", "/meet/breakout", json!({"pass": moved["token"], "room": 3})).await.unwrap();
    assert_eq!(claims(hop["token"].as_str().unwrap())["video"]["room"], json!(format!("{main}-b3")));

    // a_forged_or_expired_pass_gets_nothing
    let parts: Vec<&str> = main_pass.split('.').collect();
    let sign = |unsigned: &str, secret: &str| {
        use hmac::Mac;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(unsigned.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    };
    let mut payload = before_claims.clone();
    payload["name"] = json!("Eve (guest)");
    let changed = format!("{}.{}.{}", parts[0], b64(&payload.to_string()), parts[2]);
    let mut stale = before_claims.clone();
    stale["exp"] = json!(chrono::Utc::now().timestamp() - 5);
    let unsigned_stale = format!("{}.{}", parts[0], b64(&stale.to_string()));
    let other_key = format!("{}.{}", parts[0], b64(&before_claims.to_string()));
    let mut admin = before_claims.clone();
    admin["video"] = json!({"room": main, "roomAdmin": true});
    let unsigned_admin = format!("{}.{}", parts[0], b64(&admin.to_string()));
    for (what, forged) in [
        ("a changed payload", changed),
        ("a pass signed with another key", format!("{other_key}.{}", sign(&other_key, "not-the-secret"))),
        ("an expired pass", format!("{unsigned_stale}.{}", sign(&unsigned_stale, "a-secret-only-livekit-and-ferrum-know"))),
        ("a pass that does not admit to a room", format!("{unsigned_admin}.{}", sign(&unsigned_admin, "a-secret-only-livekit-and-ferrum-know"))),
        ("no signature", format!("{}.{}", parts[0], parts[1])),
        ("garbage", "a.b.c".to_string()),
        ("a pass too long", format!("{}.{}.{}", parts[0], "A".repeat(5000), parts[2])),
    ] {
        refused(guest_from(t, "203.0.113.31", "/meet/breakout", json!({"pass": forged, "room": 1})).await, "not found");
        let _ = what;
    }
    // a pass for a room that is not a meeting of this workspace
    let mut elsewhere = before_claims.clone();
    elsewhere["video"]["room"] = json!(format!("{}-room-{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()));
    let unsigned_elsewhere = format!("{}.{}", parts[0], b64(&elsewhere.to_string()));
    refused(
        guest_from(
            t,
            "203.0.113.31",
            "/meet/breakout",
            json!({"pass": format!("{unsigned_elsewhere}.{}", sign(&unsigned_elsewhere, "a-secret-only-livekit-and-ferrum-know")), "room": 1}),
        )
        .await,
        "not found",
    );

    // a_removed_member_gets_no_breakout_pass
    let mgrs = format!("{}.deadbeef", mgr.user.simple());
    control(k, alice, "remove", meeting, json!({"identity": mgrs}), "remove-mgr").await.unwrap();
    refused(token(mgr, json!({"room": 1})).await, "forbidden");

    // a_broadcast_is_kept_and_poked
    let before = sent(livekit, "SendData").len();
    refused(control(k, alice, "broadcast", meeting, json!({"text": "   "}), "blank").await, "invalid");
    assert_eq!(control(k, alice, "broadcast", meeting, json!({"text": "  Back in ten\u{7}\nminutes  "}), "say-1").await.unwrap().result, json!({"sent": true}));
    run().await;
    let sent_to: Vec<Value> = sent(livekit, "SendData")[before..].iter().map(|b| b["room"].clone()).collect();
    assert_eq!(sent_to, [json!(main), json!(format!("{main}-b1")), json!(format!("{main}-b2")), json!(format!("{main}-b3"))]);
    let said = state(carol).await.unwrap()["message"]["text"].as_str().unwrap().to_string();
    assert_eq!(said, "Back in ten\nminutes");

    // closing_pokes_every_room_then_deletes_the_breakout_rooms
    let (pokes_before, deletes_before) = (sent(livekit, "SendData").len(), sent(livekit, "DeleteRoom").len());
    assert_eq!(control(k, alice, "close_breakouts", meeting, json!({}), "close-1").await.unwrap().result, json!({"closed": true}));
    run().await;
    assert_eq!(sent(livekit, "SendData").len() - pokes_before, 4, "main and the three rooms are poked first");
    assert_eq!(sent(livekit, "DeleteRoom").len(), deletes_before, "the rooms are not shut yet: the first run answers Wait");
    t.exec("update job set run_at = now() where tenant_id = $1 and kind = 'comms.meet_command' and status = 'queued' and $2::uuid is null", None).await;
    run().await;
    let gone: Vec<Value> = sent(livekit, "DeleteRoom")[deletes_before..].iter().map(|b| b["room"].clone()).collect();
    assert_eq!(gone, [json!(format!("{main}-b1")), json!(format!("{main}-b2")), json!(format!("{main}-b3"))], "each child once, never the main room");
    // closing_drops_the_seats
    let closed = state(alice).await.unwrap();
    assert_eq!((closed["open"].clone(), closed.get("seats").is_none()), (json!(false), true));
    let stored: Value = t.scalar("select breakouts from e_meeting where tenant_id = $1 and id = $2", Some(meeting)).await;
    assert!(stored.get("seats").is_none(), "{stored}");
    refused(token(carol, json!({"room": 1})).await, "invalid");
    assert_eq!(control(k, alice, "close_breakouts", meeting, json!({}), "close-2").await.unwrap().result, json!({"closed": true}), "closing again is done");
    run().await;
    assert_eq!(sent(livekit, "DeleteRoom").len() - deletes_before, 3, "and nothing more is sent");
    refused(guest_from(t, "203.0.113.30", "/meet/breakout", json!({"pass": main_pass, "room": 1})).await, "not found");
}
