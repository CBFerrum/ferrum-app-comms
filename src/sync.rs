//! A person's calendars at Google or Microsoft kept in step with Ferrum through their own sign-in (design
//! `S2-S5-comms.md` 2.4). The provider is a connection description (`docs/connectors/*.json`, offered switched off);
//! Comms reads its answers only through the pointers of the description's `meta.comms`, so no provider is named here.
//!
//! - **Links** (`comms_calendar_link`): one row per outside event, with the content both sides last agreed on
//!   (`content_hash`). A pulled change writes the hash it applied, so the push sees no difference (no loop); a side
//!   whose content hashes differently has changed.
//! - **Pull**: page by page, each page's changes and its cursor in one transaction. An item whose `ours` decodes to an
//!   event of ours finds its link even when the push's link was lost; the same invitation by mail and by sync is one
//!   event (`owner`, `ical_uid`); both changed: the newer wins.
//! - **Push** (the `sync_out` calendar only): outside calls first, then one short transaction per result; never a call
//!   inside a transaction. Creates are upserts at the provider (Google `events/import` by iCalUID, Graph
//!   `transactionId`); a link is changed by compare-and-set on its hash.
//! - A lapsed sign-in marks the calendar Needs Reconnecting and keeps its copies, which keep counting busy.

use crate::calendar::{self, ATTENDEES};
use crate::recur;
use crate::util::{self, b, s};
use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use ferrum_kernel::connections::{self, Call};
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, Tx};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The job that keeps one calendar in step: one at a time per calendar (its dedupe key).
pub(crate) const JOB: &str = "comms.calendar.sync";
/// Told to other apps when a pull changed someone's busy times.
pub(crate) const BUSY_CHANGED: &str = "comms.calendar_busy_changed";
/// The pulled window: from 30 days ago to a year ahead; the pushed one: from now to 180 days ahead.
const PULL_BACK_DAYS: i64 = 30;
const PULL_AHEAD_DAYS: i64 = 365;
const PUSH_AHEAD_DAYS: i64 = 180;
/// Pages read in one run; the rest next run, from the cursor kept.
const MAX_PAGES: usize = 10;
/// Every 30 days the cursor is dropped and the window read whole again.
const FULL_PASS_DAYS: i64 = 30;
/// The widest `busy` asks.
const MAX_BUSY_DAYS: i64 = 62;
const NOT_SIGNED_IN: &str = "Its owner's sign-in at the provider has lapsed or was removed: reconnect to carry on. Its events stay and still count as busy.";

// ───────────────────────────── the description's pointers ─────────────────────────────

/// `meta.comms` of `connection`'s description, or why it cannot keep calendars in step: it is not set up here, it is
/// switched off, it does not list Comms in `apps`, or it says nothing of calendars.
pub(crate) async fn meta_of(k: &Kernel, tenant: Uuid, connection: &str) -> Result<Value> {
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let found = k.connection_defs(&sys).await?.into_iter().find(|c| c["name"] == connection && !c["id"].is_null());
    let Some(c) = found else { return Err(Error::field("connection", "no connection of that name is set up here")) };
    if c["enabled"] != json!(true) {
        return Err(Error::field("connection", "that connection is switched off"));
    }
    shipped_client(&c["description"])?;
    let lists = c["description"]["apps"].as_array().is_some_and(|a| a.iter().any(|x| x == "comms"));
    let meta = c["description"].pointer("/meta/comms").cloned().unwrap_or(Value::Null);
    if !lists || ["calendars", "changes", "event"].iter().any(|k| !meta[*k].is_object()) {
        return Err(Error::field("connection", "that connection does not describe calendars for Comms"));
    }
    Ok(meta)
}

/// The words a connection still holding the client id it shipped with is refused in.
pub(crate) const SHIPPED_CLIENT: &str = "an administrator must put in the workspace's own client id at the provider first";

/// Refuses a description whose client id is still the placeholder Comms ships (`set-your-…`): nobody connects through
/// it until an administrator has put in their own (Google's and Microsoft's descriptions are offered switched off).
pub(crate) fn shipped_client(description: &Value) -> Result<()> {
    let id = description.pointer("/auth/provider/client_id").and_then(Value::as_str).unwrap_or_default();
    if id.trim().starts_with("set-your-") {
        return Err(Error::field("connection", SHIPPED_CLIENT));
    }
    Ok(())
}

/// What `meta[key]` points at in `v`, when it is there and not null.
fn at<'a>(v: &'a Value, meta: &Value, key: &str) -> Option<&'a Value> {
    meta.get(key).and_then(Value::as_str).and_then(|p| v.pointer(p)).filter(|x| !x.is_null())
}

fn text(v: &Value, meta: &Value, key: &str) -> Option<String> {
    at(v, meta, key).map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).filter(|t| !t.is_empty())
}

/// Whether `meta[key]` holds of `v`: a pointer to a true (or present) value, or `{at, equals}` (`equals` left out: present).
fn holds(v: &Value, meta: &Value, key: &str) -> bool {
    match meta.get(key) {
        Some(Value::String(p)) => v.pointer(p).is_some_and(|x| x.as_bool().unwrap_or(!x.is_null())),
        Some(Value::Object(o)) => {
            let found = o.get("at").and_then(Value::as_str).and_then(|p| v.pointer(p)).filter(|x| !x.is_null());
            match o.get("equals") {
                None => found.is_some(),
                Some(want) => found.is_some_and(|x| x == want || x.to_string().trim_matches('"') == want.to_string().trim_matches('"')),
            }
        }
        _ => false,
    }
}

