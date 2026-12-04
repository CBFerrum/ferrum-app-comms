//! A workspace's phone lines (design gapclose/design/S14-S15-S16.md C2.3 to C2.8; interface I-8). Calls come in from
//! a provider's SIP trunk through LiveKit SIP into a room of their own (`{tenant}-pc-…`), ring for a line's members,
//! are answered by one of them in the browser, and are placed from a line by its members. LiveKit tells Comms what
//! happens at the installation's callback (`POST /api/callbacks/comms/livekit`, [`LiveKit`]), signed with the meeting
//! server's secret.
//!
//! What must happen once is held by the database: one call per SIP call (`PhoneCall.sip_call_id` unique), one person
//! answers (the conditional update from Ringing), a call ends once and tells other apps once (`comms.call_finished`, from
//! the conditional update that first sets an ended state), and a dial goes out at most once (its job runs once and first
//! asks who is in the room). The phone server is never called inside a transaction: from jobs, and from the callback
//! after what it writes commits.

use crate::meet::{self, Server};
use crate::util::{self, ok, s};
use crate::{hosts, sip};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, SiteRequest, SiteResponse, Tx};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) const UNANSWERED: &str = "comms.call.unanswered";
pub(crate) const DIAL: &str = "comms.call.dial";
/// The event other apps hear (I-8).
pub(crate) const FINISHED: &str = "comms.call_finished";
/// What a call that cannot be placed or answered for want of a line says.
pub(crate) const NO_LINE: &str = "no phone line is set up";
/// Calls a person may place in a minute (abuse; toll fraud is the provider's limit plus this).
const DIALS_A_MINUTE: i64 = 10;

/// The workspace a phone room belongs to: its name starts with the workspace's id (32 hex digits) and `-pc-`.
pub(crate) fn tenant_of(room: &str) -> Option<Uuid> {
    let (head, rest) = room.split_at_checked(32)?;
    rest.starts_with("-pc-").then(|| Uuid::parse_str(head).ok()).flatten()
}

/// A pass into `room` for the person of `ctx`, as a meeting's (meet.rs): each joining its own participant.
pub(crate) async fn pass(k: &Kernel, server: &Server, ctx: &Ctx, room: &str) -> Result<String> {
    let name = if ctx.full_name.trim().is_empty() { ctx.email.clone() } else { ctx.full_name.clone() };
    let identity = format!("{}.{}", ctx.user.simple(), hex::encode(rand::random::<[u8; 4]>()));
    meet::token(k, server, &identity, &name, room, Utc::now().timestamp()).await
}

/// Whether `email` is a member of `line` who `does` (`answers` or `calls_out`).
async fn member(tx: &mut Tx, tenant: Uuid, line: Uuid, email: &str, does: &str) -> Result<bool> {
    let column = if does == "answers" { "m.answers" } else { "m.calls_out" };
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select exists (select 1 from e_phone_line__members m where m.tenant_id = $1 and m.parent_id = $2 and lower(m.\"user\") = lower($3) and {column})"
    )))
    .bind(tenant)
    .bind(line)
    .bind(email)
    .fetch_one(&mut **tx)
    .await?)
}

/// Asks the meeting server to close a call's room (the job hosts' End uses), after the commit; tried again when it
/// cannot be reached.
pub(crate) async fn close_room(tx: &mut Tx, tenant: Uuid, user: Option<Uuid>, call: Uuid, room: &str) -> Result<()> {
    let mut job = NewJob::new(hosts::COMMAND, json!({"room": room, "command": "end", "identity": ""}));
    job.max_attempts = 5;
    job.dedupe_key = Some(format!("hangup:{call}"));
    ferrum_kernel::jobs::enqueue(tx, tenant, user, job).await?;
    Ok(())
}

