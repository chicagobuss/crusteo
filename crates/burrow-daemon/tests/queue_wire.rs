//! The host queue on the wire, as Paseo 0.19.1's app and CLI use it
//! (`crusteo/design-030-northstar.md` M4): `agent.queue.sync` and the
//! `agent.queue.update` a client sees for each admission, withdrawal,
//! promotion and dispatch; `agent.queue.withdraw` and `agent.queue.promote`
//! and their answers; and the receipt a send gets at admission, for a
//! person and for an agent, and what a client from before the behaviours
//! gets. The agent's CLI is driven by hand.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_provider::SteerAnswer;
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const WITHIN: Option<Duration> = Some(WAIT);

/// A socket said hello to as Paseo 0.19.1's app does: it reads receipts at
/// admission (`agent_active_turn_behaviors`). What the daemon pushes is
/// kept until a test asks for it.
struct Wire {
    ws: Ws,
    pushed: VecDeque<Value>,
    next: u64,
}

impl Wire {
    async fn connect(running: &Running) -> Wire {
        let capabilities =
            json!({"owned_subscriptions": true, "agent_active_turn_behaviors": true});
        Wire::connect_with(running, capabilities).await
    }

    /// A socket said hello to with `capabilities`.
    async fn connect_with(running: &Running, capabilities: Value) -> Wire {
        let (mut ws, _) = connect_async(running.url().as_str())
            .await
            .expect("connect");
        let hello = json!({
            "type": "hello", "clientId": format!("cid_queue_{}", uuid::Uuid::new_v4()),
            "clientType": "browser", "protocolVersion": 1, "appVersion": "queue-test",
            "capabilities": capabilities,
        });
        ws.send(Message::text(hello.to_string())).await.unwrap();
        let mut wire = Wire {
            ws,
            pushed: VecDeque::new(),
            next: 0,
        };
        let info = wire.frame().await;
        assert_eq!(info["payload"]["status"], "server_info", "{info}");
        wire
    }

    /// The next session message.
    async fn frame(&mut self) -> Value {
        loop {
            let frame = timeout(WAIT, self.ws.next())
                .await
                .expect("a frame in time")
                .expect("open")
                .expect("ok");
            if let Message::Text(text) = frame {
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                return value["message"].clone();
            }
        }
    }

    /// Sends `message` and returns its reply's payload, keeping whatever
    /// else came first.
    async fn request(&mut self, mut message: Value) -> Value {
        self.next += 1;
        let id = format!("q-{}", self.next);
        message["requestId"] = id.clone().into();
        let frame = json!({"type": "session", "message": message}).to_string();
        self.ws.send(Message::text(frame)).await.unwrap();
        loop {
            let message = self.frame().await;
            if message["payload"]["requestId"] == id.as_str() {
                assert_ne!(message["type"], "rpc_error", "{message}");
                return message["payload"].clone();
            }
            self.pushed.push_back(message);
        }
    }

    /// The next `agent.queue.update` of `subscription`.
    async fn update(&mut self, subscription: &Value) -> Value {
        let mine = |m: &Value| {
            m["type"] == "agent.queue.update" && m["payload"]["subscriptionId"] == *subscription
        };
        if let Some(at) = self.pushed.iter().position(mine) {
            return self.pushed.remove(at).unwrap()["payload"].clone();
        }
        loop {
            let message = self.frame().await;
            if mine(&message) {
                return message["payload"].clone();
            }
            self.pushed.push_back(message);
        }
    }

    /// Updates of `subscription` until `done` holds for one: all of them.
    async fn updates_until(
        &mut self,
        subscription: &Value,
        done: impl Fn(&Value) -> bool,
    ) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let update = self.update(subscription).await;
            let finished = done(&update);
            seen.push(update);
            if finished {
                return seen;
            }
        }
    }
}

struct Harness {
    running: Running,
    cwd: std::path::PathBuf,
    steerable: Sessions,
}

async fn harness() -> Harness {
    harness_with(None, None).await
}

