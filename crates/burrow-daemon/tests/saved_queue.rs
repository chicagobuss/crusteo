//! An agent's queue outlives the daemon (`crusteo/design-030-northstar.md`
//! §4.1, milestone M3; Paseo 0.19.1's `delivery.ts` `start`, `restore` and
//! `reconcile`): what was accepted before a stop is delivered once after
//! the next start, a held queue stays held, and a message that was being
//! dispatched is sent again only when the agent's timeline does not have
//! it. Each run is a daemon on the same home, with the agent's CLI driven
//! by hand.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

/// One run of a daemon on `home`.
struct Run {
    daemon: Arc<Daemon>,
    running: Running,
    client: Client,
    sessions: Sessions,
}

impl Run {
    async fn start(home: &Path, server_id: &str) -> Run {
        let mut config = Config::ephemeral();
        config.home = Some(home.to_path_buf());
        config.server_id = server_id.into();
        let daemon = Daemon::open(config).expect("open the home");
        let (controlled, sessions) = ControlledProvider::new("controlled");
        daemon.agents.register(Arc::new(controlled));
        let running = start(daemon.clone()).await.expect("start");
        let client = Client::connect(&running.local_addr.to_string())
            .await
            .expect("connect");
        Run {
            daemon,
            running,
            client,
            sessions,
        }
    }

    /// A clean stop, as the program's: the server, then the agents, then
    /// the state.
    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        self.daemon.agents.stop_all(Duration::from_secs(1)).await;
        self.daemon.close().expect("saved");
    }

    async fn request(&mut self, message: Value) -> Value {
        self.client.request(message, WITHIN).await.expect("answer")
    }

    async fn create(&mut self, cwd: &str) -> String {
        let created = self
            .request(json!({"type": "agent.create.request", "labels": {},
                            "config": {"provider": "controlled", "cwd": cwd}}))
            .await;
        created["agent"]["id"].as_str().expect("an id").to_string()
    }

    /// Sends and waits for the answer, which must accept it.
    async fn send(&mut self, message: Value) -> Value {
        let reply = self.request(message).await;
        assert_eq!(reply["accepted"], true, "{reply}");
        reply
    }

    async fn wait(&mut self, agent: &str, message_id: &str) -> Value {
        self.request(json!({"type": "wait_for_finish_request", "agentId": agent,
                            "messageId": message_id, "timeoutMs": 300}))
            .await
    }

    /// An agent with a CLI and a running turn a person started.
    async fn running_turn(&mut self, cwd: &str) -> (String, Controller, String) {
        let agent = self.create(cwd).await;
        self.send(person(&agent, "t", "m-t")).await;
        let mut cli = self.sessions.next().await;
        let turn = cli.prompt().await.turn_id;
        cli.started(&turn);
        (agent, cli, turn)
    }
}

fn person(agent: &str, text: &str, id: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": id})
}

fn from_agent(agent: &str, text: &str, id: &str) -> Value {
    let mut message = person(agent, text, id);
    message["sourceAgentId"] = "agent-sender".into();
    message["activeTurnBehavior"] = "queue".into();
    message
}

fn scratch() -> (PathBuf, PathBuf, String) {
    let id = burrow_daemon::ids::agent_id();
    let home = std::env::temp_dir().join(format!("burrow-saved-queue-{id}"));
    let cwd = std::env::temp_dir().join(format!("burrow-saved-queue-cwd-{id}"));
    std::fs::create_dir_all(&cwd).unwrap();
    (home, cwd, burrow_daemon::ids::server_id())
}

fn queue_file(home: &Path, agent: &str) -> PathBuf {
    home.join("queues").join(format!("{agent}.json"))
}

/// Whether `text` holds the marked message `body`: its text and then its
/// `<paseo-message …/>` marker.
fn marked(text: &str, body: &str) -> bool {
    text.contains(&format!("{body}\n\n<paseo-message "))
}

/// Whether the CLI is sent nothing for a while.
async fn quiet(cli: &mut Controller) -> bool {
    tokio::time::sleep(Duration::from_millis(400)).await;
    cli.try_command().is_none()
}

/// Messages queued behind a turn when the daemon stops are on disk, and
/// the next start delivers them, once, as one prompt to a new CLI. Nothing
/// is dropped at the stop (owner's decision Q2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_accepted_before_a_restart_are_delivered_once_after_it() {
    let (home, cwd, server_id) = scratch();
    let mut first = Run::start(&home, &server_id).await;
    let (agent, _cli, _turn) = first.running_turn(&cwd.to_string_lossy()).await;
    for (text, id) in [("the report", "m-a"), ("the digest", "m-b")] {
        let reply = first.send(from_agent(&agent, text, id)).await;
        assert_eq!(reply["disposition"], "queued", "{reply}");
    }
    assert!(queue_file(&home, &agent).exists(), "saved before answered");
    first.stop().await;
    assert!(queue_file(&home, &agent).exists(), "dropped at the stop");

    let mut second = Run::start(&home, &server_id).await;
    let mut cli = second.sessions.next().await;
    let prompt = cli.prompt().await;
    assert!(
        marked(&prompt.text, "the report") && marked(&prompt.text, "the digest"),
        "{prompt:?}"
    );
    cli.started(&prompt.turn_id);
    for id in ["m-a", "m-b"] {
        let waited = second.wait(&agent, id).await;
        assert_eq!(waited["turnId"], prompt.turn_id.as_str(), "{waited}");
    }
    cli.complete(&prompt.turn_id);
    assert!(quiet(&mut cli).await, "sent twice");
    assert!(!queue_file(&home, &agent).exists(), "a file left");
    second.stop().await;

    // A third start has nothing to send.
    let mut third = Run::start(&home, &server_id).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(third.sessions.try_next().is_none(), "sent again");
    let _ = third.request(json!({"type": "fetch_agents_request"})).await;
    third.stop().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A queue a Stop held stays held across a restart: nothing starts by
