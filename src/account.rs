//! Email accounts. Passwords and the inbound webhook token are secret fields: sealed by the
//! platform outside the record, never returned (reads show `true` when set) and read here only
//! to talk to the mail servers. The inbound webhook URL is shown once, when it is created.

use crate::util::{self, b, id, int, s};
use async_trait::async_trait;
use ferrum_kernel::{Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx};
use ferrum_meta::{EntityKind, FieldType};
use serde_json::{Map, Value, json};
use std::net::SocketAddr;
use uuid::Uuid;

/// Where inbound mail values come from when it creates a record.
pub const SOURCES: &[&str] = &["subject", "sender", "sender_name", "content", "text_content", "received_at", "account"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Tls,
    StartTls,
    None,
}

#[derive(Debug, Clone)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: Option<String>,
    pub password: Option<String>,
    /// The operator lets this host be reached on a private address: `FERRUM_CONNECTION_HOSTS` names it (or private
    /// addresses are allowed, in development), as for the platform's connections.
    pub named: bool,
}

impl Server {
    /// Where a socket to this server connects: its host resolved once and, unless the operator named the host, refused
    /// before any connection when an address is private, loopback or link-local (the cloud's metadata address among
    /// them), as the platform's `outbox::is_private` says. The socket connects to these addresses and never asks for
    /// the name again, so an answer that changes after the check reaches nothing new.
    pub async fn addresses(&self) -> Result<Vec<SocketAddr>> {
        let unresolved = |why: String| Error::Unavailable(format!("{} does not resolve{why}", self.host));
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((self.host.as_str(), self.port)).await.map_err(|e| unresolved(format!(": {e}")))?.collect();
        if addrs.is_empty() {
            return Err(unresolved(String::new()));
        }
        if !self.named && addrs.iter().any(|a| ferrum_kernel::outbox::is_private(a.ip())) {
            return Err(Error::invalid(format!(
                "{} is a private, loopback or link-local address; mail goes there only when the operator names the host",
                self.host
            )));
        }
        Ok(addrs)
    }
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: Uuid,
    pub name: String,
    pub address: String,
    pub display_name: Option<String>,
    pub company: Option<Uuid>,
    pub enable_outgoing: bool,
    pub smtp: Option<Server>,
    pub enable_incoming: bool,
    pub imap: Option<Server>,
    pub folder: String,
    pub signature: Option<String>,
    pub append_to: Option<String>,
    pub mapping: Option<Map<String, Value>>,
    pub last_uid: i64,
    pub uid_validity: i64,
    /// Mail the provider marked as spam is kept as spam here (`X-Spam-Flag`, `X-Spam-Status`).
    pub trust_spam_mark: bool,
    /// `transport: Connection`: the connection whose sign-in reads and sends it (src/remote_mail.rs), and whose it is.
    pub connection: Option<String>,
    pub owner: Option<String>,
}

impl Account {
    /// The domain of the account's address, for Message-IDs.
    pub fn domain(&self) -> &str {
        self.address.rsplit_once('@').map(|(_, d)| d).unwrap_or("ferrum.local")
    }
}

fn security(v: Option<&str>, default: Security) -> Security {
    match v {
        Some("TLS") => Security::Tls,
        Some("STARTTLS") => Security::StartTls,
        Some("None") => Security::None,
        _ => default,
    }
}

