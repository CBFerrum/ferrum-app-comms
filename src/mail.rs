//! Outgoing mail and the communication log.
//!
//! Creating an outgoing Email communication queues it: status Queued, a Message-ID, threading
//! headers from the message it answers, the sending account. After commit [`MailSink`] sends it.
//! Each send first claims the row (Queued → Sending) in a transaction of its own, so redelivered
//! events and concurrent workers never send twice, and records the outcome afterwards. A crash
//! between the claim and that record leaves the row in Sending, and SMTP cannot be asked whether
//! the server took the message: after ten minutes maintenance marks it Failed, saying it may have
//! been delivered, and tells its author, who can send it again (Retry Sending); it is never sent
//! again on its own. Transient failures (timeouts, 4xx replies) retry with backoff until the
//! tenant's `max_send_attempts`; permanent ones (5xx replies, bad addresses) fail at once.

use crate::account::{self, Account, Security, Server};
use crate::template;
use crate::util::{self, File, id, int, s};
use async_trait::async_trait;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::retention::Purpose;
use ferrum_kernel::{Access, Action, Ctx, Doc, DocHook, Error, EventSink, FieldError, HookCtx, Kernel, Result, SiteRequest, Tx, notify};
use lettre::Message;
use lettre::message::header::{ContentType, HeaderName, HeaderValue};
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use serde_json::{Map, Value, json};
use sqlx::{Postgres, QueryBuilder};
use std::sync::LazyLock;
use std::time::Duration;
use uuid::Uuid;

/// SMTP command timeout; the whole handover is bounded by twice that.
const SMTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RECIPIENTS: usize = 100;
/// Fields that record what was sent or received; they cannot change once the mail left or arrived.
const SENT_FIELDS: &[&str] = &[
    "subject",
    "channel",
    "direction",
    "email_account",
    "recipients",
    "cc",
    "bcc",
    "content",
    "text_content",
    "attachments",
    "communication_date",
    "reply_to",
];

// ───────────────────────────── addresses and MIME ─────────────────────────────

/// Splits an address list on commas, semicolons and line breaks outside quotes and `<...>`.
fn split_addresses(v: &str) -> Vec<&str> {
    let (mut out, mut start, mut quoted, mut angle) = (Vec::new(), 0, false, false);
    for (i, c) in v.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' | ';' | '\n' | '\r' if !quoted && !angle => {
                out.push(&v[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&v[start..]);
    out.into_iter().map(str::trim).filter(|p| !p.is_empty()).collect()
}

/// Parses a list of addresses (`a@b.test, "Rao, Priya" <p@x.test>`; `;` separates too).
pub fn mailboxes(v: Option<&str>) -> std::result::Result<Vec<Mailbox>, String> {
    let mut out = Vec::new();
    for part in split_addresses(v.unwrap_or_default()) {
        out.push(part.parse::<Mailbox>().map_err(|_| format!("'{part}' is not a valid email address"))?);
    }
    Ok(out)
}

fn join(list: &[Mailbox]) -> String {
    list.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// A recipients value from JSON: a string or a list of strings.
fn recipients_value(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(a)) => Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
        _ => None,
    }
}

pub struct Outgoing {
    pub from: Mailbox,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    pub subject: String,
    pub html: String,
    pub text: String,
    /// Without angle brackets.
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<File>,
    /// iCalendar invitation: (METHOD, text).
    pub ics: Option<(String, String)>,
    pub headers: Vec<(String, String)>,
    /// Where answers go, when not to From.
    pub reply_to: Option<Mailbox>,
    /// The SMTP envelope sender (where bounces go), when not From's address.
    pub envelope_from: Option<lettre::Address>,
}

/// The headers a bulk sender legitimately needs on a message (RFC 2369, RFC 8058, Feedback-ID,
/// RFC 3834); `X-` names are free too. Nothing else: never From, To, Cc, Bcc, Subject, Reply-To,
/// Content-* or a Received line.
const EXTRA_HEADERS: [&str; 6] = ["list-unsubscribe", "list-unsubscribe-post", "list-id", "precedence", "auto-submitted", "feedback-id"];
const MAX_EXTRA_HEADERS: usize = 20;
const MAX_HEADER_VALUE: usize = 998;

/// A Communication's `headers` (an object of name to value) as the message's extra headers, or
/// what is wrong with them: a name outside the allow-list, a value of several lines, no text or
/// too long. Checked when the Communication is saved, and again as it is sent.
pub fn extra_headers(v: Option<&Value>) -> std::result::Result<Vec<(String, String)>, String> {
    let map = match v {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("headers are an object of header names and values".into()),
    };
    if map.len() > MAX_EXTRA_HEADERS {
        return Err(format!("at most {MAX_EXTRA_HEADERS} extra headers"));
    }
    let mut out = Vec::new();
    for (name, value) in map {
        let lower = name.to_ascii_lowercase();
        let token = !name.is_empty() && name.len() <= 100 && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
        if !token || !(EXTRA_HEADERS.contains(&lower.as_str()) || lower.starts_with("x-") && lower.len() > 2) {
            return Err(format!(
                "'{name}' may not be set as a header: only List-Unsubscribe, List-Unsubscribe-Post, List-Id, Precedence, Auto-Submitted, Feedback-ID and X- headers"
            ));
        }
        let value = value.as_str().ok_or_else(|| format!("the value of {name} is text"))?;
        if value.trim().is_empty() || value.len() > MAX_HEADER_VALUE || value.chars().any(char::is_control) {
            return Err(format!("the value of {name} is one line of at most {MAX_HEADER_VALUE} characters"));
        }
        out.push((name.clone(), value.to_string()));
    }
    Ok(out)
}

fn ctype(v: &str) -> ContentType {
    ContentType::parse(v).unwrap_or(ContentType::parse("application/octet-stream").expect("valid content type"))
}

/// Builds the MIME message: multipart/alternative (text, HTML and an iCalendar part for
/// invitations) inside multipart/mixed when there are attachments.
pub fn build(o: Outgoing) -> std::result::Result<Message, String> {
    let mut alt = MultiPart::alternative().singlepart(SinglePart::plain(o.text)).singlepart(SinglePart::html(o.html));
    if let Some((method, ics)) = &o.ics {
        alt = alt.singlepart(SinglePart::builder().header(ctype(&format!("text/calendar; charset=utf-8; method={method}"))).body(ics.clone()));
    }
    let body = if o.attachments.is_empty() && o.ics.is_none() {
        alt
    } else {
        let mut mixed = MultiPart::mixed().multipart(alt);
        if let Some((_, ics)) = &o.ics {
            mixed = mixed.singlepart(Attachment::new("invite.ics".into()).body(ics.clone(), ctype("application/ics")));
        }
        for a in o.attachments {
            mixed = mixed.singlepart(Attachment::new(a.file_name).body(a.data, ctype(&a.content_type)));
        }
        mixed
    };
    let envelope_from = o.envelope_from;
    let recipients: Vec<lettre::Address> = o.to.iter().chain(&o.cc).chain(&o.bcc).map(|m| m.email.clone()).collect();
    let mut b = Message::builder().from(o.from).subject(o.subject).message_id(Some(format!("<{}>", o.message_id)));
    for m in o.to {
        b = b.to(m);
    }
    for m in o.cc {
        b = b.cc(m);
    }
    for m in o.bcc {
        b = b.bcc(m);
    }
    if let Some(r) = o.in_reply_to {
        b = b.in_reply_to(format!("<{r}>"));
    }
    if !o.references.is_empty() {
        b = b.references(o.references.iter().map(|r| format!("<{r}>")).collect::<Vec<_>>().join(" "));
    }
    if let Some(r) = o.reply_to {
        b = b.reply_to(r);
    }
    for (k, v) in o.headers {
        let name = HeaderName::new_from_ascii(k).map_err(|e| e.to_string())?;
        b = b.raw_header(HeaderValue::new(name, v));
    }
    if let Some(from) = envelope_from {
        b = b.envelope(lettre::address::Envelope::new(Some(from), recipients).map_err(|e| e.to_string())?);
    }
    b.multipart(body).map_err(|e| e.to_string())
}

#[derive(Debug)]
pub struct SendError {
    pub permanent: bool,
    pub message: String,
}

impl SendError {
    fn permanent(m: impl Into<String>) -> Self {
        SendError { permanent: true, message: m.into() }
    }
    fn transient(m: impl Into<String>) -> Self {
        SendError { permanent: false, message: m.into() }
    }
}