/// Ends a call still open, once: the conditional update from Ringing, Dialing or Answered that returns a row is what makes
/// it once, and in its transaction other apps are told (`comms.call_finished`, no number) and the call is written on the
/// record timeline as a Communication. `to`: the state to end in; none: Missed when it was still ringing, else Ended.
/// Answers the state it ended in, or none when it had ended already.
pub(crate) async fn finish(k: &Kernel, tx: &mut Tx, tenant: Uuid, call: Uuid, to: Option<&str>, error: Option<&str>) -> Result<Option<String>> {
    type Row = (String, Uuid, String, String, Option<String>, Option<DateTime<Utc>>, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "update e_phone_call set state = coalesce($3, case when state = 'Ringing' then 'Missed' else 'Ended' end), ended_at = now(), \
         duration_seconds = case when answered_at is null then 0 else greatest(0, extract(epoch from now() - answered_at))::bigint end, \
         error = coalesce($4, error), version = version + 1, updated_at = now() \
         where tenant_id = $1 and id = $2 and state in ('Ringing', 'Dialing', 'Answered') \
         returning state, line, direction, coalesce(recording, 'None'), other_number, started_at, \"user\"",
    )
    .bind(tenant)
    .bind(call)
    .bind(to)
    .bind(error)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((state, line, direction, recording, number, started, user)) = row else { return Ok(None) };
    let payload = json!({"call": call, "line": line, "direction": direction, "state": state, "recording": matches!(recording.as_str(), "Recording" | "Kept")});
    ferrum_kernel::outbox::enqueue(tx, tenant, FINISHED, Some("PhoneCall"), Some(call), payload).await?;
    if state != "Failed" {
        let line_number: String =
            sqlx::query_scalar("select line_number from e_phone_line where tenant_id = $1 and id = $2").bind(tenant).bind(line).fetch_one(&mut **tx).await?;
        let other = number.unwrap_or_default();
        let inbound = direction == "Inbound";
        let subject = match (inbound, state.as_str()) {
            (true, "Missed") => format!("Missed call from {other}"),
            (true, "Voicemail") => format!("Voicemail from {other}"),
            (true, _) => format!("Call from {other}"),
            (false, _) => format!("Call to {other}"),
        };
        let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
        let values = json!({
            "channel": "Phone", "direction": if inbound { "Received" } else { "Sent" }, "status": if inbound { "Received" } else { "Sent" },
            "sender": if inbound { other.clone() } else { user.unwrap_or_else(|| line_number.clone()) },
            "recipients": if inbound { line_number } else { other },
            "communication_date": started.map(util::ts), "subject": subject,
            "reference_entity": "PhoneCall", "reference_id": call.to_string(),
        });
        let comm = k.insert_tx(&sys, tx, "Communication", util::obj(values)).await?;
        sqlx::query("update e_phone_call set communication = $3 where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(call)
            .bind(util::doc_id(&comm)?.to_string())
            .execute(&mut **tx)
            .await?;
    }
    Ok(Some(state))
}

// ───────────────────────────── trunks, lines, calls ─────────────────────────────

pub struct TrunkHook;

#[async_trait]
impl DocHook for TrunkHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "sync" {
            return Ok(None);
        }
        if !util::b(doc, "enabled") {
            return Err(Error::invalid("turn the trunk on before sending it"));
        }
        let id = util::doc_id(doc)?;
        let mut job = NewJob::new(sip::SYNC, json!({"trunk": id}));
        job.dedupe_key = Some(format!("{}:{id}", sip::SYNC));
        ferrum_kernel::jobs::enqueue(hc.tx, hc.ctx.tenant, Some(hc.ctx.user), job).await?;
        Ok(Some(json!({"queued": true})))
    }
}

pub struct LineHook;

