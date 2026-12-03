//! Inbound routes: a message becomes another app's record through that app's own operation (design S2-S5-comms 2.3).
//!
//! A route (`InboundRoute`) names a channel, for Email an address on one of the workspace's domains
//! (`support@acme.test`, or a pattern `ticket-*@acme.test`), the entity it makes records of and the operation that does
//! it: the entity's `create`, or an action of it that takes the message (parameters named `from` and `text`, and any of
//! [`PARAMS`] it declares). It runs through the gate as whoever saved it, as they are when the message arrives, or as
//! the system for an app's own route (`managed`). Nothing here knows an app: a route is data.
//!
//! * `support@acme.test` is also `support+anything@acme.test`; what follows the `+` is the message's `token`;
//!   `ticket-*@acme.test` takes what the `*` matched as the token. One `*` at most, no `+` in a route's address.
//! * The message is matched on its To, its Cc and the recipient the server delivered it to (so a Bcc is found too). It goes
//!   to each enabled route that matches, once, in the transaction that stores it, behind a savepoint: a route that
//!   fails undoes its own work only, and the message is stored all the same, with the reason in `route_error`.
//! * No two routes take the same address, and none takes an address a person's or a shared mailbox owns.
//! * The message is recorded as taken (`routed_to`) and stays in the mailbox it was addressed to unless every route that
//!   took it says `keep_in_mailbox: false` and none failed (`hidden_from_inbox`). The record the route answers with
//!   is where the message is filed, unless it was already threaded onto one.
//! * A route that makes records (`create`) takes only mail that starts a thread and is not automatic (a reply, a
//!   bounce and an auto-reply make none); an action route takes every message addressed to it.
//! * Text and chat messages that answer nothing the workspace sent arrive through [`crate::replies`] and use the one
//!   route of their channel.
//!
//! Mail kept on the hosted mail server itself is not routed here: it is not stored as a Communication. Point the
//! mail server's forwarding for the address at the account's inbound webhook.

use crate::inbound::ParsedMail;
use crate::util::{self, b, id, s};
use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// What a route's action may take of a message, each a `data` or `text` parameter it declares (Comms passes exactly
/// those it declares).
pub const PARAMS: &[&str] = &[
    "communication",
    "message_id",
    "in_reply_to",
    "references",
    "from",
    "from_name",
    "to",
    "cc",
    "subject",
    "text",
    "attachments",
    "headers",
    "recipient",
    "token",
    "verified",
    "channel",
    "received_at",
    "reference_entity",
    "reference_id",
];

/// Without an explicit mapping, fill the usual field names.
const DEFAULT_MAPPING: &[(&[&str], &str)] = &[
    (&["subject", "title"], "subject"),
    (&["raised_by", "email", "email_id", "email_address", "contact_email", "customer_email"], "sender"),
    (&["lead_name", "contact_name", "customer_name", "full_name", "first_name", "person_name"], "sender_name"),
    (&["description", "details", "content", "message", "notes"], "text_content"),
];

/// How many records one sender makes through routes in an hour.
const PER_SENDER_HOUR: i64 = 20;
const MAX_BODY_CHARS: usize = 900_000;

fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// The one capability of `entity` named `operation` (`create` or an action, an overlay's included), through the catalog:
/// its id. Not the platform's (`ferrum.*`), and not Comms' own.
pub(crate) fn resolve(k: &Kernel, ctx: &Ctx, entity: &str, operation: &str) -> Result<String> {
    let none = || Error::invalid(format!("no operation {operation} of {entity}"));
    let ent = ctx.schema.entity(entity).ok_or_else(none)?;
    let sys = util::sys(ctx);
    let found = ctx.schema.packages.iter().filter(|p| p.as_str() != "comms" && !p.starts_with("ferrum")).find_map(|p| {
        let id = format!("{p}.{}.{operation}", snake(&ent.def.name));
        k.capability(&sys, &id).ok().map(|_| id)
    });
    found.ok_or_else(none)
}

/// A route as the hook and the runners read it.
#[derive(Debug, Clone)]
pub(crate) struct Route {
    pub id: Uuid,
    pub address: Option<String>,
    pub target: String,
    pub operation: String,
    pub record: Option<Uuid>,
    pub mapping: Option<Map<String, Value>>,
    pub verified_only: bool,
    pub keep_in_mailbox: bool,
    pub run_as: Option<Uuid>,
    pub had_error: bool,
}

