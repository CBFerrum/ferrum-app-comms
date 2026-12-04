//! Recordings and voicemail of phone calls, their retention and erasure, and dialling in to meetings (design
//! gapclose/design/S14-S15-S16.md C2.5 "Recording", "Dial-in", C2.6, C2.7).
//!
//! A call is recorded by LiveKit Egress, which writes only through an object store's own API and keys (S3 and the
//! like): the platform's store offers no address Egress can write to, so Egress writes into a scratch bucket of the
//! meeting engine's (operator settings `comms.meet_egress_bucket`, `…_endpoint`, `…_region`; its key and secret only in
//! the vault, `meet.egress_s3_key` and `meet.egress_s3_secret`). As soon as a recording is complete a job moves it into
//! the platform's files (`Kernel::keep_file_from`: scanned, counted, attached to the call, so erased and held as the
//! call's files are) and deletes it from the scratch bucket; `rusty-s3` signs that one GET and that DELETE. Comms keeps
//! each recording (`comms_recording`, kind `call` or `voicemail`) and when it goes (`delete_after`, the line's
//! `keep_recordings_days` after it ended): it is heard as the call's file, by those who may read the call; upkeep
//! deletes it when its time is over, and an erasure of the other party's number deletes it at once (a job after the
//! commit). How the other party was told is kept on the call (`consent`): the notice played, or who said they told them.

use crate::meet::{self, Server};
use crate::phone::{NO_LINE, finish};
use crate::util::{self, s};
use crate::{keys, sip};
use async_trait::async_trait;
use chrono::Utc;
use ferrum_kernel::jobs::{Job, JobHandler, NewJob};
use ferrum_kernel::vault::Zeroizing;
use ferrum_kernel::{Ctx, Doc, Error, HookCtx, Kernel, Result, SiteRequest, SiteResponse, Tx};
use rusty_s3::S3Action;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const RECORD: &str = "comms.call.record";
pub(crate) const STOP: &str = "comms.call.stop";
pub(crate) const DUE: &str = "comms.call.recordings_due";
pub(crate) const KEEP: &str = "comms.call.keep_recording";
/// What a recording refused for want of Egress or a bucket says.
const NO_RECORDINGS: &str = "call recordings are not set up on this server";
/// How long a signed request to the scratch bucket, and a link the meeting server fetches a greeting by, lasts.
const LINK: Duration = Duration::from_secs(300);
/// The longest voicemail.
const VOICEMAIL_SECONDS: i64 = 300;
/// How long after a meeting was due to end its PIN keeps working.
const DIALIN_GRACE_HOURS: i64 = 2;

/// The meeting engine's scratch bucket's key and secret: the operator's, in the vault only.
const S3_KEY: keys::Operator = keys::Operator { name: "meet.egress_s3_key" };
const S3_SECRET: keys::Operator = keys::Operator { name: "meet.egress_s3_secret" };

