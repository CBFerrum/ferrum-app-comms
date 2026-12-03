//! A meeting's waiting room (comms-8). A host turns it on; from then on a person who comes by a guest link waits, and
//! the hosts in the call admit or turn away each one. Members of the workspace are not held.
//!
//! The only safe place to hold someone is before their pass is signed: a person without a pass cannot reach the
//! meeting server at all, so waiting is Comms' own state (`comms_meeting_knock`), not a setting of the call. A waiting
//! person has no sign-in and no live connection, so they ask again every few seconds with the secret they were given
//! when they knocked; only its digest is kept. An admission gives one pass: collecting it sets `pass_given_at` in the
//! same statement that finds it unset.

use crate::meet::room_name;
use crate::util;
use ferrum_kernel::{Error, Kernel, Result, SiteRequest, SiteResponse, Tx};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

/// How long a knock is good for.
const KNOCK_MINUTES: i32 = 10;
/// Most people waiting for one room.
const MAX_WAITING: i64 = 50;
/// Knocks one address makes a minute.
const KNOCKS_PER_MINUTE: u32 = 10;

fn digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// Whether the room's host has the waiting room on (no record yet: off).
async fn on(tx: &mut Tx, tenant: Uuid, room: &str) -> Result<bool> {
    let mode: Option<Option<String>> =
        sqlx::query_scalar("select lobby from e_meeting where tenant_id = $1 and room = $2").bind(tenant).bind(room).fetch_optional(&mut **tx).await?;
    Ok(mode.flatten().as_deref() == Some("Guests"))
}

/// What a guest meets at the waiting room, after their link was proven (`kind` and `id` name the meeting, `name` is
/// how they will be shown): none when the pass may be signed now (the room is off and no knock is held, or this
/// knock was admitted and this is its one collection); else the answer to give instead of a pass.
pub(crate) async fn gate(
    k: &Kernel,
    req: &SiteRequest,
    body: &Map<String, Value>,
    kind: &str,
    id: Uuid,
    title: &str,
    name: &str,
) -> Result<Option<SiteResponse>> {
    let tenant = req.tenant;
    let room = room_name(tenant, kind, id);
    let gone = || Error::NotFound("This link no longer works. Ask the person who invited you for a new one.".into());
    // A knock already held is asked about whatever the switch says now: turning the room off admits nobody by itself.
    if let Some(held) = body.get("knock").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        let (knock, secret) = held.split_once('.').and_then(|(i, s)| Some((Uuid::try_parse(i).ok()?, s))).ok_or_else(gone)?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(String, String, bool, bool)> = sqlx::query_as(
            "select state, secret_digest, pass_given_at is not null, created_at < now() - make_interval(mins => $4) from comms_meeting_knock \
             where tenant_id = $1 and id = $2 and room = $3 for update",
        )
        .bind(tenant)
        .bind(knock)
        .bind(&room)
        .bind(KNOCK_MINUTES)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state, _, collected, stale)) = row.filter(|r| r.1 == digest(secret)) else { return Err(gone()) };
        return match state.as_str() {
            "waiting" if stale => {
                sqlx::query("delete from comms_meeting_knock where tenant_id = $1 and id = $2").bind(tenant).bind(knock).execute(&mut *tx).await?;
                tx.commit().await?;
                Err(Error::NotFound("Nobody let you in. Knock again.".into()))
            }
            "waiting" => Ok(Some(SiteResponse::json(202, &json!({"waiting": true})))),
            "refused" => Err(Error::Forbidden("The host did not let you in.".into())),
            "admitted" if !collected => {
                // One pass per admission: this statement is what finds it unset, and sets it.
                let taken = sqlx::query(
                    "update comms_meeting_knock set pass_given_at = now() where tenant_id = $1 and id = $2 and state = 'admitted' and pass_given_at is null",
                )
                .bind(tenant)
                .bind(knock)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit().await?;
                if taken == 1 { Ok(None) } else { Err(gone()) }
            }
            _ => Err(gone()),
        };
    }
    let mut tx = k.db.tenant_tx(tenant).await?;
    if !on(&mut tx, tenant, &room).await? {
        tx.commit().await?;
        return Ok(None);
    }
    tx.commit().await?;
    k.rate_limit(&format!("comms.knock|{tenant}|{}", req.client_ip), Duration::from_secs(60), KNOCKS_PER_MINUTE, "too many knocks; try again in a minute")
        .await?;
    let secret = util::new_token();
    let knock = Uuid::new_v4();
    let mut tx = k.db.tenant_tx(tenant).await?;
    // Two knocks at the limit at once may both pass the count: a few over is harmless, the count is only a bound.
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from comms_meeting_knock where tenant_id = $1 and room = $2 and state = 'waiting' and created_at > now() - make_interval(mins => $3)",
    )
    .bind(tenant)
    .bind(&room)
    .bind(KNOCK_MINUTES)
    .fetch_one(&mut *tx)
    .await?;
    if waiting >= MAX_WAITING {
        return Err(Error::Unavailable("many people are waiting; try again in a minute".into()));
    }
    sqlx::query("insert into comms_meeting_knock (tenant_id, id, room, name, secret_digest) values ($1, $2, $3, $4, $5)")
        .bind(tenant)
        .bind(knock)
        .bind(&room)
        .bind(util::cut(name, 60))
        .bind(digest(&secret))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(SiteResponse::json(202, &json!({"waiting": true, "knock": format!("{}.{secret}", knock.simple()), "title": title, "name": name}))))
}

