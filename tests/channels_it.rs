//! The six text and chat providers Comms ships as data (S2-C1, `docs/channels/*.json`): each is the package's word for
//! word, and each, taken up and pointed at a stand-in of its provider's shape, sends and reads its id, moves a send by
//! its delivery report, files a reply, and refuses a callback that does not prove itself.

mod outside;

use ferrum_kernel::messages::{self, ChannelInput, Message, Recipient};
use hmac::{Hmac, Mac};
use outside::*;
use std::collections::BTreeMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PHONE: &str = "+15551234567";

/// A provider as the tests drive it.
struct P {
    file: &'static str,
    name: &'static str,
    kind: &'static str,
    secrets: &'static [(&'static str, &'static str)],
    /// What the provider answers a send with, and the id it gives.
    answer: &'static str,
    id: &'static str,
    /// A delivery report and a reply for message `id`: the body and whether it is a form.
    report: &'static str,
    reply: &'static str,
    form: bool,
    /// The header an HMAC callback is signed in (with secret `app_secret`); none: the `token` query parameter.
    hmac: Option<&'static str>,
}

const TWILIO_SECRETS: &[(&str, &str)] =
    &[("account_sid", "AC1"), ("auth_token", "t0k"), ("messaging_service_sid", "MG1"), ("inbound_token", "h00k"), ("whatsapp_number", "+15550000000")];

const TWILIO_SMS: P = P {
    file: "twilio_sms",
    name: "Twilio SMS",
    kind: "text",
    secrets: TWILIO_SECRETS,
    answer: r#"{"sid": "SMa1", "status": "queued"}"#,
    id: "SMa1",
    report: "MessageSid=SMa1&MessageStatus=delivered",
    reply: "MessageSid=SMr1&From=%2B15551234567&Body=See+you+then",
    form: true,
    hmac: None,
};
const TWILIO_WHATSAPP: P = P {
    file: "twilio_whatsapp",
    name: "Twilio WhatsApp",
    kind: "chat",
    secrets: TWILIO_SECRETS,
    answer: r#"{"sid": "SMw1", "status": "queued"}"#,
    id: "SMw1",
    report: "MessageSid=SMw1&MessageStatus=read",
    reply: "MessageSid=SMr2&From=whatsapp%3A%2B15551234567&Body=See+you+then",
    form: true,
    hmac: None,
};
const META_WHATSAPP: P = P {
    file: "meta_whatsapp",
    name: "WhatsApp Cloud API",
    kind: "chat",
    secrets: &[("phone_number_id", "1001"), ("access_token", "EAA1"), ("app_secret", "s3cret"), ("verify_token", "v3rify")],
    answer: r#"{"messaging_product": "whatsapp", "messages": [{"id": "wamid.1"}]}"#,
    id: "wamid.1",
    report: r#"{"entry": [{"changes": [{"value": {"statuses": [{"id": "wamid.1", "status": "delivered"}]}}]}]}"#,
    reply: r#"{"entry": [{"changes": [{"value": {"messages": [{"id": "wamid.r1", "from": "15551234567", "text": {"body": "See you then"}}]}}]}]}"#,
    form: false,
    hmac: Some("x-hub-signature-256"),
};
const VONAGE_SMS: P = P {
    file: "vonage_sms",
    name: "Vonage SMS",
    kind: "text",
    secrets: &[("api_key", "k1"), ("api_secret", "s1"), ("sender", "Acme"), ("inbound_token", "h00k")],
    answer: r#"{"message_uuid": "v-1"}"#,
    id: "v-1",
    report: r#"{"message_uuid": "v-1", "status": "delivered", "usage": {"price": "0.0062", "currency": "EUR"}}"#,
    reply: r#"{"message_uuid": "v-r1", "from": "15551234567", "text": "See you then"}"#,
    form: false,
    hmac: None,
};
const PLIVO_SMS: P = P {
    file: "plivo_sms",
    name: "Plivo SMS",
    kind: "text",
    secrets: &[("auth_id", "MA1"), ("auth_token", "t0k"), ("sender", "15550000000"), ("inbound_token", "h00k")],
    answer: r#"{"message_uuid": ["p-1"], "api_id": "x"}"#,
    id: "p-1",
    report: "MessageUUID=p-1&Status=delivered&TotalAmount=0.0050",
    reply: "MessageUUID=p-r1&From=15551234567&Text=See+you+then",
    form: true,
    hmac: None,
};
const TELNYX_SMS: P = P {
    file: "telnyx_sms",
    name: "Telnyx SMS",
    kind: "text",
    secrets: &[("api_key", "KEY1"), ("sender", "+15550000000"), ("inbound_token", "h00k")],
    answer: r#"{"data": {"id": "t-1", "cost": {"amount": "0.0040", "currency": "USD"}}}"#,
    id: "t-1",
    report: r#"{"data": {"payload": {"id": "t-1", "to": [{"status": "delivered"}]}}}"#,
    reply: r#"{"data": {"payload": {"id": "t-r1", "from": {"phone_number": "+15551234567"}, "text": "See you then"}}}"#,
    form: false,
    hmac: None,
};

