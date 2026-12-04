//! A mailbox read and sent through its owner's own sign-in at Google or Microsoft (S2-C4; design `S2-S5-comms.md`
//! 2.4.4 "Mailbox by sign-in"): an EmailAccount with `transport: Connection`. Comms calls the connection's operations
//! (`mail_changes`, `mail_raw`, `mail_send`) and reads their answers through `meta.comms.mail`; it never holds a token.
//!
//! Received mail is stored as the owner (`created_by`, so `if_owner` shows it to them alone), deduplicated by its
//! Message-ID against every other path (IMAP, the webhook), with no app's route taking it: it is a person's mail.

use crate::account::Account;
use crate::util::{self, s};
use base64::Engine as _;
use ferrum_kernel::connections::{self, Call};
use ferrum_kernel::{Ctx, Error, Kernel, Result};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Pages of changes read per account and round.
const MAX_PAGES: usize = 5;
const LAPSED: &str = "Its owner's sign-in at the provider has lapsed or was removed: reconnect it to read and send this mailbox.";

/// `meta.comms.mail` of `connection`'s description, or why it cannot carry a mailbox.
pub(crate) async fn meta_of(k: &Kernel, tenant: Uuid, connection: &str) -> Result<Value> {
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let found = k.connection_defs(&sys).await?.into_iter().find(|c| c["name"] == connection && !c["id"].is_null());
    let Some(c) = found else { return Err(Error::field("connection", "no connection of that name is set up here")) };
    crate::sync::shipped_client(&c["description"])?;
    let lists = c["description"]["apps"].as_array().is_some_and(|a| a.iter().any(|x| x == "comms"));
    let meta = c["description"].pointer("/meta/comms/mail").cloned().unwrap_or(Value::Null);
    if c["enabled"] != json!(true) || !lists || ["changes", "raw", "send"].iter().any(|k| meta.get(*k).is_none()) {
        return Err(Error::field("connection", "that connection does not carry a mailbox for Comms"));
    }
    Ok(meta)
}

/// The system acting for the account's owner (their own sign-in); none when they are no longer active.
pub(crate) async fn owner_ctx(k: &Kernel, tenant: Uuid, owner: &str) -> Result<Option<Ctx>> {
    let schema = k.registry.schema(tenant).await?;
    let mut tx = k.db.tenant_tx(tenant).await?;
    let user = util::user_id(&mut tx, tenant, owner).await?;
    tx.commit().await?;
    Ok(user.map(|user| Ctx { user, email: owner.to_lowercase(), ..Ctx::system(tenant, schema) }))
}

pub(crate) async fn connected(k: &Kernel, ctx: &Ctx, connection: &str) -> Result<bool> {
    Ok(k.personal_connections(ctx).await?.into_iter().any(|c| c["name"] == connection && c["status"] == json!("connected")))
}

async fn call(k: &Kernel, ctx: &Ctx, connection: &str, operation: &str, inputs: Value, key: Option<String>) -> Result<Value> {
    let c = Call { connection: connection.into(), operation: operation.into(), inputs, key, entity: Some("EmailAccount".into()), record: None };
    connections::call(k, ctx, Some("comms"), &c).await
}

fn at<'a>(v: &'a Value, meta: &Value, key: &str) -> Option<&'a Value> {
    meta.get(key).and_then(Value::as_str).and_then(|p| v.pointer(p)).filter(|x| !x.is_null())
}

fn text(v: &Value, meta: &Value, key: &str) -> Option<String> {
    at(v, meta, key).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).filter(|t| !t.is_empty())
}

/// The message ids an answer lists: `items_at`, each item's `each_at` list when there is one, each one's `id`.
fn ids(answer: &Value, meta: &Value) -> Vec<String> {
    let items = at(answer, meta, "items_at").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out = Vec::new();
    for item in items {
        let inner = match meta.get("each_at").and_then(Value::as_str) {
            Some(p) => item.pointer(p).and_then(Value::as_array).cloned().unwrap_or_default(),
            None => vec![item],
        };
        out.extend(inner.iter().filter_map(|i| text(i, meta, "id")));
    }
    out
}

/// A raw message out of `mail_raw`'s answer, as `meta.raw` says (`{at, encoding}` or `{text: true}`).
fn raw_of(answer: &Value, meta: &Value) -> Option<Vec<u8>> {
    if meta["text"] == json!(true) {
        return answer.as_str().map(|t| t.as_bytes().to_vec());
    }
    let encoded = answer.pointer(meta["at"].as_str()?)?.as_str()?;
    match meta["encoding"].as_str() {
        Some("base64url") => base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded.trim_end_matches('=')).ok(),
        Some("base64") => base64::engine::general_purpose::STANDARD.decode(encoded).ok(),
        _ => Some(encoded.as_bytes().to_vec()),
    }
}

/// Whether any of `addresses` is in the workspace's shared contacts.
async fn known(k: &Kernel, tenant: Uuid, addresses: &[String]) -> Result<bool> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let has: bool = sqlx::query_scalar("select to_regclass('e_contact__emails') is not null").fetch_one(&mut *tx).await?;
    let found = has
        && sqlx::query_scalar::<_, bool>("select exists (select 1 from e_contact__emails where tenant_id = $1 and lower(email::text) = any($2))")
            .bind(tenant)
            .bind(addresses)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(found)
}

