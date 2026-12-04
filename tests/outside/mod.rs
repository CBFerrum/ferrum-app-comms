//! What the suites of outside calendars and mailboxes share (S2-C3, S2-C4): one kernel booted with Comms and a test app
//! that uses Comms' operations (`booker`, as Bookings does), and a stand-in for a provider of Google's shape, served on
//! this machine, that the shipped description (`docs/connectors/google.json`) reaches with its addresses moved to it.
#![allow(dead_code)]

pub use ferrum_kernel::capability::{Invocation, Receipt};
pub use ferrum_kernel::{Ctx, Kernel, KernelSettings, Result};
#[allow(unused_imports)] // each suite takes what it needs of the kit
pub use ferrum_testkit::{App, Kit, Workspace, app, database, obj, refused, run, run_jobs, uid};
pub use serde_json::{Value, json};
use std::collections::BTreeMap;
pub use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
pub use uuid::Uuid;

/// The test app: it declares the Comms operations Bookings uses (design 2.4.6), at the version that brings them.
const BOOKER: &str = "package: booker\nversion: 0.1.0\nlabel: Booker\ndepends: [comms]\nuses:\n\
  - {capability: comms.calendar.list, version: '>=0.15.0, <1'}\n\
  - {capability: comms.calendar.busy, version: '>=0.15.0, <1'}\n\
  - {capability: comms.calendar_event.create, version: '>=0.15.0, <1'}\n\
  - {capability: comms.calendar_event.update, version: '>=0.15.0, <1'}\n\
  - {capability: comms.calendar_event.delete, version: '>=0.15.0, <1'}\n";

fn booker_packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    let files: BTreeMap<String, String> = [("package.yaml".to_string(), BOOKER.to_string())].into();
    Ok(vec![ferrum_meta::catalog::load_package_files(&files)?])
}

static KIT: tokio::sync::OnceCell<Kit> = tokio::sync::OnceCell::const_new();

