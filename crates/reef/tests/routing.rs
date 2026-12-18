//! Agents messaging agents on other hosts, through Reef, against two real
//! burrows in-process: refused while routing is off (as it starts), then
//! routed by id, prefix or name with a receipt that names the host, and a
//! finish notice to the sender in the words of a local one. A route under
//! way outlives a Reef restart.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::router::Reach;
use burrow_daemon::{Config, Daemon, Running};
use burrow_provider::SteerAnswer;
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use burrow_provider::echo::EchoProvider;
use paseo_client::{Client, ConnState, Event};
use reef::fake::FakeDaemon;
use reef::{Device, ReefConfig};
use serde_json::{Value, json};
use support::*;
use tokio::time::timeout;

struct Burrow {
    name: &'static str,
    daemon: Arc<Daemon>,
    running: Running,
    client: Client,
}

/// Where in `text` the marked message `body` is (its text, then Paseo
/// 0.19's `<paseo-message …/>` marker), if it is.
fn marked(text: &str, body: &str) -> Option<usize> {
    text.find(&format!("{body}\n\n<paseo-message "))
}

/// The behaviour a routed prompt's receipt says it got (the target's
/// `activeTurnBehavior`, Paseo 0.19.1's receipt at admission).
fn behavior(receipt: &Value) -> &str {
    assert_eq!(receipt["deliveryStatus"], "queued", "{receipt}");
    receipt["activeTurnBehavior"].as_str().unwrap_or_default()
}

/// Whether the receipt says the prompt starts a turn: a steer to an idle
/// agent, in the target's words.
fn started(receipt: &Value) -> bool {
    let guidance = receipt["guidance"].as_str().unwrap_or_default();
    behavior(receipt) == "steer" && guidance.contains("starts a turn now")
}

async fn burrow(name: &'static str) -> Burrow {
    burrow_on(name, None).await
}

/// A Burrow that reports `hostname` as its own, when given.
async fn burrow_on(name: &'static str, hostname: Option<&str>) -> Burrow {
    burrow_with(name, hostname, None).await
}

/// A Burrow that also has a provider the test drives (`controlled`), and
/// the sessions it starts.
async fn controlled_burrow(name: &'static str) -> (Burrow, Sessions) {
    let (provider, sessions) = ControlledProvider::new("controlled");
    (burrow_with(name, None, Some(provider)).await, sessions)
}

async fn burrow_with(
    name: &'static str,
    hostname: Option<&str>,
    controlled: Option<ControlledProvider>,
) -> Burrow {
    let mut config = Config::ephemeral();
    if let Some(hostname) = hostname {
        config.hostname = Some(hostname.into());
    }
    let daemon = Daemon::new(config);
    daemon.agents.register(Arc::new(EchoProvider {
        chunk_delay: Duration::from_millis(2),
        slow_delay: Duration::from_secs(3),
    }));
    if let Some(controlled) = controlled {
        daemon.agents.register(Arc::new(controlled));
    }
    let running = burrow_daemon::start(daemon.clone()).await.unwrap();
    let client = Client::connect(paseo_client::Config::new(
        running.local_addr.to_string(),
        paseo_client::generate_client_id(),
    ));
    let events = client.events();
    timeout(WAIT, async {
        while !matches!(
            events.recv().await,
            Ok(Event::State(ConnState::Connected(_)))
        ) {}
    })
    .await
    .expect("connected");
    Burrow {
        name,
        daemon,
        running,
        client,
    }
}

impl Burrow {
    async fn agent(&self, cwd: &Path, title: &str) -> String {
        self.agent_with(cwd, title, json!({})).await
    }

    /// As `agent`, with the agent's own `labels`.
    async fn agent_with(&self, cwd: &Path, title: &str, labels: Value) -> String {
        self.agent_of("echo", cwd, title, labels).await
    }

    /// As `agent`, on `provider`.
    async fn agent_of(&self, provider: &str, cwd: &Path, title: &str, labels: Value) -> String {
        let reply = (self.client)
            .request(json!({"type": "agent.create.request", "labels": labels,
                "config": {"provider": provider, "cwd": cwd.to_string_lossy(), "title": title}}))
            .await
            .unwrap();
        reply["agent"]["id"].as_str().unwrap().to_string()
    }