#[async_trait]
impl DocHook for LineHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        crate::phone_media::check_line(hc, doc).await
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "dial" {
            return Ok(None);
        }
        let (k, ctx) = (hc.kernel, hc.ctx);
        let line = util::doc_id(doc)?;
        let to = params
            .get("to")
            .and_then(Value::as_str)
            .and_then(sip::valid_number)
            .ok_or_else(|| Error::field("to", "a number in international form: + and 8 to 15 digits"))?;
        let usable: Option<(bool, Option<String>)> = sqlx::query_as(
            "select l.enabled and t.enabled and coalesce(l.purpose, 'Calls') = 'Calls', t.outbound_trunk_id from e_phone_line l \
             join e_phone_trunk t on t.tenant_id = l.tenant_id and t.id = l.trunk where l.tenant_id = $1 and l.id = $2",
        )
        .bind(ctx.tenant)
        .bind(line)
        .fetch_optional(&mut **hc.tx)
        .await?;
        let server = meet::server(k).await.ok();
        let (Some((true, Some(_))), Some(server)) = (usable, server) else { return Err(Error::Unavailable(NO_LINE.into())) };
        if !member(hc.tx, ctx.tenant, line, &ctx.email, "calls_out").await? {
            return Err(Error::Forbidden("you do not call out from this line".into()));
        }
        let recent: i64 = sqlx::query_scalar(
            "select count(*) from e_phone_call where tenant_id = $1 and lower(\"user\") = lower($2) and direction = 'Outbound' and started_at > now() - interval '1 minute'",
        )
        .bind(ctx.tenant)
        .bind(&ctx.email)
        .fetch_one(&mut **hc.tx)
        .await?;
        if recent >= DIALS_A_MINUTE {
            return Err(Error::TooManyRequests("ten calls a minute at most: wait a moment".into()));
        }
        let field = |n: &str, max: usize| params.get(n).and_then(Value::as_str).map(|v| util::clean_line(v, max)).filter(|v| !v.is_empty());
        let room = format!("{}-pc-{}", ctx.tenant.simple(), Uuid::new_v4().simple());
        let values = json!({
            "line": line, "direction": "Outbound", "other_number": to, "state": "Dialing", "user": ctx.email.to_lowercase(),
            "started_at": util::ts(Utc::now()), "reference_entity": field("entity", 140), "reference_id": field("record", 36), "room": room, "recording": "None",
        });
        let call = util::doc_id(&k.insert_tx(&util::sys(ctx), hc.tx, "PhoneCall", util::obj(values)).await?)?;
        // Once: a dial the phone server may have acted on is never sent again.
        let mut job = NewJob::new(DIAL, json!({"call": call}));
        job.max_attempts = 1;
        job.dedupe_key = Some(format!("{DIAL}:{call}"));
        ferrum_kernel::jobs::enqueue(hc.tx, ctx.tenant, Some(ctx.user), job).await?;
        let token = pass(k, &server, ctx, &room).await?;
        Ok(Some(json!({"call": call, "url": server.url, "token": token})))
    }
}

pub struct CallHook;

#[async_trait]
impl DocHook for CallHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let (k, ctx) = (hc.kernel, hc.ctx);
        let call = util::doc_id(doc)?;
        match name {
            "answer" => {
                let line: Uuid = s(doc, "line").and_then(|l| l.parse().ok()).ok_or_else(|| Error::NotFound("PhoneCall".into()))?;
                if !member(hc.tx, ctx.tenant, line, &ctx.email, "answers").await? {
                    return Err(Error::Forbidden("you do not answer this line".into()));
                }
                let server = meet::server(k).await.map_err(|_| Error::Unavailable(NO_LINE.into()))?;
                // One person answers: the update from Ringing that returns a row.
                let room: Option<String> = sqlx::query_scalar(
                    "update e_phone_call set state = 'Answered', \"user\" = $3, answered_at = now(), version = version + 1, updated_at = now() \
                     where tenant_id = $1 and id = $2 and state = 'Ringing' returning room",
                )
                .bind(ctx.tenant)
                .bind(call)
                .bind(ctx.email.to_lowercase())
                .fetch_optional(&mut **hc.tx)
                .await?;
                let Some(room) = room else {
                    let who: Option<Option<String>> = sqlx::query_scalar("select \"user\" from e_phone_call where tenant_id = $1 and id = $2")
                        .bind(ctx.tenant)
                        .bind(call)
                        .fetch_optional(&mut **hc.tx)
                        .await?;
                    return Err(Error::Conflict(match who.flatten() {
                        Some(who) => format!("{who} answered it"),
                        None => "the call is no longer ringing".into(),
                    }));
                };
                crate::phone_media::on_answer(hc.kernel, hc.tx, ctx.tenant, call, line).await?;
                let token = pass(k, &server, ctx, &room).await?;
                Ok(Some(json!({"url": server.url, "token": token, "room": room})))
            }
            "hang_up" => {
                let mine = s(doc, "user").is_some_and(|u| u.eq_ignore_ascii_case(&ctx.email));
                if !mine && !ctx.is_admin && !ctx.has_role("Comms Manager") {
                    return Err(Error::Forbidden("only who answered or placed the call, or a Comms Manager, hangs it up".into()));
                }
                if !matches!(s(doc, "state"), Some("Ringing" | "Dialing" | "Answered" | "Voicemail")) {
                    return Ok(Some(json!({"queued": false})));
                }
                close_room(hc.tx, ctx.tenant, Some(ctx.user), call, s(doc, "room").unwrap_or_default()).await?;
                Ok(Some(json!({"queued": true})))
            }
            "record" | "stop_recording" => crate::phone_media::action(hc, name, doc, params).await.map(Some),
            _ => Ok(None),
        }
    }
}

