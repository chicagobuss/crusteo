//! The races between a turn's end, an interrupt and a CLI's exit, made in
//! a fixed order: the provider is driven by hand, and the daemon is paused
//! at named points (`burrow_protocol::barrier`) where no provider event can
//! come between two of its own steps.
//!
//! The tests marked `#[ignore]` show the races still open; each names the
//! commit of the restructure (`crusteo/design-031-core.md`) that closes it,
//! and that commit removes the `ignore`. Run them with `--ignored`.
//!
//! A pause point blocks the thread it is hit on, so these tests run on a
//! multi-threaded runtime.

use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_protocol::barrier::Barriers;
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

struct Harness {
    running: Running,
    client: Client,
    cwd: std::path::PathBuf,
    sessions: Sessions,
    barriers: Barriers,
}

async fn harness() -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-races-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let config = Config::ephemeral();
    let barriers = config.barriers.clone();
    let daemon = Daemon::new(config);
    let (controlled, sessions) = ControlledProvider::new("controlled");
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
        barriers,
    }
}

impl Harness {
    async fn create(&mut self) -> String {
        let created = self
            .client
            .request(
                json!({"type": "agent.create.request", "labels": {},
                       "config": {"provider": "controlled", "cwd": self.cwd.to_string_lossy()}}),
                WITHIN,
            )
            .await
            .expect("create");
        created["agent"]["id"].as_str().expect("an id").to_string()
    }

    /// A person's prompt: it interrupts a running turn.
    async fn send(&mut self, agent: &str, text: &str) -> Value {
        let reply = self
            .client
            .request(send_message(agent, text), WITHIN)
            .await
            .expect("send");
        assert_eq!(reply["accepted"], true, "{reply}");
        reply
    }

    /// The same request on a connection of its own, for one whose answer
    /// comes only after something the test still has to do.
    fn send_aside(&self, request: Value) -> tokio::task::JoinHandle<Value> {
        let address = self.running.local_addr.to_string();
        tokio::spawn(async move {
            let mut client = Client::connect(&address).await.expect("connect");
            let reply = client.request(request, WITHIN).await.expect("answer");
            client.close().await;
            reply
        })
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

    /// Polls the agent until `holds`, or panics with what it last saw.
    async fn until(&mut self, agent: &str, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = self.fetch(agent).await;
            if holds(&snapshot) {
                return snapshot;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what}: not within 5 s; the agent is {snapshot}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

fn send_message(agent: &str, text: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": uuid::Uuid::new_v4().to_string()})
}

fn pending(agent: &Value) -> usize {
    agent["pendingPermissions"].as_array().map_or(0, Vec::len)
}

/// A question as Claude's `AskUserQuestion` makes one.
fn question(id: &str) -> Value {
    json!({"id": id, "kind": "question", "name": "AskUserQuestion",
           "title": "Which one?", "input": {"questions": [{"question": "Which one?"}]}})
}

/// An agent with a CLI and a running turn; its id, the CLI and the turn.
async fn running_turn(h: &mut Harness, text: &str) -> (String, Controller, String) {
    let agent = h.create().await;
    h.send(&agent, text).await;
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    (agent, cli, turn)
}

/// Waits for `gate`, or panics: the daemon never got to the point.
async fn reached(gate: &burrow_protocol::barrier::Gate, point: &str) {
    tokio::time::timeout(Duration::from_secs(10), gate.reached())
        .await
        .unwrap_or_else(|_| panic!("the daemon never got to {point}"));
}

/// Codex's M6 review 2: a prompt's row is written only once the CLI's
/// channel has the prompt, as Paseo records a submitted prompt on its
/// acceptance. A queue restored after a crash takes a prompt with a row as
/// delivered; written first, the row would let a crash before the hand-over
/// lose the prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompts_row_is_written_after_the_cli_has_it() {
    let mut h = harness().await;
    let agent = h.create().await;
    let gate = h.barriers.arm("prompt-sent");
    let message = send_message(&agent, "hello");
    let id = message["messageId"].as_str().unwrap().to_string();
    let sent = h.send_aside(message);
    reached(&gate, "prompt-sent").await;
    let page = h
        .client
        .request(
            json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                   "direction": "tail", "limit": 50, "projection": "canonical"}),
            WITHIN,
        )
        .await
        .expect("timeline");
    let rows = page["entries"].as_array().cloned().unwrap_or_default();
    let early = rows.iter().any(|e| e["item"]["messageId"] == id.as_str());
    gate.release();
    assert!(!early, "the row came before the hand-over: {rows:#?}");
    assert_eq!(sent.await.unwrap()["accepted"], true);
    let mut cli = h.sessions.next().await;
    cli.prompt().await;
    h.stop().await;
}

