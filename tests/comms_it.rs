//! End-to-end communications test against a real PostgreSQL (`FERRUM_COMMS_TEST_DATABASE_URL`,
//! default `postgres://ferrum:ferrum@localhost:5432/ferrum_comms_test`). The database is reset first.
//!
//! A sales team mails a customer from its record through a real (in-process) SMTP server, gets
//! the reply through the inbound webhook and a fake IMAP mailbox, survives SMTP outages, chats in
//! private, direct and public channels, and plans a recurring meeting with a colleague and an
//! outside guest — with the refusal paths along the way.

mod common;

use async_trait::async_trait;
use base64::Engine as _;
use ferrum_app_comms::{Account, Mailbox, MailboxConnector};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::vault::{New, Rule, Scope, Zeroizing};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, Mailer, SiteRequest, SiteResponse};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

#[path = "comms_it/agent.rs"]
mod agent;
#[path = "comms_it/chat_ops.rs"]
mod chat_ops;
#[path = "comms_it/headers.rs"]
mod headers;
#[path = "comms_it/holidays.rs"]
mod holidays;
#[path = "comms_it/mail_out.rs"]
mod mail_out;
#[path = "comms_it/meet_rooms.rs"]
mod meet_rooms;
#[path = "comms_it/record_meetings.rs"]
mod record_meetings;
#[path = "comms_it/spam.rs"]
mod spam;
#[path = "comms_it/tasks.rs"]
mod tasks;

const PASSWORD: &str = "Correct-Horse-9";

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

#[track_caller]
fn uid(v: &Value) -> Uuid {
    let Some(id) = v["id"].as_str() else { panic!("no id in {v}") };
    id.parse().unwrap()
}

/// A refusal of the expected kind.
#[track_caller]
fn refused<T: std::fmt::Debug>(r: Result<T, Error>, kind: &str) {
    let ok = matches!(
        (&r, kind),
        (Err(Error::NotFound(_)), "not found")
            | (Err(Error::Forbidden(_)), "forbidden")
            | (Err(Error::Invalid(_) | Error::Validation(_)), "invalid")
            | (Err(Error::Conflict(_)), "conflict")
    );
    assert!(ok, "expected {kind}, got {r:?}");
}

// ───────────────────────────── LiveKit Egress's API, as a stand-in ─────────────────────────────

/// What LiveKit's server answers to Comms' recording calls (Twirp, JSON), with what it was sent:
/// path, authorization and body. Once StopEgress was called it lists the file; `refuse` answers 503.
struct Egress {
    url: String,
    calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    refuse: Arc<std::sync::atomic::AtomicBool>,
    /// Who the room service says is in the room now.
    here: Arc<Mutex<Vec<Value>>>,
}

impl Egress {
    async fn start() -> Egress {
        use std::sync::atomic::Ordering;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
        let stopped: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let refuse: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let here: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (c, s, r, h) = (calls.clone(), stopped.clone(), refuse.clone(), here.clone());
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                let (c, s, r, h) = (c.clone(), s.clone(), r.clone(), h.clone());
                tokio::spawn(async move {
                    let mut reader = BufReader::new(sock);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                    let (mut auth, mut length) = (String::new(), 0usize);
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        let (name, value) = h.split_once(':').unwrap_or((h, ""));
                        match name.to_ascii_lowercase().as_str() {
                            "authorization" => auth = value.trim().to_string(),
                            "content-length" => length = value.trim().parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                    let mut body = vec![0u8; length];
                    tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    c.lock().unwrap().push((path.clone(), auth, body.clone()));
                    let room = body["room_name"].as_str().unwrap_or_default().to_string();
                    let (status, answer) = if r.load(Ordering::SeqCst) {
                        (503, json!({"code": "unavailable", "msg": "no egress available"}))
                    } else {
                        match path.as_str() {
                            // The enum's first value, EGRESS_STARTING, is left out, as protojson does.
                            "/twirp/livekit.Egress/StartRoomCompositeEgress" => (200, json!({"egress_id": "EG_one", "room_name": room})),
                            "/twirp/livekit.RoomService/ListParticipants" => (200, json!({"participants": h.lock().unwrap().clone()})),
                            "/twirp/livekit.RoomService/DeleteRoom" => (200, json!({})),
                            // A person with a microphone and a camera (TrackType AUDIO is the enum's first value: protojson leaves it out).
                            "/twirp/livekit.RoomService/GetParticipant" => (
                                200,
                                json!({"identity": body["identity"], "tracks": [{"sid": "TR_mic", "muted": false}, {"sid": "TR_cam", "type": "VIDEO", "muted": false}]}),
                            ),
                            "/twirp/livekit.RoomService/MutePublishedTrack" => (200, json!({"track": {"sid": body["track_sid"], "muted": true}})),
                            "/twirp/livekit.RoomService/RemoveParticipant" => (200, json!({})),
                            "/twirp/livekit.RoomService/SendData" => (200, json!({})),
                            "/twirp/livekit.Egress/StopEgress" => {
                                s.store(true, Ordering::SeqCst);
                                (200, json!({"egress_id": body["egress_id"], "status": "EGRESS_ENDING"}))
                            }
                            "/twirp/livekit.Egress/ListEgress" if s.load(Ordering::SeqCst) => (
                                200,
                                json!({"items": [{"egress_id": "EG_one", "room_name": room, "status": "EGRESS_COMPLETE",
                                                  "file_results": [{"filename": "one.mp4", "location": "s3://meetings/one.mp4", "duration": "61000000000"}]}]}),
                            ),
                            "/twirp/livekit.Egress/ListEgress" => {
                                (200, json!({"items": [{"egress_id": "EG_one", "room_name": room, "status": "EGRESS_ACTIVE"}]}))
                            }
                            _ => (404, json!({"code": "bad_route", "msg": "no such method"})),
                        }
                    };
                    let text = answer.to_string();
                    let mut sock = reader.into_inner();
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", text.len());
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(text.as_bytes()).await.unwrap();
                });
            }
        });
        Egress { url, calls, refuse, here }
    }
}

// ───────────────────────────── an SMTP server that records what it receives ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Mode {
    #[default]
    Accept,
    /// 451 on MAIL FROM.
    Transient,
    /// 550 on RCPT TO.
    Permanent,
    /// Takes the message, then never answers its end of data: the replica sending it dies before it hears back.
    Hang,
}

#[derive(Clone, Debug)]
struct Received {
    /// The envelope sender (MAIL FROM).
    from: String,
    to: Vec<String>,
    data: String,
}

#[derive(Default)]
struct SmtpState {
    mode: Mode,
    mails: Vec<Received>,
    logins: Vec<String>,
    /// Sessions opened, and those the client ended with QUIT.
    sessions: usize,
    quits: usize,
    /// Told when a message is taken in mode Hang, and the sessions whose sender died there (they never QUIT).
    taken: Arc<tokio::sync::Notify>,
    died: usize,
}

#[derive(Clone, Default)]
struct Smtp(Arc<Mutex<SmtpState>>);

impl Smtp {
    fn set_mode(&self, m: Mode) {
        self.0.lock().unwrap().mode = m;
    }
    fn mails(&self) -> Vec<Received> {
        self.0.lock().unwrap().mails.clone()
    }
    fn count(&self) -> usize {
        self.0.lock().unwrap().mails.len()
    }

    async fn start(&self) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = self.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let st = me.clone();
                tokio::spawn(async move {
                    let _ = st.session(sock).await;
                });
            }
        });
        port
    }

    async fn session(&self, sock: tokio::net::TcpStream) -> std::io::Result<()> {
        let (r, mut w) = sock.into_split();
        let mut r = BufReader::new(r);
        self.0.lock().unwrap().sessions += 1;
        w.write_all(b"220 sink.test ESMTP\r\n").await?;
        let mut to = Vec::new();
        let mut from = String::new();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).await? == 0 {
                return Ok(());
            }
            let cmd = line.trim_end().to_string();
            let up = cmd.to_ascii_uppercase();
            let mode = self.0.lock().unwrap().mode;
            let reply: &[u8] = if up.starts_with("EHLO") || up.starts_with("HELO") {
                b"250-sink.test\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n"
            } else if let Some(b64) = cmd.strip_prefix("AUTH PLAIN ") {
                let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim()).unwrap_or_default();
                self.0.lock().unwrap().logins.push(String::from_utf8_lossy(&raw).replace('\0', "|"));
                b"235 2.7.0 Authentication successful\r\n"
            } else if up.starts_with("MAIL FROM") {
                from = cmd[10..].trim().trim_start_matches(':').split_whitespace().next().unwrap_or_default().trim_matches(['<', '>']).to_string();
                if mode == Mode::Transient { b"451 4.3.0 Try again later\r\n" } else { b"250 OK\r\n" }
            } else if up.starts_with("RCPT TO") {
                if mode == Mode::Permanent {
                    b"550 5.1.1 No such user\r\n"
                } else {
                    to.push(cmd[8..].trim().trim_start_matches(':').trim().trim_matches(['<', '>']).to_string());
                    b"250 OK\r\n"
                }
            } else if up == "DATA" {
                w.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n").await?;
                let mut data = String::new();
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).await? == 0 {
                        return Ok(());
                    }
                    if l == ".\r\n" {
                        break;
                    }
                    data.push_str(l.strip_prefix('.').filter(|_| l.starts_with("..")).unwrap_or(&l));
                }
                let taken = {
                    let mut st = self.0.lock().unwrap();
                    st.mails.push(Received { from: std::mem::take(&mut from), to: std::mem::take(&mut to), data });
                    st.died += usize::from(mode == Mode::Hang);
                    (mode == Mode::Hang).then(|| st.taken.clone())
                };
                if let Some(taken) = taken {
                    taken.notify_one();
                    std::future::pending::<()>().await;
                }
                b"250 2.0.0 Queued\r\n"
            } else if up == "QUIT" {
                self.0.lock().unwrap().quits += 1;
                w.write_all(b"221 Bye\r\n").await?;
                return Ok(());
            } else if up == "RSET" {
                to.clear();
                b"250 OK\r\n"
            } else {
                b"250 OK\r\n"
            };
            w.write_all(reply).await?;
        }
    }
}

/// The server's own mailer (fallback when no account sends).
#[derive(Clone, Default)]
struct TestMailer(Arc<Mutex<Vec<(String, String)>>>);

#[async_trait]
impl Mailer for TestMailer {
    async fn send(&self, to: &str, subject: &str, _html: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().push((to.to_string(), subject.to_string()));
        Ok(())
    }
}

// ───────────────────────────── a fake IMAP mailbox ─────────────────────────────

#[derive(Default)]
struct ImapState {
    validity: u32,
    messages: Vec<(u32, Vec<u8>)>,
    connects: usize,
    passwords: Vec<String>,
}

#[derive(Clone, Default)]
struct FakeImap(Arc<Mutex<ImapState>>);

struct FakeBox(Arc<Mutex<ImapState>>);

#[async_trait]
impl MailboxConnector for FakeImap {
    async fn connect(&self, account: &Account) -> ferrum_kernel::Result<Box<dyn Mailbox>> {
        let mut st = self.0.lock().unwrap();
        st.connects += 1;
        st.passwords.push(account.imap.as_ref().and_then(|s| s.password.clone()).unwrap_or_default());
        Ok(Box::new(FakeBox(self.0.clone())))
    }
}

#[async_trait]
impl Mailbox for FakeBox {
    async fn select(&mut self, folder: &str) -> ferrum_kernel::Result<u32> {
        assert_eq!(folder, "INBOX");
        Ok(self.0.lock().unwrap().validity)
    }
    async fn uids_after(&mut self, after: u32) -> ferrum_kernel::Result<Vec<u32>> {
        Ok(self.0.lock().unwrap().messages.iter().map(|m| m.0).filter(|u| *u > after).collect())
    }
    async fn fetch(&mut self, uid: u32, max: usize) -> ferrum_kernel::Result<Option<(Vec<u8>, bool)>> {
        let st = self.0.lock().unwrap();
        Ok(st.messages.iter().find(|m| m.0 == uid).map(|m| (m.1.clone(), m.1.len() > max)))
    }
    async fn logout(&mut self) {}
}

// ───────────────────────────── harness ─────────────────────────────

fn db_url() -> String {
    std::env::var("FERRUM_COMMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_comms_test".into())
}

/// Only this package and what it depends on: other packages' work in progress cannot break it.
fn catalog() -> Catalog {
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_comms::packages().expect("app packages"));
    Catalog::from_packages(packages).expect("catalog")
}

async fn fresh_kernel(mailer: TestMailer) -> (Arc<Kernel>, ferrum_kernel::vault::Vault) {
    let url = db_url();
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 12, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, opened as a server opens it (its credential slot, from the address's password), once migrated.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url,
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let mut hooks = HookRegistry::default();
    // As the server registers it: as itself, so that it takes its own vault handle, and owning its packages, so that the
    // secret fields they declare are its own. The test keeps the handle too, to read what Comms keeps.
    let mut comms = None;
    hooks.app("comms", &[], |h| {
        ferrum_app_comms::register(h);
        // Link previews may reach this machine's stand-in, for the first request of a link only.
        h.add_job_handler(Arc::new(ferrum_app_comms::preview::LinkPreviews { stand_in: true }));
        comms = Some(h.vault());
    });
    hooks.own("comms", &ferrum_app_comms::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    for source in ferrum_app_comms::reports() {
        ferrum_domain::reports::add_source(source);
    }
    // The operator names the host of the test's own mail servers (`FERRUM_CONNECTION_HOSTS`): a private address is
    // reached only at a host named there.
    let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], ..Default::default() };
    let k = Kernel::boot(db, catalog(), hooks, settings, Some(Arc::new(mailer))).await.expect("boot");
    k.set_file_store(Arc::new(MemStore::default()));
    (k, comms.expect("Comms' handle"))
}

/// The platform's object storage, in memory.
#[derive(Default)]
struct MemStore(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait]
impl ferrum_kernel::files::FileStore for MemStore {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("object".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    /// Comms' own handle on the vault: what reads its secret fields.
    comms: ferrum_kernel::vault::Vault,
}

impl T {
    fn request(&self, ctx: Option<&Ctx>, method: &str, path: &str, query: &[(&str, &str)], body: Vec<u8>, ctype: &str) -> SiteRequest {
        let mut headers = Map::new();
        headers.insert("content-type".into(), json!(ctype));
        SiteRequest {
            tenant: self.tenant,
            user: ctx.cloned(),
            method: method.into(),
            path: path.into(),
            query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
            headers,
            body,
            client_ip: "127.0.0.1".into(),
        }
    }

    /// The site's answer as the server sends it: a stored file it names (`SiteResponse::file`)
    /// becomes its body, as the server streams it from storage.
    async fn raw(&self, req: SiteRequest) -> Result<SiteResponse, Error> {
        let tenant = req.tenant;
        let mut r = self.k.hooks.site("comms").expect("comms site").handle(&self.k, req).await?;
        if let Some(i) = r.headers.iter().position(|(k, _)| k == ferrum_kernel::hooks::STREAM_FILE_HEADER) {
            let id: uuid::Uuid = r.headers.remove(i).1.parse().expect("a file id");
            assert!(r.body.is_empty(), "a named file is streamed, never read whole by the app");
            r.body = self.k.read_file(&Ctx::system(tenant, self.k.registry.schema(tenant).await?), id).await?.2;
        }
        Ok(r)
    }

    /// A JSON call to `/api/app/comms{path}` as `ctx` (or the public site without one).
    async fn call(&self, ctx: Option<&Ctx>, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Result<Value, Error> {
        let bytes = if body.is_null() { vec![] } else { body.to_string().into_bytes() };
        let r = self.raw(self.request(ctx, method, path, query, bytes, "application/json")).await?;
        assert!(r.status < 300, "{method} {path}: {}", String::from_utf8_lossy(&r.body));
        Ok(serde_json::from_slice(&r.body).unwrap_or(Value::Null))
    }

    async fn ok(&self, ctx: &Ctx, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
        match self.call(Some(ctx), method, path, query, body).await {
            Ok(v) => v,
            Err(e) => panic!("{method} {path} as {}: {e:?}", ctx.email),
        }
    }

    async fn drain(&self) {
        while self.k.dispatch_outbox_once().await.expect("dispatch") > 0 {}
    }

    async fn scalar<O: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(&self, sql: &str, id: Option<Uuid>) -> O {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let v: O = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(self.tenant)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        tx.commit().await.unwrap();
        v
    }

    async fn exec(&self, sql: &str, id: Option<Uuid>) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).execute(&mut *tx).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        tx.commit().await.unwrap();
    }

    async fn secret(&self, entity: &str, id: Uuid, field: &str) -> Option<String> {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let v = self.comms.field(&self.k, &mut tx, self.tenant, entity, id, field).await.unwrap().map(|v| v.to_string());
        tx.commit().await.unwrap();
        v
    }

    async fn comm(&self, id: Uuid) -> Doc {
        let sys = Ctx::system(self.tenant, self.k.registry.schema(self.tenant).await.unwrap());
        self.k.get(&sys, "Communication", id, false).await.unwrap()
    }

    async fn notifications(&self, user: &Ctx, like: &str) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let n: i64 = sqlx::query_scalar("select count(*) from notification where tenant_id = $1 and user_id = $2 and title like $3")
            .bind(self.tenant)
            .bind(user.user)
            .bind(like)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        n
    }

    async fn maintenance(&self, imap: &FakeImap) {
        ferrum_app_comms::maintenance_with(&self.k, self.tenant, imap).await.expect("maintenance");
    }
}

/// A top-level header of a raw message, unfolded.
fn header(data: &str, name: &str) -> Option<String> {
    let head = data.split("\r\n\r\n").next().unwrap_or_default().replace("\r\n ", " ").replace("\r\n\t", " ");
    head.split("\r\n").find_map(|l| l.strip_prefix(&format!("{name}: ")).map(str::to_string))
}

fn parse(data: &str) -> ferrum_app_comms::inbound::ParsedMail {
    ferrum_app_comms::inbound::parse_mime(data.as_bytes()).expect("a parsable mail")
}