/// An enabled route and the context it runs in: the saver as they are now, the system for an app's own route, or why
/// there is none.
pub(crate) struct Run {
    pub route: Route,
    pub runner: std::result::Result<Ctx, String>,
}

/// The enabled routes of a channel (`Email`, `Text`, `Chat`), each with its runner.
pub(crate) async fn load(k: &Kernel, tenant: Uuid, channel: &str) -> Result<Vec<Run>> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let rows: Vec<Value> =
        sqlx::query_scalar("select to_jsonb(r) from e_inbound_route r where r.tenant_id = $1 and r.enabled and r.channel = $2 order by r.created_at, r.id")
            .bind(tenant)
            .bind(channel)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    let schema = k.registry.schema(tenant).await?;
    let mut out = Vec::new();
    for row in rows {
        let d = util::obj(row);
        let run_as = id(&d, "run_as");
        let route = Route {
            id: util::doc_id(&d)?,
            address: s(&d, "address").map(str::to_lowercase),
            target: s(&d, "target_entity").unwrap_or_default().to_string(),
            operation: s(&d, "operation").unwrap_or("create").to_string(),
            record: s(&d, "record").and_then(|r| r.parse().ok()),
            mapping: d.get("mapping").and_then(Value::as_object).cloned().filter(|m| !m.is_empty()),
            verified_only: b(&d, "verified_only"),
            keep_in_mailbox: d.get("keep_in_mailbox").and_then(Value::as_bool).unwrap_or(true),
            run_as,
            had_error: s(&d, "last_error").is_some(),
        };
        let runner = match run_as {
            Some(user) => {
                k.load_ctx(tenant, user, None, "inbound-route".into()).await.map_err(|e| format!("the person who made this route may no longer use it ({e})"))
            }
            None => Ok(Ctx::system(tenant, schema.clone())),
        };
        out.push(Run { route, runner });
    }
    Ok(out)
}

// ───────────────────────────── the rules of a route ─────────────────────────────

pub struct InboundRouteHook;

#[async_trait]
impl DocHook for InboundRouteHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let existing = doc.contains_key("created_at");
        if existing && b(doc, "managed") && !hc.ctx.is_system {
            return Err(Error::Forbidden("this route is kept by the app that made it".into()));
        }
        for f in ["address", "target_entity", "operation", "record"] {
            if let Some(v) = s(doc, f).map(|v| v.trim().to_string()) {
                doc.insert(f.into(), if v.is_empty() { Value::Null } else { json!(if f == "address" { v.to_ascii_lowercase() } else { v }) });
            }
        }
        if s(doc, "operation").is_none() {
            doc.insert("operation".into(), json!("create"));
        }
        if hc.ctx.is_system {
            if !existing {
                doc.insert("managed".into(), json!(true));
                doc.insert("run_as".into(), Value::Null);
            }
        } else {
            doc.insert("managed".into(), json!(false));
            doc.insert("run_as".into(), json!(hc.ctx.user.to_string()));
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let tenant = hc.ctx.tenant;
        let channel = s(doc, "channel").unwrap_or("Email");
        if channel == "Email" {
            let address = s(doc, "address").ok_or_else(|| Error::field("address", "say the address this route takes"))?;
            let (local, domain) = parse(address)?;
            let pattern = format!("{local}@{domain}");
            // One change at a time per workspace, so two routes cannot both pass the overlap check.
            sqlx::query("select pg_advisory_xact_lock(hashtext($1))").bind(format!("comms-routes|{tenant}")).execute(&mut **hc.tx).await?;
            if !domains(hc.kernel, hc.tx, tenant).await?.contains(&domain) {
                return Err(Error::invalid(format!(
                    "{domain} is not one of the workspace's mail domains (its mail domain while it is proven, or an email account's)"
                )));
            }
            let me = util::doc_id(doc).ok();
            let others: Vec<String> = sqlx::query_scalar(
                "select address from e_inbound_route where tenant_id = $1 and channel = 'Email' and address is not null and ($2::uuid is null or id <> $2)",
            )
            .bind(tenant)
            .bind(me)
            .fetch_all(&mut **hc.tx)
            .await?;
            if let Some(other) = others.iter().find(|o| overlap(&pattern, o)) {
                return Err(Error::Conflict(format!("{pattern} overlaps {other}, which another route takes")));
            }
            for mine in owned(hc.tx, tenant).await? {
                if matches(&pattern, &mine).is_some() {
                    return Err(Error::Conflict(format!("{pattern} takes {mine}, which belongs to a mailbox people use")));
                }
            }
        } else if s(doc, "address").is_some() {
            return Err(Error::field("address", "a text or chat route has no address"));
        }
        let target = s(doc, "target_entity").ok_or_else(|| Error::field("target_entity", "say what it makes"))?;
        let operation = s(doc, "operation").unwrap_or("create");
        let capability = resolve(hc.kernel, hc.ctx, target, operation)?;
        if !hc.ctx.is_system {
            hc.kernel.capability(hc.ctx, &capability).map_err(|e| Error::Forbidden(e.to_string()))?;
        }
        if operation != "create" {
            let ent = hc.ctx.schema.entity(target).ok_or_else(|| Error::invalid(format!("no operation {operation} of {target}")))?;
            let action = ent.def.actions.iter().find(|a| a.name == operation).ok_or_else(|| Error::invalid(format!("no operation {operation} of {target}")))?;
            if !["from", "text"].iter().all(|need| action.params.iter().any(|p| p.name == *need)) {
                return Err(Error::invalid(format!("{operation} of {target} must take the parameters from and text")));
            }
            let record: Uuid = s(doc, "record").and_then(|r| r.parse().ok()).ok_or_else(|| Error::field("record", "the record the action runs on"))?;
            if !hc.ctx.is_system && hc.kernel.get_tx(hc.ctx, hc.tx, target, record, false).await.is_err() {
                return Err(Error::field("record", "does not exist or you cannot read it"));
            }
        }
        Ok(())
    }

    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if b(doc, "managed") && !hc.ctx.is_system {
            return Err(Error::Forbidden("this route is kept by the app that made it".into()));
        }
        Ok(())
    }
}

