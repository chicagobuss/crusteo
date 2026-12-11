//! An agent's inbox, with the agent's CLI driven by hand: what a steer, an
//! interrupt, a person's prompt and a Stop do to the messages queued for an
//! agent (Paseo 0.19.1's delivery, `crusteo/design-031-core.md` commit 17,
//! `crusteo/design-030-northstar.md` M2). Each test names the Paseo test it
//! follows (`delivery.test.ts` at `v0.19.1`, or `agent-manager.test.ts`).
//! The rules themselves are tested without a daemon in `agents/inbox.rs`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use burrow_daemon::client::Client;
use burrow_daemon::daemon::Timing;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_protocol::barrier::Barriers;
use burrow_provider::SteerAnswer;
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

struct Harness {
    running: Running,
    client: Client,
    cwd: std::path::PathBuf,
    /// The sessions of `controlled`, which can be steered.
    steerable: Sessions,
    /// The sessions of `unsteerable`, which cannot.
    unsteerable: Sessions,
    /// The daemon's pause points.
    barriers: Barriers,
}

/// A daemon whose inboxes keep a quiet window of `quiet`.
async fn harness_with(quiet: Duration) -> Harness {
    harness_timed(|timing| {
        timing.inbox_quiet = quiet;
        timing.inbox_cap = quiet * 5;
    })
    .await
}

/// A daemon with the timers of a test, changed by `change`.
async fn harness_timed(change: impl FnOnce(&mut Timing)) -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-inbox-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let mut config = Config::ephemeral();
    change(&mut config.timing);
    let barriers = config.barriers.clone();
    let daemon = Daemon::new(config);
    let (controlled, steerable) = ControlledProvider::new("controlled");
    daemon.agents.register(Arc::new(controlled));
    let (deaf, unsteerable) = ControlledProvider::unsteerable("unsteerable");
    daemon.agents.register(Arc::new(deaf));
    let running = start(daemon).await.expect("start");
    let client = Client::connect(&running.local_addr.to_string())
        .await
        .expect("connect");
    Harness {
        running,
        client,
        cwd,
        steerable,
        unsteerable,
        barriers,
    }
}

async fn harness() -> Harness {
    harness_timed(|_| {}).await
}

/// A person's prompt.
fn person(agent: &str, text: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": uuid::Uuid::new_v4().to_string()})
}

/// A person's steer.
fn person_steer(agent: &str, text: &str) -> Value {
    let mut message = person(agent, text);
    message["activeTurnBehavior"] = "steer".into();
    message
}

/// Another agent's message, with the behaviour it asks for.
fn from_agent(agent: &str, text: &str, behavior: &str) -> Value {
    let mut message = person(agent, text);
    message["sourceAgentId"] = "agent-sender".into();
    message["activeTurnBehavior"] = behavior.into();
    message
}

fn stop_request(agent: &str) -> Value {
    json!({"type": "cancel_agent_request", "agentId": agent,
           "requestId": uuid::Uuid::new_v4().to_string()})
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

    /// Sends and waits for the answer, which must accept the prompt.
    async fn send(&mut self, message: Value) -> Value {
        let reply = self.client.request(message, WITHIN).await.expect("send");
        assert_eq!(reply["accepted"], true, "{reply}");
        reply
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

    /// A wait for the prompt `message_id`'s turn, for at most `timeout_ms`.
    async fn wait(&mut self, agent: &str, message_id: &Value, timeout_ms: u64) -> Value {
        self.client
            .request(
                json!({"type": "wait_for_finish_request", "agentId": agent,
                       "messageId": message_id, "timeoutMs": timeout_ms}),
                WITHIN,
            )
            .await
            .expect("wait")
    }

    /// The rows of the agent's timeline.
    async fn timeline(&mut self, agent: &str) -> Vec<Value> {
        let page = self
            .client
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                       "direction": "tail", "limit": 100, "projection": "canonical"}),
                WITHIN,
            )
            .await
            .expect("timeline");
        (page["entries"].as_array().unwrap().iter())
            .map(|entry| entry["item"].clone())
            .collect()
    }

    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

/// An agent of `provider` with a CLI and a running turn a person started;
/// its id, the CLI and the turn.
async fn running_turn(h: &mut Harness, provider: &str) -> (String, Controller, String) {
    let agent = h.create(provider).await;
    h.send(person(&agent, "t")).await;
    let sessions = match provider {
        "controlled" => &mut h.steerable,
        _ => &mut h.unsteerable,
    };
    let mut cli = sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    (agent, cli, turn)
}

/// A steerable agent whose first turn is over, and its CLI.
async fn idle_agent(h: &mut Harness) -> (String, Controller) {
    let (agent, cli, t) = running_turn(h, "controlled").await;
    cli.complete(&t);
    h.until(&agent, "T has ended", |a| a["status"] == "idle")
        .await;
    (agent, cli)
}

/// Whether the daemon sends the CLI nothing for a while.
async fn quiet(cli: &mut Controller) -> bool {
    tokio::time::sleep(Duration::from_millis(400)).await;
    cli.try_command().is_none()
}

/// Whether `text` holds the marked message `body`: its text and then its
/// `<paseo-message …/>` marker.
fn marked(text: &str, body: &str) -> bool {
    text.contains(&format!("{body}\n\n<paseo-message "))
}

/// Whether `parts` are in `text`, in that order. A part written `"\nX\n"`
/// is the marked message `X`: its text and then its `<paseo-message …/>`
/// marker.
fn in_order(text: &str, parts: &[&str]) -> bool {
    let mut from = 0;
    parts.iter().all(|part| {
        let part = match part.strip_prefix('\n').and_then(|p| p.strip_suffix('\n')) {
            Some(body) => format!("{body}\n\n<paseo-message "),
            None => part.to_string(),
        };
        match text[from..].find(&part) {
            Some(at) => {
                from += at + part.len();
                true
            }
            None => false,
        }
    })
}

