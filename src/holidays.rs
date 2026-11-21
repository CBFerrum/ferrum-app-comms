//! Holiday calendars the workspace offers (comms-15): a manager keeps a list of published calendars (a country or a
//! region and the public address of its .ics), and a person adds one to their own calendars in one press. What they get
//! is an ordinary subscription (`subscribe.rs`): its address is kept in the person's own secret field, fetched by
//! upkeep through the same vetted, size- and time-capped path, shown by its host only.

use crate::util::{self, s};
use crate::{calendars, subscribe};
use async_trait::async_trait;
use ferrum_kernel::{Action, Doc, DocHook, Error, HookCtx, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub struct HolidayHook;

#[async_trait]
impl DocHook for HolidayHook {
    /// The address is checked when it is saved (https, a host, no name or password in it; `webcal://` is read as
    /// `https://`): an entry whose address is refused is not saved.
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if let Some(address) = s(doc, "address").map(str::to_string) {
            doc.insert(
                "address".into(),
                json!(subscribe::address(&address, false).map_err(|e| match e {
                    Error::Validation(f) => Error::field("address", f.first().map_or("an address people can subscribe to".to_string(), |f| f.message.clone())),
                    other => other,
                })?),
            );
        }
        if let Some(region) = s(doc, "region").map(|r| r.trim().to_string()) {
            doc.insert("region".into(), json!(region));
        }
        Ok(())
    }

    /// `subscribe`, the record locked by the kernel: two presses at once run one after the other, and the second finds
    /// the first's calendar, so one person never has two subscriptions from one entry.
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "subscribe" {
            return Ok(None);
        }
        hc.ctx.require("CalendarEvent", Action::Create)?;
        let entry = util::doc_id(doc)?;
        let me = hc.ctx.email.to_lowercase();
        let existing: Option<(Uuid, String)> =
            sqlx::query_as("select id, calendar_name from e_calendar where tenant_id = $1 and owner = $2 and holiday_calendar = $3 limit 1")
                .bind(hc.ctx.tenant)
                .bind(&me)
                .bind(entry)
                .fetch_optional(&mut **hc.tx)
                .await?;
        if let Some((id, name)) = existing {
            return Ok(Some(json!({"entity": "Calendar", "id": id, "name": name})));
        }
        if !util::b(doc, "enabled") {
            return Err(Error::invalid("this holiday calendar is not offered"));
        }
        let address = s(doc, "address").unwrap_or_default().to_string();
        let region = util::cut(s(doc, "region").unwrap_or("Holidays"), 100);
        calendars::ensure_default(hc.kernel, hc.tx, hc.ctx, &me).await?;
        let label = subscribe::host(&address).unwrap_or_default();
        let made = hc
            .kernel
            .insert_tx(
                &util::sys(hc.ctx),
                hc.tx,
                "Calendar",
                util::obj(json!({
                    "calendar_name": region, "owner": me, "tone": "purple", "is_subscription": true, "feed_url": address,
                    "feed_label": label, "remind": false, "holiday_calendar": entry.to_string(),
                })),
            )
            .await?;
        let id = util::doc_id(&made)?;
        // The first fetch is the next upkeep's (within about a minute); until then the calendar says so.
        sqlx::query("update e_calendar set next_fetch_at = now(), fetch_result = 'Waiting for its first fetch' where tenant_id = $1 and id = $2")
            .bind(hc.ctx.tenant)
            .bind(id)
            .execute(&mut **hc.tx)
            .await?;
        Ok(Some(json!({"entity": "Calendar", "id": id, "name": region})))
    }
}