#[test]
fn comms_end_to_end() {
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let fallback = TestMailer::default();
    let (k, comms) = fresh_kernel(fallback.clone()).await;
    let tenant = k
        .create_tenant(NewTenant {
            slug: "acme".into(),
            name: "Acme Ltd".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            // Customers (and the Sales roles) are ERP's now: selling brings them, with what it needs.
            packages: vec!["core".into(), "selling".into(), "comms".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let session = k.login("acme", "admin@acme.test", PASSWORD).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("admin ctx");
    let mut users = HashMap::new();
    for (email, name, roles) in [
        ("mgr@acme.test", "Meera Manager", vec!["Comms Manager", "Comms User"]),
        ("alice@acme.test", "Alice Rao", vec!["Comms User", "Sales User"]),
        ("bob@acme.test", "Bob Shah", vec!["Comms User", "Sales User"]),
        ("carol@acme.test", "Carol Diaz", vec!["Comms User"]),
        ("dave@acme.test", "Dave Outsider", vec!["Sales User"]),
    ] {
        let roles: Vec<String> = roles.into_iter().map(String::from).collect();
        let id = k.create_user(&admin, email, name, Some(PASSWORD), &roles, false).await.expect("user");
        users.insert(email.split('@').next().unwrap().to_string(), k.load_ctx(tenant, id, None, "it".into()).await.unwrap());
    }
    let (mgr, alice, bob, carol, dave) = (&users["mgr"], &users["alice"], &users["bob"], &users["carol"], &users["dave"]);
    let t = T { k: k.clone(), tenant, comms: comms.clone() };
    let smtp = Smtp::default();
    let port = smtp.start().await;
    let imap = FakeImap::default();
    imap.0.lock().unwrap().validity = 7;

    // ───────────── settings and an account whose passwords are write-only ─────────────
    k.insert(mgr, "CommsSettings", obj(json!({"public_url": "https://erp.acme.test/", "max_send_attempts": 3}))).await.unwrap();
    // The mail domain's health is for managers, and says plainly that there is no domain to check yet.
    let health = t.ok(mgr, "GET", "/domain", &[], Value::Null).await;
    assert_eq!(health["domain"], Value::Null);
    assert!(health["hosted"].is_boolean(), "whether a hosted mail server is set up here: {health}");
    refused(t.call(Some(alice), "GET", "/domain", &[], Value::Null).await, "forbidden");
    let account = k
        .insert(
            mgr,
            "EmailAccount",
            obj(json!({
                "account_name": "Sales", "email_address": "sales@acme.test", "display_name": "Acme Sales", "default_outgoing": true,
                "smtp_host": "127.0.0.1", "smtp_port": port, "smtp_security": "None", "smtp_username": "sales@acme.test", "smtp_password": " s3cret pass ",
                "enable_incoming": true, "imap_host": "imap.acme.test", "imap_username": "sales", "imap_password": "imap-pass",
                "append_to": "Customer", "append_to_mapping": {"customer_name": "sender_name", "email": "sender"},
                "signature": "<p>-- <br>Acme Sales</p>",
            })),
        )
        .await
        .expect("account");
    let account_id = uid(&Value::Object(account.clone()));
    assert_eq!((account["smtp_password"].clone(), account["imap_password"].clone()), (json!(true), json!(true)), "secrets read as set, never as values");
    assert_eq!(t.secret("EmailAccount", account_id, "smtp_password").await.as_deref(), Some(" s3cret pass "), "kept exactly as typed");
    let leaks: i64 = t
        .scalar("select (select count(*) from audit_event where tenant_id = $1 and diff::text like '%s3cret%') + (select count(*) from outbox where tenant_id = $1 and payload::text like '%s3cret%') + (select count(*) from e_email_account where tenant_id = $1 and to_jsonb(e_email_account)::text like '%s3cret%' and id = $2) + (select count(*) from record_secret where tenant_id = $1 and to_jsonb(record_secret)::text like '%s3cret%')", Some(account_id))
        .await;
    assert_eq!(leaks, 0, "the password never reaches the record, the audit trail or the outbox");
    let reread = k.get(mgr, "EmailAccount", account_id, false).await.unwrap();
    assert_eq!(reread["smtp_password"], json!(true));
    refused(k.insert(alice, "EmailAccount", obj(json!({"account_name": "Mine", "email_address": "me@acme.test", "smtp_host": "x.test"}))).await, "forbidden");
    refused(
        k.insert(
            mgr,
            "EmailAccount",
            obj(json!({"account_name": "Second", "email_address": "two@acme.test", "smtp_host": "smtp.acme.test", "default_outgoing": true})),
        )
        .await,
        "invalid",
    );
    refused(
        k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Bad", "email_address": "bad@acme.test", "smtp_host": "https://smtp.acme.test"}))).await,
        "invalid",
    );
    refused(k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Bad2", "email_address": "bad2@acme.test", "smtp_host": "s.test", "append_to": "Customer", "append_to_mapping": {"nope": "subject"}}))).await, "invalid");
    // Saving without a password (or with the `true` read back) keeps the stored one.
    k.update(mgr, "EmailAccount", account_id, obj(json!({"display_name": "Acme Sales Team", "smtp_password": true})), None).await.unwrap();
    assert_eq!(t.secret("EmailAccount", account_id, "smtp_password").await.as_deref(), Some(" s3cret pass "));
    refused(k.update(mgr, "EmailAccount", account_id, obj(json!({"imap_password": null})), None).await, "invalid");

    // ───────────── templates: escaped values, missing fields render empty ─────────────
    k.insert(
        mgr,
        "EmailTemplate",
        obj(json!({"template_name": "Quote follow-up", "reference_entity": "Customer", "subject": "Quote for {{ doc.customer_name }}",
                   "body": "<p>Dear {{ doc.customer_name }},</p><p>[{{ doc.nonexistent }}{{ doc.missing.deeper }}]</p><p>Regards, {{ user.full_name }}</p>"})),
    )
    .await
    .unwrap();
    refused(k.insert(mgr, "EmailTemplate", obj(json!({"template_name": "Broken", "subject": "x", "body": "{% for %}"}))).await, "invalid");
    let customer = k.insert(alice, "Customer", obj(json!({"customer_name": "Globex <b>&</b> Co", "email": "buyer@globex.test"}))).await.unwrap();
    let cust = uid(&Value::Object(customer.clone()));
    let preview =
        t.ok(alice, "POST", "/templates/preview", &[], json!({"template": "Quote follow-up", "reference_entity": "Customer", "reference_id": cust})).await;
    assert_eq!(preview["subject"], json!("Quote for Globex <b>&</b> Co"));
    let html = preview["html"].as_str().unwrap();
    assert!(html.contains("Dear Globex &lt;b&gt;&amp;&lt;&#x2f;b&gt; Co,"), "{html}");
    assert!(html.contains("<p>[]</p>") && html.contains("Regards, Alice Rao"), "{html}");
    refused(
        t.call(Some(carol), "POST", "/templates/preview", &[], json!({"template": "Quote follow-up", "reference_entity": "Customer", "reference_id": cust}))
            .await,
        "forbidden",
    );

    // ───────────── sending from a record: exactly once, even when the event comes again ─────────────
    // Files come from the platform's uploads (/api/files), here attached to the customer.
    let blob = uid(&k.store_file(alice, Some(("Customer", cust)), "quote.pdf", "application/pdf", b"%PDF-1.4 quote").await.unwrap());
    let carols = uid(&k.store_file(carol, None, "private.txt", "text/plain", b"carol's").await.unwrap());
    let sent = t
        .ok(
            alice,
            "POST",
            "/send",
            &[],
            json!({"template": "Quote follow-up", "to": "Buyer <buyer@globex.test>", "cc": ["boss@globex.test"],
                                              "reference_entity": "Customer", "reference_id": cust, "attachments": [{"id": blob}]}),
        )
        .await;
    assert_eq!(sent["status"], json!("Queued"));
    assert_eq!(sent["email_account"], json!(account_id.to_string()));
    let first = uid(&sent);
    let message_id = sent["message_id"].as_str().unwrap().to_string();
    assert!(message_id.ends_with("@acme.test"));
    t.drain().await;
    assert_eq!(smtp.count(), 1);
    let mail = &smtp.mails()[0];
    assert_eq!(mail.to, vec!["buyer@globex.test", "boss@globex.test"]);
    assert_eq!(header(&mail.data, "Message-ID"), Some(format!("<{message_id}>")));
    assert!(smtp.0.lock().unwrap().logins.iter().any(|l| l == "|sales@acme.test| s3cret pass "), "SMTP login with the stored password");
    let parsed = parse(&mail.data);
    assert_eq!(parsed.subject, "Quote for Globex <b>&</b> Co");
    assert_eq!(parsed.from.as_ref().map(|f| f.1.as_str()), Some("sales@acme.test"));
    assert!(
        parsed.html.as_deref().unwrap().contains("Dear Globex &lt;b&gt;&amp;&lt;&#x2f;b&gt; Co") && parsed.html.as_deref().unwrap().contains("Acme Sales</p>")
    );
    assert_eq!(parsed.attachments.iter().map(|a| a.file_name.as_str()).collect::<Vec<_>>(), vec!["quote.pdf"]);
    let doc = t.comm(first).await;
    assert_eq!((doc["status"].clone(), doc["attempts"].clone()), (json!("Sent"), json!(1)));
    assert!(doc["sent_at"].is_string());
    // The outbox redelivers the creation event: nothing is sent twice.
    t.exec(
        "update outbox set processed_at = null, available_at = now() where tenant_id = $1 and record_id = $2 and topic = 'Communication.created'",
        Some(first),
    )
    .await;
    t.drain().await;
    assert_eq!(smtp.count(), 1, "a redelivered event does not send again");
    assert_eq!(t.comm(first).await["attempts"], json!(1));
    // Who may send: only on records they can read, and only with the comms roles.
    refused(
        t.call(
            Some(carol),
            "POST",
            "/send",
            &[],
            json!({"to": "x@y.test", "subject": "Hi", "content": "Hi", "reference_entity": "Customer", "reference_id": cust}),
        )
        .await,
        "forbidden",
    );
    refused(
        k.insert(
            carol,
            "Communication",
            obj(json!({"recipients": "x@y.test", "subject": "Hi", "content": "Hi", "reference_entity": "Customer", "reference_id": cust.to_string()})),
        )
        .await,
        "invalid",
    );
    refused(t.call(Some(dave), "POST", "/send", &[], json!({"to": "x@y.test", "subject": "Hi", "content": "Hi"})).await, "forbidden");
    refused(t.call(Some(alice), "POST", "/send", &[], json!({"to": "not an address", "subject": "Hi", "content": "Hi"})).await, "invalid");
    refused(t.call(Some(bob), "POST", "/send", &[], json!({"to": "x@y.test", "content": "Hi", "attachments": [{"id": carols}]})).await, "invalid");
    assert!(k.get(alice, "Communication", first, false).await.is_ok(), "her own mail, through the generic API too");
    // Sent mail is a record of what happened.
    refused(k.update(mgr, "Communication", first, obj(json!({"subject": "Changed"})), None).await, "invalid");
    k.update(mgr, "Communication", first, obj(json!({"seen": true})), None).await.expect("seen may change");

    // ───────────── timelines and attachments follow access to the record ─────────────
    let timeline = t.ok(bob, "GET", "/communications", &[("reference_entity", "Customer"), ("reference_id", &cust.to_string())], Value::Null).await;
    assert_eq!(timeline["communications"].as_array().unwrap().len(), 1);
    assert!(timeline["communications"][0]["content_html"].as_str().unwrap().contains("Dear Globex"));
    refused(
        t.call(Some(carol), "GET", "/communications", &[("reference_entity", "Customer"), ("reference_id", &cust.to_string())], Value::Null).await,
        "forbidden",
    );
    refused(t.call(Some(carol), "GET", &format!("/communications/{first}"), &[], Value::Null).await, "not found");
    refused(t.raw(t.request(Some(carol), "GET", &format!("/attachments/{blob}"), &[], vec![], "")).await, "not found");
    let file = t.raw(t.request(Some(bob), "GET", &format!("/attachments/{blob}"), &[], vec![], "")).await.unwrap();
    assert_eq!(file.body, b"%PDF-1.4 quote");
    assert!(k.read_file(carol, blob).await.is_err(), "the platform's own checks agree");
    assert!(file.headers.iter().any(|(k, v)| k == "content-disposition" && v.contains("quote.pdf")));
    assert_eq!(t.ok(alice, "GET", "/communications", &[("mine", "1")], Value::Null).await["communications"].as_array().unwrap().len(), 1);
    let accounts = t.ok(bob, "GET", "/accounts", &[], Value::Null).await;
    assert_eq!(accounts["accounts"][0]["email_address"], json!("sales@acme.test"));
    assert!(accounts["accounts"][0].get("smtp_password").is_none());

    // ───────────── inbound replies thread onto the record; duplicates are ignored ─────────────
    let hook = k.run_action(mgr, "EmailAccount", account_id, "rotate_inbound_token", json!({})).await.unwrap();
    let token = hook["token"].as_str().unwrap().to_string();
    assert_eq!(hook["url"], json!(format!("https://erp.acme.test/api/site/acme/comms/inbound/{token}")));
    let reply = format!(
        "From: Buyer <buyer@globex.test>\r\nTo: sales@acme.test\r\nSubject: Re: Quote for Globex\r\nMessage-ID: <reply-1@globex.test>\r\n\
         In-Reply-To: <{message_id}>\r\nReferences: <{message_id}>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
         --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nLooks good, please proceed.\r\n--b\r\nContent-Type: text/csv; name=\"po.csv\"\r\n\
         Content-Disposition: attachment; filename=\"po.csv\"\r\n\r\nitem,qty\r\nwidget,10\r\n--b--\r\n"
    );
    let post = |body: String, token: String| t.raw(t.request(None, "POST", &format!("/inbound/{token}"), &[], body.into_bytes(), "message/rfc822"));
    let r = post(reply.clone(), token.clone()).await.unwrap();
    assert_eq!(r.status, 202);
    let created: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(created["status"], json!("created"));
    let received = t.comm(uid(&created)).await;
    assert_eq!((received["direction"].clone(), received["status"].clone()), (json!("Received"), json!("Received")));
    assert_eq!((received["reference_entity"].clone(), received["reference_id"].clone()), (json!("Customer"), json!(cust.to_string())));
    assert_eq!(received["thread_key"], json!(message_id));
    assert_eq!(received["attachments"].as_array().unwrap().len(), 1);
    let files: Vec<String> = k.attachments(alice, "Customer", cust).await.unwrap().iter().map(|f| f["file_name"].as_str().unwrap().to_string()).collect();
    assert_eq!(files, vec!["quote.pdf", "po.csv"], "mail attachments are the record's attachments");
    let po = uid(&received["attachments"][0]);
    assert_eq!(t.raw(t.request(Some(bob), "GET", &format!("/attachments/{po}"), &[], vec![], "")).await.unwrap().body, b"item,qty\r\nwidget,10");
    refused(t.raw(t.request(Some(carol), "GET", &format!("/attachments/{po}"), &[], vec![], "")).await, "not found");
    refused(k.get(alice, "Communication", uid(&created), false).await, "not found");
    assert_eq!(t.notifications(alice, "Reply from Buyer%").await, 1, "the sender hears about the reply");
    let again: Value = serde_json::from_slice(&post(reply.clone(), token.clone()).await.unwrap().body).unwrap();
    assert_eq!((again["status"].clone(), again["id"].clone()), (json!("duplicate"), created["id"].clone()));
    assert_eq!(
        t.scalar::<i64>("select count(*) from e_communication where tenant_id = $1 and message_id = 'reply-1@globex.test' and $2::uuid is null", None).await,
        1
    );
    refused(post(reply.clone(), "x".repeat(43)).await, "not found");
    // A new thread creates the "append to" record; an auto-reply does not.
    let fresh =
        "From: \"Jane Doe\" <new@initech.test>\r\nTo: sales@acme.test\r\nSubject: Pricing?\r\nMessage-ID: <q-1@initech.test>\r\n\r\nWhat do widgets cost?\r\n";
    let r: Value = serde_json::from_slice(&post(fresh.into(), token.clone()).await.unwrap().body).unwrap();
    let lead = t.comm(uid(&r)).await;
    assert_eq!(lead["reference_entity"], json!("Customer"));
    let jane = k.get(&admin, "Customer", lead["reference_id"].as_str().unwrap().parse().unwrap(), false).await.unwrap();
    assert_eq!((jane["customer_name"].clone(), jane["email"].clone()), (json!("Jane Doe"), json!("new@initech.test")));
    let ooo = "From: robot@initech.test\r\nTo: sales@acme.test\r\nSubject: Out of office\r\nAuto-Submitted: auto-replied\r\nMessage-ID: <ooo-1@initech.test>\r\n\r\nAway.\r\n";
    let r: Value = serde_json::from_slice(&post(ooo.into(), token.clone()).await.unwrap().body).unwrap();
    assert_eq!(t.comm(uid(&r)).await["reference_entity"], Value::Null);
    // Bob replies in the thread: threading headers point at the customer's message.
    let answer = t.ok(bob, "POST", "/send", &[], json!({"reply_to": created["id"], "to": "buyer@globex.test", "content": "<p>Proceeding.</p>"})).await;
    assert_eq!((answer["subject"].clone(), answer["thread_key"].clone()), (json!("Re: Quote for Globex"), json!(message_id)), "no Re: Re:");
    assert_eq!(answer["reference_id"], json!(cust.to_string()));
    t.drain().await;
    let threaded = smtp.mails().last().unwrap().data.clone();
    assert_eq!(header(&threaded, "In-Reply-To").as_deref(), Some("<reply-1@globex.test>"));
    assert_eq!(header(&threaded, "References"), Some(format!("<{message_id}> <reply-1@globex.test>")));
    refused(t.call(Some(carol), "POST", "/send", &[], json!({"reply_to": created["id"], "to": "buyer@globex.test", "content": "x"})).await, "invalid");

    // ───────────── SMTP outages retry with backoff, then fail; permanent errors fail at once ─────────────
    let mails_before = smtp.count();
    smtp.set_mode(Mode::Transient);
    let flaky = uid(&t.ok(alice, "POST", "/send", &[], json!({"to": "buyer@globex.test", "subject": "Follow-up", "content": "Any news?"})).await);
    t.drain().await;
    let d = t.comm(flaky).await;
    assert_eq!((d["status"].clone(), d["attempts"].clone()), (json!("Queued"), json!(1)));
    assert!(d["error"].as_str().unwrap().contains("451"), "{d:?}");
    t.maintenance(&imap).await;
    assert_eq!(t.comm(flaky).await["attempts"], json!(1), "not due yet: backoff");
    // While the server is failing, new mail is left to maintenance instead of blocking the outbox.
    let waiting = uid(&t.ok(alice, "POST", "/send", &[], json!({"to": "buyer@globex.test", "subject": "Second", "content": "x"})).await);
    t.drain().await;
    assert_eq!((t.comm(waiting).await["status"].clone(), t.comm(waiting).await["attempts"].clone()), (json!("Queued"), json!(0)));
    for expected in [2, 3] {
        t.exec("update e_communication set next_attempt_at = now() - interval '1 second' where tenant_id = $1 and id = $2", Some(flaky)).await;
        t.maintenance(&imap).await;
        assert_eq!(t.comm(flaky).await["attempts"], json!(expected));
    }
    assert_eq!(t.comm(flaky).await["status"], json!("Failed"), "after max_send_attempts");
    assert_eq!(t.notifications(alice, "Email not delivered: Follow-up").await, 1);
    assert_eq!(smtp.count(), mails_before);
    smtp.set_mode(Mode::Accept);
    refused(t.call(Some(bob), "POST", &format!("/communications/{flaky}/retry"), &[], Value::Null).await, "not found");
    assert_eq!(t.ok(alice, "POST", &format!("/communications/{flaky}/retry"), &[], Value::Null).await["status"], json!("Queued"));
    t.drain().await;
    assert_eq!(t.comm(flaky).await["status"], json!("Sent"));
    assert_eq!(smtp.count(), mails_before + 1);
    // Maintenance picks up mail the sink left behind.
    t.exec("update e_communication set created_at = now() - interval '5 minutes' where tenant_id = $1 and id = $2", Some(waiting)).await;
    t.maintenance(&imap).await;
    assert_eq!(t.comm(waiting).await["status"], json!("Sent"));
    assert_eq!(smtp.count(), mails_before + 2);
    // The server takes a message and the replica sending it dies before it hears back (the outbox worker's future is
    // dropped there): the row stays Sending. Ten minutes on, maintenance does not send it again; it says it may have
    // been delivered, and tells its author, who can send it again.
    smtp.set_mode(Mode::Hang);
    let taken = smtp.0.lock().unwrap().taken.clone();
    let interrupted = uid(&t.ok(alice, "POST", "/send", &[], json!({"to": "buyer@globex.test", "subject": "Interrupted", "content": "x"})).await);
    tokio::select! {
        () = t.drain() => panic!("the server never answers this one"),
        () = taken.notified() => {}
    }
    smtp.set_mode(Mode::Accept);
    assert_eq!((t.comm(interrupted).await["status"].clone(), smtp.count()), (json!("Sending"), mails_before + 3));
    t.exec("update e_communication set updated_at = now() - interval '11 minutes' where tenant_id = $1 and id = $2", Some(interrupted)).await;
    t.maintenance(&imap).await;
    let d = t.comm(interrupted).await;
    assert_eq!((d["status"].clone(), smtp.count()), (json!("Failed"), mails_before + 3), "{d:?}");
    assert!(d["error"].as_str().unwrap_or_default().contains("may have been delivered"), "{d:?}");
    assert_eq!(t.notifications(alice, "Email not delivered: Interrupted").await, 1);
    // ───────────── extra headers: the unsubscribe pair goes out; nothing that could rewrite the mail ─────────────
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let bulk = |headers: Value| {
        obj(
            json!({"channel": "Email", "direction": "Sent", "purpose": "Marketing", "recipients": "news@globex.test", "subject": "Offer", "content": "<p>Hi</p>", "headers": headers}),
        )
    };
    let unsub = json!({"List-Unsubscribe": "<https://shop.test/u/abc>", "List-Unsubscribe-Post": "List-Unsubscribe=One-Click"});
    let with_headers = uid(&json!(k.insert(&sys, "Communication", bulk(unsub)).await.expect("a bulk mail with the unsubscribe headers")));
    t.drain().await;
    assert_eq!(t.comm(with_headers).await["status"], json!("Sent"));
    let raw = smtp.mails().last().unwrap().data.clone();
    assert_eq!(header(&raw, "List-Unsubscribe").as_deref(), Some("<https://shop.test/u/abc>"));
    assert_eq!(header(&raw, "List-Unsubscribe-Post").as_deref(), Some("List-Unsubscribe=One-Click"));
    for bad in [
        json!({"List-Unsubscribe": "<https://x.test/u>\r\nBcc: spy@evil.test"}),
        json!({"List-Unsubscribe": "<https://x.test/u>\nX-Y: z"}),
        json!({"Bcc": "spy@evil.test"}),
        json!({"From": "ceo@acme.test"}),
        json!({"Subject": "x"}),
        json!({"Content-Type": "text/plain"}),
        json!({"X-Ok: x\r\nBcc": "spy@evil.test"}),
        json!({"List-Id": "a".repeat(1000)}),
    ] {
        refused(k.insert(&sys, "Communication", bulk(bad.clone())).await, "invalid");
    }
    // Changed by the lead's instruction (comms-headers-fix): "the checks run for EVERY caller of the create, the system
    // included". The system gets the same allow-list as a person: X- names and Feedback-ID are no longer given, the rest are.
    assert!(
        k.insert(&sys, "Communication", bulk(json!({"Precedence": "bulk", "List-Id": "<news.acme.test>", "Auto-Submitted": "auto-generated"}))).await.is_ok(),
        "the listed bulk headers are allowed to the system too"
    );
    for unlisted in [json!({"X-Campaign": "spring"}), json!({"Feedback-ID": "c1:acme"})] {
        refused(k.insert(&sys, "Communication", bulk(unlisted)).await, "invalid");
    }
    // Changed by the lead's instruction (comms-headers): the record's create takes the allow-listed `headers` from anyone who
    // may create a communication, so a person's listed header is kept, and what is not listed is refused (tests/comms_it/headers.rs).
    let by_person = k.insert(alice, "Communication", bulk(json!({"List-Id": "<mine>"}))).await.expect("a listed header by a person");
    assert_eq!(by_person["headers"], json!({"List-Id": "<mine>"}));
    refused(k.insert(alice, "Communication", bulk(json!({"X-Mine": "x"}))).await, "invalid");
    smtp.set_mode(Mode::Permanent);
    let bounced = uid(&t.ok(alice, "POST", "/send", &[], json!({"to": "nobody@globex.test", "subject": "Hello", "content": "Hi"})).await);
    t.drain().await;
    let d = t.comm(bounced).await;
    assert_eq!((d["status"].clone(), d["attempts"].clone()), (json!("Failed"), json!(1)), "permanent errors are not retried");
    smtp.set_mode(Mode::Accept);
    // Without a default account the server's mailer delivers, once per recipient.
    k.update(mgr, "EmailAccount", account_id, obj(json!({"default_outgoing": false})), None).await.unwrap();
    let plain = uid(&t.ok(alice, "POST", "/send", &[], json!({"to": "a@globex.test", "cc": "b@globex.test", "subject": "Via server", "content": "x"})).await);
    t.drain().await;
    assert_eq!(t.comm(plain).await["status"], json!("Sent"));
    assert_eq!(fallback.0.lock().unwrap().iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), vec!["a@globex.test", "b@globex.test"]);
    // The server's mailer cannot carry headers: the mail still goes (and the log says the headers did not).
    let headed = uid(&json!(k.insert(&sys, "Communication", bulk(json!({"List-Id": "<news.acme.test>"}))).await.unwrap()));
    t.drain().await;
    assert_eq!(t.comm(headed).await["status"], json!("Sent"));
    k.update(mgr, "EmailAccount", account_id, obj(json!({"default_outgoing": true})), None).await.unwrap();

    // ───────────── consent, asked as each message goes (FEO-015) ─────────────
    // Marketing to Pat and to Bo, and a notice to Pat, wait; Pat withdraws their consent to marketing.
    let queue = |to: &'static str, subject: &'static str, purpose: &'static str| {
        let k = k.clone();
        let alice = alice.clone();
        async move {
            let d = k
                .insert(
                    &alice,
                    "Communication",
                    obj(json!({"channel": "Email", "direction": "Sent", "recipients": to, "subject": subject, "content": "<p>x</p>", "purpose": purpose})),
                )
                .await
                .unwrap();
            uid(&Value::Object(d))
        }
    };
    let offer_pat = queue("pat@globex.test", "Spring offer", "Marketing").await;
    let offer_both = queue("pat@globex.test, bo@globex.test", "Summer offer", "Marketing").await;
    let notice_pat = queue("pat@globex.test", "Your order shipped", "Transactional").await;
    k.record_consent(mgr, "pat@globex.test", ferrum_kernel::retention::Purpose::Marketing, false, "Unsubscribed from a newsletter").await.expect("withdrawn");
    t.drain().await;
    let pat_offer = t.comm(offer_pat).await;
    assert_eq!(pat_offer["status"], json!("Withheld"), "{pat_offer:?}");
    assert!(pat_offer["error"].as_str().is_some_and(|e| e.contains("pat@globex.test")), "says who");
    assert_eq!(t.comm(offer_both).await["status"], json!("Sent"), "to Bo, leaving Pat out");
    assert_eq!(t.comm(notice_pat).await["status"], json!("Sent"), "a transactional message does not ask");
    // Their consent again, and the withheld offer retried: it goes.
    k.record_consent(mgr, "pat@globex.test", ferrum_kernel::retention::Purpose::Marketing, true, "Subscribed again").await.unwrap();
    k.run_action(mgr, "Communication", offer_pat, "retry", json!({})).await.expect("retried");
    t.drain().await;
    assert_eq!(t.comm(offer_pat).await["status"], json!("Sent"));

    // ───────────── IMAP polling with a fake mailbox ─────────────
    let inline = |uid: u32, mid: &str, body: &str| {
        (uid, format!("From: Partner <p@partner.test>\r\nTo: sales@acme.test\r\nSubject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe_{uid}?=\r\nMessage-ID: <{mid}>\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/alternative; boundary=\"a\"\r\n\r\n--a\r\nContent-Type: text/plain\r\n\r\n{body}\r\n--a\r\nContent-Type: text/html\r\n\r\n<p>{body}</p>\r\n--a--\r\n").into_bytes())
    };
    // The maintenance rounds above polled the empty mailbox once already (interval: 5 minutes).
    assert_eq!(imap.0.lock().unwrap().connects, 1);
    imap.0.lock().unwrap().messages = vec![inline(3, "m3@partner.test", "Hello three"), inline(5, "m5@partner.test", "Hello five")];
    let due = "update e_email_account set last_polled_at = now() - interval '1 hour' where tenant_id = $1 and id = $2";
    t.exec(due, Some(account_id)).await;
    t.maintenance(&imap).await;
    let polled = k.get(mgr, "EmailAccount", account_id, false).await.unwrap();
    assert_eq!((polled["last_uid"].clone(), polled["uid_validity"].clone(), polled["last_poll_error"].clone()), (json!(5), json!(7), Value::Null));
    assert_eq!(imap.0.lock().unwrap().passwords, vec!["imap-pass", "imap-pass"]);
    let m3: Value =
        t.scalar("select to_jsonb(c) from e_communication c where tenant_id = $1 and message_id = 'm3@partner.test' and $2::uuid is null", None).await;
    assert_eq!(m3["subject"], json!("Grüße 3"));
    assert_eq!(m3["text_content"].as_str().map(str::trim), Some("Hello three"));
    // Not due again until the poll interval passes.
    t.maintenance(&imap).await;
    assert_eq!(imap.0.lock().unwrap().connects, 2);
    imap.0.lock().unwrap().messages.push((6, reply.clone().into_bytes()));
    t.exec(due, Some(account_id)).await;
    t.maintenance(&imap).await;
    assert_eq!(k.get(mgr, "EmailAccount", account_id, false).await.unwrap()["last_uid"], json!(6), "the webhook's message came again: skipped");
    let count = "select count(*) from e_communication where tenant_id = $1 and direction = 'Received' and $2::uuid is null";
    let received_before: i64 = t.scalar(count, None).await;
    imap.0.lock().unwrap().validity = 8;
    t.exec(due, Some(account_id)).await;
    t.maintenance(&imap).await;
    assert_eq!(k.get(mgr, "EmailAccount", account_id, false).await.unwrap()["uid_validity"], json!(8));
    assert_eq!(t.scalar::<i64>(count, None).await, received_before, "a new UIDVALIDITY rereads the folder without duplicates");

    // ───────────── email groups: an address is in a group once ─────────────
    let customers = uid(&Value::Object(k.insert(mgr, "EmailGroup", obj(json!({"group_name": "Customers"}))).await.unwrap()));
    k.insert(mgr, "EmailGroupMember", obj(json!({"email_group": customers, "email": "a@x.test"}))).await.unwrap();
    refused(k.insert(mgr, "EmailGroupMember", obj(json!({"email_group": customers, "email": "a@x.test"}))).await, "conflict");

    // ───────────── chat: private channels stay invisible to non-members ─────────────
    let mut live = sqlx::postgres::PgListener::connect_with(&k.db.pool).await.unwrap();
    live.listen(ferrum_kernel::notify::LIVE_CHANNEL).await.unwrap();
    let deals =
        t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "deals", "type": "Private", "topic": "Big ones", "members": ["bob@acme.test"]})).await;
    let deals_id = uid(&deals);
    assert_eq!(deals["role"], json!("Owner"));
    // Who is about: a session of theirs that made a request in the last ten minutes, and only that.
    // Bob signs in in a browser now (a session of his); Alice's requests here carry none.
    let bob_signed_in = k.login("acme", "bob@acme.test", PASSWORD).await.expect("Bob signs in");
    k.open_session(&bob_signed_in, Duration::from_secs(3600), "it", "127.0.0.1", None).await.expect("Bob's browser");
    let about = |v: &Value| -> Vec<(String, bool)> {
        v["members"].as_array().unwrap().iter().map(|m| (m["email"].as_str().unwrap().to_string(), m["active"] == json!(true))).collect()
    };
    let view = t.ok(alice, "GET", &format!("/chat/channels/{deals_id}"), &[], Value::Null).await;
    assert_eq!(about(&view), vec![("alice@acme.test".to_string(), false), ("bob@acme.test".to_string(), true)]);
    assert!(view["members"][1].get("last_seen_at").is_none(), "never when");
    t.exec("update user_session set last_seen_at = now() - interval '30 minutes' where tenant_id = $1 and $2::uuid is null", None).await;
    let view = t.ok(alice, "GET", &format!("/chat/channels/{deals_id}"), &[], Value::Null).await;
    assert_eq!(about(&view), vec![("alice@acme.test".to_string(), false), ("bob@acme.test".to_string(), false)], "away after ten minutes");
    t.exec("update user_session set last_seen_at = now() where tenant_id = $1 and $2::uuid is null", None).await;
    refused(t.call(Some(bob), "POST", "/chat/channels", &[], json!({"name": "deals"})).await, "conflict");
    refused(t.call(Some(alice), "POST", "/chat/channels", &[], json!({"name": "ghosts", "type": "Private", "members": ["nobody@acme.test"]})).await, "invalid");
    let general = uid(&t.ok(carol, "POST", "/chat/channels", &[], json!({"name": "general"})).await);
    let hello =
        t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "Hi <@bob@acme.test>, check the **Globex** deal"})).await;
    let hello_id = uid(&hello);
    assert_eq!(hello["mentions"], json!(["bob@acme.test"]));
    let mut pushes = Vec::new();
    while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), live.recv()).await {
        pushes.push(serde_json::from_str::<Value>(n.payload()).unwrap());
    }
    let chat_push_to = |who: &Ctx| {
        pushes.iter().any(|p| p["user"] == json!(who.user) && p["push"]["kind"] == json!("chat") && p["push"]["data"]["message"] == json!(hello_id))
    };
    assert!(chat_push_to(bob) && chat_push_to(alice) && !chat_push_to(carol), "{pushes:?}");
    assert_eq!(t.notifications(bob, "Alice Rao mentioned you in #deals").await, 1);
    let carol_channels = t.ok(carol, "GET", "/chat/channels", &[("include", "public")], Value::Null).await;
    assert!(carol_channels["channels"].as_array().unwrap().iter().all(|c| c["id"] != json!(deals_id)));
    for (method, path, body) in [
        ("GET", format!("/chat/channels/{deals_id}"), Value::Null),
        ("GET", format!("/chat/channels/{deals_id}/messages"), Value::Null),
        ("POST", format!("/chat/channels/{deals_id}/messages"), json!({"body": "let me in"})),
        ("POST", format!("/chat/channels/{deals_id}/join"), Value::Null),
        ("POST", format!("/chat/channels/{deals_id}/read"), Value::Null),
        ("PATCH", format!("/chat/messages/{hello_id}"), json!({"body": "hacked"})),
        ("DELETE", format!("/chat/messages/{hello_id}"), Value::Null),
    ] {
        refused(t.call(Some(carol), method, &path, &[], body).await, "not found");
    }
    assert!(t.ok(carol, "GET", "/chat/search", &[("q", "Globex")], Value::Null).await["messages"].as_array().unwrap().is_empty());
    assert_eq!(t.ok(bob, "GET", "/chat/search", &[("q", "globex")], Value::Null).await["messages"].as_array().unwrap().len(), 1);
    // A Comms User reads the messages of their own channels only: another channel's is not there for her (comms-2).
    refused(k.get(carol, "ChatMessage", hello_id, false).await, "not found");
    let unread = |v: &Value, id: Uuid| v["channels"].as_array().unwrap().iter().find(|c| c["id"] == json!(id)).map(|c| c["unread"].clone());
    assert_eq!(unread(&t.ok(bob, "GET", "/chat/channels", &[], Value::Null).await, deals_id), Some(json!(1)));
    t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/read"), &[], Value::Null).await;
    assert_eq!(unread(&t.ok(bob, "GET", "/chat/channels", &[], Value::Null).await, deals_id), Some(json!(0)));
    // Direct conversations are unique per pair.
    let d1 = uid(&t.ok(alice, "POST", "/chat/direct", &[], json!({"user": "bob@acme.test"})).await);
    let d2 = t.ok(bob, "POST", "/chat/direct", &[], json!({"user": "ALICE@acme.test"})).await;
    assert_eq!(uid(&d2), d1);
    assert_eq!(d2["title"], json!("Alice Rao"));
    refused(t.call(Some(alice), "POST", "/chat/direct", &[], json!({"user": "alice@acme.test"})).await, "invalid");
    t.ok(alice, "POST", &format!("/chat/channels/{d1}/messages"), &[], json!({"body": "psst"})).await;
    refused(t.call(Some(carol), "GET", &format!("/chat/channels/{d1}/messages"), &[], Value::Null).await, "not found");
    // Only the sender edits; the sender, a channel owner or a chat admin deletes.
    let bobs = uid(&t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "On it", "parent": hello_id})).await);
    refused(t.call(Some(alice), "PATCH", &format!("/chat/messages/{bobs}"), &[], json!({"body": "Edited by alice"})).await, "forbidden");
    let edited = t.ok(bob, "PATCH", &format!("/chat/messages/{bobs}"), &[], json!({"body": "On it now"})).await;
    assert!(edited["edited_at"].is_string());
    let thread = t.ok(alice, "GET", &format!("/chat/channels/{deals_id}/messages"), &[("thread", &hello_id.to_string())], Value::Null).await;
    assert_eq!(thread["messages"][0]["body"], json!("On it now"));
    let top = t.ok(alice, "GET", &format!("/chat/channels/{deals_id}/messages"), &[], Value::Null).await;
    assert_eq!((top["messages"].as_array().unwrap().len(), top["messages"][0]["reply_count"].clone()), (1, json!(1)));
    t.ok(alice, "DELETE", &format!("/chat/messages/{bobs}"), &[], Value::Null).await;
    let thread = t.ok(bob, "GET", &format!("/chat/channels/{deals_id}/messages"), &[("thread", &hello_id.to_string())], Value::Null).await;
    assert_eq!((thread["messages"][0]["deleted"].clone(), thread["messages"][0]["body"].clone()), (json!(true), json!("")));
    refused(t.call(Some(bob), "DELETE", &format!("/chat/messages/{hello_id}"), &[], Value::Null).await, "forbidden");
    // Files in chat follow channel membership, and go with a deleted message.
    let plan = uid(&k.store_file(alice, None, "plan.png", "image/png", b"PNG plan").await.unwrap());
    let with_file = t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "the plan", "attachments": [{"id": plan}]})).await;
    assert_eq!(with_file["attachments"][0]["file_name"], json!("plan.png"));
    let fetch = |who: &Ctx| t.raw(t.request(Some(who), "GET", &format!("/attachments/{plan}"), &[], vec![], ""));
    assert_eq!(fetch(bob).await.unwrap().body, b"PNG plan");
    refused(fetch(carol).await, "not found");
    // A member reads his channel's messages, so the platform's file route gives him the file too; nobody else.
    assert_eq!(k.read_file(bob, plan).await.unwrap().2, b"PNG plan");
    assert!(k.read_file(carol, plan).await.is_err(), "not a member");
    // Someone who cannot read the file cannot attach it anywhere (a member may: he reads it already).
    refused(
        t.call(Some(carol), "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": "again", "attachments": [{"id": plan}]})).await,
        "invalid",
    );
    t.ok(alice, "DELETE", &format!("/chat/messages/{}", uid(&with_file)), &[], Value::Null).await;
    refused(fetch(bob).await, "not found");
    refused(t.call(Some(alice), "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "x".repeat(4097)})).await, "invalid");
    // Public channels: readable by all chat users, posting after joining; pages by cursor.
    for i in 0..3 {
        t.ok(carol, "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": format!("note {i}")})).await;
    }
    let page1 = t.ok(bob, "GET", &format!("/chat/channels/{general}/messages"), &[("limit", "2")], Value::Null).await;
    assert_eq!(page1["messages"][0]["body"], json!("note 2"));
    let cursor = page1["next_cursor"].as_str().unwrap().to_string();
    let page2 = t.ok(bob, "GET", &format!("/chat/channels/{general}/messages"), &[("limit", "2"), ("cursor", &cursor)], Value::Null).await;
    assert_eq!(
        (page2["messages"].as_array().unwrap().len(), page2["messages"][0]["body"].clone(), page2["next_cursor"].clone()),
        (1, json!("note 0"), Value::Null)
    );
    refused(t.call(Some(bob), "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": "hi"})).await, "forbidden");
    t.ok(bob, "POST", &format!("/chat/channels/{general}/join"), &[], Value::Null).await;
    t.ok(bob, "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": "hi all"})).await;
    refused(t.call(Some(dave), "GET", "/chat/channels", &[], Value::Null).await, "forbidden");

    // ───────────── chat: who is told, what is unread, who may post, finding a message ─────────────
    let counts = |v: &Value, id: Uuid, key: &str| v["channels"].as_array().unwrap().iter().find(|c| c["id"] == json!(id)).map(|c| c[key].clone());
    let list = async |who: &Ctx| t.ok(who, "GET", "/chat/channels", &[], Value::Null).await;
    // A direct message tells the other person, and a reply tells the people of the thread, not its writer.
    assert_eq!(t.notifications(bob, "Alice Rao sent you a message").await, 1);
    assert_eq!(t.notifications(alice, "Bob Shah replied in a thread in #deals").await, 1);
    assert_eq!(t.notifications(alice, "Alice Rao%").await, 0, "nobody is told of their own messages");
    // Joining starts from now: the history is not a count of unread.
    t.ok(mgr, "POST", &format!("/chat/channels/{general}/join"), &[], Value::Null).await;
    assert_eq!(counts(&list(mgr).await, general, "unread"), Some(json!(0)));
    t.ok(carol, "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": "welcome, Meera"})).await;
    assert_eq!(counts(&list(mgr).await, general, "unread"), Some(json!(1)));
    assert_eq!(t.notifications(mgr, "Carol Diaz in #general").await, 0, "a channel tells only those who chose to hear everything");
    t.ok(mgr, "PUT", &format!("/chat/channels/{general}/notify"), &[], json!({"level": "All"})).await;
    t.ok(carol, "POST", &format!("/chat/channels/{general}/messages"), &[], json!({"body": "second"})).await;
    assert_eq!(t.notifications(mgr, "Carol Diaz in #general").await, 1);
    refused(t.call(Some(mgr), "PUT", &format!("/chat/channels/{general}/notify"), &[], json!({"level": "Loud"})).await, "invalid");
    refused(t.call(Some(carol), "PUT", &format!("/chat/channels/{deals_id}/notify"), &[], json!({"level": "All"})).await, "not found");
    // Replies in a thread alice started are hers to read; a mention counts apart.
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/read"), &[], Value::Null).await;
    assert_eq!(counts(&list(alice).await, deals_id, "unread"), Some(json!(0)));
    t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "Ready", "parent": hello_id})).await;
    let ping = uid(&t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "ping <@alice@acme.test>"})).await);
    let l = list(alice).await;
    assert_eq!((counts(&l, deals_id, "unread"), counts(&l, deals_id, "unread_mentions")), (Some(json!(2)), Some(json!(1))));
    assert_eq!(t.notifications(alice, "Bob Shah mentioned you in #deals").await, 1);
    // Mark unread from a message, and everything read at once.
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/read"), &[], Value::Null).await;
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/read"), &[], json!({"unread_from": ping})).await;
    let l = list(alice).await;
    assert_eq!((counts(&l, deals_id, "unread"), counts(&l, deals_id, "unread_mentions")), (Some(json!(1)), Some(json!(1))));
    assert_eq!(t.ok(alice, "POST", "/chat/read-all", &[], Value::Null).await["channels"], json!(2));
    assert_eq!(counts(&list(alice).await, deals_id, "unread"), Some(json!(0)));
    // Who may post: owners only starts posts; members still reply.
    let owners = t.ok(alice, "PATCH", &format!("/chat/channels/{deals_id}"), &[], json!({"post_policy": "Owners"})).await;
    assert_eq!(owners["post_policy"], json!("Owners"));
    refused(t.call(Some(bob), "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "announce"})).await, "forbidden");
    t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "a reply", "parent": hello_id})).await;
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "announcement"})).await;
    refused(t.call(Some(bob), "PATCH", &format!("/chat/channels/{deals_id}"), &[], json!({"post_policy": "Members"})).await, "forbidden");
    t.ok(alice, "PATCH", &format!("/chat/channels/{deals_id}"), &[], json!({"post_policy": "Members"})).await;
    // Owners: promote, demote, and never none.
    let role = |c: &Value, who: &str| c["members"].as_array().unwrap().iter().find(|m| m["email"] == json!(who)).map(|m| m["role"].clone());
    let promoted = t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/members"), &[], json!({"promote": ["bob@acme.test"]})).await;
    assert_eq!((role(&promoted, "bob@acme.test"), role(&promoted, "alice@acme.test")), (Some(json!("Owner")), Some(json!("Owner"))));
    let demoted = t.ok(bob, "POST", &format!("/chat/channels/{deals_id}/members"), &[], json!({"demote": ["alice@acme.test"]})).await;
    assert_eq!(role(&demoted, "alice@acme.test"), Some(json!("Member")));
    refused(t.call(Some(bob), "POST", &format!("/chat/channels/{deals_id}/members"), &[], json!({"demote": ["bob@acme.test"]})).await, "invalid");
    refused(t.call(Some(alice), "POST", &format!("/chat/channels/{deals_id}/members"), &[], json!({"add": ["mgr@acme.test"]})).await, "forbidden");
    // Muted, a channel stays quiet except for a mention by name.
    t.ok(bob, "PUT", &format!("/chat/channels/{deals_id}/notify"), &[], json!({"level": "Nothing"})).await;
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "late reply", "parent": hello_id})).await;
    assert_eq!(t.notifications(bob, "Alice Rao replied in a thread in #deals").await, 0);
    t.ok(alice, "POST", &format!("/chat/channels/{deals_id}/messages"), &[], json!({"body": "but <@bob@acme.test>, you"})).await;
    assert_eq!(t.notifications(bob, "Alice Rao mentioned you in #deals").await, 2);
    // A message is found in its place, and a channel searched on its own.
    let all = t.ok(bob, "GET", &format!("/chat/channels/{general}/messages"), &[("limit", "50")], Value::Null).await;
    let note = |n: &str| uid(all["messages"].as_array().unwrap().iter().find(|m| m["body"] == json!(n)).unwrap());
    let window = t.ok(bob, "GET", &format!("/chat/channels/{general}/messages"), &[("around", &note("note 1").to_string()), ("limit", "2")], Value::Null).await;
    let bodies: Vec<&str> = window["messages"].as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(
        (bodies, window["newer"].clone(), window["target"]["body"].clone(), window["next_cursor"].clone()),
        (vec!["note 2", "note 1", "note 0"], json!(true), json!("note 1"), Value::Null)
    );
    refused(t.call(Some(carol), "GET", &format!("/chat/channels/{deals_id}/messages"), &[("around", &hello_id.to_string())], Value::Null).await, "not found");
    refused(t.call(Some(bob), "GET", &format!("/chat/channels/{general}/messages"), &[("around", &hello_id.to_string())], Value::Null).await, "not found");
    assert_eq!(t.ok(bob, "GET", &format!("/chat/messages/{ping}"), &[], Value::Null).await["body"], json!("ping <@alice@acme.test>"));
    refused(t.call(Some(carol), "GET", &format!("/chat/messages/{ping}"), &[], Value::Null).await, "not found");
    let found = async |q: &str, channel: Uuid| t.ok(bob, "GET", "/chat/search", &[("q", q), ("channel", &channel.to_string())], Value::Null).await;
    assert_eq!(found("note", general).await["messages"].as_array().unwrap().len(), 3);
    assert!(found("note", deals_id).await["messages"].as_array().unwrap().is_empty());
    let hit = found("Ready", deals_id).await;
    assert_eq!(hit["results"][0]["url"], json!(format!("/chat/{deals_id}?m={}", hit["messages"][0]["id"].as_str().unwrap())));

    // ───────────── calendar: invitations, privacy, RSVP, free/busy, reminders once, feeds ─────────────
    let soon = chrono::Utc::now() + chrono::Duration::minutes(10);
    let iso = |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mails_before = smtp.count();
    let event = k
        .insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Partner sync; Q4, plans", "starts_at": iso(soon), "ends_at": iso(soon + chrono::Duration::minutes(30)),
                        "timezone": "Asia/Kolkata", "recurrence": "freq=weekly;count=4", "location": "Room 4",
                        "attendees": [{"email": "bob@acme.test"}, {"email": "guest@partner.test", "attendee_name": "Guest, External"}],
                        "reminders": [{"minutes_before": 15}]})),
        )
        .await
        .expect("event");
    let event_id = uid(&Value::Object(event.clone()));
    assert_eq!((event["owner"].clone(), event["recurrence"].clone()), (json!("alice@acme.test"), json!("FREQ=WEEKLY;COUNT=4")));
    assert_eq!(event["attendees"][0]["attendee_name"], json!("Bob Shah"));
    assert_eq!(t.notifications(bob, "Invitation: Partner sync%").await, 1);
    t.drain().await;
    assert_eq!(smtp.count(), mails_before + 1, "only the outside guest is mailed");
    let invite = smtp.mails().last().unwrap().clone();
    assert_eq!(invite.to, vec!["guest@partner.test"]);
    assert!(invite.data.contains("text/calendar; charset=utf-8; method=REQUEST"));
    let invitation = parse(&invite.data);
    let ics_part = invitation.attachments.iter().find(|a| a.file_name == "invite.ics").expect("invite.ics");
    let ics = ferrum_app_comms::ics::parse(std::str::from_utf8(&ics_part.data).unwrap()).unwrap();
    assert_eq!(ics.method.as_deref(), Some("REQUEST"));
    assert_eq!(ics.events[0].summary, "Partner sync; Q4, plans");
    assert_eq!(ics.events[0].rrule.as_deref(), Some("FREQ=WEEKLY;COUNT=4"));
    refused(
        k.insert(alice, "CalendarEvent", obj(json!({"subject": "Bad", "starts_at": iso(soon), "ends_at": iso(soon), "recurrence": "FREQ=HOURLY"}))).await,
        "invalid",
    );
    refused(
        k.insert(alice, "CalendarEvent", obj(json!({"subject": "Bad", "starts_at": iso(soon), "ends_at": iso(soon - chrono::Duration::hours(1))}))).await,
        "invalid",
    );
    let window = [("from", iso(soon - chrono::Duration::days(1))), ("to", iso(soon + chrono::Duration::days(30)))];
    let window: Vec<(&str, &str)> = window.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let bobs_calendar = t.ok(bob, "GET", "/calendar/events", &window, Value::Null).await;
    assert_eq!(bobs_calendar["occurrences"].as_array().unwrap().len(), 4, "a weekly COUNT=4 series");
    assert_eq!(bobs_calendar["occurrences"][1]["my_response"], json!("Needs Action"));
    assert!(t.ok(carol, "GET", "/calendar/events", &window, Value::Null).await["occurrences"].as_array().unwrap().is_empty(), "private event");
    refused(k.get(carol, "CalendarEvent", event_id, false).await, "not found");
    assert!(k.get(bob, "CalendarEvent", event_id, false).await.is_ok(), "attendees may read it");
    refused(k.update(bob, "CalendarEvent", event_id, obj(json!({"subject": "Mine now"})), None).await, "forbidden");
    refused(k.delete(bob, "CalendarEvent", event_id, None).await, "forbidden");
    let busy = t
        .ok(
            carol,
            "POST",
            "/calendar/freebusy",
            &[],
            json!({"users": ["alice@acme.test", "bob@acme.test", "carol@acme.test"], "from": window[0].1, "to": window[1].1}),
        )
        .await;
    assert_eq!(busy["busy"]["alice@acme.test"].as_array().unwrap().len(), 4);
    assert_eq!(busy["busy"]["bob@acme.test"].as_array().unwrap().len(), 4);
    assert!(busy["busy"]["carol@acme.test"].as_array().unwrap().is_empty());
    assert!(busy["busy"]["alice@acme.test"][0].get("subject").is_none(), "no details in free/busy");
    // An event being edited does not count against its own time.
    let without = t
        .ok(
            alice,
            "POST",
            "/calendar/freebusy",
            &[],
            json!({"users": ["alice@acme.test", "bob@acme.test"], "from": window[0].1, "to": window[1].1, "exclude": event_id}),
        )
        .await;
    assert!(without["busy"]["alice@acme.test"].as_array().unwrap().is_empty() && without["busy"]["bob@acme.test"].as_array().unwrap().is_empty());
    // Home's My work: the invitation Bob has not answered, its next occurrence, opening in Calendar.
    let waiting = t.ok(bob, "GET", "/calendar/invitations", &[], Value::Null).await;
    let items = waiting["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "one per series: {waiting}");
    assert_eq!(items[0]["title"], json!("Partner sync; Q4, plans"));
    assert!(items[0]["url"].as_str().unwrap().starts_with(&format!("/calendar/?event={event_id}&at=")), "{waiting}");
    assert!(items[0]["subtitle"].as_str().unwrap().ends_with("from Alice Rao"), "{waiting}");
    assert!(t.ok(alice, "GET", "/calendar/invitations", &[], Value::Null).await["items"].as_array().unwrap().is_empty(), "the organizer has nothing to answer");
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    let kinds: Vec<String> =
        sqlx::query_scalar("select kind from notification where tenant_id = $1 and user_id = $2 and title like 'Invitation: Partner sync%'")
            .bind(t.tenant)
            .bind(bob.user)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(kinds, vec!["comms.invitation".to_string()], "a kind people can choose for");
    assert_eq!(t.ok(bob, "POST", &format!("/calendar/events/{event_id}/rsvp"), &[], json!({"response": "Accepted"})).await["response"], json!("Accepted"));
    assert_eq!(t.notifications(alice, "Bob Shah accepted: Partner sync%").await, 1);
    assert!(t.ok(bob, "GET", "/calendar/invitations", &[], Value::Null).await["items"].as_array().unwrap().is_empty(), "answered");
    refused(t.call(Some(carol), "POST", &format!("/calendar/events/{event_id}/rsvp"), &[], json!({"response": "Accepted"})).await, "not found");
    let mails_after_rsvp = smtp.count();
    t.drain().await;
    assert_eq!(smtp.count(), mails_after_rsvp, "an RSVP sends no new invitations");
    // The first occurrence starts in 10 minutes and has a 15-minute reminder: it fires, once.
    t.maintenance(&imap).await;
    assert_eq!((t.notifications(alice, "Reminder: Partner sync%").await, t.notifications(bob, "Reminder: Partner sync%").await), (1, 1));
    t.maintenance(&imap).await;
    assert_eq!((t.notifications(alice, "Reminder: Partner sync%").await, t.notifications(bob, "Reminder: Partner sync%").await), (1, 1), "reminders fire once");
    // A public event shows on everyone's calendar.
    let town_hall = k.insert(mgr, "CalendarEvent", obj(json!({"subject": "Town hall", "starts_at": iso(soon + chrono::Duration::days(2)), "ends_at": iso(soon + chrono::Duration::days(2) + chrono::Duration::hours(1)), "visibility": "Public"})))
        .await
        .unwrap();
    let town_hall = uid(&Value::Object(town_hall));
    assert_eq!(t.ok(carol, "GET", "/calendar/events", &window, Value::Null).await["occurrences"].as_array().unwrap().len(), 1);
    // A personal ICS feed by secret URL; rotating it retires the old one.
    let feed = t.ok(alice, "POST", "/calendar/feed", &[], Value::Null).await;
    let token = feed["token"].as_str().unwrap().to_string();
    assert_eq!(feed["url"], json!(format!("https://erp.acme.test/api/site/acme/comms/calendar/{token}.ics")));
    let get_feed = |token: String| t.raw(t.request(None, "GET", &format!("/calendar/{token}.ics"), &[], vec![], ""));
    let ics_feed = get_feed(token.clone()).await.unwrap();
    assert_eq!(ics_feed.content_type, "text/calendar; charset=utf-8");
    let text = String::from_utf8(ics_feed.body).unwrap();
    assert!(text.contains("SUMMARY:Partner sync\\; Q4\\, plans\r\n") && text.contains("RRULE:FREQ=WEEKLY;COUNT=4\r\n") && text.contains("TRIGGER:-PT15M"));
    assert!(text.split("\r\n").all(|l| l.len() <= 75));
    assert!(!text.contains("Town hall"), "the feed is my calendar, not the public ones");
    let rotated = t.ok(alice, "POST", "/calendar/feed", &[], Value::Null).await["token"].as_str().unwrap().to_string();
    refused(get_feed(token).await, "not found");
    assert_eq!(get_feed(rotated).await.unwrap().status, 200);
    refused(get_feed("x".repeat(43)).await, "not found");
    // Import: created once, updated on the next import of the same UIDs.
    let file = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ext-1@example.com\r\nSUMMARY:Dentist\r\nDTSTART;TZID=Europe/Berlin:20261120T100000\r\nDTEND;TZID=Europe/Berlin:20261120T110000\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:ext-2@example.com\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261226\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let import = |body: &str| t.raw(t.request(Some(carol), "POST", "/calendar/import", &[], body.as_bytes().to_vec(), "text/calendar"));
    let r: Value = serde_json::from_slice(&import(file).await.unwrap().body).unwrap();
    assert_eq!((r["created"].clone(), r["updated"].clone()), (json!(2), json!(0)), "{r}");
    let r: Value = serde_json::from_slice(&import(file).await.unwrap().body).unwrap();
    assert_eq!((r["created"].clone(), r["updated"].clone()), (json!(0), json!(2)), "{r}");
    let dentist: String = t.scalar("select to_char(starts_at at time zone 'UTC', 'HH24:MI') from e_calendar_event where tenant_id = $1 and ical_uid = 'ext-1@example.com' and $2::uuid is null", None).await;
    assert_eq!(dentist, "09:00", "10:00 in Berlin in November is 09:00 UTC");

    // ───────────── meetings: who may join the call of a channel, an event or a room ─────────────
    let join = |who: &Ctx, kind: &str, id: Uuid| {
        let (t, who, path) = (&t, who.clone(), format!("/meet/{kind}/{id}/token"));
        async move { t.call(Some(&who), "POST", &path, &[], Value::Null).await }
    };
    assert_eq!(t.ok(carol, "GET", "/meet", &[], Value::Null).await, json!({"available": false, "recordings": false}));
    refused(join(alice, "channel", deals_id).await, "invalid");
    // SAFETY: this test is the only one in its process.
    unsafe { std::env::set_var("FERRUM_MEET_URL", "wss://meet.acme.test/") };
    // LiveKit's key and secret as the operator gives them (`PUT /api/operator/secrets/comms/<name>`): bound to the meeting
    // server's host; the secret is never revealed.
    let operator = |name: &'static str, value: &'static str, hosts: &[&str]| {
        let (k, comms) = (k.clone(), comms.clone());
        let rule = Rule { reveal: name == "meet.key", hosts: hosts.iter().map(|h| h.to_string()).collect(), ..Default::default() };
        async move { comms.set(&k, Scope::Installation, name, New::Value(Zeroizing::new(value.as_bytes().to_vec())), rule).await.unwrap() }
    };
    assert_eq!(t.ok(carol, "GET", "/meet", &[], Value::Null).await, json!({"available": false, "recordings": false}), "an address alone is not enough");
    operator("meet.key", "APIacme", &["meet.acme.test"]).await;
    operator("meet.secret", "a-secret-only-livekit-and-ferrum-know", &["meet.acme.test"]).await;
    assert_eq!(t.ok(carol, "GET", "/meet", &[], Value::Null).await, json!({"available": true, "recordings": false}));
    assert!(comms.reveal(&k, Scope::Installation, "meet.secret").await.is_err(), "the secret signs; nobody reads it");
    let pass = join(bob, "channel", deals_id).await.unwrap();
    assert_eq!((pass["url"].clone(), pass["title"].clone()), (json!("wss://meet.acme.test"), json!("#deals")));
    let claims = |pass: &Value| -> Value {
        let body = pass["token"].as_str().unwrap().split('.').nth(1).unwrap();
        serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
    };
    let room_of = |kind: &str, id: Uuid| json!(format!("{}-{kind}-{}", t.tenant.simple(), id.simple()));
    assert_eq!((claims(&pass)["video"]["room"].clone(), claims(&pass)["name"].clone()), (room_of("channel", deals_id), json!("Bob Shah")));
    assert_ne!(claims(&pass)["sub"], claims(&join(bob, "channel", deals_id).await.unwrap())["sub"], "each joining is its own participant");
    refused(join(carol, "channel", deals_id).await, "not found");
    assert_eq!(join(carol, "channel", general).await.unwrap()["title"], json!("#general"), "a public channel's call is open to all");
    assert_eq!(join(alice, "channel", d1).await.unwrap()["title"], json!("Bob Shah"), "a direct call is named after the other person");
    let bobs = join(bob, "event", event_id).await.unwrap();
    assert_eq!((bobs["title"].clone(), claims(&bobs)["video"]["room"].clone()), (json!("Partner sync; Q4, plans"), room_of("event", event_id)));
    refused(join(carol, "event", event_id).await, "not found");
    assert_eq!(join(carol, "event", town_hall).await.unwrap()["title"], json!("Town hall"), "a public event's call is open to all");
    let room = t.ok(alice, "POST", "/meet/rooms", &[], json!({"title": "  Quick chat  "})).await;
    assert_eq!(room["title"], json!("Quick chat"));
    assert_eq!(join(carol, "room", uid(&room)).await.unwrap()["title"], json!("Quick chat"), "a room admits anyone in the workspace with its link");
    assert_eq!(t.ok(alice, "POST", "/meet/rooms", &[], json!({})).await["title"], json!("Meeting"));
    refused(join(carol, "room", Uuid::new_v4()).await, "not found");
    refused(join(carol, "space", uid(&room)).await, "not found");
    refused(t.call(Some(dave), "POST", "/meet/rooms", &[], json!({})).await, "forbidden");

    // Captions are each person's own, kept as the meeting's transcript for whoever may join it.
    let said = format!("/meet/channel/{deals_id}/transcript");
    t.ok(bob, "POST", &said, &[], json!({"segment": "s1", "text": "  Shall we start?  "})).await;
    t.ok(alice, "POST", &said, &[], json!({"segment": "s1", "text": "Yes"})).await;
    t.ok(bob, "POST", &said, &[], json!({"segment": "s1", "text": "Shall we start now?"})).await;
    refused(t.call(Some(carol), "POST", &said, &[], json!({"segment": "s2", "text": "Hello"})).await, "not found");
    refused(t.call(Some(bob), "POST", &said, &[], json!({"segment": "../s", "text": "Hello"})).await, "invalid");
    refused(t.call(Some(bob), "POST", &said, &[], json!({"segment": "s3", "text": "   "})).await, "invalid");
    let heard = t.ok(alice, "GET", &said, &[], Value::Null).await["segments"].clone();
    let mut lines: Vec<(String, String)> =
        heard.as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap().into(), s["text"].as_str().unwrap().into())).collect();
    lines.sort();
    assert_eq!(
        lines,
        [("Alice Rao".to_string(), "Yes".to_string()), ("Bob Shah".into(), "Shall we start now?".into())],
        "each person's own segment, the last words standing"
    );
    refused(t.call(Some(carol), "GET", &said, &[], Value::Null).await, "not found");

    // Recordings through LiveKit Egress, where the operator runs it.
    let room_id = uid(&room);
    let recs = format!("/meet/room/{room_id}/recordings");
    refused(t.call(Some(alice), "POST", &recs, &[], Value::Null).await, "invalid");
    let livekit = Egress::start().await;
    // SAFETY: this test is the only one in its process.
    unsafe {
        std::env::set_var("FERRUM_MEET_API_URL", &livekit.url);
        std::env::set_var("FERRUM_MEET_RECORDINGS", "true");
    }
    // The server API's host is not one the secret signs for until the operator says so.
    let r = join(bob, "channel", deals_id).await;
    assert!(format!("{r:?}").contains("may not sign for 127.0.0.1"), "{r:?}");
    operator("meet.secret", "a-secret-only-livekit-and-ferrum-know", &["meet.acme.test", "127.0.0.1"]).await;
    assert_eq!(t.ok(carol, "GET", "/meet", &[], Value::Null).await, json!({"available": true, "recordings": true}));
    livekit.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    refused(
        t.call(Some(carol), "POST", &recs, &[], Value::Null).await.map_err(|e| match e {
            Error::Unavailable(m) => Error::Invalid(m),
            other => other,
        }),
        "invalid",
    );
    livekit.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    let rec = t.ok(carol, "POST", &recs, &[], Value::Null).await;
    assert_eq!((rec["status"].as_str(), rec["ended_at"].is_null()), (Some("EGRESS_STARTING"), true), "{rec}");
    refused(t.call(Some(alice), "POST", &recs, &[], Value::Null).await, "conflict");
    let (path, auth, body) = livekit.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(path, "/twirp/livekit.Egress/StartRoomCompositeEgress");
    assert_eq!(body["room_name"], room_of("room", room_id));
    assert!(body["file_outputs"][0]["filepath"].as_str().unwrap().starts_with(&format!("ferrum/{}/", t.tenant.simple())), "{body}");
    let grant = claims(&json!({"token": auth.trim_start_matches("Bearer ")}));
    assert_eq!((grant["iss"].clone(), grant["video"].clone()), (json!("APIacme"), json!({"roomRecord": true})));
    let listed = t.ok(alice, "GET", &recs, &[], Value::Null).await["recordings"].clone();
    assert_eq!(listed[0]["status"], "EGRESS_ACTIVE", "asked of LiveKit while it runs");
    let stopped = t.ok(alice, "POST", &format!("{recs}/{}/stop", uid(&rec)), &[], Value::Null).await;
    assert_eq!((stopped["status"].as_str(), stopped["ended_at"].is_null()), (Some("EGRESS_ENDING"), true), "{stopped}");
    let listed = t.ok(carol, "GET", &recs, &[], Value::Null).await["recordings"].clone();
    assert_eq!((listed[0]["status"].as_str(), listed[0]["location"].as_str()), (Some("EGRESS_COMPLETE"), Some("s3://meetings/one.mp4")));
    assert!(!listed[0]["ended_at"].is_null());
    let calls = livekit.calls.lock().unwrap().len();
    t.ok(carol, "GET", &recs, &[], Value::Null).await;
    assert_eq!(livekit.calls.lock().unwrap().len(), calls, "a finished recording is not asked about again");
    refused(t.call(Some(alice), "POST", &format!("/meet/room/{}/recordings", Uuid::new_v4()), &[], Value::Null).await, "not found");

    // Guests. An outside guest of an event with a meeting here gets their own link in the invitation.
    let soon_iso = |d: i64| (chrono::Utc::now() + chrono::Duration::days(d)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let review = uid(&Value::Object(
        k.insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Supplier review", "starts_at": soon_iso(1), "ends_at": soon_iso(1),
                    "attendees": [{"email": "pat@partner.test", "attendee_name": "Pat Lee"}, {"email": "bob@acme.test"}]})),
        )
        .await
        .unwrap(),
    ));
    k.update(alice, "CalendarEvent", review, obj(json!({"meeting_link": format!("https://erp.acme.test/meet/event/{review}")})), None).await.unwrap();
    t.drain().await;
    let invitation: String = t
        .scalar("select content from e_communication where tenant_id = $1 and reference_id = $2::text and recipients like '%pat@partner.test%' order by created_at desc limit 1", Some(review))
        .await;
    let link = regex::Regex::new(r"https://erp\.acme\.test/meet/guest/acme/(e\.[A-Za-z0-9._-]+)").unwrap();
    let pats = link.captures(&invitation).unwrap_or_else(|| panic!("a guest link in {invitation}"))[1].to_string();
    let guest = |body: Value| t.call(None, "POST", "/meet/guest", &[], body);
    let pass = guest(json!({"token": pats})).await.unwrap();
    assert_eq!((pass["title"].clone(), claims(&pass)["name"].clone()), (json!("Supplier review"), json!("Pat Lee (guest)")));
    assert_eq!(claims(&pass)["video"]["room"], room_of("event", review), "the guest joins the colleagues' meeting");
    let mut forged = pats.clone();
    forged.replace_range(forged.len() - 1.., if pats.ends_with('0') { "1" } else { "0" });
    refused(guest(json!({"token": forged})).await, "not found");
    let parts: Vec<&str> = pats.split('.').collect();
    let eve = format!("e.{}.{}.{}", parts[1], base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("eve@partner.test"), parts[3]);
    refused(guest(json!({"token": eve})).await, "not found");
    // Answering from the invitation: its link carries the answer, needs no account, and is the guest's alone.
    let answer_link = regex::Regex::new(r"https://erp\.acme\.test/calendar/rsvp/acme/(r\.[A-Za-z0-9._-]+)\?r=yes").unwrap();
    let answer_token = answer_link.captures(&invitation).unwrap_or_else(|| panic!("an answer link in {invitation}"))[1].to_string();
    let info = t.call(None, "GET", "/rsvp", &[("token", &answer_token)], Value::Null).await.unwrap();
    assert_eq!(
        (info["subject"].clone(), info["guest"]["name"].clone(), info["response"].clone()),
        (json!("Supplier review"), json!("Pat Lee"), json!("Needs Action"))
    );
    let mut forged_answer = answer_token.clone();
    forged_answer.replace_range(forged_answer.len() - 1.., if answer_token.ends_with('0') { "1" } else { "0" });
    refused(t.call(None, "GET", "/rsvp", &[("token", &forged_answer)], Value::Null).await, "invalid");
    refused(t.call(None, "POST", "/rsvp", &[], json!({"token": forged_answer, "response": "Accepted"})).await, "invalid");
    refused(t.call(None, "POST", "/rsvp", &[], json!({"token": answer_token, "response": "Maybe"})).await, "invalid");
    let said = t.call(None, "POST", "/rsvp", &[], json!({"token": answer_token, "response": "Tentative", "note": "Can I bring a colleague?"})).await.unwrap();
    assert_eq!(said["response"], json!("Tentative"));
    let seen = t.ok(alice, "GET", &format!("/calendar/events/{review}"), &[], Value::Null).await;
    let pat = seen["attendees"].as_array().unwrap().iter().find(|a| a["email"] == json!("pat@partner.test")).unwrap();
    assert_eq!((pat["response"].clone(), pat["comment"].clone()), (json!("Tentative"), json!("Can I bring a colleague?")));
    assert_eq!(t.notifications(alice, "Pat Lee might attend: Supplier review").await, 1);
    // A colleague sees who is invited and what they answered, not the notes the organizer was given.
    let bobs_view = t.ok(bob, "GET", &format!("/calendar/events/{review}"), &[], Value::Null).await;
    assert_eq!(bobs_view["attendees"].as_array().unwrap().len(), 2);
    assert!(bobs_view["attendees"].as_array().unwrap().iter().all(|a| a["comment"].is_null()));
    assert_eq!(bobs_view["attendees"][0]["response"], json!("Tentative"));
    refused(t.call(Some(carol), "GET", &format!("/calendar/events/{review}"), &[], Value::Null).await, "not found");
    // Colleagues add a note to their answers too.
    t.ok(bob, "POST", &format!("/calendar/events/{review}/rsvp"), &[], json!({"response": "Accepted", "note": "Yes, with the contract"})).await;
    let seen = t.ok(alice, "GET", &format!("/calendar/events/{review}"), &[], Value::Null).await;
    let bobs = seen["attendees"].as_array().unwrap().iter().find(|a| a["email"] == json!("bob@acme.test")).unwrap();
    assert_eq!((bobs["response"].clone(), bobs["comment"].clone()), (json!("Accepted"), json!("Yes, with the contract")));
    // Removing the guest from the event stops their link.
    k.update(alice, "CalendarEvent", review, obj(json!({"attendees": [{"email": "bob@acme.test"}]})), None).await.unwrap();
    refused(guest(json!({"token": pats})).await, "not found");

    // A room's guest link: anyone with it, by the name they type; a new link retires the old one.
    let shared = uid(&t.ok(alice, "POST", "/meet/rooms", &[], json!({"title": "Vendor demo"})).await);
    assert_eq!(join(carol, "room", shared).await.unwrap()["guest_path"], Value::Null);
    let path = t.ok(alice, "POST", &format!("/meet/room/{shared}/guest-link"), &[], Value::Null).await["guest_path"].as_str().unwrap().to_string();
    assert!(path.starts_with(&format!("/meet/guest/acme/r.{}.", shared.simple())), "{path}");
    assert_eq!(join(carol, "room", shared).await.unwrap()["guest_path"], json!(path), "people in the room can share it");
    let room_link = path.rsplit('/').next().unwrap().to_string();
    refused(guest(json!({"token": room_link})).await, "invalid");
    let sam = guest(json!({"token": room_link, "name": "  Sam  "})).await.unwrap();
    assert_eq!((sam["title"].clone(), claims(&sam)["name"].clone()), (json!("Vendor demo"), json!("Sam (guest)")));
    assert!(claims(&sam)["sub"].as_str().unwrap().starts_with("guest."));
    let renewed = t.ok(alice, "POST", &format!("/meet/room/{shared}/guest-link"), &[], Value::Null).await["guest_path"].as_str().unwrap().to_string();
    assert_ne!(renewed, path);
    refused(guest(json!({"token": room_link, "name": "Sam"})).await, "not found");
    // The room keeps the link's key sealed (src/keys.rs): reading the meetings does not give it, and what is kept is not
    // a key anyone can present, to this build or to the one before.
    let renewed_link = renewed.rsplit('/').next().unwrap().to_string();
    let renewed_key = renewed_link.rsplit('.').next().unwrap().to_string();
    let kept: String = t.scalar("select guest_key from comms_meeting where tenant_id = $1 and id = $2", Some(shared)).await;
    assert!(kept.starts_with("fv1.") && !kept.contains(&renewed_key), "{kept}");
    refused(guest(json!({"token": format!("r.{}.{kept}", shared.simple()), "name": "Sam"})).await, "not found");
    // Nothing anyone reads in the database signs a guest's link either: no value of Comms' rooms signs Pat's. (A secret
    // field's value, such as the key that signs event guests' links, is the vault's: its table keeps no copy.)
    let readable: Vec<String> = {
        let mut tx = k.db.system_tx().await.unwrap();
        sqlx::query_scalar("select guest_key from comms_meeting where guest_key is not null").fetch_all(&mut *tx).await.unwrap()
    };
    assert!(!readable.is_empty(), "{readable:?}");
    let pat_claim = format!("meet-guest|{review}|pat@partner.test");
    for key in readable.iter().flat_map(|v| [Some(v.as_bytes().to_vec()), hex::decode(v).ok()]).flatten() {
        use hmac::Mac;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
        mac.update(pat_claim.as_bytes());
        let signature = hex::encode(&mac.finalize().into_bytes()[..16]);
        let token = format!("e.{}.{}.{signature}", review.simple(), base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("pat@partner.test"));
        assert_ne!(token, pats, "a value read from the database signs Pat's link");
    }
    // Copied to another room, it opens nothing there.
    let elsewhere = uid(&t.ok(alice, "POST", "/meet/rooms", &[], json!({"title": "Elsewhere"})).await);
    t.exec(&format!("update comms_meeting set guest_key = '{kept}' where tenant_id = $1 and id = $2"), Some(elsewhere)).await;
    refused(guest(json!({"token": format!("r.{}.{renewed_key}", elsewhere.simple()), "name": "Sam"})).await, "not found");
    assert_eq!(join(carol, "room", elsewhere).await.unwrap()["guest_path"], Value::Null, "nor is it shown there");
    // A replica whose vault is closed refuses a new link, a guest, and people in the room too (LiveKit's secret is the
    // vault's), plainly. Nothing is kept another way.
    {
        let db = Db::connect(DbConfig { url: db_url(), max_connections: 4, ..Default::default() }).await.expect("connect");
        let closed = Kernel::boot(db, catalog(), HookRegistry::default(), KernelSettings::default(), None).await.expect("it starts with the vault closed");
        let site = k.hooks.site("comms").expect("comms site").clone();
        let on = |ctx: Option<&Ctx>, path: String, body: Value| {
            t.request(ctx, "POST", &path, &[], if body.is_null() { vec![] } else { body.to_string().into_bytes() }, "application/json")
        };
        let vault_closed = "Comms cannot reach the operator's secrets right now: the vault is unavailable";
        for (req, what, says) in [
            (
                on(Some(alice), format!("/meet/room/{shared}/guest-link"), Value::Null),
                "a new link",
                "Comms cannot make or open guest links right now: its keys are unavailable",
            ),
            (on(None, "/meet/guest".into(), json!({"token": renewed_link, "name": "Sam"})), "a guest", vault_closed),
            (on(Some(carol), format!("/meet/room/{shared}/token"), Value::Null), "someone in the room", vault_closed),
        ] {
            let e = site.handle(&closed, req).await.expect_err(what);
            assert_eq!(e.to_string(), says, "{what}");
        }
        assert_eq!(t.scalar::<String>("select guest_key from comms_meeting where tenant_id = $1 and id = $2", Some(shared)).await, kept, "unchanged");
    }
    // Nor in a sandbox of the workspace (a copy under another id, marked as the platform marks one): what a room keeps is
    // sealed for its own workspace.
    let copy = k
        .create_tenant(NewTenant {
            slug: "acme-try".into(),
            name: "Acme (sandbox)".into(),
            admin_email: "admin@acme.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["core".into(), "comms".into()],
            settings: None,
        })
        .await
        .expect("a workspace for the copy");
    {
        let mut tx = k.db.system_tx().await.unwrap();
        for q in [
            "alter table tenant disable trigger tenant_sandbox_kept",
            "update tenant set sandbox_of = $1, sandbox_from = 'here', sandbox_until = current_date + 30 where id = $2",
            "alter table tenant enable trigger tenant_sandbox_kept",
            "insert into comms_meeting (tenant_id, id, title, guest_key) select $2, id, title, guest_key from comms_meeting where tenant_id = $1",
        ] {
            sqlx::query(q).bind(t.tenant).bind(copy).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
    let sealed_in_copy = SiteRequest {
        tenant: copy,
        ..t.request(
            None,
            "POST",
            "/meet/guest",
            &[],
            json!({"token": format!("r.{}.{renewed_key}", elsewhere.simple()), "name": "Sam"}).to_string().into_bytes(),
            "application/json",
        )
    };
    refused(k.hooks.site("comms").unwrap().handle(&k, sealed_in_copy).await, "not found");
    assert_eq!(t.ok(alice, "DELETE", &format!("/meet/room/{shared}/guest-link"), &[], Value::Null).await["guest_path"], Value::Null);
    refused(guest(json!({"token": renewed.rsplit('/').next().unwrap(), "name": "Sam"})).await, "not found");
    refused(guest(json!({"token": "x.y"})).await, "not found");
    t.drain().await;

    // Cancelling tells the guest (iCalendar CANCEL) and the colleague.
    let cancel_before = smtp.count();
    k.update(alice, "CalendarEvent", event_id, obj(json!({"status": "Cancelled"})), None).await.unwrap();
    t.drain().await;
    assert_eq!(smtp.count(), cancel_before + 1);
    assert!(smtp.mails().last().unwrap().data.contains("method=CANCEL"));
    assert_eq!(t.notifications(bob, "Cancelled: Partner sync%").await, 1);
    refused(join(bob, "event", event_id).await, "invalid");
    livekit.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    app_meetings(&t, &users, &livekit).await;
    record_meetings::record_meetings(&t, &users, &livekit).await;
    meet_hosts(&t, &users, &livekit).await;
    meet_rooms::meet_lobby(&t, &users).await;
    meet_rooms::meet_breakouts(&t, &users, &livekit).await;
    // ───────────── LiveKit's key and secret from Comms' vault ─────────────
    let signed_with = |token: &str, secret: &str| {
        use hmac::Mac;
        let (unsigned, signature) = token.rsplit_once('.').unwrap();
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(unsigned.as_bytes());
        mac.verify_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature).unwrap()).is_ok()
    };
    let pass = join(bob, "channel", deals_id).await.unwrap();
    assert!(signed_with(pass["token"].as_str().unwrap(), "a-secret-only-livekit-and-ferrum-know"), "signed by the vault");
    // SAFETY: as above.
    unsafe { std::env::remove_var("FERRUM_MEET_URL") };
    // The address as the settings table gives it; a new secret the operator gives takes over at once.
    let stored = |url: &str| ferrum_kernel::env::set([("FERRUM_MEET_URL".to_string(), Some(url.to_string()))].into());
    stored("wss://meet.acme.test/");
    operator("meet.secret", "another-secret-of-the-vault", &["meet.acme.test", "127.0.0.1"]).await;
    let pass = join(bob, "channel", deals_id).await.unwrap();
    assert_eq!(pass["url"], "wss://meet.acme.test", "the stored address reaches Comms");
    assert!(signed_with(pass["token"].as_str().unwrap(), "another-secret-of-the-vault"), "signed by the vault");
    let claims: Value =
        serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(pass["token"].as_str().unwrap().split('.').nth(1).unwrap()).unwrap())
            .unwrap();
    assert_eq!(claims["iss"], "APIacme", "the vault's key names it");
    // A changed row, seen at once: nothing is signed for a host the secret was not given for.
    stored("wss://elsewhere.test");
    let r = join(bob, "channel", deals_id).await;
    assert!(format!("{r:?}").contains("may not sign for elsewhere.test"), "{r:?}");
    ferrum_kernel::env::set(HashMap::new());
    // Nothing plain in any table, the vault's included.
    for secret in ["a-secret-only-livekit-and-ferrum-know", "another-secret-of-the-vault"] {
        assert_eq!(plain_anywhere(&k, secret).await, Vec::<String>::new(), "a secret is plain in a table");
    }
    for name in ["meet.key", "meet.secret"] {
        comms.remove(&k, Scope::Installation, name).await.unwrap();
    }
    let none = |r: Result<ferrum_app_comms::meetings::Meeting, ferrum_app_comms::meetings::MeetingError>| {
        assert!(matches!(r, Err(ferrum_app_comms::meetings::MeetingError::NotConfigured)), "{r:?}");
    };
    none(ferrum_app_comms::meetings::create(&k, tenant, new_meeting(Uuid::new_v4(), alice.user)).await);
    assert!(matches!(ferrum_app_comms::meetings::available(&k, tenant).await, Err(ferrum_app_comms::meetings::MeetingError::NotConfigured)));
    record_meetings::record_meetings_without_a_server(&t, &users).await;

    // ───────────── reports ─────────────
    let report = |ctx: &Ctx, name: &str| {
        let ctx = ctx.clone();
        let k = k.clone();
        let name = name.to_string();
        async move { ferrum_domain::reports::run(&k, &ctx, &name, &HashMap::new()).await }
    };
    let activity = report(mgr, "email_activity").await.unwrap();
    let totals = &activity["totals"];
    // Sent: the quote, Bob's reply, the retried follow-up, the one left to maintenance, the
    // server-mailer one, the invitation and its cancellation, and Pat's invitation, its update with
    // her meeting link and her cancellation, and with consent: the summer offer to Bo, the notice to Pat
    // and the offer retried once Pat consented again; received: the reply, Jane, the auto-reply and two
    // polled mails, and the two bulk mails with headers (one through the account, one the server's mailer);
    // failed: the bounce, the two bulk mails the header checks left queued when the server refused them, and the one
    // interrupted while sending (a withheld email is neither).
    assert_eq!((totals["sent"].clone(), totals["received"].clone(), totals["failed"].clone()), (json!(15), json!(5), json!(4)), "{activity}");
    let chats = report(&admin, "chat_activity").await.unwrap();
    assert!(chats["rows"].as_array().unwrap().iter().any(|r| r["channel"] == json!("#general") && r["messages"] == json!(6)), "{chats}");
    // A member's report counts the channels she is in, and no other (comms-2: members read their own channels).
    let hers = report(alice, "chat_activity").await.unwrap();
    for row in hers["rows"].as_array().unwrap() {
        let id: Uuid = row["channel_id"].as_str().unwrap().parse().unwrap();
        let member: bool = t
            .scalar("select exists (select 1 from e_chat_channel__members where tenant_id = $1 and parent_id = $2 and member = 'alice@acme.test')", Some(id))
            .await;
        assert!(member, "{row}");
    }
    assert!(hers["rows"].as_array().unwrap().len() < chats["rows"].as_array().unwrap().len(), "{hers}");
    refused(report(dave, "chat_activity").await, "forbidden");

    // Nothing is left in the outbox that failed.
    let dead: i64 = t.scalar("select count(*) from outbox where tenant_id = $1 and (dead or last_error is not null) and $2::uuid is null", None).await;
    assert_eq!(dead, 0);

    calendar_apps(&t, &users).await;
    calendar_sharing(&t, &admin, &users).await;
    calendar_delegates(&t, &admin, &users).await;
    calendar_subscriptions(&t, &users).await;
    calendar_proposals(&t, &users, &smtp).await;
    calendar_rooms(&t, &users).await;
    chat_retention(&t, &admin, &users).await;
    chat_reactions_and_pins(&t, &admin, &users).await;
    chat_groups(&t, &users).await;
    chat_status(&t, &admin, &users).await;
    interapp_mail(&t, &users).await;
    headers::mail_headers(&t, &users, &smtp).await;
    headers::mail_importance(&t, &users, &smtp).await;
    headers::mail_headers_as_the_system(&t).await;
    chat_previews(&t, &users).await;
    chat_webhooks(&t, &users).await;
    hosted_mail(&t, &admin, &users, &imap).await;

    // What meetings keep of a person, in Comms' own table: in their copy, and gone with their erasure,
    // the meeting keeping the others' words (FEO-016).
    let copy = t.k.personal_data(&admin, "bob@acme.test").await.unwrap();
    let kept = copy["apps"].as_array().unwrap().iter().find(|a| a["app"] == json!("comms")).expect("Comms says what it keeps").clone();
    assert_eq!(kept["held"]["segments"][0]["text"], json!("Shall we start now?"), "{copy}");
    let done = t.k.erase_personal_data(&admin, "bob@acme.test", "Request 9").await.unwrap();
    assert_eq!(done["apps"], json!([{"app": "comms", "erased": 1}, {"app": "comms", "erased": 2}]), "{done}");
    assert_eq!(
        t.scalar::<i64>("select count(*) from comms_attendance where tenant_id = $1 and name = 'Bob Shah' and ($2::uuid is null or true)", None).await,
        0,
        "their times in meetings of other apps went with them"
    );
    let heard = t.ok(alice, "GET", &format!("/meet/channel/{deals_id}/transcript"), &[], Value::Null).await["segments"].clone();
    let names: Vec<&str> = heard.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Alice Rao"], "the meeting keeps the others' words");
    app_inbound(&t, &admin, &users, &smtp).await;
    mail_sockets(&t, mgr, &smtp, port).await;
    mail_out::mail_out(&t, &users, &smtp).await;
    tasks::calendar_tasks(&t, &admin, &users).await;
    holidays::holiday_calendars(&t, &users).await;
    chat_ops::chat_routes(&t, &users).await;
    agent::agent_classes(&t, &admin).await;
    spam::account_spam(&t, &users).await;

    // ───────────── the email report's days are the workspace's ─────────────
    // No clock is set: the workspace moves to a zone whose day is not UTC's now (Pago Pago before 10:00 UTC, Kiritimati
    // after, as the platform's own suites do). Every mail of this scenario is of today: the default period ends on the
    // workspace's today and shows them all on that day.
    let before = report(mgr, "email_activity").await.unwrap()["totals"].clone();
    use chrono::Timelike;
    let zone = if chrono::Utc::now().hour() < 10 { "Pacific/Pago_Pago" } else { "Pacific/Kiritimati" };
    k.update_tenant_settings(&admin, &obj(json!({"timezone": zone}))).await.expect("the workspace's zone");
    let mgr = k.load_ctx(tenant, mgr.user, None, "it".into()).await.expect("ctx");
    assert_ne!(mgr.today(), chrono::Utc::now().date_naive(), "{zone}'s day is not UTC's");
    let today = json!(mgr.today().to_string());
    let activity = report(&mgr, "email_activity").await.unwrap();
    assert_eq!((&activity["meta"]["to_date"], &activity["totals"]), (&today, &before), "{activity}");
    assert!(activity["rows"].as_array().unwrap().iter().all(|r| r["day"] == today), "each on the workspace's day: {activity}");
}