/// `delivery.test.ts:3490` (a non-steering provider keeps agent and finish
/// steers queued until turn end instead of interrupting; design-030 S5): an
/// agent's steer for an agent whose provider cannot be steered is queued.
/// The running turn is not cut off; it finishes, and the message starts the
/// next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_an_agent_cannot_take_waits_and_the_turn_finishes() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "unsteerable").await;

    let steer = from_agent(&agent, "also this", "steer");
    let steer_id = steer["messageId"].clone();
    let reply = h.send(steer).await;
    assert_eq!(reply["disposition"], "queued", "{reply}");
    assert!(quiet(&mut cli).await, "an interrupt or a prompt");
    let now = h.fetch(&agent).await;
    assert_eq!(now["activeTurn"]["turnId"], t.as_str(), "{now}");
    cli.reply(&t, "finished my way");
    cli.complete(&t);
    let next = cli.prompt().await;
    assert!(marked(&next.text, "also this"), "{next:?}");
    cli.started(&next.turn_id);
    let carried = h.wait(&agent, &steer_id, 300).await;
    assert_eq!(carried["turnId"], next.turn_id.as_str(), "{carried}");
    assert!(quiet(&mut cli).await, "an interrupt or a second prompt");
    h.stop().await;
}

/// `delivery.test.ts:1796` (Stop holds an interrupt that was still waiting
/// for the provider): an agent's interrupt waits for the turn it cuts off
/// to end, a second one is in line behind it, and a Stop comes. The turn
/// ends as stopped; neither interrupt starts a turn after it; and neither
/// is lost: the agent's next prompt runs alone, and both go, in order,
/// once its turn ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_holds_an_interrupt_that_still_waited_for_its_turn_to_end() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let first = from_agent(&agent, "first", "interrupt");
    let first_id = first["messageId"].clone();
    let first = h.aside(first);
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    let second = h.aside(from_agent(&agent, "second", "interrupt"));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The Stop does not wait for the batch being sent, and asks the turn,
    // already asked to end, nothing more.
    let stop = h.aside(stop_request(&agent));
    assert!(quiet(&mut cli).await, "the turn was asked to end once");
    cli.canceled(&t);
    let stopped = stop.await.unwrap();
    assert_eq!(stopped["agent"]["status"], "idle", "{stopped}");
    assert!(stopped["agent"]["activeTurn"].is_null(), "{stopped}");
    assert!(
        quiet(&mut cli).await,
        "an interrupt started a turn after the Stop"
    );
    let held = h.wait(&agent, &first_id, 300).await;
    assert_eq!(held["status"], "timeout", "its wait stays open: {held}");

    let go = h.aside(person(&agent, "continue"));
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "continue", "it runs alone: {alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let next = cli.prompt().await;
    assert!(
        in_order(&next.text, &["\nfirst\n", "\nsecond\n"]),
        "{next:?}"
    );
    cli.started(&next.turn_id);
    for reply in [first, second] {
        let reply = reply.await.unwrap();
        assert_eq!(reply["accepted"], true, "{reply}");
    }
    let carried = h.wait(&agent, &first_id, 300).await;
    assert_eq!(carried["turnId"], next.turn_id.as_str(), "{carried}");
    h.stop().await;
}

/// `delivery.test.ts:1988` (messages whose starting turn Stop canceled are
/// kept when a later message reopens the queue): a queued message starts a
/// turn, and a Stop cancels it before the CLI says it started. The message
/// is not lost with the turn: it goes first with the message that comes
/// next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_whose_starting_turn_a_stop_canceled_goes_with_the_next_one() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let report = from_agent(&agent, "the report", "queue");
    let report_id = report["messageId"].clone();
    // Answered at admission (Paseo 0.19.1's receipt), before its turn.
    let sent = h.send(report).await;
    assert_eq!(sent["deliveryStatus"], "queued", "{sent}");
    let starting = cli.prompt().await;
    assert!(starting.text.contains("the report"), "{starting:?}");

    let stop = h.aside(stop_request(&agent));
    assert_eq!(
        cli.interrupt().await.as_deref(),
        Some(starting.turn_id.as_str())
    );
    let later = h.send(from_agent(&agent, "later", "queue")).await;
    assert_eq!(later["disposition"], "queued", "{later}");
    cli.canceled(&starting.turn_id);
    let _ = stop.await.unwrap();

    let next = cli.prompt().await;
    assert!(
        in_order(&next.text, &["\nthe report\n", "\nlater\n"]),
        "{next:?}"
    );
    cli.started(&next.turn_id);
    cli.reply(&next.turn_id, "read both");
    cli.complete(&next.turn_id);
    let wait = h.wait(&agent, &report_id, 5_000).await;
    assert_eq!(wait["turnId"], next.turn_id.as_str(), "{wait}");
    assert_eq!(wait["lastMessage"], "read both", "{wait}");
    h.stop().await;
}

/// The brief's known gap in the hand-back above: a Stop lands after the
/// prompt is written and before the pump reports the batch, and the CLI
/// says the turn was canceled before it says the turn started. The message
/// is still claimed, so the hand-back must not skip it; it waits, held, and
/// goes after the next prompt's turn. It is not bound to the canceled turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_before_the_pump_reports_its_batch_hands_the_message_back() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let gate = h.barriers.arm("dispatch-sent");
    let report = from_agent(&agent, "the report", "queue");
    let report_id = report["messageId"].clone();
    let sent = h.aside(report);
    reached(&gate, "dispatch-sent").await;

    // The prompt is with the CLI. The pump is paused before it reports
    // Started, so the message is still only claimed.
    let starting = cli.prompt().await;
    let stop = h.aside(stop_request(&agent));
    assert_eq!(
        cli.interrupt().await.as_deref(),
        Some(starting.turn_id.as_str())
    );
    // Canceled, and not started: the hand-back is the only thing that
    // keeps the message.
    cli.canceled(&starting.turn_id);
    let stopped = stop.await.unwrap();
    assert_eq!(stopped["agent"]["status"], "idle", "{stopped}");
    gate.release();

    let reply = sent.await.unwrap();
    assert_eq!(reply["accepted"], true, "{reply}");
    let held = h.wait(&agent, &report_id, 300).await;
    assert_eq!(
        held["status"], "timeout",
        "the message was bound to the canceled turn: {held}"
    );

    let go = h.aside(person(&agent, "go on"));
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "go on", "it runs alone: {alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let next = cli.prompt().await;
    assert!(
        marked(&next.text, "the report"),
        "the message was lost with the canceled turn: {next:?}"
    );
    cli.started(&next.turn_id);
    let carried = h.wait(&agent, &report_id, 300).await;
    assert_eq!(carried["turnId"], next.turn_id.as_str(), "{carried}");
    h.stop().await;
}

