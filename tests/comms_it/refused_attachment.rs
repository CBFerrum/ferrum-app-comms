//! A received message with an attachment the malware scan refuses is kept, without it, and says so (S7-X3); an unreadable
//! message is still skipped and any other storage failure still fails the message. The scanner is a stand-in for ClamAV
//! that finds the EICAR test file, as the platform's own scan suite has it.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const EICAR: &str = "X5O!P%@AP[4\\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*";

/// A clamd that answers INSTREAM: FOUND when the stream holds the EICAR string, else OK.
async fn clamd() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                    // A zero-length chunk ends the stream.
                    if seen.len() >= 4 && seen.ends_with(&[0, 0, 0, 0]) {
                        break;
                    }
                    if seen.starts_with(b"zPING") {
                        let _ = conn.write_all(b"PONG\0").await;
                        return;
                    }
                }
                let found = seen.windows(EICAR.len()).any(|w| w == EICAR.as_bytes());
                let _ = conn.write_all(if found { b"stream: Win.Test.EICAR_HDB-1 FOUND\0" as &[u8] } else { b"stream: OK\0" }).await;
            });
        }
    });
    addr
}

fn message(id: &str, parts: &[(&str, &str)]) -> String {
    let mut m = format!(
        "From: Pat <pat@customer.test>\r\nTo: scan@acme.test\r\nSubject: Files {id}\r\nMessage-ID: <{id}@customer.test>\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nPlease see the files.\r\n"
    );
    for (name, body) in parts {
        m.push_str(&format!("--b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{name}\"\r\n\r\n{body}\r\n"));
    }
    m.push_str("--b--\r\n");
    m
}

pub(super) async fn refused_attachments(t: &T, users: &HashMap<String, Ctx>) {
    let (k, mgr) = (&t.k, &users["mgr"]);
    let account =
        k.insert(mgr, "EmailAccount", obj(json!({"account_name": "Scan", "email_address": "scan@acme.test", "enable_outgoing": false}))).await.unwrap();
    let token = k.run_action(mgr, "EmailAccount", uid(&Value::Object(account)), "rotate_inbound_token", json!({})).await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let post = |raw: String| t.raw(t.request(None, "POST", &format!("/inbound/{token}"), &[], raw.into_bytes(), "message/rfc822"));
    let comm = |id: &'static str| async move {
        let mut tx = k.db.tenant_tx(t.tenant).await.unwrap();
        let row: Option<(Value, Option<i64>, String, String)> = sqlx::query_as(
            "select coalesce(attachments, '[]'::jsonb), attachments_refused::bigint, content, text_content from e_communication where tenant_id = $1 and message_id = $2",
        )
        .bind(t.tenant)
        .bind(format!("{id}@customer.test"))
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        row
    };
    let before = (*k.live()).clone();
    k.set_live(KernelSettings { clamd: Some(clamd().await), ..before.clone() });

    // a_message_with_an_infected_attachment_is_stored_without_it_and_says_so
    let r = post(message("scan-1", &[("report.pdf", "a clean report"), ("invoice.exe", EICAR)])).await.expect("the message is taken");
    assert!(r.status < 300, "{}", String::from_utf8_lossy(&r.body));
    let (files, refused, html, text) = comm("scan-1").await.expect("guard: without the catch the message is lost");
    assert_eq!(files.as_array().map(Vec::len), Some(1), "the clean file is kept, the infected one is not: {files}");
    assert_eq!(refused, Some(1));
    assert!(text.contains("An attachment of this message was not kept: invoice.exe (it did not pass the virus scan)."), "{text}");
    assert!(html.contains("invoice.exe"), "{html}");

    // an_unreadable_message_is_still_skipped
    let r = post("this is not a message at all".to_string()).await;
    assert!(r.as_ref().map(|r| r.status >= 400).unwrap_or(true), "{:?}", r.map(|r| r.status));

    // a_storage_error_still_fails_the_message: the scanner cannot be reached, which is not a refusal of the file
    k.set_live(KernelSettings { clamd: Some("127.0.0.1:1".into()), ..before.clone() });
    let r = post(message("scan-2", &[("notes.txt", "plain words")])).await;
    assert!(r.as_ref().map(|r| r.status >= 400).unwrap_or(true), "the message fails as before");
    assert!(comm("scan-2").await.is_none(), "and is not stored");
    k.set_live(before);
}