    async fn until_reach(&self, reach: Reach) {
        timeout(WAIT, async {
            while self.daemon.router.reach() != reach {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} never reached {reach:?}", self.name));
    }

    /// Calls a tool as `agent`: its structured result, or its error text.
    async fn tool(&self, agent: &str, name: &str, args: Value) -> Result<Value, String> {
        let url = self.daemon.mcp.url().expect("tools").to_string();
        let token = self.daemon.mcp.token(agent);
        let name = name.to_string();
        let reply = tokio::task::spawn_blocking(move || {
            let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": name, "arguments": args}});
            let mut response = ureq::post(&url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("Authorization", &format!("Bearer {token}"))
                .send(body.to_string())
                .expect("the tools answer");
            let text = response.body_mut().read_to_string().unwrap();
            let json = (text.lines())
                .find_map(|line| line.strip_prefix("data:"))
                .unwrap_or(&text)
                .trim()
                .to_string();
            serde_json::from_str::<Value>(&json).unwrap()
        })
        .await
        .unwrap();
        let result = &reply["result"];
        if result["isError"] == true {
            return Err(result["content"][0]["text"].as_str().unwrap().to_string());
        }
        Ok(result["structuredContent"].clone())
    }

    /// The finish notices `agent` has had, as their text.
    async fn notices(&self, agent: &str) -> Vec<String> {
        let page = (self.client)
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                            "direction": "tail", "limit": 100, "projection": "canonical"}),
            )
            .await
            .unwrap();
        // Paseo 0.19.1's notice rows (`agent_finished` and so on).
        let notice = |name: &str| name.starts_with("agent_") && name != "agent_message";
        (page["entries"].as_array().unwrap().iter())
            .filter(|e| e["item"]["name"].as_str().is_some_and(notice))
            .map(|e| {
                e["item"]["detail"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    /// How many messages from other agents `agent` has had (Paseo 0.19.1's
    /// `agent_message` rows).
    async fn messages(&self, agent: &str) -> usize {
        let page = (self.client)
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                            "direction": "tail", "limit": 100, "projection": "canonical"}),
            )
            .await
            .unwrap();
        (page["entries"].as_array().unwrap().iter())
            .filter(|e| e["item"]["name"] == "agent_message")
            .count()
    }

    async fn until_messages(&self, agent: &str, count: usize) {
        timeout(Duration::from_secs(30), async {
            while self.messages(agent).await < count {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{agent} never had {count} messages"))
    }

    async fn until_notices(&self, agent: &str, count: usize) -> Vec<String> {
        timeout(Duration::from_secs(30), async {
            loop {
                let notices = self.notices(agent).await;
                if notices.len() >= count {
                    return notices;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{agent} never had {count} notices"))
    }

    async fn stop(self) {
        drop(self.client);
        self.running.shutdown().await;
        self.daemon.close().unwrap();
    }
}

async fn start_reef(burrows: &[&Burrow], dir: &Path) -> (reef::ReefHandle, std::net::SocketAddr) {
    start_reef_with(burrows, dir, Default::default()).await
}

/// The same, with pause points the test can arm in Reef's routing.
async fn start_reef_with(
    burrows: &[&Burrow],
    dir: &Path,
    barriers: burrow_protocol::barrier::Barriers,
) -> (reef::ReefHandle, std::net::SocketAddr) {
    let hosts = (burrows.iter())
        .map(|b| fleet::HostConfig {
            id: reef::config::host_id(b.name),
            name: b.name.into(),
            endpoint: Some(b.running.local_addr.to_string()),
            password: None,
            disabled: false,
        })
        .collect();
    let device = Device {
        name: "test phone".into(),
        token: TOKEN.into(),
    };
    let mut config = ReefConfig::new(hosts, "cid_reef_routing", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.data_dir = Some(dir.to_path_buf());
    config.barriers = barriers;
    let handle = reef::start(config).await.unwrap();
    let addr = handle.addr;
    (handle, addr)
}

async fn set_routing(addr: std::net::SocketAddr, on: bool) {
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    let req = phone
        .ask(json!({"type": "action", "action": "settings", "agent_routing": on}))
        .await;
    phone
        .until("the answer", |p| p.results.contains_key(&req))
        .await;
    assert_eq!(phone.results[&req]["ok"], true, "{}", phone.results[&req]);
}

fn routes(dir: &Path) -> Value {
    std::fs::read_to_string(dir.join("routes.json"))
        .map(|text| serde_json::from_str(&text).unwrap())
        .unwrap_or(json!([]))
}

fn scratch(what: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "reef-routing-{what}-{}",
        burrow_daemon::ids::agent_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_message_agents_on_other_hosts_only_once_routing_is_on() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent(&cwd, "Builder").await;

    // No Reef yet: out of reach, and the sender is told what would help.
    let refused = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "hello"}),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("no Reef is connected"), "{refused}");

    // A Reef, which starts with routing off.
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    a.until_reach(Reach::Off).await;
    let refused = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "hello"}),
        )
        .await
        .unwrap_err();
    assert!(
        refused.contains("off in this fleet's Reef: turn it on in crusteo's or Skiff's settings"),
        "{refused}"
    );

    // Turned on: routed by id, with the target's host on the receipt.
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let sent = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "hello there"}),
        )
        .await
        .unwrap();
    assert_eq!(sent["target"]["agentId"], target.as_str(), "{sent}");
    assert_eq!(sent["target"]["host"], "example-b", "{sent}");
    // The target host's receipt, as Paseo 0.19.1 answers an agent: admitted,
    // and to an idle agent, a turn now.
    assert_eq!(sent["deliveryStatus"], "queued", "{sent}");
    assert_eq!(sent["activeTurnBehavior"], "steer", "{sent}");
    assert!(sent.get("disposition").is_none(), "{sent}");
    let guidance = sent["guidance"].as_str().unwrap();
    assert!(guidance.contains("starts a turn now"), "{guidance}");
    assert!(guidance.contains("on example-b"), "{guidance}");
    assert!(guidance.contains("You will get notified"), "{guidance}");
    // The target has it, from the sender.
    let notices = a.until_notices(&sender, 1).await;
    let notice = &notices[0];
    assert!(
        notice.contains(&format!("Agent {target} (Builder) finished.")),
        "{notice}"
    );
    assert!(notice.contains("Host: example-b"), "{notice}");
    assert!(notice.contains("hello there"), "{notice}");
    timeout(WAIT, async {
        while routes(&data) != json!([]) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the route is done once the notice is delivered");

    // By name too; a name nobody has is not found anywhere.
    let by_name = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": "builder", "prompt": "again", "notifyOnFinish": false}),
        )
        .await
        .unwrap();
    assert_eq!(by_name["target"]["agentId"], target.as_str(), "{by_name}");
    // That turn ends before the next prompt, which would otherwise be
    // steered into it on a fast machine.
    timeout(WAIT, async {
        loop {
            let status = (a.tool(&sender, "get_agent_status", json!({"agentId": target})))
                .await
                .unwrap();
            if status["status"] == "idle" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the target is idle again");
    let missing = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": "nobody-here", "prompt": "x"}),
        )
        .await
        .unwrap_err();
    assert!(
        missing.contains("not found on this host or any other"),
        "{missing}"
    );

    // A route under way survives Reef going away and coming back.
    let slow = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "slow work"}),
        )
        .await
        .unwrap();
    assert_eq!(slow["activeTurnBehavior"], "steer", "{slow}");
    // Reef records the route before it answers the sender, so a Reef
    // stopped the moment the sender has its answer still owes the notice.
    let recorded = routes(&data);
    assert_eq!(recorded.as_array().unwrap().len(), 1, "{recorded}");
    assert_eq!(recorded[0]["targetAgentId"], target.as_str(), "{recorded}");
    reef.stop();
    a.until_reach(Reach::NoReef).await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    let notices = a.until_notices(&sender, 2).await;
    assert!(notices[1].contains("echo: work"), "{notices:?}");
    assert!(notices[1].contains("Host: example-b"), "{notices:?}");