// ───────────────────────────── the callback ─────────────────────────────

/// LiveKit's webhooks, for the whole installation (`POST /api/callbacks/comms/livekit`): signed by LiveKit with the
/// meeting server's secret (a JWT in `Authorization`, HS256, `iss` the API key, `sha256` the body's digest). The workspace
/// is the room's: a phone room's name starts with it; others (meetings) are not this callback's.
pub struct LiveKit;

#[async_trait]
impl ferrum_kernel::hooks::Callback for LiveKit {
    async fn call(&self, k: &Kernel, headers: &BTreeMap<String, String>, body: &[u8]) -> Result<()> {
        verify(k, headers, body).await?;
        let event: Value = serde_json::from_slice(body).map_err(|_| Error::invalid("not an event"))?;
        let room = event["room"]["name"].as_str().or_else(|| event["egressInfo"]["roomName"].as_str()).or_else(|| event["egressInfo"]["room_name"].as_str());
        let Some((room, tenant)) = room.and_then(|r| tenant_of(r).map(|t| (r, t))) else { return Ok(()) };
        if !k.has_package(tenant, "comms").await? {
            return Err(Error::Forbidden("this workspace has no phone".into()));
        }
        let p = &event["participant"];
        let sip_kind = p["kind"] == json!("SIP") || p["kind"] == json!(3);
        let attrs = &p["attributes"];
        let outbound = p["identity"].as_str().and_then(|i| i.strip_prefix("sip-")).and_then(|i| Uuid::parse_str(i).ok());
        match event["event"].as_str().unwrap_or_default() {
            "participant_joined" if sip_kind => match outbound {
                Some(call) if attrs["sip.callStatus"] == json!("active") => answered_out(k, tenant, call).await,
                Some(_) => Ok(()),
                None => ring(k, tenant, room, attrs).await,
            },
            "participant_left" if sip_kind => {
                let call = match outbound {
                    Some(call) => Some(call),
                    None => {
                        let mut tx = k.db.tenant_tx(tenant).await?;
                        let found = sqlx::query_scalar("select id from e_phone_call where tenant_id = $1 and sip_call_id = $2")
                            .bind(tenant)
                            .bind(attrs["sip.callID"].as_str().unwrap_or_default())
                            .fetch_optional(&mut *tx)
                            .await?;
                        tx.commit().await?;
                        found
                    }
                };
                end(k, tenant, call).await
            }
            "room_finished" => {
                let mut tx = k.db.tenant_tx(tenant).await?;
                let calls: Vec<Uuid> =
                    sqlx::query_scalar("select id from e_phone_call where tenant_id = $1 and room = $2").bind(tenant).bind(room).fetch_all(&mut *tx).await?;
                tx.commit().await?;
                for call in calls {
                    end(k, tenant, Some(call)).await?;
                }
                Ok(())
            }
            "egress_ended" => crate::phone_media::egress_ended(k, tenant, &event["egressInfo"]).await,
            _ => Ok(()),
        }
    }
}