/// A daemon whose inboxes keep a quiet window of `quiet`, if given, and
/// that saves to `home`, if given.
async fn harness_with(quiet: Option<Duration>, home: Option<&std::path::Path>) -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-queue-wire-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let mut config = Config::ephemeral();
    if let Some(quiet) = quiet {
        config.timing.inbox_quiet = quiet;
        config.timing.inbox_cap = quiet * 5;
    }
    config.home = home.map(std::path::Path::to_path_buf);
    let daemon = Daemon::open(config).expect("open");
    let (controlled, steerable) = ControlledProvider::new("controlled");
    daemon.agents.register(Arc::new(controlled));
    let running = start(daemon).await.expect("start");
    Harness {
        running,
        cwd,
        steerable,
    }
}

impl Harness {
    /// A client as Burrow's own commands are.
    async fn old_client(&self) -> Client {
        Client::connect(&self.running.local_addr.to_string())
            .await
            .expect("connect")
    }

    /// The same request on a connection of its own, for one whose answer
    /// comes only after something the test still has to do.
    fn aside(&self, request: Value) -> tokio::task::JoinHandle<Value> {
        let address = self.running.local_addr.to_string();
        tokio::spawn(async move {
            let mut client = Client::connect(&address).await.expect("connect");
            let reply = client.request(request, WITHIN).await.expect("answer");
            client.close().await;
            reply
        })
    }

    async fn create(&self) -> String {
        let mut client = self.old_client().await;
        let created = client
            .request(
                json!({"type": "agent.create.request", "labels": {},
                       "config": {"provider": "controlled", "cwd": self.cwd.to_string_lossy()}}),
                WITHIN,
            )
            .await
            .expect("create");
        client.close().await;
        created["agent"]["id"].as_str().unwrap().to_string()
    }

    /// An agent with a CLI and a running turn a person started.
    async fn running_turn(&mut self) -> (String, Controller, String) {
        let agent = self.create().await;
        let first = self.aside(person(&agent, "t"));
        let mut cli = self.steerable.next().await;
        let turn = cli.prompt().await.turn_id;
        cli.started(&turn);
        assert_eq!(first.await.unwrap()["accepted"], true);
        (agent, cli, turn)
    }

    async fn stop(self) {
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

fn person(agent: &str, text: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": uuid::Uuid::new_v4().to_string()})
}

fn person_queued(agent: &str, text: &str) -> Value {
    let mut message = person(agent, text);
    message["activeTurnBehavior"] = "queue".into();
    message
}

fn from_agent(agent: &str, text: &str, behavior: &str) -> Value {
    let mut message = person(agent, text);
    message["sourceAgentId"] = "agent-sender".into();
    message["activeTurnBehavior"] = behavior.into();
    message
}

/// Another agent's message that asks for no behaviour.
fn from_agent_unset(agent: &str, text: &str) -> Value {
    let mut message = person(agent, text);
    message["sourceAgentId"] = "agent-sender".into();
    message
}

fn sync(agent: &str) -> Value {
    json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}, "subscribe": {}})
}

fn withdraw(agent: &str, message_id: &Value) -> Value {
    json!({"type": "agent.queue.withdraw.request", "agentId": agent, "messageId": message_id})
}

fn promote(agent: &str, message_id: &Value, behavior: &str) -> Value {
    json!({"type": "agent.queue.promote.request", "agentId": agent, "messageId": message_id,
           "activeTurnBehavior": behavior})
}

fn ids(items: &Value) -> Vec<String> {
    (items.as_array().unwrap().iter())
        .map(|item| item["value"]["id"].as_str().unwrap().to_string())
        .collect()
}

