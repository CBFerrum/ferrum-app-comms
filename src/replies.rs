//! Texts and chat messages that arrive (S2: messages both ways) and that Comms turns into work. The platform keeps each
//! reply and files it on the record of the latest send to that number; this sink hears the event
//! (`ferrum.message.received`, no number and no words in it) and does what a person would:
//!
//! 1. a reply that was filed tells whoever sent what it answers (`comms.text_reply`, in the bar by default);
//! 2. one that answers nothing goes to the workspace's route of its channel (an `InboundRoute` with channel Text or
//!    Chat), which makes or finds a record through its app's own operation, and the message is filed there;
//! 3. still unfiled, a Contact whose phone numbers end with the number's last nine digits takes it, when exactly one does;
//! 4. else every active Comms Manager is told (`comms.text`).
//!
//! Once per event (`comms.replies`) and once per route (the gate's key `inbound:{route}:{send}`), in one transaction: an
//! error before the commit fails the sink and the outbox tries again.

use crate::routes::{self, Sources};
use crate::util;
use async_trait::async_trait;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, EventSink, Kernel, Result, notify};
use serde_json::{Value, json};
use uuid::Uuid;

/// Digits of a number that must agree for a Contact to be the sender.
const MATCH_DIGITS: usize = 9;

pub struct RepliesSink;

#[async_trait]
impl EventSink for RepliesSink {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != ferrum_kernel::messages::RECEIVED_TOPIC {
            return Ok(());
        }
        let tenant = ev.tenant_id;
        if !matches!(k.registry.schema(tenant).await, Ok(s) if s.packages.iter().any(|p| p == "comms")) {
            return Ok(());
        }
        let Some(send) = ev.payload.get("send").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()) else { return Ok(()) };
        let mut tx = k.db.tenant_tx(tenant).await?;
        if !ferrum_kernel::outbox::first_time(&mut tx, tenant, "comms.replies", ev.id).await? {
            tx.commit().await?;
            return Ok(());
        }
        let Some(r) = k.received_message(&mut tx, tenant, send).await? else {
            tx.commit().await?;
            return Ok(());
        };
        let number = r["from"].as_str().unwrap_or_default().to_string();
        let words = r["text"].as_str().unwrap_or_default().to_string();
        let channel = r["channel"].as_str().unwrap_or("text").to_string();
        // 1. Filed by the platform: tell whoever sent what it answers.
        if let (Some(entity), Some(record)) = (r["entity"].as_str(), r["record_id"].as_str().and_then(|v| v.parse::<Uuid>().ok())) {
            if let Some(user) = r["sent_by"].as_str().and_then(|u| u.parse::<Uuid>().ok()) {
                let title = format!("Reply from {number}");
                notify::send_kind(&mut tx, tenant, user, "comms.text_reply", "inapp", &title, Some(&util::cut(&words, 300)), Some(entity), Some(record))
                    .await?;
            }
            tx.commit().await?;
            return Ok(());
        }
        // 2. Unfiled: the route of its channel.
        let label = if channel.eq_ignore_ascii_case("chat") { "Chat" } else { "Text" };
        let runs = routes::load(k, tenant, label).await?;
        if let Some(run) = runs.first() {
            let mut sources = Sources::new();
            for (name, v) in [
                ("from", json!(number)),
                ("sender", json!(number)),
                ("from_name", json!("")),
                ("sender_name", json!(number)),
                ("text", json!(words)),
                ("text_content", json!(words)),
                ("content", json!(words)),
                ("subject", json!(format!("Text from {number}"))),
                ("channel", json!(channel.to_lowercase())),
                ("received_at", r["received_at"].clone()),
                ("verified", json!("no")),
                ("account", json!("")),
            ] {
                sources.insert(name.into(), v);
            }
            let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
            match routes::run_one(k, &mut tx, run, &sources, format!("inbound:{}:{send}", run.route.id)).await {
                Ok(Some((entity, record))) => {
                    let runner = run.runner.as_ref().unwrap_or(&sys);
                    if k.file_message(&mut tx, runner, send, &entity, record).await? {
                        ferrum_kernel::outbox::enqueue(
                            &mut tx,
                            tenant,
                            "comms.message_routed",
                            Some("InboundRoute"),
                            Some(run.route.id),
                            json!({"route": run.route.id.to_string(), "entity": entity, "record": record.to_string(), "channel": label}),
                        )
                        .await?;
                    }
                    tx.commit().await?;
                    return Ok(());
                }
                Ok(None) => {}
                Err(why) => {
                    tracing::warn!(%tenant, route = %run.route.id, "a route did not take a {channel} message: {why}");
                    k.set_values_tx(&sys, &mut tx, "InboundRoute", run.route.id, util::obj(json!({"last_error": util::cut(&why, 500)}))).await?;
                }
            }
        }
        // 3. One Contact by the last digits of the number.
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        if digits.len() >= MATCH_DIGITS {
            let tail = &digits[digits.len() - MATCH_DIGITS..];
            let found: Vec<Uuid> = sqlx::query_scalar(
                "select distinct parent_id from e_contact__phones where tenant_id = $1 and right(regexp_replace(phone::text, '[^0-9]', '', 'g'), $3) = $2",
            )
            .bind(tenant)
            .bind(tail)
            .bind(MATCH_DIGITS as i32)
            .fetch_all(&mut *tx)
            .await?;
            if let [one] = found.as_slice() {
                let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
                if k.file_message(&mut tx, &sys, send, "Contact", *one).await? {
                    tx.commit().await?;
                    return Ok(());
                }
            }
        }
        // 4. Nobody to give it to: the workspace's Comms Managers hear of it.
        let managers: Vec<Uuid> = sqlx::query_scalar(
            "select u.id from app_user u where u.tenant_id = $1 and u.is_active and exists (select 1 from user_role ur where ur.tenant_id = u.tenant_id \
             and ur.user_id = u.id and ur.role = 'Comms Manager' and (ur.expires_at is null or ur.expires_at > now()))",
        )
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await?;
        let title = format!("{} from {number}", if label == "Chat" { "Chat message" } else { "Text" });
        for user in managers {
            notify::send_kind(&mut tx, tenant, user, "comms.text", "inapp", &title, Some(&util::cut(&words, 300)), None, None).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
