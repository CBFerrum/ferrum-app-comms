//! LiveKit SIP for phone lines (design gapclose/design/S14-S15-S16.md C2.1, C2.4, C2.5 "Line set up"). LiveKit SIP is a
//! program of its own beside LiveKit, on the same Redis (Valkey); Comms tells it of trunks and lines through LiveKit's
//! server API (Twirp `livekit.SIP/…`), each call with a short token carrying only the grant it needs, and renders its
//! `config.yaml` (the service `sip`) from the meeting server's key and secret.
//!
//! A trunk is sent by a job ([`Sync`]), never from inside a transaction: the lines' numbers are claimed for this workspace
//! first (`comms_phone_number`, one workspace per number on the installation), then the phone server is told, then the
//! ids it gave are written back in a transaction of their own.

use crate::meet::{self, Server, key_name, quoted};
use crate::{keys, util};
use async_trait::async_trait;
use ferrum_kernel::jobs::{Job, JobHandler};
use ferrum_kernel::vault::Zeroizing;
use ferrum_kernel::{Ctx, Error, Kernel, Result};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const SYNC: &str = "comms.phone.sync";

/// A grant for the SIP administration (trunks, rules).
pub(crate) fn admin() -> Value {
    json!({"sip": {"admin": true}})
}

/// A grant to place a call into `room` and to see who is in it.
pub(crate) fn dialer(room: &str) -> Value {
    json!({"sip": {"call": true}, "video": {"roomAdmin": true, "room": room}})
}

/// A grant over one room (who is in it, ending it).
pub(crate) fn room_admin(room: &str) -> Value {
    json!({"video": {"roomAdmin": true, "room": room}})
}

/// One call to LiveKit's server API (Twirp, JSON) with a ten-minute token carrying `grant` only. The answer tells apart
/// what the caller must: a connection that never reached the server is `Unavailable` (nothing was sent); a server that
/// failed is `Unavailable` too; no answer after the request went is `Retryable` (it may have been acted on); a refusal
/// is `Invalid`, with LiveKit's words.
pub(crate) async fn call(k: &Kernel, server: &Server, service: &str, method: &str, body: Value, grant: Value) -> Result<Value> {
    let url = format!("{}/twirp/livekit.{service}/{method}", meet::api_url(server));
    // The operator's own server, usually beside Ferrum: private addresses allowed.
    let (client, parsed) = k.vetted_client(&url, true, Duration::from_secs(20), "Ferrum Comms").await?;
    let now = chrono::Utc::now().timestamp();
    let mut claims = json!({"iss": server.key, "sub": "ferrum-comms", "nbf": now - 10, "exp": now + 600});
    if let (Some(c), Some(g)) = (claims.as_object_mut(), grant.as_object()) {
        c.extend(g.clone());
    }
    let token = meet::signed(k, server, &claims).await?;
    let res = client
        .post(parsed)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() {
                Error::Unavailable(format!("the phone server cannot be reached: {e}"))
            } else {
                Error::Retryable(format!("the phone server did not answer: {e}"))
            }
        })?;
    let status = res.status();
    let bytes = res.bytes().await.map_err(|e| Error::Retryable(format!("the phone server did not answer: {e}")))?;
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let msg = answer.get("msg").and_then(Value::as_str).map_or_else(|| format!("status {status}"), str::to_string);
    if status.is_server_error() {
        return Err(Error::Unavailable(format!("the phone server: {msg}")));
    }
    if !status.is_success() {
        return Err(Error::Invalid(format!("the phone server refused: {msg}")));
    }
    Ok(answer)
}

/// A number as the phone server and the claim table keep it: `+` and its digits.
pub(crate) fn normal(number: &str) -> String {
    format!("+{}", number.chars().filter(char::is_ascii_digit).collect::<String>())
}

/// A number a person may call: `+` and 8 to 15 digits (spaces, dashes and brackets allowed between them).
pub(crate) fn valid_number(number: &str) -> Option<String> {
    let t = number.trim();
    let digits = t.chars().filter(char::is_ascii_digit).count();
    let only = t.chars().all(|c| c.is_ascii_digit() || " +-().".contains(c));
    (t.starts_with('+') && only && (8..=15).contains(&digits)).then(|| normal(t))
}

/// LiveKit's name of a transport.
fn transport(t: Option<&str>) -> &'static str {
    match t {
        Some("UDP") => "SIP_TRANSPORT_UDP",
        Some("TCP") => "SIP_TRANSPORT_TCP",
        _ => "SIP_TRANSPORT_TLS",
    }
}

/// Sends a trunk and its enabled lines to the phone server (`comms.phone_trunk.sync`).
pub struct Sync;