/// A provider stand-in: every request answered with `answer`, each kept.
async fn stand_in(answer: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/send", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let kept = kept.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = s.read(&mut buf).await.unwrap_or(0);
                kept.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                let res = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len());
                let _ = s.write_all(res.as_bytes()).await;
            });
        }
    });
    (url, seen)
}

fn description(file: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(format!("{}/docs/channels/{file}.json", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap()
}

struct Setup {
    k: Arc<Kernel>,
    admin: Ctx,
    channel: Uuid,
    seen: Arc<Mutex<Vec<String>>>,
}

/// A workspace that took provider `p` up, pointed it at its stand-in, gave its secrets and turned it on.
async fn setup(p: &P, slug: &str) -> Setup {
    let kit = kit().await;
    // A workspace's slug is lowercase letters, digits and hyphens.
    let ws = kit.workspace(&slug.replace('_', "-"), &["comms"], Value::Null).await;
    let k = kit.k.clone();
    let template = json!({"key": "chtest.ping", "label": "Ping", "category": "operational", "values": ["word"],
                          "languages": {"en": {"text": {"text": "Ping {{ values.word }}"}, "chat": {"text": "Ping {{ values.word }}"}}}});
    k.save_message_template(&ws.admin, &serde_json::from_value(template).unwrap()).await.expect("a template");
    let channel = k.take_message_channel(&ws.admin, "comms", p.name).await.expect("offered and taken up, switched off");
    let (url, seen) = stand_in(p.answer).await;
    let mut desc = description(p.file)["description"].clone();
    desc["url"] = json!(url);
    let secrets: BTreeMap<String, String> = p.secrets.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let input: ChannelInput =
        serde_json::from_value(json!({"kind": p.kind, "name": p.name, "description": desc, "secrets": secrets, "enabled": true})).unwrap();
    k.save_message_channel(&ws.admin, Some(channel), &input).await.expect("its secrets given and turned on");
    Setup { k, admin: ws.admin, channel, seen }
}

async fn send(s: &Setup, kind: &str) {
    let m = Message {
        template: "chtest.ping".into(),
        to: vec![Recipient { phone: Some(PHONE.into()), ..Default::default() }],
        channels: vec![kind.into()],
        values: obj(json!({"word": "hi"})),
        ..Default::default()
    };
    let mut tx = s.k.db.tenant_tx(s.admin.tenant).await.unwrap();
    messages::send(&s.k, &mut tx, &s.admin, &m).await.expect("sent");
    tx.commit().await.unwrap();
    run_jobs(&s.k).await;
}

/// A callback from the provider, proven as it proves itself (or not, `proven: false`).
async fn callback(s: &Setup, p: &P, body: &str, proven: bool) -> Result<Value> {
    let mut headers = BTreeMap::new();
    let mut query = BTreeMap::new();
    headers.insert("content-type".to_string(), if p.form { "application/x-www-form-urlencoded" } else { "application/json" }.to_string());
    match (p.hmac, proven) {
        (Some(h), true) => {
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
            mac.update(body.as_bytes());
            headers.insert(h.to_string(), format!("sha256={}", hex::encode(mac.finalize().into_bytes())));
        }
        (None, true) => {
            query.insert("token".to_string(), "h00k".to_string());
        }
        (Some(h), false) => {
            headers.insert(h.to_string(), "sha256=00".to_string());
        }
        (None, false) => {
            query.insert("token".to_string(), "wrong".to_string());
        }
    }
    s.k.message_inbound(s.channel, &headers, &query, body.as_bytes()).await
}

async fn log(s: &Setup) -> String {
    serde_json::to_string(&s.k.message_log(&s.admin, None, Some(PHONE), 20).await.unwrap()).unwrap()
}

async fn sends_and_reads_its_id(p: P, slug: &str) {
    let s = setup(&p, slug).await;
    send(&s, p.kind).await;
    assert_eq!(s.seen.lock().unwrap().len(), 1, "{}: one request", p.name);
    assert!(log(&s).await.contains(p.id), "{}: the provider's id is kept", p.name);
}

async fn report_moves_the_send(p: P, slug: &str) {
    let s = setup(&p, slug).await;
    send(&s, p.kind).await;
    callback(&s, &p, p.report, true).await.unwrap_or_else(|e| panic!("{}: {e}", p.name));
    assert!(log(&s).await.contains("delivered"), "{}: the send is delivered", p.name);
}

async fn reply_is_filed(p: P, slug: &str) {
    let s = setup(&p, slug).await;
    send(&s, p.kind).await;
    callback(&s, &p, p.reply, true).await.unwrap_or_else(|e| panic!("{}: {e}", p.name));
    assert!(log(&s).await.contains("See you then"), "{}: the reply is kept, from the number sent to", p.name);
}

async fn refuses_an_unsigned_call(p: P, slug: &str) {
    let s = setup(&p, slug).await;
    send(&s, p.kind).await;
    assert!(callback(&s, &p, p.report, false).await.is_err(), "{}: refused", p.name);
    assert!(!log(&s).await.contains("delivered"), "{}: and nothing moved", p.name);
}

macro_rules! provider {
    ($p:ident, $sends:ident, $report:ident, $reply:ident, $unsigned:ident) => {
        #[test]
        fn $sends() {
            run(sends_and_reads_its_id($p, stringify!($sends)));
        }
        #[test]
        fn $report() {
            run(report_moves_the_send($p, stringify!($report)));
        }
        #[test]
        fn $reply() {
            run(reply_is_filed($p, stringify!($reply)));
        }
        #[test]
        fn $unsigned() {
            run(refuses_an_unsigned_call($p, stringify!($unsigned)));
        }
    };
}

provider!(TWILIO_SMS, twilio_sms_sends_and_reads_its_id, twilio_sms_report_moves_the_send, twilio_sms_reply_is_filed, twilio_sms_refuses_an_unsigned_call);
provider!(
    TWILIO_WHATSAPP,
    twilio_whatsapp_sends_and_reads_its_id,
    twilio_whatsapp_report_moves_the_send,
    twilio_whatsapp_reply_is_filed,
    twilio_whatsapp_refuses_an_unsigned_call
);
provider!(
    META_WHATSAPP,
    meta_whatsapp_sends_and_reads_its_id,
    meta_whatsapp_report_moves_the_send,
    meta_whatsapp_reply_is_filed,
    meta_whatsapp_refuses_an_unsigned_call
);
provider!(VONAGE_SMS, vonage_sms_sends_and_reads_its_id, vonage_sms_report_moves_the_send, vonage_sms_reply_is_filed, vonage_sms_refuses_an_unsigned_call);
provider!(PLIVO_SMS, plivo_sms_sends_and_reads_its_id, plivo_sms_report_moves_the_send, plivo_sms_reply_is_filed, plivo_sms_refuses_an_unsigned_call);
provider!(TELNYX_SMS, telnyx_sms_sends_and_reads_its_id, telnyx_sms_report_moves_the_send, telnyx_sms_reply_is_filed, telnyx_sms_refuses_an_unsigned_call);

#[test]
fn the_package_matches_the_files() {
    let package = ferrum_app_comms::packages().unwrap().into_iter().find(|p| p.name() == "comms").unwrap();
    let mut files: Vec<Value> = std::fs::read_dir(format!("{}/docs/channels", env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
        .collect();
    files.sort_by_key(|v: &Value| v["name"].as_str().unwrap_or_default().to_string());
    let mut offered = package.manifest.message_channels.clone();
    offered.sort_by_key(|v| v["name"].as_str().unwrap_or_default().to_string());
    assert_eq!(offered, files, "run scripts/ship_channels.py");
    for c in &offered {
        let inbound = &c["description"]["inbound"];
        assert!(inbound["reply_id_at"].is_string(), "{}: the platform refuses a channel whose replies have no id", c["name"]);
        assert!(!c.to_string().contains("\"secrets\""), "{}: no secret ships", c["name"]);
    }
}
