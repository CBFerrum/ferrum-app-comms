//! What an agent's call of each Comms operation is (comms-agent, AG-4): every entity, action and table of the package
//! says it, so no call of an agent is `unclassified`; what sends is `external`; ending a meeting is `destructive`.
//! The package's load itself fails on a wrong key: that is the guard of the YAML.

use super::*;
use ferrum_meta::EntityKind;
use ferrum_meta::agents::{Alone, Class, classes};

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

pub(super) async fn agent_classes(t: &T, admin: &Ctx) {
    let k = &t.k;
    let schema = k.registry.schema(t.tenant).await.unwrap();
    let class_of = |id: &str, input: Value| -> Option<std::collections::BTreeSet<Class>> {
        let cap = k.capability(admin, id).ok()?;
        Some(classes(&schema, &cap, &input, &Alone))
    };
    let nil = Uuid::nil().to_string();

    // every_operation_is_classed
    let mut seen = 0;
    for e in schema.entities.values().filter(|e| e.package == "comms" && e.def.kind != EntityKind::Child) {
        let entity = snake(&e.def.name);
        let mut ids: Vec<(String, Value)> =
            ["create", "update", "delete"].iter().map(|op| (format!("comms.{entity}.{op}"), json!({"id": nil, "values": {}}))).collect();
        ids.extend(e.def.actions.iter().map(|a| (format!("comms.{entity}.{}", a.name), json!({"id": nil, "params": {}}))));
        for (id, input) in ids {
            // An operation this caller or this entity does not have (a settings record has no create) is not asked about.
            let Some(c) = class_of(&id, input) else { continue };
            assert!(!c.contains(&Class::Unclassified), "{id} is unclassified for an agent: {c:?}");
            seen += 1;
        }
    }
    assert!(seen > 50, "the check looked at the operations of the package: {seen}");

    // a_sent_mail_is_external
    let c = class_of("comms.communication.create", json!({"values": {"channel": "Email", "direction": "Sent"}})).expect("create is an operation");
    assert!(c.contains(&Class::External), "creating a mail sends it: {c:?}");

    // ending_a_meeting_is_destructive
    let c = class_of("comms.meeting.end", json!({"id": nil, "params": {}})).expect("a meeting can be ended");
    assert!(c.contains(&Class::Destructive), "{c:?}");

    // who_may_let_people_in_or_make_an_address_is_a_decision
    for id in ["comms.meeting.admit", "comms.meeting.set_lobby", "comms.chat_webhook.rotate_token", "comms.email_account.rotate_inbound_token"] {
        let c = class_of(id, json!({"id": nil, "params": {}})).unwrap_or_else(|| panic!("{id} is an operation"));
        assert!(c.contains(&Class::Decides), "{id}: {c:?}");
    }
}
