//! The phone's create, place and delete actions against a real burrow,
//! in-process, with its echo provider: the requests Reef sends are the
//! ones burrow serves, and what burrow pushes back is what the phone
//! then shows.

mod support;

use std::sync::Arc;

use burrow_daemon::{Config, Daemon};
use burrow_provider::echo::EchoProvider;
use reef::{Device, ReefConfig};
use serde_json::{Value, json};
use support::*;

const HOST: &str = "example-a";

async fn act(phone: &mut Phone, mut action: Value) -> Value {
    action["type"] = json!("action");
    let req = phone.ask(action).await;
    phone
        .until("the answer", |p| p.results.contains_key(&req))
        .await;
    phone.results[&req].clone()
}

/// The tier labels burrow has on an agent, t1 first, as `key=value`.
fn tiers_of(daemon: &Daemon, agent: &str) -> Vec<String> {
    let labels = daemon.read(|store| (store.agent(agent)).map(|a| a.labels.clone()));
    let labels = labels.unwrap_or_else(|| panic!("{agent} is gone"));
    let mut tiers: Vec<String> = (labels.iter())
        .filter(|(key, _)| fleet::tiers::tier_of(key).is_some())
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    tiers.sort();
    tiers
}

/// The labels burrow has on an agent's workspace.
fn workspace_labels(daemon: &Daemon, agent: &str) -> Vec<String> {
    daemon.read(|store| {
        let workspace = store.agent(agent).and_then(|a| a.workspace_id.clone());
        (workspace.and_then(|w| store.workspaces.get(&w).map(|w| w.labels.clone())))
            .unwrap_or_default()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn create_place_and_delete_work_on_burrow() {
    let daemon = Daemon::new(Config::ephemeral());
    daemon.agents.register(Arc::new(EchoProvider::default()));
    let running = burrow_daemon::start(daemon.clone()).await.unwrap();
    let cwd = std::env::temp_dir().join(format!("reef-burrow-{}", burrow_daemon::ids::agent_id()));
    std::fs::create_dir_all(&cwd).unwrap();

    let host = fleet::HostConfig {
        id: reef::config::host_id(HOST),
        name: HOST.into(),
        endpoint: Some(running.local_addr.to_string()),
        password: None,
        disabled: false,
    };
    let device = Device {
        name: "test phone".into(),
        token: TOKEN.into(),
    };
    let mut config = ReefConfig::new(vec![host], "cid_reef_burrow", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    let addr = reef::start(config).await.unwrap().addr;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents"}))
        .await;

    // The form's choices: burrow's echo provider, and labels.
    let options = loop {
        let req = phone
            .ask(json!({"type": "create_options", "host": HOST}))
            .await;
        phone
            .until("the options", |p| p.results.contains_key(&req))
            .await;
        let options = phone.results[&req].clone();
        if options["ok"] == true {
            break options;
        }
        // The host is still connecting.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(options["labels"], true, "{options}");
    assert!(
        (options["providers"].as_array().unwrap().iter())
            .any(|p| p["id"] == "echo" && p["ready"] == true),
        "{options}"
    );

    // Create, in a lane.
    let made = act(
        &mut phone,
        json!({"action": "create", "host": HOST, "provider": "echo",
               "cwd": cwd.to_string_lossy(), "tiers": ["release", "notes"],
               "text": "hello", "message_id": "msg-1"}),
    )
    .await;
    assert_eq!(made["ok"], true, "{made}");
    let agent = made["agent"].as_str().unwrap().to_string();
    let key = format!("{HOST}/{agent}");
    // The agent carries its tiers; burrow's workspace labels are left alone.
    assert_eq!(
        tiers_of(&daemon, &agent),
        ["crusteo_t1=release", "crusteo_t2=notes"]
    );
    assert!(workspace_labels(&daemon, &agent).is_empty());
    let catalog = daemon.read(|store| serde_json::to_value(store.labels.list()).unwrap());
    assert_eq!(catalog, json!([]));

    // Move it: a new t1, and its t2 cleared, as burrow cannot remove one.
    let moved = act(
        &mut phone,
        json!({"action": "set_tiers", "host": HOST, "agent": agent,
               "tiers": [" Ops   team "]}),
    )
    .await;
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(
        tiers_of(&daemon, &agent),
        ["crusteo_t1=Ops team", "crusteo_t2="]
    );
    phone
        .until("the row's new tiers", |p| {
            (p.views.get("all").into_iter())
                .flat_map(|v| v.parts.iter())
                .any(|r| r["key"] == key.as_str() && r["tiers"] == json!(["ops team"]))
        })
        .await;
    // Reef styled each value it saw.
    phone
        .until("the values' colours", |p| {
            p.tiers["values"]["ops team"]["color"].is_string()
        })
        .await;

    // Its workspace's labels: given, shown in its details, then one taken
    // off. Burrow's own, whether or not Reef keeps a catalog.
    phone
        .send(
            json!({"type": "subscribe", "id": "conv", "view": "conversation",
                     "host": HOST, "agent": agent}),
        )
        .await;
    for (labels, want) in [
        (json!(["Billing", "ci"]), json!(["Billing", "ci"])),
        (json!(["ci"]), json!(["ci"])),
    ] {
        let set = act(
            &mut phone,
            json!({"action": "set_workspace_labels", "host": HOST, "agent": agent,
                   "labels": labels}),
        )
        .await;
        assert_eq!(set["ok"], true, "{set}");
        assert_eq!(json!(workspace_labels(&daemon, &agent)), want);
        phone
            .until("the details' labels", |p| {
                let details = (p.views.get("conv")).and_then(|v| v.fields.get("details"));
                details.is_some_and(|d| {
                    d["workspace_labels"] == want && d["workspace_labels_editable"] == true
                })
            })
            .await;
    }
    let refused = act(
        &mut phone,
        json!({"action": "set_workspace_labels", "host": HOST, "agent": agent,
               "labels": "ci"}),
    )
    .await;
    assert_eq!(refused["ok"], false, "{refused}");

    // Delete: gone from burrow, and from the phone's list.
    let deleted = act(
        &mut phone,
        json!({"action": "delete", "host": HOST, "agent": agent}),
    )
    .await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert!(daemon.read(|store| store.agent(&agent).is_none()));
    phone
        .until("the row to go", |p| !p.keys("all").contains(&key))
        .await;
    assert!(phone.errors.is_empty(), "{:?}", phone.errors);

    running.shutdown().await;
    daemon.close().unwrap();
    std::fs::remove_dir_all(&cwd).unwrap();
}