// ───────────────────────────── taking a message ─────────────────────────────

/// What a message gives a route to work with: the sources of a mapping and the parameters of an action.
pub(crate) type Sources = Map<String, Value>;

/// What one message did through the routes.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// The labels of the entities records were made on.
    pub taken: Vec<String>,
    pub errors: Vec<String>,
    /// Whether a route that took it wants it to stay in its mailbox.
    pub keep: bool,
    /// Where the first route that answered with a record says the message belongs.
    pub filed: Option<(String, Uuid)>,
}

/// The sources of a received email, for the routes it is addressed to.
pub(crate) fn mail_sources(comm: Uuid, mail: &ParsedMail, text: &str, attachments: &[Value], account: &str, reference: Option<&(String, Uuid)>) -> Sources {
    let from = mail.from.as_ref().map(|f| f.1.clone()).unwrap_or_default();
    let from_name = mail.from.as_ref().map(|f| f.0.clone().unwrap_or_else(|| f.1.clone())).unwrap_or_default();
    let verified = if mail.headers.get("x-ferrum-auth").is_some_and(|v| v == "verified") { "yes" } else { "no" };
    let at = util::ts(mail.date.unwrap_or_else(util::now));
    let mut m = Sources::new();
    for (k, v) in [
        ("communication", json!(comm.to_string())),
        ("message_id", json!(mail.message_id)),
        ("in_reply_to", json!(mail.in_reply_to.join(" "))),
        ("references", json!(mail.references.join(" "))),
        ("from", json!(from)),
        ("sender", json!(from)),
        ("from_name", json!(from_name)),
        ("sender_name", json!(from_name)),
        ("to", json!(mail.to.join(", "))),
        ("cc", json!(mail.cc.join(", "))),
        ("subject", json!(if mail.subject.is_empty() { "(no subject)" } else { mail.subject.as_str() })),
        ("text", json!(text)),
        ("text_content", json!(text)),
        ("content", json!(mail.html.clone().unwrap_or_else(|| text.to_string()))),
        ("attachments", json!(json!(attachments).to_string())),
        ("headers", json!(json!(mail.headers).to_string())),
        ("verified", json!(verified)),
        ("channel", json!("email")),
        ("received_at", json!(at)),
        ("account", json!(account)),
        ("reference_entity", json!(reference.map(|r| r.0.clone()).unwrap_or_default())),
        ("reference_id", json!(reference.map(|r| r.1.to_string()).unwrap_or_default())),
    ] {
        m.insert(k.into(), v);
    }
    m
}

