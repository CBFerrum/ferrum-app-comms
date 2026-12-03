//! Meet's hosts and their controls. A call of a channel, an event or a room has a `Meeting` record, made the first
//! time a member joins, which the controls act on. Hosts are worked out, never stored: a room's creator, an event's
//! organizer, a channel's owners or a Chat Admin, either person of a direct conversation. Mute, Remove and End are
//! queued as a job in the action's transaction and carried out by the meeting server after the commit (tried again
//! when it cannot be reached), so a host's button and a host's agent do the same thing; nothing is called from inside
//! a transaction, and no stronger grant is put in anyone's pass.

use crate::meet::{self, room_name};
use crate::util::{self, s};
use crate::{breakouts, lobby};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

pub const COMMAND: &str = "comms.meet_command";
/// How long a removed person gets no new pass.
const DENIED_HOURS: i64 = 6;
/// How long closing breakout rooms waits between telling everyone and shutting the rooms.
const CLOSING_SECONDS: u64 = 30;

/// The meeting record of a call (`kind` room, channel or event, `source` its id): its id and who may record. Made on
/// first use; two first joins at once make one (the unique room decides, the other reads it).
pub(crate) async fn ensure_meeting(k: &Kernel, tenant: Uuid, kind: &str, source: Uuid) -> Result<(Uuid, String)> {
    let room = room_name(tenant, kind, source);
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    for _ in 0..2 {
        let mut tx = k.db.tenant_tx(tenant).await?;
        let found: Option<(Uuid, Option<String>)> = sqlx::query_as("select id, recording_by from e_meeting where tenant_id = $1 and room = $2")
            .bind(tenant)
            .bind(&room)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some((id, by)) = found {
            tx.commit().await?;
            return Ok((id, by.unwrap_or_else(|| "Everyone".into())));
        }
        let doc = util::obj(json!({"room": room, "meeting_kind": kind, "source": source.to_string(), "recording_by": "Everyone"}));
        match k.insert_tx(&sys, &mut tx, "Meeting", doc).await {
            Ok(saved) => {
                tx.commit().await?;
                return Ok((util::doc_id(&saved)?, "Everyone".into()));
            }
            Err(Error::Conflict(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(Error::Retryable("meeting".into()))
}

/// Whether `ctx` is a host of the call of `kind` / `source`, from the stored room, event or channel.
pub(crate) async fn is_host(k: &Kernel, tx: &mut Tx, ctx: &Ctx, kind: &str, source: Uuid) -> Result<bool> {
    Ok(match kind {
        "room" => {
            let by: Option<Option<Uuid>> = sqlx::query_scalar("select created_by from comms_meeting where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(source)
                .fetch_optional(&mut **tx)
                .await?;
            by.flatten() == Some(ctx.user)
        }
        "event" => {
            let doc = k.get_tx(&util::sys(ctx), tx, "CalendarEvent", source, false).await.ok();
            doc.as_ref().and_then(|d| s(d, "owner")).is_some_and(|o| o.eq_ignore_ascii_case(&ctx.email))
        }
        "channel" => crate::chat::channel_host(tx, ctx, source).await?,
        _ => false,
    })
}

/// Who an identity is, for a denial and for a breakout seat (`breakouts::who`).
fn who_of(identity: &str) -> &str {
    breakouts::who(identity)
}

/// Whether `who` was removed from `room` and may not come back yet.
pub(crate) async fn denied(tx: &mut Tx, tenant: Uuid, room: &str, who: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists (select 1 from comms_meeting_denied where tenant_id = $1 and room = $2 and who = $3 and until > now())")
        .bind(tenant)
        .bind(room)
        .bind(who)
        .fetch_one(&mut **tx)
        .await?)
}

/// Removals that have ended, for upkeep.
pub(crate) async fn purge(k: &Kernel, tenant: Uuid) -> Result<u64> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let n = sqlx::query("delete from comms_meeting_denied where tenant_id = $1 and until < now()").bind(tenant).execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    Ok(n)
}

pub struct MeetingHook;

#[async_trait]
impl DocHook for MeetingHook {
    /// `start_room`, `set_guest_link` (a host of the room only), `say`: the routes' work in the gate's transaction.
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, params: &Value) -> Result<Option<Value>> {
        let body = util::obj(params.clone());
        Ok(Some(match name {
            "start_room" => meet::new_room(hc.kernel, hc.tx, hc.ctx, body).await?,
            "set_guest_link" => {
                let room = util::uuid_param(params, "room")?;
                if !is_host(hc.kernel, hc.tx, hc.ctx, "room", room).await? {
                    return Err(Error::Forbidden("only a host of this meeting can do this".into()));
                }
                meet::guest_link(hc.kernel, hc.tx, hc.ctx, room, params.get("on").and_then(Value::as_bool).unwrap_or(false)).await?
            }
            "say" => {
                let kind = params.get("kind").and_then(Value::as_str).unwrap_or_default().to_string();
                meet::said(hc.kernel, hc.tx, hc.ctx, &kind, util::uuid_param(params, "source")?, body).await?
            }
            _ => return Ok(None),
        }))
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if !matches!(name, "mute" | "remove" | "end" | "set_recording" | "set_lobby" | "admit" | "refuse" | "open_breakouts" | "close_breakouts" | "broadcast")
        {
            return Ok(None);
        }
        let kind = s(doc, "meeting_kind").unwrap_or_default().to_string();
        let source: Uuid = s(doc, "source").and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("a meeting without its source"))?;
        if !is_host(hc.kernel, hc.tx, hc.ctx, &kind, source).await? {
            return Err(Error::Forbidden("only a host of this meeting can do this".into()));
        }
        let meeting = util::doc_id(doc)?;
        let room = s(doc, "room").unwrap_or_default().to_string();
        if name == "set_recording" {
            let by = params
                .get("by")
                .and_then(Value::as_str)
                .filter(|b| matches!(*b, "Everyone" | "Hosts"))
                .ok_or_else(|| Error::field("by", "Everyone or Hosts"))?;
            hc.kernel.update_tx(&util::sys(hc.ctx), hc.tx, "Meeting", meeting, util::obj(json!({"recording_by": by})), None).await?;
            return Ok(Some(json!({"recording_by": by})));
        }
        if name == "set_lobby" {
            let mode =
                params.get("mode").and_then(Value::as_str).filter(|m| matches!(*m, "Off" | "Guests")).ok_or_else(|| Error::field("mode", "Off or Guests"))?;
            hc.kernel.update_tx(&util::sys(hc.ctx), hc.tx, "Meeting", meeting, util::obj(json!({"lobby": mode})), None).await?;
            return Ok(Some(json!({"lobby": mode})));
        }
        if matches!(name, "admit" | "refuse") {
            let knock = params.get("knock").and_then(Value::as_str).unwrap_or_default();
            return Ok(Some(lobby::decide(hc.tx, hc.ctx.tenant, &room, knock, name == "admit", hc.ctx.user).await?));
        }
        if matches!(name, "open_breakouts" | "close_breakouts" | "broadcast") {
            // The plan is on the meeting; the meeting server is told after the commit, by the same job as a host's control.
            let (answer, plan, command) = match name {
                "open_breakouts" => {
                    let (plan, command) = breakouts::open(doc, params)?;
                    (json!({"rooms": plan["rooms"].as_array().map_or(0, Vec::len)}), Some(plan), Some(command))
                }
                "close_breakouts" => match breakouts::close(doc) {
                    Some((plan, command)) => (json!({"closed": true}), Some(plan), Some(command)),
                    None => (json!({"closed": true}), None, None),
                },
                _ => {
                    let (plan, command) = breakouts::broadcast(doc, params)?;
                    (json!({"sent": true}), Some(plan), Some(command))
                }
            };
            if let (Some(plan), Some(mut command)) = (plan, command) {
                hc.kernel.update_tx(&util::sys(hc.ctx), hc.tx, "Meeting", meeting, util::obj(json!({"breakouts": plan})), None).await?;
                command["room"] = json!(room);
                let mut job = NewJob::new(COMMAND, command);
                job.max_attempts = 5;
                ferrum_kernel::jobs::enqueue(hc.tx, hc.ctx.tenant, Some(hc.ctx.user), job).await?;
            }
            return Ok(Some(answer));
        }
        let identity = if name == "end" {
            String::new()
        } else {
            let identity = params.get("identity").and_then(Value::as_str).unwrap_or_default();
            if identity.is_empty() || identity.len() > 120 || !identity.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
                return Err(Error::field("identity", "a participant's identity in the call"));
            }
            identity.to_string()
        };
        if name == "remove" {
            if who_of(&identity) == hc.ctx.user.simple().to_string() {
                return Err(Error::invalid("leave the meeting instead"));
            }
            sqlx::query(
                "insert into comms_meeting_denied (tenant_id, room, who, until, denied_by) values ($1, $2, $3, now() + make_interval(hours => $4), $5) \
                 on conflict (tenant_id, room, who) do update set until = excluded.until, denied_by = excluded.denied_by",
            )
            .bind(hc.ctx.tenant)
            .bind(&room)
            .bind(who_of(&identity))
            .bind(DENIED_HOURS as i32)
            .bind(hc.ctx.user)
            .execute(&mut **hc.tx)
            .await?;
        }
        let mut job = NewJob::new(COMMAND, json!({"room": room, "command": name, "identity": identity}));
        job.max_attempts = 5;
        ferrum_kernel::jobs::enqueue(hc.tx, hc.ctx.tenant, Some(hc.ctx.user), job).await?;
        Ok(Some(json!({"queued": true})))
    }
}