    // Off again: refused, and the Burrows hear it.
    set_routing(addr, false).await;
    a.until_reach(Reach::Off).await;
    let refused = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "hello"}),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("off in this fleet's Reef"), "{refused}");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_that_names_a_host_goes_to_an_agent_there_and_nowhere_else() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let c = burrow_on("example-c", Some("devbox.example.com")).await;
    let sender = a.agent(&cwd, "planner").await;
    // The same name on two other hosts.
    let on_b = b.agent(&cwd, "worker").await;
    let on_c = c.agent(&cwd, "Worker").await;
    let (b_server, c_server) = (
        b.daemon.config.server_id.clone(),
        c.daemon.config.server_id.clone(),
    );
    let (reef, addr) = start_reef(&[&a, &b, &c], &data).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let to = |server: Option<&str>, agent: &str| {
        let mut args = json!({"agentId": agent, "prompt": "go", "notifyOnFinish": false});
        if let Some(server) = server {
            args["serverId"] = server.into();
        }
        args
    };

    // With a host named, that host's: by its server id, its name in any
    // case, or the hostname it reports in any case. Reef waits for a host's
    // agents when the one named is not among them yet, so once these are
    // through, it has both workers.
    for (server, host, id) in [
        (b_server.as_str(), "example-b", &on_b),
        ("EXAMPLE-C", "example-c", &on_c),
        ("Devbox.Example.com", "example-c", &on_c),
        (c_server.as_str(), "example-c", &on_c),
    ] {
        let sent = (a
            .tool(&sender, "send_agent_prompt", to(Some(server), "worker"))
            .await)
            .unwrap_or_else(|error| panic!("{server}: {error}"));
        assert_eq!(sent["target"]["agentId"], id.as_str(), "{server}: {sent}");
        assert_eq!(sent["target"]["host"], host, "{server}: {sent}");
    }
    // Without a host, the name is on two: which is not guessed.
    let ambiguous = (a
        .tool(&sender, "send_agent_prompt", to(None, "worker"))
        .await)
        .unwrap_err();
    assert!(
        ambiguous.contains("More than one agent in the fleet goes by \"worker\""),
        "{ambiguous}"
    );

    // The sender's own host has one of that name too: the host named still
    // decides, and nothing is delivered here.
    let local = a.agent(&cwd, "worker").await;
    let sent = (a
        .tool(&sender, "send_agent_prompt", to(Some(&b_server), "worker"))
        .await)
        .unwrap();
    assert_eq!(sent["target"]["agentId"], on_b.as_str(), "{sent}");
    assert_eq!(sent["target"]["host"], "example-b", "{sent}");
    assert_eq!(a.messages(&local).await, 0);
    // Without a host it is the sender's own, as it was.
    let sent = (a
        .tool(&sender, "send_agent_prompt", to(None, "worker"))
        .await)
        .unwrap();
    assert_eq!(sent["target"]["agentId"], local.as_str(), "{sent}");
    a.until_messages(&local, 1).await;

    // A host that does not have it, or is not one: said so, and nothing is
    // delivered to the agent of that name elsewhere.
    let missing = (a
        .tool(&sender, "send_agent_prompt", to(Some(&b_server), "planner"))
        .await)
        .unwrap_err();
    assert!(
        missing.contains("No agent on") && missing.contains("goes by planner"),
        "{missing}"
    );
    let nowhere = (a
        .tool(
            &sender,
            "send_agent_prompt",
            to(Some("srv_nowhere"), "worker"),
        )
        .await)
        .unwrap_err();
    assert!(
        nowhere.contains("No host in the fleet is srv_nowhere"),
        "{nowhere}"
    );
    assert_eq!(a.notices(&sender).await, Vec::<String>::new());

    reef.stop();
    a.stop().await;
    b.stop().await;
    c.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_prompt_outlives_its_agents_cli_and_its_sender_is_told_of_its_turn() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent(&cwd, "Builder").await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;

    // The target is in a slow turn, so the prompt waits behind it.
    let first = (b.client)
        .request(
            json!({"type": "send_agent_message_request", "agentId": target,
                        "text": "slow first", "messageId": "m-first"}),
        )
        .await
        .unwrap();
    assert_eq!(first["disposition"], "started", "{first}");
    let queued = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": target, "prompt": "second", "activeTurnBehavior": "queue"}),
        )
        .await
        .unwrap();
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    assert_eq!(queued["activeTurnBehavior"], "queue", "{queued}");

    // The agent's CLI is killed before it gets to it. The prompt is the
    // agent's, not its CLI's: it starts a new CLI, has its turn there, and
    // its sender is told of that turn, not that the agent was closed.
    b.tool(&target, "kill_agent", json!({"agentId": target}))
        .await
        .unwrap();
    let notices = a.until_notices(&sender, 1).await;
    let notice = &notices[0];
    assert!(
        notice.starts_with(&format!("Agent {target} (Builder) finished.")),
        "{notice}"
    );
    assert!(notice.contains("second"), "the prompt's reply: {notice}");
    assert!(!notice.contains("was closed"), "{notice}");
    assert!(!notice.contains("not delivered"), "{notice}");
    timeout(WAIT, async {
        while routes(&data) != json!([]) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the route is done once the notice is delivered");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

/// `burrow ls --fleet` against `burrow`: what it lists, or its error.
async fn ls_fleet(burrow: &Burrow) -> Result<(Vec<Value>, Vec<String>), String> {
    let endpoint = burrow_daemon::client::endpoint(&burrow.running.local_addr.to_string());
    let mut client = burrow_daemon::client::Client::connect(&endpoint).await?;
    let filter = burrow_daemon::commands::LabelFilter::default();
    burrow_daemon::commands::fleet(&mut client, false, &filter).await
}

/// As `burrow`'s `fleet_tool`: one of the fleet's tools on the agent's
/// host, through the Reef that routes for `burrow`.
async fn fleet_tool(
    burrow: &Burrow,
    tool: &str,
    target: &str,
    args: Value,
) -> Result<Value, String> {
    let endpoint = burrow_daemon::client::endpoint(&burrow.running.local_addr.to_string());
    let mut client = burrow_daemon::client::Client::connect(&endpoint).await?;
    burrow_daemon::commands::fleet_tool(&mut client, tool, target, args, Duration::from_secs(15))
        .await
        .map_err(|failed| failed.message)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_see_the_fleet_and_follow_up_on_other_hosts_once_routing_is_on() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent(&cwd, "Builder").await;
    let b_server = b.daemon.config.server_id.clone();

    // No Reef: this host alone, and said why.
    let hosts = a.tool(&sender, "list_hosts", json!({})).await.unwrap();
    assert_eq!(hosts["hosts"], json!([]), "{hosts}");
    assert!(
        hosts["note"]
            .as_str()
            .unwrap()
            .contains("none is connected"),
        "{hosts}"
    );
    let refused = (a.tool(&sender, "list_agents", json!({"fleet": true})).await).unwrap_err();
    assert!(refused.contains("none is connected"), "{refused}");
    let refused = ls_fleet(&a).await.unwrap_err();
    assert!(refused.contains("none is connected"), "{refused}");

    // A Reef with routing off: still out of reach, and why.
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    a.until_reach(Reach::Off).await;
    let refused = (a
        .tool(&sender, "get_agent_status", json!({"agentId": target}))
        .await)
        .unwrap_err();
    assert!(refused.contains("off in this fleet's Reef"), "{refused}");
    let refused = (a.tool(&sender, "list_agents", json!({"fleet": true})).await).unwrap_err();
    assert!(refused.contains("off in this fleet's Reef"), "{refused}");

    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    b.until_reach(Reach::On).await;

    // The other host, in Paseo's shape.
    let hosts = a.tool(&sender, "list_hosts", json!({})).await.unwrap();
    let listed = hosts["hosts"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{hosts}");
    assert_eq!(listed[0]["label"], "example-b", "{hosts}");
    assert_eq!(listed[0]["serverId"], b_server.as_str(), "{hosts}");
    assert_eq!(listed[0]["status"], "online", "{hosts}");
    assert_eq!(listed[0]["reachable"], true, "{hosts}");
    assert_eq!(listed[0]["daemon"], "burrow", "{hosts}");
    assert_eq!(listed[0]["tools"], true, "{hosts}");
    assert!(listed[0].get("note").is_none(), "{hosts}");

    // Every host's agents, each with its host; the CLI's too. The list is
    // compact, so the agents are matched by their shortId, which is what it
    // gives them.
    let all = (a.tool(&sender, "list_agents", json!({"fleet": true})).await).unwrap();
    let short_of = |id: &str| id.chars().take(7).collect::<String>();
    let host_of = |agents: &Value, id: &str| {
        (agents.as_array().unwrap().iter())
            .find(|x| x["shortId"] == short_of(id))
            .map(|x| x["host"].as_str().unwrap().to_string())
    };
    assert_eq!(
        host_of(&all["agents"], &target).as_deref(),
        Some("example-b"),
        "{all}"
    );
    assert_eq!(
        host_of(&all["agents"], &sender).as_deref(),
        Some("example-a"),
        "{all}"
    );
    assert!(
        (all["hosts"].as_array().unwrap().iter()).all(|h| h["answered"] == true),
        "{all}"
    );
    let (listed, missing) = ls_fleet(&a).await.unwrap();
    assert!(missing.is_empty(), "{missing:?}");
    let shown = burrow_daemon::commands::list(
        &listed,
        &Default::default(),
        time::OffsetDateTime::now_utc(),
    );
    assert!(shown.starts_with("ID"), "{shown}");
    assert!(shown.contains("HOST"), "{shown}");
    assert!(shown.contains("example-b"), "{shown}");
    assert!(shown.contains("Builder"), "{shown}");

    // One host's, by its server id.
    let theirs = (a
        .tool(&sender, "list_agents", json!({"serverId": b_server}))
        .await)
        .unwrap();
    let shorts: Vec<&str> = (theirs["agents"].as_array().unwrap().iter())
        .map(|x| x["shortId"].as_str().unwrap())
        .collect();
    assert_eq!(shorts, [short_of(&target)], "{theirs}");
    assert_eq!(theirs["serverId"], b_server.as_str(), "{theirs}");
    // Or by its name, in any case, as a Burrow takes its own.
    let theirs = (a
        .tool(&sender, "list_agents", json!({"serverId": "EXAMPLE-B"}))
        .await)
        .unwrap();
    assert_eq!(theirs["host"], "example-b", "{theirs}");
    assert!(
        (theirs["agents"].as_array().unwrap().iter()).any(|x| x["shortId"] == short_of(&target)),
        "{theirs}"
    );

    // Follow-ups by id, with nothing said of the host.
    let status = (a
        .tool(&sender, "get_agent_status", json!({"agentId": target}))
        .await)
        .unwrap();
    assert_eq!(status["status"], "idle", "{status}");
    assert_eq!(status["host"], "example-b", "{status}");
    a.tool(
        &sender,
        "send_agent_prompt",
        json!({"agentId": target, "prompt": "count the crates"}),
    )
    .await
    .unwrap();
    a.until_notices(&sender, 1).await;
    let activity = (a
        .tool(&sender, "get_agent_activity", json!({"agentId": "builder"}))
        .await)
        .unwrap();
    let content = activity["content"].as_str().unwrap();
    assert!(content.contains("count the crates"), "{activity}");
    assert_eq!(activity["host"], "example-b", "{activity}");
    let cancel = (a
        .tool(&sender, "cancel_agent", json!({"agentId": target}))
        .await)
        .unwrap();
    assert_eq!(cancel["success"], false, "nothing was running: {cancel}");

    // What does not reach other hosts says what does.
    let refused = a
        .tool(
            &sender,
            "create_agent",
            json!({"serverId": b_server, "title": "x", "provider": "echo", "initialPrompt": "x"}),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("works on this host only"), "{refused}");
    let refused = a
        .tool(
            &sender,
            "get_agent_status",
            json!({"agentId": "x", "serverId": "srv_nowhere"}),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("not one of this fleet's"), "{refused}");
    let refused = (a
        .tool(
            &sender,
            "get_agent_status",
            json!({"agentId": "nobody-here"}),
        )
        .await)
        .unwrap_err();
    assert!(
        refused.contains("not found on this host or any other"),
        "{refused}"
    );

    // Off again: the list is gone with it.
    set_routing(addr, false).await;
    a.until_reach(Reach::Off).await;
    let refused = (a.tool(&sender, "list_agents", json!({"fleet": true})).await).unwrap_err();
    assert!(refused.contains("off in this fleet's Reef"), "{refused}");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fleets_list_is_compact_and_verbose_gives_the_full_snapshots() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    b.until_reach(Reach::On).await;
    let sender = a.agent(&cwd, "planner").await;
    let builder = b
        .agent_with(
            &cwd,
            "Builder",
            json!({
                "team": "core",
                "paseo.open-agent-tab.cid_123": "true",
                "crusteo.labels": "v1:lbl_1, lbl_2",
                "paseo.parent-agent-id": "agt_1",
            }),
        )
        .await;

    // Compact by default: what an agent needs to find and choose it, with
    // its host and its own human labels, and no other software's state.
    let all = (a.tool(&sender, "list_agents", json!({"fleet": true})).await).unwrap();
    let listed = (all["agents"].as_array().unwrap().iter())
        .find(|x| x["shortId"] == builder.chars().take(7).collect::<String>())
        .cloned()
        .unwrap();
    assert_eq!(
        listed,
        json!({"shortId": builder.chars().take(7).collect::<String>(),
               "host": "example-b", "title": "Builder",
               "status": "idle", "model": "echo", "labels": {"team": "core"},
               "updated": "now"})
    );
    // No labels of its own: the field is left out, and its host is its own.
    let planner = (all["agents"].as_array().unwrap().iter())
        .find(|x| x["shortId"] == sender.chars().take(7).collect::<String>())
        .cloned()
        .unwrap();
    assert_eq!(
        planner["host"],
        "example-a",
        "{}",
        serde_json::to_string(&all).unwrap()
    );
    assert!(planner.get("labels").is_none(), "{planner}");
    // No full-snapshot fields at all, the full id included: the shortId is
    // what addresses the agent, everywhere it is taken.
    for field in ["id", "updatedAt", "createdAt", "cwd", "serverId"] {
        assert!(!listed.as_object().unwrap().contains_key(field), "{listed}");
        assert!(
            !planner.as_object().unwrap().contains_key(field),
            "{planner}"
        );
    }
    assert!(
        (all["hosts"].as_array().unwrap().iter()).all(|h| h["answered"] == true),
        "{all}"
    );

    // verbose: true is the full snapshot, every label and timestamp in.
    let full = (a
        .tool(
            &sender,
            "list_agents",
            json!({"fleet": true, "verbose": true}),
        )
        .await)
        .unwrap();
    let snap = (full["agents"].as_array().unwrap().iter())
        .find(|x| x["id"] == builder.as_str())
        .cloned()
        .unwrap();
    assert_eq!(snap["labels"]["paseo.open-agent-tab.cid_123"], "true");
    assert_eq!(snap["labels"]["crusteo.labels"], "v1:lbl_1, lbl_2");
    assert_eq!(snap["labels"]["team"], "core");
    assert!(snap["updatedAt"].is_string(), "{snap}");
    assert!(snap["cwd"].is_string(), "{snap}");
    assert!(
        full["agents"].as_array().unwrap().len() == all["agents"].as_array().unwrap().len(),
        "the same agents, shaped differently"
    );
    // And the whole point: the same agents, fewer tokens.
    assert!(
        serde_json::to_string(&all).unwrap().len() < serde_json::to_string(&full).unwrap().len()
    );

    // A caller older than compact lists asks with no `verbose`, and still
    // reads full snapshots: hosts answer the Reef in full, and only the
    // Burrow that asked compacts, for its own agent.
    let endpoint = burrow_daemon::client::endpoint(&a.running.local_addr.to_string());
    let mut client = burrow_daemon::client::Client::connect(&endpoint)
        .await
        .unwrap();
    let reply = client
        .request(
            json!({"type": paseo_client::routing::FLEET_AGENTS_REQUEST, "args": {}}),
            Some(Duration::from_secs(20)),
        )
        .await
        .unwrap();
    let old = (reply["result"]["agents"].as_array().unwrap().iter())
        .find(|x| x["id"] == builder.as_str())
        .cloned()
        .unwrap_or_else(|| panic!("{reply}"));
    assert!(old["updatedAt"].is_string(), "{old}");
    assert_eq!(old["host"], "example-b", "{old}");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_reads_and_waits_on_other_hosts_by_name_once_routing_is_on() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    let builder = b.agent(&cwd, "Builder").await;

    // Routing off: the fleet cannot be asked, and the error says so and
    // what to do, not merely "no agent matches".
    set_routing(addr, false).await;
    a.until_reach(Reach::Off).await;
    let refused = fleet_tool(&a, "get_agent_activity", "builder", json!({}))
        .await
        .unwrap_err();
    assert!(refused.contains("off in this fleet's Reef"), "{refused}");
    assert!(refused.contains("give the host"), "{refused}");

    // On: a turn for it, then the wait, by a prefix of its id: the answer
    // comes shaped as a local wait's, and says where it ran.
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    b.until_reach(Reach::On).await;
    (b.client)
        .request(json!({"type": "send_agent_message_request",
                        "agentId": builder, "text": "hello from the test",
                        "messageId": "msg-cli-test-1"}))
        .await
        .unwrap();
    let done = fleet_tool(&a, "wait_for_finish", &builder[..7], json!({}))
        .await
        .unwrap();
    assert_eq!(done["host"], "example-b", "{done}");
    assert_eq!(done["status"], "idle", "{done}");
    assert!(
        done["lastMessage"]
            .as_str()
            .unwrap_or("")
            .contains("hello from the test"),
        "the echo of the prompt: {done}"
    );

    // And the activity, read on the other host by the agent's name, any
    // case: its turn, as the agent tool shows it.
    let activity = fleet_tool(&a, "get_agent_activity", "BUILDER", json!({"limit": 10}))
        .await
        .unwrap();
    assert_eq!(activity["host"], "example-b", "{activity}");
    assert!(
        activity["content"]
            .as_str()
            .unwrap()
            .contains("hello from the test"),
        "{activity}"
    );

    // And the inspect's source: the fleet's list finds it by name, with its
    // host, and the snapshot is enough to show.
    let (listed, missing) = ls_fleet(&a).await.unwrap();
    assert!(missing.is_empty(), "{missing:?}");
    let found = burrow_daemon::commands::find(&listed, "builder").unwrap();
    assert_eq!(found["id"], builder, "{found}");
    assert_eq!(found["host"], "example-b", "{found}");
    let shown = burrow_daemon::commands::inspect(found);
    assert!(shown.contains("example-b"), "{shown}");
    // A name no host has is said so, fleet-wide.
    let absent = fleet_tool(&a, "get_agent_activity", "Nobody", json!({}))
        .await
        .unwrap_err();
    assert!(absent.contains("Nobody"), "{absent}");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

/// A second prompt between the same two agents, steered into the turn the
/// first one started or cutting it off, leaves the sender one notice for
/// that turn: not one per prompt, and not a "finished" for the cut-off turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_prompt_into_the_same_turn_is_one_notice() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let b = burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent(&cwd, "Builder").await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let send = |prompt: &'static str, behavior: &'static str| {
        let (a, sender, target) = (&a, sender.clone(), target.clone());
        async move {
            let args = json!({"agentId": target, "prompt": prompt,
                              "activeTurnBehavior": behavior});
            (a.tool(&sender, "send_agent_prompt", args).await).unwrap()
        }
    };
    // No second notice turns up a while after the first.
    let settled = |count: usize| {
        let (a, sender) = (&a, sender.clone());
        async move {
            let notices = a.until_notices(&sender, count).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let after = a.notices(&sender).await;
            assert_eq!(after.len(), count, "{after:?}");
            notices
        }
    };

    // Steered: one turn, one notice, with the steered reply. An agent's
    // prompt to an idle agent starts its turn (Paseo 0.19.1's steer).
    assert!(started(&send("slow work", "steer").await));
    assert_eq!(behavior(&send("more", "steer").await), "steer");
    let notices = settled(1).await;
    assert!(notices[0].contains("work steered:"), "{notices:?}");
    assert!(notices[0].contains("more"), "{notices:?}");
    assert_eq!(routes(&data), json!([]));

    // Cut off: the cut-off turn says nothing; the new one is told.
    assert!(started(&send("slow again", "steer").await));
    assert_eq!(behavior(&send("now", "interrupt").await), "interrupt");
    let notices = settled(2).await;
    assert!(marked(&notices[1], "echo: now").is_some(), "{notices:?}");
    assert_eq!(routes(&data), json!([]));

    // Queued while a turn runs, then a steer (0.2.2 review): the steer takes
    // what was queued before it into the turn with it, as Paseo's inbox
    // does, so there is one turn, with both, and it is told once.
    assert!(started(&send("slow third", "steer").await));
    assert_eq!(behavior(&send("queued", "queue").await), "queue");
    assert_eq!(behavior(&send("joined", "steer").await), "steer");
    let notices = settled(3).await;
    let both = &notices[2];
    assert!(both.contains("third steered:"), "{notices:?}");
    let (queued, joined) = (marked(both, "queued"), marked(both, "joined"));
    assert!(queued.is_some() && queued < joined, "{notices:?}");
    assert_eq!(routes(&data), json!([]));

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

/// The CLI takes the steer it was sent into its turn and says so; the
/// steer's text.
async fn steer_joins(cli: &mut Controller) -> String {
    let steer = cli.steer().await;
    cli.steered(&steer.message_id, SteerAnswer::Joined);
    steer.text
}

/// The test above with the target's CLI driven by hand, so each turn ends
/// when the test says rather than when a timer runs out: steered into the
/// turn, cutting it off, and queued while a turn runs that the next prompt
/// steers into, taking the queued one along. Each turn the sender is owed
/// is told once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_turn_is_one_notice_with_the_targets_cli_driven_by_hand() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let (b, mut sessions) = controlled_burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent_of("controlled", &cwd, "Builder", json!({})).await;
    let (reef, addr) = start_reef(&[&a, &b], &data).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let send = |prompt: &'static str, behavior: &'static str| {
        let (a, sender, target) = (&a, sender.clone(), target.clone());
        async move {
            let args = json!({"agentId": target, "prompt": prompt,
                              "activeTurnBehavior": behavior});
            (a.tool(&sender, "send_agent_prompt", args).await).unwrap()
        }
    };
    // Every route is done once its notice is told, and no other notice
    // turns up a while after.
    let settled = |count: usize| {
        let (a, sender, data) = (&a, sender.clone(), data.clone());
        async move {
            let notices = a.until_notices(&sender, count).await;
            timeout(WAIT, async {
                while routes(&data) != json!([]) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("every route done");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let after = a.notices(&sender).await;
            assert_eq!(after.len(), count, "{after:?}");
            notices
        }
    };

    // Steered: one turn, one notice, with the steered reply.
    assert!(started(&send("work", "steer").await));
    let mut cli = sessions.next().await;
    let turn = cli.prompt().await;
    assert!(turn.text.contains("work"), "{turn:?}");
    let turn = turn.turn_id;
    cli.started(&turn);
    // It is steered once the CLI says the message is in the turn.
    let (reply, steer) = tokio::join!(send("more", "steer"), steer_joins(&mut cli));
    assert_eq!(behavior(&reply), "steer");
    assert!(steer.contains("more"), "{steer}");
    cli.reply(&turn, "work, and more");
    cli.complete(&turn);
    let notices = settled(1).await;
    assert!(notices[0].contains("work, and more"), "{notices:?}");

    // Cut off: the cut-off turn says nothing; the new one is told.
    assert!(started(&send("again", "steer").await));
    let cut = cli.prompt().await.turn_id;
    cli.started(&cut);
    cli.reply(&cut, "half of again");
    let interrupting = send("now", "interrupt");
    let (reply, ()) = tokio::join!(interrupting, async {
        cli.interrupt().await;
        cli.canceled(&cut);
    });
    // The target answers at admission; the turn is cut off after.
    assert_eq!(behavior(&reply), "interrupt");
    let now = cli.prompt().await;
    assert!(now.text.contains("now"), "{now:?}");
    cli.started(&now.turn_id);
    cli.reply(&now.turn_id, "did now");
    cli.complete(&now.turn_id);
    let notices = settled(2).await;
    assert!(notices[1].contains("did now"), "{notices:?}");
    assert!(!notices[1].contains("half of again"), "{notices:?}");

    // Queued while a turn runs, then a steer: the steer takes what was
    // queued before it into the turn with it, so the CLI gets one steer with
    // both, in order, and that one turn is told once.
    assert!(started(&send("third", "steer").await));
    let third = cli.prompt().await.turn_id;
    cli.started(&third);
    assert_eq!(behavior(&send("queued", "queue").await), "queue");
    let (reply, steer) = tokio::join!(send("joined", "steer"), steer_joins(&mut cli));
    assert_eq!(behavior(&reply), "steer");
    let (queued, joined) = (marked(&steer, "queued"), marked(&steer, "joined"));
    assert!(queued.is_some() && queued < joined, "{steer}");
    cli.reply(&third, "third, with both");
    cli.complete(&third);
    let notices = settled(3).await;
    assert!(notices[2].contains("third, with both"), "{notices:?}");
    assert!(cli.try_command().is_none(), "the queued one started a turn");

    reef.stop();
    a.stop().await;
    b.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

/// A sender on one host, a target on another driven by hand, and Reef
/// between them with pause points the test can arm: for the notice races
/// of review-022b (B1, B5), on Paseo 0.19.1's rule for a child on another
/// host (a route the target's host took replaces the pair's earlier ones;
/// it tells how the target settles, once).
struct Routed {
    a: Burrow,
    b: Burrow,
    sessions: Sessions,
    sender: String,
    target: String,
    reef: reef::ReefHandle,
    barriers: burrow_protocol::barrier::Barriers,
    cwd: PathBuf,
    data: PathBuf,
}

async fn routed() -> Routed {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let (b, sessions) = controlled_burrow("example-b").await;
    let sender = a.agent(&cwd, "planner").await;
    let target = b.agent_of("controlled", &cwd, "Builder", json!({})).await;
    let barriers = burrow_protocol::barrier::Barriers::default();
    let (reef, addr) = start_reef_with(&[&a, &b], &data, barriers.clone()).await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    Routed {
        a,
        b,
        sessions,
        sender,
        target,
        reef,
        barriers,
        cwd,
        data,
    }
}

impl Routed {
    async fn send(&self, prompt: &str, behavior: &str) -> Value {
        let args = json!({"agentId": self.target, "prompt": prompt,
                          "activeTurnBehavior": behavior});
        (self.a.tool(&self.sender, "send_agent_prompt", args).await).unwrap()
    }

    /// Waits until a notice to the sender mentions `text`; all of them then.
    async fn told(&self, text: &str, what: &str) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let notices = self.a.notices(&self.sender).await;
            if notices.iter().any(|n| n.contains(text)) {
                return notices;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what}: no notice mentions {text:?} within 15 s; the sender was told {notices:#?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Once every route is done and a while has passed: how many notices
    /// mention `text`.
    async fn count_when_settled(&self, text: &str) -> (usize, Vec<String>) {
        timeout(WAIT, async {
            while routes(&self.data) != json!([]) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("every route done");
        tokio::time::sleep(Duration::from_millis(800)).await;
        let notices = self.a.notices(&self.sender).await;
        let count = notices.iter().filter(|n| n.contains(text)).count();
        (count, notices)
    }

    async fn stop(self) {
        self.reef.stop();
        self.a.stop().await;
        self.b.stop().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

async fn reached(gate: &burrow_protocol::barrier::Gate, point: &str) {
    timeout(Duration::from_secs(10), gate.reached())
        .await
        .unwrap_or_else(|_| panic!("Reef never got to {point}"));
}

/// B1, on Paseo's rule for an agent on another host: a route the target's
/// host took replaces the pair's earlier ones (`paseo-tools.ts:854-863`).
/// T runs with Q queued behind it, so Q's route replaces T's; the sender
/// steers into Q, and that route replaces Q's. The sender is told once,
/// when Q ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_turn_is_left_to_the_route_taken_after_it_through_reef() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    assert_eq!(behavior(&r.send("q", "queue").await), "queue");

    cli.reply(&t, "did t");
    cli.complete(&t);
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    let (reply, steer) = tokio::join!(r.send("more", "steer"), steer_joins(&mut cli));
    assert_eq!(behavior(&reply), "steer");
    assert!(steer.contains("more"), "{steer}");

    cli.reply(&q, "did q");
    cli.complete(&q);
    r.told("did q", "Q's notice").await;
    let (told, notices) = r.count_when_settled("did").await;
    assert_eq!(told, 1, "{notices:#?}");
    r.stop().await;
}

/// Gemini's M5 review 3, Grok's 1: an interrupt that never cuts the
/// running turn off (the CLI no longer reads its commands) leaves that
/// turn's notice to its sender. Reef used to drop the turn's route before
/// the interrupt landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_that_does_not_land_leaves_the_running_turns_notice() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.reply(&t, "did t");
    cli.close_commands();
    r.send("x", "interrupt").await;
    cli.complete(&t);
    r.told("did t", "T's result").await;
    r.stop().await;
}

/// Paseo's `decisions` (`index.ts:264-272`, `finish-subscriptions.test.ts:233`)
/// for a child on another host: T ends while the sender's next prompt Q is
/// on its way to the target, so T's route waits for Q's host's answer
/// before it tells T; Q is taken, its route replaces T's, and the sender
/// is told once, when Q ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turns_end_waits_for_the_next_prompts_answer() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);

    let gate = r.barriers.arm("route-answered");
    let queued = r.send("q", "queue");
    let held = async {
        reached(&gate, "route-answered").await;
        cli.reply(&t, "did t");
        cli.complete(&t);
        tokio::time::sleep(Duration::from_millis(800)).await;
        let notices = r.a.notices(&r.sender).await;
        assert_eq!(notices, Vec::<String>::new(), "told before Q was answered");
        gate.release();
    };
    let (reply, ()) = tokio::join!(queued, held);
    assert_eq!(behavior(&reply), "queue");
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    cli.reply(&q, "did q");
    cli.complete(&q);
    r.told("did q", "Q's end").await;
    let (told, notices) = r.count_when_settled("did").await;
    assert_eq!(told, 1, "{notices:#?}");
    r.stop().await;
}

/// Codex's M6 review 22: a routed prompt the target's user withdraws is not
/// an error. The route follows the target as a whole, as Paseo follows an
/// agent on another host, and tells how it settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawn_routed_prompt_is_not_told_as_an_error() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    let queued = r.send("q", "queue").await;
    assert_eq!(behavior(&queued), "queue");
    let message_id = queued["messageId"].clone();
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": r.target,
                          "messageId": message_id});
    let withdrawn = r.b.client.request(withdraw).await.unwrap();
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    cli.reply(&t, "did t");
    cli.complete(&t);
    let notices = r.told("did t", "the target settling").await;
    assert!(notices[0].contains("finished."), "{notices:#?}");
    let (errors, notices) = r.count_when_settled("errored").await;
    assert_eq!(errors, 0, "{notices:#?}");
    assert_eq!(notices.len(), 1, "{notices:#?}");
    r.stop().await;
}

/// Codex's M6 review 12: the sender's Burrow keeps its subscription to an
/// agent it prompted on another host, as Paseo keeps one with a `serverId`
/// (`paseo-tools.ts:736-750`): work its sender waits on, until the Reef's
/// notice ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sender_keeps_its_subscription_to_a_routed_target_until_told() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    let records = r.a.daemon.finish.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].caller_agent_id, r.sender);
    assert_eq!(records[0].child_agent_id, r.target);
    let server = r.b.daemon.config.server_id.clone();
    assert_eq!(records[0].server_id.as_deref(), Some(server.as_str()));
    cli.reply(&t, "did t");
    cli.complete(&t);
    r.told("did t", "T's end").await;
    timeout(WAIT, async {
        while !r.a.daemon.finish.records().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the subscription ends with its notice");
    r.stop().await;
}

/// B5a: a queued prompt Q starts, and the sender cuts it off. The cut-off
/// Q is not told: the interrupting prompt's route replaced Q's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_turn_that_is_cut_off_is_not_told_as_finished() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    assert_eq!(behavior(&r.send("q", "queue").await), "queue");
    cli.reply(&t, "did t");
    cli.complete(&t);
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    cli.reply(&q, "half of q");

    let interrupting = r.send("x", "interrupt");
    let (reply, ()) = tokio::join!(interrupting, async {
        cli.interrupt().await;
        cli.canceled(&q);
    });
    assert_eq!(behavior(&reply), "interrupt");
    let x = cli.prompt().await.turn_id;
    cli.started(&x);
    cli.reply(&x, "did x");
    cli.complete(&x);
    r.told("did x", "X's result").await;
    let (cut, notices) = r.count_when_settled("half of q").await;
    assert_eq!(cut, 0, "the cut-off Q was told: {notices:#?}");
    assert_eq!(notices.len(), 1, "{notices:#?}");
    r.stop().await;
}

/// B5b: the sender steers into a queued prompt's turn Q, so two routes
/// follow Q; Q asks a question. The sender is told of it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_in_a_turn_two_routes_follow_is_told_once() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    assert_eq!(behavior(&r.send("q", "queue").await), "queue");
    cli.reply(&t, "did t");
    cli.complete(&t);
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    let (reply, steer) = tokio::join!(r.send("more", "steer"), steer_joins(&mut cli));
    assert_eq!(behavior(&reply), "steer");
    assert!(steer.contains("more"), "{steer}");

    cli.ask(
        "q1",
        json!({"id": "q1", "kind": "question", "name": "AskUserQuestion",
               "title": "Which colour?", "input": {"questions": [{"question": "Which colour?"}]}}),
    );
    r.told("Which colour?", "the question").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let notices = r.a.notices(&r.sender).await;
    let asked = notices
        .iter()
        .filter(|n| n.contains("Which colour?"))
        .count();
    assert_eq!(
        asked, 1,
        "the question was told {asked} times: {notices:#?}"
    );
    r.stop().await;
}

/// Codex's M6c review 13: a turn that asked for a permission Reef told, and
/// was then answered and cut off while Reef waited to ask again, is told as
/// canceled: Reef asks of that turn, not of the target as a whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_cut_off_after_its_question_was_told_is_told_canceled() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.ask(
        "q1",
        json!({"id": "q1", "kind": "tool", "name": "Bash", "input": {"command": "ls"}}),
    );
    r.told("needs permission", "the question").await;
    let deny = json!({"behavior": "deny", "message": "no"});
    burrow_daemon::agents::respond_permission(&r.b.daemon, &r.target, "q1", deny).unwrap();
    cli.reply(&t, "half done");
    cli.canceled(&t);
    let notices = r.told("was canceled", "the cut").await;
    let finished = notices.iter().any(|n| n.contains("finished."));
    assert!(!finished, "{notices:#?}");
    r.stop().await;
}

/// Gemini's M7 review 14: a turn that asked for a permission Reef told is
/// replaced by a prompt of the target's user. The target runs on: Reef
/// follows it, and tells how it settles, not that the turn was canceled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_replaced_after_its_question_was_told_is_followed_on() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.ask(
        "q1",
        json!({"id": "q1", "kind": "tool", "name": "Bash", "input": {"command": "ls"}}),
    );
    r.told("needs permission", "the question").await;
    let person = json!({"type": "send_agent_message_request", "agentId": r.target,
                        "text": "p2", "messageId": "person-2", "activeTurnBehavior": "interrupt"});
    let (sent, ()) = tokio::join!(r.b.client.request(person), async {
        cli.interrupt().await;
        cli.canceled(&t);
    });
    sent.unwrap();
    let p2 = cli.prompt().await.turn_id;
    cli.started(&p2);
    tokio::time::sleep(Duration::from_millis(800)).await;
    cli.reply(&p2, "did p2");
    cli.complete(&p2);
    let notices = r.told("did p2", "how the target settled").await;
    let canceled = notices.iter().any(|n| n.contains("was canceled"));
    assert!(!canceled, "{notices:#?}");
    r.stop().await;
}