/// Hands a message to an SMTP server, connecting only to the addresses its host was vetted to
/// ([`Server::addresses`]) and checking its certificate against the host's name.
pub async fn smtp_send(server: &Server, message: &Message) -> std::result::Result<(), SendError> {
    let smtp = |e: lettre::transport::smtp::Error| SendError { permanent: e.is_permanent(), message: format!("SMTP: {e}") };
    let send = async {
        // A refused address stays refused; a name that does not resolve now may later.
        let addrs = server.addresses().await.map_err(|e| SendError { permanent: matches!(e, Error::Invalid(_)), message: format!("SMTP: {e}") })?;
        let tls = match server.security {
            Security::None => None,
            Security::Tls | Security::StartTls => Some(TlsParameters::new(server.host.clone()).map_err(|e| SendError::permanent(format!("SMTP: {e}")))?),
        };
        let hello = ClientId::default();
        let wrapped = tls.clone().filter(|_| server.security == Security::Tls);
        let mut conn = AsyncSmtpConnection::connect_tokio1(&addrs[..], Some(SMTP_TIMEOUT), &hello, wrapped, None).await.map_err(smtp)?;
        let session = async {
            if let (Security::StartTls, Some(tls)) = (server.security, tls) {
                conn.starttls(tls, &hello).await?;
            }
            if let Some(user) = &server.username {
                conn.auth(DEFAULT_MECHANISMS, &Credentials::new(user.clone(), server.password.clone().unwrap_or_default())).await?;
            }
            conn.send(message.envelope(), &message.formatted()).await
        }
        .await;
        match session {
            // Accepted: QUIT ends the session, whatever the server answers to it.
            Ok(_) => {
                let _ = conn.quit().await;
                Ok(())
            }
            Err(e) => {
                conn.abort().await;
                Err(smtp(e))
            }
        }
    };
    tokio::time::timeout(SMTP_TIMEOUT * 2, send).await.unwrap_or_else(|_| Err(SendError::transient("the SMTP server did not answer in time")))
}

/// The From mailbox of an account.
pub fn from_mailbox(a: &Account) -> std::result::Result<Mailbox, String> {
    let address = a.address.parse().map_err(|_| format!("the account address {} is invalid", a.address))?;
    Ok(Mailbox::new(a.display_name.clone(), address))
}

/// HTML for display: scripts, event handlers, forms and dangerous URLs removed; a safe subset of
/// inline styles kept so mail still looks like mail.
pub fn safe_html(html: &str) -> String {
    static CLEANER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
        let mut b = ammonia::Builder::default();
        b.add_generic_attributes(["style", "align", "valign", "width", "height", "bgcolor", "border", "cellpadding", "cellspacing", "colspan", "rowspan"])
            .filter_style_properties(
                [
                    "color",
                    "background-color",
                    "font-family",
                    "font-size",
                    "font-style",
                    "font-weight",
                    "text-align",
                    "text-decoration",
                    "line-height",
                    "margin",
                    "margin-top",
                    "margin-bottom",
                    "margin-left",
                    "margin-right",
                    "padding",
                    "padding-top",
                    "padding-bottom",
                    "padding-left",
                    "padding-right",
                    "border",
                    "border-collapse",
                    "width",
                    "max-width",
                    "height",
                    "vertical-align",
                    "white-space",
                ]
                .into_iter()
                .collect(),
            )
            .link_rel(Some("noopener noreferrer nofollow"));
        b
    });
    CLEANER.clean(html).to_string()
}

fn ics_method(ics: &str) -> String {
    crate::ics::unfold(ics).iter().find_map(|l| l.strip_prefix("METHOD:").map(|m| m.trim().to_ascii_uppercase())).unwrap_or_else(|| "REQUEST".into())
}

// ───────────────────────────── the communication hook ─────────────────────────────

fn is_outgoing_email(doc: &Doc) -> bool {
    s(doc, "channel") == Some("Email") && s(doc, "direction") != Some("Received")
}

/// The headers another app or an agent may give through the record's create (comms-headers): the bulk and automatic ones
/// of `EXTRA_HEADERS`, and the three that thread and answer, which are moved into the fields that carry them (one path:
/// the same checks, one header on the message). Anything else is refused by name; the platform's own (From, To, Date,
/// Message-ID, DKIM-Signature, Return-Path) can never be given. Names compare in any case; a value is one line.
const GIVEN_HEADERS: [&str; 8] =
    ["list-unsubscribe", "list-unsubscribe-post", "list-id", "precedence", "auto-submitted", "reply-to", "in-reply-to", "references"];

/// A `List-Unsubscribe` value: one to four `<https://…>` or `<mailto:…>` entries. An https entry must pass what a link in
/// a Chat message passes (https, a host name, the default port, no name or password); resolving its host is the
/// recipient's affair, not a call this server makes inside a transaction. Whether it holds an https entry.
fn list_unsubscribe(value: &str) -> std::result::Result<bool, String> {
    let bad =
        || "List-Unsubscribe is one to four entries, each <https://…> or <mailto:…>, with a host name, the default port and no name or password".to_string();
    let (mut rest, mut entries, mut https) = (value.trim(), 0, false);
    while !rest.is_empty() {
        let inner = rest.strip_prefix('<').and_then(|r| r.split_once('>')).ok_or_else(bad)?;
        let (entry, after) = inner;
        let lower = entry.to_ascii_lowercase();
        if lower.starts_with("https://") {
            if !crate::preview::allowed(entry, false) {
                return Err(bad());
            }
            https = true;
        } else if let Some(to) = lower.strip_prefix("mailto:") {
            let address = to.split('?').next().unwrap_or_default();
            if address.parse::<lettre::Address>().is_err() {
                return Err(bad());
            }
        } else {
            return Err(bad());
        }
        entries += 1;
        rest = after.trim_start();
        if let Some(more) = rest.strip_prefix(',') {
            rest = more.trim_start();
            if rest.is_empty() {
                return Err(bad());
            }
        } else if !rest.is_empty() {
            return Err(bad());
        }
    }
    if entries == 0 || entries > 4 {
        return Err(bad());
    }
    Ok(https)
}

/// Checks the `headers` a caller other than the system gave and moves Reply-To, In-Reply-To and References into their
/// fields (a value given both ways must be the same).
fn given_headers(doc: &mut Doc) -> Result<()> {
    let shown = |v: &str| util::cut(&util::clean_line(v, 60), 60);
    let map = match doc.get("headers") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(Error::field("headers", "an object of header names and values")),
    };
    if map.len() > MAX_EXTRA_HEADERS {
        return Err(Error::field("headers", format!("at most {MAX_EXTRA_HEADERS} headers")));
    }
    let (mut kept, mut seen) = (serde_json::Map::new(), std::collections::HashSet::new());
    let (mut unsubscribe_https, mut post) = (false, false);
    for (name, value) in &map {
        let lower = name.to_ascii_lowercase();
        if !GIVEN_HEADERS.contains(&lower.as_str()) {
            return Err(Error::field(
                "headers",
                format!(
                    "'{}' may not be given: only List-Unsubscribe, List-Unsubscribe-Post, List-Id, Precedence, Auto-Submitted, Reply-To, In-Reply-To and References",
                    shown(name)
                ),
            ));
        }
        if !seen.insert(lower.clone()) {
            return Err(Error::field("headers", format!("{} is given twice", shown(name))));
        }
        let value = value.as_str().ok_or_else(|| Error::field("headers", format!("the value of {} is text", shown(name))))?;
        if value.trim().is_empty() || value.len() > MAX_HEADER_VALUE || value.chars().any(char::is_control) {
            return Err(Error::field("headers", format!("the value of {} is one line of at most {MAX_HEADER_VALUE} bytes", shown(name))));
        }
        let value = value.trim().to_string();
        // Kept under the name's usual spelling, whatever case it came in.
        let canon = match lower.as_str() {
            "list-unsubscribe" => "List-Unsubscribe",
            "list-unsubscribe-post" => "List-Unsubscribe-Post",
            "list-id" => "List-Id",
            "precedence" => "Precedence",
            "auto-submitted" => "Auto-Submitted",
            _ => "",
        };
        match lower.as_str() {
            "list-unsubscribe" => unsubscribe_https = list_unsubscribe(&value).map_err(|m| Error::field("headers", m))?,
            "list-unsubscribe-post" => {
                if value != "List-Unsubscribe=One-Click" {
                    return Err(Error::field("headers", "List-Unsubscribe-Post is List-Unsubscribe=One-Click"));
                }
                post = true;
                kept.insert(canon.to_string(), json!(value));
            }
            "reply-to" | "in-reply-to" | "references" => {
                let field = match lower.as_str() {
                    "reply-to" => "reply_to_address",
                    "in-reply-to" => "in_reply_to",
                    _ => "mail_references",
                };
                match s(doc, field) {
                    Some(have) if have.trim() != value => {
                        return Err(Error::field("headers", format!("{} is given here and in {field}, differently", shown(name))));
                    }
                    _ => {
                        doc.insert(field.into(), json!(value));
                    }
                }
            }
            _ => {
                kept.insert(canon.to_string(), json!(value));
            }
        }
        if lower == "list-unsubscribe" {
            kept.insert(canon.to_string(), json!(value));
        }
    }
    if post && !unsubscribe_https {
        return Err(Error::field("headers", "List-Unsubscribe-Post needs a List-Unsubscribe with an https:// entry"));
    }
    doc.insert("headers".into(), if kept.is_empty() { Value::Null } else { Value::Object(kept) });
    Ok(())
}