// ───────────────────────────── what both sides agree on ─────────────────────────────

/// An event's content as both sides keep it: what the hash covers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Fields {
    pub subject: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub location: String,
    pub description: String,
    pub cancelled: bool,
    pub free: bool,
}

impl Fields {
    /// sha256 of the canonical JSON of the content (texts trimmed, times to the second in UTC, CRLF as LF).
    pub(crate) fn hash(&self) -> String {
        let v = json!({
            "subject": self.subject.trim(), "start": self.start.timestamp(), "end": self.end.timestamp(), "all_day": self.all_day,
            "location": self.location.trim(), "description": self.description.replace("\r\n", "\n").trim(), "cancelled": self.cancelled, "free": self.free,
        });
        hex::encode(Sha256::digest(v.to_string()))
    }

    /// The event as the description's templates read it (`inputs.event`).
    fn input(&self) -> Value {
        let naive = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S").to_string();
        let day = |t: DateTime<Utc>| t.format("%Y-%m-%d").to_string();
        json!({
            "subject": self.subject, "description": self.description, "location": self.location, "free": self.free, "all_day": self.all_day,
            "start": self.start.format("%Y-%m-%dT%H:%M:%SZ").to_string(), "end": self.end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "start_utc": naive(self.start), "end_utc": naive(self.end), "start_date": day(self.start), "end_date": day(self.end),
        })
    }

    /// The record's fields for these.
    fn doc(&self) -> Doc {
        util::obj(json!({
            "subject": if self.subject.trim().is_empty() { "(no title)" } else { self.subject.as_str() },
            "starts_at": util::ts(self.start), "ends_at": util::ts(self.end), "all_day": self.all_day,
            "location": (!self.location.is_empty()).then_some(&self.location), "description": (!self.description.is_empty()).then_some(&self.description),
            "free": self.free,
        }))
    }
}

/// A record's content, for its occurrence `at` (start, end) or the event itself.
pub(crate) fn local(doc: &Doc, at: Option<(DateTime<Utc>, DateTime<Utc>)>) -> Option<Fields> {
    let (start, end) = match at {
        Some(t) => t,
        None => (util::time(doc, "starts_at")?, util::time(doc, "ends_at")?),
    };
    Some(Fields {
        subject: s(doc, "subject").unwrap_or_default().to_string(),
        start,
        end,
        all_day: b(doc, "all_day"),
        location: s(doc, "location").unwrap_or_default().to_string(),
        description: s(doc, "description").unwrap_or_default().to_string(),
        cancelled: s(doc, "status") == Some("Cancelled"),
        free: b(doc, "free"),
    })
}

/// The id Ferrum writes an event (or one occurrence of a series) under at the provider: only `0-9 a-v`, a valid
/// Google event id and Graph `transactionId`.
pub(crate) fn ours(event: Uuid, occurrence: Option<DateTime<Utc>>) -> String {
    format!("fe{}{}", event.simple(), occurrence.map(|o| format!("o{:x}", o.timestamp())).unwrap_or_default())
}

/// [`ours`] read back (an iCalUID carries `@ferrum` after it).
pub(crate) fn decode(v: &str) -> Option<(Uuid, Option<DateTime<Utc>>)> {
    let rest = v.split('@').next()?.strip_prefix("fe")?;
    let (id, occ) = match rest.split_once('o') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    if id.len() != 32 {
        return None;
    }
    let id = Uuid::parse_str(id).ok()?;
    let occ = match occ {
        Some(h) => Some(DateTime::from_timestamp(i64::from_str_radix(h, 16).ok()?, 0)?),
        None => None,
    };
    Some((id, occ))
}

/// One outside event, read through the pointers.
#[derive(Debug, Clone)]
pub(crate) struct Remote {
    pub id: String,
    pub ours: Option<(Uuid, Option<DateTime<Utc>>)>,
    pub removed: bool,
    pub fields: Fields,
    pub mine: bool,
    pub updated: Option<DateTime<Utc>>,
    pub etag: Option<String>,
    pub ical_uid: Option<String>,
}

fn moment(v: Option<String>, date: Option<String>) -> Option<(DateTime<Utc>, bool)> {
    if let Some(t) = v.as_deref().and_then(|t| util::parse_ts(t).or_else(|| util::parse_ts(&format!("{t}Z")))) {
        return Some((t, false));
    }
    let d = NaiveDate::parse_from_str(date.as_deref()?, "%Y-%m-%d").ok()?;
    Some((d.and_time(chrono::NaiveTime::MIN).and_utc(), true))
}

