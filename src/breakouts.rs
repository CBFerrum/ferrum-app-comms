//! Breakout rooms (comms-10): a host splits a meeting into rooms of the same meeting server, seats people in them or lets
//! them choose, tells everyone in the call by a poke (a data message with no instruction: browsers ask Comms, which
//! answers the truth), broadcasts a line to every room, and closes the rooms, which sends everyone back.
//!
//! The plan lives on the `Meeting` record (`breakouts`), written by the host's operations; what the meeting server is
//! told goes through the `comms.meet_command` job after the commit. A pass for a breakout room (`{main}-b{n}`) goes only
//! to someone who may be in the main meeting: a member through the same admission and denial check as the main room, a
//! guest through a pass Comms itself signed for the main room that has not expired. A guest keeps their identity and name
//! across rooms: both come from the verified claims, never from the request.

use crate::meet::{self, Server, room_name};
use crate::util::{self, s};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, SiteRequest, SiteResponse};
use serde_json::{Map, Value, json};
use std::time::Duration;
use uuid::Uuid;

/// Most rooms a plan opens, most seats a plan names.
const MAX_ROOMS: i64 = 20;
const MAX_SEATS: usize = 500;
/// Longest broadcast line.
const MAX_TEXT: usize = 500;

/// The child room of a meeting's room.
pub(crate) fn child(main: &str, n: i64) -> String {
    format!("{main}-b{n}")
}

/// Whom a seat belongs to: a member's user id, or a named guest's identity without its last part (a guest of a room or
/// an event, `guest.<x>`, is whole). Also what a removal is kept under.
pub(crate) fn who(identity: &str) -> &str {
    let parts = identity.split('.').count();
    match identity.rsplit_once('.') {
        Some(_) if identity.starts_with("guest.") && parts == 2 => identity,
        Some((who, _)) => who,
        None => identity,
    }
}

/// A plan's rooms as the field keeps them: "Room 1" … "Room n".
fn rooms_of(n: i64) -> Vec<Value> {
    (1..=n).map(|i| json!({"n": i, "name": format!("Room {i}")})).collect()
}

/// `seats` as a host typed it (a JSON object, who → room number), checked: at most 500 entries, each key 1 to 120
/// characters of `[A-Za-z0-9._-]`, each room 1 to `rooms`.
fn seats_of(raw: Option<&Value>, rooms: i64) -> Result<Map<String, Value>> {
    let bad = || Error::field("seats", "an object of who → room number, each room one of the rooms");
    let text = match raw {
        None | Some(Value::Null) => return Ok(Map::new()),
        Some(Value::String(t)) if t.trim().is_empty() => return Ok(Map::new()),
        Some(Value::String(t)) => serde_json::from_str::<Value>(t).map_err(|_| bad())?,
        Some(v) => v.clone(),
    };
    let Value::Object(map) = text else { return Err(bad()) };
    if map.len() > MAX_SEATS {
        return Err(Error::field("seats", format!("at most {MAX_SEATS} people")));
    }
    for (who, room) in &map {
        let valid_key = !who.is_empty() && who.len() <= 120 && who.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !valid_key || !room.as_i64().is_some_and(|r| (1..=rooms).contains(&r)) {
            return Err(bad());
        }
    }
    Ok(map)
}

/// The meeting's plan as stored (`{open: false}` when none).
fn plan(doc: &Doc) -> Value {
    doc.get("breakouts").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({"open": false}))
}

fn is_open(plan: &Value) -> bool {
    plan["open"] == json!(true)
}

fn room_count(plan: &Value) -> i64 {
    plan["rooms"].as_array().map_or(0, |r| r.len() as i64)
}

/// The rooms to poke: the main room and every child of the plan.
fn all_rooms(main: &str, plan: &Value) -> Vec<String> {
    std::iter::once(main.to_string()).chain((1..=room_count(plan)).map(|n| child(main, n))).collect()
}