/// The webhook's signature, against the current key and the one before while a rotation's overlap lasts, compared in
/// constant time; then its time and the body's digest.
async fn verify(k: &Kernel, headers: &BTreeMap<String, String>, body: &[u8]) -> Result<()> {
    let refused = || Error::Unauthorized("this call was not accepted".into());
    let auth = headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("authorization")).map(|(_, v)| v.trim()).ok_or_else(refused)?;
    let jwt = auth.strip_prefix("Bearer ").unwrap_or(auth);
    let (unsigned, signature) = jwt.rsplit_once('.').ok_or_else(refused)?;
    let given = URL_SAFE_NO_PAD.decode(signature).map_err(|_| refused())?;
    let claims: Value =
        unsigned.split('.').nth(1).and_then(|c| URL_SAFE_NO_PAD.decode(c).ok()).and_then(|c| serde_json::from_slice(&c).ok()).ok_or_else(refused)?;
    let mut signed = false;
    for (key, version) in meet::signers(k).await? {
        if claims["iss"].as_str() != Some(key.as_str()) {
            continue;
        }
        let Ok(mine) = crate::keys::MEET_SECRET.sign_at(k, unsigned.as_bytes(), Some(version)).await else { continue };
        if mine.len() == given.len() && mine.iter().zip(&given).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0 {
            signed = true;
            break;
        }
    }
    let now = Utc::now().timestamp();
    let fresh = claims["exp"].as_i64().is_none_or(|exp| exp + 60 >= now) && claims["nbf"].as_i64().is_none_or(|nbf| nbf - 60 <= now);
    let digest = STANDARD.encode(Sha256::digest(body));
    if !signed || !fresh || claims["sha256"].as_str() != Some(digest.as_str()) {
        return Err(refused());
    }
    Ok(())
}