/// `item` as [`Remote`], `meta` being `meta.comms.event`; none when it has no id (or, not removed, no times).
pub(crate) fn remote(item: &Value, meta: &Value) -> Option<Remote> {
    let id = text(item, meta, "id")?;
    let removed = holds(item, meta, "removed");
    let start = moment(text(item, meta, "start"), text(item, meta, "start_date"));
    let end = moment(text(item, meta, "end"), text(item, meta, "end_date"));
    let (start, end, dated) = match (start, end) {
        (Some((a, da)), Some((b, _))) => (a, b.max(a), da),
        _ if removed => (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MIN_UTC, false),
        _ => return None,
    };
    Some(Remote {
        ours: text(item, meta, "ours").as_deref().and_then(decode),
        removed,
        fields: Fields {
            subject: util::clean_line(&text(item, meta, "subject").unwrap_or_default(), 140),
            start,
            end,
            all_day: dated || holds(item, meta, "all_day"),
            location: util::clean_line(&text(item, meta, "location").unwrap_or_default(), 140),
            description: util::cut(&text(item, meta, "description").unwrap_or_default(), 10_000),
            cancelled: false,
            free: holds(item, meta, "free"),
        },
        mine: holds(item, meta, "mine"),
        updated: text(item, meta, "updated").as_deref().and_then(util::parse_ts),
        etag: text(item, meta, "etag").map(|e| util::cut(&e, 500)),
        ical_uid: text(item, meta, "ical_uid").map(|u| util::cut(&u, 140)),
        id: util::cut(&id, 1024),
    })
}

// ───────────────────────────── one calendar ─────────────────────────────

#[derive(Debug, Clone)]
struct Cal {
    tenant: Uuid,
    id: Uuid,
    owner: String,
    connection: String,
    remote_id: String,
    sync_out: bool,
}

async fn calendar_row(k: &Kernel, tenant: Uuid, id: Uuid) -> Result<Option<Cal>> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let row: Option<(String, String, String, bool)> = sqlx::query_as(
        "select owner, connection, coalesce(remote_id, ''), coalesce(sync_out, false) from e_calendar \
         where tenant_id = $1 and id = $2 and coalesce(connection, '') <> ''",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|(owner, connection, remote_id, sync_out)| Cal { tenant, id, owner, connection, remote_id, sync_out }))
}

/// The system acting for the calendar's owner, as app Comms calls their own sign-in; what it writes came from outside
/// (`origin`), so no invitation, notice or push is set going by it. None when the owner is no longer active.
async fn owner_ctx(k: &Kernel, cal: &Cal) -> Result<Option<Ctx>> {
    let schema = k.registry.schema(cal.tenant).await?;
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    let user = util::user_id(&mut tx, cal.tenant, &cal.owner).await?;
    tx.commit().await?;
    Ok(user.map(|user| Ctx { user, email: cal.owner.clone(), origin: Some("outside".into()), ..Ctx::system(cal.tenant, schema) }))
}

/// The person's sign-in to `connection`: `connected`, `needs_reconnecting`, or none.
async fn sign_in(k: &Kernel, ctx: &Ctx, connection: &str) -> Result<Option<String>> {
    Ok(k.personal_connections(ctx).await?.into_iter().find(|c| c["name"] == connection).and_then(|c| c["status"].as_str().map(str::to_string)))
}

async fn call(k: &Kernel, ctx: &Ctx, connection: &str, operation: &str, inputs: Value, key: Option<String>) -> Result<Value> {
    let c = Call { connection: connection.into(), operation: operation.into(), inputs, key, entity: Some("Calendar".into()), record: None };
    connections::call(k, ctx, Some("comms"), &c).await
}

/// Queues a sync of `calendar`: one at a time (a second is the first).
pub(crate) async fn queue(tx: &mut Tx, tenant: Uuid, calendar: Uuid) -> Result<Uuid> {
    let mut job = NewJob::new(JOB, json!({"calendar": calendar}));
    job.dedupe_key = Some(format!("{JOB}:{calendar}"));
    ferrum_kernel::jobs::enqueue(tx, tenant, None, job).await
}

/// Queues a push for each of `people` who keeps an outside calendar receiving their events (an event of theirs changed).
pub(crate) async fn queue_for(tx: &mut Tx, tenant: Uuid, people: &[String]) -> Result<()> {
    if people.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_calendar where tenant_id = $1 and owner = any($2) and coalesce(sync_out, false) and coalesce(connection, '') <> ''",
    )
    .bind(tenant)
    .bind(people)
    .fetch_all(&mut **tx)
    .await?;
    for id in ids {
        queue(tx, tenant, id).await?;
    }
    Ok(())
}

/// Upkeep: queues the sync of every synced calendar not synced for 5 minutes; one that failed waits `2^failures`
/// minutes after its last try, at most a day.
pub async fn due(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_calendar where tenant_id = $1 and coalesce(connection, '') <> '' \
         and (synced_at is null or synced_at < now() - interval '5 minutes') \
         and (coalesce(sync_failures, 0) = 0 or updated_at < now() - least(interval '1 day', make_interval(mins => power(2, least(sync_failures, 11))::int))) \
         limit 500",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    for id in &ids {
        queue(&mut tx, tenant, *id).await?;
    }
    tx.commit().await?;
    Ok(ids.len())
}