/// The fields a new outgoing mail answers and threads by, however it is made (Mail's screen, another app through the
/// record's create, `outbound::send`): checked and written in one form before threading reads them.
async fn checked_reply_fields(hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
    // Every caller's headers are checked, the system's included: another app's `call_tx` runs the create as the system, and
    // Comms' own send (`outbound::send`) is this same create. Only mail that is recorded, not sent (filed or arrived, the
    // same test as `validate`'s), keeps the headers it carried.
    let recorded = hc.ctx.is_system && s(doc, "channel") == Some("Email") && matches!(s(doc, "status"), Some("Received" | "Sent"));
    if !recorded {
        given_headers(doc)?;
    }
    let shown = |v: &str| util::cut(&util::clean_line(v, 80), 80);
    if let Some(v) = s(doc, "reply_to_address").map(str::to_string) {
        let one = v.parse::<Mailbox>().map_err(|_| Error::field("reply_to_address", format!("'{}' is not one address", shown(&v))))?;
        doc.insert("reply_to_address".into(), json!(one.to_string()));
    }
    if let Some(v) = s(doc, "in_reply_to").map(str::to_string) {
        let bare = crate::outbound::message_id(&v).map_err(|e| Error::field("in_reply_to", e.to_string()))?;
        doc.insert("in_reply_to".into(), json!(bare));
    }
    if let Some(v) = s(doc, "mail_references").map(str::to_string) {
        let ids =
            v.split_whitespace().map(crate::outbound::message_id).collect::<Result<Vec<_>>>().map_err(|e| Error::field("mail_references", e.to_string()))?;
        if ids.len() > 50 {
            return Err(Error::field("mail_references", "at most 50 message ids"));
        }
        doc.insert("mail_references".into(), if ids.is_empty() { Value::Null } else { json!(ids.join(" ")) });
    }
    if let Some(v) = s(doc, "envelope_sender").map(str::to_string) {
        let bare =
            v.trim().parse::<lettre::Address>().map_err(|_| Error::field("envelope_sender", "must be one plain address"))?.to_string().to_ascii_lowercase();
        if !crate::outbound::on_workspace_domain(hc.kernel, hc.tx, hc.ctx.tenant, &bare).await? {
            return Err(Error::field(
                "envelope_sender",
                "must be on a domain of the workspace (its mail domain while it is proven, or an outgoing email account's)",
            ));
        }
        doc.insert("envelope_sender".into(), json!(bare));
    }
    Ok(())
}

/// The company of the record a mail is sent from, to pick that company's account.
async fn reference_company(hc: &mut HookCtx<'_>, doc: &Doc) -> Option<Uuid> {
    let (e, r) = (s(doc, "reference_entity")?, id(doc, "reference_id")?);
    hc.ctx.schema.entity(e)?.field("company")?;
    let rec = hc.kernel.get_tx(&util::sys(hc.ctx), hc.tx, e, r, false).await.ok()?;
    id(&rec, "company")
}

pub struct CommunicationHook;