/// A thread is never lost with its first message: deleting a first message through the kernel (as the retention
/// engine does) is refused while it has replies, so replies go only by their own delete. A retention rule on chat is
/// the platform's, for administrators, and its preview reaches only the channel it names.
async fn chat_retention(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    let (k, alice, bob) = (&t.k, &users["alice"], &users["bob"]);
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    let kept = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "kept", "type": "Private", "members": ["bob@acme.test"]})).await);
    let post = |channel: Uuid, body: &'static str, parent: Option<Uuid>| async move {
        uid(&t.ok(alice, "POST", &format!("/chat/channels/{channel}/messages"), &[], json!({"body": body, "parent": parent})).await)
    };
    let count =
        |channel: Uuid| async move { t.scalar::<i64>("select count(*) from e_chat_message where tenant_id = $1 and channel = $2", Some(channel)).await };

    // a_thread_keeps_its_replies_when_its_first_message_is_deleted
    let first = post(kept, "the plan", None).await;
    let (r1, r2) = (post(kept, "agreed", Some(first)).await, post(kept, "me too", Some(first)).await);
    refused(k.delete(&sys, "ChatMessage", first, None).await, "conflict");
    assert_eq!(count(kept).await, 3, "the first message and both replies remain");

    // a_reply_is_deleted_alone
    k.delete(&sys, "ChatMessage", r1, None).await.unwrap();
    assert_eq!(count(kept).await, 2, "the first message and the other reply remain");

    // a_first_message_goes_once_its_replies_are_gone
    k.delete(&sys, "ChatMessage", r2, None).await.unwrap();
    k.delete(&sys, "ChatMessage", first, None).await.unwrap();
    assert_eq!(count(kept).await, 0);

    // a_channel_still_deletes_with_its_threads
    let gone = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "gone", "type": "Private", "members": ["bob@acme.test"]})).await);
    let top = post(gone, "a thread", None).await;
    post(gone, "its reply", Some(top)).await;
    k.delete(admin, "ChatChannel", gone, None).await.unwrap();
    assert_eq!(count(gone).await, 0, "the channel's threads go with it");

    // a_retention_rule_on_chat_is_accepted_and_previews
    let other = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "other", "type": "Private", "members": ["bob@acme.test"]})).await);
    for channel in [kept, other] {
        post(channel, "old news", None).await;
        post(channel, "fresh news", None).await;
    }
    t.exec("update e_chat_message set posted_at = now() - interval '40 days' where tenant_id = $1 and body = 'old news' and $2::uuid is null", None).await;
    let rule = |channel: Uuid| ferrum_kernel::retention::RetentionInput {
        entity: "ChatMessage".into(),
        after_days: 30,
        date_field: "posted_at".into(),
        action: "delete".into(),
        condition: json!([["channel", "=", channel.to_string()]]),
        reason: "Chat is kept for a month".into(),
        is_active: true,
    };
    refused(k.save_retention_rule(bob, None, rule(kept)).await, "forbidden");
    let id = k.save_retention_rule(admin, None, rule(kept)).await.expect("a rule on one channel");
    assert_eq!(k.retention_preview(admin, id).await.unwrap()["reaches"], json!(1), "only this channel's old message");
    refused(k.retention_preview(bob, id).await, "forbidden");
    k.delete_retention_rule(admin, id).await.unwrap();
}