/// Loads an account with its passwords (for sending and polling only; never returned to users).
pub async fn load(k: &Kernel, tx: &mut Tx, tenant: Uuid, account: Uuid) -> Result<Option<Account>> {
    let row: Option<Value> = sqlx::query_scalar("select to_jsonb(a) from e_email_account a where a.tenant_id = $1 and a.id = $2")
        .bind(tenant)
        .bind(account)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(d) = row.map(util::obj) else { return Ok(None) };
    let smtp_password = crate::keys::field(k, tx, tenant, "EmailAccount", account, "smtp_password").await?.map(|p| p.to_string());
    let imap_password = crate::keys::field(k, tx, tenant, "EmailAccount", account, "imap_password").await?.map(|p| p.to_string());
    let live = k.live();
    let named = |h: &str| k.settings.webhooks_allow_private || live.connection_hosts.iter().any(|n| n.eq_ignore_ascii_case(h));
    let server = |host: &str, port: &str, sec: &str, user: &str, password: Option<String>, default_port: i64, default_sec: Security| {
        s(&d, host).map(|h| Server {
            host: h.to_string(),
            port: u16::try_from(if int(&d, port) > 0 { int(&d, port) } else { default_port }).unwrap_or(25),
            security: security(s(&d, sec), default_sec),
            username: s(&d, user).map(str::to_string),
            password,
            named: named(h),
        })
    };
    Ok(Some(Account {
        id: account,
        name: s(&d, "account_name").unwrap_or_default().to_string(),
        address: s(&d, "email_address").unwrap_or_default().to_string(),
        display_name: s(&d, "display_name").map(str::to_string),
        company: id(&d, "company"),
        enable_outgoing: b(&d, "enable_outgoing"),
        smtp: server("smtp_host", "smtp_port", "smtp_security", "smtp_username", smtp_password, 587, Security::StartTls),
        enable_incoming: b(&d, "enable_incoming"),
        imap: server("imap_host", "imap_port", "imap_security", "imap_username", imap_password, 993, Security::Tls),
        folder: s(&d, "imap_folder").unwrap_or("INBOX").to_string(),
        signature: s(&d, "signature").map(str::to_string),
        append_to: s(&d, "append_to").map(str::to_string),
        mapping: d.get("append_to_mapping").and_then(Value::as_object).cloned().filter(|m| !m.is_empty()),
        last_uid: int(&d, "last_uid"),
        uid_validity: int(&d, "uid_validity"),
        trust_spam_mark: b(&d, "trust_spam_mark"),
        connection: s(&d, "connection").filter(|_| s(&d, "transport") == Some("Connection")).map(str::to_string),
        owner: s(&d, "owner").map(str::to_string),
    }))
}

/// The default outgoing account for a company: its own default, else the shared default.
pub async fn default_outgoing(tx: &mut Tx, tenant: Uuid, company: Option<Uuid>) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from e_email_account where tenant_id = $1 and enable_outgoing and default_outgoing \
         and (company = $2 or company is null) order by (company is null), created_at limit 1",
    )
    .bind(tenant)
    .bind(company)
    .fetch_optional(&mut **tx)
    .await?)
}

/// A host name or address without scheme, path or spaces.
fn valid_host(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]_".contains(c))
}

pub struct AccountHook;