#[async_trait]
impl JobHandler for Sync {
    fn kind(&self) -> &'static str {
        SYNC
    }

    fn title(&self) -> &'static str {
        "Phone trunk"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let trunk: Uuid = job.payload["trunk"].as_str().and_then(|t| t.parse().ok()).ok_or_else(|| Error::invalid("a trunk's id"))?;
        let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
        let mut tx = k.db.tenant_tx(tenant).await?;
        let doc = k.get_tx(&sys, &mut tx, "PhoneTrunk", trunk, false).await?;
        if !util::b(&doc, "enabled") {
            tx.commit().await?;
            return Ok(json!({"skipped": "the trunk is off"}));
        }
        let password = keys::field(k, &mut tx, tenant, "PhoneTrunk", trunk, "password").await?.map(|p| p.to_string()).unwrap_or_default();
        let lines: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
            "select id, line_number, coalesce(purpose, 'Calls'), dispatch_rule_id from e_phone_line where tenant_id = $1 and trunk = $2 and enabled order by line_number",
        )
        .bind(tenant)
        .bind(trunk)
        .fetch_all(&mut *tx)
        .await?;
        // Claims of lines that are gone, then this trunk's numbers: a number another workspace holds is never sent.
        sqlx::query("delete from comms_phone_number where tenant_id = $1 and line_id not in (select id from e_phone_line where tenant_id = $1)")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let mut taken = vec![];
        for (line, number, _, _) in &lines {
            let number = normal(number);
            let claimed: Option<String> = sqlx::query_scalar(
                "insert into comms_phone_number (number, tenant_id, line_id) values ($1, $2, $3) on conflict (number) do nothing returning number",
            )
            .bind(&number)
            .bind(tenant)
            .bind(line)
            .fetch_optional(&mut *tx)
            .await?;
            if claimed.is_none() {
                // Row-level security shows this workspace's own claim only: none here means another workspace holds it.
                let ours = sqlx::query("update comms_phone_number set line_id = $3 where number = $1 and tenant_id = $2")
                    .bind(&number)
                    .bind(tenant)
                    .bind(line)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if ours == 0 {
                    taken.push(number);
                }
            }
        }
        if !taken.is_empty() {
            let why = format!("this number is used in another workspace: {}", taken.join(", "));
            k.update_tx(&sys, &mut tx, "PhoneTrunk", trunk, util::obj(json!({"sync_state": "Failed", "sync_error": why})), None).await?;
            tx.commit().await?;
            return Ok(json!({"failed": "a number is taken"}));
        }
        tx.commit().await?;

        let server = meet::server(k).await.map_err(|_| Error::Unavailable("no meeting server is set up".into()))?;
        let numbers: Vec<String> = lines.iter().map(|(_, n, _, _)| normal(n)).collect();
        let allowed: Vec<String> =
            util::s(&doc, "allowed_addresses").unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
        let username = util::s(&doc, "username").unwrap_or_default();
        let name = util::s(&doc, "trunk_name").unwrap_or("Ferrum").to_string();
        let inbound = json!({"name": name, "numbers": numbers, "allowed_addresses": allowed, "auth_username": username, "auth_password": password});
        let outbound = json!({"name": name, "address": util::s(&doc, "address").unwrap_or_default(), "transport": transport(util::s(&doc, "transport")),
                              "numbers": numbers, "auth_username": username, "auth_password": password});
        let sent = send(k, &server, tenant, &doc, inbound, outbound, &lines).await;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let answer = match sent {
            Ok((inbound_id, outbound_id, rules)) => {
                let patch = json!({"inbound_trunk_id": inbound_id, "outbound_trunk_id": outbound_id, "sync_state": "Sent", "sync_error": null});
                k.update_tx(&sys, &mut tx, "PhoneTrunk", trunk, util::obj(patch), None).await?;
                for (line, rule) in rules {
                    k.update_tx(&sys, &mut tx, "PhoneLine", line, util::obj(json!({"dispatch_rule_id": rule})), None).await?;
                }
                json!({"sent": true})
            }
            // A refusal is the operator's to read; the server not reached is tried again.
            Err(Error::Invalid(why)) => {
                k.update_tx(&sys, &mut tx, "PhoneTrunk", trunk, util::obj(json!({"sync_state": "Failed", "sync_error": util::cut(&why, 500)})), None).await?;
                json!({"failed": true})
            }
            Err(e) => return Err(e),
        };
        tx.commit().await?;
        Ok(answer)
    }
}

