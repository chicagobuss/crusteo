//! An extension's filter: what it keeps off phones, and what it leaves alone.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fleet::filter::Filter;
use reef::extension::Extension;
use reef::fake::{self, FakeDaemon};
use serde_json::{Value, json};
use support::*;

#[derive(Debug, Default)]
struct Quiet(AtomicBool);

#[derive(Debug)]
struct Invoices;

impl Filter for Invoices {
    fn hides_host(&self, name: &str) -> bool {
        name == "example-b"
    }
    fn hides_name(&self, name: &str) -> bool {
        name.to_lowercase().contains("invoice")
    }
}

impl Extension for Quiet {
    fn name(&self) -> &str {
        "quiet"
    }
    fn answer(&self, edit: Option<&Value>) -> Result<Value, String> {
        if let Some(edit) = edit {
            let on = edit["on"].as_bool().ok_or("on or off?")?;
            self.0.store(on, Ordering::SeqCst);
        }
        Ok(json!({ "on": self.0.load(Ordering::SeqCst) }))
    }
    fn filter(&self) -> Option<Arc<dyn Filter>> {
        (self.0.load(Ordering::SeqCst)).then(|| Arc::new(Invoices) as Arc<dyn Filter>)
    }
}

async fn call(
    addr: std::net::SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let bearer = format!("Bearer {token}");
    let headers = [("Authorization", bearer.as_str())];
    let (head, answer) = http_json(addr, method, path, &headers, body.as_ref()).await;
    let status = head.split(' ').nth(1).and_then(|code| code.parse().ok());
    (status.unwrap_or_else(|| panic!("{head}")), answer)
}