#[async_trait]
impl DocHook for CommunicationHook {
    /// `mark_seen`: a mail the caller may read (their own, or through the record it is on), seen or not.
    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, params: &Value) -> Result<Option<Value>> {
        match name {
            "mark_seen" => {
                let body = util::obj(json!({"seen": params.get("seen").and_then(Value::as_bool).unwrap_or(true)}));
                Ok(Some(mark_seen(hc.kernel, hc.tx, hc.ctx, util::uuid_param(params, "communication")?, body).await?))
            }
            _ => Ok(None),
        }
    }

    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        // Attachments from users: files they may read, listed with their names and sizes.
        if !hc.ctx.is_system && doc.get("attachments").is_some_and(|v| !v.is_null()) {
            let stored: Option<Value> = match id(doc, "id").filter(|_| doc.contains_key("created_at")) {
                Some(c) => sqlx::query_scalar("select attachments from e_communication where tenant_id = $1 and id = $2")
                    .bind(hc.ctx.tenant)
                    .bind(c)
                    .fetch_optional(&mut **hc.tx)
                    .await?
                    .flatten(),
                None => None,
            };
            if stored.as_ref() != doc.get("attachments") {
                let list = util::check_files(hc.kernel, hc.tx, hc.ctx, doc.get("attachments")).await?;
                doc.insert("attachments".into(), list);
            }
        }
        if doc.contains_key("created_at") {
            return Ok(());
        }
        let set = |doc: &mut Doc, k: &str, v: Value| {
            doc.insert(k.to_string(), v);
        };
        if s(doc, "communication_date").is_none() {
            set(doc, "communication_date", json!(util::ts(util::now())));
        }
        // A copy of mail sent from elsewhere (filed from a hosted mailbox): a record, never sent again.
        if hc.ctx.is_system && s(doc, "channel") == Some("Email") && s(doc, "status") == Some("Sent") {
            return Ok(());
        }
        if s(doc, "channel") == Some("Email") && s(doc, "direction") == Some("Received") {
            if s(doc, "status").is_none() {
                set(doc, "status", json!("Received"));
            }
            return Ok(());
        }
        if !is_outgoing_email(doc) {
            return Ok(());
        }
        checked_reply_fields(hc, doc).await?;
        // Threading by the message ids an app gives (it answers mail it received, or one of its own): the
        // thread and the record are the message's they name, when Mail has it.
        if id(doc, "reply_to").is_none()
            && let Some(irt) = s(doc, "in_reply_to").map(str::to_string)
        {
            let mut refs: Vec<String> = s(doc, "mail_references").unwrap_or_default().split_whitespace().map(str::to_string).collect();
            let mut wanted = vec![irt.clone()];
            wanted.extend(refs.iter().rev().cloned());
            let parent: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
                "select thread_key, reference_entity, reference_id from e_communication where tenant_id = $1 and message_id = any($2) \
                 order by communication_date desc limit 1",
            )
            .bind(hc.ctx.tenant)
            .bind(&wanted)
            .fetch_optional(&mut **hc.tx)
            .await?;
            if !refs.contains(&irt) {
                refs.push(irt.clone());
            }
            let keep = refs.len().saturating_sub(20);
            set(doc, "mail_references", json!(refs[keep..].join(" ")));
            if s(doc, "thread_key").is_none() {
                set(doc, "thread_key", json!(parent.as_ref().and_then(|p| p.0.clone()).unwrap_or(irt)));
            }
            if let Some((_, Some(e), Some(r))) = parent
                && s(doc, "reference_entity").is_none()
            {
                set(doc, "reference_entity", json!(e));
                set(doc, "reference_id", json!(r));
            }
        }
        // Threading: answer the message `reply_to` points at.
        if let Some(parent) = id(doc, "reply_to")
            && let Ok(p) = hc.kernel.get_tx(&util::sys(hc.ctx), hc.tx, "Communication", parent, false).await
        {
            if let Some(mid) = s(&p, "message_id") {
                let mut refs: Vec<String> = s(&p, "mail_references").unwrap_or_default().split_whitespace().map(str::to_string).collect();
                refs.push(mid.to_string());
                let keep = refs.len().saturating_sub(20);
                set(doc, "in_reply_to", json!(mid));
                set(doc, "mail_references", json!(refs[keep..].join(" ")));
                set(doc, "thread_key", json!(s(&p, "thread_key").unwrap_or(mid)));
            }
            if s(doc, "reference_entity").is_none() {
                set(doc, "reference_entity", p.get("reference_entity").cloned().unwrap_or(Value::Null));
                set(doc, "reference_id", p.get("reference_id").cloned().unwrap_or(Value::Null));
            }
            if s(doc, "subject").is_none() {
                let subject = s(&p, "subject").unwrap_or_default();
                let re = if subject.to_lowercase().starts_with("re:") { subject.to_string() } else { format!("Re: {subject}") };
                set(doc, "subject", json!(util::cut(&re, 990)));
            }
        }
        let account_id = match id(doc, "email_account") {
            Some(a) => Some(a),
            None => {
                let company = reference_company(hc, doc).await;
                account::default_outgoing(hc.tx, hc.ctx.tenant, company).await?
            }
        };
        set(doc, "email_account", json!(account_id.map(|a| a.to_string())));
        let account = match account_id {
            Some(a) => account::load(hc.kernel, hc.tx, hc.ctx.tenant, a).await?,
            None => None,
        };
        let domain = account.as_ref().map(|a| a.domain().to_string()).unwrap_or_else(|| "ferrum.local".into());
        if !(hc.ctx.is_system && s(doc, "message_id").is_some()) {
            set(doc, "message_id", json!(format!("{}@{domain}", Uuid::now_v7().simple())));
        }
        if s(doc, "thread_key").is_none() {
            let mid = doc.get("message_id").cloned().unwrap_or(Value::Null);
            set(doc, "thread_key", mid);
        }
        set(doc, "sender", json!(account.as_ref().map(|a| a.address.clone())));
        set(doc, "sender_name", json!(account.as_ref().and_then(|a| a.display_name.clone())));
        // The stored content is what recipients get: the account's signature is part of it.
        if let Some(sig) = account.as_ref().and_then(|a| a.signature.clone())
            && !hc.ctx.is_system
        {
            let content = s(doc, "content")
                .map(str::to_string)
                .unwrap_or_else(|| s(doc, "text_content").map(mail_parser::decoders::html::text_to_html).unwrap_or_default());
            set(doc, "content", json!(format!("{content}<br><br>{sig}")));
        }
        for (k, v) in [("status", json!("Queued")), ("attempts", json!(0)), ("next_attempt_at", Value::Null), ("error", Value::Null), ("sent_at", Value::Null)]
        {
            set(doc, k, v);
        }
        for f in ["recipients", "cc", "bcc"] {
            if let Ok(list) = mailboxes(s(doc, f)) {
                set(doc, f, if list.is_empty() { Value::Null } else { json!(join(&list)) });
            }
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut errors = Vec::new();
        // What a message arrived or was filed with is recorded as it was; only what goes out is checked.
        let recorded = hc.ctx.is_system && s(doc, "channel") == Some("Email") && matches!(s(doc, "status"), Some("Received" | "Sent"));
        if !recorded && let Err(m) = extra_headers(doc.get("headers")) {
            errors.push(FieldError::new("headers", m));
        }
        let outgoing = is_outgoing_email(doc);
        if outgoing {
            let mut count = 0;
            for f in ["recipients", "cc", "bcc"] {
                match mailboxes(s(doc, f)) {
                    Ok(l) => count += l.len(),
                    Err(m) => errors.push(FieldError::new(f, m)),
                }
            }
            if count == 0 && errors.is_empty() {
                errors.push(FieldError::new("recipients", "add at least one recipient"));
            }
            if count > MAX_RECIPIENTS {
                errors.push(FieldError::new("recipients", format!("at most {MAX_RECIPIENTS} recipients per message")));
            }
            if s(doc, "content").is_none() && s(doc, "text_content").is_none() && util::attachment_ids(doc.get("attachments")).is_empty() {
                errors.push(FieldError::new("content", "write a message"));
            }
        }
        match (s(doc, "reference_entity"), s(doc, "reference_id")) {
            (None, None) => {}
            (Some(e), Some(r)) => {
                if hc.ctx.schema.entity(e).is_none() {
                    errors.push(FieldError::new("reference_entity", format!("{e} is not an installed entity")));
                } else if r.parse::<Uuid>().is_err() {
                    errors.push(FieldError::new("reference_id", "must be a record id"));
                }
            }
            _ => errors.push(FieldError::new("reference_id", "set both the entity and the record, or neither")),
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        if !hc.ctx.is_system && !doc.contains_key("created_at") {
            check_user_input(hc, doc, None).await?;
        }
        Ok(())
    }

    /// What a mail answers is given when it is made: it does not change after (only the system, filing, writes it then).
    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if let Some(old) = old
            && !hc.ctx.is_system
            && let Some(f) = ["in_reply_to", "mail_references", "reply_to_address", "headers"].into_iter().find(|f| old.get(*f) != doc.get(*f))
        {
            return Err(Error::field(f, "is set when the mail is made and does not change"));
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        if let Some(old) = old
            && !hc.ctx.is_system
        {
            if old.get("channel") != doc.get("channel") || old.get("direction") != doc.get("direction") {
                return Err(Error::invalid("the channel and direction of a communication cannot change"));
            }
            if s(old, "channel") == Some("Email") && !matches!(s(old, "status"), None | Some("Queued") | Some("Failed")) {
                for f in SENT_FIELDS {
                    if old.get(*f) != doc.get(*f) {
                        return Err(Error::invalid(format!(
                            "this email was already {}; only Seen and the linked record can change",
                            s(old, "status").unwrap_or("sent").to_lowercase()
                        )));
                    }
                }
            }
            check_user_input(hc, doc, Some(old)).await?;
        }
        // Uploads attached to nothing yet join the record the mail is about (or the mail itself),
        // so they list with it and follow its access rules.
        let owner = match (s(doc, "reference_entity"), id(doc, "reference_id")) {
            (Some(e), Some(r)) => (e.to_string(), r),
            _ => ("Communication".to_string(), util::doc_id(doc)?),
        };
        util::attach_files(hc.tx, hc.ctx.tenant, doc.get("attachments"), &owner.0, owner.1).await
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if matches!(name, "report_spam" | "not_spam") {
            // The gate holds the caller to the right to write this message; the flag is the engine's to set.
            let comm = util::doc_id(doc)?;
            if s(doc, "direction") != Some("Received") {
                return Err(Error::invalid("only received mail is reported as spam or not"));
            }
            let spam = name == "report_spam";
            hc.kernel.set_values_tx(&util::sys(hc.ctx), hc.tx, "Communication", comm, util::obj(json!({"spam": spam}))).await?;
            return Ok(Some(if spam {
                json!({"id": comm, "spam": true, "sender": s(doc, "sender")})
            } else {
                json!({"id": comm, "spam": false, "note": "Apps that take mail for this address were not given this message. Forward it or file it by hand."})
            }));
        }
        if name != "retry" {
            return Ok(None);
        }
        // A withheld one is asked again when it goes: it is sent only to whom it may go to by then.
        if !matches!(s(doc, "status"), Some("Failed") | Some("Withheld")) {
            return Err(Error::invalid("only failed or withheld emails can be retried"));
        }
        let comm = util::doc_id(doc)?;
        let mut values = Doc::new();
        for (k, v) in [("status", json!("Queued")), ("attempts", json!(0)), ("next_attempt_at", Value::Null), ("error", Value::Null)] {
            values.insert(k.into(), v);
        }
        // As the route did: the caller's right to retry was checked by the gate, and the status fields are the engine's.
        hc.kernel.set_values_tx(&util::elevated(hc.ctx), hc.tx, "Communication", comm, values.clone()).await?;
        let mut queued = doc.clone();
        queued.extend(values);
        let payload =
            json!({"entity": "Communication", "id": comm, "event": "updated", "actor": (!hc.ctx.user.is_nil()).then_some(hc.ctx.user), "doc": queued});
        ferrum_kernel::outbox::enqueue(hc.tx, hc.ctx.tenant, "Communication.updated", Some("Communication"), Some(comm), payload).await?;
        Ok(Some(json!({"status": "Queued"})))
    }
}