/// itself, and the agent's next prompt runs alone and reopens it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_queue_stays_held_across_a_restart() {
    let (home, cwd, server_id) = scratch();
    let mut first = Run::start(&home, &server_id).await;
    let (agent, mut cli, turn) = first.running_turn(&cwd.to_string_lossy()).await;
    first.send(from_agent(&agent, "the report", "m-a")).await;
    let stop = json!({"type": "cancel_agent_request", "agentId": agent,
                      "requestId": "stop-1"});
    let address = first.running.local_addr.to_string();
    let stopping = tokio::spawn(async move {
        let mut client = Client::connect(&address).await.expect("connect");
        client.request(stop, WITHIN).await.expect("stopped")
    });
    cli.interrupt().await;
    cli.canceled(&turn);
    stopping.await.unwrap();
    assert_eq!(first.wait(&agent, "m-a").await["status"], "timeout");
    first.stop().await;
    let saved = std::fs::read_to_string(queue_file(&home, &agent)).unwrap();
    assert!(saved.contains("\"held\": true"), "{saved}");

    let mut second = Run::start(&home, &server_id).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(second.sessions.try_next().is_none(), "it started by itself");
    assert_eq!(second.wait(&agent, "m-a").await["status"], "timeout");

    let address = second.running.local_addr.to_string();
    let go = person(&agent, "go on", "m-go");
    let going = tokio::spawn(async move {
        let mut client = Client::connect(&address).await.expect("connect");
        client.request(go, WITHIN).await.expect("answered")
    });
    let mut cli = second.sessions.next().await;
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "go on", "{alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(going.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let after = cli.prompt().await;
    assert!(marked(&after.text, "the report"), "{after:?}");
    second.stop().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Paseo's `reconcile` (`delivery.ts:1164-1183`): a message saved as
/// `dispatching` (the daemon died between sending it and binding it) is
/// looked for in the agent's timeline by its message id. Found, it reached
/// the agent and is not sent again; not found, it is sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatching_message_is_sent_again_only_when_its_row_is_missing() {
    let (home, cwd, server_id) = scratch();
    let mut first = Run::start(&home, &server_id).await;
    // `m-seen`'s row is in the timeline: it reached the agent.
    let agent = first.create(&cwd.to_string_lossy()).await;
    first.send(person(&agent, "seen already", "m-seen")).await;
    let mut cli = first.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    cli.complete(&turn);
    first.stop().await;

    // The daemon died with both marked dispatching.
    let message = |id: &str, text: &str, seq: u64| {
        json!({"id": id, "seq": seq, "enqueuedAt": "2026-01-01T00:00:00.000Z",
               "text": text, "sender": {"kind": "agent", "agentId": "agent-sender"},
               "providerSwitch": null, "unarchive": true, "state": "dispatching"})
    };
    let saved = json!({"format": 1, "agentId": agent, "messages": [
        message("m-seen", "seen already", 1),
        message("m-lost", "never got there", 2),
    ]});
    std::fs::write(queue_file(&home, &agent), saved.to_string()).unwrap();

    let mut second = Run::start(&home, &server_id).await;
    let mut cli = second.sessions.next().await;
    let prompt = cli.prompt().await;
    assert!(marked(&prompt.text, "never got there"), "{prompt:?}");
    assert!(!prompt.text.contains("seen already"), "again: {prompt:?}");
    cli.started(&prompt.turn_id);
    let waited = second.wait(&agent, "m-lost").await;
    assert_eq!(waited["turnId"], prompt.turn_id.as_str(), "{waited}");
    cli.complete(&prompt.turn_id);
    assert!(quiet(&mut cli).await, "sent twice");
    second.stop().await;
    assert!(!queue_file(&home, &agent).exists());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Codex's M6b review 3, Gemini's 10: a message a Stop handed back after
/// its first attempt wrote its row, whose next attempt was being sent when
/// the daemon died, is sent again: the row is the first attempt's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_of_an_attempt_a_stop_handed_back_does_not_count() {
    let (home, cwd, server_id) = scratch();
    let mut first = Run::start(&home, &server_id).await;
    let (agent, mut cli, turn) = first.running_turn(&cwd.to_string_lossy()).await;
    first.send(from_agent(&agent, "the report", "m-a")).await;
    cli.complete(&turn);
    // Sent, its row written; stopped before the CLI says it began.
    let attempt = cli.prompt().await;
    assert!(marked(&attempt.text, "the report"), "{attempt:?}");
    let stop = json!({"type": "cancel_agent_request", "agentId": agent,
                      "requestId": "stop-1"});
    let address = first.running.local_addr.to_string();
    let stopping = tokio::spawn(async move {
        let mut client = Client::connect(&address).await.expect("connect");
        client.request(stop, WITHIN).await.expect("stopped")
    });
    cli.interrupt().await;
    cli.canceled(&attempt.turn_id);
    stopping.await.unwrap();
    first.stop().await;

    // Its next attempt was being sent when the daemon died.
    let path = queue_file(&home, &agent);
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let message = &mut saved["messages"][0];
    assert!(message["attemptedUpto"].is_u64(), "{saved}");
    message["state"] = "dispatching".into();
    message["held"] = false.into();
    std::fs::write(&path, saved.to_string()).unwrap();

    let mut second = Run::start(&home, &server_id).await;
    let mut cli = second.sessions.next().await;
    let again = cli.prompt().await;
    assert!(marked(&again.text, "the report"), "{again:?}");
    second.stop().await;
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}