#[async_trait]
impl DocHook for AccountHook {
    /// A person who is not a Comms Manager connects their own mailbox, by their own sign-in: it is theirs alone.
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if !doc.contains_key("created_at") && !hc.ctx.is_system && !hc.ctx.roles.iter().any(|r| r == "Comms Manager") {
            doc.insert("owner".into(), json!(hc.ctx.email.to_lowercase()));
            doc.insert("transport".into(), json!("Connection"));
        }
        if crate::remote_mail::by_sign_in(doc) && !doc.contains_key("created_at") && s(doc, "owner").is_none() {
            doc.insert("owner".into(), json!(hc.ctx.email.to_lowercase()));
        }
        Ok(())
    }

    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if !crate::remote_mail::by_sign_in(doc) {
            return Ok(());
        }
        if old.is_some_and(|o| s(o, "connection") != s(doc, "connection")) {
            return Err(Error::field("connection", "a mailbox's sign-in is chosen when it is connected, never changed"));
        }
        let Some(c) = s(doc, "connection") else { return Err(Error::field("connection", "say which sign-in reads this mailbox")) };
        // Its servers are the provider's description's, never the person's own: no host, port or login of its own.
        let own_server = ["smtp_host", "smtp_username", "imap_host", "imap_username"]
            .into_iter()
            .find(|f| s(doc, f).is_some())
            .or_else(|| {
                ["smtp_password", "imap_password"]
                    .into_iter()
                    .find(|f| doc.get(*f).is_some_and(|v| *v == json!(true) || v.as_str().is_some_and(|x| !x.is_empty())))
            })
            .or_else(|| {
                [("smtp_port", 587), ("imap_port", 993)].into_iter().find(|(f, d)| doc.get(*f).and_then(Value::as_i64).is_some_and(|p| p != *d)).map(|(f, _)| f)
            });
        if let Some(f) = own_server {
            return Err(Error::field(f, "a mailbox by sign-in takes its servers from the provider's description: leave it empty"));
        }
        if old.is_none() {
            crate::remote_mail::meta_of(hc.kernel, hc.ctx.tenant, c).await?;
            // Read through its owner's own sign-in at that provider, which they hold now (nobody else's).
            if !hc.ctx.is_system
                && s(doc, "owner").is_some_and(|o| o.eq_ignore_ascii_case(&hc.ctx.email))
                && !crate::remote_mail::connected(hc.kernel, hc.ctx, c).await?
            {
                return Err(Error::field("connection", "sign in to that provider yourself first: a mailbox is read only through its owner's own sign-in"));
            }
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut errors = Vec::new();
        // A mailbox by sign-in has no mail server of its own to describe.
        let by_server = !crate::remote_mail::by_sign_in(doc);
        let mut err = |f: &str, m: &str| errors.push(FieldError::new(f, m));
        for host in ["smtp_host", "imap_host"] {
            if s(doc, host).is_some_and(|h| !valid_host(h)) {
                err(host, "enter a host name such as smtp.example.com (no https:// or spaces)");
            }
        }
        if b(doc, "enable_outgoing") && by_server {
            if s(doc, "smtp_host").is_none() {
                err("smtp_host", "is required for sending");
            }
            if s(doc, "smtp_username").is_some() && !b(doc, "smtp_password") {
                err("smtp_password", "set the SMTP password");
            }
        } else if b(doc, "default_outgoing") && !b(doc, "enable_outgoing") {
            err("default_outgoing", "only an account that sends can be the default");
        }
        if b(doc, "enable_incoming") && by_server {
            for f in ["imap_host", "imap_username"] {
                if s(doc, f).is_none() {
                    err(f, "is required for receiving");
                }
            }
            if !b(doc, "imap_password") {
                err("imap_password", "set the IMAP password");
            }
            if s(doc, "imap_folder").is_none() {
                err("imap_folder", "is required for receiving");
            }
        }
        if let Some(target) = s(doc, "append_to") {
            match hc.ctx.schema.entity(target) {
                Some(e) if matches!(e.def.kind, EntityKind::Master | EntityKind::Document) => {
                    if let Some(m) = doc.get("append_to_mapping").filter(|v| !v.is_null()) {
                        match m.as_object() {
                            None => err("append_to_mapping", "must be an object of target field → source"),
                            Some(m) => {
                                for (field, source) in m {
                                    if !e.field(field).is_some_and(|f| f.ftype != FieldType::Table) {
                                        err("append_to_mapping", &format!("{target} has no field {field}"));
                                    }
                                    if !source.as_str().is_some_and(|x| SOURCES.contains(&x)) {
                                        err("append_to_mapping", &format!("{source} is not a source; use one of {}", SOURCES.join(", ")));
                                    }
                                }
                            }
                        }
                    }
                }
                _ => err("append_to", &format!("{target} is not an installed master or document entity")),
            }
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        if b(doc, "default_outgoing") {
            let other: Option<String> = sqlx::query_scalar(
                "select account_name from e_email_account where tenant_id = $1 and id <> $2 and default_outgoing \
                 and company is not distinct from $3 limit 1",
            )
            .bind(hc.ctx.tenant)
            .bind(util::doc_id(doc)?)
            .bind(id(doc, "company"))
            .fetch_optional(&mut **hc.tx)
            .await?;
            if let Some(name) = other {
                return Err(Error::field("default_outgoing", format!("{name} is already the default for this company; untick it first")));
            }
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name == "sender" {
            // Can this account send now, and from which address: the checks a send makes, and whether the address's domain
            // is the workspace's and proven. Nothing changes.
            let account = util::doc_id(doc)?;
            let acc = load(hc.kernel, hc.tx, hc.ctx.tenant, account).await?.ok_or_else(|| Error::NotFound("Email Account".into()))?;
            let why = crate::mail::why_not_send(&acc);
            let domain = acc.address.rsplit_once('@').map(|(_, d)| d.to_ascii_lowercase());
            let verified = match domain {
                Some(d) => {
                    crate::outbound::on_workspace_domain(hc.kernel, hc.tx, hc.ctx.tenant, &acc.address).await?
                        && hc.kernel.domain_proven(hc.ctx.tenant, &d).await?
                }
                None => false,
            };
            return Ok(Some(json!({"can_send": why.is_none(), "address": acc.address, "domain_verified": verified, "why_not": why})));
        }
        if name != "rotate_inbound_token" {
            return Ok(None);
        }
        let account = util::doc_id(doc)?;
        let secret = util::new_token();
        let mut patch = Doc::new();
        patch.insert("inbound_token".into(), json!(secret));
        hc.kernel.update_tx(&util::sys(hc.ctx), hc.tx, "EmailAccount", account, patch, None).await?;
        let token = util::record_token(account, &secret);
        // A mail provider posts to it: the address other services call.
        let (path, url) = util::public_url(hc.kernel, hc.tx, hc.ctx.tenant, &format!("/inbound/{token}"), util::For::Services).await?;
        Ok(Some(json!({
            "token": token,
            "path": path,
            "url": url,
            "note": "POST raw MIME (message/rfc822) here. The address is shown only now; create a new one if it is lost.",
        })))
    }
}