/// The same, with nothing coming after the Stop: the message is held, as
/// anything a Stop holds, and goes after the agent's next prompt's turn.
/// Once the CLI has said the turn started, a Stop hands nothing back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_handed_back_by_a_stop_is_held_for_the_next_prompt() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let report = from_agent(&agent, "the report", "queue");
    let report_id = report["messageId"].clone();
    h.send(report).await;
    let starting = cli.prompt().await;
    let stop = h.aside(stop_request(&agent));
    cli.interrupt().await;
    cli.canceled(&starting.turn_id);
    assert_eq!(stop.await.unwrap()["agent"]["status"], "idle");
    assert!(quiet(&mut cli).await, "it started again by itself");
    let held = h.wait(&agent, &report_id, 300).await;
    assert_eq!(held["status"], "timeout", "{held}");

    let go = h.aside(person(&agent, "go on"));
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "go on", "it runs alone: {alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let next = cli.prompt().await;
    assert!(marked(&next.text, "the report"), "{next:?}");
    // This time the CLI says the turn started before the Stop.
    cli.started(&next.turn_id);
    let stop = h.aside(stop_request(&agent));
    cli.interrupt().await;
    cli.canceled(&next.turn_id);
    let _ = stop.await.unwrap();
    let after = h.aside(person(&agent, "and now"));
    let last = cli.prompt().await;
    assert_eq!(last.text, "and now", "{last:?}");
    cli.started(&last.turn_id);
    assert_eq!(after.await.unwrap()["accepted"], true);
    cli.complete(&last.turn_id);
    assert!(quiet(&mut cli).await, "something came back: a prompt");
    h.stop().await;
}

/// A Stop lands while an agent's interrupt is being sent (waiting for the
/// turn it replaces to end). Its batch is handed back, held; its sender,
/// waiting to hear where it went, is told at once that it is queued, not
/// after waiting out its wait (Paseo's `handBack` always reports a change,
/// `delivery.ts:623-629`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_hears_at_once_when_a_stop_holds_its_batch_in_flight() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let cut = h.aside(from_agent(&agent, "cut in", "interrupt"));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    let stop = h.aside(stop_request(&agent));
    tokio::time::sleep(Duration::from_millis(200)).await;
    cli.canceled(&t);
    assert_eq!(stop.await.unwrap()["agent"]["status"], "idle");
    let stopped = Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(3), cut)
        .await
        .expect("the sender waited out its wait")
        .unwrap();
    assert_eq!(reply["disposition"], "queued", "held: {reply}");
    assert!(stopped.elapsed() < Duration::from_secs(3));
    assert!(quiet(&mut cli).await, "it started after the Stop");
    h.stop().await;
}

/// `delivery.test.ts:1988`, for a person's queued prompt: a Stop that
/// cancels the turn it started, before the CLI said it started, gives it
/// back held, as it does another agent's message (Paseo keeps every message
/// of a queued batch until the provider confirms the start). Only a
/// person's direct prompt, which they saw go, is not given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_queued_prompt_whose_start_a_stop_canceled_is_kept() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let mut queued = person(&agent, "when you are done");
    queued["activeTurnBehavior"] = "queue".into();
    let queued_id = queued["messageId"].clone();
    assert_eq!(h.send(queued).await["disposition"], "queued");
    cli.complete(&t);
    let starting = cli.prompt().await;
    assert_eq!(starting.text, "when you are done", "{starting:?}");
    let stop = h.aside(stop_request(&agent));
    cli.interrupt().await;
    cli.canceled(&starting.turn_id);
    assert_eq!(stop.await.unwrap()["agent"]["status"], "idle");
    assert!(quiet(&mut cli).await, "it started again by itself");
    let held = h.wait(&agent, &queued_id, 300).await;
    assert_eq!(held["status"], "timeout", "lost with its turn: {held}");

    let go = h.aside(person(&agent, "go on"));
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "go on", "{alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let again = cli.prompt().await;
    assert_eq!(again.text, "when you are done", "{again:?}");
    cli.started(&again.turn_id);
    let carried = h.wait(&agent, &queued_id, 300).await;
    assert_eq!(carried["turnId"], again.turn_id.as_str(), "{carried}");
    h.stop().await;
}

/// `agent-manager.test.ts:8017` (onStop ignores a replacing prompt): a
/// prompt that replaces the turn holds nothing, so a message queued
/// meanwhile goes when the replacement ends; a Stop holds what waits.
/// `:7899` on the way: the message does not start in the gap between the
/// turn cut off and its replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_holds_what_waits_and_a_replacing_prompt_does_not() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let cut = from_agent(&agent, "cut in", "interrupt");
    let cut_id = cut["messageId"].clone();
    let cut = h.aside(cut);
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    let after = h.send(from_agent(&agent, "after", "queue")).await;
    assert_eq!(after["disposition"], "queued", "{after}");
    cli.canceled(&t);
    let u = cli.prompt().await;
    assert!(u.text.contains("cut in"), "{u:?}");
    assert!(!u.text.contains("after"), "admitted after it: {u:?}");
    cli.started(&u.turn_id);
    // Answered at admission, with its receipt; its turn is the new one.
    assert_eq!(cut.await.unwrap()["activeTurnBehavior"], "interrupt");
    let bound = h.wait(&agent, &cut_id, 300).await;
    assert_eq!(bound["turnId"], u.turn_id.as_str(), "{bound}");
    assert!(quiet(&mut cli).await, "the queued message did not wait");
    cli.complete(&u.turn_id);
    let v = cli.prompt().await;
    assert!(v.text.contains("after"), "{v:?}");
    cli.started(&v.turn_id);

    let held = from_agent(&agent, "held", "queue");
    let held_id = held["messageId"].clone();
    h.send(held).await;
    let stop = h.aside(stop_request(&agent));
    assert_eq!(cli.interrupt().await.as_deref(), Some(v.turn_id.as_str()));
    cli.canceled(&v.turn_id);
    assert_eq!(stop.await.unwrap()["agent"]["status"], "idle");
    assert!(quiet(&mut cli).await, "a held message started a turn");
    let wait = h.wait(&agent, &held_id, 300).await;
    assert_eq!(wait["status"], "timeout", "{wait}");
    h.stop().await;
}