/// B3 (review-022b): T ends; before the daemon has done with T's end, U
/// starts; a prompt V interrupts U. T's end must not pass for U's: V starts
/// only once U's cancel is acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_waits_for_the_turn_it_interrupts_not_the_one_before() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;

    let gate = h.barriers.arm("turn-end");
    cli.complete(&t);
    reached(&gate, "turn-end").await;
    // T's end is published and the daemon not done with it: U starts then.
    h.send(&agent, "u").await;
    let u = cli.prompt().await.turn_id;
    let v = h.send_aside(send_message(&agent, "v"));
    cli.interrupt().await;
    gate.release();

    tokio::time::sleep(Duration::from_millis(500)).await;
    let early = cli.try_command();
    assert!(
        early.is_none(),
        "V was sent while U still ran, before U's cancel was acknowledged: {early:?}"
    );
    cli.canceled(&u);
    let next = cli.prompt().await;
    assert!(next.text.contains('v'), "{next:?}");
    assert_eq!(v.await.unwrap()["accepted"], true);
    h.stop().await;
}

/// B6 (review-022b): a stop while the CLI exits with no turn end of its
/// own must not answer with a running agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_never_answers_that_the_agent_still_runs() {
    let mut h = harness().await;
    let (agent, mut cli, _t) = running_turn(&mut h, "t").await;

    let gate = h.barriers.arm("session-exit");
    let stop = h.send_aside(json!({"type": "cancel_agent_request", "agentId": agent,
                                   "requestId": uuid::Uuid::new_v4().to_string()}));
    cli.interrupt().await;
    cli.exit(None);
    reached(&gate, "session-exit").await;
    // The exit is marked and not cleaned up yet.
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.release();

    let answer = stop.await.unwrap();
    assert_ne!(answer["agent"]["status"], "running", "{answer}");
    h.stop().await;
}

/// Two prompts, each interrupting the turn before it: each waits for the
/// end of the turn it interrupts, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_interrupt_waits_for_the_turn_it_interrupts() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;

    let u = h.send_aside(send_message(&agent, "u"));
    cli.interrupt().await;
    cli.canceled(&t);
    let u_turn = cli.prompt().await.turn_id;
    cli.started(&u_turn);
    assert_eq!(u.await.unwrap()["accepted"], true);

    let v = h.send_aside(send_message(&agent, "v"));
    cli.interrupt().await;
    // T's end, said again, is not U's.
    cli.canceled(&t);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(cli.try_command().is_none(), "V was sent while U still ran");
    cli.canceled(&u_turn);
    let next = cli.prompt().await;
    assert!(next.text.contains('v'), "{next:?}");
    assert_eq!(v.await.unwrap()["accepted"], true);
    h.stop().await;
}

/// A turn's end said twice: the second ends nothing, not the next turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_end_said_twice_does_not_end_the_next_turn() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.complete(&t);
    h.until(&agent, "T has ended", |a| a["status"] == "idle")
        .await;

    h.send(&agent, "u").await;
    let u = cli.prompt().await.turn_id;
    cli.started(&u);
    cli.complete(&t);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let snapshot = h.fetch(&agent).await;
    assert_eq!(snapshot["status"], "running", "{snapshot}");
    assert_eq!(snapshot["activeTurn"]["turnId"], u.as_str(), "{snapshot}");
    cli.complete(&u);
    h.until(&agent, "U has ended", |a| a["status"] == "idle")
        .await;
    h.stop().await;
}

/// The stale question (seen on a host, 2026-11-27): a question is pending, a
/// person's prompt replaces the turn, and the cut-off turn ends as
/// completed rather than canceled. The question must not outlive its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_ends_with_its_turn_when_the_turn_ends_as_completed() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.ask("q1", question("q1"));
    h.until(&agent, "the question is pending", |a| pending(a) == 1)
        .await;

    let replace = h.send_aside(send_message(&agent, "p2"));
    cli.interrupt().await;
    cli.complete(&t);
    let p2 = cli.prompt().await;
    cli.started(&p2.turn_id);
    assert_eq!(replace.await.unwrap()["accepted"], true);

    h.until(&agent, "the question is gone with its turn", |a| {
        pending(a) == 0
    })
    .await;
    h.stop().await;
}