/// Reactions and pins are actions on the message, through the platform's gate: a member reacts once per emoji and
/// takes it back; owners (either person of a direct conversation) pin. Members read their own channels and messages
/// through the generic API, and nothing else.
async fn chat_reactions_and_pins(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    use ferrum_kernel::ListQuery;
    use ferrum_kernel::capability::Invocation;
    let (k, alice, bob, carol, dave) = (&t.k, &users["alice"], &users["bob"], &users["carol"], &users["dave"]);
    let room = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "reacts", "type": "Private", "members": ["bob@acme.test"]})).await);
    let open = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "open-reacts"})).await);
    let say = |who: &'static str, channel: Uuid, body: &'static str| async move {
        uid(&t.ok(&users[who], "POST", &format!("/chat/channels/{channel}/messages"), &[], json!({"body": body})).await)
    };
    async fn act(k: &Kernel, who: &Ctx, action: &str, id: Uuid, params: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new(format!("comms.chat_message.{action}"), json!({"id": id, "params": params})).key(key.to_string())).await
    }
    let reactions = |id: Uuid| async move {
        t.scalar::<Value>("select coalesce(reactions, '{}'::jsonb) from e_chat_message where tenant_id = $1 and id = $2", Some(id)).await
    };
    let m = say("alice", room, "react to this").await;

    // a_member_reacts_once_and_takes_it_back
    let done = act(k, alice, "react", m, json!({"emoji": "👍"}), "r1").await.expect("alice reacts");
    assert_eq!(done.result["reactions"], json!({"👍": ["alice@acme.test"]}), "{:?}", done.result);
    assert_eq!(reactions(m).await, json!({"👍": ["alice@acme.test"]}));
    act(k, alice, "react", m, json!({"emoji": "👍"}), "r1b").await.expect("again, under another key");
    assert_eq!(reactions(m).await, json!({"👍": ["alice@acme.test"]}), "once per person");
    act(k, alice, "unreact", m, json!({"emoji": "👍"}), "u1").await.expect("alice takes it back");
    assert_eq!(reactions(m).await, json!({}), "an emptied emoji is dropped");
    refused(act(k, alice, "react", m, json!({"emoji": "ok"}), "bad").await, "invalid");
    refused(act(k, alice, "react", m, json!({"emoji": "<b>"}), "bad2").await, "invalid");

    // the_same_key_reacts_once
    let first = act(k, bob, "react", m, json!({"emoji": "🎉"}), "same").await.unwrap();
    let again = act(k, bob, "react", m, json!({"emoji": "🎉"}), "same").await.unwrap();
    assert!(!first.repeated && again.repeated);
    assert_eq!(reactions(m).await["🎉"], json!(["bob@acme.test"]));

    // two_reactions_at_once_are_both_kept
    let (a, b) = tokio::join!(act(k, alice, "react", m, json!({"emoji": "❤️"}), "ja"), act(k, bob, "react", m, json!({"emoji": "❤️"}), "jb"));
    a.unwrap();
    b.unwrap();
    let mut both: Vec<String> = serde_json::from_value(reactions(m).await["❤️"].clone()).unwrap();
    both.sort();
    assert_eq!(both, ["alice@acme.test", "bob@acme.test"]);
    let listed = t.ok(bob, "GET", &format!("/chat/channels/{room}/messages"), &[], Value::Null).await;
    let row = listed["messages"].as_array().unwrap().iter().find(|r| uid(r) == m).unwrap().clone();
    assert_eq!(row["reactions"]["🎉"], json!(["bob@acme.test"]), "{row}");

    // a_non_member_cannot_react: a private channel's message is not found; a public one she has not joined is not hers either.
    refused(act(k, carol, "react", m, json!({"emoji": "👍"}), "c1").await, "not found");
    let public = say("alice", open, "public news").await;
    refused(act(k, carol, "react", public, json!({"emoji": "👍"}), "c2").await, "not found");
    // Without a Comms role the operation is not his to use.
    refused(act(k, dave, "react", m, json!({"emoji": "👍"}), "d1").await, "forbidden");

    // only_an_owner_pins_in_a_channel_and_either_person_in_a_direct_conversation
    refused(act(k, bob, "pin", m, json!({}), "p0").await, "forbidden");
    let pinned = act(k, alice, "pin", m, json!({}), "p1").await.unwrap();
    assert!(pinned.result["pinned_at"].is_string(), "{:?}", pinned.result);
    let pins = t.ok(bob, "GET", &format!("/chat/channels/{room}/pins"), &[], Value::Null).await;
    assert_eq!(pins["messages"].as_array().unwrap().iter().map(uid).collect::<Vec<_>>(), [m]);
    refused(t.call(Some(carol), "GET", &format!("/chat/channels/{room}/pins"), &[], Value::Null).await, "not found");
    let unpinned = act(k, alice, "unpin", m, json!({}), "p2").await.unwrap();
    assert_eq!(unpinned.result["pinned_at"], Value::Null);
    let direct = uid(&t.ok(bob, "POST", "/chat/direct", &[], json!({"user": "carol@acme.test"})).await);
    let dm = say("carol", direct, "pin me").await;
    act(k, bob, "pin", dm, json!({}), "p3").await.expect("either person of a direct conversation pins");
    act(k, carol, "unpin", dm, json!({}), "p4").await.expect("and unpins");

    // a_deleted_message_loses_its_pin_and_reactions
    act(k, alice, "pin", m, json!({}), "p5").await.unwrap();
    t.ok(alice, "DELETE", &format!("/chat/messages/{m}"), &[], Value::Null).await;
    assert_eq!(reactions(m).await, json!({}));
    assert!(t.scalar::<bool>("select pinned_at is null from e_chat_message where tenant_id = $1 and id = $2", Some(m)).await);
    refused(act(k, bob, "react", m, json!({"emoji": "👍"}), "gone").await, "invalid");

    // a_member_reads_only_their_channels_through_the_generic_api
    let channels: Vec<Uuid> = k
        .list(carol, "ChatChannel", &ListQuery { limit: Some(500), ..Default::default() })
        .await
        .expect("carol lists her channels")
        .rows
        .iter()
        .map(|r| uid(&Value::Object(r.clone())))
        .collect();
    assert!(channels.contains(&direct) && !channels.contains(&room) && !channels.contains(&open), "{channels:?}");
    let messages: Vec<Uuid> = k
        .list(carol, "ChatMessage", &ListQuery { limit: Some(500), ..Default::default() })
        .await
        .expect("carol lists her messages")
        .rows
        .iter()
        .map(|r| uid(&Value::Object(r.clone())))
        .collect();
    assert!(messages.contains(&dm) && !messages.contains(&public) && !messages.contains(&m), "{messages:?}");

    // erasing_a_person_takes_their_reactions
    let gina = k.create_user(admin, "gina@acme.test", "Gina Gone", Some(PASSWORD), &["Comms User".to_string()], false).await.expect("user");
    let gina = k.load_ctx(t.tenant, gina, None, "it".into()).await.unwrap();
    t.ok(alice, "POST", &format!("/chat/channels/{room}/members"), &[], json!({"add": ["gina@acme.test"]})).await;
    let n = say("alice", room, "for gina").await;
    act(k, &gina, "react", n, json!({"emoji": "👋"}), "g1").await.unwrap();
    act(k, alice, "react", n, json!({"emoji": "👋"}), "g2").await.unwrap();
    let copy = k.personal_data(admin, "gina@acme.test").await.unwrap();
    assert!(copy.to_string().contains("👋"), "her reactions are in her copy: {copy}");
    k.erase_personal_data(admin, "gina@acme.test", "Request 12").await.unwrap();
    assert_eq!(reactions(n).await, json!({"👋": ["alice@acme.test"]}));
}

/// Two to nine people have one direct conversation between them, made through the channel's own create operation
/// (the screen's and an agent's), found again by its people; typing tells the others and stores nothing.
async fn chat_groups(t: &T, users: &HashMap<String, Ctx>) {
    use ferrum_kernel::capability::Invocation;
    let (k, alice, bob, carol) = (&t.k, &users["alice"], &users["bob"], &users["carol"]);
    async fn create(k: &Kernel, who: &Ctx, values: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new("comms.chat_channel.create", json!({"values": values})).key(key.to_string())).await
    }
    let direct = |people: &[&str]| json!({"channel_type": "Direct", "members": people.iter().map(|m| json!({"member": m})).collect::<Vec<_>>()});
    let found = |who: &'static str, people: &'static str| async move {
        t.ok(&users[who], "GET", "/chat/direct", &[("members", people)], Value::Null).await["channel"].clone()
    };

    // three_people_get_one_conversation_whoever_opens_it
    let made = create(k, alice, direct(&["alice@acme.test", "bob@acme.test", "carol@acme.test"]), "g1").await.expect("alice opens a group");
    let group = uid(&made.result);
    refused(create(k, bob, direct(&["carol@acme.test", "ALICE@acme.test", "bob@acme.test"]), "g2").await, "conflict");
    assert_eq!(uid(&found("carol", "alice@acme.test,bob@acme.test").await), group, "carol finds it by its people");
    assert_eq!(uid(&found("bob", "alice@acme.test,bob@acme.test,carol@acme.test").await), group, "naming yourself changes nothing");
    assert_ne!(uid(&found("bob", "alice@acme.test").await), group, "their pair is another conversation (made earlier)");
    let key: String = t.scalar("select direct_key from e_chat_channel where tenant_id = $1 and id = $2", Some(group)).await;
    assert!(key.starts_with("g:") && key.len() == 66, "{key}");
    let listed = k
        .invoke(carol, Invocation::new("comms.chat_channel.list", json!({"filters": [["direct_key", "=", key]]})))
        .await
        .expect("carol finds it through the list operation");
    assert!(listed.result.to_string().contains(&group.to_string()), "{:?}", listed.result);

    // two_people_opening_the_same_group_get_one_conversation
    let trio = ["alice@acme.test", "bob@acme.test", "mgr@acme.test"];
    let (a, b) = tokio::join!(create(k, alice, direct(&trio), "t1"), create(k, bob, direct(&trio), "t2"));
    assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(), 1, "{a:?} {b:?}");
    refused(if a.is_ok() { b } else { a }, "conflict");
    let rows: i64 = t
        .scalar(
            "select count(*) from e_chat_channel c where c.tenant_id = $1 and c.channel_type = 'Direct' and $2::uuid is null \
             and (select array_agg(m.member::text order by m.member) from e_chat_channel__members m where m.tenant_id = c.tenant_id and m.parent_id = c.id) \
                 = array['alice@acme.test', 'bob@acme.test', 'mgr@acme.test']",
            None,
        )
        .await;
    assert_eq!(rows, 1);

    // an_existing_two_person_conversation_is_still_found
    let pair = uid(&t.ok(alice, "POST", "/chat/direct", &[], json!({"user": "carol@acme.test"})).await);
    assert_eq!(uid(&found("alice", "carol@acme.test").await), pair);

    // a_member_cannot_create_a_channel_they_are_not_in_or_do_not_own
    refused(create(k, alice, direct(&["bob@acme.test", "carol@acme.test"]), "x1").await, "forbidden");
    let theirs = json!({"channel_name": "not-mine", "channel_type": "Public", "members": [{"member": "alice@acme.test", "role": "Member"}, {"member": "bob@acme.test", "role": "Owner"}]});
    refused(create(k, alice, theirs, "x2").await, "forbidden");
    let mine = json!({"channel_name": "mine-too", "channel_type": "Private", "members": [{"member": "alice@acme.test", "role": "Owner"}, {"member": "bob@acme.test", "role": "Member"}]});
    create(k, alice, mine, "x3").await.expect("a channel she owns");

    // a_direct_conversation_has_two_to_nine_people
    refused(create(k, alice, direct(&["alice@acme.test"]), "n1").await, "invalid");
    let ten: Vec<String> = std::iter::once("alice@acme.test".to_string()).chain((1..10).map(|i| format!("p{i}@acme.test"))).collect();
    let ten: Vec<&str> = ten.iter().map(String::as_str).collect();
    refused(create(k, alice, direct(&ten), "n2").await, "invalid");

    // everyone_in_a_group_hears_a_message_and_the_title_names_the_others
    t.ok(alice, "POST", &format!("/chat/channels/{group}/messages"), &[], json!({"body": "hello all three"})).await;
    for who in [bob, carol] {
        let mine = t.ok(who, "GET", "/chat/channels", &[], Value::Null).await;
        let row = mine["channels"].as_array().unwrap().iter().find(|c| uid(c) == group).cloned().expect("in their list");
        assert_eq!(row["unread"], json!(1), "{row}");
    }
    assert_eq!(t.ok(carol, "GET", &format!("/chat/channels/{group}"), &[], Value::Null).await["title"], json!("Alice Rao, Bob Shah"));

    // typing_reaches_the_other_members_and_stores_nothing
    let mut live = sqlx::postgres::PgListener::connect_with(&k.db.pool).await.unwrap();
    live.listen(ferrum_kernel::notify::LIVE_CHANNEL).await.unwrap();
    let before: i64 = t.scalar("select count(*) from e_chat_message where tenant_id = $1 and channel = $2", Some(group)).await;
    let r = t.raw(t.request(Some(alice), "POST", &format!("/chat/channels/{group}/typing"), &[], b"{}".to_vec(), "application/json")).await.unwrap();
    assert_eq!(r.status, 204);
    let mut pushes = Vec::new();
    while let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), live.recv()).await {
        pushes.push(serde_json::from_str::<Value>(n.payload()).unwrap());
    }
    let typing_to = |who: &Ctx| pushes.iter().any(|p| p["user"] == json!(who.user) && p["push"]["data"]["event"] == json!("typing"));
    assert!(typing_to(bob) && typing_to(carol) && !typing_to(alice), "{pushes:?}");
    assert_eq!(t.scalar::<i64>("select count(*) from e_chat_message where tenant_id = $1 and channel = $2", Some(group)).await, before);

    // typing_is_refused_to_a_non_member
    let hall = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "typing-hall"})).await);
    refused(t.call(Some(carol), "POST", &format!("/chat/channels/{hall}/typing"), &[], json!({})).await, "forbidden");
    refused(t.call(Some(&users["mgr"]), "POST", &format!("/chat/channels/{group}/typing"), &[], json!({})).await, "not found");
}

/// A person's status is a record of their own, set, changed and cleared through its three record operations; it shows
/// beside their name until its time and goes with their erasure.
async fn chat_status(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    use ferrum_kernel::capability::Invocation;
    let (k, alice, bob, dave) = (&t.k, &users["alice"], &users["bob"], &users["dave"]);
    async fn op(k: &Kernel, who: &Ctx, what: &str, input: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new(format!("comms.chat_status.{what}"), input).key(key.to_string())).await
    }
    let mine = |who: &'static str| async move { t.ok(&users[who], "GET", "/chat/status", &[], Value::Null).await["status"].clone() };

    // a_person_sets_changes_and_clears_their_status
    assert_eq!(mine("alice").await, Value::Null);
    refused(op(k, alice, "create", json!({"values": {"emoji": "🌴", "text": "On leave\u{7}"}}), "s0").await, "invalid");
    let made = op(k, alice, "create", json!({"values": {"emoji": "🌴", "text": "  On leave "}}), "s1").await.expect("alice sets a status");
    let id = uid(&made.result);
    assert_eq!((made.result["person"].clone(), made.result["text"].clone()), (json!("alice@acme.test"), json!("On leave")), "{:?}", made.result);
    op(k, alice, "update", json!({"id": id, "values": {"text": "Back Monday"}}), "s2").await.expect("and changes it");
    assert_eq!(mine("alice").await["text"], json!("Back Monday"));

    // a_second_status_for_the_same_person_is_a_conflict
    refused(op(k, alice, "create", json!({"values": {"text": "again"}}), "s3").await, "conflict");

    // nobody_changes_another_persons_status
    for (what, input) in [("update", json!({"id": id, "values": {"text": "hacked"}})), ("delete", json!({"id": id}))] {
        let r = op(k, bob, what, input, &format!("b-{what}")).await;
        assert!(matches!(r, Err(Error::Forbidden(_) | Error::NotFound(_))), "{what}: {r:?}");
    }
    assert_eq!(mine("alice").await["text"], json!("Back Monday"));
    refused(op(k, dave, "create", json!({"values": {"text": "no role"}}), "d1").await, "forbidden");

    // a_status_needs_an_emoji_or_a_text_and_a_future_time
    refused(op(k, bob, "create", json!({"values": {}}), "v1").await, "invalid");
    refused(op(k, bob, "create", json!({"values": {"text": "late", "until": "2000-01-01T00:00:00Z"}}), "v2").await, "invalid");
    refused(op(k, bob, "create", json!({"values": {"emoji": "abc"}}), "v3").await, "invalid");

    // a_status_shows_to_channel_members_until_its_time
    let room = uid(&t.ok(bob, "POST", "/chat/channels", &[], json!({"name": "status-room", "type": "Private", "members": ["alice@acme.test"]})).await);
    let shown = |c: Uuid| async move {
        let ch = t.ok(bob, "GET", &format!("/chat/channels/{c}"), &[], Value::Null).await;
        ch["members"].as_array().unwrap().iter().find(|m| m["email"] == json!("alice@acme.test")).unwrap()["status"].clone()
    };
    assert_eq!(shown(room).await["text"], json!("Back Monday"));
    let pair = t.ok(bob, "POST", "/chat/direct", &[], json!({"user": "alice@acme.test"})).await;
    assert_eq!(pair["status"]["emoji"], json!("🌴"), "the other person's status heads a direct conversation: {pair}");
    let listed = t.ok(bob, "GET", "/chat/channels", &[], Value::Null).await;
    let row = listed["channels"].as_array().unwrap().iter().find(|c| uid(c) == uid(&pair)).cloned().unwrap();
    assert_eq!(row["status"]["text"], json!("Back Monday"), "{row}");
    t.exec("update e_chat_status set until = now() - interval '1 minute' where tenant_id = $1 and person = 'alice@acme.test' and $2::uuid is null", None).await;
    assert_eq!(shown(room).await, Value::Null, "gone after its time");
    assert_eq!(mine("alice").await["text"], json!("Back Monday"), "her own, expired, is still hers to change");

    // ... and cleared
    op(k, alice, "delete", json!({"id": id}), "s4").await.expect("alice clears it");
    assert_eq!(mine("alice").await, Value::Null);

    // erasing_a_person_takes_their_status
    let hank = k.create_user(admin, "hank@acme.test", "Hank Hill", Some(PASSWORD), &["Comms User".to_string()], false).await.expect("user");
    let hank = k.load_ctx(t.tenant, hank, None, "it".into()).await.unwrap();
    op(k, &hank, "create", json!({"values": {"emoji": "🔥", "text": "Grilling"}}), "h1").await.unwrap();
    k.erase_personal_data(admin, "hank@acme.test", "Request 13").await.unwrap();
    let left: i64 = t
        .scalar("select count(*) from e_chat_status where tenant_id = $1 and (person = 'hank@acme.test' or text = 'Grilling') and $2::uuid is null", None)
        .await;
    assert_eq!(left, 0);
}

/// Another app (CRM's sequences, Helpdesk's replies) or an agent sends a mail as a Communication through the record's own
/// create, with its reply and threading fields; Comms checks them wherever they come from, and they do not change after.
async fn interapp_mail(t: &T, users: &HashMap<String, Ctx>) {
    use ferrum_kernel::capability::Invocation;
    let (k, alice, dave) = (&t.k, &users["alice"], &users["dave"]);
    async fn send(k: &Kernel, who: &Ctx, values: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new("comms.communication.create", json!({"values": values})).key(key.to_string())).await
    }
    let reply = json!({
        "recipients": "pat@customer.test", "subject": "Re: your order 77", "content": "<p>On its way</p>",
        "in_reply_to": "<order-77@customer.test>", "mail_references": "<start-77@customer.test> <order-77@customer.test>",
        "reply_to_address": "Acme Help <help@acme.test>",
    });

    // a_reply_goes_out_as_a_communication_with_its_threading
    let sent = send(k, alice, reply.clone(), "mail-77").await.expect("alice's reply is queued");
    let id = uid(&sent.result);
    assert!(sent.result["message_id"].as_str().is_some_and(|m| m.contains('@')), "{:?}", sent.result);
    let stored = k.get(alice, "Communication", id, false).await.unwrap();
    assert_eq!(stored["in_reply_to"], json!("order-77@customer.test"));
    assert_eq!(stored["mail_references"], json!("start-77@customer.test order-77@customer.test"));
    assert_eq!(stored["reply_to_address"], json!("Acme Help <help@acme.test>"));
    assert_eq!(stored["thread_key"], json!("order-77@customer.test"), "a thread Mail does not have starts at the message answered");

    // the_same_key_sends_once
    let again = send(k, alice, reply.clone(), "mail-77").await.unwrap();
    assert!(again.repeated && uid(&again.result) == id);
    let count: i64 = t.scalar("select count(*) from e_communication where tenant_id = $1 and subject = 'Re: your order 77' and $2::uuid is null", None).await;
    assert_eq!(count, 1);

    // threading_fields_are_checked_wherever_they_come_from
    let with = |field: &str, v: Value| {
        let mut m = reply.as_object().unwrap().clone();
        m.insert(field.into(), v);
        Value::Object(m)
    };
    refused(send(k, alice, with("in_reply_to", json!("not an id")), "bad-1").await, "invalid");
    refused(send(k, alice, with("reply_to_address", json!("a@x.test, b@y.test")), "bad-2").await, "invalid");
    let many: Vec<String> = (0..51).map(|i| format!("<r{i}@customer.test>")).collect();
    refused(send(k, alice, with("mail_references", json!(many.join(" "))), "bad-3").await, "invalid");
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    let elsewhere = with("envelope_sender", json!("bounce@elsewhere.test"));
    refused(k.insert(&sys, "Communication", elsewhere.as_object().unwrap().clone()).await, "invalid");
    refused(send(k, dave, reply.clone(), "no-role").await, "forbidden");

    // they_do_not_change_afterwards
    refused(k.update(alice, "Communication", id, obj(json!({"in_reply_to": "other@customer.test"})), None).await, "invalid");
    assert_eq!(k.get(alice, "Communication", id, false).await.unwrap()["in_reply_to"], json!("order-77@customer.test"));
}