/// `delivery.test.ts:1645` and `:1662` (design-030 S4): a person's prompt
/// runs alone, raw, and so does a slash command; what was queued waits on,
/// and goes once that turn has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_prompt_and_a_slash_command_run_alone_and_the_queue_waits() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    h.send(from_agent(&agent, "the report", "queue")).await;
    let command = h.aside(person(&agent, "/compact"));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    cli.canceled(&t);
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "/compact", "the provider reads it raw");
    cli.started(&alone.turn_id);
    assert_eq!(command.await.unwrap()["disposition"], "interrupted");
    assert!(quiet(&mut cli).await, "the report did not wait");
    cli.complete(&alone.turn_id);
    let report = cli.prompt().await;
    assert!(marked(&report.text, "the report"), "{report:?}");
    cli.started(&report.turn_id);

    h.send(from_agent(&agent, "a second report", "queue")).await;
    let go = person(&agent, "go on");
    let go_id = go["messageId"].as_str().unwrap().to_string();
    let go = h.aside(go);
    cli.interrupt().await;
    cli.canceled(&report.turn_id);
    let own = cli.prompt().await;
    assert_eq!(own.text, "go on", "raw, alone: {own:?}");
    assert_eq!(own.message_id, go_id);
    cli.started(&own.turn_id);
    let reply = go.await.unwrap();
    assert_eq!(reply["turnId"], own.turn_id.as_str(), "{reply}");
    assert!(quiet(&mut cli).await, "the second report did not wait");
    cli.complete(&own.turn_id);
    let second = cli.prompt().await;
    assert!(
        in_order(
            &second.text,
            &["a second report\n\n<paseo-message kind=\"agent-message\""]
        ),
        "{second:?}"
    );
    cli.started(&second.turn_id);

    // Each is a row of its own: the report as from its agent, the person's
    // as what they typed.
    let rows = h.timeline(&agent).await;
    let said = |row: &&Value| row["type"] == "user_message" && row["text"] == "go on";
    assert_eq!(rows.iter().filter(said).count(), 1, "{rows:#?}");
    let reported = |row: &&Value| row["agentMessage"]["text"] == "a second report";
    assert_eq!(rows.iter().filter(reported).count(), 1, "{rows:#?}");
    h.stop().await;
}

/// Design-031 commit 19: what a Stop holds outlives the agent's CLI. The
/// CLI exits, nothing starts by itself, and the agent's next prompt starts
/// a new CLI and runs alone; what was held goes after its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_messages_outlive_the_cli_and_go_after_the_next_prompt_in_a_new_one() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let report = from_agent(&agent, "the report", "queue");
    let report_id = report["messageId"].clone();
    h.send(report).await;
    let stop = h.aside(stop_request(&agent));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    cli.canceled(&t);
    assert_eq!(stop.await.unwrap()["agent"]["status"], "idle");
    cli.exit(None);
    h.until(&agent, "its CLI has exited", |a| a["status"] == "closed")
        .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        h.steerable.try_next().is_none(),
        "a held message started a CLI"
    );
    let held = h.wait(&agent, &report_id, 300).await;
    assert_eq!(held["status"], "timeout", "still waiting: {held}");

    let go = h.aside(person(&agent, "go on"));
    let mut again = h.steerable.next().await;
    let alone = again.prompt().await;
    assert_eq!(alone.text, "go on", "it runs alone: {alone:?}");
    again.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["turnId"], alone.turn_id.as_str());
    again.complete(&alone.turn_id);
    let next = again.prompt().await;
    assert!(marked(&next.text, "the report"), "{next:?}");
    again.started(&next.turn_id);
    let carried = h.wait(&agent, &report_id, 300).await;
    assert_eq!(carried["turnId"], next.turn_id.as_str(), "{carried}");
    h.stop().await;
}

/// Design-031 commit 19: a message queued behind a turn is the agent's, not
/// its CLI's. The CLI exits with the turn unfinished: the turn is over, the
/// message starts a new CLI, and has its turn there. A message for an agent
/// whose CLI is gone starts one too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_message_starts_a_new_cli_when_the_agents_cli_has_exited() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let after = from_agent(&agent, "after the crash", "queue");
    let after_id = after["messageId"].clone();
    h.send(after).await;
    cli.exit(Some("crashed"));
    let mut second = h.steerable.next().await;
    let next = second.prompt().await;
    assert!(marked(&next.text, "after the crash"), "{next:?}");
    assert_ne!(next.turn_id, t);
    second.started(&next.turn_id);
    second.reply(&next.turn_id, "read it");
    second.complete(&next.turn_id);
    let wait = h.wait(&agent, &after_id, 5_000).await;
    assert_eq!(wait["turnId"], next.turn_id.as_str(), "{wait}");
    assert_eq!(wait["lastMessage"], "read it", "{wait}");

    second.exit(None);
    h.until(&agent, "its CLI has exited", |a| a["status"] == "closed")
        .await;
    let again = from_agent(&agent, "and again", "queue");
    let again_id = again["messageId"].clone();
    let again = h.aside(again);
    let mut third = h.steerable.next().await;
    let last = third.prompt().await;
    assert!(marked(&last.text, "and again"), "{last:?}");
    third.started(&last.turn_id);
    let reply = again.await.unwrap();
    assert_eq!(reply["deliveryStatus"], "queued", "{reply}");
    let bound = h.wait(&agent, &again_id, 300).await;
    assert_eq!(bound["turnId"], last.turn_id.as_str(), "{bound}");
    h.stop().await;
}

/// Design-031 commit 19: deleting an agent is the one thing that ends what
/// waits in its inbox, and whoever waits on a message there is told why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_an_agent_tells_who_waits_on_a_message_queued_for_it() {
    let mut h = harness().await;
    let (agent, mut cli, _t) = running_turn(&mut h, "controlled").await;

    let queued = from_agent(&agent, "too late", "queue");
    let queued_id = queued["messageId"].clone();
    h.send(queued).await;
    let wait = h.aside(json!({"type": "wait_for_finish_request", "agentId": agent,
                              "messageId": queued_id, "timeoutMs": 10_000}));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let deleted = json!({"type": "delete_agent_request", "agentId": agent,
                         "requestId": uuid::Uuid::new_v4().to_string()});
    h.client.request(deleted, WITHIN).await.expect("delete");
    let told = wait.await.unwrap();
    assert_eq!(told["status"], "error", "{told}");
    assert_eq!(
        told["error"], "The agent was deleted before the message was delivered",
        "{told}"
    );
    cli.shutdown().await;
    assert!(h.steerable.try_next().is_none(), "it started a CLI");
    h.stop().await;
}