async fn note(k: &Kernel, tenant: Uuid, account: Uuid, error: Option<&str>, cursor: Option<&str>) -> Result<()> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    sqlx::query(
        "update e_email_account set last_polled_at = now(), last_poll_error = $3, mail_cursor = coalesce($4, mail_cursor) where tenant_id = $1 and id = $2",
    )
    .bind(tenant)
    .bind(account)
    .bind(error.map(|e| util::cut(e, 1000)))
    .bind(cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Upkeep: reads each due mailbox by sign-in (its `poll_interval_minutes`) while `budget` lasts: messages stored.
pub async fn poll_due(k: &Kernel, tenant: Uuid, budget: Duration) -> Result<usize> {
    let started = Instant::now();
    let mut tx = k.db.tenant_tx(tenant).await?;
    let due: Vec<(Uuid, String, String, bool, Option<String>)> = sqlx::query_as(
        "select id, coalesce(connection, ''), coalesce(owner, ''), coalesce(known_only, true), mail_cursor from e_email_account \
         where tenant_id = $1 and transport = 'Connection' \
         and (last_polled_at is null or last_polled_at + make_interval(mins => greatest(coalesce(poll_interval_minutes, 5), 1)::int) <= now() + interval '5 seconds') \
         order by last_polled_at nulls first limit 20",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut stored = 0;
    for (id, connection, owner, known_only, cursor) in due {
        if started.elapsed() > budget {
            break;
        }
        match poll(k, tenant, id, &connection, &owner, known_only, cursor).await {
            Ok(n) => stored += n,
            Err(e) => {
                tracing::warn!(%tenant, account = %id, "mailbox by sign-in: {e}");
                note(k, tenant, id, Some(&e.to_string()), None).await?;
            }
        }
    }
    Ok(stored)
}

async fn poll(k: &Kernel, tenant: Uuid, id: Uuid, connection: &str, owner: &str, known_only: bool, cursor: Option<String>) -> Result<usize> {
    let Some(ctx) = owner_ctx(k, tenant, owner).await? else {
        note(k, tenant, id, Some("Its owner is no longer an active person here."), None).await?;
        return Ok(0);
    };
    if !connected(k, &ctx, connection).await? {
        note(k, tenant, id, Some(LAPSED), None).await?;
        return Ok(0);
    }
    let meta = meta_of(k, tenant, connection).await?;
    let mut tx = k.db.tenant_tx(tenant).await?;
    let account = crate::account::load(k, &mut tx, tenant, id).await?.ok_or_else(|| Error::NotFound("Email Account".into()))?;
    tx.commit().await?;
    // The first read takes where the mailbox is now (Google's profile), and lists what is there.
    let (mut cursor, first) = match cursor {
        Some(c) => (Some(c), None),
        None => match meta.get("first").filter(|f| f["operation"].is_string()) {
            Some(f) => {
                let profile = call(k, &ctx, connection, f["operation"].as_str().unwrap_or_default(), json!({}), None).await?;
                (text(&profile, f, "cursor_at"), Some(f.clone()))
            }
            None => (None, None),
        },
    };
    let mut stored = 0;
    let mut page: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let listed = first.as_ref().map(|_| Value::Null).unwrap_or_else(|| json!(cursor));
        let answer = call(k, &ctx, connection, "mail_changes", json!({"cursor": listed, "page": page}), None).await?;
        let changes = first.as_ref().unwrap_or(&meta["changes"]);
        for mid in ids(&answer, changes) {
            let raw = call(k, &ctx, connection, "mail_raw", json!({"id": mid}), None).await?;
            let Some(raw) = raw_of(&raw, &meta["raw"]) else { continue };
            if known_only {
                let Ok(mail) = crate::inbound::parse_mime(&raw) else { continue };
                let mut people: Vec<String> = mail.to.iter().chain(&mail.cc).map(|a| a.to_lowercase()).collect();
                people.extend(mail.from.as_ref().map(|f| f.1.to_lowercase()));
                if !known(k, tenant, &people).await? {
                    continue;
                }
            }
            if matches!(crate::inbound::ingest_personal(k, &ctx, &account, &raw).await, Ok(crate::inbound::Ingested::Created(_))) {
                stored += 1;
            }
        }
        page = text(&answer, &meta["changes"], "next_at");
        if first.is_none()
            && let Some(c) = text(&answer, &meta["changes"], "cursor_at")
        {
            cursor = Some(c);
        }
        if page.is_none() {
            break;
        }
    }
    note(k, tenant, id, None, cursor.as_deref()).await?;
    Ok(stored)
}

/// Sends `message` (the whole MIME message `mail::build` made) through the account owner's own sign-in, as
/// `meta.comms.mail.send` says to encode it. `Err(true)` is worth trying again.
pub(crate) async fn send(k: &Kernel, tenant: Uuid, account: &Account, message: &[u8], key: &str) -> std::result::Result<(), (bool, String)> {
    let fail = |e: Error| (matches!(e, Error::Unavailable(_) | Error::RetryAfter(..) | Error::Retryable(_)), e.to_string());
    let (Some(connection), Some(owner)) = (account.connection.as_deref(), account.owner.as_deref()) else {
        return Err((false, format!("the email account {} names no connection", account.name)));
    };
    let ctx = match owner_ctx(k, tenant, owner).await {
        Ok(Some(c)) => c,
        Ok(None) => return Err((false, "its owner is no longer an active person here".into())),
        Err(e) => return Err(fail(e)),
    };
    let meta = meta_of(k, tenant, connection).await.map_err(fail)?;
    let raw = match meta["send"]["encoding"].as_str() {
        Some("base64url") => base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(message),
        Some("base64") => base64::engine::general_purpose::STANDARD.encode(message),
        _ => String::from_utf8_lossy(message).to_string(),
    };
    call(k, &ctx, connection, "mail_send", json!({"raw": raw, "key": key}), Some(format!("mail:{key}"))).await.map(|_| ()).map_err(fail)
}

/// Whether `doc`'s transport is a sign-in.
pub(crate) fn by_sign_in(doc: &ferrum_kernel::Doc) -> bool {
    s(doc, "transport") == Some("Connection")
}