/// The stale question, the other way: the interrupt is satisfied by an
/// earlier turn's late end (B3), the replacement starts, and the cut-off
/// turn's cancel arrives after it, naming a turn no longer active.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_ends_with_its_turn_when_the_turn_is_canceled_late() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;

    let gate = h.barriers.arm("turn-end");
    cli.complete(&t);
    reached(&gate, "turn-end").await;
    h.send(&agent, "u").await;
    let u = cli.prompt().await.turn_id;
    // U asks; the daemon reads it once it goes on.
    cli.ask("q1", question("q1"));
    let replace = h.send_aside(send_message(&agent, "v"));
    cli.interrupt().await;
    gate.release();
    h.until(&agent, "U's question is pending", |a| pending(a) == 1)
        .await;

    // U's cancel comes late; whatever started meanwhile, U's question goes.
    cli.canceled(&u);
    let v = cli.prompt().await;
    cli.started(&v.turn_id);
    assert_eq!(replace.await.unwrap()["accepted"], true);
    h.until(&agent, "U's question is gone with U", |a| pending(a) == 0)
        .await;
    h.stop().await;
}

/// An interrupt and a steer name the turn they are for, as the CLI's
/// adapter knows it: a prompt's turn by its id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_and_a_steer_name_their_turn() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;

    let mut steer = send_message(&agent, "also");
    steer["activeTurnBehavior"] = "steer".into();
    let steered = h.send_aside(steer);
    let sent = cli.steer().await;
    assert_eq!(sent.expected.as_deref(), Some(t.as_str()));
    cli.steered(&sent.message_id, burrow_provider::SteerAnswer::Joined);
    let steered = steered.await.unwrap();
    assert_eq!(steered["accepted"], true, "{steered}");

    let replace = h.send_aside(send_message(&agent, "u"));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    cli.canceled(&t);
    let u = cli.prompt().await.turn_id;
    assert_eq!(replace.await.unwrap()["accepted"], true);

    let stop = h.send_aside(stop_request(&agent));
    assert_eq!(cli.interrupt().await.as_deref(), Some(u.as_str()));
    cli.canceled(&u);
    assert_ne!(stop.await.unwrap()["agent"]["status"], "running");
    h.stop().await;
}

fn stop_request(agent: &str) -> Value {
    json!({"type": "cancel_agent_request", "agentId": agent,
           "requestId": uuid::Uuid::new_v4().to_string()})
}

/// An agent whose first turn is over, and its CLI.
async fn idle_agent(h: &mut Harness) -> (String, Controller) {
    let (agent, cli, t) = running_turn(h, "t").await;
    cli.complete(&t);
    h.until(&agent, "T has ended", |a| a["status"] == "idle")
        .await;
    (agent, cli)
}

/// A run the CLI starts by itself (a background task reporting, say) is a
/// turn like any other: it has a public id, its rows are that turn's, and a
/// stop names it as its adapter does and ends it. An end said of another
/// run ends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_the_cli_starts_by_itself_can_be_stopped() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    cli.self_started("own-1");
    let running = h
        .until(&agent, "the CLI's own run shows", |a| {
            a["status"] == "running"
        })
        .await;
    let public = running["activeTurn"]["turnId"]
        .as_str()
        .expect("a turn id")
        .to_string();
    assert!(public.starts_with("autonomous-turn-"), "{running}");
    cli.reply("own-1", "the build finished");

    // The end of some other run of the CLI's is not this one's.
    cli.complete("own-0");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let still = h.fetch(&agent).await;
    assert_eq!(still["activeTurn"]["turnId"], public.as_str(), "{still}");

    let stop = h.send_aside(stop_request(&agent));
    assert_eq!(
        cli.interrupt().await.as_deref(),
        Some("own-1"),
        "the stop names the run as the adapter does"
    );
    cli.canceled("own-1");
    let stopped = stop.await.unwrap();
    assert_eq!(stopped["agent"]["status"], "idle", "{stopped}");
    assert!(stopped["agent"]["activeTurn"].is_null(), "{stopped}");

    // Its rows are under its public id.
    let wait = h
        .client
        .request(
            json!({"type": "wait_for_finish_request", "agentId": agent,
                   "turnId": public, "timeoutMs": 2_000}),
            WITHIN,
        )
        .await
        .expect("wait");
    assert_eq!(wait["lastMessage"], "the build finished", "{wait}");

    // The next one is another turn, and a prompt replaces it by its name.
    cli.self_started("own-2");
    let second = h
        .until(&agent, "the second own run shows", |a| {
            a["status"] == "running"
        })
        .await;
    assert_ne!(second["activeTurn"]["turnId"], public.as_str());
    let replace = h.send_aside(send_message(&agent, "p"));
    assert_eq!(cli.interrupt().await.as_deref(), Some("own-2"));
    cli.canceled("own-2");
    let p = cli.prompt().await;
    assert!(p.text.contains('p'), "{p:?}");
    assert_eq!(replace.await.unwrap()["accepted"], true);
    h.stop().await;
}