/// Paseo 0.19.1 clears an archived agent's queue (`clearRecipient` in its
/// archive callback, `bootstrap.ts:1562-1566`): a message still queued for
/// an agent that is then archived is rejected, and who waits on it is told
/// why; it starts no CLI, and the agent stays archived. A message sent
/// after the archiving unarchives it, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archiving_an_agent_clears_what_is_queued_for_it() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let queued = from_agent(&agent, "wake up", "queue");
    let queued_id = queued["messageId"].clone();
    h.send(queued).await;
    let archive = h.aside(json!({"type": "archive_agent_request", "agentId": agent,
                                 "requestId": uuid::Uuid::new_v4().to_string()}));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    cli.canceled(&t);
    cli.shutdown().await;
    cli.exit(None);
    let archived = archive.await.unwrap();
    assert!(archived["archivedAt"].is_string(), "{archived}");

    let told = h.wait(&agent, &queued_id, 300).await;
    assert_eq!(told["status"], "error", "{told}");
    assert_eq!(
        told["error"], "The agent was archived before the message was delivered",
        "{told}"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(h.steerable.try_next().is_none(), "it started a CLI");
    let now = h.fetch(&agent).await;
    assert!(now["archivedAt"].is_string(), "{now}");

    h.send(from_agent(&agent, "and now", "queue")).await;
    let mut second = h.steerable.next().await;
    let next = second.prompt().await;
    assert!(marked(&next.text, "and now"), "{next:?}");
    h.stop().await;
}

async fn reached(gate: &burrow_protocol::barrier::Gate, point: &str) {
    tokio::time::timeout(Duration::from_secs(10), gate.reached())
        .await
        .unwrap_or_else(|_| panic!("the daemon never got to {point}"));
}

/// The rows of the agent's timeline that are another agent's message `text`.
async fn rows_of(h: &mut Harness, agent: &str, text: &str) -> usize {
    let rows = h.timeline(agent).await;
    let said = |row: &&Value| row["agentMessage"]["text"] == text;
    rows.iter().filter(said).count()
}

/// Design-031 commit 20, and `agent-manager.test.ts` "steers a send that
/// arrives while the previous turn is still starting": a steer names the
/// turn it is for, and is in that turn once the CLI says so, not when it is
/// sent. Until then a wait on it has no turn and the timeline no row (its
/// sender is answered at admission, with its receipt); then it is one row
/// in that turn, and nothing was interrupted. The turn need not have said
/// it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_is_in_its_turn_once_the_cli_says_so() {
    let mut h = harness().await;
    let agent = h.create("controlled").await;
    h.send(person(&agent, "first")).await;
    let mut cli = h.steerable.next().await;
    let t = cli.prompt().await.turn_id;

    let steer = from_agent(&agent, "second", "steer");
    let steer_id = steer["messageId"].clone();
    let reply = h.send(steer).await;
    assert_eq!(reply["activeTurnBehavior"], "steer", "{reply}");
    let sent = cli.steer().await;
    assert_eq!(sent.expected.as_deref(), Some(t.as_str()));
    assert!(marked(&sent.text, "second"), "{sent:?}");
    let waited = h.wait(&agent, &steer_id, 300).await;
    assert!(waited["turnId"].is_null(), "too early: {waited}");
    assert_eq!(rows_of(&mut h, &agent, "second").await, 0);

    cli.steered(&sent.message_id, SteerAnswer::Joined);
    let waited = h.wait(&agent, &steer_id, 300).await;
    assert_eq!(waited["turnId"], t.as_str(), "{waited}");
    assert_eq!(rows_of(&mut h, &agent, "second").await, 1);
    assert!(quiet(&mut cli).await, "an interrupt or a second prompt");
    cli.started(&t);
    let now = h.fetch(&agent).await;
    assert_eq!(now["activeTurn"]["turnId"], t.as_str(), "{now}");
    h.stop().await;
}

/// `delivery.test.ts:1337` (a steer that misses the turn's end goes again
/// with the messages it carries), and `agent-manager.test.ts` "starts its
/// own turn when the previous turn fails to start under a steer send": the
/// CLI had moved on when the steer reached it, or the turn ended with the
/// steer unanswered. The batch is not in the turn that ended, is not
/// steered into another, and interrupts nothing: it goes again, as one new
/// turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_whose_turn_ended_first_goes_again_as_a_new_turn() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    h.send(from_agent(&agent, "the report", "queue")).await;
    let correction = from_agent(&agent, "a correction", "steer");
    let correction_id = correction["messageId"].clone();
    h.send(correction).await;
    let sent = cli.steer().await;
    assert_eq!(sent.expected.as_deref(), Some(t.as_str()));
    assert!(
        in_order(&sent.text, &["\nthe report\n", "\na correction\n"]),
        "{sent:?}"
    );
    cli.complete(&t);
    cli.steered(&sent.message_id, SteerAnswer::TurnChanged);
    let again = cli.prompt().await;
    assert!(
        in_order(&again.text, &["\nthe report\n", "\na correction\n"]),
        "{again:?}"
    );
    assert_eq!(again.message_id, sent.message_id);
    let bound = h.wait(&agent, &correction_id, 300).await;
    assert_eq!(bound["turnId"], again.turn_id.as_str(), "{bound}");
    assert_eq!(rows_of(&mut h, &agent, "a correction").await, 1);

    // That turn fails before it starts, under a steer nobody answered.
    let more = from_agent(&agent, "one more", "steer");
    let more_id = more["messageId"].clone();
    h.send(more).await;
    let sent = cli.steer().await;
    assert_eq!(sent.expected.as_deref(), Some(again.turn_id.as_str()));
    cli.fail(&again.turn_id, "the turn could not start");
    let own = cli.prompt().await;
    assert!(marked(&own.text, "one more"), "{own:?}");
    cli.started(&own.turn_id);
    let bound = h.wait(&agent, &more_id, 300).await;
    assert_eq!(bound["turnId"], own.turn_id.as_str(), "{bound}");
    h.stop().await;
}