/// Carries out a host's command on the meeting server: each call is harmless twice, and a person or room that is gone
/// is done; a server that cannot be reached is tried again.
pub struct MeetCommand;

#[async_trait]
impl JobHandler for MeetCommand {
    fn kind(&self) -> &'static str {
        COMMAND
    }

    fn title(&self) -> &'static str {
        "Meeting control"
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(120)
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let Ok(server) = meet::server(k).await else { return Ok(json!({"skipped": "no meeting server"})) };
        let p = &job.payload;
        let (room, command, identity) =
            (p["room"].as_str().unwrap_or_default(), p["command"].as_str().unwrap_or_default(), p["identity"].as_str().unwrap_or_default());
        let call = |method: &'static str, body: Value| crate::meetings::twirp(k, &server, "RoomService", method, body, room);
        let gone = |e: &Error| e.to_string().contains("not found") || e.to_string().contains("not_found");
        let done = match command {
            "mute" => match call("GetParticipant", json!({"room": room, "identity": identity})).await {
                Ok(person) => {
                    let mut muted = 0;
                    for track in person.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default() {
                        // TrackType AUDIO is the enum's first value: protojson may leave it out.
                        let audio = matches!(track.get("type"), None | Some(Value::Null)) || track["type"] == json!("AUDIO") || track["type"] == json!(0);
                        if audio && track["muted"] != json!(true) {
                            let body = json!({"room": room, "identity": identity, "track_sid": track["sid"], "muted": true});
                            match call("MutePublishedTrack", body).await {
                                Ok(_) => muted += 1,
                                Err(e) if gone(&e) => {}
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    json!({"muted": muted})
                }
                Err(e) if gone(&e) => json!({"gone": true}),
                Err(e) => return Err(e),
            },
            "remove" => match call("RemoveParticipant", json!({"room": room, "identity": identity})).await {
                Ok(_) => json!({"removed": true}),
                Err(e) if gone(&e) => json!({"gone": true}),
                Err(e) => return Err(e),
            },
            "end" => match call("DeleteRoom", json!({"room": room})).await {
                Ok(_) => json!({"ended": true}),
                Err(e) if gone(&e) => json!({"gone": true}),
                Err(e) => return Err(e),
            },
            // A meeting another app made for a record, ended (`comms.record_meeting.end`): the last attendance is read (a
            // server that cannot be reached is tried again), then the room is closed, as `end` does for a Meeting.
            "end_record" => {
                let meeting: Uuid = p["meeting"].as_str().and_then(|m| m.parse().ok()).ok_or_else(|| Error::invalid("a meeting to end"))?;
                match crate::meetings::record(k, job.tenant_id, &server, meeting).await {
                    Err(e) if !gone(&e) => return Err(e),
                    _ => {}
                }
                match call("DeleteRoom", json!({"room": room})).await {
                    Ok(_) => json!({"ended": true}),
                    Err(e) if gone(&e) => json!({"gone": true}),
                    Err(e) => return Err(e),
                }
            }
            // Breakout rooms: a poke carries no instruction (browsers ask Comms what is true now); closing pokes every room,
            // waits half a minute so that people are back in the main room, then shuts the rooms of the plan.
            "poke" | "close" => {
                let rooms: Vec<String> = p["rooms"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                let (srv, gn) = (&server, &gone);
                let poke = |target: String| {
                    let body = json!({"room": target, "data": STANDARD.encode("{}"), "kind": "RELIABLE", "topic": "ferrum.breakouts"});
                    async move {
                        match crate::meetings::twirp(k, srv, "RoomService", "SendData", body, &target).await {
                            Err(e) if !gn(&e) => Err(e),
                            _ => Ok(()),
                        }
                    }
                };
                if command == "poke" {
                    for r in &rooms {
                        poke(r.clone()).await?;
                    }
                    json!({"poked": rooms.len()})
                } else if job.resumed["poked"] != json!(true) {
                    for r in &rooms {
                        poke(r.clone()).await?;
                    }
                    job.progress(k, json!({"poked": true})).await?;
                    return Err(Error::Wait("the rooms are closing".into(), CLOSING_SECONDS));
                } else {
                    let mut shut = 0;
                    for r in rooms.iter().filter(|r| r.as_str() != room) {
                        match crate::meetings::twirp(k, &server, "RoomService", "DeleteRoom", json!({"room": r}), r).await {
                            Ok(_) => shut += 1,
                            Err(e) if gone(&e) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    json!({"shut": shut})
                }
            }
            other => return Err(Error::invalid(format!("unknown meeting command {other}"))),
        };
        Ok(done)
    }
}