/// Paseo 0.19.1's queue track against Burrow: a client subscribes to an
/// agent's queue, and sees each message admitted, withdrawn (Cancel),
/// promoted (Send now) and dispatched, each as one `agent.queue.update`
/// whose `prevSeq` is the last sequence it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_sees_the_queue_change_with_each_admission_withdrawal_promotion_and_dispatch() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;

    let synced = wire.request(sync(&agent)).await;
    assert_eq!(synced["error"], Value::Null, "{synced}");
    let subscription = synced["subscriptionId"].clone();
    assert!(subscription.is_string(), "{synced}");
    assert_eq!(synced["sync"]["mode"], "snapshot");
    assert_eq!(synced["sync"]["reason"], "no_cursor");
    assert_eq!(
        synced["snapshot"],
        json!({"items": [], "meta": {"held": false}})
    );
    let mut head = synced["sync"]["headSeq"].as_u64().unwrap();
    let epoch = synced["sync"]["epoch"].clone();

    // Admission: one update each, the message as the queue has it.
    let first = from_agent(&agent, "first", "queue");
    let first_id = first["messageId"].clone();
    wire.request(first).await;
    let admitted = wire.update(&subscription).await;
    assert_eq!(admitted["epoch"], epoch);
    assert_eq!(admitted["prevSeq"], head, "{admitted}");
    let item = &admitted["event"]["upserts"][0]["value"];
    assert_eq!(item["id"], first_id);
    assert_eq!(item["text"], "first");
    assert_eq!(item["state"], "queued");
    assert_eq!(item["held"], false);
    assert_eq!(
        item["sender"],
        json!({"kind": "agent_message", "agentId": "agent-sender"})
    );
    head = admitted["seq"].as_u64().unwrap();

    let second = person_queued(&agent, "second");
    let second_id = second["messageId"].clone();
    wire.request(second).await;
    let admitted = wire.update(&subscription).await;
    assert_eq!(admitted["prevSeq"], head);
    let item = &admitted["event"]["upserts"][0]["value"];
    assert_eq!(item["id"], second_id);
    assert_eq!(item["sender"], json!({"kind": "user"}));
    assert!(item["seq"].as_u64().unwrap() > 0);

    // Cancel: the message comes back, and leaves the queue.
    let withdrawn = wire.request(withdraw(&agent, &first_id)).await;
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    assert_eq!(withdrawn["item"]["id"], first_id);
    assert_eq!(withdrawn["item"]["text"], "first");
    assert_eq!(withdrawn["reason"], Value::Null);
    assert_eq!(withdrawn["error"], Value::Null);
    let removed = wire.update(&subscription).await;
    assert_eq!(removed["event"]["removals"][0]["id"], first_id, "{removed}");
    // Not there any more.
    let again = wire.request(withdraw(&agent, &first_id)).await;
    assert_eq!(again["withdrawn"], false);
    assert_eq!(again["item"], Value::Null);
    assert_eq!(again["reason"], "not_found");

    // Send now: the message steers the running turn. While the CLI has it,
    // it can no longer be withdrawn; once the CLI took it, it leaves.
    let promoted = wire.request(promote(&agent, &second_id, "steer")).await;
    assert_eq!(promoted["promoted"], true, "{promoted}");
    assert_eq!(promoted["reason"], Value::Null);
    let steering = cli.steer().await;
    assert!(steering.text.contains("second"), "{steering:?}");
    let dispatching = wire
        .updates_until(&subscription, |u| {
            u["event"]["upserts"][0]["value"]["state"] == "dispatching"
        })
        .await;
    assert!(!dispatching.is_empty());
    let busy = wire.request(withdraw(&agent, &second_id)).await;
    assert_eq!(busy["withdrawn"], false, "{busy}");
    assert_eq!(busy["reason"], "already_dispatching");
    cli.steered(&steering.message_id, SteerAnswer::Joined);
    wire.updates_until(&subscription, |u| {
        u["event"]["removals"][0]["id"] == second_id
    })
    .await;
    let missing = wire.request(promote(&agent, &second_id, "interrupt")).await;
    assert_eq!(missing["promoted"], false);
    assert_eq!(missing["reason"], "not_found");

    // A dispatch at the turn's end: queued, then gone once the CLI has it.
    let third = from_agent(&agent, "third", "queue");
    let third_id = third["messageId"].clone();
    wire.request(third).await;
    let admitted = wire.update(&subscription).await;
    assert_eq!(admitted["event"]["upserts"][0]["value"]["id"], third_id);
    cli.complete(&turn);
    let next = cli.prompt().await;
    assert!(next.text.contains("third"), "{next:?}");
    cli.started(&next.turn_id);
    let updates = wire
        .updates_until(&subscription, |u| {
            u["event"]["removals"][0]["id"] == third_id
        })
        .await;
    // Each update follows the one before it.
    for pair in updates.windows(2) {
        assert_eq!(pair[1]["prevSeq"], pair[0]["seq"], "{updates:?}");
    }

    // An unknown agent is the response's error.
    let unknown = wire.request(sync("no-such-agent")).await;
    assert!(unknown["error"].is_string(), "{unknown}");
    assert!(unknown.get("subscriptionId").is_none(), "{unknown}");
    h.stop().await;
}