async fn mark(k: &Kernel, cal: &Cal, state: &str, note: Option<&str>, failed: bool) -> Result<()> {
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    sqlx::query(
        "update e_calendar set sync_state = $3, sync_note = $4, updated_at = now(), \
         sync_failures = case when $5 then coalesce(sync_failures, 0) + 1 else coalesce(sync_failures, 0) end where tenant_id = $1 and id = $2",
    )
    .bind(cal.tenant)
    .bind(cal.id)
    .bind(state)
    .bind(note.map(|n| util::cut(n, 1000)))
    .bind(failed)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

fn widen(span: &mut Option<(DateTime<Utc>, DateTime<Utc>)>, a: DateTime<Utc>, b: DateTime<Utc>) {
    if a == DateTime::<Utc>::MIN_UTC {
        return;
    }
    *span = Some(match *span {
        Some((x, y)) => (x.min(a), y.max(b)),
        None => (a, b),
    });
}

// ───────────────────────────── pull ─────────────────────────────

#[derive(Debug, Clone, sqlx::FromRow)]
struct Link {
    remote_id: String,
    event_id: Option<Uuid>,
    occurrence: Option<DateTime<Utc>>,
    origin: String,
    content_hash: String,
    gone_there: bool,
}

const LINK: &str = "select remote_id, event_id, case when occurrence = '-infinity' then null else occurrence end as occurrence, origin, content_hash, gone_there \
                    from comms_calendar_link where tenant_id = $1 and calendar_id = $2";

/// Reads the calendar's changes since its cursor (or its window), at most [`MAX_PAGES`] pages: the span of busy time
/// they changed.
async fn pull(k: &Kernel, ctx: &Ctx, cal: &Cal, meta: &Value) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    let now = util::now();
    let (from, to) = (now - Duration::days(PULL_BACK_DAYS), now + Duration::days(PULL_AHEAD_DAYS));
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    let kept: Option<(Option<String>, DateTime<Utc>)> =
        sqlx::query_as("select cursor, window_from from comms_calendar_cursor where tenant_id = $1 and calendar_id = $2")
            .bind(cal.tenant)
            .bind(cal.id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    // The whole window again every 30 days (idempotent by links and hashes).
    let mut state: Value = match kept {
        Some((Some(c), since)) if since > from - Duration::days(FULL_PASS_DAYS) => serde_json::from_str(&c).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    };
    let (changes, event) = (&meta["changes"], &meta["event"]);
    let mut span = None;
    let mut reset = false;
    for _ in 0..MAX_PAGES {
        let fresh = state.get("cursor").is_none_or(Value::is_null) && state.get("page").is_none_or(Value::is_null);
        let inputs = json!({"calendar": cal.remote_id, "cursor": state["cursor"], "page": state["page"], "from": util::ts(from), "to": util::ts(to)});
        let answer = call(k, ctx, &cal.connection, "events_changes", inputs, None).await?;
        if holds(&answer, changes, "reset") {
            // The provider forgot the cursor: read the window whole again, once.
            if fresh || reset {
                return Err(Error::invalid("the provider refused to read the calendar's window"));
            }
            reset = true;
            state = json!({});
            continue;
        }
        let items = at(&answer, changes, "items_at").and_then(Value::as_array).cloned().unwrap_or_default();
        let next = match (text(&answer, changes, "next_at"), text(&answer, changes, "cursor_at")) {
            (Some(page), _) => json!({"cursor": state["cursor"], "page": page}),
            (None, Some(cursor)) => json!({"cursor": cursor}),
            (None, None) => json!({"cursor": state["cursor"]}),
        };
        let mut tx = k.db.tenant_tx(cal.tenant).await?;
        for item in &items {
            if let Some(r) = remote(item, event)
                && let Some((a, b)) = apply(k, &mut tx, ctx, cal, &r).await?
            {
                widen(&mut span, a, b);
            }
        }
        sqlx::query(
            "insert into comms_calendar_cursor (tenant_id, calendar_id, cursor, window_from, window_to) values ($1, $2, $3, $4, $5) \
             on conflict (tenant_id, calendar_id) do update set cursor = excluded.cursor, window_to = excluded.window_to, \
             window_from = case when $6 then excluded.window_from else comms_calendar_cursor.window_from end",
        )
        .bind(cal.tenant)
        .bind(cal.id)
        .bind(next.to_string())
        .bind(from)
        .bind(to)
        .bind(fresh)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        state = next;
        if state.get("page").is_none_or(Value::is_null) {
            break;
        }
    }
    Ok(span)
}

/// One pulled item in the page's transaction: the span of busy time it changed.
async fn apply(k: &Kernel, tx: &mut Tx, ctx: &Ctx, cal: &Cal, r: &Remote) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    let mut link: Option<Link> = sqlx::query_as(sqlx::AssertSqlSafe(format!("{LINK} and remote_id = $3 for update")))
        .bind(cal.tenant)
        .bind(cal.id)
        .bind(&r.id)
        .fetch_optional(&mut **tx)
        .await?;
    // Our own write whose link was lost (or not yet committed when the item was read): found by our key.
    if link.is_none()
        && let Some((event, occ)) = r.ours
    {
        link = sqlx::query_as(sqlx::AssertSqlSafe(format!("{LINK} and event_id = $3 and occurrence = coalesce($4, '-infinity'::timestamptz) for update")))
            .bind(cal.tenant)
            .bind(cal.id)
            .bind(event)
            .bind(occ)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(l) = &mut link {
            sqlx::query("update comms_calendar_link set remote_id = $4, updated_at = now() where tenant_id = $1 and calendar_id = $2 and remote_id = $3")
                .bind(cal.tenant)
                .bind(cal.id)
                .bind(&l.remote_id)
                .bind(&r.id)
                .execute(&mut **tx)
                .await?;
            l.remote_id = r.id.clone();
        }
        // No link at all (it was lost): our event, while it is here, is linked again as ours, never copied as theirs.
        if link.is_none() && !r.removed {
            let here: bool = sqlx::query_scalar("select exists (select 1 from e_calendar_event where tenant_id = $1 and id = $2)")
                .bind(cal.tenant)
                .bind(event)
                .fetch_one(&mut **tx)
                .await?;
            if here {
                sqlx::query(
                    "insert into comms_calendar_link (tenant_id, calendar_id, remote_id, event_id, occurrence, origin, content_hash, etag) \
                     values ($1, $2, $3, $4, coalesce($5, '-infinity'::timestamptz), 'here', $6, $7) on conflict do nothing",
                )
                .bind(cal.tenant)
                .bind(cal.id)
                .bind(&r.id)
                .bind(event)
                .bind(occ)
                .bind(r.fields.hash())
                .bind(&r.etag)
                .execute(&mut **tx)
                .await?;
                return Ok(None);
            }
        }
    }
    let busy = |f: &Fields| (!f.free).then_some((f.start, f.end));
    if r.removed {
        let Some(l) = link else { return Ok(None) };
        if l.origin == "here" {
            // The person removed our copy there: never pushed again.
            sqlx::query("update comms_calendar_link set gone_there = true, updated_at = now() where tenant_id = $1 and calendar_id = $2 and remote_id = $3")
                .bind(cal.tenant)
                .bind(cal.id)
                .bind(&r.id)
                .execute(&mut **tx)
                .await?;
            return Ok(None);
        }
        let mut span = None;
        if let Some(e) = l.event_id
            && let Ok(doc) = k.get_tx(ctx, tx, "CalendarEvent", e, true).await
        {
            span = local(&doc, None).and_then(|f| busy(&f));
            k.delete_tx(ctx, tx, "CalendarEvent", e, None).await?;
        }
        delete_link(tx, cal, &r.id).await?;
        return Ok(span);
    }
    let h = r.fields.hash();
    let Some(l) = link else {
        // The same invitation, taken by mail already: one event.
        let existing: Option<Uuid> = match &r.ical_uid {
            Some(uid) => {
                sqlx::query_scalar("select id from e_calendar_event where tenant_id = $1 and owner = $2 and ical_uid = $3")
                    .bind(cal.tenant)
                    .bind(&cal.owner)
                    .bind(uid)
                    .fetch_optional(&mut **tx)
                    .await?
            }
            None => None,
        };
        let (event, made) = match existing {
            Some(e) => (e, false),
            None => {
                let mut doc = r.fields.doc();
                doc.extend(util::obj(json!({
                    "owner": cal.owner, "calendar": cal.id, "synced_from": cal.id, "fetched": !r.mine, "ical_uid": r.ical_uid, "status": "Confirmed",
                })));
                (util::doc_id(&k.insert_tx(ctx, tx, "CalendarEvent", doc).await?)?, true)
            }
        };
        sqlx::query(
            "insert into comms_calendar_link (tenant_id, calendar_id, remote_id, event_id, origin, content_hash, etag) values ($1, $2, $3, $4, 'there', $5, $6) \
             on conflict do nothing",
        )
        .bind(cal.tenant)
        .bind(cal.id)
        .bind(&r.id)
        .bind(event)
        .bind(&h)
        .bind(&r.etag)
        .execute(&mut **tx)
        .await?;
        return Ok(if made { busy(&r.fields) } else { None });
    };
    if l.content_hash == h {
        // An echo of our own write, or nothing new.
        set_link(tx, cal, &r.id, &h, r.etag.as_deref(), None).await?;
        return Ok(None);
    }
    let Some(event) = l.event_id else { return Ok(None) };
    let Ok(doc) = k.get_tx(ctx, tx, "CalendarEvent", event, true).await else {
        // Deleted here: the push deletes it there.
        return Ok(None);
    };
    let mine = local(&doc, l.occurrence.map(|o| (o, o + (r.fields.end - r.fields.start)))).map(|f| f.hash());
    let changed_here = mine.as_deref() != Some(l.content_hash.as_str());
    if changed_here && util::time(&doc, "updated_at").zip(r.updated).is_none_or(|(here, there)| here > there) {
        // Both changed: the newer wins, ours here; the push writes it.
        return Ok(None);
    }
    let mut span = local(&doc, None).and_then(|f| busy(&f));
    // One occurrence of a series of ours changed there: ours wins (the push writes it back); a single event takes it.
    if l.occurrence.is_none() {
        k.update_tx(ctx, tx, "CalendarEvent", event, r.fields.doc(), doc.get("version").and_then(Value::as_i64)).await?;
        if let Some((a, b)) = busy(&r.fields) {
            widen(&mut span, a, b);
        }
        set_link(tx, cal, &l.remote_id, &h, r.etag.as_deref(), None).await?;
    }
    Ok(span)
}