/// What a user (not the engine) may write: on records they can read, replying to what they can
/// see, from accounts of their companies, with attachments they uploaded. On updates only the
/// changed parts are checked.
async fn check_user_input(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
    let changed = |f: &str| old.is_none_or(|o| o.get(f) != doc.get(f));
    if old.is_none() && s(doc, "channel") == Some("Email") && s(doc, "direction") == Some("Received") {
        return Err(Error::Forbidden("received mail is recorded by the mail importer".into()));
    }
    if changed("reference_entity") || changed("reference_id") {
        if old.is_some_and(|o| s(o, "channel") == Some("Email") && !matches!(s(o, "status"), None | Some("Queued") | Some("Failed")))
            && hc.ctx.perms.access("Communication", Action::Write) != Access::All
        {
            return Err(Error::Forbidden("only communication managers can move a received or sent email to another record".into()));
        }
        if let (Some(e), Some(r)) = (s(doc, "reference_entity"), id(doc, "reference_id"))
            && hc.kernel.get_tx(hc.ctx, hc.tx, e, r, false).await.is_err()
        {
            return Err(Error::field("reference_id", "the record does not exist or you cannot access it"));
        }
    }
    if changed("reply_to")
        && let Some(parent) = id(doc, "reply_to")
        && !visible(hc.kernel, hc.ctx, hc.tx, parent).await?
    {
        return Err(Error::field("reply_to", "that message does not exist or you cannot see it"));
    }
    if is_outgoing_email(doc)
        && changed("email_account")
        && let Some(a) = id(doc, "email_account")
    {
        let acc = account::load(hc.kernel, hc.tx, hc.ctx.tenant, a).await?.ok_or_else(|| Error::field("email_account", "does not exist"))?;
        if !acc.enable_outgoing {
            return Err(Error::field("email_account", format!("{} does not send mail", acc.name)));
        }
        let allowed = hc.ctx.is_admin || acc.company.is_none_or(|c| hc.ctx.scopes.get("Company").is_none_or(|ids| ids.contains(&c)));
        if !allowed {
            return Err(Error::field("email_account", "this account belongs to a company you cannot use"));
        }
    }
    Ok(())
}

/// Whether the caller may see a communication: managers see all; others what they created or
/// what is linked to a record they can read.
pub async fn visible(k: &Kernel, ctx: &Ctx, tx: &mut Tx, comm: Uuid) -> Result<bool> {
    let row: Option<(Option<Uuid>, Option<String>, Option<String>)> =
        sqlx::query_as("select created_by, reference_entity, reference_id from e_communication where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(comm)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((created_by, entity, record)) = row else { return Ok(false) };
    if ctx.is_system || ctx.perms.access("Communication", Action::Read) == Access::All || (created_by == Some(ctx.user) && !ctx.user.is_nil()) {
        return Ok(true);
    }
    match (entity, record.and_then(|r| r.parse::<Uuid>().ok())) {
        (Some(e), Some(r)) if ctx.schema.entity(&e).is_some() => Ok(k.get_tx(ctx, tx, &e, r, false).await.is_ok()),
        _ => Ok(false),
    }
}

// ───────────────────────────── delivery ─────────────────────────────

/// Sends queued communications as their creation (or retry) events arrive.
pub struct MailSink;

#[async_trait]
impl EventSink for MailSink {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic == ferrum_kernel::lifecycle::DEPROVISIONED_TOPIC {
            // Someone gone keeps no mailbox: it locks at the next round of maintenance, whichever replica runs it.
            if matches!(k.registry.schema(ev.tenant_id).await, Ok(s) if s.packages.iter().any(|p| p == "comms")) {
                let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
                crate::hosted::soon(&mut tx, ev.tenant_id).await?;
                tx.commit().await?;
            }
            return Ok(());
        }
        if ev.entity.as_deref() != Some("Communication") || !(ev.topic.ends_with(".created") || ev.topic.ends_with(".updated")) {
            return Ok(());
        }
        let Some(comm) = ev.record_id else { return Ok(()) };
        // Large documents travel without their body; the claim checks the row anyway.
        let (queued, account) = match ev.payload.get("doc") {
            Some(d) => (d["channel"] == json!("Email") && d["status"] == json!("Queued"), d["email_account"].as_str().and_then(|a| a.parse().ok())),
            None => (true, None),
        };
        // A worker handles its leased batch in order: while an account's server is failing, new
        // mail waits for maintenance instead of making every later event (any tenant's webhooks,
        // automations, live updates) wait out an SMTP timeout per queued message.
        if queued && !server_failing(k, ev.tenant_id, account).await? {
            deliver(k, ev.tenant_id, comm).await?;
        }
        Ok(())
    }
}

/// Whether mail of this account (or of the server's mailer) is waiting for a retry after a
/// transient failure.
async fn server_failing(k: &Kernel, tenant: Uuid, account: Option<Uuid>) -> Result<bool> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let failing: bool = sqlx::query_scalar(
        "select exists (select 1 from e_communication where tenant_id = $1 and email_account is not distinct from $2 \
         and status = 'Queued' and attempts > 0 and next_attempt_at > now())",
    )
    .bind(tenant)
    .bind(account)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(failing)
}

fn backoff_secs(attempts: i64) -> i64 {
    // 1, 4, 16, 64 minutes..., at most 6 hours.
    (60i64 << (2 * (attempts - 1).clamp(0, 6))).min(6 * 3600)
}

/// Claims and sends one queued communication; returns its new status, or `None` when it was not
/// due (already sent, claimed elsewhere or waiting for a retry).
pub async fn deliver(k: &Kernel, tenant: Uuid, comm: Uuid) -> Result<Option<String>> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let row: Option<Value> = sqlx::query_scalar(
        "update e_communication c set status = 'Sending', attempts = coalesce(c.attempts, 0) + 1, version = c.version + 1, updated_at = now() \
         where c.tenant_id = $1 and c.id = $2 and c.status = 'Queued' and c.channel = 'Email' and c.direction = 'Sent' \
         and coalesce(c.next_attempt_at, '-infinity') <= now() returning to_jsonb(c)",
    )
    .bind(tenant)
    .bind(comm)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(mut doc) = row.map(util::obj) else { return Ok(None) };
    // Asked as it goes (FEO-015): marketing to no one who withdrew their consent to it, nothing to
    // anyone whose processing is restricted. They are left out; with no one left, it is withheld.
    let purpose = if s(&doc, "purpose") == Some("Marketing") { Purpose::Marketing } else { Purpose::Transactional };
    let mut withheld: Vec<String> = Vec::new();
    {
        let mut tx = k.db.tenant_tx(tenant).await?;
        for field in ["recipients", "cc", "bcc"] {
            let Ok(list) = mailboxes(s(&doc, field)) else { continue };
            let mut kept = Vec::new();
            for m in list {
                let address = m.email.to_string();
                if k.may_contact_for(&mut tx, tenant, &address, purpose).await? {
                    kept.push(m.to_string());
                } else {
                    withheld.push(address);
                }
            }
            doc.insert(field.into(), if kept.is_empty() { Value::Null } else { json!(kept.join(", ")) });
        }
        tx.commit().await?;
    }
    if !withheld.is_empty() && ["recipients", "cc", "bcc"].iter().all(|f| s(&doc, f).is_none()) {
        return withhold(k, tenant, &doc, &withheld).await.map(Some);
    }
    let mut tx = k.db.tenant_tx(tenant).await?;
    let settings = util::settings(&mut tx, tenant).await?;
    let account = match id(&doc, "email_account") {
        Some(a) => account::load(k, &mut tx, tenant, a).await?,
        None => None,
    };
    tx.commit().await?;
    let mut delivered: Vec<String> =
        doc.get("delivered_to").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    // Storage that cannot be read now is a transient failure like an unreachable server.
    let outcome = match util::load_files(k, tenant, doc.get("attachments")).await {
        Ok(files) => send_doc(k, tenant, &doc, account.as_ref(), files, &mut delivered).await,
        Err(e) => Err(SendError::transient(format!("attachments: {e}"))),
    };
    record(k, tenant, &doc, &settings, outcome, delivered).await.map(Some)
}