/// Gemini's M4 review, finding 6: a message from an agent on another host
/// (`sourceAgentServerId`) names that host, and is not given the title of
/// an agent here that goes by the same id (`session.ts:10220-10226` at
/// v0.19.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_from_another_hosts_agent_names_its_host() {
    let mut h = harness().await;
    let (agent, _cli, _turn) = h.running_turn().await;
    let twin = h.create().await;
    let mut old = h.old_client().await;
    let rename = json!({"type": "update_agent_request", "agentId": twin, "name": "Local twin"});
    old.request(rename, WITHIN).await.expect("renamed");
    let mut wire = Wire::connect(&h.running).await;
    let subscription = wire.request(sync(&agent)).await["subscriptionId"].clone();

    let mut message = from_agent(&agent, "from afar", "queue");
    message["sourceAgentId"] = twin.clone().into();
    message["sourceAgentServerId"] = "srv-elsewhere".into();
    assert_eq!(wire.request(message).await["accepted"], true);
    let admitted = wire.update(&subscription).await;
    assert_eq!(
        admitted["event"]["upserts"][0]["value"]["sender"],
        json!({"kind": "agent_message", "agentId": twin, "serverId": "srv-elsewhere"})
    );
    old.close().await;
    h.stop().await;
}

/// Gemini's M4 review, finding 7, and Grok's, finding 4: a message is kept
/// as it was sent, whitespace included; only its marker's body drops the
/// leading whitespace, and `length` counts what is left
/// (`formatAgentMessage`, `envelope.ts:121-129` at v0.19.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_is_kept_as_it_was_sent() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;
    let subscription = wire.request(sync(&agent)).await["subscriptionId"].clone();
    let text = "  indented\nDone.\n";
    wire.request(from_agent(&agent, text, "queue")).await;
    let admitted = wire.update(&subscription).await;
    assert_eq!(admitted["event"]["upserts"][0]["value"]["text"], text);
    cli.complete(&turn);
    let next = cli.prompt().await;
    assert!(
        next.text
            .starts_with("indented\nDone.\n\n\n<paseo-message kind=\"agent-message\""),
        "{next:?}"
    );
    assert!(next.text.ends_with(" length=\"15\"/>"), "{next:?}");
    h.stop().await;
}

/// Gemini's M4 review, finding 8: the queue requests refuse an unknown and
/// an archived agent with Paseo's words (`resolveVisibleAgent`,
/// `session.ts:9732-9744` at v0.19.1), and open no subscription.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archived_or_unknown_agents_queue_is_refused() {
    let h = harness().await;
    let agent = h.create().await;
    let mut old = h.old_client().await;
    let archive = json!({"type": "archive_agent_request", "agentId": agent});
    old.request(archive, WITHIN).await.expect("archived");
    let mut wire = Wire::connect(&h.running).await;

    let archived = format!("Agent is archived: {agent}");
    let synced = wire.request(sync(&agent)).await;
    assert_eq!(synced["error"], archived, "{synced}");
    assert!(synced.get("subscriptionId").is_none(), "{synced}");
    let withdrawn = wire.request(withdraw(&agent, &json!("m1"))).await;
    assert_eq!(withdrawn["error"], archived);
    assert_eq!(withdrawn["reason"], Value::Null, "{withdrawn}");
    let promoted = wire.request(promote(&agent, &json!("m1"), "steer")).await;
    assert_eq!(promoted["error"], archived);

    let unknown = wire.request(sync("no-such-agent")).await;
    let refused = "Unknown agent 'no-such-agent'";
    assert_eq!(unknown["error"], refused, "{unknown}");

    // Gemini's M4 review, finding 9: a subscription id the client chose is
    // the sync response's error, not an rpc_error (`handleSyncRequest`).
    let live = h.create().await;
    let mut chosen = sync(&live);
    chosen["subscribe"] = json!({"subscriptionId": "mine"});
    let answer = wire.request(chosen).await;
    assert_eq!(answer["error"], "Subscription IDs are assigned by the host");
    assert!(answer.get("subscriptionId").is_none(), "{answer}");
    old.close().await;
    h.stop().await;
}