fn setting(name: &str) -> Option<String> {
    ferrum_kernel::env::var(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Whether calls may be recorded here: Egress beside LiveKit, and its scratch bucket named.
pub(crate) fn recordings_on() -> bool {
    meet::recordings_on() && setting("FERRUM_MEET_EGRESS_BUCKET").is_some() && setting("FERRUM_MEET_EGRESS_ENDPOINT").is_some()
}

/// Whether the meeting server plays files into calls (greetings, notices): LiveKit Ingress.
pub(crate) fn ingress_on() -> bool {
    setting("FERRUM_MEET_INGRESS").is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Voicemail needs a recording and a greeting played: without Ingress a Voicemail line behaves as Hang Up.
pub(crate) fn voicemail_on() -> bool {
    recordings_on() && ingress_on()
}

/// The stored file an `attach` field names (`/files/{id}`).
fn file_id(v: Option<&str>) -> Option<Uuid> {
    v?.rsplit('/').find_map(|p| p.parse().ok())
}

/// The meeting engine's scratch bucket, with its credentials.
struct Store {
    bucket: rusty_s3::Bucket,
    creds: rusty_s3::Credentials,
    key: Zeroizing<String>,
    secret: Zeroizing<String>,
    name: String,
    endpoint: String,
    region: String,
}

impl Store {
    async fn open(k: &Kernel) -> Result<Store> {
        let off = || Error::Unavailable(NO_RECORDINGS.into());
        let name = setting("FERRUM_MEET_EGRESS_BUCKET").ok_or_else(off)?;
        let endpoint = setting("FERRUM_MEET_EGRESS_ENDPOINT").ok_or_else(off)?;
        let region = setting("FERRUM_MEET_EGRESS_REGION").unwrap_or_else(|| "us-east-1".into());
        let key = S3_KEY.reveal(k).await?.ok_or_else(off)?;
        let secret = S3_SECRET.reveal(k).await?.ok_or_else(off)?;
        let url = endpoint.parse().map_err(|_| Error::invalid("comms.meet_egress_endpoint is an https:// address"))?;
        let bucket = rusty_s3::Bucket::new(url, rusty_s3::UrlStyle::Path, name.clone(), region.clone()).map_err(|e| Error::invalid(e.to_string()))?;
        let creds = rusty_s3::Credentials::new(key.to_string(), secret.to_string());
        Ok(Store { bucket, creds, key, secret, name, endpoint, region })
    }

    /// Where Egress writes, as LiveKit's S3Upload says it.
    fn upload(&self) -> Value {
        json!({"access_key": *self.key, "secret": *self.secret, "region": self.region, "endpoint": self.endpoint, "bucket": self.name, "force_path_style": true})
    }

    /// Deletes `object` (one already gone is gone).
    async fn delete(&self, k: &Kernel, object: &str) -> Result<()> {
        let url = self.bucket.delete_object(Some(&self.creds), object).sign(LINK);
        let (client, url) = k.vetted_client(url.as_str(), true, Duration::from_secs(60), "Ferrum Comms").await?;
        let res = client.delete(url).send().await.map_err(|e| Error::Unavailable(format!("the meeting engine's bucket: {e}")))?;
        if !res.status().is_success() && res.status().as_u16() != 404 {
            return Err(Error::Unavailable(format!("the meeting engine's bucket answered {}", res.status())));
        }
        Ok(())
    }

    /// Reads `object` into the file at `path`, a piece at a time.
    async fn fetch_to(&self, k: &Kernel, object: &str, path: &std::path::Path) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let url = self.bucket.get_object(Some(&self.creds), object).sign(LINK);
        let (client, url) = k.vetted_client(url.as_str(), true, Duration::from_secs(600), "Ferrum Comms").await?;
        let unavailable = |e: String| Error::Unavailable(format!("the meeting engine's bucket: {e}"));
        let mut res = client.get(url).send().await.map_err(|e| unavailable(e.to_string()))?;
        if !res.status().is_success() {
            return Err(unavailable(format!("it answered {}", res.status())));
        }
        let mut out = tokio::fs::File::create(path).await.map_err(Error::internal)?;
        while let Some(piece) = res.chunk().await.map_err(|e| unavailable(e.to_string()))? {
            out.write_all(&piece).await.map_err(Error::internal)?;
        }
        out.flush().await.map_err(Error::internal)?;
        Ok(())
    }
}

// ───────────────────────────── lines and calls ─────────────────────────────

/// A line saved by a person: Every Call needs the notice played, so Ingress.
pub(crate) async fn check_line(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    if !hc.ctx.is_system && s(doc, "record_calls") == Some("Every Call") && !ingress_on() {
        return Err(Error::field("record_calls", "Every Call needs Ingress on the meeting server to play the notice"));
    }
    Ok(())
}

/// A call was answered: on an Every Call line, recording starts after the notice.
pub(crate) async fn on_answer(_k: &Kernel, tx: &mut Tx, tenant: Uuid, call: Uuid, line: Uuid) -> Result<()> {
    let row: Option<(Option<String>, Option<String>, String)> = sqlx::query_as(
        "select l.record_calls, l.recording_notice, c.room from e_phone_line l join e_phone_call c on c.tenant_id = l.tenant_id and c.id = $3 \
         where l.tenant_id = $1 and l.id = $2",
    )
    .bind(tenant)
    .bind(line)
    .bind(call)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((Some(mode), notice, room)) = row else { return Ok(()) };
    if mode != "Every Call" || !recordings_on() {
        return Ok(());
    }
    start(tx, tenant, None, call, &room, "call", file_id(notice.as_deref()).filter(|_| ingress_on()), "the recording notice played").await
}

/// `record` and `stop_recording`, for who answered or placed the call.
pub(crate) async fn action(hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Value> {
    let ctx = hc.ctx;
    let call = util::doc_id(doc)?;
    if !s(doc, "user").is_some_and(|u| u.eq_ignore_ascii_case(&ctx.email)) {
        return Err(Error::Forbidden("only who answered or placed the call records it".into()));
    }
    if name == "stop_recording" {
        let rec: Option<Uuid> = sqlx::query_scalar(
            "select id from comms_recording where tenant_id = $1 and call_id = $2 and kind = 'call' and ended_at is null order by started_at desc limit 1",
        )
        .bind(ctx.tenant)
        .bind(call)
        .fetch_optional(&mut **hc.tx)
        .await?;
        let Some(rec) = rec else { return Ok(json!({"queued": false})) };
        let mut job = NewJob::new(STOP, json!({"recording": rec}));
        job.dedupe_key = Some(format!("stop:{call}"));
        ferrum_kernel::jobs::enqueue(hc.tx, ctx.tenant, Some(ctx.user), job).await?;
        return Ok(json!({"queued": true}));
    }
    if s(doc, "state") != Some("Answered") {
        return Err(Error::invalid("the call is not in progress"));
    }
    let line: Uuid = s(doc, "line").and_then(|l| l.parse().ok()).ok_or_else(|| Error::NotFound("PhoneCall".into()))?;
    let (mode, notice): (Option<String>, Option<String>) =
        sqlx::query_as("select record_calls, recording_notice from e_phone_line where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(line)
            .fetch_one(&mut **hc.tx)
            .await?;
    if mode.as_deref().unwrap_or("Never") == "Never" {
        return Err(Error::invalid("this line does not record calls"));
    }
    if !recordings_on() {
        return Err(Error::Unavailable(NO_RECORDINGS.into()));
    }
    // The other party is told: by the notice when the meeting server can play it, else by the person, who says so.
    let notice = file_id(notice.as_deref()).filter(|_| ingress_on());
    let told = params.get("told").and_then(Value::as_bool).unwrap_or(false);
    if notice.is_none() && !told {
        return Err(Error::field("told", "say that you told the other party the call is recorded"));
    }
    let consent = if notice.is_some() { "the recording notice played".to_string() } else { format!("{} said they told them", ctx.email.to_lowercase()) };
    start(hc.tx, ctx.tenant, Some(ctx.user), call, s(doc, "room").unwrap_or_default(), "call", notice, &consent).await?;
    Ok(json!({"queued": true}))
}

/// Writes a recording of `call` (one at a time in its room) and queues the job that starts it after the commit.
#[allow(clippy::too_many_arguments)]
async fn start(tx: &mut Tx, tenant: Uuid, user: Option<Uuid>, call: Uuid, room: &str, kind: &str, notice: Option<Uuid>, consent: &str) -> Result<()> {
    let rec = Uuid::new_v4();
    let object = format!("calls/{}/{}/{}.ogg", tenant.simple(), call.simple(), rec.simple());
    sqlx::query(
        "insert into comms_recording (tenant_id, id, room, started_by, status, kind, call_id, object_key) values ($1, $2, $3, $4, 'EGRESS_STARTING', $5, $6, $7)",
    )
    .bind(tenant)
    .bind(rec)
    .bind(room)
    .bind(user)
    .bind(kind)
    .bind(call)
    .bind(&object)
    .execute(&mut **tx)
    .await
    .map_err(|e| match Error::from(e) {
        Error::Conflict(_) => Error::Conflict("this call is being recorded already".into()),
        other => other,
    })?;
    sqlx::query("update e_phone_call set recording = 'Recording', consent = $3, version = version + 1, updated_at = now() where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(call)
        .bind(util::cut(consent, 140))
        .execute(&mut **tx)
        .await?;
    let mut job = NewJob::new(RECORD, json!({"recording": rec, "notice": notice}));
    job.dedupe_key = Some(format!("record:{call}"));
    ferrum_kernel::jobs::enqueue(tx, tenant, user, job).await?;
    Ok(())
}

/// Nobody answered a Voicemail line: the caller hears the greeting and is recorded, five minutes at most. The call is
/// Voicemail from here (other apps hear it once, `comms.call_finished`).
pub(crate) async fn to_voicemail(k: &Kernel, tx: &mut Tx, tenant: Uuid, call: Uuid, line: Uuid, room: &str) -> Result<()> {
    let greeting: Option<String> =
        sqlx::query_scalar("select greeting from e_phone_line where tenant_id = $1 and id = $2").bind(tenant).bind(line).fetch_one(&mut **tx).await?;
    start(tx, tenant, None, call, room, "voicemail", file_id(greeting.as_deref()), "voicemail: the caller left a message").await?;
    finish(k, tx, tenant, call, Some("Voicemail"), None).await?;
    let rec: Uuid =
        sqlx::query_scalar("select id from comms_recording where tenant_id = $1 and call_id = $2 and kind = 'voicemail' order by started_at desc limit 1")
            .bind(tenant)
            .bind(call)
            .fetch_one(&mut **tx)
            .await?;
    let mut stop = NewJob::new(STOP, json!({"recording": rec, "after": util::ts(Utc::now() + chrono::Duration::seconds(VOICEMAIL_SECONDS)), "close": true}));
    stop.dedupe_key = Some(format!("stop:{call}"));
    ferrum_kernel::jobs::enqueue(tx, tenant, None, stop).await?;
    Ok(())
}

/// LiveKit says a recording ended: kept until the line's retention is over (moved into the platform's files by a job
/// after the commit), or nothing kept when it failed.
pub(crate) async fn egress_ended(k: &Kernel, tenant: Uuid, info: &Value) -> Result<()> {
    let Some(egress) = info.get("egressId").or_else(|| info.get("egress_id")).and_then(Value::as_str) else { return Ok(()) };
    let status = info.get("status").and_then(Value::as_str).unwrap_or("EGRESS_COMPLETE");
    let kept = status == "EGRESS_COMPLETE";
    let error = info.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()).map(|e| util::cut(e, 500));
    let mut tx = k.db.tenant_tx(tenant).await?;
    let ended: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "update comms_recording r set status = $3, error = $4, ended_at = coalesce(r.ended_at, now()), \
         object_key = case when $5 then r.object_key end, \
         delete_after = case when $5 then now() + make_interval(days => coalesce((select l.keep_recordings_days from e_phone_call c join e_phone_line l \
           on l.tenant_id = c.tenant_id and l.id = c.line where c.tenant_id = r.tenant_id and c.id = r.call_id), 90)::int) end \
         where r.tenant_id = $1 and r.egress_id = $2 and r.kind in ('call', 'voicemail') and r.delete_after is null returning r.id, r.call_id",
    )
    .bind(tenant)
    .bind(egress)
    .bind(status)
    .bind(error)
    .bind(kept)
    .fetch_optional(&mut *tx)
    .await?;
    match ended {
        Some((rec, _)) if kept => {
            let mut job = NewJob::new(KEEP, json!({"recording": rec}));
            job.dedupe_key = Some(format!("keep:{rec}"));
            ferrum_kernel::jobs::enqueue(&mut tx, tenant, None, job).await?;
        }
        Some((_, Some(call))) => {
            sqlx::query("update e_phone_call set recording = 'None', version = version + 1, updated_at = now() where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(call)
                .execute(&mut *tx)
                .await?;
        }
        _ => {}
    }
    tx.commit().await?;
    Ok(())
}

/// Moves a complete recording from the meeting engine's scratch bucket into the platform's files (scanned, attached to
/// its call), then deletes it there. Once: the file is written on the row only where none is yet (a second run's copy
/// is removed), and a run after a failed delete only deletes.
pub struct Keep;

#[async_trait]
impl JobHandler for Keep {
    fn kind(&self) -> &'static str {
        KEEP
    }

    fn title(&self) -> &'static str {
        "Keep a call recording"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let rec: Uuid = job.payload["recording"].as_str().and_then(|r| r.parse().ok()).ok_or_else(|| Error::invalid("a recording's id"))?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(Option<Uuid>, Option<String>, Option<Uuid>, String, chrono::DateTime<Utc>)> = sqlx::query_as(
            "select call_id, object_key, file_id, kind, started_at from comms_recording where tenant_id = $1 and id = $2 and status <> 'DELETED' \
             and (delete_after is null or delete_after > now())",
        )
        .bind(tenant)
        .bind(rec)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((call, Some(object), file, kind, started)) = row else { return Ok(json!({"done": true})) };
        let store = Store::open(k).await?;
        if file.is_none() {
            let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
            let path = std::env::temp_dir().join(format!("ferrum-comms-{}.ogg", Uuid::now_v7().simple()));
            let name = format!("{kind}-{}.ogg", started.format("%Y-%m-%d-%H%M"));
            let kept = async {
                store.fetch_to(k, &object, &path).await?;
                k.keep_file_from(&sys, call.map(|c| ("PhoneCall", c)), &name, "audio/ogg", &path, None).await
            }
            .await;
            let _ = tokio::fs::remove_file(&path).await;
            let kept = match kept {
                Ok(v) => v,
                // The scanner refuses it: nothing is kept, and it leaves the bucket too.
                Err(Error::Refused { code, .. }) => {
                    store.delete(k, &object).await?;
                    let mut tx = k.db.tenant_tx(tenant).await?;
                    sqlx::query("update comms_recording set object_key = null, status = 'REFUSED', error = $3 where tenant_id = $1 and id = $2")
                        .bind(tenant)
                        .bind(rec)
                        .bind(code)
                        .execute(&mut *tx)
                        .await?;
                    if let Some(call) = call {
                        sqlx::query("update e_phone_call set recording = 'None', version = version + 1, updated_at = now() where tenant_id = $1 and id = $2")
                            .bind(tenant)
                            .bind(call)
                            .execute(&mut *tx)
                            .await?;
                    }
                    tx.commit().await?;
                    return Ok(json!({"refused": code}));
                }
                Err(e) => return Err(e),
            };
            let id: Uuid = kept["id"].as_str().and_then(|i| i.parse().ok()).ok_or_else(|| Error::internal("a kept file has an id"))?;
            let mut tx = k.db.tenant_tx(tenant).await?;
            let first = sqlx::query("update comms_recording set file_id = $3 where tenant_id = $1 and id = $2 and file_id is null")
                .bind(tenant)
                .bind(rec)
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1;
            if first && let Some(call) = call {
                sqlx::query("update e_phone_call set recording = 'Kept', version = version + 1, updated_at = now() where tenant_id = $1 and id = $2")
                    .bind(tenant)
                    .bind(call)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            if !first {
                k.remove_file(&sys, id).await?;
            }
        }
        store.delete(k, &object).await?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        sqlx::query("update comms_recording set object_key = null where tenant_id = $1 and id = $2").bind(tenant).bind(rec).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(json!({"kept": true}))
    }
}

/// `GET /phone/calls/{id}/recording`: the call's latest kept recording, a file of the platform's, for whoever may read
/// the call (the file is attached to it, so the platform asks the same).
pub(crate) async fn playback(k: &Kernel, ctx: &Ctx, call: Uuid) -> Result<SiteResponse> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    k.get_tx(ctx, &mut tx, "PhoneCall", call, false).await.map_err(|_| Error::NotFound("PhoneCall".into()))?;
    let file: Option<Uuid> = sqlx::query_scalar(
        "select file_id from comms_recording where tenant_id = $1 and call_id = $2 and file_id is not null order by started_at desc limit 1",
    )
    .bind(ctx.tenant)
    .bind(call)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let file = file.ok_or_else(|| Error::NotFound("recording".into()))?;
    let f = k.file_info(ctx, file).await?;
    let r = crate::site::attachment(&f.name, &f.content_type, Vec::new());
    let mut headers = r.headers;
    headers.push(("cache-control".into(), "no-store".into()));
    Ok(SiteResponse::file(200, &r.content_type, headers, file))
}

// ───────────────────────────── jobs ─────────────────────────────

/// Plays the notice or greeting (Ingress, from a five-minute link to the file) and starts the recording (Egress, audio
/// only, into the bucket); a refusal leaves no recording, the server not reached is tried again.
pub struct Record;

#[async_trait]
impl JobHandler for Record {
    fn kind(&self) -> &'static str {
        RECORD
    }

    fn title(&self) -> &'static str {
        "Call recording"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        let rec: Uuid = job.payload["recording"].as_str().and_then(|r| r.parse().ok()).ok_or_else(|| Error::invalid("a recording's id"))?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(String, Option<String>, Option<String>, bool)> =
            sqlx::query_as("select room, object_key, egress_id, ended_at is not null from comms_recording where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(rec)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let Some((room, Some(object), None, false)) = row else { return Ok(json!({"done": true})) };
        let server = meet::server(k).await.map_err(|_| Error::Unavailable(NO_LINE.into()))?;
        let store = Store::open(k).await?;
        if let Some(file) = job.payload["notice"].as_str().and_then(|f| f.parse().ok()) {
            play(k, &server, tenant, &room, file).await?;
        }
        let body = json!({"room_name": room, "audio_only": true, "file_outputs": [{"file_type": "OGG", "filepath": object, "s3": store.upload()}]});
        let started = sip::call(k, &server, "Egress", "StartRoomCompositeEgress", body, json!({"video": {"roomRecord": true}})).await;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let answer = match started {
            Ok(info) => {
                let egress = info.get("egress_id").or_else(|| info.get("egressId")).and_then(Value::as_str).unwrap_or_default();
                sqlx::query("update comms_recording set egress_id = $3, status = 'EGRESS_ACTIVE' where tenant_id = $1 and id = $2")
                    .bind(tenant)
                    .bind(rec)
                    .bind(egress)
                    .execute(&mut *tx)
                    .await?;
                json!({"egress": egress})
            }
            Err(Error::Invalid(why)) => {
                sqlx::query(
                    "update comms_recording set status = 'EGRESS_FAILED', error = $3, ended_at = now(), object_key = null where tenant_id = $1 and id = $2",
                )
                .bind(tenant)
                .bind(rec)
                .bind(util::cut(&why, 500))
                .execute(&mut *tx)
                .await?;
                sqlx::query("update e_phone_call c set recording = 'None' from comms_recording r where r.tenant_id = $1 and r.id = $2 and c.tenant_id = r.tenant_id and c.id = r.call_id")
                    .bind(tenant)
                    .bind(rec)
                    .execute(&mut *tx)
                    .await?;
                json!({"refused": why})
            }
            Err(e) => return Err(e),
        };
        tx.commit().await?;
        Ok(answer)
    }
}

/// A file played into a call's room by Ingress, which fetches it by a five-minute link of Comms' own.
async fn play(k: &Kernel, server: &Server, tenant: Uuid, room: &str, file: Uuid) -> Result<()> {
    let exp = Utc::now().timestamp() + LINK.as_secs() as i64;
    let key = util::signing_key(k, tenant).await?;
    let token = format!("{}.{exp}.{}", file.simple(), util::sign(&key, &media_claim(file, exp)));
    let mut tx = k.db.tenant_tx(tenant).await?;
    let (_, url) = util::public_url(k, &mut tx, tenant, &format!("/phone/media/{token}"), util::For::Services).await?;
    tx.commit().await?;
    let url = url.ok_or_else(|| Error::Unavailable("the meeting server has no address to fetch the greeting from: set the public address".into()))?;
    let body = json!({"input_type": "URL_INPUT", "name": "ferrum-notice", "url": url, "room_name": room,
                      "participant_identity": format!("ferrum-notice-{}", hex::encode(rand::random::<[u8; 4]>())), "participant_name": "Notice"});
    sip::call(k, server, "Ingress", "CreateIngress", body, json!({"video": {"ingressAdmin": true}})).await?;
    Ok(())
}

fn media_claim(file: Uuid, exp: i64) -> String {
    format!("phone-media|{file}|{exp}")
}

/// `GET /api/site/{tenant}/comms/phone/media/{token}`: a greeting or notice, for the meeting server, while its link lasts.
pub(crate) async fn media(k: &Kernel, req: &SiteRequest, token: &str) -> Result<SiteResponse> {
    let gone = || Error::NotFound("file".into());
    let parts: Vec<&str> = token.splitn(3, '.').collect();
    let [file, exp, signature] = parts[..] else { return Err(gone()) };
    let (file, exp): (Uuid, i64) = (file.parse().map_err(|_| gone())?, exp.parse().map_err(|_| gone())?);
    if exp < Utc::now().timestamp() || !util::verify(&util::signing_key(k, req.tenant).await?, &media_claim(file, exp), signature) {
        return Err(gone());
    }
    let sys = Ctx::system(req.tenant, k.registry.schema(req.tenant).await?);
    let f = k.file_info(&sys, file).await?;
    let r = crate::site::attachment(&f.name, &f.content_type, Vec::new());
    Ok(SiteResponse::file(r.status, &r.content_type, r.headers, file))
}

/// Stops a recording (a person's Stop, or a voicemail's five minutes), and closes the call when it was a voicemail.
pub struct Stop;

#[async_trait]
impl JobHandler for Stop {
    fn kind(&self) -> &'static str {
        STOP
    }

    fn title(&self) -> &'static str {
        "Stop a call recording"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        let tenant = job.tenant_id;
        if let Some(after) = job.payload["after"].as_str().and_then(util::parse_ts) {
            let left = (after - Utc::now()).num_seconds();
            if left > 0 {
                return Err(Error::Wait("the voicemail is being left".into(), left as u64));
            }
        }
        let rec: Uuid = job.payload["recording"].as_str().and_then(|r| r.parse().ok()).ok_or_else(|| Error::invalid("a recording's id"))?;
        let mut tx = k.db.tenant_tx(tenant).await?;
        let row: Option<(String, Option<String>, bool, Option<String>)> =
            sqlx::query_as("select room, egress_id, ended_at is not null, error from comms_recording where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(rec)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let Some((room, egress, ended, error)) = row else { return Ok(json!({"gone": true})) };
        let server = meet::server(k).await.map_err(|_| Error::Unavailable(NO_LINE.into()))?;
        match (egress, ended || error.is_some()) {
            (_, true) => {}
            (None, false) => return Err(Error::Retryable("the recording has not started yet".into())),
            (Some(egress), false) => {
                match sip::call(k, &server, "Egress", "StopEgress", json!({"egress_id": egress}), json!({"video": {"roomRecord": true}})).await {
                    Ok(_) | Err(Error::Invalid(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if job.payload["close"] == json!(true) {
            match sip::call(k, &server, "RoomService", "DeleteRoom", json!({"room": room}), sip::room_admin(&room)).await {
                Ok(_) | Err(Error::Invalid(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let mut tx = k.db.tenant_tx(tenant).await?;
        sqlx::query("update comms_recording set stopped_by = coalesce(stopped_by, $3) where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(rec)
            .bind(job.created_by)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(json!({"stopped": true}))
    }
}

/// Deletes the recordings whose time is over (or whose other party was erased) at once, after the commit that said so.
pub struct Due;

#[async_trait]
impl JobHandler for Due {
    fn kind(&self) -> &'static str {
        DUE
    }

    fn title(&self) -> &'static str {
        "Delete call recordings"
    }

    async fn run(&self, k: &Kernel, job: &Job) -> Result<Value> {
        Ok(json!({"deleted": delete_due(k, job.tenant_id).await?}))
    }
}

/// Recordings past `delete_after`: each one's platform file removed, and its copy in the scratch bucket deleted when one
/// is left there (a missing one is gone already); then the row forgets them and the call says Deleted.
async fn delete_due(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let due: Vec<(Uuid, Option<String>, Option<Uuid>)> = sqlx::query_as(
        "select id, object_key, file_id from comms_recording where tenant_id = $1 and (object_key is not null or file_id is not null) \
         and delete_after <= now() order by delete_after limit 100",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    if due.is_empty() {
        return Ok(0);
    }
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut store = None;
    let mut n = 0;
    for (rec, object, file) in due {
        if let Some(file) = file {
            match k.remove_file(&sys, file).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if let Some(object) = object {
            if store.is_none() {
                store = Some(Store::open(k).await?);
            }
            store.as_ref().expect("opened").delete(k, &object).await?;
        }
        let mut tx = k.db.tenant_tx(tenant).await?;
        let call: Option<Option<Uuid>> = sqlx::query_scalar(
            "update comms_recording set object_key = null, file_id = null, status = 'DELETED' where tenant_id = $1 and id = $2 returning call_id",
        )
        .bind(tenant)
        .bind(rec)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Some(call)) = call {
            sqlx::query("update e_phone_call set recording = 'Deleted', version = version + 1, updated_at = now() where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(call)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        n += 1;
    }
    Ok(n)
}

/// The recordings of a call whose other party was erased (the erasure blanks the call's number first, in the same
/// transaction): due now, and deleted by a job right after the commit. The trait is not given the number, so the report
/// lists none: the calls themselves are in it, by their number.
pub struct CallRecordings;

#[async_trait]
impl ferrum_kernel::privacy::PersonalHeld for CallRecordings {
    fn app(&self) -> &'static str {
        "comms"
    }

    async fn report(&self, _tx: &mut Tx, _tenant: Uuid, _account: Option<Uuid>, _emails: &[String]) -> Result<Vec<Value>> {
        Ok(vec![])
    }

    async fn erase(&self, tx: &mut Tx, tenant: Uuid, _account: Option<Uuid>, _emails: &[String], _reason: &str) -> Result<u64> {
        let n = sqlx::query(
            "update comms_recording r set delete_after = now() from e_phone_call c where r.tenant_id = $1 and c.tenant_id = r.tenant_id and c.id = r.call_id \
             and c.other_number is null and (r.object_key is not null or r.file_id is not null) and (r.delete_after is null or r.delete_after > now())",
        )
        .bind(tenant)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if n > 0 {
            let mut job = NewJob::new(DUE, json!({}));
            job.dedupe_key = Some(DUE.into());
            ferrum_kernel::jobs::enqueue(tx, tenant, None, job).await?;
        }
        Ok(n)
    }
}

// ───────────────────────────── dial-in ─────────────────────────────

/// The number and PIN people dial in to a meeting's room with, when the workspace has a Meetings line.
pub(crate) async fn dial_in(k: &Kernel, tenant: Uuid, room: &str) -> Result<Value> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let found = dial_in_tx(&mut tx, tenant, room).await?;
    tx.commit().await?;
    Ok(found.map_or(Value::Null, |(number, pin)| json!({"number": number, "pin": pin})))
}

/// The number and PIN of `room`, once its rule is at the phone server and while it lasts.
pub(crate) async fn dial_in_tx(tx: &mut Tx, tenant: Uuid, room: &str) -> Result<Option<(String, String)>> {
    Ok(sqlx::query_as(
        "select l.line_number, d.pin from comms_dialin d join e_phone_line l on l.tenant_id = d.tenant_id and l.id = d.line_id \
         where d.tenant_id = $1 and d.room = $2 and d.rule_id is not null and d.expires_at > now()",
    )
    .bind(tenant)
    .bind(room)
    .fetch_optional(&mut **tx)
    .await?)
}

/// The dial-in room of calendar event `event`.
pub(crate) fn event_room(tenant: Uuid, event: Uuid) -> String {
    crate::meet::room_name(tenant, "event", event)
}

/// Whether a dial-in room's meeting is over: ended, cancelled or gone (a meeting another app made, or an event).
async fn over(tx: &mut Tx, tenant: Uuid, room: &str) -> Result<bool> {
    let parts: Vec<&str> = room.splitn(3, '-').collect();
    let id: Option<Uuid> = parts.get(2).and_then(|i| Uuid::parse_str(i).ok());
    Ok(match (parts.get(1), id) {
        (Some(&"room"), Some(id)) => {
            sqlx::query_scalar::<_, bool>("select ended_at is null from comms_meeting where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                != Some(true)
        }
        (Some(&"event"), Some(id)) => {
            sqlx::query_scalar::<_, bool>("select status <> 'Cancelled' from e_calendar_event where tenant_id = $1 and id = $2")
                .bind(tenant)
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                != Some(true)
        }
        _ => true,
    })
}

/// Dial-in, from upkeep (each minute): a PIN for each meeting of the next day that has none (a meeting another app made,
/// or an event with its meeting here), a Direct rule for it at the phone server, and the rule and PIN taken away two
/// hours after the meeting ends, or when it is ended or cancelled.
async fn dialin(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let line: Option<(Uuid, Option<String>)> = sqlx::query_as(
        "select l.id, t.inbound_trunk_id from e_phone_line l join e_phone_trunk t on t.tenant_id = l.tenant_id and t.id = l.trunk \
         where l.tenant_id = $1 and l.enabled and t.enabled and l.purpose = 'Meetings' order by l.line_number limit 1",
    )
    .bind(tenant)
    .fetch_optional(&mut *tx)
    .await?;
    let kept: Vec<(String, Option<String>, bool, Uuid)> =
        sqlx::query_as("select room, rule_id, expires_at < now(), line_id from comms_dialin where tenant_id = $1").bind(tenant).fetch_all(&mut *tx).await?;
    let mut gone = vec![];
    for (room, rule, expired, on) in kept {
        if expired || line.as_ref().is_none_or(|(l, _)| *l != on) || over(&mut tx, tenant, &room).await? {
            gone.push((room, rule));
        }
    }
    if let Some((line, _)) = &line {
        let t = tenant.simple().to_string();
        let soon: Vec<(String, chrono::DateTime<Utc>)> = sqlx::query_as(
            "select $2 || '-room-' || replace(m.id::text, '-', ''), m.ends_at from comms_meeting m where m.tenant_id = $1 and m.source_entity is not null \
             and m.ended_at is null and m.ends_at > now() and m.starts_at < now() + interval '1 day' \
             union all \
             select $2 || '-event-' || replace(e.id::text, '-', ''), e.ends_at from e_calendar_event e where e.tenant_id = $1 and e.status <> 'Cancelled' \
             and coalesce(e.recurrence, '') = '' and e.meeting_link like '%/meet/event/' || e.id::text || '%' and e.ends_at > now() and e.starts_at < now() + interval '1 day'",
        )
        .bind(tenant)
        .bind(&t)
        .fetch_all(&mut *tx)
        .await?;
        for (room, ends) in soon {
            // A PIN names one meeting on a line: a PIN taken on it (the unique pair) is drawn again.
            for _ in 0..5 {
                let pin = format!("{:09}", rand::random_range(0..1_000_000_000u32));
                let made = sqlx::query(
                    "insert into comms_dialin (tenant_id, room, line_id, pin, expires_at) values ($1, $2, $3, $4, $5 + make_interval(hours => $6)) on conflict do nothing",
                )
                .bind(tenant)
                .bind(&room)
                .bind(line)
                .bind(&pin)
                .bind(ends)
                .bind(DIALIN_GRACE_HOURS as i32)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                let has: bool = sqlx::query_scalar("select exists (select 1 from comms_dialin where tenant_id = $1 and room = $2)")
                    .bind(tenant)
                    .bind(&room)
                    .fetch_one(&mut *tx)
                    .await?;
                if made == 1 || has {
                    break;
                }
            }
        }
    }
    let pending: Vec<(String, String)> =
        sqlx::query_as("select room, pin from comms_dialin where tenant_id = $1 and rule_id is null").bind(tenant).fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let server = meet::server(k).await.ok();
    let mut n = 0;
    for (room, rule) in gone {
        if let (Some(rule), Some(server)) = (&rule, &server) {
            match sip::call(k, server, "SIP", "DeleteSIPDispatchRule", json!({"sip_dispatch_rule_id": rule}), sip::admin()).await {
                Ok(_) | Err(Error::Invalid(_)) => {}
                Err(e) => return Err(e),
            }
        } else if rule.is_some() {
            continue; // the rule stays at the phone server until it can be reached
        }
        let mut tx = k.db.tenant_tx(tenant).await?;
        sqlx::query("delete from comms_dialin where tenant_id = $1 and room = $2").bind(tenant).bind(&room).execute(&mut *tx).await?;
        tx.commit().await?;
        n += 1;
    }
    if let (Some(server), Some((_, Some(trunk)))) = (&server, &line) {
        for (room, pin) in pending {
            let body = json!({"name": "ferrum dial-in", "rule": {"dispatch_rule_direct": {"room_name": room, "pin": pin}}, "trunk_ids": [trunk], "hide_phone_number": true});
            let made = sip::call(k, server, "SIP", "CreateSIPDispatchRule", body, sip::admin()).await?;
            let rule = made.get("sip_dispatch_rule_id").or_else(|| made.get("sipDispatchRuleId")).and_then(Value::as_str).unwrap_or_default();
            let mut tx = k.db.tenant_tx(tenant).await?;
            sqlx::query("update comms_dialin set rule_id = $3 where tenant_id = $1 and room = $2")
                .bind(tenant)
                .bind(&room)
                .bind(rule)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            n += 1;
            // An event's guests outside the workspace get its invitation again, now carrying the number and PIN: a new
            // version of it (its sequence moves on), so the event's own hook mails each of them.
            if let Some(event) = room.split_once("-event-").and_then(|(_, id)| Uuid::parse_str(id).ok())
                && let Err(e) = announce(k, tenant, event).await
            {
                tracing::warn!(%tenant, %event, "the dial-in was not mailed to the event's guests: {e}");
            }
        }
    }
    Ok(n)
}

/// A new version of event `event`'s invitation (its PIN now works): the system moves its sequence on.
async fn announce(k: &Kernel, tenant: Uuid, event: Uuid) -> Result<()> {
    let sys = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut tx = k.db.tenant_tx(tenant).await?;
    let seq: Option<i64> = sqlx::query_scalar("select coalesce(sequence, 0)::bigint from e_calendar_event where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(event)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    let Some(seq) = seq else { return Ok(()) };
    k.update(&sys, "CalendarEvent", event, util::obj(json!({"sequence": seq + 1})), None).await?;
    Ok(())
}

/// Phone's upkeep: recordings whose time is over, and dial-in PINs and rules.
pub(crate) async fn upkeep(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let deleted = delete_due(k, tenant).await?;
    Ok(deleted + dialin(k, tenant).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attach_field_names_its_file() {
        let id = Uuid::new_v4();
        assert_eq!(file_id(Some(&format!("/files/{id}"))), Some(id));
        assert_eq!(file_id(Some("")), None);
        assert_eq!(file_id(None), None);
    }
}