async fn send_doc(
    k: &Kernel,
    tenant: Uuid,
    doc: &Doc,
    account: Option<&Account>,
    files: Vec<File>,
    delivered: &mut Vec<String>,
) -> std::result::Result<(), SendError> {
    let list = |f: &str| mailboxes(s(doc, f)).map_err(SendError::permanent);
    let (to, cc, bcc) = (list("recipients")?, list("cc")?, list("bcc")?);
    let subject = s(doc, "subject").unwrap_or_default().to_string();
    let html =
        s(doc, "content").map(str::to_string).unwrap_or_else(|| s(doc, "text_content").map(mail_parser::decoders::html::text_to_html).unwrap_or_default());
    let text = s(doc, "text_content").map(str::to_string).unwrap_or_else(|| mail_parser::decoders::html::html_to_text(&html));
    let ics = s(doc, "ics").map(|i| (ics_method(i), i.to_string()));
    let headers = extra_headers(doc.get("headers")).map_err(SendError::permanent)?;
    let reply_to = match s(doc, "reply_to_address") {
        Some(a) => Some(a.parse::<Mailbox>().map_err(|_| SendError::permanent(format!("the Reply-To '{a}' is not a valid address")))?),
        None => None,
    };
    let envelope_from = match s(doc, "envelope_sender") {
        Some(a) => Some(a.parse::<lettre::Address>().map_err(|_| SendError::permanent(format!("the envelope sender '{a}' is not a valid address")))?),
        None => None,
    };
    match account {
        Some(acc) => {
            if let Some(why) = why_not_send(acc) {
                return Err(SendError::permanent(why));
            }
            // A mailbox by sign-in sends through its owner's connection (src/remote_mail.rs), the same message.
            let server = match acc.connection {
                Some(_) => None,
                None => Some(acc.smtp.as_ref().ok_or_else(|| SendError::permanent(format!("the email account {} has no SMTP host", acc.name)))?),
            };
            let from = from_mailbox(acc).map_err(SendError::permanent)?;
            // Importance and a read receipt are the message's own choices, set here and not through `headers`: the
            // allow-list of extra headers does not change. The receipt always goes to the sender's own address.
            let mut headers = headers;
            match s(doc, "importance") {
                Some("High") => headers.extend([("Importance".to_string(), "high".to_string()), ("X-Priority".to_string(), "1".to_string())]),
                Some("Low") => headers.extend([("Importance".to_string(), "low".to_string()), ("X-Priority".to_string(), "5".to_string())]),
                _ => {}
            }
            if util::b(doc, "request_receipt") {
                headers.push(("Disposition-Notification-To".to_string(), format!("<{}>", from.email)));
            }
            let message = build(Outgoing {
                from,
                to,
                cc,
                bcc,
                subject,
                html,
                text,
                message_id: s(doc, "message_id").map(str::to_string).unwrap_or_else(|| format!("{}@{}", Uuid::now_v7().simple(), acc.domain())),
                in_reply_to: s(doc, "in_reply_to").map(str::to_string),
                references: s(doc, "mail_references").unwrap_or_default().split_whitespace().map(str::to_string).collect(),
                attachments: files,
                ics,
                headers,
                reply_to,
                envelope_from,
            })
            .map_err(SendError::permanent)?;
            match server {
                Some(server) => smtp_send(server, &message).await,
                None => crate::remote_mail::send(k, tenant, acc, &message.formatted(), s(doc, "id").unwrap_or_default())
                    .await
                    .map_err(|(again, m)| if again { SendError::transient(m) } else { SendError::permanent(m) }),
            }
        }
        // No account: the server's own mailer, one simple HTML mail per recipient (it cannot carry
        // threading headers, attachments or invitations).
        None => {
            // The server's own mailer takes a subject and an HTML body and nothing else: the extra
            // headers, a Reply-To and an envelope sender cannot go with the mail. Said in the log, never dropped silently.
            if !headers.is_empty() || reply_to.is_some() || envelope_from.is_some() {
                tracing::warn!(
                    communication = s(doc, "id").unwrap_or_default(),
                    "no email account: the server's mailer cannot carry extra headers, a Reply-To or an envelope sender, so they are not sent ({} header(s))",
                    headers.len()
                );
            }
            let mailer = k.mailer.as_ref().ok_or_else(|| SendError::permanent("no outgoing email account is set up and the server has no mailer"))?;
            for m in to.iter().chain(&cc).chain(&bcc) {
                let address = m.email.to_string();
                if delivered.contains(&address) {
                    continue;
                }
                mailer.send(&address, &subject, &html).await.map_err(|e| SendError::transient(e.to_string()))?;
                delivered.push(address);
            }
            Ok(())
        }
    }
}

/// Why an account cannot send mail now, in the words a failed send gives: it does not send, it has no SMTP host, or its
/// own address is invalid. None when it can. One place for `deliver` and for the account's `sender` operation.
pub(crate) fn why_not_send(acc: &Account) -> Option<String> {
    if !acc.enable_outgoing {
        return Some(format!("the email account {} does not send mail", acc.name));
    }
    // A mailbox by sign-in sends through its owner's connection: it has no SMTP host of its own.
    if acc.smtp.is_none() && acc.connection.is_none() {
        return Some(format!("the email account {} has no SMTP host", acc.name));
    }
    from_mailbox(acc).err()
}