/// Grok's M4 review, finding 3: a schedule's firing starts its run
/// directly, as Paseo's `schedule/service.ts:1012-1032` does: it is never
/// an entry of the agent's queue, so a client watching the queue sees
/// nothing of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedules_firing_is_not_a_queue_entry() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    cli.complete(&turn);
    let mut old = h.old_client().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let fetch = json!({"type": "fetch_agent_request", "agentId": agent});
    while old.request(fetch.clone(), WITHIN).await.unwrap()["agent"]["status"] != "idle" {
        assert!(tokio::time::Instant::now() < deadline, "never idle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut wire = Wire::connect(&h.running).await;
    let subscription = wire.request(sync(&agent)).await["subscriptionId"].clone();
    let create = json!({"type": "schedule/create", "prompt": "Check the build",
        "name": "watch", "cadence": {"type": "cron", "expression": "*/5 * * * *"},
        "target": {"type": "agent", "agentId": agent}, "runOnCreate": true});
    old.request(create, WITHIN).await.expect("scheduled");
    let fired = cli.prompt().await;
    assert!(fired.text.contains("kind=\"schedule\""), "{fired:?}");
    cli.started(&fired.turn_id);
    cli.complete(&fired.turn_id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let read = wire
        .request(json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}}))
        .await;
    let updates: Vec<&Value> = (wire.pushed.iter())
        .filter(|m| m["payload"]["subscriptionId"] == subscription)
        .collect();
    assert!(updates.is_empty(), "the firing was queued: {updates:?}");
    assert_eq!(ids(&read["snapshot"]["items"]).len(), 0, "{read}");
    old.close().await;
    h.stop().await;
}

/// A Stop holds the queue, and the client sees `meta: {held: true}`, each
/// entry held; Send now releases it (`promote`, `delivery.ts:1449-1467` at
/// v0.19.1), and the message goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_queue_is_shown_held_and_send_now_releases_it() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;
    let synced = wire.request(sync(&agent)).await;
    let subscription = synced["subscriptionId"].clone();
    let report = from_agent(&agent, "the report", "queue");
    let report_id = report["messageId"].clone();
    wire.request(report).await;
    wire.update(&subscription).await;

    let stop = h.aside(json!({"type": "cancel_agent_request", "agentId": agent}));
    assert_eq!(cli.interrupt().await.as_deref(), Some(turn.as_str()));
    cli.canceled(&turn);
    stop.await.unwrap();
    let held = wire
        .updates_until(&subscription, |u| u["event"]["meta"]["held"] == true)
        .await;
    let last = held.last().unwrap();
    assert_eq!(
        last["event"]["upserts"][0]["value"]["held"], true,
        "{held:?}"
    );
    let read = wire
        .request(json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}}))
        .await;
    assert_eq!(read["snapshot"]["meta"], json!({"held": true}), "{read}");

    let promoted = wire.request(promote(&agent, &report_id, "interrupt")).await;
    assert_eq!(promoted["promoted"], true, "{promoted}");
    let next = cli.prompt().await;
    assert!(next.text.contains("the report"), "{next:?}");
    cli.started(&next.turn_id);
    let released = wire
        .updates_until(&subscription, |u| {
            u["event"]["removals"][0]["id"] == report_id
        })
        .await;
    assert!(
        released.iter().any(|u| u["event"]["meta"]["held"] == false),
        "{released:?}"
    );
    h.stop().await;
}