/// The trunk both ways, and a rule for each Calls line that has none: each caller's call is a room of its own named
/// `{tenant}-pc-…`, which tells the callback the workspace.
async fn send(
    k: &Kernel,
    server: &Server,
    tenant: Uuid,
    doc: &ferrum_kernel::Doc,
    inbound: Value,
    outbound: Value,
    lines: &[(Uuid, String, String, Option<String>)],
) -> Result<(String, String, Vec<(Uuid, String)>)> {
    let id_of = |v: &Value| v.get("sip_trunk_id").or_else(|| v.get("sipTrunkId")).and_then(Value::as_str).map(str::to_string);
    let inbound_id = match util::s(doc, "inbound_trunk_id") {
        Some(id) => {
            call(k, server, "SIP", "UpdateSIPInboundTrunk", json!({"sip_trunk_id": id, "replace": inbound}), admin()).await?;
            id.to_string()
        }
        None => id_of(&call(k, server, "SIP", "CreateSIPInboundTrunk", json!({"trunk": inbound}), admin()).await?)
            .ok_or_else(|| Error::Unavailable("the phone server made no trunk".into()))?,
    };
    let outbound_id = match util::s(doc, "outbound_trunk_id") {
        Some(id) => {
            call(k, server, "SIP", "UpdateSIPOutboundTrunk", json!({"sip_trunk_id": id, "replace": outbound}), admin()).await?;
            id.to_string()
        }
        None => id_of(&call(k, server, "SIP", "CreateSIPOutboundTrunk", json!({"trunk": outbound}), admin()).await?)
            .ok_or_else(|| Error::Unavailable("the phone server made no trunk".into()))?,
    };
    let mut rules = vec![];
    for (line, number, purpose, rule) in lines {
        if purpose != "Calls" || rule.is_some() {
            continue;
        }
        let body = json!({
            "name": format!("ferrum line {}", normal(number)),
            "rule": {"dispatch_rule_individual": {"room_prefix": format!("{}-pc-", tenant.simple())}},
            "trunk_ids": [inbound_id], "inbound_numbers": [normal(number)],
        });
        let made = call(k, server, "SIP", "CreateSIPDispatchRule", body, admin()).await?;
        let id = made.get("sip_dispatch_rule_id").or_else(|| made.get("sipDispatchRuleId")).and_then(Value::as_str);
        rules.push((*line, id.ok_or_else(|| Error::Unavailable("the phone server made no rule".into()))?.to_string()));
    }
    Ok((inbound_id, outbound_id, rules))
}

// ───────────────────────────── the service sip ─────────────────────────────

/// LiveKit SIP's `config.yaml`, written as it starts (`ferrum task render service:sip to:<dir>`): the meeting server's
/// current key and secret (made by the service meet), LiveKit's address, the shared Redis and its ports. Opening the SIP
/// port and the RTP range to the internet is the operator's firewall (README).
pub(crate) struct Service;

#[async_trait]
impl ferrum_kernel::companion::Companion for Service {
    fn files(&self) -> &'static [&'static str] {
        &["config.yaml"]
    }

    async fn refusal(&self, r: &ferrum_kernel::companion::Rendering<'_>) -> Result<Option<String>> {
        Ok(if r.setting("comms.sip_enabled").map(|v| v.to_ascii_lowercase()).as_deref() != Some("true") {
            Some("phone lines are off: set comms.sip_enabled to true".into())
        } else if r.setting("comms.meet_redis").is_none() {
            Some("LiveKit SIP shares LiveKit's Redis: set comms.meet_redis".into())
        } else {
            None
        })
    }

    async fn render(&self, r: &ferrum_kernel::companion::Rendering<'_>) -> Result<Vec<ferrum_kernel::companion::File>> {
        let url = r.needs("comms.meet_url")?;
        let redis = r.needs("comms.meet_redis")?;
        let external = !matches!(r.setting("comms.meet_external_ip").map(|v| v.to_ascii_lowercase()).as_deref(), Some("false"));
        let current = r.versions(keys::MEET_SECRET.name).await?.into_iter().next().ok_or_else(|| Error::invalid("render the service meet first"))?;
        let secret = std::str::from_utf8(&current.value).map_err(|_| Error::invalid("meet.secret is text"))?;
        let mut yaml = Zeroizing::new(String::with_capacity(1024));
        yaml.push_str("api_key: ");
        quoted(&mut yaml, &key_name(current.version));
        yaml.push_str("\napi_secret: ");
        quoted(&mut yaml, secret);
        yaml.push_str("\nws_url: ");
        quoted(&mut yaml, &url);
        yaml.push_str("\nredis:\n  address: ");
        quoted(&mut yaml, &redis);
        yaml.push_str("\nsip_port: 5060\nrtp_port: 10000-20000\n");
        yaml.push_str(if external { "use_external_ip: true\n" } else { "use_external_ip: false\n" });
        let bytes = Zeroizing::new(std::mem::take(&mut *yaml).into_bytes());
        Ok(vec![ferrum_kernel::companion::File { name: "config.yaml".into(), bytes, secret: true }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_plus_and_digits() {
        assert_eq!(valid_number("+44 20 7946-0000").as_deref(), Some("+442079460000"));
        for bad in ["4420794600", "+1234567", "+1234567890123456", "+44 20 abc", ""] {
            assert_eq!(valid_number(bad), None, "{bad}");
        }
        assert_eq!(normal("+1 (415) 555-0100"), "+14155550100");
    }
}
