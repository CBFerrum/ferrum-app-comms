//! The chat connections Comms ships (S14-6): Slack (the workspace's app), each person's Slack sign-in, and a Teams
//! channel's Workflows address. Each is taken by the platform as a connection, and `post` writes its inputs into the body.

use super::*;

/// The package's description of `name`.
fn described(name: &str) -> Value {
    let package = ferrum_app_comms::packages().unwrap().into_iter().find(|p| p.name() == "comms").unwrap();
    package.manifest.connections.iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name} is offered")).clone()
}

/// `operation`'s body rendered with `inputs`, as the connection's templates render it (`json` writes a value as JSON).
pub(super) fn render(description: &Value, operation: &str, inputs: Value) -> Value {
    let mut env = minijinja::Environment::new();
    env.add_filter("json", |v: minijinja::Value| serde_json::to_string(&v).unwrap_or_default());
    let body = description["operations"][operation]["body"].as_str().expect("a body");
    let text = env.render_str(body, minijinja::context! { inputs => inputs }).expect("it renders");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{operation} renders JSON: {e}: {text}"))
}

pub(super) async fn chat_descriptions(t: &T, admin: &Ctx) {
    // chat_descriptions_load_and_validate
    for name in ["chat_slack", "chat_slack_people", "chat_teams"] {
        let c = described(name);
        assert_eq!(c["description"]["apps"], json!(["projects", "itsm", "objectives", "helpdesk"]), "{name}");
        let input: ferrum_kernel::connections::ConnectionInput =
            serde_json::from_value(json!({"name": name, "label": c["label"], "description": c["description"]})).unwrap();
        t.k.save_connection_def(admin, None, &input).await.unwrap_or_else(|e| panic!("{name} has a problem: {e}"));
    }
    let slack = described("chat_slack")["description"].clone();
    assert!(slack["operations"].get("post_to_person").is_none() && slack["inbound"].get("act").is_none(), "answers from chat come with S14-6b");
    let blocks = json!([{"type": "section", "text": {"type": "mrkdwn", "text": "*Due*"}}]);
    let body = render(&slack, "post", json!({"channel": "C123", "text": "Task due \"today\"", "blocks": blocks}));
    assert_eq!(body, json!({"channel": "C123", "text": "Task due \"today\"", "blocks": blocks}));
    let teams = described("chat_teams")["description"].clone();
    let card = render(&teams, "post", json!({"text": "Ticket 7 waits", "open_url": "https://erp.acme.test/t/7", "open_label": "Open"}));
    assert_eq!(card["attachments"][0]["content"]["body"][0]["text"], json!("Ticket 7 waits"));
    assert_eq!(card["attachments"][0]["content"]["actions"][0]["url"], json!("https://erp.acme.test/t/7"));
}