/// A run the CLI started by itself ends with the CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_the_cli_starts_by_itself_ends_with_its_cli() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;
    cli.self_started("own-1");
    h.until(&agent, "the CLI's own run shows", |a| {
        a["status"] == "running"
    })
    .await;
    cli.exit(None);
    h.until(&agent, "the run is over with the CLI", |a| {
        a["status"] == "closed" && a["activeTurn"].is_null()
    })
    .await;
    h.stop().await;
}

fn pending_ids(agent: &Value) -> Vec<&str> {
    (agent["pendingPermissions"].as_array().into_iter().flatten())
        .filter_map(|request| request["id"].as_str())
        .collect()
}

/// A question asked while no turn runs is the session's, not a turn's: a
/// later turn's end, even a stopped one, takes only what that turn asked,
/// and the session's end takes the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_asked_outside_a_turn_outlives_turns_and_ends_with_the_session() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.complete(&t);
    h.until(&agent, "T has ended", |a| a["status"] == "idle")
        .await;
    cli.ask("q0", question("q0"));
    h.until(&agent, "the question is pending", |a| pending(a) == 1)
        .await;

    // A turn that asks one of its own, and is stopped.
    h.send(&agent, "u").await;
    let u = cli.prompt().await.turn_id;
    cli.started(&u);
    cli.ask("q1", question("q1"));
    h.until(&agent, "both are pending", |a| pending(a) == 2)
        .await;
    let stop = h.send_aside(json!({"type": "cancel_agent_request", "agentId": agent,
                                   "requestId": uuid::Uuid::new_v4().to_string()}));
    cli.interrupt().await;
    cli.canceled(&u);
    let stopped = stop.await.unwrap();
    assert_eq!(
        pending_ids(&stopped["agent"]),
        ["q0"],
        "U's question went with U, the session's stayed: {stopped}"
    );

    // A turn that completes leaves it too.
    h.send(&agent, "v").await;
    let v = cli.prompt().await.turn_id;
    cli.started(&v);
    cli.complete(&v);
    let after = h
        .until(&agent, "V has ended", |a| a["activeTurn"].is_null())
        .await;
    assert_eq!(pending_ids(&after), ["q0"], "{after}");

    cli.exit(None);
    h.until(&agent, "the question is gone with the session", |a| {
        a["status"] == "closed" && pending(a) == 0
    })
    .await;
    h.stop().await;
}

/// The same question, when the session is let go of instead (a reload):
/// the next session starts with nothing pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_asked_outside_a_turn_does_not_outlive_a_reload() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.complete(&t);
    h.until(&agent, "T has ended", |a| a["status"] == "idle")
        .await;
    cli.ask("q0", question("q0"));
    h.until(&agent, "the question is pending", |a| pending(a) == 1)
        .await;

    let refresh = h.send_aside(json!({"type": "refresh_agent_request", "agentId": agent,
                                      "requestId": uuid::Uuid::new_v4().to_string()}));
    cli.shutdown().await;
    cli.exit(None);
    let _next = h.sessions.next().await;
    let _ = refresh.await.unwrap();
    let after = h.fetch(&agent).await;
    assert_eq!(pending(&after), 0, "{after}");
    h.stop().await;
}