/// The suite's kernel; each test makes its own workspace and its own provider.
pub async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let booker = App { id: "booker", packages: booker_packages, register: |_| {}, reports: Vec::new };
        let apps = [app!("erp", ferrum_app_erp), app!("comms", ferrum_app_comms), booker];
        // The stand-in is on this machine: the operator names its host (FERRUM_CONNECTION_HOSTS).
        let settings = KernelSettings {
            connection_hosts: vec!["127.0.0.1".into()],
            // A person's sign-in at a provider comes back to the server's public address.
            public_url: Some("https://ferrum.test".into()),
            // The providers' stand-ins are on this machine, over plain http (message channels' addresses).
            webhooks_allow_private: true,
            ..Default::default()
        };
        Kit::boot_with(&database("FERRUM_COMMS_SYNC_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

// ───────────────────────────── the provider stand-in ─────────────────────────────

/// One event the provider keeps.
#[derive(Debug, Clone)]
pub struct Ev {
    pub id: String,
    pub body: Value,
    pub seq: u64,
    pub deleted: bool,
}

#[derive(Debug, Default)]
pub struct State {
    pub events: Vec<Ev>,
    pub seq: u64,
    /// Every request: (method, path without the query).
    pub calls: Vec<(String, String)>,
    /// Items per page of changes (0: all).
    pub page_size: usize,
    /// Answers a sync token with 410, as Google does for one it forgot.
    pub forget_cursor: bool,
    /// Mail the mailbox holds: (id, raw message), and what was sent.
    pub mail: Vec<(String, String)>,
    pub sent: Vec<String>,
}

pub struct Provider {
    pub url: String,
    pub state: Arc<Mutex<State>>,
}

impl Provider {
    pub async fn start() -> Provider {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let st = st.clone();
                tokio::spawn(async move {
                    let Some((method, target, body)) = read_request(&mut s).await else { return };
                    let (status, answer) = answer(&st, &method, &target, &body);
                    let text = if status == 204 { String::new() } else { answer.to_string() };
                    let res =
                        format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                    let _ = s.write_all(res.as_bytes()).await;
                });
            }
        });
        Provider { url, state }
    }

    /// Puts (or replaces) an event there, as the person did at the provider.
    pub fn put(&self, id: &str, body: Value) {
        let mut st = self.state.lock().unwrap();
        st.seq += 1;
        let seq = st.seq;
        let mut body = body;
        body["id"] = json!(id);
        body["etag"] = json!(format!("e{seq}"));
        body.as_object_mut().unwrap().entry("updated").or_insert(json!(chrono::Utc::now().to_rfc3339()));
        body.as_object_mut().unwrap().entry("status").or_insert(json!("confirmed"));
        body.as_object_mut().unwrap().entry("organizer").or_insert(json!({"self": true}));
        match st.events.iter_mut().find(|e| e.id == id) {
            Some(e) => {
                e.body = body;
                e.seq = seq;
                e.deleted = false;
            }
            None => st.events.push(Ev { id: id.into(), body, seq, deleted: false }),
        }
    }

    /// Removes an event there.
    pub fn remove(&self, id: &str) {
        let mut st = self.state.lock().unwrap();
        st.seq += 1;
        let seq = st.seq;
        if let Some(e) = st.events.iter_mut().find(|e| e.id == id) {
            e.deleted = true;
            e.seq = seq;
            e.body["status"] = json!("cancelled");
        }
    }

    pub fn live(&self) -> Vec<Ev> {
        self.state.lock().unwrap().events.iter().filter(|e| !e.deleted).cloned().collect()
    }

    /// How many requests of `method` reached a path containing `part`.
    pub fn count(&self, method: &str, part: &str) -> usize {
        self.state.lock().unwrap().calls.iter().filter(|(m, p)| m == method && p.contains(part)).count()
    }

    /// The shipped description, its addresses moved to the stand-in.
    pub fn description(&self, file: &str) -> Value {
        let text = std::fs::read_to_string(format!("{}/docs/connectors/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let text = text
            .replace("https://www.googleapis.com", &self.url)
            .replace("https://graph.microsoft.com", &self.url)
            .replace("https://accounts.google.com/o/oauth2/v2/auth", &format!("{}/authorize", self.url))
            .replace("https://oauth2.googleapis.com/token", &format!("{}/token", self.url))
            .replace("https://oauth2.googleapis.com/revoke", &format!("{}/revoke", self.url));
        let mut d: Value = serde_json::from_str(&text).unwrap();
        // The stand-in gives no id token: the account is not read from one.
        d["auth"]["provider"].as_object_mut().unwrap().remove("account_at");
        d["auth"]["provider"]["client_id"] = json!("ferrum-test");
        d
    }
}

async fn read_request(s: &mut tokio::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head_end, length) = loop {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
            let length = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
            break (i + 4, length);
        }
    };
    while buf.len() < head_end + length {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut first = head.lines().next()?.split_whitespace();
    let (method, target) = (first.next()?.to_string(), first.next()?.to_string());
    Some((method, target, buf[head_end..].to_vec()))
}

fn query(target: &str) -> BTreeMap<String, String> {
    let q = target.split_once('?').map(|x| x.1).unwrap_or_default();
    q.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), percent(v))).collect()
}

