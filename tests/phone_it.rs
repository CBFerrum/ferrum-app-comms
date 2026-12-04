//! Phone lines (S14-14, S14-15; design gapclose/design/S14-S15-S16.md C2) against a real PostgreSQL
//! (`FERRUM_COMMS_TEST_DATABASE_URL`, default `postgres://ferrum:ferrum@localhost:5432/ferrum_comms_test`; reset first) and
//! a stand-in for LiveKit's server API (and the operator's object storage), which keeps what it was sent.
//!
//! One scenario (the settings are the process's): each section is named after the test the design names, and each guard
//! has an assertion that fails when the guard is removed.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::vault::{New, Rule, Scope, Zeroizing};
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, SiteRequest};
use ferrum_meta::Catalog;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";
const SECRET: &str = "a-secret-only-livekit-and-ferrum-know";
const LINE: &str = "+44 20 7946 0000";
const LINE_N: &str = "+442079460000";
const CALLER: &str = "+14155550111";

fn url() -> String {
    std::env::var("FERRUM_COMMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_comms_test".into())
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

#[track_caller]
fn uid(v: &Value) -> Uuid {
    v["id"].as_str().unwrap_or_else(|| panic!("no id in {v}")).parse().unwrap()
}

// ───────────────────────────── LiveKit (and the bucket), as a stand-in ─────────────────────────────

/// What LiveKit's server API answers (Twirp, JSON), and the bucket's presigned requests, with what each was sent: method,
/// path and body. `drop_dial`: CreateSIPParticipant is read and the connection closed with no answer.
pub struct Stand {
    pub url: String,
    pub calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    pub here: Arc<Mutex<Vec<Value>>>,
    pub drop_dial: Arc<AtomicBool>,
}

impl Stand {
    pub async fn start() -> Stand {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
        let here: Arc<Mutex<Vec<Value>>> = Arc::default();
        let drop_dial: Arc<AtomicBool> = Arc::default();
        let (c, h, d) = (calls.clone(), here.clone(), drop_dial.clone());
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                let (c, h, d) = (c.clone(), h.clone(), d.clone());
                tokio::spawn(async move {
                    let mut reader = BufReader::new(sock);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let mut parts = line.split(' ');
                    let (method, path) = (parts.next().unwrap_or_default().to_string(), parts.next().unwrap_or_default().to_string());
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = h.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    c.lock().unwrap().push((method.clone(), path.clone(), body.clone()));
                    let rpc = path.rsplit('/').next().unwrap_or_default().to_string();
                    if rpc == "CreateSIPParticipant" && d.load(Ordering::SeqCst) {
                        return; // read, never answered: the caller cannot know whether it rang
                    }
                    let n = c.lock().unwrap().len();
                    let (status, answer) = match (method.as_str(), rpc.as_str()) {
                        ("DELETE", _) => (204, Value::Null),
                        ("GET", _) => (200, json!({"object": path})),
                        (_, "CreateSIPInboundTrunk") => (200, json!({"sip_trunk_id": "ST_in"})),
                        (_, "CreateSIPOutboundTrunk") => (200, json!({"sip_trunk_id": "ST_out"})),
                        (_, "CreateSIPDispatchRule") => (200, json!({"sip_dispatch_rule_id": format!("SDR_{n}")})),
                        (_, "ListParticipants") => (200, json!({"participants": h.lock().unwrap().clone()})),
                        (_, "CreateSIPParticipant") => (200, json!({"participant_identity": body["participant_identity"], "room_name": body["room_name"]})),
                        (_, "StartRoomCompositeEgress" | "StartParticipantEgress") => {
                            (200, json!({"egress_id": format!("EG_{n}"), "room_name": body["room_name"]}))
                        }
                        (_, "StopEgress") => (200, json!({"egress_id": body["egress_id"], "status": "EGRESS_ENDING"})),
                        (_, "CreateIngress") => (200, json!({"ingress_id": format!("IN_{n}")})),
                        (
                            _,
                            "UpdateSIPInboundTrunk" | "UpdateSIPOutboundTrunk" | "DeleteSIPDispatchRule" | "DeleteRoom" | "RemoveParticipant" | "DeleteIngress",
                        ) => (200, json!({})),
                        _ => (404, json!({"code": "bad_route", "msg": "no such method"})),
                    };
                    let text = if answer.is_null() { String::new() } else { answer.to_string() };
                    let mut sock = reader.into_inner();
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", text.len());
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(text.as_bytes()).await.unwrap();
                });
            }
        });
        Stand { url, calls, here, drop_dial }
    }

    /// The bodies of the calls of LiveKit method `rpc`, oldest first.
    pub fn saw(&self, rpc: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(_, p, _)| p.ends_with(&format!("/{rpc}"))).map(|(_, _, b)| b.clone()).collect()
    }

    /// The paths of the bucket's requests of `method` (GET, DELETE).
    pub fn bucket(&self, method: &str) -> Vec<String> {
        self.calls.lock().unwrap().iter().filter(|(m, p, _)| m == method && !p.contains("/twirp/")).map(|(_, p, _)| p.clone()).collect()
    }
}