/// A call came in: one record per SIP call (its id unique; a webhook told twice inserts nothing the second time), a
/// notification for each member who answers the line, and the job that gives up on it when nobody does.
async fn ring(k: &Kernel, tenant: Uuid, room: &str, attrs: &Value) -> Result<()> {
    let (Some(call_id), Some(to)) = (attrs["sip.callID"].as_str(), attrs["sip.trunkPhoneNumber"].as_str()) else { return Ok(()) };
    let from = attrs["sip.phoneNumber"].as_str().map(|n| util::clean_line(n, 40)).filter(|n| !n.is_empty()).unwrap_or_else(|| "unknown".into());
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut tx = k.db.tenant_tx(tenant).await?;
    let line: Option<(Uuid, Option<String>)> = sqlx::query_as(
        "select l.id, l.label from comms_phone_number n join e_phone_line l on l.tenant_id = n.tenant_id and l.id = n.line_id \
         where n.tenant_id = $1 and n.number = $2 and l.enabled",
    )
    .bind(tenant)
    .bind(sip::normal(to))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((line, label)) = line else { return Ok(()) };
    let values = json!({
        "line": line, "direction": "Inbound", "other_number": from, "state": "Ringing", "sip_call_id": util::clean_line(call_id, 200),
        "room": room, "started_at": util::ts(Utc::now()), "recording": "None",
    });
    let call = match k.insert_tx(&sys, &mut tx, "PhoneCall", util::obj(values)).await {
        Ok(saved) => util::doc_id(&saved)?,
        // The same call told again: the unique SIP call id kept the first.
        Err(Error::Conflict(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let people: Vec<Uuid> = sqlx::query_scalar(
        "select u.id from e_phone_line__members m join app_user u on u.tenant_id = m.tenant_id and lower(u.email::text) = lower(m.\"user\") and u.is_active \
         where m.tenant_id = $1 and m.parent_id = $2 and m.answers",
    )
    .bind(tenant)
    .bind(line)
    .fetch_all(&mut *tx)
    .await?;
    let title = format!("Call from {from}");
    for person in people {
        ferrum_kernel::notify::send_kind(&mut tx, tenant, person, "comms.call", "inapp", &title, label.as_deref(), Some("PhoneCall"), Some(call)).await?;
    }
    let mut job = NewJob::new(UNANSWERED, json!({"call": call}));
    job.dedupe_key = Some(format!("{UNANSWERED}:{call}"));
    ferrum_kernel::jobs::enqueue(&mut tx, tenant, None, job).await?;
    tx.commit().await?;
    Ok(())
}

/// An outgoing call was picked up.
async fn answered_out(k: &Kernel, tenant: Uuid, call: Uuid) -> Result<()> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    sqlx::query(
        "update e_phone_call set state = 'Answered', answered_at = now(), version = version + 1, updated_at = now() where tenant_id = $1 and id = $2 and state = 'Dialing'",
    )
    .bind(tenant)
    .bind(call)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn end(k: &Kernel, tenant: Uuid, call: Option<Uuid>) -> Result<()> {
    let Some(call) = call else { return Ok(()) };
    let mut tx = k.db.tenant_tx(tenant).await?;
    finish(k, &mut tx, tenant, call, None, None).await?;
    tx.commit().await?;
    Ok(())
}

// ───────────────────────────── jobs ─────────────────────────────

/// Gives up on a call nobody answered once its line's ring time is over: voicemail where the line asks for it and the
/// meeting server can take it (phone_media.rs), else Missed, and the caller's call is closed.
pub struct Unanswered;

#[async_trait]
impl JobHandler for Unanswered {
    fn kind(&self) -> &'static str {
        UNANSWERED
    }

    fn title(&self) -> &'static str {
        "Unanswered call"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let call: Uuid = job.payload["call"].as_str().and_then(|c| c.parse().ok()).ok_or_else(|| Error::invalid("a call's id"))?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(String, DateTime<Utc>, i64, Option<String>, String, Uuid)> = sqlx::query_as(
            "select c.state, c.started_at, coalesce(l.ring_seconds, 25)::bigint, l.unanswered, c.room, l.id from e_phone_call c \
             join e_phone_line l on l.tenant_id = c.tenant_id and l.id = c.line where c.tenant_id = $1 and c.id = $2 for update of c",
        )
        .bind(tenant)
        .bind(call)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state, started, ring, unanswered, room, line)) = row else { return Ok(json!({"gone": true})) };
        if state != "Ringing" {
            return Ok(json!({"state": state}));
        }
        let left = (started + chrono::Duration::seconds(ring) - Utc::now()).num_seconds();
        if left > 0 {
            return Err(Error::Wait("the call is ringing".into(), left as u64));
        }
        if unanswered.as_deref() == Some("Voicemail") && crate::phone_media::voicemail_on() {
            crate::phone_media::to_voicemail(k, &mut tx, tenant, call, line, &room).await?;
            tx.commit().await?;
            return Ok(json!({"voicemail": true}));
        }
        finish(k, &mut tx, tenant, call, Some("Missed"), None).await?;
        close_room(&mut tx, tenant, None, call, &room).await?;
        tx.commit().await?;
        Ok(json!({"missed": true}))
    }
}

/// Places an outgoing call, at most once: the job runs once (`max_attempts` 1), and asks who is in the room first, so a
/// participant already there is never dialled again. Not reached before sending: Failed, "try again"; no answer after
/// sending: Failed, "it may have rung"; never redialled.
pub struct Dial;