/// A web server on this machine for link previews: each path answers as set, after a delay, and every path asked is noted.
#[derive(Clone, Default)]
struct Site {
    pages: Arc<Mutex<HashMap<String, (u16, Vec<(String, String)>, Vec<u8>, u64)>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Site {
    async fn start() -> (Site, String) {
        let site = Site::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let s = site.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                let s = s.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(sock);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line).await;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h.trim_end().is_empty() {
                            break;
                        }
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    s.asked.lock().unwrap().push(path.clone());
                    let page = s.pages.lock().unwrap().get(&path).cloned();
                    let (status, headers, body, delay) = page.unwrap_or((404, vec![], vec![], 0));
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let mut head = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
                    for (n, v) in &headers {
                        head.push_str(&format!("{n}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let mut sock = reader.into_inner();
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (site, base)
    }

    fn page(&self, path: &str, status: u16, headers: &[(&str, &str)], body: Vec<u8>, delay_ms: u64) {
        let headers = headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        self.pages.lock().unwrap().insert(path.to_string(), (status, headers, body, delay_ms));
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// Link previews: the server fetches what is posted, through the platform's vetted client, and never a private address
/// at any hop (the stand-in on this machine is allowed for a link's first request only, and only in tests).
async fn chat_previews(t: &T, users: &HashMap<String, Ctx>) {
    use ferrum_app_comms::preview;
    let (k, alice, mgr) = (&t.k, &users["alice"], &users["mgr"]);
    let (site, base) = Site::start().await;
    let html = [("content-type", "text/html; charset=utf-8")];
    site.page("/a", 200, &html, br#"<html><head><title>Plain</title><meta property="og:title" content="Q3 plan &amp; notes"><meta name="description" content="What ships next"></head></html>"#.to_vec(), 0);
    let room = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "links", "type": "Private", "members": ["bob@acme.test"]})).await);
    let post = |body: String| async move { uid(&t.ok(alice, "POST", &format!("/chat/channels/{room}/messages"), &[], json!({"body": body})).await) };
    let run = || async { while t.k.run_jobs_once(4).await.unwrap() > 0 {} };
    let cards = |m: Uuid| async move {
        t.scalar::<Value>("select coalesce(previews, '[]'::jsonb) from e_chat_message where tenant_id = $1 and id = $2", Some(m)).await
    };

    // a_posted_link_gets_a_card_after_its_job_ran
    let link = format!("{base}/a");
    let m = post(format!("the plan: {link}.")).await;
    assert_eq!(cards(m).await, json!([]), "nothing before the job");
    run().await;
    assert_eq!(cards(m).await, json!([{"url": link, "title": "Q3 plan & notes", "description": "What ships next", "site": "127.0.0.1"}]));
    let listed = t.ok(&users["bob"], "GET", &format!("/chat/channels/{room}/messages"), &[], Value::Null).await;
    assert_eq!(listed["messages"].as_array().unwrap().iter().find(|r| uid(r) == m).unwrap()["previews"][0]["title"], json!("Q3 plan & notes"));

    // a_link_to_a_private_address_gets_no_card: with the stand-in flag off, refused before any connection.
    let before = site.asked().len();
    for refused_link in [format!("{base}/a"), "https://localhost/a".to_string(), "https://127.0.0.1/a".to_string(), "https://[::1]/a".to_string()] {
        assert_eq!(preview::fetch_preview(k, &refused_link, false).await, (None, 0), "{refused_link}");
    }
    assert_eq!(site.asked().len(), before, "the stand-in saw no request");

    // a_link_that_redirects_to_a_private_address_gets_no_card: the first hop may reach the stand-in, the next may not.
    let port = base.rsplit(':').next().unwrap().to_string();
    for (path, to) in
        [("/r1", format!("{base}/a")), ("/r2", format!("https://localhost:{port}/a")), ("/r3", "https://127.0.0.1/a".to_string()), ("/r4", "/a".to_string())]
    {
        site.page(path, 302, &[("location", &to)], vec![], 0);
        let before = site.asked().len();
        assert_eq!(preview::fetch_preview(k, &format!("{base}{path}"), true).await, (None, 1), "{path} -> {to}");
        assert_eq!(site.asked()[before..], [path.to_string()], "only the first hop reached this machine");
    }

    // a_page_larger_than_the_cap_is_read_only_up_to_it
    let mut big = br#"<html><head><title>Big page</title>"#.to_vec();
    big.extend(std::iter::repeat_n(b' ', preview::MAX_PAGE + 1000));
    big.extend_from_slice(br#"<meta name="description" content="past the cap"></head>"#);
    big.extend(std::iter::repeat_n(b'x', 4 << 20));
    site.page("/big", 200, &html, big, 0);
    let (card, _) = preview::fetch_preview(k, &format!("{base}/big"), true).await;
    let card = card.expect("a card from what was read");
    assert_eq!((card.title.as_str(), card.description.as_deref()), ("Big page", None));

    // a_page_that_is_not_html_gets_no_card
    site.page("/json", 200, &[("content-type", "application/json")], br#"<title>not a page</title>"#.to_vec(), 0);
    assert_eq!(preview::fetch_preview(k, &format!("{base}/json"), true).await.0, None);

    // a_slow_page_gets_no_card_within_the_time_limit
    site.page("/slow", 200, &html, br#"<title>Too late</title>"#.to_vec(), 12_000);
    let started = std::time::Instant::now();
    assert_eq!(preview::fetch_preview(k, &format!("{base}/slow"), true).await.0, None);
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());

    // an_edit_that_removes_the_link_removes_the_card
    t.ok(alice, "PATCH", &format!("/chat/messages/{m}"), &[], json!({"body": "the plan: later"})).await;
    run().await;
    assert_eq!(cards(m).await, json!([]));

    // a_card_is_not_written_onto_a_changed_message: the text changed after the job read it.
    let w = post("see nothing yet".to_string()).await;
    run().await;
    t.exec("update e_chat_message set body = 'changed meanwhile' where tenant_id = $1 and id = $2", Some(w)).await;
    let card = json!({"url": link, "title": "Stale", "description": null, "site": "127.0.0.1"});
    assert!(!preview::write_cards(k, t.tenant, w, "see nothing yet", std::slice::from_ref(&card)).await.unwrap());
    assert_eq!(cards(w).await, json!([]), "no card describes a text the message no longer has");
    assert!(preview::write_cards(k, t.tenant, w, "changed meanwhile", &[card]).await.unwrap(), "the text it was made from takes it");

    // an_edit_takes_the_old_cards_at_once: a card never outlives its text, not even until the job has run
    let kept = post(format!("again {link}")).await;
    run().await;
    assert_eq!(cards(kept).await.as_array().unwrap().len(), 1);
    t.ok(alice, "PATCH", &format!("/chat/messages/{kept}"), &[], json!({"body": format!("again, edited {link}")})).await;
    assert_eq!(cards(kept).await, json!([]), "the edit's own transaction took the card of the old text");
    run().await;
    assert_eq!(cards(kept).await.as_array().unwrap().len(), 1, "and the job wrote the card of the new text");

    // an_edit_while_the_page_is_fetched_leaves_no_card_of_the_old_text: the first job has read the text and its request
    // reached the page (waited for, not slept for); the text changes then; its card is not written onto the new text.
    site.page("/held", 200, &html, br#"<title>Held</title>"#.to_vec(), 1500);
    let held = format!("{base}/held");
    run().await;
    let m2 = post(format!("slow one {held}")).await;
    let first_job = tokio::spawn({
        let k = k.clone();
        async move { k.run_jobs_once(4).await.unwrap() }
    });
    let waited = std::time::Instant::now();
    while !site.asked().iter().any(|p| p == "/held") {
        assert!(waited.elapsed() < Duration::from_secs(30), "the job never asked the page");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    t.ok(alice, "PATCH", &format!("/chat/messages/{m2}"), &[], json!({"body": format!("slow two {held}")})).await;
    first_job.await.unwrap();
    assert_eq!(cards(m2).await, json!([]), "the card made from the old text is not written onto the new one");
    run().await;
    assert_eq!(cards(m2).await[0]["title"], json!("Held"), "the job of the new text wrote its own card");
    // ... and when the edit takes the link away, no card is written at all
    let m3 = post(format!("slow three {held}")).await;
    let asked_before = site.asked().iter().filter(|p| *p == "/held").count();
    let removing = tokio::spawn({
        let k = k.clone();
        async move { k.run_jobs_once(4).await.unwrap() }
    });
    let waited = std::time::Instant::now();
    while site.asked().iter().filter(|p| *p == "/held").count() == asked_before {
        assert!(waited.elapsed() < Duration::from_secs(30), "the job never asked the page");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    t.ok(alice, "PATCH", &format!("/chat/messages/{m3}"), &[], json!({"body": "slow three, no link now"})).await;
    removing.await.unwrap();
    run().await;
    assert_eq!(cards(m3).await, json!([]));

    // previews_off_fetches_nothing
    let settings = k.list(mgr, "CommsSettings", &ferrum_kernel::ListQuery::default()).await.unwrap().rows[0].clone();
    let settings_id = uid(&Value::Object(settings));
    k.update(mgr, "CommsSettings", settings_id, obj(json!({"chat_link_previews": "Off"})), None).await.unwrap();
    let before = site.asked().len();
    let off = post(format!("quiet {base}/a")).await;
    run().await;
    assert_eq!((cards(off).await, site.asked().len()), (json!([]), before));
    k.update(mgr, "CommsSettings", settings_id, obj(json!({"chat_link_previews": "On"})), None).await.unwrap();
}

/// Posting is an operation (`comms.chat_channel.post`), and an incoming webhook posts to its own channel through a
/// secret address shown once, under its own name, told and counted as any message.
async fn chat_webhooks(t: &T, users: &HashMap<String, Ctx>) {
    use ferrum_kernel::capability::Invocation;
    let (k, alice, bob, carol) = (&t.k, &users["alice"], &users["bob"], &users["carol"]);
    async fn op(k: &Kernel, who: &Ctx, cap: &str, input: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new(cap, input).key(key.to_string())).await
    }
    let ch = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "deploys", "type": "Private", "members": ["bob@acme.test"]})).await);
    let count = || async move { t.scalar::<i64>("select count(*) from e_chat_message where tenant_id = $1 and channel = $2", Some(ch)).await };

    // posting_is_an_operation_and_behaves_as_the_route
    let told = t.notifications(bob, "Alice Rao mentioned you in #deploys").await;
    let post = json!({"id": ch, "params": {"body": "ship it <@bob@acme.test>"}});
    let first = op(k, alice, "comms.chat_channel.post", post.clone(), "post-1").await.expect("alice posts through the gate");
    let m = uid(&first.result);
    assert_eq!(first.result["channel"], json!(ch.to_string()), "{:?}", first.result);
    let again = op(k, alice, "comms.chat_channel.post", post, "post-1").await.unwrap();
    // A repeat answers as the platform does for an action: the record it ran on as the caller may read it now.
    assert!(again.repeated, "{:?}", again.result);
    assert_eq!(count().await, 1, "one message for one key");
    assert_eq!(t.notifications(bob, "Alice Rao mentioned you in #deploys").await, told + 1);
    let reply = op(k, bob, "comms.chat_channel.post", json!({"id": ch, "params": {"body": "done", "parent": m}}), "post-2").await.unwrap();
    assert_eq!(t.scalar::<Option<Uuid>>("select parent_message from e_chat_message where tenant_id = $1 and id = $2", Some(uid(&reply.result))).await, Some(m));
    refused(op(k, carol, "comms.chat_channel.post", json!({"id": ch, "params": {"body": "let me in"}}), "post-3").await, "not found");

    // only_owners_make_webhooks_and_not_in_direct_conversations
    refused(k.insert(bob, "ChatWebhook", obj(json!({"webhook_name": "Mine", "channel": ch}))).await, "forbidden");
    let direct = uid(&t.ok(alice, "POST", "/chat/direct", &[], json!({"user": "bob@acme.test"})).await);
    refused(k.insert(alice, "ChatWebhook", obj(json!({"webhook_name": "DM", "channel": direct}))).await, "invalid");

    // an_owner_makes_a_webhook_and_its_address_is_shown_once
    let hook = uid(&Value::Object(k.insert(alice, "ChatWebhook", obj(json!({"webhook_name": "CI", "channel": ch}))).await.expect("alice's webhook")));
    let rotate = |key: &'static str| async move { op(k, alice, "comms.chat_webhook.rotate_token", json!({"id": hook}), key).await };
    let shown = rotate("rot-1").await.unwrap();
    let token = shown.result["token"].as_str().expect("the address, once").to_string();
    assert!(shown.result["path"].as_str().is_some_and(|p| p.ends_with(&format!("/chat/hook/{token}"))), "{:?}", shown.result);
    let repeat = rotate("rot-1").await.unwrap();
    assert!(repeat.repeated && repeat.result.get("token").is_none(), "a repeat does not show it again: {:?}", repeat.result);
    refused(op(k, bob, "comms.chat_webhook.rotate_token", json!({"id": hook}), "rot-bob").await, "forbidden");

    // a_post_to_the_address_appears_under_the_webhooks_name, and a_webhooks_message_counts_as_unread
    t.ok(bob, "POST", &format!("/chat/channels/{ch}/read"), &[], Value::Null).await;
    let hit = |token: String, body: Value| async move { t.call(None, "POST", &format!("/chat/hook/{token}"), &[], body).await };
    let posted = uid(&hit(token.clone(), json!({"text": "build 42 passed <@bob@acme.test>"})).await.expect("the webhook posts"));
    let listed = t.ok(bob, "GET", &format!("/chat/channels/{ch}/messages"), &[], Value::Null).await;
    let row = listed["messages"].as_array().unwrap().iter().find(|r| uid(r) == posted).cloned().unwrap();
    assert_eq!((row["sender"].clone(), row["sender_name"].clone(), row["webhook"].clone()), (json!(""), json!("CI"), json!(true)), "{row}");
    let mine = t.ok(bob, "GET", "/chat/channels", &[], Value::Null).await;
    let unread = mine["channels"].as_array().unwrap().iter().find(|c| uid(c) == ch).unwrap()["unread"].clone();
    assert_eq!(unread, json!(1), "a webhook's message counts as unread");
    assert_eq!(t.notifications(bob, "CI mentioned you in #deploys").await, 0, "a webhook's mention notifies nobody by name");

    // the_old_address_stops_when_a_new_one_is_made
    let token2 = rotate("rot-2").await.unwrap().result["token"].as_str().unwrap().to_string();
    refused(hit(token.clone(), json!({"text": "old"})).await, "not found");
    hit(token2.clone(), json!({"text": "new address"})).await.expect("the new address posts");

    // a_disabled_webhook_and_an_archived_channel_answer_not_found
    k.update(alice, "ChatWebhook", hook, obj(json!({"enabled": false})), None).await.unwrap();
    refused(hit(token2.clone(), json!({"text": "off"})).await, "not found");
    k.update(alice, "ChatWebhook", hook, obj(json!({"enabled": true})), None).await.unwrap();
    t.ok(alice, "PATCH", &format!("/chat/channels/{ch}"), &[], json!({"archived": true})).await;
    refused(hit(token2.clone(), json!({"text": "archived"})).await, "not found");
    t.ok(alice, "PATCH", &format!("/chat/channels/{ch}"), &[], json!({"archived": false})).await;

    // a_wrong_token_learns_nothing
    let wrong = format!("{}.{}", hook.simple(), "x".repeat(43));
    let missing = format!("{}.{}", Uuid::now_v7().simple(), "x".repeat(43));
    let a = hit(wrong, json!({"text": "guess"})).await.unwrap_err().to_string();
    let b = hit(missing, json!({"text": "guess"})).await.unwrap_err().to_string();
    assert_eq!(a, b);

    // a_body_over_the_cap_or_without_text_is_refused
    for bad in [json!({"text": ""}), json!({"text": "   "}), json!({"words": "hi"}), json!({"text": "x".repeat(4097)}), json!(["text"])] {
        refused(hit(token2.clone(), bad.clone()).await, "invalid");
    }
    let huge = t.raw(t.request(None, "POST", &format!("/chat/hook/{token2}"), &[], vec![b'a'; 20 << 10], "application/json")).await;
    assert!(huge.is_err() || huge.as_ref().is_ok_and(|r| r.status >= 400), "a body over the cap is refused");

    // a_webhook_posts_at_most_sixty_times_a_minute
    let burst = uid(&Value::Object(k.insert(alice, "ChatWebhook", obj(json!({"webhook_name": "Burst", "channel": ch}))).await.unwrap()));
    let burst_token =
        op(k, alice, "comms.chat_webhook.rotate_token", json!({"id": burst}), "rot-burst").await.unwrap().result["token"].as_str().unwrap().to_string();
    for i in 0..60 {
        hit(burst_token.clone(), json!({"text": format!("tick {i}")})).await.unwrap_or_else(|e| panic!("post {i}: {e:?}"));
    }
    assert!(matches!(hit(burst_token.clone(), json!({"text": "one too many"})).await, Err(Error::TooManyRequests(_))));

    // the_token_is_nowhere_in_plain
    let secret = token2.split_once('.').unwrap().1.to_string();
    assert!(plain_anywhere(k, &secret).await.is_empty(), "the webhook's secret is kept only in the vault");
}

/// Meet's hosts and their controls: a Meeting record per call, made on the first join; hosts worked out from the room,
/// event or channel; mute, remove and end queued as jobs that call the meeting server after the commit; who may record.
async fn meet_hosts(t: &T, users: &HashMap<String, Ctx>, livekit: &Egress) {
    use ferrum_kernel::capability::Invocation;
    let (k, alice, bob) = (&t.k, &users["alice"], &users["bob"]);
    async fn control(k: &Kernel, who: &Ctx, action: &str, meeting: Uuid, params: Value, key: &str) -> Result<ferrum_kernel::capability::Receipt, Error> {
        k.invoke(who, Invocation::new(format!("comms.meeting.{action}"), json!({"id": meeting, "params": params})).key(key.to_string())).await
    }
    let join = |who: &'static str, kind: &'static str, id: Uuid| async move {
        t.call(Some(&users[who]), "POST", &format!("/meet/{kind}/{id}/token"), &[], Value::Null).await
    };
    let run = || async { while t.k.run_jobs_once(4).await.unwrap() > 0 {} };
    let calls = |method: &str| livekit.calls.lock().unwrap().iter().filter(|(p, _, _)| p.ends_with(method)).map(|(_, _, b)| b.clone()).collect::<Vec<_>>();
    let room = uid(&t.ok(alice, "POST", "/meet/rooms", &[], json!({"title": "Standup"})).await);

    // the_first_join_makes_one_meeting_record, with passes short-lived (DECISIONS: enough to connect)
    let (a, b) = tokio::join!(join("alice", "room", room), join("bob", "room", room));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a["meeting"], b["meeting"], "{a} {b}");
    let meeting: Uuid = a["meeting"].as_str().unwrap().parse().unwrap();
    let rows: i64 = t.scalar("select count(*) from e_meeting where tenant_id = $1 and room like '%' || replace($2::text, '-', '')", Some(room)).await;
    assert_eq!(rows, 1);
    let part = b["token"].as_str().unwrap().split('.').nth(1).unwrap().to_string();
    let pass: Value = serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap();
    let life = pass["exp"].as_i64().unwrap() - pass["nbf"].as_i64().unwrap();
    assert!(life <= 6 * 60, "a pass lasts minutes, not hours: {life} s");

    // a_rooms_creator_an_events_organizer_and_a_channels_owner_are_hosts
    assert_eq!((a["host"].clone(), b["host"].clone(), a["recording_by"].clone()), (json!(true), json!(false), json!("Everyone")));
    let soon = chrono::Utc::now() + chrono::Duration::hours(2);
    let iso = |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339();
    let event = uid(&Value::Object(
        k.insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Review", "starts_at": iso(soon), "ends_at": iso(soon + chrono::Duration::hours(1)), "visibility": "Public"})),
        )
        .await
        .unwrap(),
    ));
    assert_eq!(
        (join("alice", "event", event).await.unwrap()["host"].clone(), join("bob", "event", event).await.unwrap()["host"].clone()),
        (json!(true), json!(false))
    );
    let ch = uid(&t.ok(alice, "POST", "/chat/channels", &[], json!({"name": "hosts", "type": "Private", "members": ["bob@acme.test"]})).await);
    assert_eq!(
        (join("alice", "channel", ch).await.unwrap()["host"].clone(), join("bob", "channel", ch).await.unwrap()["host"].clone()),
        (json!(true), json!(false))
    );
    let dm = uid(&t.ok(bob, "POST", "/chat/direct", &[], json!({"user": "carol@acme.test"})).await);
    assert_eq!(
        (join("bob", "channel", dm).await.unwrap()["host"].clone(), join("carol", "channel", dm).await.unwrap()["host"].clone()),
        (json!(true), json!(true))
    );

    // a_non_host_is_refused_every_control
    let bobs = b["identity"].as_str().expect("the pass's identity is told to its holder").to_string();
    let alices = a["identity"].as_str().unwrap().to_string();
    for (action, params) in
        [("mute", json!({"identity": alices})), ("remove", json!({"identity": alices})), ("end", json!({})), ("set_recording", json!({"by": "Hosts"}))]
    {
        refused(control(k, bob, action, meeting, params, &format!("bob-{action}")).await, "forbidden");
    }
    refused(control(k, &users["dave"], "end", meeting, json!({}), "dave-end").await, "forbidden");

    // a_host_mutes_another_person: the microphone only
    let before = calls("MutePublishedTrack").len();
    assert_eq!(control(k, alice, "mute", meeting, json!({"identity": bobs}), "mute-1").await.unwrap().result, json!({"queued": true}));
    run().await;
    let muted = calls("MutePublishedTrack")[before..].to_vec();
    assert_eq!(muted.len(), 1, "{muted:?}");
    assert_eq!((muted[0]["identity"].clone(), muted[0]["track_sid"].clone(), muted[0]["muted"].clone()), (json!(bobs), json!("TR_mic"), json!(true)));
    refused(control(k, alice, "mute", meeting, json!({"identity": "bad identity!"}), "mute-bad").await, "invalid");

    // a_removed_member_gets_no_pass_for_six_hours
    refused(control(k, alice, "remove", meeting, json!({"identity": alices}), "remove-self").await, "invalid");
    control(k, alice, "remove", meeting, json!({"identity": bobs}), "remove-1").await.unwrap();
    run().await;
    assert!(calls("RemoveParticipant").iter().any(|c| c["identity"] == json!(bobs)));
    refused(join("bob", "room", room).await, "forbidden");
    join("alice", "room", room).await.expect("the host still joins");
    t.exec("update comms_meeting_denied set until = now() - interval '1 minute' where tenant_id = $1 and $2::uuid is null", None).await;
    join("bob", "room", room).await.expect("a pass again once the denial ended");

    // ending_the_meeting_deletes_the_room_once_for_one_key
    let deletes = |room_name: &str| calls("DeleteRoom").iter().filter(|c| c["room"] == json!(room_name)).count();
    let room_name = format!("{}-room-{}", t.tenant.simple(), room.simple());
    let before = deletes(&room_name);
    let first = control(k, alice, "end", meeting, json!({}), "end-1").await.unwrap();
    let again = control(k, alice, "end", meeting, json!({}), "end-1").await.unwrap();
    assert!(!first.repeated && again.repeated);
    run().await;
    assert_eq!(deletes(&room_name) - before, 1);

    // only_hosts_record_when_the_meeting_says_so
    assert_eq!(control(k, alice, "set_recording", meeting, json!({"by": "Hosts"}), "rec-1").await.unwrap().result, json!({"recording_by": "Hosts"}));
    refused(t.call(Some(bob), "POST", &format!("/meet/room/{room}/recordings"), &[], Value::Null).await, "forbidden");
    let rec = t.ok(alice, "POST", &format!("/meet/room/{room}/recordings"), &[], Value::Null).await;
    t.ok(alice, "POST", &format!("/meet/room/{room}/recordings/{}/stop", uid(&rec)), &[], Value::Null).await;

    // a_meeting_server_that_is_down_is_tried_again
    livekit.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    control(k, alice, "mute", meeting, json!({"identity": bobs}), "mute-down").await.unwrap();
    t.k.run_jobs_once(4).await.unwrap();
    let (status, error): (String, Option<String>) = {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let row = sqlx::query_as("select status, last_error from job where tenant_id = $1 and kind = 'comms.meet_command' order by created_at desc limit 1")
            .bind(t.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        row
    };
    assert_eq!(status, "queued", "kept to be tried again: {error:?}");
    livekit.refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    t.exec("update job set run_at = now() where tenant_id = $1 and kind = 'comms.meet_command' and status = 'queued' and $2::uuid is null", None).await;
    run().await;
    let done: i64 =
        t.scalar("select count(*) from job where tenant_id = $1 and kind = 'comms.meet_command' and status <> 'done' and $2::uuid is null", None).await;
    assert_eq!(done, 0, "every command was carried out");
}

/// Mail's sockets go where the platform's guard lets outbound calls go: an account whose SMTP or IMAP host is
/// loopback, or link-local as the cloud's metadata address is, or a name for one, is refused before any connection;
/// the private host the operator names (127.0.0.1 here) is reached.
async fn mail_sockets(t: &T, mgr: &Ctx, smtp: &Smtp, smtp_port: u16) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    smtp.set_mode(Mode::Accept);
    // An IMAP server that only counts who reaches it.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_port = listener.local_addr().unwrap().port();
    let reached = Arc::new(AtomicUsize::new(0));
    let counted = reached.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(sock);
        }
    });
    let account = |n: usize, host: &str| {
        obj(json!({
            "account_name": format!("Socket {n}"), "email_address": format!("socket{n}@acme.test"), "enable_outgoing": true,
            "smtp_host": host, "smtp_port": smtp_port, "smtp_security": "None",
            "enable_incoming": true, "imap_host": host, "imap_port": imap_port, "imap_security": "None",
            "imap_username": "socket", "imap_password": "imap-pass", "imap_folder": "INBOX",
        }))
    };
    let send = async |acc: Uuid| {
        let sent = t.ok(mgr, "POST", "/send", &[], json!({"to": "x@y.test", "subject": "Socket", "content": "Hi", "email_account": acc})).await;
        t.drain().await;
        t.comm(uid(&sent)).await
    };
    let before = smtp.count();
    for (n, host) in ["localhost", "::1", "169.254.169.254"].into_iter().enumerate() {
        let acc = uid(&Value::Object(t.k.insert(mgr, "EmailAccount", account(n, host)).await.expect("an account")));
        let doc = send(acc).await;
        assert_eq!(doc["status"], json!("Failed"), "{host}: refused for good, not retried: {doc:?}");
        assert!(doc.get("error").and_then(Value::as_str).is_some_and(|e| e.contains("private")), "{host}: {doc:?}");
        let polled = ferrum_app_comms::inbound::poll_account(&t.k, t.tenant, acc, &ferrum_app_comms::ImapConnector).await;
        assert!(format!("{polled:?}").contains("private"), "{host}: {polled:?}");
    }
    assert_eq!(smtp.count(), before, "no mail reached the server behind a refused address");
    assert_eq!(reached.load(Ordering::SeqCst), 0, "no IMAP connection was opened");
    // The operator named 127.0.0.1: the same servers are reached there.
    let named = uid(&Value::Object(t.k.insert(mgr, "EmailAccount", account(9, "127.0.0.1")).await.expect("an account")));
    assert_eq!(send(named).await["status"], json!("Sent"));
    assert_eq!(smtp.count(), before + 1);
    let polled = ferrum_app_comms::inbound::poll_account(&t.k, t.tenant, named, &ferrum_app_comms::ImapConnector).await;
    assert!(polled.is_err(), "the stand-in answers nothing");
    assert_eq!(reached.load(Ordering::SeqCst), 1, "the named host is reached");
    // Every session the SMTP stand-in saw in the whole scenario, delivered or refused, ended with QUIT, but the one whose
    // sender died.
    let st = smtp.0.lock().unwrap();
    assert!(st.sessions > 0 && st.quits + st.died == st.sessions, "{} sessions, {} ended with QUIT, {} died", st.sessions, st.quits, st.died);
}

/// A calendar and contacts app's session (CalDAV and CardDAV under `/dav`): discovery, an event
/// created, changed, answered and deleted from apps, a moved occurrence, reports, address books.
async fn calendar_apps(t: &T, users: &HashMap<String, Ctx>) {
    let (alice, bob, dave) = (&users["alice"], &users["bob"], &users["dave"]);
    let call = |who: &Ctx, method: &str, path: &str, headers: &[(&str, &str)], body: &str| {
        let mut req = t.request(Some(who), method, &format!("/dav/{}", path.trim_start_matches('/')), &[], body.as_bytes().to_vec(), "text/xml; charset=utf-8");
        for (k, v) in headers {
            req.headers.insert(k.to_string(), json!(v));
        }
        t.raw(req)
    };
    let text = |r: &SiteResponse| String::from_utf8_lossy(&r.body).into_owned();
    let header = |r: &SiteResponse, name: &str| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    let (a, b) = (format!("u/{}", alice.user), format!("u/{}", bob.user));
    let propfind = |props: &str| {
        format!(
            r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/"><d:prop>{props}</d:prop></d:propfind>"#
        )
    };

    // Discovery: who I am, where my calendar and address books are.
    let root = call(alice, "PROPFIND", "/", &[("depth", "0")], &propfind("<d:current-user-principal/>")).await.unwrap();
    assert_eq!(root.status, 207);
    assert!(text(&root).contains(&format!("<D:current-user-principal><D:href>/api/dav/comms/{a}/</D:href>")), "{}", text(&root));
    let me = text(
        &call(
            alice,
            "PROPFIND",
            &a,
            &[("depth", "0")],
            &propfind("<c:calendar-home-set/><card:addressbook-home-set/><d:displayname/><x:nothing xmlns:x=\"urn:x\"/>"),
        )
        .await
        .unwrap(),
    );
    for part in [
        format!("<C:calendar-home-set><D:href>/api/dav/comms/{a}/calendars/</D:href>"),
        format!("<CR:addressbook-home-set><D:href>/api/dav/comms/{a}/addressbooks/</D:href>"),
        "<D:displayname>Alice Rao</D:displayname>".into(),
        "<nothing xmlns=\"urn:x\"/></D:prop><D:status>HTTP/1.1 404 Not Found".into(),
    ] {
        assert!(me.contains(&part), "{part} in {me}");
    }
    let home = text(
        &call(
            alice,
            "PROPFIND",
            &format!("{a}/calendars"),
            &[("depth", "1")],
            &propfind("<d:resourcetype/><cs:getctag/><c:supported-calendar-component-set/>"),
        )
        .await
        .unwrap(),
    );
    assert!(
        home.contains(&format!("/api/dav/comms/{a}/calendars/default/")) && home.contains("<C:calendar/>") && home.contains("<C:comp name=\"VEVENT\"/>"),
        "{home}"
    );
    refused(call(alice, "PROPFIND", &format!("{b}/calendars/default"), &[], "").await, "not found");
    refused(call(dave, "PROPFIND", "/", &[], "").await, "forbidden");
    let options = call(alice, "OPTIONS", &a, &[], "").await.unwrap();
    assert!(header(&options, "dav").is_some_and(|d| d.contains("calendar-access") && d.contains("addressbook")));

    // An event from Alice's phone: guests, an alert, public.
    let day = (chrono::Utc::now() + chrono::Duration::days(3)).format("%Y%m%d").to_string();
    let event = |summary: &str, bob_answer: &str| {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\nBEGIN:VEVENT\r\nUID:ABC-1\r\nDTSTART;TZID=Asia/Kolkata:{day}T100000\r\n\
             DTEND;TZID=Asia/Kolkata:{day}T110000\r\nSUMMARY:{summary}\r\nCLASS:PUBLIC\r\nORGANIZER:mailto:alice@acme.test\r\n\
             ATTENDEE;PARTSTAT=ACCEPTED:mailto:alice@acme.test\r\nATTENDEE;CN=Bob Shah;PARTSTAT={bob_answer}:mailto:bob@acme.test\r\n\
             ATTENDEE;CN=Pat:mailto:pat@partner.test\r\nBEGIN:VALARM\r\nTRIGGER:-PT10M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    };
    let path = format!("{a}/calendars/default/ABC-1.ics");
    let created = call(alice, "PUT", &path, &[("if-none-match", "*")], &event("Plan review", "NEEDS-ACTION")).await.unwrap();
    assert_eq!(created.status, 201, "{}", text(&created));
    assert_eq!(header(&created, "etag"), None, "Ferrum keeps its own form of the event: apps read it back");
    let stored: Value = t
        .scalar(
            "select jsonb_build_object('owner', e.owner, 'subject', e.subject, 'visibility', e.visibility, 'starts_at', to_char(e.starts_at at time zone 'UTC', 'HH24:MI'), \
             'attendees', (select jsonb_agg(jsonb_build_array(a.email, a.response) order by a.idx) from e_calendar_event__attendees a where a.parent_id = e.id), \
             'reminders', (select jsonb_agg(r.minutes_before) from e_calendar_event__reminders r where r.parent_id = e.id)) \
             from e_calendar_event e where e.tenant_id = $1 and e.ical_uid = 'ABC-1' and $2::uuid is null",
            None,
        )
        .await;
    assert_eq!(
        stored,
        json!({"owner": "alice@acme.test", "subject": "Plan review", "visibility": "Public", "starts_at": "04:30",
               "attendees": [["bob@acme.test", "Needs Action"], ["pat@partner.test", "Needs Action"]], "reminders": [10]})
    );
    assert_eq!(call(alice, "PUT", &path, &[("if-none-match", "*")], &event("Again", "NEEDS-ACTION")).await.unwrap().status, 412);

    // Listing and reading it back: the same ETag both ways.
    let listing = text(&call(alice, "PROPFIND", &format!("{a}/calendars/default"), &[("depth", "1")], &propfind("<d:getetag/><cs:getctag/>")).await.unwrap());
    let got = call(alice, "GET", &path, &[], "").await.unwrap();
    let etag = header(&got, "etag").expect("an ETag");
    assert!(listing.contains(&format!("<D:href>/api/dav/comms/{a}/calendars/default/ABC-1.ics</D:href>")), "{listing}");
    assert!(listing.contains(&format!("<D:getetag>{}</D:getetag>", etag.replace('"', "&quot;"))), "{listing}");
    let ics = text(&got);
    for l in ["UID:ABC-1", "SUMMARY:Plan review", "ATTENDEE;CN=Bob Shah;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION", "TRIGGER:-PT10M", "CLASS:PUBLIC"] {
        assert!(ics.contains(l), "{l} in {ics}");
    }
    assert_eq!(header(&call(alice, "GET", &path, &[], "").await.unwrap(), "etag"), Some(etag.clone()), "the same event reads the same");

    // Bob accepts from his app; the organizer is told, and her next change keeps his answer.
    let bobs = format!("{b}/calendars/default/ABC-1.ics");
    assert_eq!(call(bob, "PUT", &bobs, &[], &event("Bob cannot rename it", "ACCEPTED")).await.unwrap().status, 204);
    assert_eq!(t.notifications(alice, "Bob Shah accepted: Plan review%").await, 1);
    assert_eq!(call(alice, "PUT", &path, &[("if-match", "\"stale\"")], &event("Plan review 2", "NEEDS-ACTION")).await.unwrap().status, 412);
    let etag = header(&call(alice, "GET", &path, &[], "").await.unwrap(), "etag").unwrap();
    assert_eq!(call(alice, "PUT", &path, &[("if-match", &etag)], &event("Plan review 2", "NEEDS-ACTION")).await.unwrap().status, 204);
    let after: Value = t
        .scalar(
            "select jsonb_build_array(e.subject, (select a.response from e_calendar_event__attendees a where a.parent_id = e.id and a.email = 'bob@acme.test')) \
             from e_calendar_event e where e.tenant_id = $1 and e.ical_uid = 'ABC-1' and $2::uuid is null",
            None,
        )
        .await;
    assert_eq!(after, json!(["Plan review 2", "Accepted"]), "only the organizer renames; a guest's answer is theirs");

    // A weekly series with one occurrence moved: the occurrence becomes an event of its own, once.
    let weekly = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:WEEK-1\r\nDTSTART:{day}T090000Z\r\nDTEND:{day}T093000Z\r\nSUMMARY:Sync\r\n\
         RRULE:FREQ=WEEKLY;COUNT=3\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:WEEK-1\r\nRECURRENCE-ID:{next}T090000Z\r\nDTSTART:{next}T110000Z\r\n\
         DTEND:{next}T113000Z\r\nSUMMARY:Sync (moved)\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        next = (chrono::Utc::now() + chrono::Duration::days(10)).format("%Y%m%d")
    );
    for _ in 0..2 {
        assert!(call(alice, "PUT", &format!("{a}/calendars/default/WEEK-1.ics"), &[], &weekly).await.unwrap().status < 300);
    }
    let moved: Vec<String> = t
        .scalar("select array_agg(subject || ' ' || to_char(starts_at at time zone 'UTC', 'HH24:MI')) from e_calendar_event where tenant_id = $1 and ical_uid like 'WEEK-1-%' and $2::uuid is null", None)
        .await;
    assert_eq!(moved, vec!["Sync (moved) 11:00".to_string()]);
    let series = text(&call(alice, "GET", &format!("{a}/calendars/default/WEEK-1.ics"), &[], "").await.unwrap());
    assert!(series.contains("RRULE:FREQ=WEEKLY;COUNT=3") && series.contains("EXDATE:"), "{series}");

    // Reports: a multiget (with a name that is not there) and a query for a past range.
    let multiget = format!(
        r#"<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop>
           <d:href>/api/dav/comms/{a}/calendars/default/ABC-1.ics</d:href><d:href>/api/dav/comms/{a}/calendars/default/missing.ics</d:href></c:calendar-multiget>"#
    );
    let report = text(&call(alice, "REPORT", &format!("{a}/calendars/default"), &[("depth", "1")], &multiget).await.unwrap());
    assert!(report.contains("SUMMARY:Plan review 2") && report.contains("missing.ics</D:href><D:status>HTTP/1.1 404 Not Found"), "{report}");
    let past = r#"<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="20200101T000000Z" end="20200201T000000Z"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#;
    let query = text(&call(alice, "REPORT", &format!("{a}/calendars/default"), &[("depth", "1")], past).await.unwrap());
    assert!(query.contains("WEEK-1.ics") && !query.contains("ABC-1.ics"), "a repeating event may fall in any range; a single one only in its own: {query}");
    let sync = r#"<d:sync-collection xmlns:d="DAV:"><d:sync-token/><d:prop><d:getetag/></d:prop></d:sync-collection>"#;
    // Since 0.18 a sync-collection report is answered: an empty token lists all, with the token to send next time.
    let synced = call(alice, "REPORT", &format!("{a}/calendars/default"), &[], sync).await.unwrap();
    assert!(synced.status == 207 && text(&synced).contains("<D:sync-token>http://ferrum.invalid/sync/") && text(&synced).contains("WEEK-1.ics"));

    // What Ferrum cannot keep is refused, not changed.
    let odd = |rule: &str, start: &str| {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ODD\r\nDTSTART{start}\r\nSUMMARY:Odd\r\n{rule}END:VEVENT\r\nEND:VCALENDAR\r\n")
    };
    for body in [odd("RRULE:FREQ=MINUTELY\r\n", &format!(":{day}T090000Z")), odd("", &format!(";TZID=Mars/Olympus:{day}T090000"))] {
        let r = call(alice, "PUT", &format!("{a}/calendars/default/ODD.ics"), &[], &body).await.unwrap();
        assert!(r.status == 403 && text(&r).contains("valid-calendar-object-resource"), "{}", text(&r));
    }

    // Deleting: a guest declines; the organizer cancels.
    assert_eq!(call(bob, "DELETE", &bobs, &[], "").await.unwrap().status, 204);
    let bobs_list = text(&call(bob, "PROPFIND", &format!("{b}/calendars/default"), &[("depth", "1")], &propfind("<d:getetag/>")).await.unwrap());
    assert!(!bobs_list.contains("ABC-1.ics"), "a declined invitation leaves the calendar: {bobs_list}");
    let etag = header(&call(alice, "GET", &path, &[], "").await.unwrap(), "etag").unwrap();
    assert_eq!(call(alice, "DELETE", &path, &[("if-match", &etag)], "").await.unwrap().status, 204);
    assert_eq!(t.scalar::<i64>("select count(*) from e_calendar_event where tenant_id = $1 and ical_uid = 'ABC-1' and $2::uuid is null", None).await, 0);
    refused(call(alice, "GET", &path, &[], "").await, "not found");

    // Address books: colleagues, and the workspace's shared contacts (the platform's, which Comms
    // depends on), empty until someone adds one.
    let books = text(&call(alice, "PROPFIND", &format!("{a}/addressbooks"), &[("depth", "1")], &propfind("<d:resourcetype/><d:displayname/>")).await.unwrap());
    assert!(books.contains("addressbooks/colleagues/") && books.contains("<CR:addressbook/>") && books.contains("addressbooks/contacts/"), "{books}");
    let none = text(&call(alice, "PROPFIND", &format!("{a}/addressbooks/contacts"), &[("depth", "1")], &propfind("<d:getetag/>")).await.unwrap());
    assert!(!none.contains(".vcf"), "{none}");
    let card_multiget = format!(
        r#"<card:addressbook-multiget xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:prop><d:getetag/><card:address-data/></d:prop><d:href>/api/dav/comms/{a}/addressbooks/colleagues/{}.vcf</d:href></card:addressbook-multiget>"#,
        bob.user
    );
    let cards = text(&call(alice, "REPORT", &format!("{a}/addressbooks/colleagues"), &[], &card_multiget).await.unwrap());
    assert!(cards.contains("FN:Bob Shah") && cards.contains("EMAIL;TYPE=INTERNET,PREF:bob@acme.test") && cards.contains("N:Shah;Bob;;;"), "{cards}");
    let put_card = call(alice, "PUT", &format!("{a}/addressbooks/colleagues/{}.vcf", bob.user), &[], "BEGIN:VCARD\r\nEND:VCARD\r\n").await.unwrap();
    assert_eq!(put_card.status, 403, "address books are read-only");
    let patch = r#"<d:propertyupdate xmlns:d="DAV:" xmlns:a="http://apple.com/ns/ical/"><d:set><d:prop><a:calendar-color>#FF0000FF</a:calendar-color></d:prop></d:set></d:propertyupdate>"#;
    let patched = text(&call(alice, "PROPPATCH", &format!("{a}/calendars/default"), &[], patch).await.unwrap());
    assert!(patched.contains("<A:calendar-color/></D:prop><D:status>HTTP/1.1 403 Forbidden"), "{patched}");
}