fn linked(phone: &Phone, view: &str) -> Vec<String> {
    (phone.view(view).parts.iter())
        .flat_map(|turn| turn["items"].as_array().unwrap())
        .filter_map(|item| item["agent"]["id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_keeps_agents_off_phones_and_gives_them_back() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    fake::seed_agent_messages(&a, "a");
    let b = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&b, "b");
    let addr = reef_configured(&[("example-a", &a), ("example-b", &b)], |config| {
        config.extension = Some(Arc::new(Quiet::default()));
    })
    .await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(
            json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50,
                     "filter": {"subagents": true}}),
        )
        .await;
    phone
        .until("both hosts' agents", |p| p.keys("all").len() == 12)
        .await;
    for (id, agent) in [("orch", "agt_a_orch"), ("sub", "agt_a_sub")] {
        phone
            .send(
                json!({"type": "subscribe", "id": id, "view": "conversation",
                         "host": "example-a", "agent": agent, "turns": 20}),
            )
            .await;
    }
    phone
        .until("the orchestrator's rows", |p| {
            p.views.contains_key("orch") && linked(p, "orch").contains(&"agt_a_sub".to_string())
        })
        .await;

    let path = "/api/extensions/quiet";
    let (status, _) = call(addr, "wrong", "POST", path, Some(json!({"on": true}))).await;
    assert_eq!(status, 401);
    let (status, _) = call(addr, TOKEN, "POST", path, Some(json!({"on": "?"}))).await;
    assert_eq!(status, 400);
    let (status, _) = call(addr, TOKEN, "GET", "/api/extensions/other", None).await;
    assert_eq!(status, 404);
    assert_eq!(phone.keys("all").len(), 12, "nothing was turned on");

    let (status, answer) = call(addr, TOKEN, "POST", path, Some(json!({"on": true}))).await;
    assert_eq!((status, answer), (200, json!({"on": true})));
    phone
        .until("the word to start over", |p| p.hidden.len() == 1)
        .await;
    phone
        .until("only what is left", |p| {
            p.keys("all").len() == 5
                && p.hosts.as_array().unwrap().len() == 1
                && p.errors
                    .iter()
                    .any(|e| e["id"] == "sub" && e["code"] == "not_shown")
        })
        .await;
    assert!(
        !phone
            .keys("all")
            .iter()
            .any(|key| key.ends_with("agt_a_sub"))
    );
    phone
        .until("no row naming it", |p| linked(p, "orch").is_empty())
        .await;

    // It is not there to open, and says nothing when it finishes.
    phone.errors.clear();
    phone
        .send(
            json!({"type": "subscribe", "id": "again", "view": "conversation",
                     "host": "example-a", "agent": "agt_a_sub"}),
        )
        .await;
    phone.until("the refusal", |p| !p.errors.is_empty()).await;
    assert_eq!(phone.errors[0]["code"], "not_shown");
    // Nor to act on, by an id known from before.
    for action in [
        json!({"action": "rename", "name": "Seen after all"}),
        json!({"action": "set_workspace_labels", "labels": ["x"]}),
    ] {
        let mut action = action;
        action["type"] = json!("action");
        action["host"] = json!("example-a");
        action["agent"] = json!("agt_a_sub");
        let req = phone.ask(action).await;
        phone
            .until("the action's answer", |p| p.results.contains_key(&req))
            .await;
        assert_eq!(phone.results[&req]["error"]["code"], "not_shown");
    }
    a.start_turn("agt_a_sub", "2026-10-17T10:00:00.000Z");
    a.finish_turn("agt_a_sub", "2026-10-17T10:00:05.000Z", "Totals match.");
    a.finish_turn("agt_a_run", "2026-10-17T10:00:06.000Z", "Guide done.");
    phone
        .until("the other one's notice", |p| !p.notifications.is_empty())
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let told: Vec<&str> = (phone.notifications.iter())
        .filter_map(|notice| notice["agent"].as_str())
        .collect();
    assert_eq!(told, ["agt_a_run"]);

    // A desktop still gets every host: it has the filter to set itself.
    let (_, hosts) = call(addr, TOKEN, "GET", "/api/hosts", None).await;
    assert_eq!(hosts["hosts"].as_array().unwrap().len(), 2);

    let (_, answer) = call(
        addr,
        TOKEN,
        "POST",
        "/api/ask",
        Some(json!({"q": "invoices?"})),
    )
    .await;
    assert_eq!(answer["note"], "Ask is off while some agents are hidden");
    assert_eq!(phone.search["ask"], false);

    // The host listing everything again does not bring it back for a moment.
    a.drop_connections();
    tokio::time::sleep(Duration::from_millis(600)).await;
    phone
        .until("its agents, still", |p| p.keys("all").len() == 5)
        .await;
    assert_eq!(phone.hidden.len(), 1);

    // One that signs in meanwhile never hears of the rest.
    let (_, welcome) = Phone::connect(addr, TOKEN).await;
    assert!(!welcome.to_string().contains("example-b"), "{welcome}");

    assert_eq!(welcome["hidden"], phone.hidden[0]);

    // Renamed into hiding: pages drop it, not only its row.
    a.patch_agent(
        "agt_a_run",
        json!({"title": "Invoice guide", "updatedAt": "2026-10-17T11:00:00.000Z"}),
    );
    phone.until("the word again", |p| p.hidden.len() == 2).await;
    phone
        .until("its row to go", |p| p.keys("all").len() == 4)
        .await;

    call(addr, TOKEN, "POST", path, Some(json!({"on": false}))).await;
    phone
        .until("all of it again", |p| {
            p.keys("all").len() == 12 && p.hosts.as_array().unwrap().len() == 2
        })
        .await;
    phone
        .until("the row again", |p| !linked(p, "orch").is_empty())
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_is_on_from_the_start() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    let addr = reef_configured(&[("example-a", &a)], |config| {
        config.extension = Some(Arc::new(Quiet(AtomicBool::new(true))));
    })
    .await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(
            json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50,
                     "filter": {"subagents": true}}),
        )
        .await;
    phone.until("the fleet", |p| p.keys("all").len() == 5).await;
    assert!(
        !phone
            .keys("all")
            .iter()
            .any(|key| key.ends_with("agt_a_sub"))
    );
}