/// B4 (review-022b): the CLI exits while the agent is idle, and a prompt
/// comes before the daemon has cleaned the session up. The prompt starts a
/// new CLI (not "not running"), and the old session's late cleanup leaves
/// the new one running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_during_a_sessions_cleanup_starts_a_new_cli() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.complete(&t);
    h.until(&agent, "the first turn is over", |a| a["status"] == "idle")
        .await;

    let gate = h.barriers.arm("session-exit");
    cli.exit(None);
    reached(&gate, "session-exit").await;
    // The exit is marked; its cleanup waits.
    let sent = h.send_aside(send_message(&agent, "after the exit"));
    let mut next = h.sessions.next().await;
    let prompt = next.prompt().await;
    assert!(prompt.text.contains("after the exit"), "{prompt:?}");
    next.started(&prompt.turn_id);
    let answer = sent.await.unwrap();
    assert_eq!(answer["accepted"], true, "{answer}");
    gate.release();

    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = h.fetch(&agent).await;
    assert_eq!(
        after["status"], "running",
        "the old session's cleanup closed the new one: {after}"
    );
    assert_eq!(after["activeTurn"]["turnId"], json!(prompt.turn_id));
    h.stop().await;
}

/// B4, two senders: both come during the cleanup. One new CLI takes both
/// prompts, the second queued behind the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_prompts_during_a_sessions_cleanup_share_one_new_cli() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    cli.complete(&t);
    h.until(&agent, "the first turn is over", |a| a["status"] == "idle")
        .await;

    let gate = h.barriers.arm("session-exit");
    cli.exit(None);
    reached(&gate, "session-exit").await;
    let first = h.send_aside(send_message(&agent, "first"));
    let mut next = h.sessions.next().await;
    let one = next.prompt().await;
    next.started(&one.turn_id);
    assert_eq!(first.await.unwrap()["accepted"], true);
    let mut queued = send_message(&agent, "second");
    queued["activeTurnBehavior"] = "queue".into();
    let second = h.send_aside(queued);
    assert_eq!(second.await.unwrap()["accepted"], true);
    gate.release();

    next.complete(&one.turn_id);
    let two = next.prompt().await;
    assert!(two.text.contains("second"), "{two:?}");
    assert!(
        h.sessions.try_next().is_none(),
        "a second new CLI was started"
    );
    h.stop().await;
}

/// B8 (review-022b): a turn ends with a prompt queued behind it, and before
/// the queue is started the agent is refreshed (its CLI told to shut down,
/// a new one started). The old CLI must get no prompt after its shutdown,
/// and the queued prompt's wait must not say it ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_sent_to_a_cli_after_it_is_told_to_shut_down() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "t").await;
    let mut queued = send_message(&agent, "q");
    queued["activeTurnBehavior"] = "queue".into();
    let q_id = queued["messageId"].clone();
    let q = h.send_aside(queued);
    assert_eq!(q.await.unwrap()["accepted"], true);

    let gate = h.barriers.arm("queue-drain");
    cli.complete(&t);
    reached(&gate, "queue-drain").await;
    let refresh = h.send_aside(json!({"type": "refresh_agent_request", "agentId": agent,
                                      "requestId": uuid::Uuid::new_v4().to_string()}));
    cli.shutdown().await;
    cli.exit(None);
    let _next = h.sessions.next().await;
    let _ = refresh.await.unwrap();
    gate.release();

    tokio::time::sleep(Duration::from_millis(500)).await;
    let late = cli.try_command();
    assert!(
        late.is_none(),
        "sent to the old CLI after its shutdown: {late:?}"
    );
    let wait = h
        .client
        .request(
            json!({"type": "wait_for_finish_request", "agentId": agent,
                   "messageId": q_id, "timeoutMs": 2_000}),
            WITHIN,
        )
        .await
        .expect("wait");
    assert_ne!(
        wait["status"], "idle",
        "the queued prompt's wait says it ran: {wait}"
    );
    h.stop().await;
}

/// B7 (review-022b): a person sends an image while a turn runs, and storing
/// it stalls; meanwhile the CLI exits. The agent must still be cleaned up
/// (closed, its turn over) while the storage is stalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_attachment_storage_does_not_hold_up_a_cli_exit() {
    let mut h = harness().await;
    let (agent, mut cli, _t) = running_turn(&mut h, "t").await;

    let gate = h.barriers.arm("attachments-keep");
    // A 1x1 PNG.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let mut with_image = send_message(&agent, "look");
    with_image["images"] = json!([{"data": png, "mimeType": "image/png"}]);
    let sent = h.send_aside(with_image);
    reached(&gate, "attachments-keep").await;
    cli.exit(None);
    h.until(&agent, "the exited CLI's agent is cleaned up", |a| {
        a["status"] != "running" && a["activeTurn"].is_null()
    })
    .await;
    gate.release();
    let _ = sent.await;
    h.stop().await;
}