#[async_trait]
impl JobHandler for Dial {
    fn kind(&self) -> &'static str {
        DIAL
    }

    fn title(&self) -> &'static str {
        "Outgoing call"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let call: Uuid = job.payload["call"].as_str().and_then(|c| c.parse().ok()).ok_or_else(|| Error::invalid("a call's id"))?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(String, String, String, String, Option<String>)> = sqlx::query_as(
            "select c.state, c.room, c.other_number, l.line_number, t.outbound_trunk_id from e_phone_call c \
             join e_phone_line l on l.tenant_id = c.tenant_id and l.id = c.line join e_phone_trunk t on t.tenant_id = l.tenant_id and t.id = l.trunk \
             where c.tenant_id = $1 and c.id = $2",
        )
        .bind(tenant)
        .bind(call)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((state, room, to, from, trunk)) = row else { return Ok(json!({"gone": true})) };
        if state != "Dialing" {
            return Ok(json!({"state": state}));
        }
        let identity = format!("sip-{}", call.simple());
        let outcome: std::result::Result<Value, String> = match (meet::server(k).await, trunk) {
            (Ok(server), Some(trunk)) => match sip::call(k, &server, "RoomService", "ListParticipants", json!({"room": room}), sip::room_admin(&room)).await {
                Ok(listed) if listed["participants"].as_array().is_some_and(|ps| ps.iter().any(|p| p["identity"] == json!(identity))) => {
                    return Ok(json!({"already": true}));
                }
                Err(_) => Err("the phone server cannot be reached, try again".into()),
                Ok(_) => {
                    let digits: String = to.chars().filter(char::is_ascii_digit).collect();
                    let body = json!({
                        "sip_trunk_id": trunk, "sip_call_to": to, "sip_number": sip::normal(&from), "room_name": room,
                        "participant_identity": identity, "participant_name": format!("Phone ••{}", &digits[digits.len().saturating_sub(2)..]),
                        "ringing_timeout": "40s", "wait_until_answered": false,
                    });
                    match sip::call(k, &server, "SIP", "CreateSIPParticipant", body, sip::dialer(&room)).await {
                        Ok(answer) => Ok(answer),
                        Err(Error::Unavailable(_)) => Err("the phone server cannot be reached, try again".into()),
                        Err(Error::Invalid(why)) => Err(util::cut(&why, 300)),
                        Err(_) => Err("the phone server did not answer: it may have rung".into()),
                    }
                }
            },
            _ => Err("the phone server cannot be reached, try again".into()),
        };
        match outcome {
            Ok(_) => Ok(json!({"dialled": true})),
            Err(why) => {
                let mut tx = k.db.tenant_tx(tenant).await?;
                finish(k, &mut tx, tenant, call, Some("Failed"), Some(&why)).await?;
                tx.commit().await?;
                Ok(json!({"failed": why}))
            }
        }
    }
}

// ───────────────────────────── routes ─────────────────────────────

/// `/api/app/comms/phone/...`
pub async fn handle(k: &Kernel, ctx: &Ctx, req: &SiteRequest, path: &[&str]) -> Result<SiteResponse> {
    match (req.method.as_str(), path) {
        ("GET", ["status"]) => Ok(ok(status(k, ctx).await?)),
        ("GET", ["calls", id, "recording"]) => crate::phone_media::playback(k, ctx, id.parse().map_err(|_| Error::NotFound("PhoneCall".into()))?).await,
        _ => Err(Error::NotFound("phone endpoint".into())),
    }
}

/// `GET /phone/status`: whether this person can place calls, from which lines, and whether calls are recorded here.
async fn status(k: &Kernel, ctx: &Ctx) -> Result<Value> {
    let server = meet::server(k).await.is_ok();
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let lines: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', l.id, 'number', l.line_number, 'label', l.label) from e_phone_line l \
         join e_phone_trunk t on t.tenant_id = l.tenant_id and t.id = l.trunk \
         where l.tenant_id = $1 and l.enabled and t.enabled and t.outbound_trunk_id is not null and coalesce(l.purpose, 'Calls') = 'Calls' \
         and exists (select 1 from e_phone_line__members m where m.tenant_id = l.tenant_id and m.parent_id = l.id and lower(m.\"user\") = lower($2) and m.calls_out) \
         order by l.line_number",
    )
    .bind(ctx.tenant)
    .bind(&ctx.email)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let lines = if server { lines } else { vec![] };
    Ok(json!({
        "available": !lines.is_empty(), "lines": lines, "manager": ctx.is_admin || ctx.has_role("Comms Manager"),
        "recordings": server && crate::phone_media::recordings_on(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phone_room_names_its_workspace() {
        let t = Uuid::new_v4();
        assert_eq!(tenant_of(&format!("{}-pc-_+4420_ab12", t.simple())), Some(t));
        assert_eq!(tenant_of(&format!("{}-room-{}", t.simple(), t.simple())), None, "a meeting's room is not this callback's");
        assert_eq!(tenant_of("short-pc-x"), None);
    }
}