async fn delete_link(tx: &mut Tx, cal: &Cal, remote_id: &str) -> Result<()> {
    sqlx::query("delete from comms_calendar_link where tenant_id = $1 and calendar_id = $2 and remote_id = $3")
        .bind(cal.tenant)
        .bind(cal.id)
        .bind(remote_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Sets a link's agreed content; with `was`, only while it still holds that (compare and set): whether it did.
async fn set_link(tx: &mut Tx, cal: &Cal, remote_id: &str, hash: &str, etag: Option<&str>, was: Option<&str>) -> Result<bool> {
    let n = sqlx::query(
        "update comms_calendar_link set content_hash = $4, etag = coalesce($5, etag), updated_at = now() \
         where tenant_id = $1 and calendar_id = $2 and remote_id = $3 and ($6::text is null or content_hash = $6)",
    )
    .bind(cal.tenant)
    .bind(cal.id)
    .bind(remote_id)
    .bind(hash)
    .bind(etag)
    .bind(was)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(n == 1)
}

// ───────────────────────────── push ─────────────────────────────

/// What Ferrum wants at the provider: each event the owner organises here (or accepted here), not cancelled, alone or
/// each occurrence of its series, in the pushed window.
async fn desired(k: &Kernel, cal: &Cal) -> Result<Vec<(Uuid, Option<DateTime<Utc>>, Fields)>> {
    let now = util::now();
    let (from, to) = (now, now + Duration::days(PUSH_AHEAD_DAYS));
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select to_jsonb(e) from e_calendar_event e where e.tenant_id = $1 and e.status <> 'Cancelled' \
         and ((e.owner = $2 and e.synced_from is null and not coalesce(e.fetched, false)) \
              or exists (select 1 from {ATTENDEES} a where a.tenant_id = e.tenant_id and a.parent_id = e.id and a.email = $2 and a.response = 'Accepted')) \
         and e.starts_at < $4 and (e.recurrence is not null or e.ends_at > $3) order by e.starts_at limit 5000"
    )))
    .bind(cal.tenant)
    .bind(&cal.owner)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = Vec::new();
    for v in rows {
        let doc = calendar::normalize(util::obj(v));
        let (Some(id), Some(sr)) = (util::id(&doc, "id"), calendar::series(&doc)) else { continue };
        if sr.rule.is_some() {
            for (a, b) in recur::occurrences(&sr, from, to) {
                out.extend(local(&doc, Some((a, b))).map(|f| (id, Some(a), f)));
            }
        } else {
            out.extend(local(&doc, None).map(|f| (id, None, f)));
        }
    }
    Ok(out)
}

