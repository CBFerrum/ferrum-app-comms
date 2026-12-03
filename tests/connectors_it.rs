//! The Google and Microsoft descriptions Comms ships (`docs/connectors/*.json`, S2-C3): each is the package's word for
//! word, the platform takes it as a connection, and it says everything Comms reads of its answers (`meta.comms`).

mod outside;

use outside::*;

const CALENDAR_KEYS: &[(&str, &[&str])] = &[
    ("calendars", &["items_at", "id", "name", "primary"]),
    ("changes", &["items_at", "next_at", "cursor_at", "reset"]),
    ("event", &["id", "ours", "removed", "subject", "start", "end", "location", "description", "free", "mine", "updated", "etag", "ical_uid"]),
];
const OPERATIONS: &[&str] = &["calendars", "events_changes", "event_create", "event_update", "event_delete", "mail_changes", "mail_raw", "mail_send"];

#[test]
fn both_descriptions_are_valid_connections_with_meta_comms() {
    run(async {
        let kit = kit().await;
        let ws = kit.workspace("connectors", &["comms"], Value::Null).await;
        let package = ferrum_app_comms::packages().unwrap().into_iter().find(|p| p.name() == "comms").unwrap();
        for (name, file) in [("comms_google", "google.json"), ("comms_microsoft", "microsoft.json")] {
            let text = std::fs::read_to_string(format!("{}/docs/connectors/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let d: Value = serde_json::from_str(&text).unwrap();
            let shipped = package.manifest.connections.iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name} is offered"));
            assert_eq!(shipped["description"], d, "{name}: the package says what {file} says");
            assert_eq!(d["apps"], json!(["comms"]), "{name}: Comms calls it");
            assert_eq!(d["auth"]["owner"], json!("person"), "{name}: each person's own sign-in");
            for op in OPERATIONS {
                assert!(d["operations"][*op].is_object(), "{name}: operation {op}");
            }
            let meta = &d["meta"]["comms"];
            for (part, keys) in CALENDAR_KEYS {
                for key in *keys {
                    assert!(meta[*part].get(*key).is_some(), "{name}: meta.comms.{part}.{key}");
                }
            }
            for key in ["changes", "raw", "send"] {
                assert!(meta["mail"].get(key).is_some(), "{name}: meta.comms.mail.{key}");
            }
            // Taken up as the platform takes a description: no problem with it, and offered switched off.
            let input: ferrum_kernel::connections::ConnectionInput =
                serde_json::from_value(json!({"name": name, "label": shipped["label"], "description": d})).unwrap();
            let id = kit.k.save_connection_def(&ws.admin, None, &input).await.unwrap_or_else(|e| panic!("{name}: {e}"));
            let defs = kit.k.connection_defs(&ws.admin).await.unwrap();
            let saved = defs.iter().find(|c| c["id"] == json!(id)).unwrap();
            assert_eq!(saved["enabled"], json!(false), "{name}: switched off until an administrator turns it on");
        }
    });
}