/// Design-030 S5 (`delivery.ts:738-745` at v0.19.1, and
/// `delivery.test.ts:3512`): an agent's steer the CLI will not take into
/// the turn does not cut the turn off. It loses its urgency, waits for the
/// turn's end, and starts the next turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_steer_the_cli_refuses_waits_for_the_turns_end() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let steer = from_agent(&agent, "listen", "steer");
    let steer_id = steer["messageId"].clone();
    let steer = h.aside(steer);
    let sent = cli.steer().await;
    cli.steered(&sent.message_id, SteerAnswer::Refused("in review".into()));
    assert!(quiet(&mut cli).await, "cut off, or steered again");
    let now = h.fetch(&agent).await;
    assert_eq!(now["activeTurn"]["turnId"], t.as_str(), "{now}");
    assert_eq!(rows_of(&mut h, &agent, "listen").await, 0);
    cli.complete(&t);
    let next = cli.prompt().await;
    assert!(marked(&next.text, "listen"), "{next:?}");
    cli.started(&next.turn_id);
    assert_eq!(steer.await.unwrap()["accepted"], true);
    let carried = h.wait(&agent, &steer_id, 300).await;
    assert_eq!(carried["turnId"], next.turn_id.as_str(), "{carried}");
    assert_eq!(rows_of(&mut h, &agent, "listen").await, 1);
    h.stop().await;
}

/// Design-031 commit 20, for a person's steer, which may still replace the
/// turn (a direct prompt's `replaceRunning` defaults to true,
/// `agent-prompt.ts:561` at v0.19.1): a steer the CLI will not take into
/// the turn, which runs on, replaces exactly that turn: one interrupt,
/// naming it, and one new turn with the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_steer_the_cli_refuses_replaces_its_turn() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let steer = h.aside(person_steer(&agent, "listen"));
    let sent = cli.steer().await;
    cli.steered(&sent.message_id, SteerAnswer::Refused("in review".into()));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    cli.canceled(&t);
    let next = cli.prompt().await;
    assert_eq!(next.text, "listen", "{next:?}");
    cli.started(&next.turn_id);
    let reply = steer.await.unwrap();
    assert_eq!(reply["disposition"], "interrupted", "{reply}");
    assert_eq!(reply["turnId"], next.turn_id.as_str(), "{reply}");
    let rows = h.timeline(&agent).await;
    let said = |row: &&Value| row["type"] == "user_message" && row["text"] == "listen";
    assert_eq!(rows.iter().filter(said).count(), 1, "{rows:#?}");
    assert!(quiet(&mut cli).await, "a second interrupt or prompt");
    h.stop().await;
}

/// `agent-manager.test.ts` "does not replace a newer foreground turn after
/// unavailable steer fallback is admitted": the CLI refuses a person's
/// steer, and by the time the daemon acts on that, the steer's turn has
/// ended and the CLI has started a run of its own. That run is not cut off
/// for a refusal that was about another turn, and the steer is not sent
/// into it either: a person's prompt is sent once, and fails with
/// `AgentTurnChangedError` (`delivery.ts:1403-1407` at v0.19.1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_steer_does_not_replace_a_newer_turn() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let gate = h.barriers.arm("steer-fallback");
    let steer = h.aside(person_steer(&agent, "listen"));
    let sent = cli.steer().await;
    cli.steered(&sent.message_id, SteerAnswer::Refused("in review".into()));
    reached(&gate, "steer-fallback").await;
    cli.complete(&t);
    cli.self_started("own-1");
    let own = h
        .until(&agent, "the CLI's own run is the agent's turn", |a| {
            a["activeTurn"]["turnId"].as_str().is_some_and(|id| id != t)
        })
        .await;
    gate.release();

    let reply = steer.await.unwrap();
    assert_eq!(reply["accepted"], false, "{reply}");
    assert_eq!(
        reply["error"], "Active turn changed before steering could be delivered",
        "{reply}"
    );
    assert!(quiet(&mut cli).await, "interrupted, or steered into");
    let now = h.fetch(&agent).await;
    assert_eq!(now["activeTurn"]["turnId"], own["activeTurn"]["turnId"]);
    h.stop().await;
}

/// `agent-manager.test.ts` "ambiguous steer failure leaves the active turn
/// untouched", with 0.19.1's delivery (`delivery.ts:752-758`;
/// `delivery.test.ts:3512`, "transient ... RPC errors"): a steer the CLI
/// does not answer while its turn runs on, or answers without saying
/// whether the message is in, fails. The turn is not interrupted; the
/// message is not dropped but held, with what else waits, and its sender is
/// told it is queued. Nothing goes when the turn ends; the agent's next
/// prompt reopens the inbox, and what it holds goes after that turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_with_no_clear_answer_is_held_and_goes_after_the_next_prompt() {
    let mut h = harness_timed(|timing| timing.steer_grace = Duration::from_millis(400)).await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let unanswered = from_agent(&agent, "first try", "steer");
    let first_id = unanswered["messageId"].clone();
    let reply = h.client.request(unanswered, WITHIN).await.expect("send");
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["deliveryStatus"], "queued", "{reply}");
    let sent = cli.steer().await;
    // Past the grace it is held; an answer that comes after all changes
    // nothing.
    tokio::time::sleep(Duration::from_millis(800)).await;
    cli.steered(&sent.message_id, SteerAnswer::Joined);

    let unclear = h.aside(from_agent(&agent, "second try", "steer"));
    let sent = cli.steer().await;
    assert!(
        in_order(&sent.text, &["\nfirst try\n", "\nsecond try\n"]),
        "the held one goes first: {sent:?}"
    );
    let lost = SteerAnswer::Failed("connection lost after delivery".into());
    cli.steered(&sent.message_id, lost);
    let reply = unclear.await.unwrap();
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["deliveryStatus"], "queued", "{reply}");

    assert!(quiet(&mut cli).await, "an interrupt or a prompt");
    let now = h.fetch(&agent).await;
    assert_eq!(now["activeTurn"]["turnId"], t.as_str(), "{now}");
    cli.complete(&t);
    assert!(quiet(&mut cli).await, "sent again when the turn ended");
    assert_eq!(rows_of(&mut h, &agent, "first try").await, 0);
    assert_eq!(rows_of(&mut h, &agent, "second try").await, 0);

    let go = h.aside(person(&agent, "go on"));
    let alone = cli.prompt().await;
    assert_eq!(alone.text, "go on", "{alone:?}");
    cli.started(&alone.turn_id);
    assert_eq!(go.await.unwrap()["accepted"], true);
    cli.complete(&alone.turn_id);
    let again = cli.prompt().await;
    assert!(
        in_order(&again.text, &["\nfirst try\n", "\nsecond try\n"]),
        "{again:?}"
    );
    cli.started(&again.turn_id);
    let carried = h.wait(&agent, &first_id, 300).await;
    assert_eq!(carried["turnId"], again.turn_id.as_str(), "{carried}");
    h.stop().await;
}

