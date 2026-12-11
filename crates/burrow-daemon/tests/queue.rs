//! Prompts for an agent mid-turn: steered in where its provider can be
//! steered, else queued in its inbox and started together, as one turn,
//! when the turn ends; each waited on by the turn it is in. A stop holds
//! what waits until the agent's next prompt, and what waits outlives the
//! agent's CLI.

use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_provider::controlled::{ControlledProvider, Sessions};
use burrow_provider::echo::EchoProvider;
use burrow_provider::{Provider, ProviderError, ProviderInfo, Session, SessionSpec};
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

/// The echo provider as one that cannot be steered (as ACP's and
/// Antigravity's cannot), under its own id.
struct Unsteerable(EchoProvider);

impl Provider for Unsteerable {
    fn info(&self) -> ProviderInfo {
        let mut info = self.0.info();
        info.id = "unsteerable".into();
        info.capabilities.steer = false;
        info
    }

    fn start(&self, spec: SessionSpec) -> Result<Session, ProviderError> {
        self.0.start(spec)
    }
}

/// A provider whose CLI finishes its first turn and exits at once, as a CLI
/// that crashes or is killed right after a reply does: the prompt queued
/// behind that turn races the session's end.
struct ExitsAfterTurn(EchoProvider);

impl Provider for ExitsAfterTurn {
    fn info(&self) -> ProviderInfo {
        let mut info = self.0.info();
        info.id = "exits".into();
        info.capabilities.steer = false;
        info
    }

    fn start(&self, _spec: SessionSpec) -> Result<Session, ProviderError> {
        use burrow_provider::{Command, ProviderEvent};
        let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (events, session_events) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(command) = received.recv().await {
                if let Command::Prompt { turn_id, .. } = command {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let _ = events.send(ProviderEvent::TurnCompleted {
                        turn: Some(turn_id),
                        usage: None,
                    });
                    let _ = events.send(ProviderEvent::Exited { error: None });
                    return;
                }
            }
        });
        Ok(Session {
            commands,
            events: session_events,
        })
    }
}

struct Harness {
    running: Running,
    client: Client,
    cwd: std::path::PathBuf,
    /// The sessions of the `controlled` provider, which cannot be steered.
    sessions: Sessions,
}

async fn harness(slow: Duration) -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-queue-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let daemon = Daemon::new(Config::ephemeral());
    let echo = || EchoProvider {
        chunk_delay: Duration::from_millis(2),
        slow_delay: slow,
    };
    daemon.agents.register(Arc::new(echo()));
    daemon.agents.register(Arc::new(Unsteerable(echo())));
    daemon.agents.register(Arc::new(ExitsAfterTurn(echo())));
    let (controlled, sessions) = ControlledProvider::unsteerable("controlled");
    daemon.agents.register(Arc::new(controlled));
    let running = start(daemon).await.expect("start");
    let client = Client::connect(&running.local_addr.to_string())
        .await
        .expect("connect");
    Harness {
        running,
        client,
        cwd,
        sessions,
    }
}

impl Harness {
    async fn create(&mut self, provider: &str) -> String {
        let created = self
            .client
            .request(
                json!({"type": "agent.create.request", "labels": {},
                       "config": {"provider": provider, "cwd": self.cwd.to_string_lossy()}}),
                WITHIN,
            )
            .await
            .expect("create");
        created["agent"]["id"].as_str().expect("an id").to_string()
    }

    async fn send(&mut self, agent: &str, text: &str, behavior: Option<&str>) -> Value {
        let mut message = json!({"type": "send_agent_message_request", "agentId": agent,
                                 "text": text, "messageId": uuid::Uuid::new_v4().to_string()});
        if let Some(behavior) = behavior {
            message["activeTurnBehavior"] = behavior.into();
        }
        let reply = self.client.request(message, WITHIN).await.expect("send");
        assert_eq!(reply["accepted"], true, "{reply}");
        reply
    }

    async fn wait(&mut self, agent: &str, on: (&str, &Value)) -> Value {
        let mut ask = json!({"type": "wait_for_finish_request", "agentId": agent,
                             "timeoutMs": 15_000});
        ask[on.0] = on.1.clone();
        self.client.request(ask, WITHIN).await.expect("wait")
    }