async fn links(k: &Kernel, cal: &Cal) -> Result<Vec<Link>> {
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(LINK)).bind(cal.tenant).bind(cal.id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}

/// Writes Ferrum's changes out (`out`: the calendar receives the owner's events), then removes there what is gone here.
/// Each call is made outside any transaction; its result is kept in a short one.
async fn push(k: &Kernel, ctx: &Ctx, cal: &Cal, meta: &Value, out: bool) -> Result<()> {
    let event = &meta["event"];
    let have = links(k, cal).await?;
    let mut wanted = std::collections::BTreeSet::new();
    if out {
        for (id, occ, fields) in desired(k, cal).await? {
            wanted.insert((id, occ));
            let link = have.iter().find(|l| l.event_id == Some(id) && l.occurrence == occ);
            if link.is_some_and(|l| l.gone_there) {
                continue;
            }
            let h = fields.hash();
            match link {
                None => {
                    let key = ours(id, occ);
                    let inputs = json!({"calendar": cal.remote_id, "key": key, "event": fields.input()});
                    let r = call(k, ctx, &cal.connection, "event_create", inputs, Some(format!("calendar:{}:{key}:{h}", cal.id))).await?;
                    let remote_id = text(&r, event, "id").ok_or_else(|| Error::invalid("the provider's answer names no event id"))?;
                    let mut tx = k.db.tenant_tx(cal.tenant).await?;
                    sqlx::query(
                        "insert into comms_calendar_link (tenant_id, calendar_id, remote_id, event_id, occurrence, origin, content_hash, etag) \
                         values ($1, $2, $3, $4, coalesce($5, '-infinity'::timestamptz), 'here', $6, $7) \
                         on conflict (tenant_id, calendar_id, remote_id) do update set event_id = excluded.event_id, occurrence = excluded.occurrence, \
                         content_hash = excluded.content_hash, etag = excluded.etag, updated_at = now()",
                    )
                    .bind(cal.tenant)
                    .bind(cal.id)
                    .bind(util::cut(&remote_id, 1024))
                    .bind(id)
                    .bind(occ)
                    .bind(&h)
                    .bind(text(&r, event, "etag"))
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                }
                Some(l) if l.content_hash != h => update_there(k, ctx, cal, meta, l, &fields, &h).await?,
                Some(_) => {}
            }
        }
    }
    for l in &have {
        let gone_here = match (l.origin.as_str(), l.event_id) {
            ("here", Some(e)) => out && !wanted.contains(&(e, l.occurrence)),
            (_, Some(e)) => {
                let mut tx = k.db.tenant_tx(cal.tenant).await?;
                let doc = k.get_tx(ctx, &mut tx, "CalendarEvent", e, false).await.ok();
                tx.commit().await?;
                match doc {
                    None => true,
                    // A copy of an event its owner organises there, changed here: written back.
                    Some(doc) if !b(&doc, "fetched") => {
                        if let Some(f) = local(&doc, None)
                            && f.hash() != l.content_hash
                        {
                            update_there(k, ctx, cal, meta, l, &f, &f.hash()).await?;
                        }
                        false
                    }
                    Some(_) => false,
                }
            }
            _ => false,
        };
        if gone_here && !l.gone_there {
            call(
                k,
                ctx,
                &cal.connection,
                "event_delete",
                json!({"calendar": cal.remote_id, "id": l.remote_id}),
                Some(format!("calendar:{}:{}:gone", cal.id, l.remote_id)),
            )
            .await?;
        }
        if gone_here {
            let mut tx = k.db.tenant_tx(cal.tenant).await?;
            delete_link(&mut tx, cal, &l.remote_id).await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn update_there(k: &Kernel, ctx: &Ctx, cal: &Cal, meta: &Value, l: &Link, fields: &Fields, h: &str) -> Result<()> {
    let inputs = json!({"calendar": cal.remote_id, "id": l.remote_id, "event": fields.input()});
    let r = call(k, ctx, &cal.connection, "event_update", inputs, Some(format!("calendar:{}:{}:{h}", cal.id, l.remote_id))).await?;
    let mut tx = k.db.tenant_tx(cal.tenant).await?;
    // Compare and set: a pull that changed the link meanwhile wins, and the next run looks again.
    set_link(&mut tx, cal, &l.remote_id, h, text(&r, &meta["event"], "etag").as_deref(), Some(&l.content_hash)).await?;
    tx.commit().await?;
    Ok(())
}

// ───────────────────────────── the job ─────────────────────────────

/// Keeps one calendar in step: its owner's sign-in, then pull, then push, then its state.
pub struct CalendarSync;

#[async_trait]
impl JobHandler for CalendarSync {
    fn kind(&self) -> &'static str {
        JOB
    }

    fn title(&self) -> &'static str {
        "Calendar kept in step"
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(300)
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let Some(id) = job.payload["calendar"].as_str().and_then(|c| c.parse().ok()) else { return Ok(json!({"skipped": "no calendar"})) };
        let Some(cal) = calendar_row(k, job.tenant_id, id).await? else { return Ok(json!({"skipped": "not a synced calendar"})) };
        let Some(ctx) = owner_ctx(k, &cal).await? else {
            mark(k, &cal, "Failing", Some("Its owner is no longer an active person here."), true).await?;
            return Ok(json!({"state": "Failing"}));
        };
        if sign_in(k, &ctx, &cal.connection).await?.as_deref() != Some("connected") {
            mark(k, &cal, "Needs Reconnecting", Some(NOT_SIGNED_IN), false).await?;
            return Ok(json!({"state": "Needs Reconnecting"}));
        }
        let outcome = async {
            let meta = meta_of(k, cal.tenant, &cal.connection).await?;
            let span = pull(k, &ctx, &cal, &meta).await?;
            push(k, &ctx, &cal, &meta, cal.sync_out).await?;
            Ok::<_, Error>(span)
        }
        .await;
        match outcome {
            Ok(span) => {
                let mut tx = k.db.tenant_tx(cal.tenant).await?;
                sqlx::query(
                    "update e_calendar set sync_state = 'Active', sync_note = null, synced_at = now(), sync_failures = 0, updated_at = now() \
                     where tenant_id = $1 and id = $2",
                )
                .bind(cal.tenant)
                .bind(cal.id)
                .execute(&mut *tx)
                .await?;
                if let Some((from, to)) = span {
                    let payload = json!({"owner": cal.owner, "from": util::ts(from), "to": util::ts(to)});
                    ferrum_kernel::outbox::enqueue(&mut tx, cal.tenant, BUSY_CHANGED, Some("Calendar"), Some(cal.id), payload).await?;
                }
                tx.commit().await?;
                Ok(json!({"state": "Active", "busy_changed": span.is_some()}))
            }
            // "Later": the connection's limit, a 429 or the provider down: the job is tried again.
            Err(e @ (Error::RetryAfter(..) | Error::Unavailable(_) | Error::Retryable(_))) => Err(e),
            Err(e) => {
                if sign_in(k, &ctx, &cal.connection).await?.as_deref() != Some("connected") {
                    mark(k, &cal, "Needs Reconnecting", Some(NOT_SIGNED_IN), false).await?;
                    return Ok(json!({"state": "Needs Reconnecting"}));
                }
                mark(k, &cal, "Failing", Some(&e.to_string()), true).await?;
                Ok(json!({"state": "Failing"}))
            }
        }
    }
}

// ───────────────────────────── what people and apps ask ─────────────────────────────

/// `GET /calendar/outside?connection=`: the provider's calendars of the signed-in person, `{id, name, primary}`. Calls
/// the provider, outside any transaction.
pub async fn outside(k: &Kernel, ctx: &Ctx, connection: Option<&str>) -> Result<Value> {
    let connection = connection.map(str::trim).filter(|c| !c.is_empty()).ok_or_else(|| Error::field("connection", "say which connection"))?;
    let meta = meta_of(k, ctx.tenant, connection).await?;
    let m = &meta["calendars"];
    let answer = call(k, ctx, connection, "calendars", json!({}), None).await?;
    let list: Vec<Value> = at(&answer, m, "items_at")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| Some(json!({"id": text(c, m, "id")?, "name": text(c, m, "name").unwrap_or_default(), "primary": holds(c, m, "primary")})))
        .collect();
    Ok(json!({"calendars": list}))
}