/// Both M4 reviews, finding 1: a queue change is saved before it is
/// published, as Paseo writes its store before it tells subscribers
/// (`delivery.ts:1082-1105`, `:1431-1466` at v0.19.1). When the save fails,
/// a send, a withdrawal and a promotion answer with an error and change
/// nothing: no update goes out, a read still shows the queue as it was, and
/// nothing reaches the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
// On Windows the directory in the way fails the save with ACCESS_DENIED,
// which persist::locked retries as a scanner's lock, so the save never fails.
#[cfg_attr(windows, ignore = "the save is retried, not failed, on Windows")]
async fn a_change_that_cannot_be_saved_is_not_published_or_made() {
    let home = std::env::temp_dir().join(format!("burrow-queue-home-{}", uuid::Uuid::new_v4()));
    let mut h = harness_with(None, Some(&home)).await;
    let (agent, mut cli, _turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;
    let synced = wire.request(sync(&agent)).await;
    let subscription = synced["subscriptionId"].clone();
    let (first, keep) = (
        from_agent(&agent, "first", "queue"),
        from_agent(&agent, "keep", "queue"),
    );
    let first_id = first["messageId"].clone();
    for message in [first, keep] {
        assert_eq!(wire.request(message).await["accepted"], true);
        wire.update(&subscription).await;
    }

    // The queue's file can no longer be written.
    let file = home.join("queues").join(format!("{agent}.json"));
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(file.join("in-the-way")).unwrap();

    let withdrawn = wire.request(withdraw(&agent, &first_id)).await;
    assert_eq!(withdrawn["withdrawn"], false, "{withdrawn}");
    assert!(withdrawn["error"].is_string(), "{withdrawn}");
    let promoted = wire.request(promote(&agent, &first_id, "steer")).await;
    assert_eq!(promoted["promoted"], false, "{promoted}");
    assert!(promoted["error"].is_string(), "{promoted}");
    let sent = wire.request(from_agent(&agent, "lost", "queue")).await;
    assert_eq!(sent["accepted"], false, "{sent}");

    let updates: Vec<&Value> = (wire.pushed.iter())
        .filter(|m| m["type"] == "agent.queue.update")
        .collect();
    assert!(updates.is_empty(), "published unsaved: {updates:?}");
    let read = wire
        .request(json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}}))
        .await;
    let items = &read["snapshot"]["items"];
    assert_eq!(ids(items).len(), 2, "{read}");
    for item in items.as_array().unwrap() {
        assert_eq!(item["value"]["state"], "queued", "{read}");
        assert_eq!(item["value"]["held"], false, "{read}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(cli.try_command().is_none(), "the promotion was sent");

    // Once it can be saved again, the same withdrawal goes through.
    std::fs::remove_dir_all(&file).unwrap();
    let withdrawn = wire.request(withdraw(&agent, &first_id)).await;
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    let removed = wire.update(&subscription).await;
    assert_eq!(removed["event"]["removals"][0]["id"], first_id, "{removed}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// `agent.queue.sync.request` with a cursor (`memory-collection.ts:228-251`
/// at v0.19.1): one of this epoch gets the changes since; another epoch's
/// (a client from before a restart) gets a snapshot that says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cursor_gets_the_changes_since_and_another_epochs_a_snapshot() {
    let mut h = harness().await;
    let (agent, _cli, _turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;
    let read = json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}});
    let before = wire.request(read.clone()).await;
    assert!(before.get("subscriptionId").is_none(), "{before}");
    let epoch = before["sync"]["epoch"].clone();
    let at = before["sync"]["headSeq"].clone();

    let queued = from_agent(&agent, "later", "queue");
    wire.request(queued.clone()).await;

    let mut since = read.clone();
    since["sync"] = json!({"epoch": epoch, "afterSeq": at});
    let changes = wire.request(since).await;
    assert_eq!(changes["sync"]["mode"], "changes", "{changes}");
    assert!(changes.get("snapshot").is_none());
    assert_eq!(
        ids(&changes["delta"]["upserts"]),
        [queued["messageId"].as_str().unwrap()]
    );

    let mut stale = read.clone();
    stale["sync"] = json!({"epoch": "an-epoch-before-a-restart", "afterSeq": 3});
    let snapshot = wire.request(stale).await;
    assert_eq!(snapshot["sync"]["mode"], "snapshot");
    assert_eq!(snapshot["sync"]["reason"], "epoch_changed");
    assert_eq!(ids(&snapshot["snapshot"]["items"]).len(), 1);
    h.stop().await;
}