/// `open_breakouts`: the plan is written and the main room poked; a plan already open is a conflict.
pub(crate) fn open(doc: &Doc, params: &Value) -> Result<(Value, Value)> {
    if is_open(&plan(doc)) {
        return Err(Error::Conflict("the rooms are open; close them first".into()));
    }
    let rooms = params
        .get("rooms")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|t| t.trim().parse().ok())))
        .filter(|n| (2..=MAX_ROOMS).contains(n))
        .ok_or_else(|| Error::field("rooms", format!("2 to {MAX_ROOMS} rooms")))?;
    let seats = seats_of(params.get("seats"), rooms)?;
    let self_select = matches!(params.get("self_select"), Some(Value::Bool(true))) || params.get("self_select").and_then(Value::as_str) == Some("true");
    let stored =
        json!({"open": true, "opened_at": util::ts(util::now()), "rooms": rooms_of(rooms), "seats": seats, "self_select": self_select, "message": null});
    let command = json!({"command": "poke", "rooms": [s(doc, "room").unwrap_or_default()]});
    Ok((stored, command))
}

/// `close_breakouts`: not open is done already; else the plan stays without its seats and everyone is told, the rooms
/// being shut half a minute later.
pub(crate) fn close(doc: &Doc) -> Option<(Value, Value)> {
    let mut plan = plan(doc);
    if !is_open(&plan) {
        return None;
    }
    let main = s(doc, "room").unwrap_or_default().to_string();
    let rooms = all_rooms(&main, &plan);
    plan["open"] = json!(false);
    plan.as_object_mut().map(|p| p.remove("seats"));
    Some((plan, json!({"command": "close", "rooms": rooms})))
}

/// `broadcast`: the text kept with the meeting and every room told to show it.
pub(crate) fn broadcast(doc: &Doc, params: &Value) -> Result<(Value, Value)> {
    let mut plan = plan(doc);
    if !is_open(&plan) {
        return Err(Error::invalid("the rooms are not open"));
    }
    let raw = params.get("text").and_then(Value::as_str).unwrap_or_default();
    let text = util::cut(raw.lines().map(|l| util::clean_line(l, MAX_TEXT)).collect::<Vec<_>>().join("\n").trim(), MAX_TEXT);
    if text.is_empty() {
        return Err(Error::field("text", format!("a line for the rooms, up to {MAX_TEXT} characters")));
    }
    let main = s(doc, "room").unwrap_or_default().to_string();
    plan["message"] = json!({"text": text, "at": util::ts(util::now())});
    let rooms = all_rooms(&main, &plan);
    Ok((plan, json!({"command": "poke", "rooms": rooms})))
}

/// Which room a person goes to: their seat, or the one they asked for where that is allowed (a host may enter any room;
/// someone with no seat chooses one that exists; someone with a seat only chooses another when the plan lets everyone).
fn pick(plan: &Value, who: &str, host: bool, asked: Option<i64>) -> Result<i64> {
    let rooms = room_count(plan);
    let seat = plan["seats"].get(who).and_then(Value::as_i64);
    let exists = |n: i64| (1..=rooms).contains(&n);
    let room = if host {
        asked.ok_or_else(|| Error::field("room", "the room to enter"))?
    } else {
        match (seat, asked) {
            (Some(seat), None) => seat,
            (Some(seat), Some(a)) if a == seat || plan["self_select"] == json!(true) => a,
            (Some(_), Some(_)) => return Err(Error::Forbidden("you are seated in another room".into())),
            (None, Some(a)) => a,
            (None, None) => return Err(Error::field("room", "choose a room")),
        }
    };
    if exists(room) { Ok(room) } else { Err(Error::NotFound("room".into())) }
}

/// What the screens read (`GET …/breakouts`): the plan as the caller may see it; hosts also see who sits where.
fn shown(plan: &Value, seat: Option<i64>, host: bool) -> Value {
    let mut out = json!({
        "open": is_open(plan),
        "rooms": if is_open(plan) { plan["rooms"].clone() } else { json!([]) },
        "seat": seat,
        "self_select": is_open(plan) && plan["self_select"] == json!(true),
        "message": if is_open(plan) { plan["message"].clone() } else { Value::Null },
        "host": host,
    });
    if host && is_open(plan) {
        out["seats"] = plan["seats"].clone();
    }
    out
}

/// The plan of a room's meeting, read straight (no record yet: not open).
async fn plan_of(k: &Kernel, tenant: Uuid, room: &str) -> Result<Value> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let stored: Option<Option<Value>> =
        sqlx::query_scalar("select breakouts from e_meeting where tenant_id = $1 and room = $2").bind(tenant).bind(room).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(stored.flatten().filter(Value::is_object).unwrap_or_else(|| json!({"open": false})))
}