/// The people waiting for a room, oldest first, at most fifty (a host's list).
pub(crate) async fn waiting(k: &Kernel, tenant: Uuid, room: &str) -> Result<Value> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id', id, 'name', name, 'waiting_since', created_at) from comms_meeting_knock \
         where tenant_id = $1 and room = $2 and state = 'waiting' and created_at > now() - make_interval(mins => $3) order by created_at, id limit 50",
    )
    .bind(tenant)
    .bind(room)
    .bind(KNOCK_MINUTES)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json!({"knocks": rows}))
}

/// A host's decision on one knock of this meeting: made once (`state = 'waiting'` is in the condition), so admit and
/// turn away at once decide once. The same answer again is the answer; the other one is a conflict.
pub(crate) async fn decide(tx: &mut Tx, tenant: Uuid, room: &str, knock: &str, admit: bool, by: Uuid) -> Result<Value> {
    let id: Uuid = knock.parse().map_err(|_| Error::field("knock", "a person waiting, as the list gave it"))?;
    let want = if admit { "admitted" } else { "refused" };
    let done: Option<Uuid> = sqlx::query_scalar(
        "update comms_meeting_knock set state = $4, decided_by = $5, decided_at = now() \
         where tenant_id = $1 and id = $2 and room = $3 and state = 'waiting' returning id",
    )
    .bind(tenant)
    .bind(id)
    .bind(room)
    .bind(want)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?;
    if done.is_none() {
        let state: Option<String> = sqlx::query_scalar("select state from comms_meeting_knock where tenant_id = $1 and id = $2 and room = $3")
            .bind(tenant)
            .bind(id)
            .bind(room)
            .fetch_optional(&mut **tx)
            .await?;
        match state.as_deref() {
            None => return Err(Error::NotFound("knock".into())),
            Some(s) if s == want => {}
            Some(_) => return Err(Error::Conflict("this person was already let in or turned away".into())),
        }
    }
    Ok(json!({"knock": id, "state": want}))
}

/// Knocks older than a day go (a guest's typed name is kept no longer), for upkeep.
pub(crate) async fn purge(k: &Kernel, tenant: Uuid) -> Result<u64> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let n = sqlx::query("delete from comms_meeting_knock where tenant_id = $1 and created_at < now() - interval '1 day'")
        .bind(tenant)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(n)
}