/// `agent-manager.test.ts` "steers a tracked autonomous turn without
/// creating a replacement run": a steer into a run the CLI started by
/// itself names that run as its adapter does, and joins it; nothing is
/// interrupted and no turn is started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_into_a_run_the_cli_started_by_itself_names_that_run() {
    let mut h = harness().await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    cli.self_started("own-1");
    let running = h
        .until(&agent, "the CLI's own run is the agent's turn", |a| {
            a["activeTurn"]["turnId"].is_string()
        })
        .await;
    let own = running["activeTurn"]["turnId"].clone();
    let steer = from_agent(&agent, "a follow-up", "steer");
    let steer_id = steer["messageId"].clone();
    h.send(steer).await;
    let sent = cli.steer().await;
    assert_eq!(sent.expected.as_deref(), Some("own-1"), "{sent:?}");
    cli.steered(&sent.message_id, SteerAnswer::Joined);
    let bound = h.wait(&agent, &steer_id, 300).await;
    assert_eq!(bound["turnId"], own, "{bound}");
    assert_eq!(rows_of(&mut h, &agent, "a follow-up").await, 1);
    assert!(quiet(&mut cli).await, "an interrupt or a prompt");
    assert_eq!(h.fetch(&agent).await["activeTurn"]["turnId"], own);
    h.stop().await;
}

/// The same message, asking for the agent to be in `mode` for it.
fn in_mode(mut message: Value, mode: &str) -> Value {
    message["sessionMode"] = mode.into();
    message
}

/// `delivery.test.ts:529` (conflicting modes dispatch on separate turn ends
/// without changing the active turn mode): a queued message's mode is the
/// agent's when the message's turn begins, not while it waits; and two
/// queued messages that ask for different modes are two turns. A mode the
/// agent does not have refuses the send.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_messages_mode_is_the_agents_when_its_turn_begins() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    let planned = in_mode(from_agent(&agent, "plan it", "queue"), "plan");
    h.send(planned).await;
    let plain = in_mode(from_agent(&agent, "do it", "queue"), "default");
    h.send(plain).await;
    let unknown = in_mode(from_agent(&agent, "what", "queue"), "no-such-mode");
    let refused = h.client.request(unknown, WITHIN).await.expect("send");
    assert_eq!(refused["accepted"], false, "{refused}");
    assert_eq!(refused["error"], "Unknown mode 'no-such-mode'", "{refused}");
    assert!(quiet(&mut cli).await, "the running turn's mode was changed");
    assert_eq!(h.fetch(&agent).await["currentModeId"], "default");

    cli.complete(&t);
    assert_eq!(cli.mode().await, "plan");
    let first = cli.prompt().await;
    assert!(marked(&first.text, "plan it"), "{first:?}");
    assert!(!first.text.contains("do it"), "another mode: {first:?}");
    cli.started(&first.turn_id);
    assert_eq!(h.fetch(&agent).await["currentModeId"], "plan");
    assert!(quiet(&mut cli).await, "the second mode did not wait");

    cli.complete(&first.turn_id);
    assert_eq!(cli.mode().await, "default");
    let second = cli.prompt().await;
    assert!(marked(&second.text, "do it"), "{second:?}");
    assert!(!second.text.contains("what"), "refused: {second:?}");
    assert_eq!(h.fetch(&agent).await["currentModeId"], "default");
    h.stop().await;
}

/// `delivery.test.ts:578` (each interrupt releases at admission and keeps
/// its own mode choice): interrupts sent back to back are each their own
/// prompt, in order, each in the mode it asked for, set once the turn it
/// cuts off has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_interrupt_starts_its_turn_in_the_mode_it_asked_for() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;
    let cut = |text: &str, mode: &str| in_mode(from_agent(&agent, text, "interrupt"), mode);

    let a = h.aside(cut("first cut", "plan"));
    assert_eq!(cli.interrupt().await.as_deref(), Some(t.as_str()));
    assert_eq!(h.fetch(&agent).await["currentModeId"], "default");
    cli.canceled(&t);
    assert_eq!(cli.mode().await, "plan");
    let first = cli.prompt().await;
    assert!(first.text.contains("first cut"), "{first:?}");
    cli.started(&first.turn_id);
    assert_eq!(a.await.unwrap()["activeTurnBehavior"], "interrupt");

    let c = h.aside(cut("second cut", "default"));
    assert_eq!(
        cli.interrupt().await.as_deref(),
        Some(first.turn_id.as_str())
    );
    let d = h.aside(cut("third cut", "plan"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    cli.canceled(&first.turn_id);
    assert_eq!(cli.mode().await, "default");
    let second = cli.prompt().await;
    assert!(second.text.contains("second cut"), "{second:?}");
    assert!(!second.text.contains("third cut"), "its own: {second:?}");
    cli.started(&second.turn_id);
    assert_eq!(
        cli.interrupt().await.as_deref(),
        Some(second.turn_id.as_str())
    );
    cli.canceled(&second.turn_id);
    assert_eq!(cli.mode().await, "plan");
    let third = cli.prompt().await;
    assert!(third.text.contains("third cut"), "{third:?}");
    cli.started(&third.turn_id);
    for reply in [c, d] {
        assert_eq!(reply.await.unwrap()["activeTurnBehavior"], "interrupt");
    }
    assert_eq!(h.fetch(&agent).await["currentModeId"], "plan");
    h.stop().await;
}

/// `delivery.test.ts:36`: messages queued for an idle agent reach it in one
/// prompt once the quiet window (the daemon's `Timing::inbox_quiet`) has
/// passed since the last of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_queued_for_an_idle_agent_start_one_turn_after_the_quiet_window() {
    let window = Duration::from_millis(600);
    let mut h = harness_with(window).await;
    let (agent, mut cli) = idle_agent(&mut h).await;

    let one = from_agent(&agent, "one", "queue");
    let one_id = one["messageId"].clone();
    let one = h.aside(one);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let last_sent = Instant::now();
    let two = from_agent(&agent, "two", "queue");
    let two_id = two["messageId"].clone();
    let two = h.aside(two);
    let both = cli.prompt().await;
    assert!(
        last_sent.elapsed() >= window - Duration::from_millis(50),
        "sent {:?} after the last, before the window closed",
        last_sent.elapsed()
    );
    assert!(in_order(&both.text, &["\none\n", "\ntwo\n"]), "{both:?}");
    cli.started(&both.turn_id);
    for (reply, id) in [(one, one_id), (two, two_id)] {
        let reply = reply.await.unwrap();
        assert_eq!(reply["deliveryStatus"], "queued", "{reply}");
        let bound = h.wait(&agent, &id, 300).await;
        assert_eq!(bound["turnId"], both.turn_id.as_str(), "{bound}");
    }
    assert!(quiet(&mut cli).await, "a second turn");
    h.stop().await;
}