/// The routes an email is addressed to, with what each matched: the address as written and its token.
fn addressed(runs: &[Run], mail: &ParsedMail) -> Vec<(usize, String, Option<String>)> {
    let mut candidates: Vec<String> = mail.to.iter().chain(&mail.cc).flat_map(|a| util::mailbox_addresses(a)).collect();
    for h in ["delivered-to", "x-original-to", "envelope-to", "x-envelope-to"] {
        candidates.extend(mail.headers.get(h).map(|v| util::mailbox_addresses(v)).unwrap_or_default());
    }
    runs.iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let pattern = r.route.address.as_deref()?;
            candidates.iter().find_map(|c| matches(pattern, c).map(|t| (i, c.clone(), t)))
        })
        .collect()
}

/// Runs one route on one message in the caller's transaction, behind its own savepoint: the record it made or found
/// (entity, id) when it answers with one, or why it did not take it.
pub(crate) async fn run_one(k: &Kernel, tx: &mut Tx, run: &Run, sources: &Sources, key: String) -> std::result::Result<Option<(String, Uuid)>, String> {
    let route = &run.route;
    let runner = run.runner.as_ref().map_err(|e| e.clone())?;
    sqlx::query("savepoint inbound_route").execute(&mut **tx).await.map_err(|e| e.to_string())?;
    let done = invoke(k, tx, runner, route, sources, key).await;
    let end = if done.is_ok() { "release savepoint inbound_route" } else { "rollback to savepoint inbound_route; release savepoint inbound_route" };
    sqlx::raw_sql(end).execute(&mut **tx).await.map_err(|e| e.to_string())?;
    done.map_err(|e| e.to_string())
}

async fn invoke(k: &Kernel, tx: &mut Tx, runner: &Ctx, route: &Route, sources: &Sources, key: String) -> Result<Option<(String, Uuid)>> {
    let capability = resolve(k, runner, &route.target, &route.operation)?;
    let ent = runner.schema.entity(&route.target).ok_or_else(|| Error::invalid(format!("no operation {} of {}", route.operation, route.target)))?;
    let input = if route.operation == "create" {
        let mut doc = Doc::new();
        let source = |name: &str| -> Value {
            match name.strip_prefix('=') {
                Some(fixed) => json!(fixed),
                None => sources.get(name).cloned().unwrap_or(Value::Null),
            }
        };
        match &route.mapping {
            Some(m) => {
                for (field, from) in m {
                    doc.insert(field.clone(), source(from.as_str().unwrap_or_default()));
                }
            }
            None => {
                for (fields, from) in DEFAULT_MAPPING {
                    if let Some(f) = fields.iter().find(|f| ent.field(f).is_some()) {
                        doc.insert(f.to_string(), source(from));
                    }
                }
            }
        }
        // Keep values inside each field's limits so a long subject never loses the mail.
        for (name, v) in doc.iter_mut() {
            if let (Some(f), Value::String(t)) = (ent.field(name), &*v) {
                let long = matches!(f.ftype, ferrum_meta::FieldType::Text | ferrum_meta::FieldType::Markdown | ferrum_meta::FieldType::Code);
                let max = f.max_length.map(|m| m as usize).unwrap_or(if long { MAX_BODY_CHARS } else { 1000 });
                *v = json!(util::cut(t, max));
            }
        }
        json!({"values": doc})
    } else {
        let action = ent
            .def
            .actions
            .iter()
            .find(|a| a.name == route.operation)
            .ok_or_else(|| Error::invalid(format!("no operation {} of {}", route.operation, route.target)))?;
        let record = route.record.ok_or_else(|| Error::invalid("the route has no record to run the action on"))?;
        // Exactly the parameters the action declares, of those a message has.
        let params: Map<String, Value> = action
            .params
            .iter()
            .filter(|p| PARAMS.contains(&p.name.as_str()))
            .filter_map(|p| sources.get(&p.name).map(|v| (p.name.clone(), v.clone())))
            .collect();
        json!({"id": record, "params": params})
    };
    let receipt = k.invoke_tx(runner, tx, &Invocation::new(capability, input).key(key)).await?;
    let filed = if route.operation == "create" {
        receipt.result.get("id").and_then(Value::as_str).and_then(|i| i.parse().ok()).map(|i| (route.target.clone(), i))
    } else {
        let entity = receipt.result.get("entity").and_then(Value::as_str).map(str::to_string);
        let record = receipt.result.get("id").and_then(Value::as_str).and_then(|i| i.parse().ok());
        entity.zip(record)
    };
    Ok(filed)
}