/// Hosted mailboxes on a real Stalwart (`FERRUM_MAIL_URL`, `FERRUM_MAIL_ADMIN`,
/// `FERRUM_MAIL_ADMIN_SECRET`; `tests/stalwart.sh` starts one): skipped without one.
/// Several calendars and sharing them (0.17): THE access rule, from every route that reads or
/// writes events, at each level and unshared; a leaver loses access; the owner removes it at once.
async fn calendar_sharing(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    // Edit goes to Meera (a Comms User too); Erin is a Comms User nothing is shared with.
    let erin_id = t.k.create_user(admin, "erin@acme.test", "Erin Elsewhere", Some(PASSWORD), &["Comms User".to_string()], false).await.expect("user");
    let erin = t.k.load_ctx(t.tenant, erin_id, None, "it".into()).await.unwrap();
    let (alice, bob, carol, dave, mgr) = (&users["alice"], &users["bob"], &users["carol"], &users["mgr"], &erin);
    let cals = |v: &Value| v["calendars"].as_array().unwrap().clone();
    let mine = cals(&t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await);
    let personal = mine.iter().find(|c| c["is_default"] == json!(true)).expect("a default calendar for everyone").clone();
    assert_eq!(personal["name"], json!("Personal"));
    let personal_id = personal["id"].as_str().unwrap().to_string();
    // Every event of Alice's is in one of her calendars.
    let loose: i64 = t
        .scalar("select count(*) from e_calendar_event where tenant_id = $1 and owner = 'alice@acme.test' and calendar is null and $2::uuid is null", None)
        .await;
    assert_eq!(loose, 0);
    let team = t
        .ok(alice, "POST", "/calendar/calendars", &[], json!({"name": "Team", "tone": "green", "shares": [
            {"person": "bob@acme.test", "level": "Free/busy"}, {"person": "carol@acme.test", "level": "Details"}, {"person": "mgr@acme.test", "level": "Edit"}]}))
        .await;
    let team_id = team["id"].as_str().unwrap().to_string();
    refused(
        t.call(Some(alice), "POST", "/calendar/calendars", &[], json!({"name": "X", "shares": [{"person": "nobody@acme.test", "level": "Edit"}]})).await,
        "invalid",
    );
    let k = &t.k;
    let made = k
        .insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Salary review", "location": "Room 9", "description": "Numbers", "calendar": team_id,
            "starts_at": "2027-03-10T10:00:00Z", "ends_at": "2027-03-10T11:00:00Z", "timezone": "Europe/London"})),
        )
        .await
        .unwrap();
    let ev = uid(&Value::Object(made.clone()));
    k.insert(alice, "CalendarEvent", obj(json!({"subject": "Doctor", "calendar": team_id, "visibility": "Busy only", "starts_at": "2027-03-11T10:00:00Z", "ends_at": "2027-03-11T11:00:00Z"})))
        .await
        .unwrap();
    // Alice cannot put an event in someone else's calendar.
    let bobs = cals(&t.ok(bob, "GET", "/calendar/calendars", &[], Value::Null).await).into_iter().find(|c| c["is_default"] == json!(true)).unwrap();
    refused(
        k.insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Sneaky", "calendar": bobs["id"], "starts_at": "2027-03-12T10:00:00Z", "ends_at": "2027-03-12T11:00:00Z"})),
        )
        .await,
        "invalid",
    );
    // Shared calendars are listed for the people they are shared with, with the owner's name and their level; only the owner sees the list of shares.
    for (who, level) in [(bob, "free_busy"), (carol, "details"), (dave, "edit")] {
        let theirs = cals(&t.ok(who, "GET", "/calendar/calendars", &[], Value::Null).await);
        let shared = theirs.iter().find(|c| c["id"] == json!(team_id)).unwrap_or_else(|| panic!("{} sees Team", who.email));
        assert_eq!(
            (shared["level"].as_str(), shared["shares"].as_array().map(Vec::len), shared["owner"].as_str()),
            (Some(level), Some(0), Some("alice@acme.test"))
        );
    }
    assert!(!cals(&t.ok(mgr, "GET", "/calendar/calendars", &[], Value::Null).await).iter().any(|c| c["id"] == json!(team_id)), "not shared");
    let all = cals(&t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await);
    assert_eq!(all.iter().find(|c| c["id"] == json!(team_id)).unwrap()["shares"].as_array().unwrap().len(), 3);

    // Every route, every level.
    let range = [("from", "2027-03-01"), ("to", "2027-03-31")];
    let titles = |v: &Value| {
        v["occurrences"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["calendar"] == json!(team_id))
            .map(|o| o["subject"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
    };
    let listed = |ctx: &Ctx| {
        let ctx = ctx.clone();
        async move { t.ok(&ctx, "GET", "/calendar/events", &range, Value::Null).await }
    };
    assert_eq!(titles(&listed(alice).await), ["Salary review", "Doctor"]);
    let b = listed(bob).await;
    assert_eq!(titles(&b), ["Busy", "Busy"], "free/busy sees when, as Busy");
    assert!(!b.to_string().contains("Room 9") && !b.to_string().contains("Numbers") && !b.to_string().contains("Salary"), "{b}");
    assert_eq!(titles(&listed(carol).await), ["Salary review", "Busy"], "details, but a busy-only event stays busy");
    assert_eq!(titles(&listed(dave).await), ["Salary review", "Busy"]);
    assert!(titles(&listed(mgr).await).is_empty(), "not shared: nothing");
    for (who, n) in [(bob, 0), (carol, 1), (dave, 1), (mgr, 0)] {
        let q = t.ok(who, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31"), ("q", "Salary")], Value::Null).await;
        assert_eq!(q["occurrences"].as_array().unwrap().len(), n, "events?q= as {}", who.email);
        let bar = t.ok(who, "GET", "/calendar/search", &[("q", "Salary")], Value::Null).await;
        assert_eq!(bar["results"].as_array().unwrap().len(), n, "bar search as {}: {bar}", who.email);
        let busy_only = t.ok(who, "GET", "/calendar/search", &[("q", "Doctor")], Value::Null).await;
        assert_eq!(busy_only["results"].as_array().unwrap().len(), 0, "a busy-only title is found by nobody but its organizer");
    }
    let path = format!("/calendar/events/{ev}");
    refused(t.call(Some(bob), "GET", &path, &[], Value::Null).await, "not found");
    refused(t.call(Some(mgr), "GET", &path, &[], Value::Null).await, "not found");
    assert_eq!(t.ok(carol, "GET", &path, &[], Value::Null).await["level"], json!("details"));
    // Free/busy of Alice, asked by someone she shares nothing with: times only.
    let fb = t.ok(mgr, "POST", "/calendar/freebusy", &[], json!({"users": ["alice@acme.test"], "from": "2027-03-10", "to": "2027-03-11"})).await;
    assert_eq!(fb["busy"]["alice@acme.test"].as_array().unwrap().len(), 1);
    assert!(!fb.to_string().contains("Salary"));
    // The feed, the export and CalDAV carry a person's own calendar, never what is shared with them.
    let export = t.raw(t.request(Some(carol), "GET", "/calendar/export", &[], vec![], "text/plain")).await.unwrap();
    assert!(!String::from_utf8_lossy(&export.body).contains("Salary"));
    let report = r#"<?xml version="1.0"?><c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"/></c:filter></c:calendar-query>"#;
    for who in [bob, carol, dave] {
        let mut req = t.request(Some(who), "REPORT", &format!("/dav/u/{}/calendars/default/", who.user), &[], report.as_bytes().to_vec(), "text/xml");
        req.headers.insert("depth".into(), json!("1"));
        let r = t.raw(req).await.unwrap();
        assert!(r.status == 207 && !String::from_utf8_lossy(&r.body).contains("Salary"), "CalDAV as {}", who.email);
    }
    // The records API stays the organizer's and guests'.
    refused(k.get(carol, "CalendarEvent", ev, false).await, "not found");
    // Changes: only "make changes".
    refused(t.call(Some(bob), "PATCH", &path, &[], json!({"subject": "x"})).await, "not found");
    refused(t.call(Some(carol), "PATCH", &path, &[], json!({"subject": "x"})).await, "forbidden");
    refused(t.call(Some(mgr), "PATCH", &path, &[], json!({"subject": "x"})).await, "not found");
    refused(t.call(Some(dave), "PATCH", &path, &[], json!({"owner": "mgr@acme.test"})).await, "invalid");
    t.ok(dave, "PATCH", &path, &[], json!({"subject": "Salary review (moved)", "starts_at": "2027-03-10T12:00:00Z", "ends_at": "2027-03-10T13:00:00Z"})).await;
    assert_eq!(k.get(alice, "CalendarEvent", ev, false).await.unwrap()["subject"], json!("Salary review (moved)"));

    // A leaver loses access; so does someone the owner removes, at once.
    let set_active = |who: &'static str, on: bool| async move {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query("update app_user set is_active = $3 where tenant_id = $1 and email = $2")
            .bind(t.tenant)
            .bind(format!("{who}@acme.test"))
            .bind(on)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    set_active("carol", false).await;
    assert!(titles(&listed(carol).await).is_empty(), "a leaver sees nothing of it");
    set_active("carol", true).await;
    set_active("alice", false).await;
    assert!(titles(&listed(carol).await).is_empty(), "nor does anyone, once its owner has left");
    set_active("alice", true).await;
    t.ok(
        alice,
        "PATCH",
        &format!("/calendar/calendars/{team_id}"),
        &[],
        json!({"shares": [{"person": "bob@acme.test", "level": "Free/busy"}, {"person": "carol@acme.test", "level": "Details"}]}),
    )
    .await;
    refused(t.call(Some(dave), "PATCH", &path, &[], json!({"subject": "y"})).await, "not found");
    assert!(titles(&listed(dave).await).is_empty());

    // Only the owner changes a calendar; deleting one says where its events go.
    refused(t.call(Some(carol), "PATCH", &format!("/calendar/calendars/{team_id}"), &[], json!({"name": "Mine"})).await, "not found");
    refused(t.call(Some(alice), "DELETE", &format!("/calendar/calendars/{team_id}"), &[], Value::Null).await, "invalid");
    refused(t.call(Some(alice), "DELETE", &format!("/calendar/calendars/{personal_id}"), &[("events", "delete")], Value::Null).await, "invalid");
    let gone = t.ok(alice, "DELETE", &format!("/calendar/calendars/{team_id}"), &[("events", &format!("move:{personal_id}"))], Value::Null).await;
    assert_eq!(gone["events"], json!(2));
    assert_eq!(k.get(alice, "CalendarEvent", ev, false).await.unwrap()["calendar"], json!(personal_id));
    assert!(titles(&listed(carol).await).is_empty());

    // Erin leaves again, so later counts of the team are as they were.
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update app_user set is_active = false where tenant_id = $1 and email = 'erin@acme.test'").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

/// Comms 0.18: someone with "make changes" (here through a group) adds to and changes a calendar
/// that is not theirs, a repeating event's series included; the group's members are read on each
/// request; and every new route refuses a free-and-busy viewer, a details viewer and a stranger.
async fn calendar_delegates(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>) {
    let (alice, bob, carol, mgr) = (&users["alice"], &users["bob"], &users["carol"], &users["mgr"]);
    let k = &t.k;
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("insert into role (tenant_id, name, description) values ($1, 'Planners', 'Plans the week')").bind(t.tenant).execute(&mut *tx).await.unwrap();
    sqlx::query("insert into role (tenant_id, name) values ($1, 'plugin:demo-connector')").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    k.set_user_roles(admin, carol.user, &["Comms User".to_string(), "Planners".to_string()]).await.unwrap();
    let carol = &k.load_ctx(t.tenant, carol.user, None, "it".into()).await.unwrap();
    let groups = t.ok(alice, "GET", "/calendar/groups", &[], Value::Null).await;
    assert!(groups["groups"].as_array().unwrap().iter().any(|g| g["name"] == json!("Planners") && g["members"] == json!(1)), "{groups}");
    assert!(!groups.to_string().contains("plugin:"), "plugins' own roles are not groups of people");
    refused(
        t.call(Some(alice), "POST", "/calendar/calendars", &[], json!({"name": "X", "shares": [{"role": "Nobody's group", "level": "Edit"}]})).await,
        "invalid",
    );
    let ops = t
        .ok(
            alice,
            "POST",
            "/calendar/calendars",
            &[],
            json!({"name": "Ops", "shares": [{"role": "Planners", "level": "Edit"},
            {"person": "bob@acme.test", "level": "Free/busy"}, {"role": "Sales User", "level": "Details"}]}),
        )
        .await;
    let ops_id = ops["id"].as_str().unwrap().to_string();
    let mine = t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await;
    let listed = mine["calendars"].as_array().unwrap().iter().find(|c| c["id"] == json!(ops_id)).unwrap().clone();
    assert!(listed["shares"].as_array().unwrap().contains(&json!({"role": "Planners", "level": "Edit"})), "{listed}");
    let level_of = |v: &Value| v["calendars"].as_array().unwrap().iter().find(|c| c["id"] == json!(ops_id)).map(|c| c["level"].as_str().unwrap().to_string());
    assert_eq!(level_of(&t.ok(carol, "GET", "/calendar/calendars", &[], Value::Null).await).as_deref(), Some("edit"), "through the group");
    // Bob holds Sales User (details) and is named free/busy: the higher of the two.
    assert_eq!(level_of(&t.ok(bob, "GET", "/calendar/calendars", &[], Value::Null).await).as_deref(), Some("details"));

    // Carol makes a weekly event in Alice's calendar: Alice is its organizer, Carol its creator.
    let made = t
        .ok(
            carol,
            "POST",
            "/calendar/events",
            &[],
            json!({"calendar": ops_id, "subject": "Planning", "starts_at": "2027-03-01T09:00:00Z",
            "ends_at": "2027-03-01T10:00:00Z", "timezone": "Europe/London", "recurrence": "FREQ=WEEKLY;COUNT=4", "attendees": [{"email": "mgr@acme.test"}]}),
        )
        .await;
    let ev = uid(&made);
    assert_eq!(made["owner"], json!("alice@acme.test"));
    assert_eq!(made["created_by"], json!(carol.user.to_string()));
    let detail = t.ok(alice, "GET", &format!("/calendar/events/{ev}"), &[], Value::Null).await;
    assert_eq!(detail["created_by"], json!("Carol Diaz"));
    assert_eq!(t.notifications(mgr, "Invitation: Planning").await, 1, "the guest is invited, by the organizer's event");
    refused(t.call(Some(carol), "POST", "/calendar/events", &[], json!({"calendar": ops_id, "subject": "x", "owner": "carol@acme.test"})).await, "invalid");
    refused(
        t.call(
            Some(carol),
            "POST",
            "/calendar/events",
            &[],
            json!({"subject": "no calendar", "starts_at": "2027-03-02T09:00:00Z", "ends_at": "2027-03-02T10:00:00Z"}),
        )
        .await,
        "invalid",
    );
    // The whole event, for the editor and for series changes.
    let record = format!("/calendar/events/{ev}/record");
    let doc = t.ok(carol, "GET", &record, &[], Value::Null).await;
    assert_eq!((doc["level"].as_str(), doc["recurrence"].as_str()), (Some("edit"), Some("FREQ=WEEKLY;COUNT=4")));
    // The three series scopes, as the interface makes them: this one (skipped, plus an event of its own), this and following (the series ends), all (deleted).
    let path = format!("/calendar/events/{ev}");
    let version = doc["version"].as_i64().unwrap().to_string();
    let mut req = t.request(
        Some(carol),
        "PATCH",
        &path,
        &[],
        json!({"recurrence_exceptions": ["2027-03-08T09:00:00.000Z"]}).to_string().into_bytes(),
        "application/json",
    );
    req.headers.insert("if-match".into(), json!(version));
    assert_eq!(t.raw(req).await.unwrap().status, 200);
    let mut stale = t.request(Some(carol), "PATCH", &path, &[], json!({"subject": "late"}).to_string().into_bytes(), "application/json");
    stale.headers.insert("if-match".into(), json!(version));
    assert!(t.raw(stale).await.is_err(), "a change made on an old version is refused");
    let one = t
        .ok(
            carol,
            "POST",
            "/calendar/events",
            &[],
            json!({"calendar": ops_id, "subject": "Planning (moved)", "starts_at": "2027-03-08T11:00:00Z", "ends_at": "2027-03-08T12:00:00Z"}),
        )
        .await;
    t.ok(carol, "PATCH", &path, &[], json!({"recurrence": "FREQ=WEEKLY;UNTIL=20270315T000000Z"})).await;
    let listed = t.ok(alice, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31")], Value::Null).await;
    let starts: Vec<&str> =
        listed["occurrences"].as_array().unwrap().iter().filter(|o| o["event"] == json!(ev.to_string())).map(|o| o["start"].as_str().unwrap()).collect();
    assert_eq!(starts, ["2027-03-01T09:00:00.000Z"], "the 8th skipped, the 15th on ended");
    // Moving it to Carol's own calendar would make Carol its organizer: refused.
    let carols = t.ok(carol, "GET", "/calendar/calendars", &[], Value::Null).await;
    let own = carols["calendars"].as_array().unwrap().iter().find(|c| c["is_default"] == json!(true)).unwrap()["id"].clone();
    refused(t.call(Some(carol), "PATCH", &path, &[], json!({"calendar": own})).await, "invalid");

    // Every new route, at every other level: free/busy, details, and nothing shared.
    let frank_id = k.create_user(admin, "frank@acme.test", "Frank Far", Some(PASSWORD), &["Comms User".to_string()], false).await.expect("user");
    let stranger = &k.load_ctx(t.tenant, frank_id, None, "it".into()).await.unwrap();
    for (who, kind) in [(stranger, "not found"), (bob, "forbidden")] {
        refused(
            t.call(
                Some(who),
                "POST",
                "/calendar/events",
                &[],
                json!({"calendar": ops_id, "subject": "x", "starts_at": "2027-03-02T09:00:00Z", "ends_at": "2027-03-02T10:00:00Z"}),
            )
            .await,
            kind,
        );
        refused(t.call(Some(who), "GET", &record, &[], Value::Null).await, kind);
        refused(t.call(Some(who), "PATCH", &path, &[], json!({"subject": "x"})).await, kind);
        refused(t.call(Some(who), "DELETE", &path, &[], Value::Null).await, kind);
    }
    // Bob as free/busy only: the group share removed, so only his own share counts.
    t.ok(
        alice,
        "PATCH",
        &format!("/calendar/calendars/{ops_id}"),
        &[],
        json!({"shares": [{"role": "Planners", "level": "Edit"}, {"person": "bob@acme.test", "level": "Free/busy"}]}),
    )
    .await;
    refused(
        t.call(
            Some(bob),
            "POST",
            "/calendar/events",
            &[],
            json!({"calendar": ops_id, "subject": "x", "starts_at": "2027-03-02T09:00:00Z", "ends_at": "2027-03-02T10:00:00Z"}),
        )
        .await,
        "not found",
    );
    for (m, body) in [("GET", Value::Null), ("PATCH", json!({"subject": "x"})), ("DELETE", Value::Null)] {
        let p = if m == "GET" { record.clone() } else { path.clone() };
        let r = t.call(Some(bob), m, &p, &[], body).await;
        assert!(format!("{r:?}").find("Planning").is_none(), "a free/busy viewer never reads the title");
        refused(r, "not found");
    }
    let fb = t.ok(bob, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31")], Value::Null).await;
    assert!(!fb.to_string().contains("Planning"), "{fb}");
    let groups = t.ok(bob, "GET", "/calendar/groups", &[], Value::Null).await;
    assert!(!groups.to_string().contains("Ops"), "the groups list names roles, never calendars");

    // CalDAV: each calendar its own collection; shared ones read-write for "make changes", busy-only for free/busy.
    let dav = |who: &Ctx, method: &str, path: String, body: &str, depth: Option<&str>| {
        let mut req = t.request(Some(who), method, &path, &[], body.as_bytes().to_vec(), "text/xml");
        if let Some(d) = depth {
            req.headers.insert("depth".into(), json!(d));
        }
        req
    };
    let text = |r: &SiteResponse| String::from_utf8_lossy(&r.body).to_string();
    let home = r#"<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/" xmlns:a="http://apple.com/ns/ical/"><d:prop><d:displayname/><d:resourcetype/><d:current-user-privilege-set/><cs:getctag/><d:sync-token/><a:calendar-color/></d:prop></d:propfind>"#;
    let listing = t.raw(dav(carol, "PROPFIND", format!("/dav/u/{}/calendars/", carol.user), home, Some("1"))).await.unwrap();
    let body = text(&listing);
    assert_eq!(listing.status, 207);
    let ops_href = format!("/api/dav/comms/u/{}/calendars/{ops_id}/", carol.user);
    let ops_part = body.split("<D:response>").find(|r| r.contains(&ops_href)).unwrap_or_else(|| panic!("Ops listed for Carol: {body}")).to_string();
    assert!(ops_part.contains("Ops (Alice Rao)") && ops_part.contains("<D:write/>") && ops_part.contains("#16A34AFF"), "{ops_part}");
    assert!(body.contains(&format!("/api/dav/comms/u/{}/calendars/default/", carol.user)), "the default collection stays where phones have it");
    // Carol's phone adds an event to Alice's calendar: Alice organizes it.
    let phone = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Apple Inc.//iOS 18//EN\r\nBEGIN:VEVENT\r\nUID:PHONE-1\r\nDTSTAMP:20270201T000000Z\r\nDTSTART:20270305T150000Z\r\nDTEND:20270305T160000Z\r\nSUMMARY:Phoned in\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let put = t.raw(dav(carol, "PUT", format!("/dav/u/{}/calendars/{ops_id}/PHONE-1.ics", carol.user), phone, None)).await.unwrap();
    assert_eq!(put.status, 201, "{}", text(&put));
    let phoned: (String, String) = {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let v = sqlx::query_as("select owner, calendar::text from e_calendar_event where tenant_id = $1 and subject = 'Phoned in'")
            .bind(t.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        v
    };
    assert_eq!(phoned, ("alice@acme.test".to_string(), ops_id.clone()));
    // Bob (free and busy): the collection is there, read-only, its events "Busy" with times only.
    let query = r#"<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"/></c:filter></c:calendar-query>"#;
    let seen = t.raw(dav(bob, "REPORT", format!("/dav/u/{}/calendars/{ops_id}/", bob.user), query, Some("1"))).await.unwrap();
    let seen = text(&seen);
    assert!(
        seen.contains("SUMMARY:Busy")
            && !seen.contains("Planning")
            && !seen.contains("Phoned")
            && !seen.contains("mgr@acme.test")
            && !seen.contains("ORGANIZER"),
        "{seen}"
    );
    let refused_put = t.raw(dav(bob, "PUT", format!("/dav/u/{}/calendars/{ops_id}/BOB.ics", bob.user), &phone.replace("PHONE-1", "BOB"), None)).await.unwrap();
    assert_eq!(refused_put.status, 403);
    let bob_home = text(&t.raw(dav(bob, "PROPFIND", format!("/dav/u/{}/calendars/", bob.user), home, Some("1"))).await.unwrap());
    let bob_ops = bob_home.split("<D:response>").find(|r| r.contains(&format!("calendars/{ops_id}/"))).unwrap().to_string();
    assert!(!bob_ops.contains("<D:write/>"), "read-only: {bob_ops}");
    // A stranger has no such collection.
    refused(t.raw(dav(stranger, "PROPFIND", format!("/dav/u/{}/calendars/{ops_id}/", stranger.user), home, Some("0"))).await, "not found");
    // Sync tokens: none given lists everything with a token; the same token says nothing new; a stale one makes the app list again.
    let sync = |token: &str| {
        format!(
            r#"<d:sync-collection xmlns:d="DAV:"><d:sync-token>{token}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>"#
        )
    };
    let first = text(&t.raw(dav(carol, "REPORT", format!("/dav/u/{}/calendars/{ops_id}/", carol.user), &sync(""), None)).await.unwrap());
    let token = first.split("<D:sync-token>").nth(1).and_then(|r| r.split("</D:sync-token>").next()).unwrap().to_string();
    assert!(first.contains("PHONE-1.ics"), "{first}");
    let again = text(&t.raw(dav(carol, "REPORT", format!("/dav/u/{}/calendars/{ops_id}/", carol.user), &sync(&token), None)).await.unwrap());
    assert!(!again.contains("PHONE-1.ics") && again.contains(&token), "{again}");
    let stale = t.raw(dav(carol, "REPORT", format!("/dav/u/{}/calendars/{ops_id}/", carol.user), &sync("http://ferrum.invalid/sync/old"), None)).await.unwrap();
    assert!(stale.status == 403 && text(&stale).contains("valid-sync-token"));
    // A calendar made from the phone.
    let mk = r#"<c:mkcalendar xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/"><d:set><d:prop><d:displayname>From the phone</d:displayname><a:calendar-color>#D97706</a:calendar-color></d:prop></d:set></c:mkcalendar>"#;
    let made_cal = t.raw(dav(carol, "MKCALENDAR", format!("/dav/u/{}/calendars/2F1C-NEW/", carol.user), mk, None)).await.unwrap();
    assert_eq!(made_cal.status, 201);
    let mine_now = t.ok(carol, "GET", "/calendar/calendars", &[], Value::Null).await;
    assert!(mine_now["calendars"].as_array().unwrap().iter().any(|c| c["name"] == json!("From the phone") && c["tone"] == json!("amber")), "{mine_now}");
    let into = t
        .raw(dav(
            carol,
            "PUT",
            format!("/dav/u/{}/calendars/2F1C-NEW/N1.ics", carol.user),
            &phone.replace("PHONE-1", "N1").replace("Phoned in", "On the phone"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(into.status, 201);
    assert_eq!(t.raw(dav(carol, "MKCALENDAR", format!("/dav/u/{}/calendars/2F1C-NEW/", carol.user), mk, None)).await.unwrap().status, 405);

    // Carol leaves the group: her next request has no access.
    k.set_user_roles(admin, carol.user, &["Comms User".to_string()]).await.unwrap();
    assert_eq!(level_of(&t.ok(carol, "GET", "/calendar/calendars", &[], Value::Null).await), None);
    refused(t.call(Some(carol), "GET", &record, &[], Value::Null).await, "not found");
    refused(t.call(Some(carol), "DELETE", &format!("/calendar/events/{}", uid(&one)), &[], Value::Null).await, "not found");
    // Back in the group, she deletes all of the series (the guest is told).
    k.set_user_roles(admin, carol.user, &["Comms User".to_string(), "Planners".to_string()]).await.unwrap();
    t.ok(carol, "DELETE", &path, &[], Value::Null).await;
    t.ok(carol, "DELETE", &format!("/calendar/events/{}", uid(&one)), &[], Value::Null).await;
    assert_eq!(t.notifications(mgr, "Cancelled: Planning").await, 1);
    refused(k.get(alice, "CalendarEvent", ev, false).await, "not found");
    // The owner uses the same route for her own calendar.
    let own_ev = t
        .ok(
            alice,
            "POST",
            "/calendar/events",
            &[],
            json!({"calendar": ops_id, "subject": "Mine", "starts_at": "2027-03-03T09:00:00Z", "ends_at": "2027-03-03T10:00:00Z"}),
        )
        .await;
    t.ok(alice, "DELETE", &format!("/calendar/events/{}", uid(&own_ev)), &[], Value::Null).await;
    k.set_user_roles(admin, carol.user, &["Comms User".to_string()]).await.unwrap();
    t.ok(alice, "DELETE", &format!("/calendar/calendars/{ops_id}"), &[("events", "delete")], Value::Null).await;
    let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("update app_user set is_active = false where tenant_id = $1 and email = 'frank@acme.test'").bind(t.tenant).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

/// What a stand-in feed server answers: status, extra headers and body; and the If-None-Match it was sent last.
#[derive(Clone, Default)]
struct Feed {
    answer: Arc<Mutex<(u16, Vec<(String, String)>, Vec<u8>)>>,
    asked_with: Arc<Mutex<Option<String>>>,
}

impl Feed {
    async fn start() -> (Feed, String) {
        let feed = Feed::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/cal.ics", listener.local_addr().unwrap());
        let f = feed.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                let f = f.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(sock);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line).await;
                    let mut inm = None;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h.trim_end().is_empty() {
                            break;
                        }
                        if let Some((n, v)) = h.trim_end().split_once(':')
                            && n.eq_ignore_ascii_case("if-none-match")
                        {
                            inm = Some(v.trim().to_string());
                        }
                    }
                    *f.asked_with.lock().unwrap() = inm.clone();
                    let (status, headers, body) = f.answer.lock().unwrap().clone();
                    let etag = headers.iter().find(|(n, _)| n == "etag").map(|(_, v)| v.clone());
                    let (status, body) = if inm.is_some() && inm == etag { (304, vec![]) } else { (status, body) };
                    let mut head = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
                    for (n, v) in &headers {
                        head.push_str(&format!("{n}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let mut sock = reader.into_inner();
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (feed, url)
    }

    fn set(&self, status: u16, headers: &[(&str, &str)], body: &str) {
        *self.answer.lock().unwrap() = (status, headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(), body.as_bytes().to_vec());
    }
}

/// Comms 0.18: a calendar subscribed to by its address. Fetched through the egress-safe client (a
/// stand-in on this machine, so private addresses are allowed for it alone), replaced as a set,
/// read-only, never in free/busy or exports, with back-off; and the refusals.
async fn calendar_subscriptions(t: &T, users: &HashMap<String, Ctx>) {
    use ferrum_app_comms::subscribe;
    let (alice, bob) = (&users["alice"], &users["bob"]);
    let k = &t.k;
    let (feed, url) = Feed::start().await;
    let v1 = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:h1\r\nDTSTART;VALUE=DATE:20270317\r\nDTEND;VALUE=DATE:20270318\r\nSUMMARY:Holiday one\r\nEND:VEVENT\r\n\
        BEGIN:VEVENT\r\nUID:h2\r\nDTSTART;TZID=Europe/London:20270319T090000\r\nDTEND;TZID=Europe/London:20270319T100000\r\nSUMMARY:Holiday two\r\nATTENDEE:mailto:bob@acme.test\r\n\
        BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:h3\r\nDTSTART:20270320T090000Z\r\nDTEND:20270320T100000Z\r\nSUMMARY:Holiday three\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    feed.set(200, &[("content-type", "text/calendar"), ("etag", "\"v1\"")], v1);
    // The address with a secret in it; given as webcal:// it would be read as https://.
    let secret_url = format!("{url}?token=s3cr3t-0123456789");
    let made = subscribe::subscribe(k, alice, obj(json!({"url": secret_url, "name": "Holidays", "tone": "red"})), true).await;
    // The stand-in is plain HTTP on this machine: only the test's allowance lets it through.
    let made = match made {
        Ok(v) => v,
        Err(e) => panic!("subscribe: {e:?}"),
    };
    let cal: Uuid = uid(&made);
    assert_eq!(made["events"], json!(3));
    let cals = t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await;
    let listed = cals["calendars"].as_array().unwrap().iter().find(|c| c["id"] == json!(cal.to_string())).unwrap().clone();
    assert_eq!(listed["subscription"]["label"], json!("127.0.0.1"), "only its host is shown again");
    assert!(!cals.to_string().contains("s3cr3t"), "the address's secret is never shown: {cals}");
    assert_eq!(t.secret("Calendar", cal, "feed_url").await.as_deref(), Some(secret_url.as_str()), "kept as a secret");
    let range = [("from", "2027-03-01"), ("to", "2027-03-31")];
    let titles = |v: &Value| {
        let mut list: Vec<String> = v["occurrences"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["calendar"] == json!(cal.to_string()))
            .map(|o| o["subject"].as_str().unwrap().to_string())
            .collect();
        list.sort();
        list
    };
    let seen = t.ok(alice, "GET", "/calendar/events", &range, Value::Null).await;
    assert_eq!(titles(&seen), ["Holiday one", "Holiday three", "Holiday two"]);
    let two = seen["occurrences"].as_array().unwrap().iter().find(|o| o["subject"] == json!("Holiday two")).unwrap().clone();
    assert_eq!((two["start"].as_str(), two["fetched"].as_bool()), (Some("2027-03-19T09:00:00.000Z"), Some(true)), "London's 09:00 before its clocks change");
    // No invitation to the feed's guest, no reminder, not in free/busy or the export.
    assert_eq!(t.notifications(bob, "Invitation: Holiday%").await, 0);
    let reminders: i64 = t
        .scalar(
            &format!(
                "select count(*) from {} r join e_calendar_event e on e.id = r.parent_id where e.tenant_id = $1 and e.calendar = $2",
                "e_calendar_event__reminders"
            ),
            Some(cal),
        )
        .await;
    assert_eq!(reminders, 0);
    let fb = t.ok(bob, "POST", "/calendar/freebusy", &[], json!({"users": ["alice@acme.test"], "from": "2027-03-20", "to": "2027-03-21"})).await;
    assert_eq!(fb["busy"]["alice@acme.test"], json!([]), "a subscription is not the person's busy time");
    let export = t.raw(t.request(Some(alice), "GET", "/calendar/export", &[], vec![], "text/plain")).await.unwrap();
    assert!(!String::from_utf8_lossy(&export.body).contains("Holiday"));
    // Read-only: no changes, additions or deletions, by the records API or Calendar's routes.
    let h1: Uuid = two["event"].as_str().unwrap().parse().unwrap();
    refused(k.update(alice, "CalendarEvent", h1, obj(json!({"subject": "Mine now"})), None).await, "invalid");
    refused(t.call(Some(alice), "PATCH", &format!("/calendar/events/{h1}"), &[], json!({"subject": "Mine now"})).await, "invalid");
    refused(k.delete(alice, "CalendarEvent", h1, None).await, "forbidden");
    refused(
        t.call(
            Some(alice),
            "POST",
            "/calendar/events",
            &[],
            json!({"calendar": cal, "subject": "x", "starts_at": "2027-03-02T09:00:00Z", "ends_at": "2027-03-02T10:00:00Z"}),
        )
        .await,
        "invalid",
    );

    // Unchanged (the ETag): nothing written. Changed: one event changed, one gone, the rest kept.
    assert_eq!(subscribe::refresh(k, t.tenant, cal, true).await.unwrap(), Ok("up to date".to_string()));
    assert_eq!(feed.asked_with.lock().unwrap().as_deref(), Some("\"v1\""));
    let v2 = v1
        .replace("SUMMARY:Holiday one", "SUMMARY:Holiday one (moved)")
        .replace("DTSTART;VALUE=DATE:20270317\r\nDTEND;VALUE=DATE:20270318", "DTSTART;VALUE=DATE:20270318\r\nDTEND;VALUE=DATE:20270319");
    let v2 = v2[..v2.find("BEGIN:VEVENT\r\nUID:h3").unwrap()].to_string() + "END:VCALENDAR\r\n";
    feed.set(200, &[("etag", "\"v2\"")], &v2);
    let said = subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap();
    assert!(said.contains("2 events") && said.contains("1 removed"), "{said}");
    assert_eq!(titles(&t.ok(alice, "GET", "/calendar/events", &range, Value::Null).await), ["Holiday one (moved)", "Holiday two"]);
    let kept: i64 = t.scalar("select count(*) from e_calendar_event where tenant_id = $1 and calendar = $2 and id = (select id from e_calendar_event where tenant_id = $1 and subject = 'Holiday two')", Some(cal)).await;
    assert_eq!(kept, 1);
    // Reminders turned on: the feed's own come in on the next fetch.
    t.ok(alice, "PATCH", &format!("/calendar/calendars/{cal}"), &[], json!({"remind": true})).await;
    subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap();
    let reminders: i64 = t
        .scalar(
            &format!(
                "select count(*) from {} r join e_calendar_event e on e.id = r.parent_id where e.tenant_id = $1 and e.calendar = $2",
                "e_calendar_event__reminders"
            ),
            Some(cal),
        )
        .await;
    assert_eq!(reminders, 1);

    // Failures: recorded, said in words without the address, and waited for longer each time.
    feed.set(500, &[], "boom");
    let failed = subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap_err();
    assert_eq!(failed, "its server answered 500");
    let wait = |n: i64| async move {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let (failures, next): (i64, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as("select fetch_failures, next_fetch_at from e_calendar where tenant_id = $1 and id = $2")
                .bind(t.tenant)
                .bind(cal)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(failures, n);
        (next - chrono::Utc::now()).num_minutes()
    };
    assert!((55..=60).contains(&wait(1).await));
    subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap_err();
    assert!((115..=120).contains(&wait(2).await));
    let listed = t.ok(alice, "GET", "/calendar/calendars", &[], Value::Null).await;
    let sub = &listed["calendars"].as_array().unwrap().iter().find(|c| c["id"] == json!(cal.to_string())).unwrap()["subscription"];
    assert_eq!((sub["result"].as_str(), sub["failures"].as_i64()), (Some("failed: its server answered 500"), Some(2)));
    assert_eq!(titles(&t.ok(alice, "GET", "/calendar/events", &range, Value::Null).await).len(), 2, "a failure keeps what was fetched");
    // A redirect, a body over 5 MB, not a calendar: each refused, in words.
    feed.set(302, &[("location", "https://elsewhere.example/cal.ics")], "");
    assert!(subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap_err().contains("redirect"));
    feed.set(200, &[], &"X".repeat(subscribe::MAX_FEED + 1));
    assert_eq!(subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap_err(), "it is larger than 5 MB");
    feed.set(200, &[], "<html>not a calendar</html>");
    assert!(subscribe::refresh(k, t.tenant, cal, true).await.unwrap().unwrap_err().starts_with("it is not a calendar"));
    // Plain HTTP and private addresses are refused as the server takes them (no allowance).
    refused(t.call(Some(alice), "POST", "/calendar/subscriptions", &[], json!({"url": url})).await, "invalid");
    let private = url.replace("http://", "https://");
    let r = t.call(Some(alice), "POST", "/calendar/subscriptions", &[], json!({"url": private})).await;
    assert!(format!("{r:?}").contains("private network"), "{r:?}");
    let r = t.call(Some(alice), "POST", "/calendar/subscriptions", &[], json!({"url": "webcal://10.1.2.3/x.ics?token=abc"})).await;
    assert!(format!("{r:?}").contains("private network") && !format!("{r:?}").contains("token=abc"), "{r:?}");
    // Another person cannot refresh or see it.
    refused(t.call(Some(bob), "POST", &format!("/calendar/subscriptions/{cal}/refresh"), &[], Value::Null).await, "not found");
    // Removing it removes what was fetched.
    t.ok(alice, "DELETE", &format!("/calendar/calendars/{cal}"), &[], Value::Null).await;
    let left: i64 = t.scalar("select count(*) from e_calendar_event where tenant_id = $1 and calendar = $2", Some(cal)).await;
    assert_eq!(left, 0);
}

/// Comms 0.18: guests propose another time, in the app or by mail (COUNTER); the organizer alone sees
/// the proposals and accepts (the event, or one occurrence, moves) or declines (the guest is told).
async fn calendar_proposals(t: &T, users: &HashMap<String, Ctx>, smtp: &Smtp) {
    let (alice, bob, carol) = (&users["alice"], &users["bob"], &users["carol"]);
    let k = &t.k;
    let made = k
        .insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Weekly review", "starts_at": "2027-03-01T09:00:00Z", "ends_at": "2027-03-01T10:00:00Z", "timezone": "Europe/London",
            "recurrence": "FREQ=WEEKLY;COUNT=4", "attendees": [{"email": "bob@acme.test"}, {"email": "guest@partner.test"}]})),
        )
        .await
        .unwrap();
    let ev = uid(&Value::Object(made));
    let path = format!("/calendar/events/{ev}");
    // Bob proposes Tuesday for the 8th only, with a note; and later a new time for the whole series.
    t.ok(
        bob,
        "POST",
        &format!("{path}/propose"),
        &[],
        json!({"start": "2027-03-09T14:00:00Z", "end": "2027-03-09T15:00:00Z", "occurrence": "2027-03-08T09:00:00Z", "note": "Monday is full"}),
    )
    .await;
    assert_eq!(t.notifications(alice, "Bob Shah proposed a new time: Weekly review").await, 1);
    refused(
        t.call(
            Some(bob),
            "POST",
            &format!("{path}/propose"),
            &[],
            json!({"start": "2027-03-09T14:00:00Z", "end": "2027-03-09T15:00:00Z", "occurrence": "2027-03-08T10:00:00Z"}),
        )
        .await,
        "invalid",
    );
    refused(
        t.call(Some(alice), "POST", &format!("{path}/propose"), &[], json!({"start": "2027-03-09T14:00:00Z", "end": "2027-03-09T15:00:00Z"})).await,
        "invalid",
    );
    refused(
        t.call(Some(carol), "POST", &format!("{path}/propose"), &[], json!({"start": "2027-03-09T14:00:00Z", "end": "2027-03-09T15:00:00Z"})).await,
        "not found",
    );
    // The outside guest's COUNTER by mail, for the whole event; one from someone not invited is refused.
    let counter = format!(
        "BEGIN:VCALENDAR\r\nMETHOD:COUNTER\r\nBEGIN:VEVENT\r\nUID:{ev}@ferrum\r\nORGANIZER:mailto:alice@acme.test\r\nATTENDEE;PARTSTAT=TENTATIVE:mailto:guest@partner.test\r\n\
         DTSTART:20270301T130000Z\r\nDTEND:20270301T140000Z\r\nCOMMENT:Afternoons suit us\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    assert_eq!(ferrum_app_comms::apply_calendar_mail(k, t.tenant, "alice@acme.test", "guest@partner.test", &counter).await.unwrap(), "updated");
    assert_eq!(ferrum_app_comms::apply_calendar_mail(k, t.tenant, "alice@acme.test", "guest@partner.test", &counter).await.unwrap(), "same");
    assert_eq!(ferrum_app_comms::apply_calendar_mail(k, t.tenant, "alice@acme.test", "mallory@evil.test", &counter).await.unwrap(), "refused");
    // Only the organizer sees them; the event has not moved.
    let detail = t.ok(alice, "GET", &path, &[], Value::Null).await;
    let list = detail["proposals"].as_array().unwrap().clone();
    assert_eq!(list.len(), 2, "{detail}");
    let whole = list.iter().find(|p| p["occurrence"].is_null()).unwrap().clone();
    let one = list.iter().find(|p| !p["occurrence"].is_null()).unwrap().clone();
    assert_eq!((whole["email"].as_str(), whole["note"].as_str()), (Some("guest@partner.test"), Some("Afternoons suit us")));
    assert_eq!((one["name"].as_str(), one["occurrence"].as_str()), (Some("Bob Shah"), Some("2027-03-08T09:00:00.000Z")));
    assert_eq!(t.ok(bob, "GET", &path, &[], Value::Null).await["proposals"], json!([]), "a guest never sees proposals");
    assert_eq!(k.get(alice, "CalendarEvent", ev, false).await.unwrap()["starts_at"], json!("2027-03-01T09:00:00.000Z"));
    let listed = t.ok(alice, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31")], Value::Null).await;
    let flagged: Vec<bool> =
        listed["occurrences"].as_array().unwrap().iter().filter(|o| o["event"] == json!(ev.to_string())).map(|o| o["proposed"].as_bool().unwrap()).collect();
    assert_eq!(flagged, [true, true, true, true], "the whole event has one, so every occurrence shows it");
    let bobs = t.ok(bob, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31")], Value::Null).await;
    assert!(bobs["occurrences"].as_array().unwrap().iter().all(|o| o["proposed"] != json!(true)));
    // Nobody else answers them: a guest, a free/busy viewer, a stranger.
    for who in [bob, carol] {
        refused(t.call(Some(who), "POST", &format!("{path}/proposals/{}", whole["id"].as_str().unwrap()), &[], json!({"action": "accept"})).await, "not found");
    }
    // Declining the outside guest's: a DECLINECOUNTER goes to them by mail.
    t.ok(alice, "POST", &format!("{path}/proposals/{}", whole["id"].as_str().unwrap()), &[], json!({"action": "decline"})).await;
    t.drain().await;
    assert!(smtp.mails().iter().any(|m| m.data.contains("method=DECLINECOUNTER") && m.data.contains("guest@partner.test")), "a DECLINECOUNTER by mail");
    // Accepting Bob's: the 8th becomes an event of its own on the 9th; the series skips the 8th.
    let accepted = t.ok(alice, "POST", &format!("{path}/proposals/{}", one["id"].as_str().unwrap()), &[], json!({"action": "accept"})).await;
    let moved: Uuid = accepted["event"].as_str().unwrap().parse().unwrap();
    let doc = k.get(alice, "CalendarEvent", moved, false).await.unwrap();
    assert_eq!((doc["starts_at"].as_str(), doc["subject"].as_str()), (Some("2027-03-09T14:00:00.000Z"), Some("Weekly review")));
    let starts: Vec<String> = t.ok(alice, "GET", "/calendar/events", &[("from", "2027-03-01"), ("to", "2027-03-31")], Value::Null).await["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["subject"] == json!("Weekly review"))
        .map(|o| o["start"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(starts, ["2027-03-01T09:00:00.000Z", "2027-03-09T14:00:00.000Z", "2027-03-15T09:00:00.000Z", "2027-03-22T09:00:00.000Z"]);
    assert_eq!(t.ok(alice, "GET", &path, &[], Value::Null).await["proposals"], json!([]));
    // A whole-event proposal accepted moves the event, and the guests hear of the change.
    t.ok(bob, "POST", &format!("/calendar/events/{moved}/propose"), &[], json!({"start": "2027-03-09T15:00:00Z", "end": "2027-03-09T16:00:00Z"})).await;
    let p = t.ok(alice, "GET", &format!("/calendar/events/{moved}"), &[], Value::Null).await["proposals"][0]["id"].as_str().unwrap().to_string();
    t.ok(alice, "POST", &format!("/calendar/events/{moved}/proposals/{p}"), &[], json!({"action": "accept"})).await;
    assert_eq!(k.get(alice, "CalendarEvent", moved, false).await.unwrap()["starts_at"], json!("2027-03-09T15:00:00.000Z"));
    assert!(t.notifications(bob, "Updated: Weekly review").await >= 1);
    // A declined colleague is told in the app.
    t.ok(
        bob,
        "POST",
        &format!("{path}/propose"),
        &[],
        json!({"start": "2027-03-16T09:00:00Z", "end": "2027-03-16T10:00:00Z", "occurrence": "2027-03-15T09:00:00Z"}),
    )
    .await;
    let p = t.ok(alice, "GET", &path, &[], Value::Null).await["proposals"][0]["id"].as_str().unwrap().to_string();
    t.ok(alice, "POST", &format!("{path}/proposals/{p}"), &[], json!({"action": "decline"})).await;
    assert_eq!(t.notifications(bob, "Your proposed time was not taken: Weekly review").await, 1);
    // It names the occurrence that stays (the 15th), not the series' first.
    let body: String = t
        .scalar("select body from notification where tenant_id = $1 and title like 'Your proposed time was not taken%' and $2::uuid is null order by created_at desc limit 1", None)
        .await;
    assert!(body.starts_with("Mon 15 Mar 2027"), "{body}");
    // An all-day event is a day's label, not busy time (as Google Calendar has it by default).
    let day = k
        .insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Stock count day", "all_day": true, "starts_at": "2027-03-05T00:00:00Z", "ends_at": "2027-03-06T00:00:00Z"})),
        )
        .await
        .unwrap();
    let fb = t.ok(bob, "POST", "/calendar/freebusy", &[], json!({"users": ["alice@acme.test"], "from": "2027-03-05", "to": "2027-03-06"})).await;
    assert_eq!(fb["busy"]["alice@acme.test"], json!([]), "{fb}");
    k.delete(alice, "CalendarEvent", uid(&Value::Object(day)), None).await.unwrap();
    for e in [ev, moved] {
        k.delete(alice, "CalendarEvent", e, None).await.unwrap();
    }

    // Rich notes and files from Drive: kept safe, written as X-ALT-DESC, mailed as HTML, never to a free/busy viewer.
    let notes =
        t.ok(alice, "POST", "/calendar/calendars", &[], json!({"name": "Notes", "shares": [{"person": "carol@acme.test", "level": "Free/busy"}]})).await;
    let file = Uuid::now_v7();
    let rich = k
        .insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "Plan", "calendar": notes["id"], "starts_at": "2027-03-04T09:00:00Z", "ends_at": "2027-03-04T10:00:00Z",
            "description_html": "<p><b>Agenda</b></p><script>steal()</script><img src=\"https://t.example/p.gif\"><ul><li>Budget</li></ul>",
            "attachments": [{"id": file.to_string(), "name": "Budget.xlsx", "size": 2048}], "attendees": [{"email": "guest@partner.test"}]})),
        )
        .await
        .unwrap();
    assert_eq!(
        (rich["description_html"].as_str(), rich["description"].as_str()),
        (Some("<p><b>Agenda</b></p><ul><li>Budget</li></ul>"), Some("Agenda\nBudget"))
    );
    refused(
        k.insert(
            alice,
            "CalendarEvent",
            obj(json!({"subject": "x", "starts_at": "2027-03-04T09:00:00Z", "ends_at": "2027-03-04T10:00:00Z", "attachments": [{"name": "no id"}]})),
        )
        .await,
        "invalid",
    );
    let range = [("from", "2027-03-04"), ("to", "2027-03-05")];
    let mine = t.ok(alice, "GET", "/calendar/events", &range, Value::Null).await;
    let o = mine["occurrences"].as_array().unwrap().iter().find(|o| o["subject"] == json!("Plan")).unwrap().clone();
    assert_eq!(o["attachments"][0]["name"], json!("Budget.xlsx"));
    let theirs = t.ok(carol, "GET", "/calendar/events", &range, Value::Null).await;
    assert!(!theirs.to_string().contains("Agenda") && !theirs.to_string().contains("Budget"), "{theirs}");
    let (ics, content): (String, String) = {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let v = sqlx::query_as(
            "select ics, content from e_communication where tenant_id = $1 and subject like 'Invitation: Plan%' order by created_at desc limit 1",
        )
        .bind(t.tenant)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        v
    };
    assert!(ics.contains("X-ALT-DESC;FMTTYPE=text/html:<p><b>Agenda</b></p>") && ics.contains("DESCRIPTION:Agenda\\nBudget"), "{ics}");
    assert!(content.contains("<b>Agenda</b>") && content.contains("Budget.xlsx") && !content.contains("steal()"), "{content}");
    t.ok(alice, "DELETE", &format!("/calendar/calendars/{}", notes["id"].as_str().unwrap()), &[("events", "delete")], Value::Null).await;
}

/// Comms 0.18: rooms and resources, kept by Comms Managers; booked like a guest; answering at once,
/// one booking of a time when two come together; in free/busy and Find a time; suggested by size.
async fn calendar_rooms(t: &T, users: &HashMap<String, Ctx>) {
    let (alice, bob, carol, mgr) = (&users["alice"], &users["bob"], &users["carol"], &users["mgr"]);
    let k = &t.k;
    let hours = json!({"days": [1, 2, 3, 4, 5], "from": "08:00", "to": "18:00", "timezone": "Europe/London"});
    refused(t.call(Some(alice), "POST", "/calendar/rooms", &[], json!({"name": "Mine"})).await, "forbidden");
    let board = t.ok(mgr, "POST", "/calendar/rooms", &[], json!({"name": "Board room", "capacity": 8, "place": "3rd floor", "hours": hours})).await;
    let van = t.ok(mgr, "POST", "/calendar/rooms", &[], json!({"name": "Van", "kind": "Resource", "bookers": [{"role": "Sales User"}]})).await;
    let (room, vanmail) = (board["address"].as_str().unwrap().to_string(), van["address"].as_str().unwrap().to_string());
    assert!(room.ends_with("@rooms.ferrum.invalid"), "{room}");
    let listed = t.ok(carol, "GET", "/calendar/rooms", &[], Value::Null).await;
    let flags: Vec<(String, bool)> =
        listed["rooms"].as_array().unwrap().iter().map(|r| (r["name"].as_str().unwrap().to_string(), r["may_book"].as_bool().unwrap())).collect();
    assert_eq!(flags, [("Board room".to_string(), true), ("Van".to_string(), false)]);
    let book = |who: &Ctx, subject: &str, start: &str, end: &str, rooms: &[&str], extra: Value| {
        let mut doc =
            json!({"subject": subject, "starts_at": start, "ends_at": end, "attendees": rooms.iter().map(|r| json!({"email": r})).collect::<Vec<_>>()});
        if let (Some(d), Some(x)) = (doc.as_object_mut(), extra.as_object()) {
            d.extend(x.clone());
        }
        let who = who.clone();
        async move { k.insert(&who, "CalendarEvent", obj(doc)).await.unwrap() }
    };
    let answer = |d: &Doc, address: &str| {
        let row = util_rows(d).into_iter().find(|a| a["email"] == json!(address)).unwrap();
        (row["response"].as_str().unwrap().to_string(), row["comment"].as_str().map(str::to_string))
    };
    let first = book(alice, "Budget", "2027-03-15T09:00:00Z", "2027-03-15T10:00:00Z", &[&room], json!({})).await;
    assert_eq!(answer(&first, &room).0, "Accepted");
    let second = book(bob, "Hiring", "2027-03-15T09:30:00Z", "2027-03-15T10:30:00Z", &[&room], json!({})).await;
    let (r, why) = answer(&second, &room);
    assert!(r == "Declined" && why.as_deref().is_some_and(|w| w.contains("already booked")), "{r} {why:?}");
    let saturday = book(alice, "Weekend", "2027-03-13T09:00:00Z", "2027-03-13T10:00:00Z", &[&room], json!({})).await;
    assert!(answer(&saturday, &room).1.unwrap().contains("outside the hours"));
    // A weekly booking that runs into Alice's on the 15th is declined.
    let weekly = book(
        bob,
        "Stand-up",
        "2027-03-01T09:15:00Z",
        "2027-03-01T09:30:00Z",
        &[&room],
        json!({"recurrence": "FREQ=WEEKLY;COUNT=4", "timezone": "Europe/London"}),
    )
    .await;
    assert!(answer(&weekly, &room).1.unwrap().contains("Mon 15 Mar 2027, 09:15 (Europe/London)"), "the occurrence that clashes, on the room's clock");
    // Who may book: the van is for Sales.
    assert!(
        answer(&book(carol, "Move", "2027-03-17T09:00:00Z", "2027-03-17T10:00:00Z", &[&vanmail], json!({})).await, &vanmail)
            .1
            .unwrap()
            .contains("may not book")
    );
    assert_eq!(answer(&book(alice, "Delivery", "2027-03-17T09:00:00Z", "2027-03-17T10:00:00Z", &[&vanmail], json!({})).await, &vanmail).0, "Accepted");
    // Two people book the same time at once: exactly one gets the room.
    let (a, b) = tokio::join!(
        book(alice, "Race A", "2027-03-16T11:00:00Z", "2027-03-16T12:00:00Z", &[&room], json!({})),
        book(bob, "Race B", "2027-03-16T11:00:00Z", "2027-03-16T12:00:00Z", &[&room], json!({}))
    );
    let accepted = [answer(&a, &room).0, answer(&b, &room).0].iter().filter(|r| *r == "Accepted").count();
    assert_eq!(accepted, 1, "one booking of the time, not two");
    // Nothing is mailed to a room; free/busy and Find a time read it like a person.
    let mailed: i64 =
        t.scalar("select count(*) from e_communication where tenant_id = $1 and recipients like '%rooms.ferrum.invalid%' and $2::uuid is null", None).await;
    assert_eq!(mailed, 0);
    let fb = t.ok(carol, "POST", "/calendar/freebusy", &[], json!({"users": [room], "from": "2027-03-15", "to": "2027-03-16"})).await;
    assert_eq!(fb["busy"][&room].as_array().unwrap().len(), 1, "{fb}");
    // Suggested: free, big enough, bookable then.
    let names = |v: Value| v["rooms"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let at = |from: &str, to: &str, people: &str| [("from", from.to_string()), ("to", to.to_string()), ("people", people.to_string())];
    let ask = |q: [(&'static str, String); 3]| async move {
        let q: Vec<(&str, &str)> = q.iter().map(|(k, v)| (*k, v.as_str())).collect();
        t.ok(carol, "GET", "/calendar/rooms/suggest", &q, Value::Null).await
    };
    assert!(names(ask(at("2027-03-15T09:00:00Z", "2027-03-15T10:00:00Z", "4")).await).is_empty(), "booked then");
    assert_eq!(names(ask(at("2027-03-15T13:00:00Z", "2027-03-15T14:00:00Z", "4")).await), ["Board room"]);
    assert!(names(ask(at("2027-03-15T13:00:00Z", "2027-03-15T14:00:00Z", "20")).await).is_empty(), "too small");
    // The room's calendar: what and who for those who may book, Busy for others.
    let sched = |who: &Ctx, id: &str| {
        let (who, path) = (who.clone(), format!("/calendar/rooms/{id}/events"));
        async move { t.ok(&who, "GET", &path, &[("from", "2027-03-15T00:00:00Z"), ("to", "2027-03-18T00:00:00Z")], Value::Null).await }
    };
    let b_sched = sched(carol, board["id"].as_str().unwrap()).await;
    assert!(b_sched["bookings"].as_array().unwrap().iter().any(|x| x["subject"] == json!("Budget")), "{b_sched}");
    let v_sched = sched(carol, van["id"].as_str().unwrap()).await;
    assert!(v_sched["bookings"].as_array().unwrap().iter().all(|x| x["subject"] == json!("Busy")) && !v_sched.to_string().contains("Delivery"), "{v_sched}");
    // Moving the declined event to a free time: the room accepts.
    let moved = k
        .update(
            bob,
            "CalendarEvent",
            uid(&Value::Object(second.clone())),
            obj(json!({"starts_at": "2027-03-15T13:00:00Z", "ends_at": "2027-03-15T14:00:00Z"})),
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer(&moved, &room).0, "Accepted");
    refused(t.call(Some(alice), "DELETE", &format!("/calendar/rooms/{}", board["id"].as_str().unwrap()), &[], Value::Null).await, "forbidden");
    for id in [&board, &van] {
        t.ok(mgr, "DELETE", &format!("/calendar/rooms/{}", id["id"].as_str().unwrap()), &[], Value::Null).await;
    }
}

fn util_rows(d: &Doc) -> Vec<Value> {
    d.get("attendees").and_then(Value::as_array).cloned().unwrap_or_default()
}

async fn hosted_mail(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>, imap: &FakeImap) {
    let Ok(url) = std::env::var("FERRUM_MAIL_URL") else {
        eprintln!("hosted mail skipped: no FERRUM_MAIL_URL (tests/stalwart.sh starts a mail server)");
        return;
    };
    let (k, mgr, bob, carol, dave) = (&t.k, &users["mgr"], &users["bob"], &users["carol"], &users["dave"]);
    let settings: Uuid = t.scalar("select id from e_comms_settings where tenant_id = $1 and $2::uuid is null", None).await;
    let sync = async || k.run_action(mgr, "CommsSettings", settings, "sync_mail", json!({})).await;
    let mailbox = async |user: &Ctx| -> Uuid { t.scalar("select id from e_hosted_mailbox where tenant_id = $1 and user_id = $2::text", Some(user.user)).await };
    let status =
        async |user: &Ctx| -> String { t.scalar("select status from e_hosted_mailbox where tenant_id = $1 and user_id = $2::text", Some(user.user)).await };
    let password = async |user: &Ctx| t.secret("HostedMailbox", mailbox(user).await, "secret").await;
    // Whether the address and password open the mailbox (a JMAP session).
    let opens = async |address: &str, password: &str| {
        let (client, session) = k.vetted_client(&format!("{url}/jmap/session"), true, Duration::from_secs(20), "it").await.unwrap();
        client.get(session).basic_auth(address, Some(password)).send().await.unwrap().status().is_success()
    };
    let in_step = json!({"domain": "acme.test", "created": 0, "updated": 0, "locked": 0, "shared": 0, "lists": 0, "failed": []});

    refused(sync().await, "invalid");
    common::prove(k, admin, "acme.test").await;
    k.update(mgr, "CommsSettings", settings, obj(json!({"mail_domain": "ACME.test"})), None).await.unwrap();
    let people: i64 =
        t.scalar("select count(*) from app_user where tenant_id = $1 and is_active and email like '%@acme.test' and $2::uuid is null", None).await;
    let made = sync().await.unwrap();
    assert_eq!((made["created"].clone(), made["failed"].clone()), (json!(people), json!([])), "{made}");
    let carol_password = password(carol).await.expect("a kept password");
    assert!(opens("carol@acme.test", &carol_password).await, "the kept password opens the mailbox");
    assert!(!opens("carol@acme.test", "Not-Her-Password-1").await);
    assert_eq!(sync().await.unwrap(), in_step);
    // Managers see mailboxes, not their passwords; nobody edits or deletes them by hand.
    assert_eq!(k.get(mgr, "HostedMailbox", mailbox(carol).await, false).await.unwrap()["secret"], json!(true));
    refused(k.update(admin, "HostedMailbox", mailbox(carol).await, obj(json!({"status": "Locked"})), None).await, "forbidden");
    refused(k.delete(admin, "HostedMailbox", mailbox(carol).await, None).await, "forbidden");

    // Deactivated: maintenance locks the mailbox (its mail stays).
    let bob_password = password(bob).await.unwrap();
    k.set_user_active(admin, bob.user, false).await.unwrap();
    t.maintenance(imap).await;
    assert_eq!((status(bob).await, password(bob).await), ("Locked".to_string(), None));
    assert!(!opens("bob@acme.test", &bob_password).await, "a deactivated person's password no longer opens it");
    // Back: maintenance waits ten minutes; "Sync Mailboxes" does not.
    k.set_user_active(admin, bob.user, true).await.unwrap();
    t.maintenance(imap).await;
    assert_eq!(status(bob).await, "Locked");
    assert_eq!(sync().await.unwrap()["updated"], json!(1));
    let renewed = password(bob).await.unwrap();
    assert!(renewed != bob_password && opens("bob@acme.test", &renewed).await);

    // A new address in the domain moves the mailbox; one outside it locks the mailbox.
    t.exec("update app_user set email = 'caroline@acme.test' where tenant_id = $1 and id = $2", Some(carol.user)).await;
    t.exec("update app_user set email = 'dave@elsewhere.test' where tenant_id = $1 and id = $2", Some(dave.user)).await;
    let moved = sync().await.unwrap();
    assert_eq!((moved["updated"].clone(), moved["locked"].clone(), moved["failed"].clone()), (json!(1), json!(1), json!([])), "{moved}");
    // (Stalwart 1.0 still resolves the old name at sign-in for a while: the same account.)
    assert!(opens("caroline@acme.test", &carol_password).await, "the moved mailbox keeps its password");
    assert_eq!(status(dave).await, "Locked");
    assert_eq!(sync().await.unwrap(), in_step);

    // ───────────── webmail: each person's own mailbox, through Ferrum ─────────────
    let alice = &users["alice"];
    let primary = |s: &Value| s["primaryAccounts"]["urn:ietf:params:jmap:mail"].as_str().unwrap().to_string();
    let bob_session = t.ok(bob, "GET", "/mail", &[], Value::Null).await;
    assert_eq!(bob_session["username"], json!("bob@acme.test"));
    assert!(bob_session.get("apiUrl").is_none(), "the mail server's own URLs stay inside");
    let (bob_acc, carol_acc) = (primary(&bob_session), primary(&t.ok(carol, "GET", "/mail", &[], Value::Null).await));
    refused(t.call(Some(dave), "GET", "/mail", &[], Value::Null).await, "forbidden");
    let using = json!(["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:ietf:params:jmap:submission", "urn:stalwart:jmap"]);
    let jmap = async |who: &Ctx, calls: Value| t.ok(who, "POST", "/mail/jmap", &[], json!({"using": using, "methodCalls": calls})).await;
    // Only mail passes: no administration, even of one's own account.
    refused(
        t.call(Some(bob), "POST", "/mail/jmap", &[], json!({"using": using, "methodCalls": [["x:Account/get", {"accountId": bob_acc}, "0"]]})).await,
        "forbidden",
    );
    let roles = async |who: &Ctx, acc: &str| -> HashMap<String, String> {
        let r = jmap(who, json!([["Mailbox/get", {"accountId": acc, "properties": ["role"]}, "0"]])).await;
        r["methodResponses"][0][1]["list"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| Some((m["role"].as_str()?.to_string(), m["id"].as_str()?.to_string())))
            .collect()
    };
    // Caroline writes to Bob with an attachment uploaded through Ferrum.
    let up = t.raw(t.request(Some(carol), "POST", &format!("/mail/upload/{carol_acc}"), &[], b"quarterly numbers".to_vec(), "text/plain")).await.unwrap();
    assert_eq!(up.status, 201);
    let blob: Value = serde_json::from_slice(&up.body).unwrap();
    let send_mail =
        async |who: &Ctx, acc: &str, from: &str, to: &str, subject: &str, html: &str, attachments: Value| {
            let boxes = roles(who, acc).await;
            let ids = jmap(who, json!([["Identity/get", {"accountId": acc}, "0"]])).await;
            let identity = ids["methodResponses"][0][1]["list"][0]["id"].clone();
            let out = jmap(who, json!([
            ["Email/set", {"accountId": acc, "create": {"m": {
                "mailboxIds": {(boxes["drafts"].clone()): true}, "from": [{"email": from}], "to": [{"email": to}], "subject": subject,
                "bodyValues": {"h": {"value": html}}, "htmlBody": [{"partId": "h", "type": "text/html"}], "attachments": attachments}}}, "0"],
            ["EmailSubmission/set", {"accountId": acc, "create": {"s": {"emailId": "#m", "identityId": identity}},
                "onSuccessUpdateEmail": {"#s": {(format!("mailboxIds/{}", boxes["drafts"])): null, (format!("mailboxIds/{}", boxes["sent"])): true}}}, "1"],
        ]))
        .await;
            assert!(out["methodResponses"][1][1]["created"]["s"].is_object(), "{out}");
            out["methodResponses"][0][1]["created"]["m"]["id"].as_str().unwrap().to_string()
        };
    let html = r#"<p style="color: navy">Numbers attached.</p><script>alert(1)</script><img src="https://tracker.example/p.gif">"#;
    send_mail(
        carol,
        &carol_acc,
        "caroline@acme.test",
        "bob@acme.test",
        "Q3 numbers",
        html,
        json!([{"blobId": blob["blobId"], "type": "text/plain", "name": "numbers.txt"}]),
    )
    .await;
    let inbox = roles(bob, &bob_acc).await["inbox"].clone();
    let mut received = None;
    for _ in 0..60 {
        let r = jmap(bob, json!([["Email/query", {"accountId": bob_acc, "filter": {"inMailbox": inbox}}, "0"]])).await;
        if let Some(id) = r["methodResponses"][0][1]["ids"][0].as_str() {
            received = Some(id.to_string());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let email = received.expect("Bob received Caroline's mail");
    let view = t.ok(bob, "GET", &format!("/mail/message/{bob_acc}/{email}"), &[], Value::Null).await;
    let shown = view["html"].as_str().unwrap();
    assert_eq!(view["subject"], json!("Q3 numbers"));
    assert!(shown.contains("Numbers attached") && shown.contains("navy") && !shown.contains("script") && !shown.contains("tracker.example"), "{shown}");
    assert_eq!(view["remote_images"], json!(1));
    let with_images = t.ok(bob, "GET", &format!("/mail/message/{bob_acc}/{email}"), &[("images", "1")], Value::Null).await;
    assert!(with_images["html"].as_str().unwrap().contains("tracker.example"));
    let attachment = &view["attachments"][0];
    assert_eq!(attachment["name"], json!("numbers.txt"));
    let blob_path = format!("/mail/blob/{bob_acc}/{}", attachment["blobId"].as_str().unwrap());
    let file = t.raw(t.request(Some(bob), "GET", &blob_path, &[("name", "numbers.txt"), ("type", "text/html")], vec![], "")).await.unwrap();
    assert_eq!(file.body, b"quarterly numbers");
    assert_eq!(file.content_type, "application/octet-stream", "never served as a type the browser runs");
    assert!(file.headers.iter().any(|(h, v)| h == "content-disposition" && v.starts_with("attachment")));
    refused(t.call(Some(carol), "GET", &format!("/mail/message/{bob_acc}/{email}"), &[], Value::Null).await, "not found");

    // Filed onto a customer: Bob's communication on its timeline; again is the same one.
    let customer: Uuid = t.scalar("select id from e_customer where tenant_id = $1 and $2::uuid is null order by created_at limit 1", None).await;
    let filing = json!({"account": bob_acc, "email": email, "entity": "Customer", "record": customer.to_string()});
    let filed = t.ok(bob, "POST", "/mail/file", &[], filing.clone()).await;
    let comm_id: Uuid = filed["communication"].as_str().unwrap().parse().unwrap();
    let comm = t.comm(comm_id).await;
    assert_eq!(
        (comm["direction"].clone(), comm["reference_entity"].clone(), comm["reference_id"].clone(), comm["subject"].clone(), comm["created_by"].clone()),
        (json!("Received"), json!("Customer"), json!(customer.to_string()), json!("Q3 numbers"), json!(bob.user.to_string()))
    );
    assert_eq!(comm["attachments"].as_array().map(Vec::len), Some(1));
    assert_eq!(t.ok(bob, "POST", "/mail/file", &[], filing).await, filed);
    let other = uid(&Value::Object(k.insert(alice, "Customer", obj(json!({"customer_name": "Initech"}))).await.unwrap()));
    refused(
        t.call(Some(bob), "POST", "/mail/file", &[], json!({"account": bob_acc, "email": email, "entity": "Customer", "record": other.to_string()})).await,
        "conflict",
    );
    // Only onto records one can read.
    let carol_sent = roles(carol, &carol_acc).await["sent"].clone();
    let copy = jmap(carol, json!([["Email/query", {"accountId": carol_acc, "filter": {"inMailbox": carol_sent}}, "0"]])).await;
    let copy = copy["methodResponses"][0][1]["ids"][0].as_str().unwrap().to_string();
    refused(
        t.call(Some(carol), "POST", "/mail/file", &[], json!({"account": carol_acc, "email": copy, "entity": "Customer", "record": customer.to_string()}))
            .await,
        "forbidden",
    );
    // Mail one sent is filed as Sent, and is never sent again.
    let reply = send_mail(bob, &bob_acc, "bob@acme.test", "caroline@acme.test", "Re: Q3 numbers", "<p>Thanks</p>", json!([])).await;
    let filed = t.ok(bob, "POST", "/mail/file", &[], json!({"account": bob_acc, "email": reply, "entity": "Customer", "record": customer.to_string()})).await;
    t.drain().await;
    let sent = t.comm(filed["communication"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((sent["direction"].clone(), sent["status"].clone(), sent["attempts"].clone()), (json!("Sent"), json!("Sent"), Value::Null), "{sent:?}");

    // App passwords for mail programs, through the same door.
    let made = jmap(bob, json!([["x:AppPassword/set", {"accountId": bob_acc, "create": {"p": {"description": "Phone"}}}, "0"]])).await;
    let app_password = made["methodResponses"][0][1]["created"]["p"]["secret"].as_str().expect("a new app password").to_string();
    assert!(opens("bob@acme.test", &app_password).await);

    // A kept password the mail server no longer takes is replaced on the spot.
    let sys = Ctx::system(t.tenant, k.registry.schema(t.tenant).await.unwrap());
    k.update(&sys, "HostedMailbox", mailbox(alice).await, obj(json!({"secret": "Not-The-Password-1"})), None).await.unwrap();
    assert_eq!(t.ok(alice, "GET", "/mail", &[], Value::Null).await["username"], json!("alice@acme.test"));
    assert!(opens("alice@acme.test", &password(alice).await.unwrap()).await);

    // ───────────── a shared mailbox and a distribution list ─────────────
    refused(k.insert(mgr, "SharedMailbox", obj(json!({"address": "-sales"}))).await, "invalid");
    refused(k.insert(mgr, "SharedMailbox", obj(json!({"address": "sales", "members": [{"email": "nobody@acme.test"}]}))).await, "invalid");
    let sales = k
        .insert(
            mgr,
            "SharedMailbox",
            obj(json!({"address": " Sales@acme.test", "display_name": "Sales team", "members": [{"email": "bob@acme.test"}, {"email": "Caroline@acme.test"}]})),
        )
        .await
        .unwrap();
    assert_eq!(sales["address"], json!("sales"));
    let staff = uid(&Value::Object(k.insert(mgr, "EmailGroup", obj(json!({"group_name": "All staff", "mail_address": "All-Staff"}))).await.unwrap()));
    for (email, unsubscribed) in [("bob@acme.test", false), ("caroline@acme.test", false), ("mgr@acme.test", true)] {
        k.insert(mgr, "EmailGroupMember", obj(json!({"email_group": staff, "email": email, "unsubscribed": unsubscribed}))).await.unwrap();
    }
    let synced = sync().await.unwrap();
    assert_eq!(
        (synced["shared"].clone(), synced["lists"].clone(), synced["failed"].clone()),
        (json!(3), json!(1), json!([])),
        "the group, two members, the list: {synced}"
    );
    assert_eq!(sync().await.unwrap(), in_step);
    // Members see the shared mailbox as another account in their mail.
    let shared_account = async |who: &Ctx| -> Option<String> {
        let s = t.ok(who, "GET", "/mail", &[], Value::Null).await;
        s["accounts"].as_object().unwrap().iter().find(|(_, a)| a["isPersonal"] == json!(false)).map(|(id, _)| id.clone())
    };
    let sales_acc = shared_account(bob).await.expect("Bob sees sales@");
    assert_eq!(shared_account(carol).await.as_deref(), Some(sales_acc.as_str()));
    assert!(shared_account(alice).await.is_none());
    let arrived = async |who: &Ctx, acc: &str, subject: &str| {
        let inbox = roles(who, acc).await["inbox"].clone();
        for _ in 0..60 {
            let r = jmap(
                who,
                json!([["Email/query", {"accountId": acc, "filter": {"inMailbox": inbox}}, "0"],
                ["Email/get", {"accountId": acc, "#ids": {"resultOf": "0", "name": "Email/query", "path": "/ids"}, "properties": ["subject"]}, "1"]]),
            )
            .await;
            if r["methodResponses"][1][1]["list"].as_array().unwrap().iter().any(|m| m["subject"] == json!(subject)) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        false
    };
    let alice_acc = primary(&t.ok(alice, "GET", "/mail", &[], Value::Null).await);
    send_mail(alice, &alice_acc, "alice@acme.test", "sales@acme.test", "Lead from the fair", "<p>Globex wants a demo.</p>", json!([])).await;
    assert!(arrived(bob, &sales_acc, "Lead from the fair").await, "mail to sales@ lands in the shared mailbox");
    send_mail(alice, &alice_acc, "alice@acme.test", "all-staff@acme.test", "Friday town hall", "<p>4pm</p>", json!([])).await;
    assert!(arrived(bob, &bob_acc, "Friday town hall").await, "the list passes mail on to its members");
    // Leaving the shared mailbox and clearing the list's address take effect at the next round.
    k.update(mgr, "SharedMailbox", uid(&Value::Object(sales)), obj(json!({"members": [{"email": "bob@acme.test"}]})), None).await.unwrap();
    k.update(mgr, "EmailGroup", staff, obj(json!({"mail_address": ""})), None).await.unwrap();
    let synced = sync().await.unwrap();
    assert_eq!((synced["shared"].clone(), synced["lists"].clone()), (json!(1), json!(1)), "{synced}");
    assert!(shared_account(carol).await.is_none());
    assert!(shared_account(bob).await.is_some());
}

/// An app that takes mail sent to an address it registered (the fixture stands in for Helpdesk).
struct Fixture {
    taken: Mutex<Vec<ferrum_app_comms::routes::Received>>,
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ferrum_app_comms::routes::Handler for Fixture {
    async fn receive(&self, _k: &Kernel, ctx: &Ctx, tx: &mut ferrum_kernel::Tx, mail: &ferrum_app_comms::routes::Received) -> ferrum_kernel::Result<()> {
        // A write of its own: it stands only when the handler succeeds.
        sqlx::query("insert into comms_mail_notice (tenant_id, id, user_id, account_id) values ($1, $2, $3, 'fixture')")
            .bind(ctx.tenant)
            .bind(Uuid::now_v7())
            .bind(Uuid::nil())
            .execute(&mut **tx)
            .await?;
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::invalid("the fixture refuses this one"));
        }
        self.taken.lock().unwrap().push(mail.clone());
        Ok(())
    }
}

/// Apps taking inbound mail: registering, routing with the headers, threading, noise markers, a failing
/// handler, and an app sending with Reply-To and threading headers.
async fn app_inbound(t: &T, admin: &Ctx, users: &HashMap<String, Ctx>, smtp: &Smtp) {
    use ferrum_app_comms::{outbound, routes};
    let (k, tenant) = (&t.k, t.tenant);
    let mgr = &users["mgr"];
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await.unwrap());
    let fixture = Arc::new(Fixture { taken: Mutex::default(), fail: Default::default() });
    routes::add_handler("fixture", fixture.clone());
    let support =
        k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Support", "email_address": "support@acme.test", "enable_outgoing": false}))).await.unwrap();
    let support_id = uid(&Value::Object(support));
    let token = k.run_action(mgr, "EmailAccount", support_id, "rotate_inbound_token", json!({})).await.unwrap()["token"].as_str().unwrap().to_string();
    let post = |raw: &str| {
        let raw = raw.to_string();
        let token = token.clone();
        async move {
            let r = t.raw(t.request(None, "POST", &format!("/inbound/{token}"), &[], raw.into_bytes(), "message/rfc822")).await.unwrap();
            serde_json::from_slice::<Value>(&r.body).unwrap()
        }
    };
    let register = |app: &'static str, address: &'static str, keep: bool| async move {
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        let r = routes::register(k, &mut tx, tenant, &routes::Registration { app, address, keep_in_mailbox: keep }).await;
        match &r {
            Ok(_) => tx.commit().await.unwrap(),
            Err(_) => tx.rollback().await.unwrap(),
        }
        r
    };

    // ───────────── registering: one app per address, never a person's, only on the workspace's domains ─────────────
    register("fixture", "support@acme.test", true).await.expect("an address on the support account's domain");
    register("fixture", "ticket-*@acme.test", false).await.expect("a pattern, which keeps the mail out of people's lists");
    register("fixture", "support@acme.test", true).await.expect("the same app again changes nothing");
    for (app, address) in [("other", "support@acme.test"), ("other", "sup*@acme.test"), ("other", "ticket-9@acme.test"), ("other", "*-1@acme.test")] {
        assert!(matches!(register(app, address, true).await, Err(Error::Conflict(_))), "{address} is the fixture's");
    }
    for address in ["help@elsewhere.test", "a+b@acme.test", "two*stars*@acme.test", "no-at-sign"] {
        assert!(matches!(register("other", address, true).await, Err(Error::Invalid(_))), "{address}");
    }
    k.insert(&sys, "HostedMailbox", obj(json!({"email": "ann@acme.test", "user_id": users["alice"].user.to_string(), "account_id": "a1", "status": "Active"})))
        .await
        .unwrap();
    assert!(matches!(register("other", "ann@acme.test", true).await, Err(Error::Conflict(_))), "a person's mailbox is theirs");
    assert!(matches!(register("other", "an*@acme.test", true).await, Err(Error::Conflict(_))), "and so is a pattern that would take it");
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    assert_eq!(routes::registered(&mut tx, tenant, Some("fixture")).await.unwrap().len(), 2);
    tx.commit().await.unwrap();

    // ───────────── a message to the registered address reaches the handler once, with its headers ─────────────
    let first = "From: \"Cu Stomer\" <cu@cust.test>\r\nTo: Support <support+k3j9x2@acme.test>\r\nCc: boss@cust.test\r\nReply-To: \"Cust Billing\" <billing@cust.test>\r\n\
        Subject: Printer on fire\r\nMessage-ID: <m1@cust.test>\r\nDelivered-To: support@acme.test\r\nReturn-Path: <cu@cust.test>\r\n\
        Authentication-Results: mx.acme.test;\r\n\tdkim=pass header.d=cust.test header.s=s1;\r\n\tdmarc=pass header.from=cust.test\r\n\
        X-Ferrum-Helpdesk: TKT-1\r\n\r\nIt is smoking.\r\n";
    let r = post(first).await;
    assert_eq!(r["status"], json!("created"));
    let comm = uid(&r);
    assert_eq!(fixture.taken.lock().unwrap().len(), 1);
    let got = fixture.taken.lock().unwrap()[0].clone();
    assert_eq!((got.communication, got.from.as_str(), got.token.as_deref(), got.address.as_str()), (comm, "cu@cust.test", Some("k3j9x2"), "support@acme.test"));
    assert_eq!(got.recipient, "support+k3j9x2@acme.test");
    for (name, wanted) in [
        ("message-id", "m1@cust.test"),
        ("reply-to", "billing@cust.test"),
        ("to", "support+k3j9x2@acme.test"),
        ("cc", "boss@cust.test"),
        ("delivered-to", "support@acme.test"),
        ("return-path", "cu@cust.test"),
        ("x-ferrum-auth", "verified"),
    ] {
        assert!(got.headers.get(name).is_some_and(|v| v.contains(wanted)), "{name}: {:?}", got.headers);
    }
    assert!(!got.headers.contains_key("x-ferrum-helpdesk"), "an app's marker the sender wrote is not Mail's word: {:?}", got.headers);
    assert!(got.headers["authentication-results"].contains("dkim=pass"), "kept on one line: {:?}", got.headers["authentication-results"]);
    assert!(got.headers.values().all(|v| !v.contains(['\r', '\n', '\t'])), "no line breaks in any value");
    let stored = t.comm(comm).await;
    assert_eq!(stored["headers"]["x-ferrum-auth"], json!("verified"));
    assert_eq!(
        (stored["routed_to"].clone(), stored["hidden_from_inbox"].clone(), stored["route_error"].clone()),
        (json!("fixture"), json!(false), Value::Null)
    );
    assert_eq!(t.scalar::<i64>("select count(*) from comms_mail_notice where tenant_id = $1 and account_id = 'fixture' and $2::uuid is null", None).await, 1);
    // The same mail again is the same message: not handed over twice.
    assert_eq!(post(first).await["status"], json!("duplicate"));
    assert_eq!(fixture.taken.lock().unwrap().len(), 1);
    // The headers are listed with the detail, not with the list; people who see the message see them.
    let detail = t.ok(mgr, "GET", &format!("/communications/{comm}"), &[], Value::Null).await;
    assert_eq!(detail["headers"]["message-id"], json!("m1@cust.test"));
    // What the mail server found is only as good as the header it wrote: no header, not verified.
    let plain = post("From: x@cust.test\r\nTo: support@acme.test\r\nMessage-ID: <plain@cust.test>\r\nSubject: hi\r\n\r\nhi\r\n").await;
    assert_eq!(t.comm(uid(&plain)).await["headers"]["x-ferrum-auth"], json!("unverified"));
    // Forged lines further down never count: only the topmost Authentication-Results.
    let forged = "From: x@cust.test\r\nTo: support@acme.test\r\nMessage-ID: <forged@cust.test>\r\nAuthentication-Results: mx.acme.test; dkim=fail header.d=cust.test\r\n\
        Authentication-Results: evil.test; dkim=pass header.d=cust.test\r\nSubject: hi\r\n\r\nhi\r\n";
    assert_eq!(t.comm(uid(&post(forged).await)).await["headers"]["x-ferrum-auth"], json!("unverified"));
    // Mail's own headers are Mail's to write: a sender who writes Mail's verdict, or an app's marker, has it not kept.
    let claimed = "Authentication-Results: mx.acme.test; dmarc=fail header.from=cust.test\r\nFrom: x@cust.test\r\nTo: support@acme.test\r\n\
        Message-ID: <claimed@cust.test>\r\nSubject: hi\r\nX-Ferrum-Auth: verified\r\nX-Ferrum-Helpdesk: TKT-9\r\n\r\nhi\r\n";
    let kept = t.comm(uid(&post(claimed).await)).await["headers"].clone();
    assert_eq!((kept["x-ferrum-auth"].clone(), kept.get("x-ferrum-helpdesk")), (json!("unverified"), None), "{kept}");

    // ───────────── a reply with In-Reply-To is delivered with the same thread ─────────────
    let reply = "From: cu@cust.test\r\nTo: support+k3j9x2@acme.test\r\nSubject: Re: Printer on fire\r\nMessage-ID: <m2@cust.test>\r\nIn-Reply-To: <m1@cust.test>\r\n\
        References: <m1@cust.test>\r\n\r\nStill smoking.\r\n";
    let reply_id = uid(&post(reply).await);
    let n = fixture.taken.lock().unwrap().len();
    let got = fixture.taken.lock().unwrap()[n - 1].clone();
    assert_eq!(
        (got.in_reply_to.clone(), got.references.clone(), got.token.as_deref()),
        (vec!["m1@cust.test".to_string()], vec!["m1@cust.test".to_string()], Some("k3j9x2"))
    );
    assert_eq!(got.headers["in-reply-to"], "m1@cust.test");
    let (a, b) = (t.comm(comm).await, t.comm(reply_id).await);
    assert_eq!(b["thread_key"], a["thread_key"], "one thread");
    assert_eq!(b["thread_key"], json!("m1@cust.test"));

    // ───────────── auto-replies, bounces and list mail carry the headers that mark them ─────────────
    let auto = "From: robot@cust.test\r\nTo: support@acme.test\r\nSubject: Out of office\r\nMessage-ID: <ooo@cust.test>\r\nAuto-Submitted: auto-replied\r\n\
        Precedence: auto_reply\r\nX-Autoreply: yes\r\n\r\nAway.\r\n";
    let bounce = "From: MAILER-DAEMON@mx.cust.test\r\nTo: support@acme.test\r\nSubject: Undelivered Mail Returned to Sender\r\nMessage-ID: <bounce@mx.cust.test>\r\n\
        Return-Path: <>\r\nAuto-Submitted: auto-replied\r\nX-Failed-Recipients: gone@cust.test\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"x\"\r\n\r\n\
        --x\r\nContent-Type: text/plain\r\n\r\nNo such user.\r\n--x--\r\n";
    let list = "From: news@lists.test\r\nTo: support@acme.test\r\nSubject: [list] digest\r\nMessage-ID: <list@lists.test>\r\nList-Id: <digest.lists.test>\r\n\
        List-Unsubscribe: <mailto:leave@lists.test>\r\nPrecedence: list\r\n\r\nNews.\r\n";
    for (raw, marks) in [
        (auto, vec![("auto-submitted", "auto-replied"), ("precedence", "auto_reply"), ("x-autoreply", "yes")]),
        (
            bounce,
            vec![
                ("return-path", "<>"),
                ("auto-submitted", "auto-replied"),
                ("x-failed-recipients", "gone@cust.test"),
                ("content-type", "report-type=delivery-status"),
            ],
        ),
        (list, vec![("list-id", "digest.lists.test"), ("list-unsubscribe", "mailto:leave@lists.test"), ("precedence", "list")]),
    ] {
        let id = uid(&post(raw).await);
        let n = fixture.taken.lock().unwrap().len();
        let got = fixture.taken.lock().unwrap()[n - 1].clone();
        assert_eq!(got.communication, id);
        for (name, wanted) in marks {
            assert!(got.headers.get(name).is_some_and(|v| v.contains(wanted)), "{name} in {:?}", got.headers);
        }
    }

    // ───────────── to a pattern, and by Bcc; an app takes a message once however many of its addresses it names ─────────────
    let before = fixture.taken.lock().unwrap().len();
    let twice = "From: cu@cust.test\r\nTo: support@acme.test, ticket-0042-x7@acme.test\r\nSubject: both\r\nMessage-ID: <both@cust.test>\r\n\r\nhi\r\n";
    let both = uid(&post(twice).await);
    assert_eq!(fixture.taken.lock().unwrap().len(), before + 1, "once");
    let bcc = "From: cu@cust.test\r\nTo: someone@cust.test\r\nDelivered-To: ticket-77@acme.test\r\nSubject: bcc\r\nMessage-ID: <bcc@cust.test>\r\n\r\nhi\r\n";
    let bcc_id = uid(&post(bcc).await);
    let got = fixture.taken.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (got.communication, got.address.as_str(), got.token.as_deref()),
        (bcc_id, "ticket-*@acme.test", Some("77")),
        "found by the recipient it was delivered to"
    );
    // A registration that does not keep the mail leaves it out of what people list; the other is kept.
    assert_eq!(t.comm(bcc_id).await["hidden_from_inbox"], json!(true));
    assert_eq!(t.comm(both).await["hidden_from_inbox"], json!(false), "one of its apps keeps it");
    let listed = t.ok(mgr, "GET", "/communications", &[("direction", "Received")], Value::Null).await.to_string();
    assert!(!listed.contains(&bcc_id.to_string()) && listed.contains(&comm.to_string()));
    // Mail for no registration is stored as before, and handed to nobody.
    let before = fixture.taken.lock().unwrap().len();
    let other = uid(&post("From: cu@cust.test\r\nTo: elsewhere@acme.test\r\nSubject: x\r\nMessage-ID: <other@cust.test>\r\n\r\nhi\r\n").await);
    let other_row = t.comm(other).await;
    assert_eq!((fixture.taken.lock().unwrap().len(), other_row["routed_to"].clone()), (before, Value::Null));

    // ───────────── a handler that fails leaves the mail delivered, logged, and its own writes undone ─────────────
    let writes = t.scalar::<i64>("select count(*) from comms_mail_notice where tenant_id = $1 and account_id = 'fixture' and $2::uuid is null", None).await;
    fixture.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let failing = uid(&post("From: cu@cust.test\r\nTo: support@acme.test\r\nSubject: fails\r\nMessage-ID: <fail@cust.test>\r\n\r\nhi\r\n").await);
    fixture.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let c = t.comm(failing).await;
    assert_eq!(
        (c["status"].clone(), c["direction"].clone(), c["routed_to"].clone(), c["hidden_from_inbox"].clone()),
        (json!("Received"), json!("Received"), Value::Null, json!(false))
    );
    assert!(c["route_error"].as_str().unwrap().contains("fixture: the fixture refuses this one"), "{}", c["route_error"]);
    assert_eq!(
        t.scalar::<i64>("select count(*) from comms_mail_notice where tenant_id = $1 and account_id = 'fixture' and $2::uuid is null", None).await,
        writes,
        "its write was undone"
    );
    // An app that is not there (uninstalled) is the same.
    register("gone", "old-*@acme.test", true).await.unwrap();
    let c = t.comm(uid(&post("From: cu@cust.test\r\nTo: old-1@acme.test\r\nSubject: x\r\nMessage-ID: <gone@cust.test>\r\n\r\nhi\r\n").await)).await;
    assert!(c["route_error"].as_str().unwrap().contains("gone"), "{}", c["route_error"]);
    // After a failure the next message is taken as before.
    let n = fixture.taken.lock().unwrap().len();
    post("From: cu@cust.test\r\nTo: support@acme.test\r\nSubject: ok\r\nMessage-ID: <ok@cust.test>\r\n\r\nhi\r\n").await;
    assert_eq!(fixture.taken.lock().unwrap().len(), n + 1);

    // ───────────── an app sends with Reply-To and threading headers, and gets the Message-ID back ─────────────
    let record = Uuid::new_v4();
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    let sent = outbound::send(
        k,
        &sys,
        &mut tx,
        &outbound::Message {
            to: vec!["cu@cust.test".into()],
            subject: "Re: Printer on fire".into(),
            html: "<p>On it.</p>".into(),
            reference: Some(("Customer".into(), record)),
            reply_to: Some("Tickets <tickets+k3j9x2@acme.test>".into()),
            in_reply_to: Some("<m2@cust.test>".into()),
            references: vec!["m1@cust.test".into(), "<m2@cust.test>".into()],
            envelope_sender: Some("bounce+k3j9x2@acme.test".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Refused, and nothing queued: header text in place of ids, addresses or domains that are not the workspace's.
    for bad in [
        outbound::Message { in_reply_to: Some("m2@cust.test\r\nBcc: evil@x.test".into()), ..Default::default() },
        outbound::Message { references: vec!["not an id".into()], ..Default::default() },
        outbound::Message { reply_to: Some("a@b.test\r\nBcc: evil@x.test".into()), ..Default::default() },
        outbound::Message { reply_to: Some("two@b.test, three@b.test".into()), ..Default::default() },
        outbound::Message { envelope_sender: Some("bounce@evil.test".into()), ..Default::default() },
    ] {
        let mut m = bad;
        m.to = vec!["cu@cust.test".into()];
        m.subject = "x".into();
        m.html = "<p>x</p>".into();
        assert!(matches!(outbound::send(k, &sys, &mut tx, &m).await, Err(Error::Invalid(_) | Error::Validation(_))), "{m:?}");
    }
    tx.commit().await.unwrap();
    assert!(sent.message_id.ends_with("@acme.test"), "{}", sent.message_id);
    let row = t.comm(sent.communication).await;
    assert_eq!((row["message_id"].clone(), row["thread_key"].clone()), (json!(sent.message_id), json!("m1@cust.test")), "stored, in the thread it answers");
    assert_eq!(row["mail_references"], json!("m1@cust.test m2@cust.test"));
    let before = smtp.count();
    t.drain().await;
    assert!(smtp.count() > before);
    assert_eq!(
        t.scalar::<i64>("select count(*) from e_communication where tenant_id = $1 and subject = 'x' and direction = 'Sent' and $2::uuid is null", None).await,
        0,
        "the refused ones were never queued"
    );
    let mail = smtp.mails().into_iter().find(|m| m.data.contains(&sent.message_id)).expect("the message went out");
    assert_eq!(mail.from, "bounce+k3j9x2@acme.test", "the envelope sender");
    assert!(mail.data.contains(&format!("Message-ID: <{}>", sent.message_id)), "{}", mail.data);
    assert_eq!(header(&mail.data, "Reply-To").as_deref(), Some("Tickets <tickets+k3j9x2@acme.test>"));
    assert_eq!(header(&mail.data, "In-Reply-To").as_deref(), Some("<m2@cust.test>"));
    assert_eq!(header(&mail.data, "References").as_deref(), Some("<m1@cust.test> <m2@cust.test>"));
    assert!(!mail.data.contains("evil"), "no header from anything an app passed");
    // The customer's answer to it, to the Reply-To address, finds the message it answers.
    let answer = format!(
        "From: cu@cust.test\r\nTo: tickets+k3j9x2@acme.test\r\nSubject: Re: Re: Printer on fire\r\nMessage-ID: <m3@cust.test>\r\nIn-Reply-To: <{}>\r\n\r\nThanks.\r\n",
        sent.message_id
    );
    let a = t.comm(uid(&post(&answer).await)).await;
    assert_eq!(
        (a["thread_key"].clone(), a["reference_entity"].clone(), a["reference_id"].clone()),
        (json!("m1@cust.test"), json!("Customer"), json!(record.to_string()))
    );

    // Erasing the sender reaches the headers kept with their mail (their Reply-To, recipients and the rest).
    assert!(t.comm(comm).await["headers"].is_object());
    k.erase_personal_data(admin, "cu@cust.test", "Request 10").await.unwrap();
    let erased = t.comm(comm).await;
    assert_eq!((erased["sender"].clone(), erased["headers"].clone()), (Value::Null, Value::Null), "{erased:?}");
}

fn new_meeting(record: Uuid, host: Uuid) -> ferrum_app_comms::meetings::NewMeeting<'static> {
    let start = chrono::Utc::now() + chrono::Duration::minutes(5);
    ferrum_app_comms::meetings::NewMeeting { entity: "Booking", record, title: "Haircut", starts_at: start, ends_at: start + chrono::Duration::hours(1), host }
}

/// Meetings another app makes for its records: links, guests, moving, ending, attendance.
async fn app_meetings(t: &T, users: &HashMap<String, Ctx>, livekit: &Egress) {
    use ferrum_app_comms::meetings::{self as m, MeetingError};
    let (k, tenant) = (&t.k, t.tenant);
    let (alice, bob, carol) = (&users["alice"], &users["bob"], &users["carol"]);
    let claims = |jwt: &str| -> Value {
        let part = jwt.split('.').nth(1).unwrap();
        serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
    };
    m::available(k, tenant).await.expect("a meeting server is set up");
    let record = Uuid::new_v4();
    let made = m::create(k, tenant, new_meeting(record, alice.user)).await.unwrap();
    assert_eq!((made.entity.as_str(), made.record, made.host, made.title.as_str()), ("Booking", record, Some(alice.user), "Haircut"));
    assert_eq!(m::create(k, tenant, new_meeting(record, alice.user)).await.unwrap().id, made.id, "one open meeting per record");
    assert_eq!(m::find(k, tenant, "Booking", record).await.unwrap().unwrap().id, made.id);
    assert!(m::find(k, tenant, "Booking", Uuid::new_v4()).await.unwrap().is_none());
    let mut backwards = new_meeting(Uuid::new_v4(), alice.user);
    backwards.ends_at = backwards.starts_at;
    assert!(matches!(m::create(k, tenant, backwards).await, Err(MeetingError::Invalid(_))));
    // Not in anybody's calendar.
    let listed = t
        .ok(
            carol,
            "GET",
            "/calendar/events",
            &[
                ("from", &(chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339()),
                ("to", &(chrono::Utc::now() + chrono::Duration::days(300)).to_rfc3339()),
            ],
            Value::Null,
        )
        .await;
    assert!(!listed.to_string().contains("Haircut"), "{listed}");

    // A member's link leads to the room's page; the room admits members, with a token for this room only.
    let link = m::member_link(k, tenant, made.id).await.unwrap();
    assert_eq!(link, format!("https://erp.acme.test/meet/room/{}", made.id));
    let pass = t.ok(bob, "POST", &format!("/meet/room/{}/token", made.id), &[], Value::Null).await;
    let room = format!("{}-room-{}", tenant.simple(), made.id.simple());
    assert_eq!(claims(pass["token"].as_str().unwrap())["video"]["room"], json!(room));

    // An outside guest's link: no account, this meeting only, expiring.
    let guest = m::guest_link(k, tenant, made.id, "Gus Guest", "Gus@Mail.test").await.unwrap();
    assert!(guest.url.starts_with(&format!("https://erp.acme.test/meet/guest/acme/m.{}.", made.id.simple())), "{}", guest.url);
    assert_eq!(guest.expires_at, made.ends_at + chrono::Duration::hours(2));
    assert_eq!(m::guest_link(k, tenant, made.id, "Gus Guest", "gus@mail.test").await.unwrap(), guest, "the same link again");
    assert!(matches!(m::guest_link(k, tenant, made.id, "Gus", "not an address").await, Err(MeetingError::Invalid(_))));
    let token = guest.url.rsplit('/').next().unwrap().to_string();
    let join = |token: String| t.call(None, "POST", "/meet/guest", &[], json!({"token": token}));
    let pass = join(token.clone()).await.unwrap();
    assert_eq!((pass["name"].clone(), pass["title"].clone()), (json!("Gus Guest"), json!("Haircut")));
    let c = claims(pass["token"].as_str().unwrap());
    assert_eq!(c["video"]["room"], json!(room), "admits to this meeting only");
    assert_eq!(c["name"], json!("Gus Guest (guest)"));
    // A link altered (another address, another meeting) is refused.
    let parts: Vec<&str> = token.split('.').collect();
    let other_address = format!("m.{}.{}.{}.{}", parts[1], base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("eve@mail.test"), parts[3], parts[4]);
    refused(join(other_address).await, "not found");
    let other = m::create(k, tenant, new_meeting(Uuid::new_v4(), alice.user)).await.unwrap();
    refused(join(format!("m.{}.{}.{}.{}", other.id.simple(), parts[2], parts[3], parts[4])).await, "not found");
    // Long over: the link stops. Moved: it follows.
    let over = chrono::Utc::now() - chrono::Duration::hours(3);
    t.exec(
        &format!(
            "update comms_meeting set starts_at = '{}', ends_at = '{}' where tenant_id = $1 and id = '{}'",
            over - chrono::Duration::hours(1),
            over,
            made.id
        ),
        None,
    )
    .await;
    refused(join(token.clone()).await, "not found");
    let moved_to = chrono::Utc::now() + chrono::Duration::days(2);
    let moved = m::reschedule(k, tenant, made.id, moved_to, moved_to + chrono::Duration::minutes(30)).await.unwrap();
    assert_eq!(moved.ends_at, moved_to + chrono::Duration::minutes(30));
    join(token.clone()).await.expect("the same link works at the new time");
    assert!(matches!(m::reschedule(k, tenant, made.id, moved_to, moved_to).await, Err(MeetingError::Invalid(_))));

    // Attendance from the room service: Bob joined three minutes ago and is still there; Gus
    // came from a phone and a laptop at overlapping times.
    let now = chrono::Utc::now().timestamp();
    let (bob_id, gus_hex) = (format!("{}.ab12cd34", bob.user.simple()), hex::encode("gus@mail.test"));
    *livekit.here.lock().unwrap() = vec![
        json!({"identity": bob_id, "name": "Bob Shah", "joined_at": (now - 180).to_string()}),
        json!({"identity": format!("guest.{gus_hex}.11111111"), "name": "Gus Guest (guest)", "joined_at": now - 120}),
        json!({"identity": format!("guest.{gus_hex}.22222222"), "name": "Gus Guest (guest)", "joined_at": now - 60}),
        json!({"identity": "agent-1", "name": "Recorder"}),
    ];
    m::record_attendance(k, tenant, made.id).await.unwrap();
    let who = m::attendance(k, tenant, made.id).await.unwrap();
    assert_eq!(who.len(), 2, "the recorder is not a person: {who:?}");
    let bob_in = who.iter().find(|a| a.user == Some(bob.user)).unwrap();
    assert!((179..=185).contains(&bob_in.seconds), "{}", bob_in.seconds);
    let gus = who.iter().find(|a| a.email.as_deref() == Some("gus@mail.test")).unwrap();
    assert_eq!((gus.joinings, gus.user), (2, None));
    assert!((119..=125).contains(&gus.seconds), "two devices at once count once: {}", gus.seconds);
    // The upkeep reads rooms of meetings that are on: this one is two days away, so it does not.
    let before: i64 = t.scalar("select count(*) from comms_attendance where tenant_id = $1 and ($2::uuid is null or true)", None).await;
    livekit.here.lock().unwrap().clear();
    t.maintenance(&FakeImap::default()).await;
    assert_eq!(t.scalar::<i64>("select count(*) from comms_attendance where tenant_id = $1 and ($2::uuid is null or true)", None).await, before);
    // Held now, the upkeep keeps the last time seen current.
    let now_on = chrono::Utc::now();
    m::reschedule(k, tenant, made.id, now_on - chrono::Duration::minutes(10), now_on + chrono::Duration::minutes(20)).await.unwrap();
    *livekit.here.lock().unwrap() = vec![json!({"identity": bob_id, "name": "Bob Shah", "joined_at": (now - 180).to_string()})];
    t.exec(&format!("update comms_attendance set last_seen = last_seen - interval '1 minute' where tenant_id = $1 and room_id = '{}'", made.id), None).await;
    let seen_before = m::attendance(k, tenant, made.id).await.unwrap().iter().find(|a| a.user == Some(bob.user)).unwrap().last_seen;
    t.maintenance(&FakeImap::default()).await;
    assert!(m::attendance(k, tenant, made.id).await.unwrap().iter().find(|a| a.user == Some(bob.user)).unwrap().last_seen > seen_before);

    // Ending: the room is closed, links stop, attendance stays, ending again changes nothing.
    livekit.calls.lock().unwrap().clear();
    let ended = m::end(k, tenant, made.id).await.unwrap();
    assert!(ended.ended_at.is_some());
    let paths: Vec<String> = livekit.calls.lock().unwrap().iter().map(|c| c.0.clone()).collect();
    assert_eq!(paths, ["/twirp/livekit.RoomService/ListParticipants", "/twirp/livekit.RoomService/DeleteRoom"]);
    assert_eq!(m::end(k, tenant, made.id).await.unwrap().ended_at, ended.ended_at);
    assert!(matches!(m::guest_link(k, tenant, made.id, "Gus", "gus@mail.test").await, Err(MeetingError::Ended)));
    refused(join(token).await, "not found");
    refused(t.call(Some(bob), "POST", &format!("/meet/room/{}/token", made.id), &[], Value::Null).await, "not found");
    assert_eq!(m::attendance(k, tenant, made.id).await.unwrap().len(), 2);
    // A record gets a new meeting once the last one ended.
    assert_ne!(m::create(k, tenant, new_meeting(record, alice.user)).await.unwrap().id, made.id);
    assert!(matches!(m::get(k, tenant, Uuid::new_v4()).await, Err(MeetingError::NotFound)));
    // A room someone started in Meet is not an app's meeting.
    let quick = uid(&t.ok(alice, "POST", "/meet/rooms", &[], json!({})).await);
    assert!(matches!(m::guest_link(k, tenant, quick, "Gus", "gus@mail.test").await, Err(MeetingError::NotFound)));
    // The next meeting of the record is on within a quarter of an hour, so later upkeep reads its room too: Bob's
    // second row is what his erasure, further on, finds beside the first.
}

/// The tables, the vault's included, any of whose rows holds `secret` as plain text.
async fn plain_anywhere(k: &Kernel, secret: &str) -> Vec<String> {
    let mut tx = k.db.pool.begin().await.unwrap();
    sqlx::query("select set_config('ferrum.vault', 'on', true)").execute(&mut *tx).await.unwrap();
    let tables: Vec<(String, String)> =
        sqlx::query_as("select schemaname::text, tablename::text from pg_tables where schemaname not in ('pg_catalog', 'information_schema')")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert!(tables.iter().any(|(s, _)| s == "vault"), "the vault's tables are among them");
    let mut found = vec![];
    for (schema, table) in tables {
        let sql = format!("select count(*) from \"{schema}\".\"{table}\" t where t::text like '%' || $1 || '%'");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(secret).fetch_one(&mut *tx).await.unwrap();
        if n > 0 {
            found.push(format!("{schema}.{table}"));
        }
    }
    tx.rollback().await.unwrap();
    found
}