/// `comms.calendar.busy`: `owner`'s merged busy times between `from` and `to` over every calendar of theirs that counts
/// (an event in no calendar counts), as organizer or guest who has not declined; cancelled and free events do not,
/// all-day events do. Events of `except_entity` (and `except_id`) are left out: a caller's own records.
pub(crate) async fn busy(tx: &mut Tx, tenant: Uuid, owner: &str, params: &Value) -> Result<Value> {
    let time = |k: &str| params.get(k).and_then(Value::as_str).and_then(util::parse_ts).ok_or_else(|| Error::field(k, "an RFC 3339 date-time"));
    let (from, to) = (time("from")?, time("to")?);
    if to <= from || to - from > Duration::days(MAX_BUSY_DAYS) {
        return Err(Error::invalid(format!("the range must be positive and at most {MAX_BUSY_DAYS} days")));
    }
    let word = |k: &str| params.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let (except_entity, except_id) = (word("except_entity"), word("except_id"));
    let owner = owner.to_lowercase();
    let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select to_jsonb(e) from e_calendar_event e left join e_calendar c on c.tenant_id = e.tenant_id and c.id = e.calendar \
         where e.tenant_id = $1 and e.status <> 'Cancelled' and not coalesce(e.free, false) \
         and ((e.owner = $2 and coalesce(c.counts_busy, true)) \
              or exists (select 1 from {ATTENDEES} a where a.tenant_id = e.tenant_id and a.parent_id = e.id and a.email = $2 and a.response <> 'Declined')) \
         and e.starts_at < $4 and (e.recurrence is not null or e.ends_at > $3) \
         and ($5::text is null or e.reference_entity is distinct from $5 or ($6::text is not null and e.reference_id is distinct from $6)) \
         order by e.starts_at limit 5000"
    )))
    .bind(tenant)
    .bind(&owner)
    .bind(from)
    .bind(to)
    .bind(&except_entity)
    .bind(&except_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut intervals = Vec::new();
    for v in rows {
        if let Some(sr) = calendar::series(&calendar::normalize(util::obj(v))) {
            intervals.extend(recur::occurrences(&sr, from, to).into_iter().map(|(a, b)| (a.max(from), b.min(to))).filter(|(a, b)| a < b));
        }
    }
    let busy: Vec<Value> = calendar::merge(intervals).into_iter().map(|(a, b)| json!({"start": util::ts(a), "end": util::ts(b)})).collect();
    Ok(json!({"owner": owner, "busy": busy}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_key_reads_back_and_fits_a_provider_id() {
        let id = Uuid::now_v7();
        let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        for (occ, key) in [(None, ours(id, None)), (Some(at), ours(id, Some(at)))] {
            assert!(key.chars().all(|c| c.is_ascii_digit() || ('a'..='v').contains(&c)), "{key}");
            assert_eq!(decode(&key), Some((id, occ)));
            assert_eq!(decode(&format!("{key}@ferrum")), Some((id, occ)));
        }
        assert_eq!(decode("abc@google.com"), None);
    }

    #[test]
    fn the_hash_ignores_what_is_not_content() {
        let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let f = Fields {
            subject: " Call ".into(),
            start: at,
            end: at,
            all_day: false,
            location: String::new(),
            description: "a\r\nb".into(),
            cancelled: false,
            free: false,
        };
        let g = Fields { subject: "Call".into(), description: "a\nb ".into(), ..f.clone() };
        assert_eq!(f.hash(), g.hash());
        assert_ne!(f.hash(), Fields { free: true, ..f.clone() }.hash());
    }

    #[test]
    fn pointers_read_both_shapes() {
        let google: Value = serde_json::from_str(include_str!("../docs/connectors/google.json")).unwrap();
        let microsoft: Value = serde_json::from_str(include_str!("../docs/connectors/microsoft.json")).unwrap();
        let g = remote(
            &json!({"id": "g1", "iCalUID": "fe0190aaaaaaaaaaaaaaaaaaaaaaaaaaaa@ferrum", "summary": "A", "start": {"date": "2026-12-01"}, "end": {"date": "2026-12-02"},
                    "transparency": "transparent", "organizer": {"self": true}, "status": "confirmed"}),
            &google["meta"]["comms"]["event"],
        )
        .unwrap();
        assert!(g.fields.all_day && g.fields.free && g.mine && !g.removed);
        let m = remote(&json!({"id": "m1", "@removed": {"reason": "deleted"}}), &microsoft["meta"]["comms"]["event"]).unwrap();
        assert!(m.removed);
        let m = remote(
            &json!({"id": "m2", "subject": "B", "start": {"dateTime": "2026-12-01T09:00:00.0000000"}, "end": {"dateTime": "2026-12-01T10:00:00.0000000"},
                    "showAs": "busy", "isOrganizer": false}),
            &microsoft["meta"]["comms"]["event"],
        )
        .unwrap();
        assert!(!m.fields.free && !m.mine && (m.fields.end - m.fields.start) == Duration::hours(1));
    }
}