/// The workspace's records a sender made through routes in the last hour.
async fn made_by(tx: &mut Tx, tenant: Uuid, from: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from e_communication where tenant_id = $1 and sender = $2 and routed_to is not null and created_at > now() - interval '1 hour'",
    )
    .bind(tenant)
    .bind(from)
    .fetch_one(&mut **tx)
    .await?)
}

/// Hands the stored email `comm` to each route it is addressed to, once each, and records who took it: `routed_to`,
/// `route_error` and `hidden_from_inbox` on the message, `last_error` on a route that failed, the event
/// `comms.message_routed` for each that took it, and where it is filed (unless it was already threaded).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn take(
    k: &Kernel,
    tx: &mut Tx,
    tenant: Uuid,
    runs: &[Run],
    comm: Uuid,
    mail: &ParsedMail,
    sources: &Sources,
    threaded: Option<&(String, Uuid)>,
    new_thread: bool,
) -> Result<()> {
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut out = Outcome::default();
    let from = sources.get("from").and_then(Value::as_str).unwrap_or_default().to_string();
    for (i, recipient, token) in addressed(runs, mail) {
        let run = &runs[i];
        let route = &run.route;
        let mut sources = sources.clone();
        sources.insert("recipient".into(), json!(recipient));
        sources.insert("token".into(), json!(token));
        // A route that makes records takes the mail that starts a thread, and not the automatic kind.
        if route.operation == "create" && (!new_thread || mail.automatic) {
            continue;
        }
        let refusal = if route.verified_only && mail.headers.get("x-ferrum-auth").is_none_or(|v| v != "verified") {
            Some("not verified: its sender could not be verified".to_string())
        } else if made_by(tx, tenant, &from).await? >= PER_SENDER_HOUR {
            Some(format!("too many from this sender: {PER_SENDER_HOUR} records an hour"))
        } else {
            None
        };
        let key = format!("inbound:{}:{}", route.id, mail.message_id.clone().unwrap_or_else(|| comm.to_string()));
        let result = match refusal {
            Some(why) => Err(why),
            None => run_one(k, tx, run, &sources, key).await,
        };
        match result {
            Ok(filed) => {
                let label = sys.schema.entity(&route.target).map(|e| e.def.label.clone()).unwrap_or_else(|| route.target.clone());
                out.taken.push(label);
                out.keep |= route.keep_in_mailbox;
                if let Some((entity, record)) = filed {
                    ferrum_kernel::outbox::enqueue(
                        tx,
                        tenant,
                        "comms.message_routed",
                        Some("InboundRoute"),
                        Some(route.id),
                        json!({"route": route.id.to_string(), "entity": entity, "record": record.to_string(), "channel": "Email"}),
                    )
                    .await?;
                    out.filed.get_or_insert((entity, record));
                }
                if route.had_error {
                    k.set_values_tx(&sys, tx, "InboundRoute", route.id, util::obj(json!({"last_error": null}))).await?;
                }
            }
            Err(why) => {
                tracing::warn!(%tenant, route = %route.id, communication = %comm, "a route did not take inbound mail: {why}");
                k.set_values_tx(&sys, tx, "InboundRoute", route.id, util::obj(json!({"last_error": util::cut(&why, 500)}))).await?;
                out.errors.push(format!("{}: {why}", route.target));
            }
        }
    }
    if out.taken.is_empty() && out.errors.is_empty() {
        return Ok(());
    }
    let mut values = Doc::new();
    values.insert("routed_to".into(), if out.taken.is_empty() { Value::Null } else { json!(out.taken.join(", ")) });
    values.insert("route_error".into(), if out.errors.is_empty() { Value::Null } else { json!(util::cut(&out.errors.join("; "), 2000)) });
    values.insert("hidden_from_inbox".into(), json!(!out.taken.is_empty() && !out.keep && out.errors.is_empty()));
    if threaded.is_none()
        && let Some((entity, record)) = &out.filed
    {
        values.insert("reference_entity".into(), json!(entity));
        values.insert("reference_id".into(), json!(record.to_string()));
    }
    k.set_values_tx(&sys, tx, "Communication", comm, values).await?;
    Ok(())
}