/// A send retried with its message id after the agent's CLI exited is the
/// same send: a duplicate, not a second turn on a new CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_send_retried_across_a_cli_restart_is_a_duplicate() {
    let mut h = harness().await;
    let agent = h.create().await;
    let message = send_message(&agent, "once");
    let first = h.client.request(message.clone(), WITHIN).await.unwrap();
    assert_eq!(first["accepted"], true, "{first}");
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    cli.complete(&turn);
    cli.exit(None);
    h.until(&agent, "the CLI is gone", |a| a["status"] == "closed")
        .await;

    let again = h.client.request(message, WITHIN).await.unwrap();
    assert_eq!(again["accepted"], true, "{again}");
    assert_eq!(again["disposition"], "duplicate", "{again}");
    assert!(
        h.sessions.try_next().is_none(),
        "the retry started a new CLI"
    );
    h.stop().await;
}

/// The pump has queued the prompt and not yet looked at the session's end.
/// The CLI takes the prompt and exits; cleanup waits for the pump's lock,
/// with the end already marked. The prompt was delivered, so a retry of its
/// id is a duplicate and starts no second CLI.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_the_cli_took_before_exiting_is_not_sent_again_on_retry() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let prompt_sent = h.barriers.arm("prompt-sent");
    let session_exit = h.barriers.arm("session-exit");
    let message = send_message(&agent, "only once");
    let sent = h.send_aside(message.clone());
    reached(&prompt_sent, "prompt-sent").await;

    let taken = cli.prompt().await;
    assert!(taken.text.contains("only once"), "{taken:?}");
    // Taken, then the CLI is gone, before the pump looks. Completing the
    // turn here would wait on the run lock the pump still holds, so the
    // exit is what the pump can observe.
    cli.exit(None);
    reached(&session_exit, "session-exit").await;
    prompt_sent.release();

    let answer = sent.await.unwrap();
    session_exit.release();
    assert_eq!(answer["accepted"], true, "{answer}");
    assert_ne!(
        answer["disposition"].as_str(),
        Some("duplicate"),
        "{answer}"
    );

    let again = h.client.request(message, WITHIN).await.unwrap();
    assert_eq!(again["accepted"], true, "{again}");
    assert_eq!(again["disposition"], "duplicate", "{again}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        h.sessions.try_next().is_none(),
        "the retry started a new CLI"
    );
    h.stop().await;
}

/// Review #8 (0.2.1): the CLI exits between a prompt's session being taken
/// and its turn beginning. No turn starts on the session that is gone: the
/// prompt is refused, and the agent is left closed, not running with a turn
/// nothing will finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_whose_session_ends_before_its_turn_begins_starts_no_turn() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let gate = h.barriers.arm("dispatch-begin");
    let sent = h.send_aside(send_message(&agent, "too late"));
    reached(&gate, "dispatch-begin").await;
    cli.exit(None);
    // The exit is marked; its cleanup waits for the prompt being sent.
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.release();

    let answer = sent.await.unwrap();
    assert_eq!(answer["accepted"], false, "{answer}");
    assert!(
        (answer["error"].as_str()).is_some_and(|e| e.contains("is not running")),
        "{answer}"
    );
    h.until(&agent, "the agent is closed, with no turn", |a| {
        a["status"] == "closed" && a["activeTurn"].is_null()
    })
    .await;
    h.stop().await;
}

/// The stale question once more, where the CLI exits instead: the session's
/// end takes every request it held, and the replacing prompt goes to the
/// next CLI (it was refused, "not running", before design-031 commit 07).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_ends_when_the_cli_exits_under_an_interrupt() {
    let mut h = harness().await;
    let (agent, mut cli, _t) = running_turn(&mut h, "t").await;
    cli.ask("q1", question("q1"));
    h.until(&agent, "the question is pending", |a| pending(a) == 1)
        .await;

    let replace = h.send_aside(send_message(&agent, "p2"));
    cli.interrupt().await;
    cli.exit(None);
    let answer = replace.await.unwrap();
    assert_eq!(answer["accepted"], true, "the replacing prompt: {answer}");
    let mut next = h.sessions.next().await;
    let p2 = next.prompt().await;
    next.started(&p2.turn_id);

    h.until(&agent, "the question is gone with the session", |a| {
        pending(a) == 0
    })
    .await;
    h.stop().await;
}