/// The receipt at admission (`session.ts:10277-10310` at v0.19.1), for a
/// client that reads it: an agent's message and a person's queued prompt
/// are answered once saved, with the behaviour they got and Paseo's
/// guidance. A person's steer or interrupt is answered with its turn, and
/// no receipt, as Paseo's is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_send_is_answered_at_admission_with_its_receipt() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;

    let steer = from_agent(&agent, "look here", "steer");
    let reply = wire.request(steer.clone()).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["deliveryStatus"], "queued");
    assert_eq!(reply["messageId"], steer["messageId"]);
    assert_eq!(reply["activeTurnBehavior"], "steer");
    assert_eq!(
        reply["guidance"],
        "Steering the running turn. The agent reads your message at its next step and keeps working."
    );
    assert!(reply.get("turnId").is_none(), "before its turn: {reply}");
    let steering = cli.steer().await;
    cli.steered(&steering.message_id, SteerAnswer::Joined);

    // An agent's unset behaviour steers, as 0.19.1's default.
    let unset = wire.request(from_agent_unset(&agent, "and this")).await;
    assert_eq!(unset["activeTurnBehavior"], "steer", "{unset}");
    let steering = cli.steer().await;
    cli.steered(&steering.message_id, SteerAnswer::Joined);

    let later = person_queued(&agent, "after this");
    let queued = wire.request(later.clone()).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    // A retry while it is still queued gets the same receipt (Gemini's M4
    // review, finding 3).
    let retried = wire.request(later).await;
    let fields = ["deliveryStatus", "messageId", "activeTurnBehavior"];
    for field in fields.into_iter().chain(["guidance"]) {
        assert_eq!(retried[field], queued[field], "{field}: {retried}");
    }
    assert_eq!(queued["activeTurnBehavior"], "queue");
    let guidance = queued["guidance"].as_str().unwrap();
    assert!(
        guidance.starts_with(
            "Queued, not delivered yet. The agent is working and reads your message when its current turn ends."
        ),
        "{guidance}"
    );

    // A person's interrupt waits for its turn, and carries no receipt.
    let interrupt = wire.request(person(&agent, "stop that"));
    let (reply, _) = tokio::join!(interrupt, async {
        assert_eq!(cli.interrupt().await.as_deref(), Some(turn.as_str()));
        cli.canceled(&turn);
        let next = cli.prompt().await;
        assert_eq!(next.text, "stop that");
        cli.started(&next.turn_id);
    });
    assert_eq!(reply["accepted"], true, "{reply}");
    assert!(reply["turnId"].is_string(), "{reply}");
    for field in ["deliveryStatus", "activeTurnBehavior", "guidance"] {
        assert!(reply.get(field).is_none(), "{field}: {reply}");
    }
    h.stop().await;
}