fn percent(v: &str) -> String {
    let b = v.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(x) = u8::from_str_radix(&String::from_utf8_lossy(&b[i + 1..i + 3]), 16)
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The provider's answer: Google's Calendar and Gmail shapes, and an OAuth token address.
fn answer(st: &Mutex<State>, method: &str, target: &str, body: &[u8]) -> (u16, Value) {
    let mut st = st.lock().unwrap();
    let path = target.split('?').next().unwrap_or_default().to_string();
    st.calls.push((method.to_string(), path.clone()));
    let q = query(target);
    let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("POST", ["token"]) => (200, json!({"access_token": "at-1", "refresh_token": "rt-1", "expires_in": 3600, "token_type": "Bearer"})),
        ("POST", ["revoke"]) => (200, json!({})),
        ("GET", ["calendar", "v3", "users", "me", "calendarList"]) => {
            (200, json!({"items": [{"id": "work@example.test", "summary": "Work", "primary": true}, {"id": "team@example.test", "summary": "Team"}]}))
        }
        ("GET", ["calendar", "v3", "calendars", _, "events"]) => {
            let since = q.get("syncToken").map(|t| t.trim_start_matches('s').parse::<u64>().unwrap_or(0));
            if since.is_some() && st.forget_cursor {
                st.forget_cursor = false;
                return (410, json!({"error": {"code": 410, "message": "Sync token is no longer valid, a full sync is required."}}));
            }
            let all: Vec<Value> = st
                .events
                .iter()
                .filter(|e| match since {
                    Some(n) => e.seq > n,
                    None => !e.deleted,
                })
                .map(|e| e.body.clone())
                .collect();
            let from: usize = q.get("pageToken").and_then(|p| p.trim_start_matches('p').parse().ok()).unwrap_or(0);
            let size = if st.page_size == 0 { all.len().max(1) } else { st.page_size };
            let page: Vec<Value> = all.iter().skip(from).take(size).cloned().collect();
            if from + size < all.len() {
                (200, json!({"items": page, "nextPageToken": format!("p{}", from + size)}))
            } else {
                (200, json!({"items": page, "nextSyncToken": format!("s{}", st.seq)}))
            }
        }
        ("POST", ["calendar", "v3", "calendars", _, "events", "import"]) => {
            let uid = body["iCalUID"].as_str().unwrap_or_default().to_string();
            st.seq += 1;
            let seq = st.seq;
            let mut ev = body.clone();
            ev["etag"] = json!(format!("e{seq}"));
            ev["updated"] = json!(chrono::Utc::now().to_rfc3339());
            ev["status"] = json!("confirmed");
            ev["organizer"] = json!({"self": true});
            let found = st.events.iter().position(|e| e.body["iCalUID"] == json!(uid));
            let id = match found {
                Some(i) => st.events[i].id.clone(),
                None => format!("g{seq}"),
            };
            ev["id"] = json!(id);
            match found {
                Some(i) => st.events[i] = Ev { id: id.clone(), body: ev.clone(), seq, deleted: false },
                None => st.events.push(Ev { id: id.clone(), body: ev.clone(), seq, deleted: false }),
            }
            (200, ev)
        }
        ("PATCH", ["calendar", "v3", "calendars", _, "events", id]) => {
            st.seq += 1;
            let seq = st.seq;
            let Some(e) = st.events.iter_mut().find(|e| e.id == *id && !e.deleted) else { return (404, json!({"error": {"code": 404}})) };
            for (k, v) in body.as_object().cloned().unwrap_or_default() {
                e.body[k] = v;
            }
            e.body["etag"] = json!(format!("e{seq}"));
            e.body["updated"] = json!(chrono::Utc::now().to_rfc3339());
            e.seq = seq;
            (200, e.body.clone())
        }
        ("DELETE", ["calendar", "v3", "calendars", _, "events", id]) => {
            st.seq += 1;
            let seq = st.seq;
            match st.events.iter_mut().find(|e| e.id == *id && !e.deleted) {
                Some(e) => {
                    e.deleted = true;
                    e.seq = seq;
                    e.body["status"] = json!("cancelled");
                    (204, Value::Null)
                }
                None => (404, json!({"error": {"code": 404}})),
            }
        }
        ("GET", ["gmail", "v1", "users", "me", "profile"]) => (200, json!({"emailAddress": "ann@gmail.example", "historyId": format!("{}", st.mail.len())})),
        ("GET", ["gmail", "v1", "users", "me", "messages"]) => (200, json!({"messages": st.mail.iter().map(|(id, _)| json!({"id": id})).collect::<Vec<_>>()})),
        ("GET", ["gmail", "v1", "users", "me", "history"]) => {
            let from: usize = q.get("startHistoryId").and_then(|h| h.parse().ok()).unwrap_or(0);
            let added: Vec<Value> = st.mail.iter().skip(from).map(|(id, _)| json!({"messagesAdded": [{"message": {"id": id}}]})).collect();
            (200, json!({"history": added, "historyId": format!("{}", st.mail.len())}))
        }
        ("GET", ["gmail", "v1", "users", "me", "messages", id]) => match st.mail.iter().find(|(m, _)| m == id) {
            Some((_, raw)) => {
                use base64::Engine as _;
                (200, json!({"id": id, "raw": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)}))
            }
            None => (404, json!({"error": {"code": 404}})),
        },
        ("POST", ["gmail", "v1", "users", "me", "messages", "send"]) => {
            use base64::Engine as _;
            let raw =
                body["raw"].as_str().and_then(|r| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(r.trim_end_matches('=')).ok()).unwrap_or_default();
            st.sent.push(String::from_utf8_lossy(&raw).to_string());
            (200, json!({"id": format!("sent{}", st.sent.len())}))
        }
        _ => (404, json!({"error": {"code": 404, "message": format!("no {method} {path}")}})),
    }
}

// ───────────────────────────── a workspace with a person signed in ─────────────────────────────