/// One `comms.mail_settled` event for each final state an outgoing mail reaches (`Sent`, `Failed`, `Withheld`), however
/// often the send job runs: the state is written to `comms_mail_settled` first, and only the first writer tells. The
/// payload names the mail and what became of it; no address, no subject.
async fn settled(tx: &mut Tx, tenant: Uuid, comm: Uuid, status: &str) -> Result<()> {
    let first = sqlx::query("insert into comms_mail_settled (tenant_id, communication, status) values ($1, $2, $3) on conflict do nothing")
        .bind(tenant)
        .bind(comm)
        .bind(status)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    if first == 0 {
        return Ok(());
    }
    let (message_id, error, entity, record): (Option<String>, Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("select message_id, error, reference_entity, reference_id from e_communication where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(comm)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or_default();
    let payload = json!({
        "communication": comm,
        "status": status,
        "message_id": message_id,
        "error": error.map(|e| util::cut(&e, 500)),
        "reference_entity": entity,
        "reference_id": record,
    });
    ferrum_kernel::outbox::enqueue(tx, tenant, "comms.mail_settled", Some("Communication"), Some(comm), payload).await?;
    Ok(())
}

/// A communication none of whose recipients may be contacted for it: withheld, saying who and why.
async fn withhold(k: &Kernel, tenant: Uuid, doc: &Doc, who: &[String]) -> Result<String> {
    let comm = util::doc_id(doc)?;
    let why = format!("not sent: {} may not be contacted for it (consent to marketing withdrawn, or processing restricted)", who.join(", "));
    let mut tx = k.db.tenant_tx(tenant).await?;
    let changed = sqlx::query(
        "update e_communication set status = 'Withheld', error = $3, next_attempt_at = null, version = version + 1, updated_at = now() \
         where tenant_id = $1 and id = $2 and status = 'Sending'",
    )
    .bind(tenant)
    .bind(comm)
    .bind(&why)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed > 0 {
        settled(&mut tx, tenant, comm, "Withheld").await?;
    }
    tx.commit().await?;
    Ok("Withheld".into())
}

async fn record(
    k: &Kernel,
    tenant: Uuid,
    doc: &Doc,
    settings: &util::Settings,
    outcome: std::result::Result<(), SendError>,
    delivered: Vec<String>,
) -> Result<String> {
    let comm = util::doc_id(doc)?;
    let attempts = int(doc, "attempts");
    let creator = id(doc, "created_by");
    let delivered = (!delivered.is_empty()).then(|| json!(delivered));
    let mut tx = k.db.tenant_tx(tenant).await?;
    let (status, error, retry_in): (&str, Option<String>, Option<i64>) = match outcome {
        Ok(()) => ("Sent", None, None),
        Err(e) if e.permanent || attempts >= settings.max_attempts => ("Failed", Some(e.message), None),
        Err(e) => ("Queued", Some(e.message), Some(backoff_secs(attempts))),
    };
    let changed = sqlx::query(
        "update e_communication set status = $3, error = $4, delivered_to = $5, \
         next_attempt_at = case when $6::bigint is null then null else now() + make_interval(secs => $6::bigint) end, \
         sent_at = case when $3 = 'Sent' then now() else sent_at end, version = version + 1, updated_at = now() \
         where tenant_id = $1 and id = $2 and status = 'Sending'",
    )
    .bind(tenant)
    .bind(comm)
    .bind(status)
    .bind(&error)
    .bind(&delivered)
    .bind(retry_in)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    // Sent or given up settles it (once); a retry that will run again does not.
    if changed > 0 && matches!(status, "Sent" | "Failed") {
        settled(&mut tx, tenant, comm, status).await?;
    }
    if let Some(user) = creator {
        if status == "Failed" {
            let title = format!("Email not delivered: {}", s(doc, "subject").unwrap_or("(no subject)"));
            notify::send_kind(
                &mut tx,
                tenant,
                user,
                "comms.undelivered",
                "inapp",
                &util::cut(&title, 200),
                error.as_deref(),
                Some("Communication"),
                Some(comm),
            )
            .await?;
        }
        notify::push(&mut tx, tenant, user, "mail", json!({"communication": comm, "status": status})).await?;
    }
    tx.commit().await?;
    if let Some(e) = &error {
        tracing::warn!(%tenant, communication = %comm, attempts, status, "email delivery failed: {e}");
    }
    Ok(status.to_string())
}

/// Why mail stuck in Sending is not sent again on its own.
const INTERRUPTED: &str = "interrupted while sending: it may have been delivered, so it is not sent again on its own; \
                           send it again (Retry Sending) if it did not arrive";

/// Retries due mail (within `budget`), and fails mail stuck in Sending (a worker died mid-send): the server may have
/// taken it, so it is not sent again; its author is told, as of mail that failed.
pub async fn retry_due(k: &Kernel, tenant: Uuid, budget: Duration) -> Result<usize> {
    let started = std::time::Instant::now();
    let mut tx = k.db.tenant_tx(tenant).await?;
    let stuck: Vec<(Uuid, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "update e_communication set status = 'Failed', next_attempt_at = null, version = version + 1, updated_at = now(), error = $2 \
         where tenant_id = $1 and status = 'Sending' and updated_at < now() - interval '10 minutes' returning id, created_by, subject",
    )
    .bind(tenant)
    .bind(INTERRUPTED)
    .fetch_all(&mut *tx)
    .await?;
    for (comm, creator, subject) in stuck {
        settled(&mut tx, tenant, comm, "Failed").await?;
        let Some(user) = creator else { continue };
        let title = format!("Email not delivered: {}", subject.as_deref().unwrap_or("(no subject)"));
        notify::send_kind(&mut tx, tenant, user, "comms.undelivered", "inapp", &util::cut(&title, 200), Some(INTERRUPTED), Some("Communication"), Some(comm))
            .await?;
        notify::push(&mut tx, tenant, user, "mail", json!({"communication": comm, "status": "Failed"})).await?;
    }
    // Rows without a retry time were missed by the event sink (it runs right after commit).
    let due: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_communication where tenant_id = $1 and status = 'Queued' and channel = 'Email' and direction = 'Sent' \
         and coalesce(next_attempt_at, created_at + interval '2 minutes') <= now() order by coalesce(next_attempt_at, created_at) limit 25",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut n = 0;
    for comm in due {
        if started.elapsed() > budget {
            break;
        }
        if deliver(k, tenant, comm).await?.is_some() {
            n += 1;
        }
    }
    Ok(n)
}

// ───────────────────────────── endpoints ─────────────────────────────

/// `GET /accounts`: outgoing accounts the caller may send from.
pub async fn accounts(k: &Kernel, ctx: &Ctx) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let rows: Vec<(Uuid, String, String, Option<String>, Option<Uuid>, bool)> = sqlx::query_as(
        "select id, account_name, email_address, display_name, company, default_outgoing from e_email_account \
         where tenant_id = $1 and enable_outgoing order by account_name",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let companies = ctx.scopes.get("Company");
    let list: Vec<Value> = rows
        .into_iter()
        .filter(|r| ctx.is_admin || r.4.is_none_or(|c| companies.is_none_or(|ids| ids.contains(&c))))
        .map(|(id, name, address, display, company, default)| {
            json!({"id": id, "account_name": name, "email_address": address, "display_name": display, "company": company, "default_outgoing": default})
        })
        .collect();
    Ok(json!({"accounts": list}))
}

async fn template_doc(k: &Kernel, ctx: &Ctx, key: &str) -> Result<Doc> {
    ctx.require("EmailTemplate", Action::Read)?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let found: Option<Value> =
        sqlx::query_scalar("select to_jsonb(t) from e_email_template t where t.tenant_id = $1 and (t.id::text = $2 or t.template_name = $2)")
            .bind(ctx.tenant)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    let t = found.map(util::obj).ok_or_else(|| Error::NotFound(format!("email template {key}")))?;
    if util::b(&t, "disabled") {
        return Err(Error::invalid(format!("the email template {key} is disabled")));
    }
    Ok(t)
}

/// The record a mail is about, as the caller may read it, plus the template context.
async fn template_context(k: &Kernel, ctx: &Ctx, body: &Map<String, Value>) -> Result<Value> {
    let record = match (body.get("reference_entity").and_then(Value::as_str), body.get("reference_id").and_then(Value::as_str)) {
        (Some(e), Some(r)) => {
            let r: Uuid = r.parse().map_err(|_| Error::field("reference_id", "must be a record id"))?;
            Value::Object(k.get(ctx, e, r, true).await?)
        }
        _ => json!({}),
    };
    Ok(json!({"doc": record, "user": {"full_name": ctx.full_name, "email": ctx.email}, "entity": body.get("reference_entity")}))
}

/// `POST /templates/preview`: renders a saved template (`template`: id or name) or the given
/// `subject`/`body` against a record the caller can read.
pub async fn preview(k: &Kernel, ctx: &Ctx, body: Map<String, Value>) -> Result<Value> {
    let (subject, html) = match body.get("template").and_then(Value::as_str) {
        Some(key) => {
            let t = template_doc(k, ctx, key).await?;
            (s(&t, "subject").unwrap_or_default().to_string(), s(&t, "body").unwrap_or_default().to_string())
        }
        None => (
            body.get("subject").and_then(Value::as_str).unwrap_or_default().to_string(),
            body.get("body").and_then(Value::as_str).unwrap_or_default().to_string(),
        ),
    };
    let c = template_context(k, ctx, &body).await?;
    Ok(json!({"subject": template::render_subject(&subject, &c)?, "html": template::render_html(&html, &c)?}))
}

/// `POST /send`: logs a communication on a record the caller can read; outgoing email is queued
/// and sent right after the request. `template` fills a missing subject/content.
pub async fn send(k: &Kernel, ctx: &Ctx, req: &SiteRequest, body: Map<String, Value>) -> Result<Value> {
    ctx.require("Communication", Action::Create)?;
    let mut subject = body.get("subject").and_then(Value::as_str).map(str::to_string).filter(|v| !v.trim().is_empty());
    let mut content = body.get("content").and_then(Value::as_str).map(str::to_string).filter(|v| !v.trim().is_empty());
    let c = template_context(k, ctx, &body).await?;
    if let Some(key) = body.get("template").and_then(Value::as_str) {
        let t = template_doc(k, ctx, key).await?;
        if subject.is_none() {
            subject = Some(template::render_subject(s(&t, "subject").unwrap_or_default(), &c)?);
        }
        if content.is_none() {
            content = Some(template::render_html(s(&t, "body").unwrap_or_default(), &c)?);
        }
    }
    let mut doc = Doc::new();
    doc.insert("channel".into(), body.get("channel").cloned().unwrap_or(json!("Email")));
    doc.insert("direction".into(), body.get("direction").cloned().unwrap_or(json!("Sent")));
    doc.insert("subject".into(), json!(subject));
    doc.insert("content".into(), json!(content));
    for (k, v) in [("recipients", "to"), ("cc", "cc"), ("bcc", "bcc")] {
        doc.insert(k.into(), json!(recipients_value(body.get(v).or(body.get(k)))));
    }
    for f in
        ["text_content", "email_account", "reference_entity", "reference_id", "reply_to", "attachments", "communication_date", "importance", "request_receipt"]
    {
        if let Some(v) = body.get(f) {
            doc.insert(f.into(), v.clone());
        }
    }
    // The communication's own create, as the caller: the route writes nothing itself.
    let made = util::operate(k, ctx, req, "comms.communication.create", json!({"values": doc})).await?;
    Ok(present(ctx, util::obj(made.result), true))
}

/// A communication for display: HTML sanitized, Bcc only for its author and managers.
pub fn present(ctx: &Ctx, mut doc: Doc, full: bool) -> Value {
    let html = s(&doc, "content").map(safe_html);
    let author = id(&doc, "created_by") == Some(ctx.user) || ctx.perms.access("Communication", Action::Read) == Access::All;
    if !author {
        doc.remove("bcc");
    }
    for k in ["ics", "delivered_to", "next_attempt_at", "ext"] {
        doc.remove(k);
    }
    doc.remove("content");
    doc.insert("content_html".into(), json!(html));
    if !full {
        for k in ["text_content", "mail_references", "in_reply_to", "headers"] {
            doc.remove(k);
        }
    }
    Value::Object(doc)
}

/// `GET /communications`: a record's timeline (`reference_entity` + `reference_id`), the caller's
/// own communications, or — for managers — any filtered by `email_account`, `direction`,
/// `status`, `channel`. Newest first; `cursor` continues.
pub async fn list(k: &Kernel, ctx: &Ctx, q: &Map<String, Value>) -> Result<Value> {
    let get = |key: &str| q.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    let limit = get("limit").and_then(|l| l.parse::<i64>().ok()).unwrap_or(50).clamp(1, 100);
    let manager = ctx.perms.access("Communication", Action::Read) == Access::All;
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select to_jsonb(c) from e_communication c where c.tenant_id = ");
    qb.push_bind(ctx.tenant);
    match (get("reference_entity"), get("reference_id")) {
        (Some(e), Some(r)) => {
            let r: Uuid = r.parse().map_err(|_| Error::field("reference_id", "must be a record id"))?;
            k.get(ctx, e, r, false).await?;
            qb.push(" and c.reference_entity = ").push_bind(e.to_string()).push(" and c.reference_id = ").push_bind(r.to_string());
        }
        _ if manager && get("mine").is_none() => {
            // Mail an app took and its registration leaves out of lists stays out; a record's timeline shows it.
            qb.push(" and not coalesce(c.hidden_from_inbox, false)");
        }
        _ => {
            qb.push(" and c.created_by = ").push_bind(ctx.user);
        }
    }
    for f in ["direction", "status", "channel", "thread_key"] {
        if let Some(v) = get(f) {
            qb.push(format!(" and c.{f} = ")).push_bind(v.to_string());
        }
    }
    // Spam is kept, never dropped: it is left out unless asked for (`spam=1`: only spam).
    qb.push(if get("spam") == Some("1") { " and coalesce(c.spam, false)" } else { " and not coalesce(c.spam, false)" });
    if let Some(a) = get("email_account") {
        let a: Uuid = a.parse().map_err(|_| Error::field("email_account", "must be an id"))?;
        qb.push(" and c.email_account = ").push_bind(a);
    }
    if let Some(c) = get("cursor") {
        let (t, cid) = ferrum_kernel::query::decode_cursor(c)?;
        let t = util::parse_ts(&t).ok_or_else(|| Error::invalid("bad cursor"))?;
        qb.push(" and (c.communication_date, c.id) < (").push_bind(t).push(", ").push_bind(cid).push(")");
    }
    qb.push(" order by c.communication_date desc, c.id desc limit ").push_bind(limit + 1);
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let rows: Vec<Value> = qb.build_query_scalar().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let more = rows.len() as i64 > limit;
    let docs: Vec<Doc> = rows.into_iter().take(limit as usize).map(util::obj).map(normalize_row).collect();
    let next = if more { docs.last().and_then(|d| Some(ferrum_kernel::query::encode_cursor(s(d, "communication_date")?, s(d, "id")?))) } else { None };
    Ok(json!({"communications": docs.into_iter().map(|d| present(ctx, d, false)).collect::<Vec<_>>(), "next_cursor": next}))
}

/// Raw rows (`to_jsonb`) use Postgres' date-time text; the API uses RFC 3339 UTC.
fn normalize_row(mut d: Doc) -> Doc {
    for k in ["communication_date", "sent_at", "created_at", "updated_at"] {
        if let Some(t) = util::time(&d, k) {
            d.insert(k.into(), json!(util::ts(t)));
        }
    }
    d.remove("tenant_id");
    d
}

/// `GET /communications/{id}`.
pub async fn detail(k: &Kernel, ctx: &Ctx, comm: Uuid) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    if !visible(k, ctx, &mut tx, comm).await? {
        return Err(Error::NotFound("Communication".into()));
    }
    tx.commit().await?;
    let doc = k.get(&util::sys(ctx), "Communication", comm, true).await?;
    Ok(present(ctx, doc, true))
}

/// `POST /communications/{id}/seen` `{seen}`.
pub async fn mark_seen(k: &Kernel, tx: &mut Tx, ctx: &Ctx, comm: Uuid, body: Map<String, Value>) -> Result<Value> {
    let seen = body.get("seen").and_then(Value::as_bool).unwrap_or(true);
    if !visible(k, ctx, tx, comm).await? {
        return Err(Error::NotFound("Communication".into()));
    }
    let mut v = Doc::new();
    v.insert("seen".into(), json!(seen));
    k.set_values_tx(&util::sys(ctx), tx, "Communication", comm, v).await?;
    Ok(json!({"id": comm, "seen": seen}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_lists() {
        let l = mailboxes(Some("a@x.test; \"Rao, Priya\" <p@x.test>,\nb@y.test")).unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(l[1].email.to_string(), "p@x.test");
        assert_eq!(join(&l), "a@x.test, \"Rao, Priya\" <p@x.test>, b@y.test");
        assert_eq!(mailboxes(Some("not an address")).unwrap_err(), "'not an address' is not a valid email address");
        assert!(mailboxes(Some("  ")).unwrap().is_empty());
        assert_eq!(recipients_value(Some(&json!(["a@x.test", "b@x.test"]))).as_deref(), Some("a@x.test, b@x.test"));
    }

    #[test]
    fn builds_threaded_multipart_mail() {
        let msg = build(Outgoing {
            from: "Acme Sales <sales@acme.test>".parse().unwrap(),
            to: vec!["c@cust.test".parse().unwrap()],
            cc: vec![],
            bcc: vec!["hidden@acme.test".parse().unwrap()],
            subject: "Re: Quote — ünïcode".into(),
            html: "<p>Hello</p>".into(),
            text: "Hello".into(),
            message_id: "abc@acme.test".into(),
            in_reply_to: Some("orig@cust.test".into()),
            references: vec!["root@cust.test".into(), "orig@cust.test".into()],
            attachments: vec![File { file_name: "quote.pdf".into(), content_type: "application/pdf".into(), data: b"%PDF-1.4".to_vec() }],
            ics: Some(("REQUEST".into(), "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n".into())),
            headers: vec![("List-Unsubscribe".into(), "<https://x.test/u>".into())],
            reply_to: Some("Tickets <tickets+k3@acme.test>".parse().unwrap()),
            envelope_from: Some("bounce+k3@acme.test".parse().unwrap()),
        })
        .unwrap();
        let raw = String::from_utf8(msg.formatted()).unwrap();
        assert!(raw.contains("Message-ID: <abc@acme.test>"));
        assert!(raw.contains("In-Reply-To: <orig@cust.test>"));
        assert!(raw.contains("References: <root@cust.test> <orig@cust.test>"));
        assert!(raw.contains("List-Unsubscribe: <https://x.test/u>"));
        assert!(raw.contains("Reply-To: Tickets <tickets+k3@acme.test>"), "{raw}");
        assert_eq!(msg.envelope().from().map(ToString::to_string).as_deref(), Some("bounce+k3@acme.test"), "the envelope sender is not From's address");
        assert!(raw.contains("multipart/mixed") && raw.contains("multipart/alternative"));
        assert!(raw.contains("text/calendar; charset=utf-8; method=REQUEST"));
        assert!(raw.contains("filename=\"quote.pdf\"") || raw.contains("filename=quote.pdf"));
        assert!(!raw.contains("hidden@acme.test"), "Bcc stays out of the headers");
        assert_eq!(msg.envelope().to().len(), 2, "but Bcc is in the envelope");
        // mail-parser reads it back with the same threading.
        let parsed = crate::inbound::parse_mime(raw.as_bytes()).unwrap();
        assert_eq!(parsed.message_id.as_deref(), Some("abc@acme.test"));
        assert_eq!(parsed.in_reply_to, vec!["orig@cust.test".to_string()]);
        assert_eq!(parsed.subject, "Re: Quote — ünïcode");
        // The iCalendar alternative counts as an attachment too.
        let names: Vec<&str> = parsed.attachments.iter().map(|a| a.file_name.as_str()).collect();
        assert!(names.contains(&"quote.pdf") && names.contains(&"invite.ics"), "{names:?}");
    }

    #[test]
    fn display_html_is_sanitized() {
        let dirty = r#"<p style="color:red;position:fixed" onclick="x()">Hi<script>alert(1)</script><a href="javascript:alert(1)">x</a><img src=x onerror=alert(1)><a href="https://ok.test">ok</a></p>"#;
        let clean = safe_html(dirty);
        assert!(!clean.contains("script") && !clean.contains("onclick") && !clean.contains("onerror") && !clean.contains("javascript:"));
        assert!(clean.contains("color:red") && !clean.contains("position"), "{clean}");
        assert!(clean.contains("href=\"https://ok.test\""));
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(3), 960);
        assert_eq!(backoff_secs(30), 6 * 3600);
        assert_eq!(ics_method("BEGIN:VCALENDAR\r\nMETHOD:cancel\r\n"), "CANCEL");
    }
}