/// A person's `queue` goes into the queue and skips its quiet window
/// (`delivery.ts:998-1005` at v0.19.1): on an idle agent it starts a turn at
/// once, and its receipt says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_queued_prompt_skips_the_quiet_window() {
    let mut h = harness_with(Some(Duration::from_secs(30)), None).await;
    let (agent, mut cli, turn) = h.running_turn().await;
    cli.complete(&turn);
    let mut old = h.old_client().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let fetch = json!({"type": "fetch_agent_request", "agentId": agent});
    while old.request(fetch.clone(), WITHIN).await.unwrap()["agent"]["status"] != "idle" {
        assert!(tokio::time::Instant::now() < deadline, "never idle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut wire = Wire::connect(&h.running).await;
    let reply = wire.request(person_queued(&agent, "when you can")).await;
    assert_eq!(reply["activeTurnBehavior"], "queue", "{reply}");
    assert_eq!(
        reply["guidance"],
        "The agent is idle, so your message starts a turn now."
    );
    // Well inside the 30 s window an agent's message would wait.
    let next = timeout(Duration::from_secs(5), cli.prompt())
        .await
        .expect("sent without the quiet window");
    assert_eq!(next.text, "when you can");
    old.close().await;
    h.stop().await;
}

/// Gemini's M4 review, finding 4: an agent's message with no behaviour is a
/// steer (`requested ?? "steer"`, `session.ts:9913-9921` at v0.19.1), so on
/// an idle agent it starts a turn now, and says so, rather than waiting out
/// a quiet window as a queued message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_message_to_an_idle_agent_starts_a_turn_now() {
    let mut h = harness_with(Some(Duration::from_secs(30)), None).await;
    let (agent, mut cli, turn) = h.running_turn().await;
    cli.complete(&turn);
    let mut old = h.old_client().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    let fetch = json!({"type": "fetch_agent_request", "agentId": agent});
    while old.request(fetch.clone(), WITHIN).await.unwrap()["agent"]["status"] != "idle" {
        assert!(tokio::time::Instant::now() < deadline, "never idle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut wire = Wire::connect(&h.running).await;
    let reply = wire.request(from_agent_unset(&agent, "look at this")).await;
    assert_eq!(reply["activeTurnBehavior"], "steer", "{reply}");
    assert_eq!(
        reply["guidance"],
        "The agent is idle, so your message starts a turn now."
    );
    let next = timeout(Duration::from_secs(5), cli.prompt())
        .await
        .expect("sent without the quiet window");
    assert!(next.text.starts_with("look at this"), "{next:?}");
    old.close().await;
    h.stop().await;
}

/// A client that does not say it knows the active-turn behaviours (Paseo's
/// CLIs and hosts before 0.17.2, which sent `steer` meaning "wait") gets
/// what Paseo 0.19.1 gives it (`agentSenderBehavior`, `session.ts:9913-9921`,
/// `COMPAT(agentActiveTurnBehaviors)`): an agent's message queues unless it
/// asks to interrupt, and is answered at admission with its receipt. A
/// person's steer is still a steer. A behaviour Paseo's schema does not
/// have (Burrow's former `auto`) does not validate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_without_the_behaviours_gets_paseos_mapping() {
    let mut h = harness().await;
    let (agent, mut cli, turn) = h.running_turn().await;
    let mut older = Wire::connect_with(&h.running, json!({"owned_subscriptions": true})).await;

    let mapped = [(Some("steer"), "queue"), (None, "queue")];
    for (asked, got) in mapped.into_iter().chain([(Some("interrupt"), "interrupt")]) {
        let mut message = from_agent_unset(&agent, "from an older CLI");
        if let Some(asked) = asked {
            message["activeTurnBehavior"] = asked.into();
        }
        let reply = older.request(message).await;
        assert_eq!(reply["deliveryStatus"], "queued", "{asked:?}: {reply}");
        assert_eq!(reply["activeTurnBehavior"], got, "{asked:?}: {reply}");
        if got == "interrupt" {
            assert_eq!(cli.interrupt().await.as_deref(), Some(turn.as_str()));
        }
    }
    assert!(cli.try_command().is_none(), "a steer was sent");

    let mut auto = from_agent(&agent, "auto", "auto");
    auto["requestId"] = "q-auto".into();
    let frame = json!({"type": "session", "message": auto}).to_string();
    older.ws.send(Message::text(frame)).await.unwrap();
    loop {
        let reply = older.frame().await;
        if reply["payload"]["requestId"] == "q-auto" {
            assert_eq!(reply["type"], "rpc_error", "{reply}");
            break;
        }
    }
    h.stop().await;
}

/// Paseo 0.21.4's #12571: a queued prompt does not vanish as it goes. Its row
/// is in the conversation before it leaves the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_prompt_is_in_the_conversation_before_it_leaves_the_queue() {
    let mut h = harness().await;
    let (agent, cli, first) = h.running_turn().await;
    let mut wire = Wire::connect(&h.running).await;
    wire.request(json!({"type": "agent.timeline.set_subscription.request", "agentIds": [agent]}))
        .await;
    wire.request(sync(&agent)).await;
    wire.request(person_queued(&agent, "and then this")).await;
    cli.complete(&first);
    let mut seen: Vec<&str> = Vec::new();
    while !seen.contains(&"dequeued") {
        let message = match wire.pushed.pop_front() {
            Some(message) => message,
            None => wire.frame().await,
        };
        let payload = &message["payload"];
        let event = &payload["event"];
        let said = match message["type"].as_str().unwrap() {
            "agent.queue.update" if event["removals"][0].is_object() => "dequeued",
            "agent_stream" if event["item"]["text"] == "and then this" => "row",
            _ => continue,
        };
        seen.push(said);
    }
    assert_eq!(seen, ["row", "dequeued"]);
    h.stop().await;
}
