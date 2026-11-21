//! A person's own to-dos in Calendar (comms-14): `CalendarTask`, seen only by its owner, with one reminder before it is
//! due. The owner is set by the server and never by the caller; the reminder is announced once per due time (a
//! conditional update and the notification commit together, so two replicas running upkeep at once announce it once).

use crate::util::{self, s};
use async_trait::async_trait;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, Filter, HookCtx, Kernel, ListQuery, Result, SiteRequest, SiteResponse, notify};
use serde_json::{Value, json};
use uuid::Uuid;

/// Tasks the list route returns.
const LIST_MAX: u32 = 200;

pub struct TaskHook;

#[async_trait]
impl DocHook for TaskHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if !(doc.contains_key("created_at") || hc.ctx.is_system && s(doc, "owner").is_some()) {
            doc.insert("owner".into(), json!(hc.ctx.email.to_lowercase()));
        }
        if s(doc, "ical_uid").is_none() {
            doc.insert("ical_uid".into(), json!(format!("{}@ferrum", Uuid::new_v4())));
        }
        if s(doc, "status") == Some("Done") {
            if s(doc, "completed_at").is_none() {
                doc.insert("completed_at".into(), json!(util::ts(util::now())));
            }
        } else {
            doc.insert("completed_at".into(), Value::Null);
        }
        Ok(())
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if doc.get("remind_minutes_before").is_some_and(|v| !v.is_null()) && s(doc, "due_at").is_none() {
            return Err(Error::field("remind_minutes_before", "a reminder needs a due time"));
        }
        let (entity, id) = (s(doc, "reference_entity"), s(doc, "reference_id"));
        if entity.is_some() != id.is_some() {
            return Err(Error::field("reference_id", "a record you can read"));
        }
        Ok(())
    }

    /// The record a task points at must be one its owner can read (so a task cannot be used to learn that a record exists).
    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        let (entity, id) = (s(doc, "reference_entity"), s(doc, "reference_id"));
        let changed = old.is_none_or(|o| s(o, "reference_entity") != entity || s(o, "reference_id") != id);
        if let (true, Some(entity), Some(id)) = (changed, entity, id) {
            let readable = match id.parse::<Uuid>() {
                Ok(id) => hc.kernel.get_tx(hc.ctx, hc.tx, entity, id, false).await.is_ok(),
                Err(_) => false,
            };
            if !readable {
                return Err(Error::field("reference_id", "a record you can read"));
            }
        }
        Ok(())
    }

    /// A new due time or reminder reminds again.
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        let moved =
            old.is_some_and(|o| util::time(o, "due_at") != util::time(doc, "due_at") || o.get("remind_minutes_before") != doc.get("remind_minutes_before"));
        if moved {
            sqlx::query("update e_calendar_task set reminded_at = null where tenant_id = $1 and id = $2 and reminded_at is not null")
                .bind(hc.ctx.tenant)
                .bind(util::doc_id(doc)?)
                .execute(&mut **hc.tx)
                .await?;
        }
        Ok(())
    }
}

/// `GET /calendar/tasks?status=Open|Done&limit=`: the caller's own, read as the caller. Open ones by due time (those
/// without one last, then newest first), Done by completion, newest first.
pub async fn list(k: &Kernel, ctx: &Ctx, req: &SiteRequest) -> Result<SiteResponse> {
    let status = match util::param(req, "status") {
        None | Some("Open") => "Open",
        Some("Done") => "Done",
        Some(_) => return Err(Error::field("status", "Open or Done")),
    };
    let limit = util::param(req, "limit").and_then(|l| l.parse::<u32>().ok()).unwrap_or(LIST_MAX).clamp(1, LIST_MAX);
    let q = ListQuery { filters: vec![Filter::eq("status", status)], limit: Some(LIST_MAX), ..Default::default() };
    let mut rows = k.list(ctx, "CalendarTask", &q).await?.rows;
    // ponytail: sorted after reading at most 200 rows; a person with more open tasks than that sees the first 200 read.
    let key = |d: &Doc, f: &str| s(d, f).map(str::to_string);
    if status == "Open" {
        rows.sort_by(|a, c| match (key(a, "due_at"), key(c, "due_at")) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => key(c, "created_at").cmp(&key(a, "created_at")),
        });
    } else {
        rows.sort_by_key(|c| std::cmp::Reverse(key(c, "completed_at")));
    }
    rows.truncate(limit as usize);
    Ok(util::ok(json!({"tasks": rows})))
}

/// Announces the reminders that are due, once each: a conditional update and the notification commit together.
pub async fn fire_task_reminders(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let due: Vec<(Uuid, String, String, Option<chrono::DateTime<chrono::Utc>>, bool)> = sqlx::query_as(
        "select id, owner::text, subject, due_at, coalesce(all_day, false) from e_calendar_task where tenant_id = $1 and status = 'Open' and reminded_at is null \
         and remind_minutes_before is not null and due_at - make_interval(mins => remind_minutes_before::int) <= now() \
         and due_at > now() - interval '5 minutes' limit 500",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut fired = 0;
    for (id, owner, subject, due_at, all_day) in due {
        let mut tx = k.db.tenant_tx(tenant).await?;
        let hit: Option<Uuid> =
            sqlx::query_scalar("update e_calendar_task set reminded_at = now() where tenant_id = $1 and id = $2 and reminded_at is null returning id")
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if hit.is_some() {
            if let Some(user) = util::user_id(&mut tx, tenant, &owner).await? {
                let when =
                    due_at.map(|d| if all_day { d.format("%a %-d %b %Y (all day)").to_string() } else { d.format("%a %-d %b %Y %H:%M UTC").to_string() });
                let title = util::cut(&format!("Task due: {subject}"), 200);
                notify::send_kind(&mut tx, tenant, user, "comms.reminder", "inapp", &title, when.as_deref(), Some("CalendarTask"), Some(id)).await?;
            }
            fired += 1;
        }
        tx.commit().await?;
    }
    Ok(fired)
}