    async fn fetch(&mut self, agent: &str) -> Value {
        let found = self
            .client
            .request(
                json!({"type": "fetch_agent_request", "agentId": agent}),
                WITHIN,
            )
            .await
            .expect("fetch");
        found["agent"].clone()
    }

    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsteerable_agent_takes_what_was_queued_as_one_turn_after_its_turn() {
    let mut h = harness(Duration::from_millis(1500)).await;
    let agent = h.create("unsteerable").await;

    let first = h.send(&agent, "slow a", None).await;
    assert_eq!(first["disposition"], "started", "{first}");
    // A person's queued prompts wait for the turn's end.
    let second = h.send(&agent, "b", Some("queue")).await;
    assert_eq!(second["disposition"], "queued", "{second}");
    assert_eq!(second["deliveryStatus"], "queued", "{second}");
    assert!(second["turnId"].is_null(), "no turn yet: {second}");
    let third = h.send(&agent, "c", Some("queue")).await;
    assert_eq!(third["disposition"], "queued", "{third}");
    assert!(third.get("queuePosition").is_none(), "{third}");

    // The first wait is for its own turn, though the next starts at once.
    let a = h.wait(&agent, ("turnId", &first["turnId"])).await;
    assert_eq!(a["status"], "idle", "{a}");
    assert_eq!(a["lastMessage"], "echo: a", "{a}");
    // What was queued while it ran is one prompt, in order, and one turn
    // (Paseo's inbox): each message with its own marker.
    let b = h.wait(&agent, ("messageId", &second["messageId"])).await;
    let c = h.wait(&agent, ("messageId", &third["messageId"])).await;
    assert_eq!(c["status"], "idle", "{c}");
    assert_eq!(c["final"]["status"], "idle", "{c}");
    assert_eq!(b["turnId"], c["turnId"], "one turn: {b} {c}");
    assert_ne!(b["turnId"], first["turnId"], "{b}");
    let reply = c["lastMessage"].as_str().expect("a reply");
    assert_eq!(b["lastMessage"], reply, "{b}");
    let envelope = |text: &str, id: &Value| {
        format!(
            "{text}\n\n<paseo-message kind=\"user-message\" message-id=\"{}\" length=\"{}\"/>",
            id.as_str().unwrap(),
            text.len()
        )
    };
    assert_eq!(
        reply,
        format!(
            "echo: {}\n\n{}",
            envelope("b", &second["messageId"]),
            envelope("c", &third["messageId"])
        )
    );

    // A person's steer still replaces the turn of such an agent (Paseo
    // 0.19.1: a direct prompt's `replaceRunning` defaults to true); an
    // agent's would wait for the turn's end (`tests/inbox.rs`).
    let slow = h.send(&agent, "slow d", None).await;
    let steer = h.send(&agent, "e", Some("steer")).await;
    assert_eq!(steer["disposition"], "interrupted", "{steer}");
    let d = h.wait(&agent, ("turnId", &slow["turnId"])).await;
    assert_eq!(d["status"], "idle", "{d}");
    let e = h.wait(&agent, ("turnId", &steer["turnId"])).await;
    assert_eq!(e["lastMessage"], "echo: e", "{e}");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steerable_agent_is_steered_by_default_and_queued_on_request() {
    let mut h = harness(Duration::from_millis(1500)).await;
    let agent = h.create("echo").await;

    let first = h.send(&agent, "slow p", None).await;
    let steered = h.send(&agent, "q", Some("steer")).await;
    assert_eq!(steered["disposition"], "steered", "{steered}");
    assert!(steered.get("deliveryStatus").is_none(), "{steered}");
    assert!(first.get("deliveryStatus").is_none(), "{first}");
    assert_eq!(steered["turnId"], first["turnId"], "it joined the turn");
    let p = h.wait(&agent, ("turnId", &steered["turnId"])).await;
    assert_eq!(p["lastMessage"], "p steered: q", "{p}");

    let slow = h.send(&agent, "slow r", None).await;
    let queued = h.send(&agent, "s", Some("queue")).await;
    assert_eq!(queued["disposition"], "queued", "{queued}");
    assert_eq!(
        queued["deliveryStatus"], "queued",
        "Paseo's field: {queued}"
    );
    let r = h.wait(&agent, ("turnId", &slow["turnId"])).await;
    assert_eq!(r["lastMessage"], "echo: r", "not steered: {r}");
    let s = h.wait(&agent, ("messageId", &queued["messageId"])).await;
    assert_eq!(s["lastMessage"], "echo: s", "{s}");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_agent_holds_what_waits_until_its_next_prompt() {
    let mut h = harness(Duration::from_millis(1500)).await;
    let agent = h.create("unsteerable").await;

    h.send(&agent, "slow x", None).await;
    let queued = h.send(&agent, "slow y", None).await;
    // A user's prompt with no behavior replaces the turn, as in Paseo.
    assert_eq!(queued["disposition"], "interrupted", "{queued}");
    let queued = h.send(&agent, "z", Some("queue")).await;
    assert_eq!(queued["disposition"], "queued", "{queued}");

    let canceled = h
        .client
        .request(
            json!({"type": "cancel_agent_request", "agentId": agent}),
            WITHIN,
        )
        .await
        .expect("cancel");
    assert_eq!(canceled["agent"]["status"], "idle", "{canceled}");
    // The stopped agent stays stopped: what waited starts nothing, and is
    // not lost either. Its wait stays open.
    let held = (h.client)
        .request(
            json!({"type": "wait_for_finish_request", "agentId": agent,
                   "messageId": queued["messageId"], "timeoutMs": 600}),
            WITHIN,
        )
        .await
        .expect("wait");
    assert_eq!(held["status"], "timeout", "{held}");
    let after = h.fetch(&agent).await;
    assert_eq!(after["status"], "idle", "{after}");
    assert!(after["activeTurn"].is_null(), "{after}");

    // The agent's next prompt runs alone and reopens what was held, which
    // goes after its turn (Paseo 0.19.1's `sendDirect`).
    let next = h.send(&agent, "w", None).await;
    assert_eq!(next["disposition"], "started", "{next}");
    let w = h.wait(&agent, ("turnId", &next["turnId"])).await;
    assert_eq!(w["lastMessage"], "echo: w", "alone: {w}");
    let z = h.wait(&agent, ("messageId", &queued["messageId"])).await;
    assert_eq!(z["status"], "idle", "{z}");
    assert_ne!(z["turnId"], next["turnId"], "{z}");
    assert_eq!(z["lastMessage"], "echo: z", "{z}");
    h.stop().await;
}

/// Review #8 (0.2.1): the turn ends, the CLI exits, and the prompt queued
/// behind the turn is released as its session goes. The prompt is the
/// agent's, not the session's: it gets its turn, in a new CLI when the old
/// one had stopped reading. That CLI exits after its turn too, so the agent
/// ends up closed, not running, and a wait on the prompt answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_queued_as_the_cli_exits_gets_its_turn_and_its_wait_is_answered() {
    let mut h = harness(Duration::from_millis(1)).await;
    for round in 0..12 {
        let agent = h.create("exits").await;
        let first = h.send(&agent, "a", None).await;
        assert_eq!(first["disposition"], "started", "round {round}: {first}");
        let queued = h.send(&agent, "b", Some("queue")).await;
        assert_eq!(queued["disposition"], "queued", "round {round}: {queued}");

        let b = h.wait(&agent, ("messageId", &queued["messageId"])).await;
        assert_eq!(b["status"], "idle", "round {round}: {b}");
        assert!(b["turnId"].is_string(), "round {round}: its turn: {b}");
        assert_ne!(b["turnId"], first["turnId"], "round {round}: {b}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let after = h.fetch(&agent).await;
            if after["status"] == "closed" && after["activeTurn"].is_null() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "round {round}: not closed: {after}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    h.stop().await;
}

/// The same race as above, each order made by hand. The CLI exits after the
/// queued prompt reached it: the prompt's turn ends with that CLI, and the
/// agent is closed, not running. Or the CLI stops reading before the prompt
/// reaches it: the prompt waits for that CLI to be gone and starts a new
/// one. Either way the prompt's wait answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_queued_as_the_cli_exits_goes_to_the_cli_that_can_read_it() {
    let mut h = harness(Duration::from_millis(1)).await;
    for reads_it in [true, false] {
        let agent = h.create("controlled").await;
        let first = h.send(&agent, "a", None).await;
        assert_eq!(first["disposition"], "started", "{first}");
        let mut cli = h.sessions.next().await;
        let turn = cli.prompt().await.turn_id;
        assert_eq!(first["turnId"], turn.as_str());
        let queued = h.send(&agent, "b", Some("queue")).await;
        assert_eq!(queued["disposition"], "queued", "{queued}");
        assert!(cli.try_command().is_none(), "b waits behind the turn");

        if !reads_it {
            cli.close_commands();
        }
        cli.started(&turn);
        cli.reply(&turn, "a done");
        cli.complete(&turn);
        if reads_it {
            // Taken: the CLI says its turn started (a turn the CLI never
            // took up, closed, waits again, held).
            let next = cli.prompt().await;
            assert!(next.text.contains('b'), "{next:?}");
            cli.started(&next.turn_id);
        }
        cli.exit(None);

        if reads_it {
            let b = h.wait(&agent, ("messageId", &queued["messageId"])).await;
            assert_ne!(b["status"], "timeout", "{b}");
            assert_eq!(b["final"]["status"], "closed", "{b}");
            let after = h.fetch(&agent).await;
            assert_eq!(after["status"], "closed", "{after}");
            assert!(after["activeTurn"].is_null(), "{after}");
        } else {
            let mut again = h.sessions.next().await;
            let next = again.prompt().await;
            assert!(next.text.contains('b'), "{next:?}");
            again.started(&next.turn_id);
            again.reply(&next.turn_id, "b done");
            again.complete(&next.turn_id);
            let b = h.wait(&agent, ("messageId", &queued["messageId"])).await;
            assert_eq!(b["turnId"], next.turn_id.as_str(), "{b}");
            assert_eq!(b["lastMessage"], "b done", "{b}");
            assert_eq!(b["final"]["status"], "idle", "{b}");
        }
        let a = h.wait(&agent, ("turnId", &first["turnId"])).await;
        assert_eq!(a["lastMessage"], "a done", "reads it: {reads_it}: {a}");
    }
    h.stop().await;
}

/// A prompt that waits behind a turn outlives a reload of the agent's
/// session: it gets its turn in the new one. A prompt Burrow knows nothing
/// of (neither waiting, saved across a restart, nor in the timeline) is told
/// so, not answered with the last reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_prompt_outlives_a_reload_and_an_unknown_one_is_not_delivered() {
    let mut h = harness(Duration::from_secs(30)).await;
    let agent = h.create("unsteerable").await;

    let first = h.send(&agent, "a", None).await;
    let a = h.wait(&agent, ("turnId", &first["turnId"])).await;
    assert_eq!(a["lastMessage"], "echo: a", "{a}");
    // The answer says which turn it is of.
    assert_eq!(a["turnId"], first["turnId"], "{a}");

    let slow = h.send(&agent, "slow x", None).await;
    let queued = h.send(&agent, "y", Some("queue")).await;
    assert_eq!(queued["disposition"], "queued", "{queued}");
    // The reload ends the running turn and its CLI; what waited is the
    // agent's, and starts in the new CLI.
    let refreshed = h
        .client
        .request(
            json!({"type": "refresh_agent_request", "agentId": agent}),
            WITHIN,
        )
        .await
        .expect("refresh");
    assert_eq!(refreshed["status"], "agent_refreshed", "{refreshed}");

    let y = h.wait(&agent, ("messageId", &queued["messageId"])).await;
    assert_eq!(y["status"], "idle", "{y}");
    assert_eq!(y["lastMessage"], "echo: y", "{y}");
    assert_ne!(y["turnId"], slow["turnId"], "{y}");

    let unknown = json!("never-sent");
    let lost = h.wait(&agent, ("messageId", &unknown)).await;
    assert_eq!(lost["status"], "error", "{lost}");
    assert_eq!(
        lost["error"], "The agent has no prompt with this message id, waiting or delivered",
        "{lost}"
    );
    assert!(
        lost["lastMessage"].is_null(),
        "not an earlier turn's reply: {lost}"
    );
    assert!(lost["turnId"].is_null(), "{lost}");
    h.stop().await;
}