/// The platform's object storage, in memory (recordings become its files).
#[derive(Default)]
struct MemStore(Mutex<std::collections::HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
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

// ───────────────────────────── harness ─────────────────────────────

pub struct T {
    pub k: Arc<Kernel>,
    pub lk: Stand,
    pub acme: Uuid,
    pub beta: Uuid,
    pub admin: Ctx,
    pub beta_admin: Ctx,
    pub mgr: Ctx,
    pub ana: Ctx,
    pub raj: Ctx,
    /// The API key LiveKit signs its webhooks with, as the rendered file names it.
    pub key: String,
}

impl T {
    pub async fn jobs(&self) {
        while self.k.run_jobs_once(4).await.unwrap() > 0 {}
    }

    pub async fn status(&self, who: &Ctx) -> Value {
        let req = SiteRequest {
            tenant: who.tenant,
            user: Some(who.clone()),
            method: "GET".into(),
            path: "/phone/status".into(),
            query: Map::new(),
            headers: Map::new(),
            body: vec![],
            client_ip: "127.0.0.1".into(),
        };
        let r = self.k.hooks.site("comms").unwrap().handle(&self.k, req).await.unwrap();
        serde_json::from_slice(&r.body).unwrap()
    }

    pub async fn invoke(&self, who: &Ctx, capability: &str, input: Value, key: &str) -> Result<Value, Error> {
        self.k.invoke(who, Invocation::new(capability, input).key(key.to_string())).await.map(|r| r.result)
    }

    pub async fn scalar<O: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(&self, tenant: Uuid, sql: &str) -> O {
        let mut tx = self.k.db.tenant_tx(tenant).await.unwrap();
        let v: O = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(tenant).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        v
    }

    pub async fn exec(&self, tenant: Uuid, sql: &str) {
        let mut tx = self.k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    /// LiveKit's webhook `event` for room `room` and a SIP participant, as LiveKit signs it with `secret`.
    pub async fn told(&self, secret: &str, event: &Value) -> Result<(), Error> {
        let body = event.to_string().into_bytes();
        self.k.installation_callback("comms", "livekit", &signed(&self.key, secret, &body), &body).await
    }
}

/// The headers LiveKit sends with a webhook: a JWT (HS256) with the body's SHA-256.
pub fn signed(key: &str, secret: &str, body: &[u8]) -> BTreeMap<String, String> {
    let now = chrono::Utc::now().timestamp();
    let claims = json!({"iss": key, "nbf": now - 5, "exp": now + 300, "sha256": STANDARD.encode(Sha256::digest(body))});
    let unsigned = format!("{}.{}", URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#), URL_SAFE_NO_PAD.encode(claims.to_string()));
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(unsigned.as_bytes());
    let jwt = format!("{unsigned}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()));
    BTreeMap::from([("authorization".to_string(), jwt), ("content-type".to_string(), "application/webhook+json".to_string())])
}

/// A SIP participant's event in `room` (LiveKit's webhook JSON).
pub fn sip_event(event: &str, room: &str, call_id: &str, identity: &str, status: &str) -> Value {
    json!({
        "event": event, "id": format!("EV_{}", Uuid::new_v4().simple()), "createdAt": chrono::Utc::now().timestamp(),
        "room": {"name": room, "sid": "RM_1"},
        "participant": {"identity": identity, "kind": "SIP", "attributes": {
            "sip.callID": call_id, "sip.phoneNumber": CALLER, "sip.trunkPhoneNumber": LINE_N, "sip.callStatus": status}},
    })
}

#[test]
fn phone() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let db = Db::connect(DbConfig { url: url(), max_connections: 2, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    db.pool.close().await;
    let db = Db::connect(DbConfig { url: url(), max_connections: 12, ..Default::default() }).await.expect("connect");
    let opener = ferrum_kernel::vault::Opener {
        database_url: url(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_comms::packages().expect("app packages"));
    let mut hooks = HookRegistry::default();
    let mut vault = None;
    hooks.app("comms", &[], |h| {
        ferrum_app_comms::register(h);
        vault = Some(h.vault());
    });
    hooks.own("comms", &ferrum_app_comms::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], hooks_url: Some("https://hooks.acme.test".into()), ..Default::default() };
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, settings, None).await.expect("boot");
    k.set_file_store(Arc::new(MemStore::default()));
    let vault = vault.expect("Comms' handle");

    let lk = Stand::start().await;
    let meet_url = lk.url.replacen("http://", "ws://", 1);
    // SAFETY: the one test in this process.
    unsafe {
        std::env::set_var("FERRUM_MEET_URL", &meet_url);
        std::env::set_var("FERRUM_MEET_API_URL", &lk.url);
    }
    let workspace = |slug: &str| NewTenant {
        slug: slug.into(),
        name: slug.into(),
        admin_email: format!("admin@{slug}.test"),
        admin_password: PASSWORD.into(),
        admin_name: None,
        packages: vec!["core".into(), "comms".into()],
        settings: None,
    };
    let acme = k.create_tenant(workspace("acme")).await.expect("acme");
    let beta = k.create_tenant(workspace("beta")).await.expect("beta");
    let login = |slug: &'static str, tenant: Uuid| {
        let k = k.clone();
        async move {
            let s = k.login(slug, &format!("admin@{slug}.test"), PASSWORD).await.unwrap();
            k.load_ctx(tenant, s.user, Some(s.token_version), "it".into()).await.unwrap()
        }
    };
    let admin = login("acme", acme).await;
    let beta_admin = login("beta", beta).await;
    let person = |email: &str, name: &str, roles: &[&str]| {
        let (k, admin) = (k.clone(), admin.clone());
        let (email, name, roles): (String, String, Vec<String>) = (email.into(), name.into(), roles.iter().map(|r| r.to_string()).collect());
        async move {
            let id = k.create_user(&admin, &email, &name, Some(PASSWORD), &roles, false).await.unwrap();
            k.load_ctx(admin.tenant, id, None, "it".into()).await.unwrap()
        }
    };
    let mgr = person("mgr@acme.test", "Meera Manager", &["Comms Manager", "Comms User"]).await;
    let ana = person("ana@acme.test", "Ana Rao", &["Comms User"]).await;
    let raj = person("raj@acme.test", "Raj Iyer", &["Comms User"]).await;

    // LiveKit's secret as the operator gave it, kept by the service meet's first render (it names it ferrum.<version>).
    let rule = Rule { hosts: vec!["127.0.0.1".into()], ..Default::default() };
    vault.set(&k, Scope::Installation, "meet.secret", New::Value(Zeroizing::new(SECRET.as_bytes().to_vec())), rule).await.unwrap();
    let key = livekit_yaml_has_redis_and_webhook(&k, &meet_url).await;
    let t = T { k, lk, acme, beta, admin, beta_admin, mgr, ana, raj, key };

    let line = no_line_unavailable(&t).await;
    sync_sends_the_trunk(&t, line).await;
    number_claimed_once_across_workspaces(&t).await;
    callback_bad_jwt_401(&t).await;
    let call = callback_twice_one_call(&t).await;
    first_answer_wins(&t, call).await;
    a_finished_call_tells_other_apps_once(&t, call).await;
    dial_never_twice(&t, line).await;
    media::all(&t, &vault, line).await;
}

/// The service meet writes the Redis LiveKit shares with LiveKit SIP and Egress, and the webhook address phone calls
/// need; the service sip writes LiveKit SIP's file from the same key and Redis, and is refused until it is turned on.
async fn livekit_yaml_has_redis_and_webhook(k: &Kernel, meet_url: &str) -> String {
    let plain = k.render("meet", &|_: &str| None).await.expect("LiveKit's file");
    let text = String::from_utf8(plain.files[0].bytes.to_vec()).unwrap();
    assert!(!text.contains("redis:") && !text.contains("webhook:"), "without the setting, as before: {text:?}");
    let meet_url = meet_url.to_string();
    let settings = move |name: &str| match name {
        "comms.meet_redis" => Some("127.0.0.1:6379".to_string()),
        "comms.sip_enabled" => Some("true".to_string()),
        "comms.meet_url" => Some(meet_url.clone()),
        _ => None,
    };
    let r = k.render("meet", &settings).await.expect("LiveKit's file");
    let yaml = String::from_utf8(r.files[0].bytes.to_vec()).unwrap();
    assert!(yaml.contains("redis:\n  address: \"127.0.0.1:6379\"\n"), "{yaml}");
    assert!(yaml.contains("webhook:\n") && yaml.contains("\"https://hooks.acme.test/api/callbacks/comms/livekit\""), "{yaml}");
    let keys = yaml.split("keys:\n").nth(1).unwrap();
    let key = keys.split('"').nth(1).unwrap().to_string();
    assert!(key.starts_with("ferrum."), "{key}");
    assert!(keys.contains(&format!("\"{key}\": \"{SECRET}\"")), "the operator's secret was kept");
    assert!(yaml.contains(&format!("webhook:\n  api_key: \"{key}\"")), "{yaml}");
    let sip = k.render("sip", &settings).await.expect("LiveKit SIP's file");
    let sip = String::from_utf8(sip.files[0].bytes.to_vec()).unwrap();
    for part in [format!("api_key: \"{key}\""), "redis:\n  address: \"127.0.0.1:6379\"".into(), "sip_port: 5060".into(), "rtp_port: 10000-20000".into()] {
        assert!(sip.contains(&part), "{part} in {sip}");
    }
    assert!(k.render("sip", &|n: &str| (n == "comms.meet_redis").then(|| "127.0.0.1:6379".to_string())).await.is_err(), "off until comms.sip_enabled");
    key
}

/// Before a trunk is sent, nobody can call: the screen says so and `dial` is refused with the design's words.
async fn no_line_unavailable(t: &T) -> Uuid {
    assert_eq!(t.status(&t.ana).await["available"], json!(false));
    let trunk =
        t.k.insert(
            &t.mgr,
            "PhoneTrunk",
            obj(json!({"trunk_name": "Main", "address": "sip.provider.test", "username": "acme", "password": "trunk-pass", "enabled": true})),
        )
        .await
        .unwrap();
    let members = json!([{"user": "ana@acme.test", "answers": true, "calls_out": true}, {"user": "raj@acme.test", "answers": true, "calls_out": false}]);
    let line =
        t.k.insert(&t.mgr, "PhoneLine", obj(json!({"line_number": LINE, "label": "Sales", "trunk": trunk["id"], "members": members, "enabled": true})))
            .await
            .unwrap();
    let line = uid(&Value::Object(line));
    let r = t.invoke(&t.ana, "comms.phone_line.dial", json!({"id": line, "params": {"to": "+14155550100"}}), "dial-0").await;
    assert!(matches!(&r, Err(Error::Unavailable(m)) if m == "no phone line is set up"), "{r:?}");
    assert!(t.lk.saw("CreateSIPParticipant").is_empty());
    line
}

/// Send: the numbers are claimed, then the trunk goes both ways and the line gets its rule, the ids written back.
async fn sync_sends_the_trunk(t: &T, line: Uuid) {
    let trunk: Uuid = t.scalar(t.acme, "select id from e_phone_trunk where tenant_id = $1").await;
    assert_eq!(t.k.run_action(&t.mgr, "PhoneTrunk", trunk, "sync", json!({})).await.unwrap(), json!({"queued": true}));
    assert!(t.k.run_action(&t.ana, "PhoneTrunk", trunk, "sync", json!({})).await.is_err(), "a Comms Manager's");
    t.jobs().await;
    let inbound = t.lk.saw("CreateSIPInboundTrunk");
    assert_eq!(inbound.len(), 1);
    assert_eq!((inbound[0]["trunk"]["numbers"].clone(), inbound[0]["trunk"]["auth_password"].clone()), (json!([LINE_N]), json!("trunk-pass")));
    assert_eq!(t.lk.saw("CreateSIPOutboundTrunk")[0]["trunk"]["address"], json!("sip.provider.test"));
    let rule = &t.lk.saw("CreateSIPDispatchRule")[0];
    assert_eq!(rule["rule"]["dispatch_rule_individual"]["room_prefix"], json!(format!("{}-pc-", t.acme.simple())));
    assert_eq!(rule["inbound_numbers"], json!([LINE_N]));
    let state: (String, String) = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_as("select sync_state, outbound_trunk_id from e_phone_trunk where tenant_id = $1").bind(t.acme).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(state, ("Sent".to_string(), "ST_out".to_string()));
    let claimed: Uuid = t.scalar(t.acme, &format!("select line_id from comms_phone_number where tenant_id = $1 and number = '{LINE_N}'")).await;
    assert_eq!(claimed, line);
    let status = t.status(&t.ana).await;
    assert_eq!((status["available"].clone(), status["lines"][0]["id"].clone()), (json!(true), json!(line)));
    assert_eq!(t.status(&t.raj).await["available"], json!(false), "Raj answers the line but does not call out from it");
}

/// A number another workspace holds is never sent: the claim's primary key refuses it, and the trunk says why.
async fn number_claimed_once_across_workspaces(t: &T) {
    let before = t.lk.saw("CreateSIPInboundTrunk").len();
    let trunk = t.k.insert(&t.beta_admin, "PhoneTrunk", obj(json!({"trunk_name": "Beta", "address": "sip.other.test", "enabled": true}))).await.unwrap();
    let trunk = uid(&Value::Object(trunk));
    t.k.insert(&t.beta_admin, "PhoneLine", obj(json!({"line_number": "+44 (20) 7946-0000", "trunk": trunk, "enabled": true}))).await.unwrap();
    t.k.run_action(&t.beta_admin, "PhoneTrunk", trunk, "sync", json!({})).await.unwrap();
    t.jobs().await;
    let (state, error): (String, String) = {
        let mut tx = t.k.db.tenant_tx(t.beta).await.unwrap();
        let r = sqlx::query_as("select sync_state, sync_error from e_phone_trunk where tenant_id = $1").bind(t.beta).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(state, "Failed");
    assert!(error.contains("used in another workspace") && error.contains(LINE_N), "{error}");
    assert_eq!(t.lk.saw("CreateSIPInboundTrunk").len(), before, "nothing was sent");
    assert_eq!(t.scalar::<i64>(t.beta, "select count(*) from comms_phone_number where tenant_id = $1").await, 0);
}

/// Every refusal of the callback is the same 401, and nothing is written: a wrong signature, a changed body, another key,
/// no signature at all.
async fn callback_bad_jwt_401(t: &T) {
    let room = format!("{}-pc-_{CALLER}_bad", t.acme.simple());
    let event = sip_event("participant_joined", &room, "SCL_bad", "sip_caller", "active");
    let body = event.to_string().into_bytes();
    let unauthorized = |r: Result<(), Error>| assert!(matches!(&r, Err(Error::Unauthorized(m)) if m == "this call was not accepted"), "{r:?}");
    unauthorized(t.told("not-the-secret", &event).await);
    let mut changed = body.clone();
    changed.extend_from_slice(b" ");
    unauthorized(t.k.installation_callback("comms", "livekit", &signed(&t.key, SECRET, &body), &changed).await);
    unauthorized(t.k.installation_callback("comms", "livekit", &signed("someone-else", SECRET, &body), &body).await);
    unauthorized(t.k.installation_callback("comms", "livekit", &BTreeMap::new(), &body).await);
    assert_eq!(t.scalar::<i64>(t.acme, "select count(*) from e_phone_call where tenant_id = $1").await, 0);
}

/// LiveKit tells of a call at least once: the same call told twice is one call, ringing once for each member who answers.
async fn callback_twice_one_call(t: &T) -> Uuid {
    let room = format!("{}-pc-_{CALLER}_r1", t.acme.simple());
    let event = sip_event("participant_joined", &room, "SCL_1", "sip_caller", "active");
    t.told(SECRET, &event).await.unwrap();
    t.told(SECRET, &event).await.unwrap();
    assert_eq!(t.scalar::<i64>(t.acme, "select count(*) from e_phone_call where tenant_id = $1 and sip_call_id = 'SCL_1'").await, 1);
    let call: Uuid = t.scalar(t.acme, "select id from e_phone_call where tenant_id = $1 and sip_call_id = 'SCL_1'").await;
    let (state, number): (String, String) = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_as("select state, other_number from e_phone_call where tenant_id = $1 and id = $2")
            .bind(t.acme)
            .bind(call)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!((state.as_str(), number.as_str()), ("Ringing", CALLER));
    let rang: i64 = t.scalar(t.acme, &format!("select count(*) from notification where tenant_id = $1 and kind = 'comms.call' and record_id = '{call}'")).await;
    assert_eq!(rang, 2, "once for Ana, once for Raj");
    call
}

/// Two members press Answer at once: one answers, the other is told who did.
async fn first_answer_wins(t: &T, call: Uuid) {
    let (a, b) = tokio::join!(t.k.run_action(&t.ana, "PhoneCall", call, "answer", json!({})), t.k.run_action(&t.raj, "PhoneCall", call, "answer", json!({})));
    let (won, lost, winner) = match (&a, &b) {
        (Ok(w), Err(l)) => (w, l, "ana@acme.test"),
        (Err(l), Ok(w)) => (w, l, "raj@acme.test"),
        _ => panic!("exactly one answers: {a:?} {b:?}"),
    };
    assert!(matches!(lost, Error::Conflict(m) if *m == format!("{winner} answered it")), "{lost:?}");
    let pass = won["token"].as_str().unwrap().split('.').nth(1).unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(pass).unwrap()).unwrap();
    assert_eq!(claims["video"]["room"], json!(format!("{}-pc-_{CALLER}_r1", t.acme.simple())));
    let who: String = t.scalar(t.acme, &format!("select \"user\" from e_phone_call where tenant_id = $1 and id = '{call}' and state = 'Answered'")).await;
    assert_eq!(who, winner);
    assert!(t.k.run_action(&t.mgr, "PhoneCall", call, "answer", json!({})).await.is_err(), "not a member of the line");
}

/// The caller hangs up and LiveKit says so twice: the call ends once, other apps hear it once with no number, and it is
/// written once on the timeline.
async fn a_finished_call_tells_other_apps_once(t: &T, call: Uuid) {
    let room = format!("{}-pc-_{CALLER}_r1", t.acme.simple());
    let left = sip_event("participant_left", &room, "SCL_1", "sip_caller", "hangup");
    t.told(SECRET, &left).await.unwrap();
    t.told(SECRET, &left).await.unwrap();
    let told: Vec<Value> = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_scalar("select payload from outbox where tenant_id = $1 and topic = 'comms.call_finished' and record_id = $2")
            .bind(t.acme)
            .bind(call)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(told.len(), 1, "{told:?}");
    let keys: Vec<&String> = told[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["call", "direction", "line", "recording", "state"]);
    assert_eq!((told[0]["state"].clone(), told[0]["direction"].clone(), told[0]["recording"].clone()), (json!("Ended"), json!("Inbound"), json!(false)));
    assert!(!told[0].to_string().contains("4155550111"), "no number");
    let written: i64 =
        t.scalar(t.acme, &format!("select count(*) from e_communication where tenant_id = $1 and channel = 'Phone' and reference_id = '{call}'")).await;
    assert_eq!(written, 1);
}

/// A dial goes out once: its job runs once, and a participant already in the room is never dialled again; a dial whose
/// answer never came is Failed, "it may have rung", and not tried again.
async fn dial_never_twice(t: &T, line: Uuid) {
    assert!(matches!(
        t.invoke(&t.raj, "comms.phone_line.dial", json!({"id": line, "params": {"to": "+14155550100"}}), "raj-1").await,
        Err(Error::Forbidden(_))
    ));
    let placed = t
        .invoke(&t.ana, "comms.phone_line.dial", json!({"id": line, "params": {"to": "+1 415 555 0100", "entity": "Lead", "record": "L-1"}}), "dial-1")
        .await
        .unwrap();
    let call: Uuid = placed["call"].as_str().unwrap().parse().unwrap();
    assert!(placed["token"].as_str().is_some_and(|t| t.split('.').count() == 3));
    t.jobs().await;
    let dialled = t.lk.saw("CreateSIPParticipant");
    assert_eq!(dialled.len(), 1);
    let identity = format!("sip-{}", call.simple());
    assert_eq!(
        (dialled[0]["participant_identity"].clone(), dialled[0]["sip_trunk_id"].clone(), dialled[0]["sip_call_to"].clone()),
        (json!(identity), json!("ST_out"), json!("+14155550100"))
    );
    let attempts: i64 = t.scalar(t.acme, "select count(*) from job where tenant_id = $1 and kind = 'comms.call.dial' and max_attempts <> 1").await;
    assert_eq!(attempts, 0, "a dial's job runs once");
    // The same job run again (a replica that died after sending): the participant is in the room, so nobody is dialled.
    t.lk.here.lock().unwrap().push(json!({"identity": identity}));
    t.exec(t.acme, "update job set status = 'queued', attempts = 0, run_at = now() where tenant_id = $1 and kind = 'comms.call.dial'").await;
    t.jobs().await;
    assert_eq!(t.lk.saw("CreateSIPParticipant").len(), 1, "never dialled twice");
    // A dial the phone server took and never answered: it may have rung, so it is not tried again.
    t.lk.drop_dial.store(true, Ordering::SeqCst);
    let second = t.invoke(&t.ana, "comms.phone_line.dial", json!({"id": line, "params": {"to": "+14155550199"}}), "dial-2").await.unwrap();
    t.jobs().await;
    t.jobs().await;
    t.lk.drop_dial.store(false, Ordering::SeqCst);
    assert_eq!(t.lk.saw("CreateSIPParticipant").len(), 2);
    let (state, error): (String, String) = {
        let mut tx = t.k.db.tenant_tx(t.acme).await.unwrap();
        let r = sqlx::query_as("select state, error from e_phone_call where tenant_id = $1 and id = $2")
            .bind(t.acme)
            .bind(second["call"].as_str().unwrap().parse::<Uuid>().unwrap())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(state, "Failed");
    assert!(error.contains("may have rung"), "{error}");
}

#[path = "phone_it/media.rs"]
mod media;