/// `GET /meet/{kind}/{id}/breakouts`.
pub(crate) async fn state(k: &Kernel, ctx: &Ctx, kind: &str, id: Uuid) -> Result<Value> {
    meet::admit(k, ctx, kind, id).await?;
    let room = room_name(ctx.tenant, kind, id);
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let host = crate::hosts::is_host(k, &mut tx, ctx, kind, id).await?;
    tx.commit().await?;
    let plan = plan_of(k, ctx.tenant, &room).await?;
    let seat = plan["seats"].get(ctx.user.simple().to_string()).and_then(Value::as_i64);
    Ok(shown(&plan, seat, host))
}

/// `POST /meet/{kind}/{id}/breakout/token {room?}`: a member's pass for their breakout room.
pub(crate) async fn member_pass(k: &Kernel, ctx: &Ctx, server: &Server, kind: &str, id: Uuid, body: &Map<String, Value>) -> Result<Value> {
    let title = meet::admit(k, ctx, kind, id).await?.0;
    let room = room_name(ctx.tenant, kind, id);
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    if crate::hosts::denied(&mut tx, ctx.tenant, &room, &ctx.user.simple().to_string()).await? {
        return Err(Error::Forbidden("you were removed from this meeting".into()));
    }
    let host = crate::hosts::is_host(k, &mut tx, ctx, kind, id).await?;
    tx.commit().await?;
    let plan = plan_of(k, ctx.tenant, &room).await?;
    if !is_open(&plan) {
        return Err(Error::invalid("the rooms are not open"));
    }
    let n = pick(&plan, &ctx.user.simple().to_string(), host, body.get("room").and_then(Value::as_i64))?;
    let name = if ctx.full_name.trim().is_empty() { ctx.email.clone() } else { ctx.full_name.clone() };
    let identity = format!("{}.{}", ctx.user.simple(), hex::encode(rand::random::<[u8; 4]>()));
    let child = child(&room, n);
    let token = meet::token(k, server, &identity, &name, &child, chrono::Utc::now().timestamp()).await?;
    Ok(json!({"url": server.url, "token": token, "room": n, "title": format!("{title}: {}", rooms_name(&plan, n))}))
}

fn rooms_name(plan: &Value, n: i64) -> String {
    plan["rooms"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["n"] == json!(n)))
        .and_then(|r| r["name"].as_str())
        .map_or_else(|| format!("Room {n}"), str::to_string)
}

/// What a pass Comms signed says: who it is for and for which room.
pub(crate) struct Claims {
    pub(crate) identity: String,
    pub(crate) name: String,
    pub(crate) room: String,
}