/// Codex's M7 review 18: Reef keeps the turn that asked for a permission it
/// told. Stopped, it finds that turn canceled and another running when it
/// starts again, and tells the turn's end, not the other's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_turn_that_asked_is_followed_across_a_restart() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.ask(
        "q1",
        json!({"id": "q1", "kind": "tool", "name": "Bash", "input": {"command": "ls"}}),
    );
    r.told("needs permission", "the question").await;
    timeout(WAIT, async {
        while routes(&r.data)[0]["asking"].is_null() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the asking turn kept");
    r.reef.stop();
    let cancel = json!({"type": "cancel_agent_request", "agentId": r.target});
    let (canceled, ()) = tokio::join!(r.b.client.request(cancel), async {
        cli.interrupt().await;
        cli.canceled(&t);
    });
    canceled.unwrap();
    let person = json!({"type": "send_agent_message_request", "agentId": r.target,
                        "text": "p2", "messageId": "person-2", "activeTurnBehavior": "interrupt"});
    r.b.client.request(person).await.unwrap();
    let p2 = cli.prompt().await.turn_id;
    cli.started(&p2);
    let (reef, addr) = start_reef_with(&[&r.a, &r.b], &r.data, r.barriers.clone()).await;
    r.reef = reef;
    set_routing(addr, true).await;
    let notices = r.told("was canceled", "the turn that asked").await;
    cli.reply(&p2, "did p2");
    cli.complete(&p2);
    tokio::time::sleep(Duration::from_millis(800)).await;
    let notices = [notices, r.a.notices(&r.sender).await].concat();
    let other = notices.iter().any(|n| n.contains("did p2"));
    assert!(!other, "{notices:#?}");
    r.stop().await;
}

/// Codex's M7b review 14: the turn that asked is on disk before its
/// question reaches the sender, so a stop right after asks of that turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_turn_that_asked_is_kept_before_its_question_is_told() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    let delivered = r.barriers.arm("notice-delivered");
    cli.ask(
        "q1",
        json!({"id": "q1", "kind": "tool", "name": "Bash", "input": {"command": "ls"}}),
    );
    reached(&delivered, "notice-delivered").await;
    let kept = routes(&r.data)[0]["asking"].clone();
    delivered.release();
    assert_eq!(kept, json!(t), "{}", routes(&r.data));
    r.stop().await;
}