/// A send whose answer the test does not wait for.
fn fire(h: &Harness, request: Value) {
    let address = h.running.local_addr.to_string();
    tokio::spawn(async move {
        let mut client = Client::connect(&address).await.expect("connect");
        let _ = client.request(request, WITHIN).await;
        client.close().await;
    });
}

/// A direct prompt still waiting behind a batch the pump has not taken.
/// Later direct prompts line up behind it. Sending it again is the same
/// prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_prompt_still_waiting_is_not_admitted_again() {
    let mut h = harness().await;
    let (agent, _cli, _turn) = running_turn(&mut h, "controlled").await;

    let gate = h.barriers.arm("queue-drain");
    let mut first = person(&agent, "the one");
    fire(&h, first.clone());
    reached(&gate, "queue-drain").await;

    // More direct prompts line up behind it, under the cap. It is still
    // waiting, so the same id is not a second prompt.
    for n in 0..8 {
        let admitted = h.barriers.arm("admitted");
        fire(&h, person(&agent, &format!("other {n}")));
        reached(&admitted, "admitted").await;
        if n + 1 < 8 {
            admitted.release();
        }
    }

    let reply = h
        .client
        .request(first.clone(), Some(Duration::from_secs(2)))
        .await
        .expect("the retry was not answered while its first copy still waits");
    assert_eq!(
        reply["disposition"], "duplicate",
        "the waiting prompt was admitted again: {reply}"
    );
    // The same id with other content is another send: refused, as Paseo's
    // `agent_request_key_conflict`.
    first["text"] = "the one, changed".into();
    let reply = (h.client)
        .request(first, Some(Duration::from_secs(2)))
        .await
        .expect("answered");
    assert_eq!(reply["accepted"], false, "{reply}");
    assert_eq!(reply["error"], "agent_request_key_conflict", "{reply}");
    h.stop().await;
}

/// The queue cap is Paseo's store depth (`MAX_AGENT_QUEUE_DEPTH`,
/// `store.ts:5` at v0.19.1): it counts queued prompts, not a person's
/// direct ones, which never enter the store (`sendDirect`). With 100
/// queued, the 101st queued one is refused, and a person's prompt is still
/// taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cap_refuses_a_queued_prompt_and_not_a_persons_direct_one() {
    let mut h = harness().await;
    let (agent, mut cli, _turn) = running_turn(&mut h, "controlled").await;

    for n in 0..100 {
        let queued = from_agent(&agent, &format!("queued {n}"), "queue");
        let reply = h.send(queued).await;
        assert_eq!(reply["disposition"], "queued", "{reply}");
    }
    let extra = (h.client)
        .request(from_agent(&agent, "one too many", "queue"), WITHIN)
        .await
        .expect("answered");
    assert_eq!(extra["accepted"], false, "{extra}");
    let error = extra["error"].as_str().unwrap_or("");
    assert!(error.contains("100 prompts waiting"), "{extra}");

    let steer = h.aside(person_steer(&agent, "a person's word"));
    let sent = cli.steer().await;
    assert_eq!(sent.text, "a person's word", "{sent:?}");
    cli.steered(&sent.message_id, SteerAnswer::Joined);
    let reply = steer.await.unwrap();
    assert_eq!(reply["accepted"], true, "{reply}");
    assert_eq!(reply["disposition"], "steered", "{reply}");
    h.stop().await;
}

/// The cap counts a queued batch until its turn has started (Paseo removes
/// it from the store only once dispatch resolves, `delivery.ts:632-647`):
/// 100 queued prompts go as one batch, and until the CLI says that turn
/// started, another queued one is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cap_counts_a_batch_whose_turn_has_not_started() {
    let mut h = harness().await;
    let (agent, mut cli, t) = running_turn(&mut h, "controlled").await;

    for n in 0..100 {
        let queued = from_agent(&agent, &format!("queued {n}"), "queue");
        h.send(queued).await;
    }
    cli.complete(&t);
    let batch = cli.prompt().await;
    assert!(marked(&batch.text, "queued 99"), "one batch");
    let early = (h.client)
        .request(from_agent(&agent, "too early", "queue"), WITHIN)
        .await
        .expect("answered");
    assert_eq!(early["accepted"], false, "counted as gone: {early}");
    cli.started(&batch.turn_id);
    // Once the daemon has heard so, there is room again.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let later = (h.client)
            .request(from_agent(&agent, "after it started", "queue"), WITHIN)
            .await
            .expect("answered");
        if later["accepted"] == true {
            assert_eq!(later["disposition"], "queued", "{later}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{later}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.stop().await;
}

/// A steer is with the CLI and unanswered when the CLI exits. The session's
/// end is marked, and its cleanup waits for the pump, which is still in the
/// steer. The message is delivered on the next session without waiting out
/// the steer grace, and the sender is not told the CLI failed to answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_whose_session_exits_is_delivered_without_the_grace() {
    let mut h = harness().await;
    let (agent, mut cli, _turn) = running_turn(&mut h, "controlled").await;

    let gate = h.barriers.arm("session-exit");
    let steer = from_agent(&agent, "still owed", "steer");
    let steer_id = steer["messageId"].clone();
    let steer = h.aside(steer);
    let _sent = cli.steer().await;
    cli.exit(None);
    reached(&gate, "session-exit").await;
    let begun = Instant::now();
    gate.release();

    let mut second = tokio::time::timeout(Duration::from_secs(2), h.steerable.next())
        .await
        .expect("the steer waited out its grace after the session had ended");
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "waited {:?} after the session had ended",
        begun.elapsed()
    );
    let next = second.prompt().await;
    assert!(marked(&next.text, "still owed"), "{next:?}");
    second.started(&next.turn_id);
    let reply = steer.await.unwrap();
    assert_eq!(reply["accepted"], true, "{reply}");
    let bound = h.wait(&agent, &steer_id, 300).await;
    assert_eq!(bound["turnId"], next.turn_id.as_str(), "{bound}");
    h.stop().await;
}