/// The claims of a pass that Comms signed and that has not expired, or none: three parts, each at most 4096 bytes, the
/// signature checked with the vault's secret before anything else is read from the payload.
pub(crate) async fn verify_pass(k: &Kernel, server: &Server, pass: &str, now: i64) -> Option<Claims> {
    let parts: Vec<&str> = pass.split('.').collect();
    let [header, payload, signature] = parts.as_slice() else { return None };
    if parts.iter().any(|p| p.len() > 4096) {
        return None;
    }
    let expected = meet::sign(k, server, format!("{header}.{payload}").as_bytes()).await.ok()?;
    let given = URL_SAFE_NO_PAD.decode(signature).ok()?;
    // Compared whole, whatever the first difference: nothing of the real signature is learned by timing.
    let same = given.len() == expected.len() && given.iter().zip(&expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if !same {
        return None;
    }
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    if claims["iss"] != json!(server.key) || claims["exp"].as_i64().is_none_or(|e| e <= now) || claims["video"]["roomJoin"] != json!(true) {
        return None;
    }
    Some(Claims {
        identity: claims["sub"].as_str()?.to_string(),
        name: claims["name"].as_str().unwrap_or_default().to_string(),
        room: claims["video"]["room"].as_str()?.to_string(),
    })
}

/// `POST /api/site/{tenant}/comms/meet/breakout {pass, room?, back?}`: a guest moves into a breakout room, or back to the
/// main one, with the pass Comms signed for the meeting. Every failure answers alike.
pub async fn guest(k: &Kernel, req: &SiteRequest) -> Result<SiteResponse> {
    let server = meet::server(k).await?;
    k.rate_limit(&format!("comms.breakout|{}|{}", req.tenant, req.client_ip), Duration::from_secs(60), 30, "too many requests; try again in a minute").await?;
    let body = util::body_json(req)?;
    let failed = || Error::NotFound("This pass no longer works. Join again from your link.".into());
    let now = chrono::Utc::now().timestamp();
    let claims = verify_pass(k, &server, body.get("pass").and_then(Value::as_str).unwrap_or_default(), now).await.ok_or_else(failed)?;
    let tenant = req.tenant;
    let back = matches!(body.get("back"), Some(Value::Bool(true)));
    let who = who(&claims.identity).to_string();
    // A pass for the main room, or for one of its breakout rooms (a person in a room may move to another from there).
    let split = claims.room.rsplit_once("-b").filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let main = split.map_or(claims.room.as_str(), |(main, _)| main);
    let plan = plan_of(k, tenant, main).await?;
    if back {
        if split.is_none() {
            return Err(failed());
        }
        let mut tx = k.db.tenant_tx(tenant).await?;
        let exists: bool = sqlx::query_scalar("select exists (select 1 from e_meeting where tenant_id = $1 and room = $2)")
            .bind(tenant)
            .bind(main)
            .fetch_one(&mut *tx)
            .await?;
        let removed = crate::hosts::denied(&mut tx, tenant, main, &who).await?;
        tx.commit().await?;
        if !exists || removed {
            return Err(failed());
        }
        let token = meet::token(k, &server, &claims.identity, &claims.name, main, now).await?;
        return Ok(util::ok(json!({"url": server.url, "token": token, "room": null, "breakouts": shown(&plan, None, false)})));
    }
    // The room the pass is for must be a meeting of this workspace with its rooms open.
    if !is_open(&plan) {
        return Err(failed());
    }
    let seat = plan["seats"].get(&who).and_then(Value::as_i64);
    let n = pick(&plan, &who, false, body.get("room").and_then(Value::as_i64)).map_err(|_| failed())?;
    let token = meet::token(k, &server, &claims.identity, &claims.name, &child(main, n), now).await?;
    Ok(util::ok(json!({"url": server.url, "token": token, "room": n, "breakouts": shown(&plan, seat, false)})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_the_person_not_the_connection() {
        assert_eq!(who("u.1"), "u");
        assert_eq!(who("guest.abc.1"), "guest.abc");
        assert_eq!(who("guest.abc"), "guest.abc");
        assert_eq!(who("plain"), "plain");
    }

    #[test]
    fn seats_are_checked() {
        assert!(seats_of(Some(&json!(r#"{"a.b-c_d": 2}"#)), 3).unwrap().contains_key("a.b-c_d"));
        for bad in [r#"{"a": 4}"#, r#"{"a": 0}"#, r#"{"a b": 1}"#, r#"{"": 1}"#, "[1]", "nope", r#"{"a": "1"}"#] {
            assert!(seats_of(Some(&json!(bad)), 3).is_err(), "{bad}");
        }
        assert!(seats_of(Some(&json!("")), 3).unwrap().is_empty());
        let many: Map<String, Value> = (0..501).map(|i| (format!("u{i}"), json!(1))).collect();
        assert!(seats_of(Some(&Value::Object(many)), 3).is_err());
    }

    #[test]
    fn a_seat_decides_unless_the_plan_lets_people_choose() {
        let plan = json!({"open": true, "rooms": rooms_of(3), "seats": {"ann": 2}, "self_select": false});
        assert_eq!(pick(&plan, "ann", false, None).unwrap(), 2);
        assert_eq!(pick(&plan, "ann", false, Some(2)).unwrap(), 2);
        assert!(pick(&plan, "ann", false, Some(1)).is_err());
        assert_eq!(pick(&plan, "bob", false, Some(3)).unwrap(), 3);
        assert!(pick(&plan, "bob", false, Some(9)).is_err());
        assert!(pick(&plan, "bob", false, None).is_err());
        assert_eq!(pick(&plan, "host", true, Some(1)).unwrap(), 1);
        let free = json!({"open": true, "rooms": rooms_of(3), "seats": {"ann": 2}, "self_select": true});
        assert_eq!(pick(&free, "ann", false, Some(1)).unwrap(), 1);
    }
}