// ───────────────────────────── the old forms ─────────────────────────────

/// Moves what the old form kept to routes: each email account with `append_to` gets a route `{Email, its address,
/// append_to, create, append_to_mapping}` made as the system (an app-like route that runs as the system, as the
/// account's did), and `append_to` is cleared, in one transaction. Nothing left to adopt is a no-op. Returns how many.
pub async fn adopt(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let rows: Vec<(Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select id, email_address, append_to, append_to_mapping from e_email_account where tenant_id = $1 and append_to is not null and email_address like '%@%' order by created_at",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut n = 0;
    for (account, address, target, mapping) in rows {
        sqlx::query("savepoint adopt").execute(&mut *tx).await?;
        let values = util::obj(json!({"channel": "Email", "address": address.to_ascii_lowercase(), "target_entity": target, "operation": "create",
                                      "mapping": mapping.filter(|m| m.as_object().is_some_and(|o| !o.is_empty())), "keep_in_mailbox": true, "enabled": true}));
        match k.insert_tx(&sys, &mut tx, "InboundRoute", values).await {
            Ok(_) => {
                sqlx::query("release savepoint adopt").execute(&mut *tx).await?;
                k.set_values_tx(&sys, &mut tx, "EmailAccount", account, util::obj(json!({"append_to": null, "append_to_mapping": null}))).await?;
                n += 1;
            }
            Err(e) => {
                sqlx::query("rollback to savepoint adopt; release savepoint adopt").execute(&mut *tx).await?;
                tracing::warn!(%tenant, %account, "an email account's append_to could not become a route: {e}");
            }
        }
    }
    tx.commit().await?;
    Ok(n)
}

/// `local@domain` in lower case when it is a usable registration.
pub(crate) fn parse(address: &str) -> Result<(String, String)> {
    let a = address.trim().to_ascii_lowercase();
    let (local, domain) = a.split_once('@').ok_or_else(|| Error::invalid(format!("'{address}' is not an address")))?;
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && local.matches('*').count() <= 1
        && local.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'*'));
    let domain_ok = domain.contains('.') && domain.len() <= 253 && domain.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'));
    if !local_ok || !domain_ok {
        return Err(Error::invalid(format!("'{address}' cannot be registered: letters, digits, '.', '_' and '-' before the @, at most one '*', and a domain")));
    }
    Ok((local.to_string(), domain.to_string()))
}

/// What `local` (of a registration) takes of an address's local part: `Some(token)` when it matches. The
/// part after a `+` is the token of a plain registration; a `*` takes what it matched.
fn local_token(registered: &str, local: &str) -> Option<Option<String>> {
    match registered.split_once('*') {
        None => {
            let (base, tag) = match local.split_once('+') {
                Some((b, t)) => (b, Some(t.to_string()).filter(|t| !t.is_empty())),
                None => (local, None),
            };
            (base == registered).then_some(tag)
        }
        Some((pre, suf)) => {
            let middle = local.strip_prefix(pre)?.strip_suffix(suf)?;
            (local.len() >= pre.len() + suf.len() && !middle.is_empty()).then(|| Some(middle.to_string()))
        }
    }
}

/// The token an address gives to `registered` (`local@domain`), when it is for it.
pub fn matches(registered: &str, address: &str) -> Option<Option<String>> {
    let (rl, rd) = registered.split_once('@')?;
    let (al, ad) = address.trim().to_ascii_lowercase().rsplit_once('@').map(|(l, d)| (l.to_string(), d.to_string()))?;
    (rd == ad).then(|| local_token(rl, &al)).flatten()
}