/// B5c: a steer joins Q and R waits behind it, so R's route replaces the
/// others. Q's end is not told; R's is, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_a_newer_route_was_taken_behind_is_not_told() {
    let mut r = routed().await;
    assert!(started(&r.send("t", "steer").await));
    let mut cli = r.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    assert_eq!(behavior(&r.send("q", "queue").await), "queue");
    cli.reply(&t, "did t");
    cli.complete(&t);
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    let (reply, steer) = tokio::join!(r.send("more", "steer"), steer_joins(&mut cli));
    assert_eq!(behavior(&reply), "steer");
    assert!(steer.contains("more"), "{steer}");
    assert_eq!(behavior(&r.send("r", "queue").await), "queue");

    cli.reply(&q, "did q");
    cli.complete(&q);
    let next = cli.prompt().await.turn_id;
    cli.started(&next);
    cli.reply(&next, "did r");
    cli.complete(&next);
    r.told("did r", "R's result").await;
    let (told, notices) = r.count_when_settled("did").await;
    assert_eq!(told, 1, "{notices:#?}");
    r.stop().await;
}

/// A host that has dropped is not an empty directory: a routed send says it
/// is offline or reconnecting, and names it, instead of "not found".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_send_names_a_disconnected_host_instead_of_not_found() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let halt = FakeDaemon::start("srv_halt").await.unwrap();
    reef::fake::seed(&halt, "h");
    let hosts = vec![
        fleet::HostConfig {
            id: reef::config::host_id("example-a"),
            name: "example-a".into(),
            endpoint: Some(a.running.local_addr.to_string()),
            password: None,
            disabled: false,
        },
        fleet::HostConfig {
            id: reef::config::host_id("halt"),
            name: "halt".into(),
            endpoint: Some(halt.endpoint()),
            password: None,
            disabled: false,
        },
    ];
    let mut config = ReefConfig::new(
        hosts,
        "cid_reef_routing",
        vec![Device {
            name: "test phone".into(),
            token: TOKEN.into(),
        }],
    );
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.data_dir = Some(data.clone());
    let reef = reef::start(config).await.unwrap();
    let addr = reef.addr;

    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("halt's agents are loaded", |p| {
            p.keys("all").iter().any(|key| key.starts_with("halt/"))
        })
        .await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let sender = a.agent(&cwd, "planner").await;
    phone
        .until("the sender is listed", |p| {
            p.keys("all")
                .iter()
                .any(|key| key.starts_with("example-a/"))
        })
        .await;

    // Every host is up and loaded: an agent nobody has is not found.
    let missing = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": "agt_missing", "prompt": "x"}),
        )
        .await
        .unwrap_err();
    assert!(
        missing.contains("not found on this host or any other"),
        "{missing}"
    );

    halt.disconnect();
    phone
        .until("halt is down", |p| {
            (p.hosts.as_array().into_iter().flatten())
                .any(|host| host["name"] == "halt" && host["state"] != "online")
        })
        .await;
    let down = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": "agt_missing", "prompt": "again"}),
        )
        .await
        .unwrap_err();
    assert!(down.contains("offline or reconnecting (halt)"), "{down}");
    assert!(down.contains("try again shortly"), "{down}");
    assert!(
        !down.contains("not found on this host or any other"),
        "{down}"
    );

    reef.stop();
    a.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}