pub struct World {
    pub k: Arc<Kernel>,
    pub ws: Workspace,
    /// A Comms User, signed in to the provider with her own account.
    pub ann: Ctx,
    pub provider: Provider,
    pub connection: Uuid,
}

impl World {
    /// Workspace `slug` with Comms and the test app, the Google description saved (switched on, its client secret
    /// given) and Ann signed in through it.
    pub async fn new(slug: &str) -> World {
        World::with(slug, &["comms", "booker"]).await
    }

    /// The same with the workspace's packages named (another app's records for a route to make).
    pub async fn with(slug: &str, packages: &[&str]) -> World {
        let kit = kit().await;
        let ws = kit.workspace(slug, packages, Value::Null).await;
        let ann = ws.user(&format!("ann@{slug}.test"), &["Comms User"]).await;
        let provider = Provider::start().await;
        let input: ferrum_kernel::connections::ConnectionInput = serde_json::from_value(json!({
            "name": "comms_google", "label": "Google Calendar and Gmail", "description": provider.description("google.json"),
            "secrets": {"client_secret": "cs-test"}, "enabled": true,
        }))
        .unwrap();
        let connection = kit.k.save_connection_def(&ws.admin, None, &input).await.expect("the description is a valid connection");
        let w = World { k: kit.k.clone(), ws, ann, provider, connection };
        w.sign_in(&w.ann).await;
        w
    }

    /// `who` signs in at the provider through the connection, with their own account there.
    pub async fn sign_in(&self, who: &Ctx) {
        let session = Uuid::now_v7();
        let started = self.k.connect_start(who, self.connection, session).await.expect("the sign-in starts");
        let state = query(&started).get("state").cloned().expect("a state");
        self.k.connect_finish(who, session, &state, Some("CODE-1"), None).await.expect("signed in");
    }

    /// One of Ann's calendars kept in step with `remote` there.
    pub async fn connect(&self, remote: &str, sync_out: bool) -> Uuid {
        let values = json!({"calendar_name": remote, "connection": "comms_google", "remote_id": remote, "sync_out": sync_out, "counts_busy": true});
        let made = self.k.invoke(&self.ann, Invocation::new("comms.calendar.create", json!({"values": values})).key(format!("connect:{remote}"))).await;
        uid(&made.expect("Ann keeps her calendar in step").result)
    }

    /// Runs what is queued (the sync jobs among it).
    pub async fn settle(&self) {
        run_jobs(&self.k).await;
    }

    /// A sync of `calendar` now, run.
    pub async fn sync(&self, calendar: Uuid, key: &str) {
        self.k.invoke(&self.ann, Invocation::new("comms.calendar.sync_now", json!({"id": calendar})).key(key.to_string())).await.expect("sync now");
        self.settle().await;
    }

    pub async fn scalar<T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(&self, sql: &str, id: Uuid) -> T {
        let mut tx = self.k.db.tenant_tx(self.ws.tenant).await.unwrap();
        let v = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.ws.tenant).bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    }

    pub async fn exec(&self, sql: &str, id: Uuid) {
        let mut tx = self.k.db.tenant_tx(self.ws.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.ws.tenant).bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    /// The copies of outside events in `calendar`.
    pub async fn copies(&self, calendar: Uuid) -> i64 {
        self.scalar("select count(*) from e_calendar_event where tenant_id = $1 and synced_from = $2", calendar).await
    }

    pub async fn links(&self, calendar: Uuid) -> i64 {
        self.scalar("select count(*) from comms_calendar_link where tenant_id = $1 and calendar_id = $2", calendar).await
    }

    /// The test app's call for `ctx`'s person, in a transaction of its own.
    pub async fn app_call(&self, ctx: &Ctx, inv: Invocation) -> Result<Receipt> {
        let kit = kit().await;
        let mut tx = self.k.db.tenant_tx(self.ws.tenant).await.unwrap();
        let done = self.k.call_tx(&kit.vault("booker"), ctx, &mut tx, &inv).await?;
        tx.commit().await.unwrap();
        Ok(done)
    }
}

/// An event as Google gives it, `start` hours from now for one hour.
pub fn google_event(subject: &str, start_hours: i64) -> Value {
    let at = chrono::Utc::now() + chrono::Duration::hours(start_hours);
    let end = at + chrono::Duration::hours(1);
    let f = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    json!({"summary": subject, "start": {"dateTime": f(at)}, "end": {"dateTime": f(end)}, "iCalUID": format!("{subject}@google.example")})
}