/// Whether two registrations could take the same address (same domain, and local parts that some address fits both).
pub(crate) fn overlap(a: &str, b: &str) -> bool {
    let (Some((al, ad)), Some((bl, bd))) = (a.split_once('@'), b.split_once('@')) else { return false };
    if ad != bd {
        return false;
    }
    match (al.split_once('*'), bl.split_once('*')) {
        (None, None) => al == bl,
        (Some(_), None) => local_token(al, bl).is_some(),
        (None, Some(_)) => local_token(bl, al).is_some(),
        (Some((ap, asf)), Some((bp, bsf))) => (ap.starts_with(bp) || bp.starts_with(ap)) && (asf.ends_with(bsf) || bsf.ends_with(asf)),
    }
}

/// The domains addresses may be routed on: the workspace's mail domain while it is proven to be the workspace's
/// (asked each time: its claim may have been removed), and those of its email accounts.
pub async fn domains(k: &Kernel, tx: &mut Tx, tenant: Uuid) -> Result<Vec<String>> {
    let mut out: Vec<String> =
        sqlx::query_scalar("select lower(split_part(email_address, '@', 2)) from e_email_account where tenant_id = $1 and email_address like '%@%'")
            .bind(tenant)
            .fetch_all(&mut **tx)
            .await?;
    let hosted: Option<Option<String>> =
        sqlx::query_scalar("select mail_domain from e_comms_settings where tenant_id = $1 limit 1").bind(tenant).fetch_optional(&mut **tx).await?;
    if let Some(domain) = hosted.flatten().as_deref().and_then(crate::hosted::domain_of)
        && k.domain_proven(tenant, &domain).await?
    {
        out.push(domain);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// The addresses people own: hosted mailboxes and shared mailboxes (the latter on the mail domain).
pub(crate) async fn owned(tx: &mut Tx, tenant: Uuid) -> Result<Vec<String>> {
    let mut out: Vec<String> = sqlx::query_scalar("select lower(email) from e_hosted_mailbox where tenant_id = $1").bind(tenant).fetch_all(&mut **tx).await?;
    let domain: Option<Option<String>> =
        sqlx::query_scalar("select mail_domain from e_comms_settings where tenant_id = $1 limit 1").bind(tenant).fetch_optional(&mut **tx).await?;
    if let Some(d) = domain.flatten().map(|d| d.trim().trim_start_matches('@').to_ascii_lowercase()).filter(|d| !d.is_empty()) {
        let shared: Vec<String> =
            sqlx::query_scalar("select lower(address) from e_shared_mailbox where tenant_id = $1").bind(tenant).fetch_all(&mut **tx).await?;
        out.extend(shared.into_iter().map(|a| format!("{a}@{d}")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_takes_its_plus_tag_and_a_star_takes_what_it_matched() {
        assert_eq!(matches("support@acme.test", "Support@Acme.test"), Some(None));
        assert_eq!(matches("support@acme.test", "support+k3j9@acme.test"), Some(Some("k3j9".into())));
        assert_eq!(matches("support@acme.test", "support2@acme.test"), None);
        assert_eq!(matches("support@acme.test", "support@other.test"), None);
        assert_eq!(matches("ticket-*@acme.test", "ticket-0042-x7@acme.test"), Some(Some("0042-x7".into())));
        assert_eq!(matches("ticket-*@acme.test", "ticket-@acme.test"), None);
        assert_eq!(matches("*-desk@acme.test", "it-desk@acme.test"), Some(Some("it".into())));
    }

    #[test]
    fn registrations_that_could_take_the_same_address_overlap() {
        assert!(overlap("support@a.test", "support@a.test"));
        assert!(!overlap("support@a.test", "support@b.test"));
        assert!(overlap("ticket-*@a.test", "ticket-12@a.test"));
        assert!(overlap("ticket-*@a.test", "ticket-1*@a.test"));
        assert!(overlap("t*@a.test", "*x@a.test"));
        assert!(!overlap("ticket-*@a.test", "order-*@a.test"));
        assert!(!overlap("a*b@x.test", "c*d@x.test"));
    }

    #[test]
    fn only_plain_addresses_register() {
        assert!(parse("Support@Acme.test").is_ok());
        for bad in ["support", "a+b@x.test", "a*b*c@x.test", "a b@x.test", "@x.test", "a@localhost", "a@x.test\nbcc: y@z.test"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