fn fetches(daemon: &FakeDaemon) -> usize {
    (daemon.requests().iter())
        .filter(|kind| *kind == "fetch_agent_request")
        .count()
}

/// A full id the directory has not heard is asked of each connected host
/// (`fetch_agent_request`) before Reef says it is missing. A prefix is not,
/// and a host that does not answer in time is named, not treated as empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_id_missing_from_the_directory_is_asked_of_each_connected_host() {
    let (cwd, data) = (scratch("cwd"), scratch("data"));
    let a = burrow("example-a").await;
    let halt = FakeDaemon::start("srv_halt").await.unwrap();
    reef::fake::seed(&halt, "h");
    let hosts = vec![
        fleet::HostConfig {
            id: reef::config::host_id("example-a"),
            name: "example-a".into(),
            endpoint: Some(a.running.local_addr.to_string()),
            password: None,
            disabled: false,
        },
        fleet::HostConfig {
            id: reef::config::host_id("halt"),
            name: "halt".into(),
            endpoint: Some(halt.endpoint()),
            password: None,
            disabled: false,
        },
    ];
    let mut config = ReefConfig::new(
        hosts,
        "cid_reef_routing",
        vec![Device {
            name: "test phone".into(),
            token: TOKEN.into(),
        }],
    );
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.data_dir = Some(data.clone());
    let reef = reef::start(config).await.unwrap();
    let addr = reef.addr;

    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("halt's agents are loaded", |p| {
            p.keys("all").iter().any(|key| key.starts_with("halt/"))
        })
        .await;
    set_routing(addr, true).await;
    a.until_reach(Reach::On).await;
    let sender = a.agent(&cwd, "planner").await;
    phone
        .until("the sender is listed", |p| {
            p.keys("all")
                .iter()
                .any(|key| key.starts_with("example-a/"))
        })
        .await;

    // halt runs Paseo's own daemon: it takes prompts, so it is reachable,
    // and its note says which of the other tools need a Burrow there.
    let hosts = a.tool(&sender, "list_hosts", json!({})).await.unwrap();
    let paseo = (hosts["hosts"].as_array().unwrap().iter())
        .find(|host| host["label"] == "halt")
        .unwrap_or_else(|| panic!("halt is listed: {hosts}"));
    assert_eq!(paseo["reachable"], true, "{hosts}");
    assert_eq!(paseo["daemon"], "paseo", "{hosts}");
    assert_eq!(paseo["tools"], false, "{hosts}");
    let note = paseo["note"].as_str().unwrap_or_default();
    assert!(note.starts_with("It runs Paseo's daemon"), "{note}");
    assert!(
        note.contains("send_agent_prompt reaches its agents"),
        "{note}"
    );

    // In the directory already: no ask of the hosts.
    let listed = burrow_daemon::ids::agent_id();
    halt.upsert_agent(reef::fake::agent(
        &listed,
        "wks_h_1",
        "Listed",
        "2026-10-17T09:58:00.000Z",
        json!({}),
    ));
    phone
        .until("the pushed agent is listed", |p| {
            p.keys("all")
                .iter()
                .any(|key| key == &format!("halt/{listed}"))
        })
        .await;
    let before = fetches(&halt);
    let sent = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": listed, "prompt": "you are listed", "notifyOnFinish": false}),
        )
        .await
        .unwrap();
    assert_eq!(sent["target"]["agentId"], listed.as_str(), "{sent}");
    assert_eq!(sent["target"]["host"], "halt", "{sent}");
    assert_eq!(fetches(&halt), before, "a directory hit asks no host");

    // On the host, and not in the directory: the push was held back.
    let quiet = burrow_daemon::ids::agent_id();
    halt.keep_agent(reef::fake::agent(
        &quiet,
        "wks_h_1",
        "Quiet",
        "2026-10-17T09:59:00.000Z",
        json!({}),
    ));
    assert!(
        !phone.keys("all").iter().any(|key| key.ends_with(&quiet)),
        "the directory already had {quiet}"
    );
    let before = fetches(&halt);
    let status = a
        .tool(&sender, "get_agent_status", json!({"agentId": quiet}))
        .await
        .unwrap_err();
    assert!(
        !status.contains("not found on this host or any other"),
        "{status}"
    );
    // Not "cannot be asked now": Paseo's daemon never answers this, and
    // the refusal says what does reach its agents.
    assert!(
        status.contains("runs Paseo's daemon, not Burrow"),
        "{status}"
    );
    assert!(status.contains("send_agent_prompt reaches"), "{status}");
    assert!(!status.contains("cannot be asked now"), "{status}");
    assert_eq!(fetches(&halt), before + 1, "the tool path asks the host");
    let sent = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": quiet, "prompt": "hello from across", "notifyOnFinish": false}),
        )
        .await
        .unwrap();
    assert_eq!(sent["target"]["agentId"], quiet.as_str(), "{sent}");
    assert_eq!(sent["target"]["title"], "Quiet", "{sent}");
    assert_eq!(sent["target"]["host"], "halt", "{sent}");
    assert_eq!(fetches(&halt), before + 2, "the send asks the host too");
    assert!(
        halt.writes().iter().any(|wrote| {
            wrote["type"] == "send_agent_message_request"
                && wrote["agentId"] == quiet
                && wrote["text"] == "hello from across"
        }),
        "the prompt was not delivered: {:?}",
        halt.writes()
    );

    // Nobody has this id. Every host answered, so it is not found.
    let missing = burrow_daemon::ids::agent_id();
    let before = fetches(&halt);
    let gone = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": missing, "prompt": "x", "notifyOnFinish": false}),
        )
        .await
        .unwrap_err();
    assert!(
        gone.contains("not found on this host or any other"),
        "{gone}"
    );
    assert_eq!(fetches(&halt), before + 1, "a full-id miss still asks");

    // A prefix is today's lookup: the directory, and no ask.
    let before = fetches(&halt);
    let prefix = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": "not-a-uuid-prefix", "prompt": "x", "notifyOnFinish": false}),
        )
        .await
        .unwrap_err();
    assert!(
        prefix.contains("not found on this host or any other"),
        "{prefix}"
    );
    assert_eq!(
        fetches(&halt),
        before,
        "a prefix miss does not ask the hosts"
    );

    // One host does not answer the ask. That is offline, and it is named.
    halt.hold_agent_fetches(true);
    let slow = burrow_daemon::ids::agent_id();
    let stalled = a
        .tool(
            &sender,
            "send_agent_prompt",
            json!({"agentId": slow, "prompt": "x", "notifyOnFinish": false}),
        )
        .await
        .unwrap_err();
    assert!(
        stalled.contains("offline or reconnecting (halt)"),
        "{stalled}"
    );
    assert!(stalled.contains("try again shortly"), "{stalled}");
    assert!(
        !stalled.contains("not found on this host or any other"),
        "{stalled}"
    );

    reef.stop();
    a.stop().await;
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&data);
}
