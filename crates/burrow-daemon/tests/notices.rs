//! Finish notices between two agents on one Burrow, in orders made by hand:
//! the child's CLI is driven by the test, and the notice code is paused at
//! named points (`notice-claim`, `notice-delivered`). Multi-threaded: a
//! pause point blocks its thread.
//!
//! The rule is Paseo 0.19.1's (`finish-subscriptions/`); the cases of its
//! `finish-subscriptions.test.ts` the rule touches are ported in
//! `burrow_protocol::notices`, by line, and here end to end.

use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_protocol::barrier::{Barriers, Gate};
use burrow_protocol::directory::AttentionReason;
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use burrow_provider::echo::EchoProvider;
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

struct Harness {
    running: Running,
    daemon: Arc<Daemon>,
    client: Client,
    cwd: std::path::PathBuf,
    sessions: Sessions,
    /// The sessions of `deaf`, a provider that cannot steer.
    deaf: Sessions,
    barriers: Barriers,
}

async fn harness() -> Harness {
    harness_with(Config::ephemeral()).await
}

async fn harness_with(config: Config) -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-notices-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let barriers = config.barriers.clone();
    let daemon = Daemon::open(config).unwrap();
    daemon.agents.register(Arc::new(EchoProvider {
        chunk_delay: Duration::from_millis(2),
        slow_delay: Duration::from_secs(30),
    }));
    let (controlled, sessions) = ControlledProvider::new("controlled");
    daemon.agents.register(Arc::new(controlled));
    let (deaf, deaf_sessions) = ControlledProvider::unsteerable("deaf");
    daemon.agents.register(Arc::new(deaf));
    let running = start(daemon.clone()).await.expect("start");
    let client = Client::connect(&running.local_addr.to_string())
        .await
        .expect("connect");
    Harness {
        running,
        daemon,
        client,
        cwd,
        sessions,
        deaf: deaf_sessions,
        barriers,
    }
}

/// One JSON-RPC call to the tools server as `token`'s agent.
fn rpc(url: &str, token: &str, name: &str, args: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": args}});
    let mut response = ureq::post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("Authorization", &format!("Bearer {token}"))
        .send(body.to_string())
        .expect("the server answers");
    let text = response.body_mut().read_to_string().unwrap();
    let json = (text.lines())
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&text);
    serde_json::from_str(json.trim()).unwrap_or_else(|_| panic!("not JSON-RPC: {text}"))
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

    /// `caller` sends `child` a prompt with its agent tools, asking to be
    /// told how it ends; the tool's answer.
    async fn prompt(&self, caller: &str, child: &str, text: &str, behavior: &str) -> Value {
        self.prompt_with(caller, child, text, behavior, true).await
    }

    /// [`Self::prompt`], asking to be told or not (`notify`).
    async fn prompt_with(
        &self,
        caller: &str,
        child: &str,
        text: &str,
        behavior: &str,
        notify: bool,
    ) -> Value {
        let url = self.daemon.mcp.url().expect("the tools server").to_string();
        let token = self.daemon.mcp.token(caller);
        let args = json!({"agentId": child, "prompt": text, "notifyOnFinish": notify,
                          "activeTurnBehavior": behavior});
        let reply =
            tokio::task::spawn_blocking(move || rpc(&url, &token, "send_agent_prompt", args))
                .await
                .unwrap();
        reply["result"].clone()
    }

    /// The notices `caller` has been sent so far, as its timeline has them.
    async fn notices(&mut self, caller: &str) -> Vec<Value> {
        let page = self
            .client
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": caller,
                       "direction": "tail", "limit": 100, "projection": "canonical"}),
                WITHIN,
            )
            .await
            .expect("timeline");
        (page["entries"].as_array().unwrap().iter())
            .map(|e| e["item"].clone())
            .filter(|item| {
                // Paseo 0.19.1's notice rows: `agent_finished` and so on.
                let name = item["name"].as_str().unwrap_or_default();
                name.starts_with("agent_") && name != "agent_message"
            })
            .collect()
    }

    /// Waits until a notice to `caller` mentions `text`; all its notices then.
    async fn told(&mut self, caller: &str, text: &str, what: &str) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let notices = self.notices(caller).await;
            if notices.iter().any(|n| n.to_string().contains(text)) {
                return notices;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what}: no notice mentions {text:?} within 10 s; the caller was told {notices:#?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn request(&mut self, mut request: Value) -> Value {
        request["requestId"] = uuid::Uuid::new_v4().to_string().into();
        let answer = self.client.request(request, WITHIN).await;
        answer.expect("answered")
    }

    /// Waits until `agent` runs a turn (`running`) or none.
    async fn until_running(&self, agent: &str, running: bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let now = (self.daemon)
                .read(|store| (store.agents.get(agent)).map(|a| a.active_turn.is_some()));
            if now == Some(running) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{agent} never ran {running}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `caller` creates a child on the controlled provider with its agent
    /// tools; the child's id and CLI, running the first prompt's turn.
    async fn create_child(&mut self, caller: &str) -> (String, Controller, String) {
        let url = self.daemon.mcp.url().expect("the tools server").to_string();
        let token = self.daemon.mcp.token(caller);
        let args = json!({"title": "Child", "provider": "controlled/test-1",
                          "initialPrompt": "go", "settings": {"modeId": "default"}});
        let made = tokio::task::spawn_blocking(move || rpc(&url, &token, "create_agent", args));
        let (made, (cli, t)) = tokio::join!(made, async {
            let mut cli = self.sessions.next().await;
            let t = cli.prompt().await.turn_id;
            cli.started(&t);
            (cli, t)
        });
        let made = made.unwrap();
        let child = (made["result"]["structuredContent"]["agentId"].as_str())
            .unwrap_or_else(|| panic!("no child: {made}"))
            .to_string();
        (child, cli, t)
    }

    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

async fn reached(gate: &Gate, point: &str) {
    tokio::time::timeout(Duration::from_secs(10), gate.reached())
        .await
        .unwrap_or_else(|_| panic!("the daemon never got to {point}"));
}

/// A caller (an echo agent), a child on the controlled provider running
/// turn T for the caller's first prompt, and the child's CLI.
async fn child_running_t(h: &mut Harness) -> (String, String, Controller, String) {
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    (caller, child, cli, t)
}

/// B2 (review-022b), local, on Paseo's rule: T ends with Q queued behind
/// it, so T's notice waits for Q's dispatch (`index.ts:264-272` at
/// v0.19.1); Q starts, and its subscription replaces T's
/// (`finish-subscriptions.test.ts:246`); the caller steers into Q, whose
/// subscription replaces Q's. The caller is told once, when Q ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_turn_is_left_to_the_prompt_dispatched_after_it() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    h.prompt(&caller, &child, "q", "queue").await;

    cli.reply(&t, "did t");
    cli.complete(&t);
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    // The tool answers once the CLI has said the steer is in.
    let (_, steered) = tokio::join!(h.prompt(&caller, &child, "more", "steer"), async {
        let steer = cli.steer().await;
        cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
        steer.text
    });
    assert!(steered.contains("more"), "{steered}");

    cli.reply(&q, "did q");
    cli.complete(&q);
    h.told(&caller, "did q", "Q's notice").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = h.notices(&caller).await;
    assert_eq!(notices.len(), 1, "{notices:#?}");
    h.stop().await;
}

/// B2 (review-022b), the single-turn case: T ends naturally and, before
/// its notice is decided, the caller sends an interrupting prompt, which
/// fails to reach the CLI. The caller must still be told T's result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_turns_notice_survives_an_interrupt_that_fails() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;

    let gate = h.barriers.arm("notice-claim");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&gate, "notice-claim").await;
    // The CLI stops reading: the interrupting prompt cannot be delivered.
    cli.close_commands();
    h.prompt(&caller, &child, "x", "interrupt").await;
    gate.release();

    h.told(&caller, "did t", "T's result").await;
    h.stop().await;
}

/// Gemini's M5 review, finding 2, on Paseo's rule: a caller's second
/// prompt, a steer that the child's provider cannot take and so waits
/// behind the running turn, holds that turn's notice until it is
/// dispatched, and then replaces it: the caller is told once, when the
/// second prompt's turn ends (`finish-subscriptions.test.ts:233`, `:246`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_queued_behind_the_turn_takes_over_that_turns_notice() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("deaf").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.deaf.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    let more = h.prompt(&caller, &child, "more", "steer").await;
    assert_eq!(
        more["structuredContent"]["activeTurnBehavior"], "queue",
        "{more}"
    );
    cli.reply(&t, "did t");
    cli.complete(&t);
    let m = cli.prompt().await;
    assert!(m.text.contains("more"), "{m:?}");
    cli.started(&m.turn_id);
    cli.reply(&m.turn_id, "did more");
    cli.complete(&m.turn_id);
    let notices = h
        .told(&caller, "did more", "the queued turn's result")
        .await;
    let last = notices.last().unwrap().to_string();
    assert!(!last.contains("You will be notified again"), "{last}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.notices(&caller).await.len(), 1);
    h.stop().await;
}

/// #11583 (`finish-subscriptions.test.ts:914`): a child that messages its
/// caller and then stops is not told as finished on top of its report;
/// `:1025`: one that runs a tool after its report is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_that_reports_itself_and_stops_sends_no_second_notice() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    h.prompt_with(&child, &caller, "here is my report", "steer", false)
        .await;
    cli.reply(&t, "reported to my caller");
    cli.complete(&t);
    // The caller has the report, and no notice.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(h.notices(&caller).await, Vec::<Value>::new());

    // A tool after the report: the turn's end is the caller's news again.
    h.prompt(&caller, &child, "again", "steer").await;
    let t2 = cli.prompt().await.turn_id;
    cli.started(&t2);
    h.prompt_with(&child, &caller, "a second report", "steer", false)
        .await;
    cli.emit(burrow_provider::ProviderEvent::Item {
        turn: Some(t2.clone()),
        item: json!({"type": "tool_call", "callId": "bash-2", "name": "Bash",
                     "status": "running", "detail": {"type": "unknown"}}),
    });
    cli.reply(&t2, "done after bash");
    cli.complete(&t2);
    h.told(&caller, "done after bash", "the turn that worked on")
        .await;
    h.stop().await;
}

/// `finish-subscriptions.test.ts:300`: a permission request is told as it
/// is asked, while the turn runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_permission_request_is_told_at_once() {
    let mut h = harness().await;
    let (caller, child, cli, _t) = child_running_t(&mut h).await;
    cli.ask(
        "p1",
        json!({"id": "p1", "kind": "tool", "name": "Bash", "input": {"command": "ls"}}),
    );
    let notices = h.told(&caller, "needs permission", "the request").await;
    let text = notices[0].to_string();
    assert!(text.contains("respond_to_permission"), "{text}");
    let running = h
        .daemon
        .read(|store| store.find_agent(&child).map(|a| a.active_turn.is_some()));
    assert_eq!(running, Some(true), "told while the turn runs");
    h.stop().await;
}

/// Work that will not wake the child (a server Codex left running) is no
/// reason to keep following it: its turn's end is its last notice, though
/// it shows as waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_that_will_not_wake_the_child_ends_the_watch() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: false,
    });
    cli.reply(&t, "the server is up");
    cli.complete(&t);
    let notices = h.told(&caller, "the server is up", "the turn").await;
    let only = notices[0].to_string();
    assert!(!only.contains("background work"), "{only}");
    until_waiting(&h, &caller, None).await;
    until_waiting(&h, &child, Some(1)).await;
    h.stop().await;
}

/// `finish-subscriptions.test.ts:611` and `:659`: a turn that ends with
/// background work pending is told at once, naming it; the child settling
/// sends the last `finished`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_with_work_pending_is_followed_until_it_settles() {
    let mut h = harness().await;
    let (caller, _child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    let notices = h.told(&caller, "waiting for the build", "the turn").await;
    let first = notices[0].to_string();
    assert!(
        first.contains("It still has background work that will wake it."),
        "{first}"
    );
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 0,
        wakes: false,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let notices = loop {
        let notices = h.notices(&caller).await;
        if notices.len() >= 2 {
            break notices;
        }
        assert!(tokio::time::Instant::now() < deadline, "{notices:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let last = notices[1].to_string();
    assert!(last.contains("finished."), "{notices:#?}");
    assert!(!last.contains("You will be notified again"), "{notices:#?}");
    h.stop().await;
}

/// Acknowledges every prompt `cli` gets, as an agent told something does.
/// It takes a moment over each: two agents keep each other going only while
/// their turns overlap.
async fn acknowledge(mut cli: Controller) {
    loop {
        let turn = cli.prompt().await.turn_id;
        cli.started(&turn);
        tokio::time::sleep(Duration::from_millis(150)).await;
        cli.reply(&turn, "noted");
        cli.complete(&turn);
    }
}

/// Two agents that cannot be steered, A and B, each asked by the other to
/// say how it finishes. B has finished, and its notice waits for A's turn,
/// which still runs: A, B, A's CLI and turn, and B's CLI.
async fn each_follows_the_other(
    h: &mut Harness,
) -> (String, String, (Controller, String), Controller) {
    let (a, b) = (h.create("deaf").await, h.create("deaf").await);
    h.prompt(&b, &a, "ask a", "queue").await;
    let mut cli_a = h.deaf.next().await;
    let turn_a = cli_a.prompt().await.turn_id;
    cli_a.started(&turn_a);
    h.prompt(&a, &b, "ask b", "queue").await;
    // Work after A's message: alone, it would stand for A's report to B.
    cli_a.emit(burrow_provider::ProviderEvent::Item {
        turn: Some(turn_a.clone()),
        item: json!({"type": "tool_call", "callId": "bash-1", "name": "Bash",
                     "status": "running", "detail": {"type": "unknown"}}),
    });
    let mut cli_b = h.deaf.next().await;
    let turn_b = cli_b.prompt().await.turn_id;
    cli_b.started(&turn_b);
    cli_b.reply(&turn_b, "did b");
    cli_b.complete(&turn_b);
    let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": a}});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !h.request(sync.clone()).await.to_string().contains("did b") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "B's notice never waited for A"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (a, b, (cli_a, turn_a), cli_b)
}

/// #11969 ("reciprocal subscriptions settle cleanly when finish notices
/// queue on non-steering providers"): each one's notice starts a turn in
/// the other, which is no work to wait on, so both subscriptions end and
/// the agents stop waking each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_that_follow_each_other_settle() {
    let mut h = harness().await;
    let (a, b, (cli_a, turn_a), cli_b) = each_follows_the_other(&mut h).await;
    cli_a.reply(&turn_a, "did a");
    cli_a.complete(&turn_a);
    let acknowledging = [
        tokio::spawn(acknowledge(cli_a)),
        tokio::spawn(acknowledge(cli_b)),
    ];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !h.daemon.finish.records().is_empty() {
        let told = (h.notices(&a).await.len(), h.notices(&b).await.len());
        assert!(
            tokio::time::Instant::now() < deadline && told.0 <= 2 && told.1 <= 2,
            "the agents keep waking each other: {told:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.told(&a, "did b", "B's end").await;
    h.told(&b, "did a", "A's end").await;
    for task in acknowledging {
        task.abort();
    }
    h.stop().await;
}

/// #11969: a turn that ends with only a notice waiting behind it leaves the
/// agent settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notice_still_queued_is_no_work_to_wait_on() {
    // Long enough that B's notice still waits when A's end is looked at.
    let mut config = Config::ephemeral();
    config.timing.inbox_quiet = Duration::from_millis(800);
    config.timing.inbox_cap = Duration::from_secs(5);
    let mut h = harness_with(config).await;
    let (_a, b, (cli_a, turn_a), _cli_b) = each_follows_the_other(&mut h).await;
    cli_a.reply(&turn_a, "did a");
    cli_a.complete(&turn_a);
    let told = h.told(&b, "did a", "A's end").await;
    let told = told[0].to_string();
    assert!(!told.contains("You will be notified again"), "{told}");
    h.stop().await;
}

/// #11969: a followed child's turn of nothing but notices is not told while
/// its work goes on; a real prompt that joins such a turn makes it one that
/// is ("steering a real prompt into a running notification-only turn
/// promotes it to real work").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_followed_childs_turn_of_notices_is_told_only_with_a_real_prompt_in_it() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let helper = h.create("echo").await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "waiting for the build", "the turn").await;

    h.prompt(&child, &helper, "help", "steer").await;
    let quiet = cli.prompt().await.turn_id;
    cli.started(&quiet);
    cli.reply(&quiet, "the helper is done");
    cli.complete(&quiet);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let notices = h.notices(&caller).await;
    assert_eq!(notices.len(), 1, "{notices:#?}");

    h.prompt(&child, &helper, "help again", "steer").await;
    let joined = cli.prompt().await.turn_id;
    cli.started(&joined);
    tokio::join!(
        h.prompt_with(&helper, &child, "now do this", "steer", false),
        async {
            let steer = cli.steer().await;
            cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
        }
    );
    cli.reply(&joined, "did this");
    cli.complete(&joined);
    let notices = h.told(&caller, "did this", "the turn with work").await;
    let last = notices.last().unwrap().to_string();
    assert!(last.contains("background work that will wake it"), "{last}");
    h.stop().await;
}

/// #11969's `recheckOnStop`: a delegate's last notice joins the child's
/// turn, and the turn ends before the delegate's watch does. Nothing starts
/// the child again, so the child's own watch must look once more or its
/// caller never hears that it settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_turn_ends_as_its_delegates_notice_joins_it_settles() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let delegate = h.create("echo").await;
    let delivered = h.barriers.arm("notice-delivered");
    h.prompt(&child, &delegate, "subtask", "steer").await;
    let steer = cli.steer().await;
    cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
    reached(&delivered, "notice-delivered").await;
    cli.reply(&t, "did it all");
    cli.complete(&t);
    let notices = h.told(&caller, "did it all", "the turn").await;
    let first = notices[0].to_string();
    assert!(first.contains("You will be notified again"), "{first}");
    delivered.release();
    settles(&mut h, &caller, 1).await;
    h.stop().await;
}

/// Waits for the notice after the first `known`: the last, saying the child
/// settled.
async fn settles(h: &mut Harness, caller: &str, known: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let notices = h.notices(caller).await;
        if let Some(last) = notices.get(known) {
            let last = last.to_string();
            assert!(last.contains("finished."), "{last}");
            assert!(!last.contains("You will be notified again"), "{last}");
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never told the child settled: {notices:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A turn that fails while the notice of the one before is on its way is
/// told as failed, though by then the child has nothing left to wait on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_is_not_taken_for_the_child_settling() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    let wakes = |wakes| burrow_provider::ProviderEvent::BackgroundWork {
        running: u64::from(wakes),
        wakes,
    };
    cli.emit(wakes(true));
    let claim = h.barriers.arm("notice-claim");
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    reached(&claim, "notice-claim").await;
    cli.self_started("own-1");
    h.until_running(&child, true).await;
    cli.emit(wakes(false));
    cli.fail("own-1", "the build broke");
    h.until_running(&child, false).await;
    claim.release();
    let notices = settled(&mut h, &caller, 2).await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    assert!(notices[1].to_string().contains("errored"), "{notices:#?}");
    h.stop().await;
}

/// The same, the watch waiting on what becomes of a newer prompt as the
/// child settles, and then fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_while_a_watch_waits_is_not_taken_for_settling() {
    let mut config = Config::ephemeral();
    config.timing.inbox_quiet = Duration::from_millis(1500);
    config.timing.inbox_cap = Duration::from_secs(5);
    let mut h = harness_with(config).await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    let wakes = |wakes| burrow_provider::ProviderEvent::BackgroundWork {
        running: u64::from(wakes),
        wakes,
    };
    cli.emit(wakes(true));
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "waiting for the build", "the turn").await;
    let newer = h.prompt(&caller, &child, "more", "queue").await;
    let settling = h.barriers.arm("watch-settling");
    cli.emit(wakes(false));
    reached(&settling, "watch-settling").await;
    settling.release();
    cli.self_started("own-1");
    h.until_running(&child, true).await;
    cli.fail("own-1", "the build broke");
    h.until_running(&child, false).await;
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": child,
                          "messageId": newer["structuredContent"]["messageId"]});
    assert_eq!(h.request(withdraw).await["withdrawn"], true);
    let notices = settled(&mut h, &caller, 2).await;
    assert!(notices[1].to_string().contains("errored"), "{notices:#?}");
    h.stop().await;
}

/// The same with nothing to wait on: the child fails between its watch seeing
/// that its work is done and deciding that it settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_just_as_a_child_settles_is_told() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    let wakes = |wakes| burrow_provider::ProviderEvent::BackgroundWork {
        running: u64::from(wakes),
        wakes,
    };
    cli.emit(wakes(true));
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "waiting for the build", "the turn").await;
    let settling = h.barriers.arm("watch-settling");
    cli.emit(wakes(false));
    reached(&settling, "watch-settling").await;
    cli.self_started("own-1");
    h.until_running(&child, true).await;
    cli.fail("own-1", "the build broke");
    h.until_running(&child, false).await;
    settling.release();
    let notices = settled(&mut h, &caller, 2).await;
    assert!(notices[1].to_string().contains("errored"), "{notices:#?}");
    h.stop().await;
}

/// A prompt that joined a turn is still the queue's for a moment as the turn
/// ends. Once it is not, nothing more happens to the child, and its caller
/// hears that it settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_turn_ends_before_its_steer_is_bound_settles() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let other = h.create("echo").await;
    let (_, sent) = tokio::join!(
        h.prompt_with(&other, &child, "and this", "steer", false),
        async {
            let steer = cli.steer().await;
            let sent = h.barriers.arm("dispatch-sent");
            cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
            reached(&sent, "dispatch-sent").await;
            sent
        }
    );
    cli.reply(&t, "did both");
    cli.complete(&t);
    let notices = h.told(&caller, "did both", "the turn").await;
    assert!(notices[0].to_string().contains("queued messages"));
    sent.release();
    settles(&mut h, &caller, 1).await;
    h.stop().await;
}

/// A child waits on a delegate whose last notice its user takes back before
/// the child has it: no turn of the child's follows, and its caller hears
/// that it settled all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_delegates_last_notice_is_withdrawn_settles() {
    let mut config = Config::ephemeral();
    config.timing.inbox_quiet = Duration::from_millis(800);
    config.timing.inbox_cap = Duration::from_secs(5);
    let mut h = harness_with(config).await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    let delegate = h.create("controlled").await;
    h.prompt(&child, &delegate, "subtask", "interrupt").await;
    let mut delegate_cli = h.sessions.next().await;
    let subtask = delegate_cli.prompt().await.turn_id;
    delegate_cli.started(&subtask);
    cli.reply(&t, "waiting on my helper");
    cli.complete(&t);
    h.told(&caller, "agents it is waiting on", "the turn").await;
    delegate_cli.reply(&subtask, "helped");
    delegate_cli.complete(&subtask);
    let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": child}});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let notice = loop {
        let queue = h.request(sync.clone()).await;
        if let Some(id) = queue["snapshot"]["items"][0]["value"]["id"].as_str() {
            break id.to_string();
        }
        assert!(tokio::time::Instant::now() < deadline, "never queued");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": child,
                          "messageId": notice});
    let withdrawn = h.request(withdraw).await;
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    settles(&mut h, &caller, 1).await;
    h.stop().await;
}

/// Paseo 0.21's `waitingOn`: the child between turns waits on its CLI's
/// background work, and the caller on the child until it settles, with the
/// workspace as its agents. Nothing of it moves `updatedAt`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_waits_on_its_background_work_and_on_the_agents_it_prompted() {
    use burrow_protocol::directory::StateBucket;
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    until_waiting(&h, &caller, Some(1)).await;
    until_waiting(&h, &child, None).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 2,
        wakes: true,
    });
    until_waiting(&h, &child, Some(2)).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    until_waiting(&h, &child, Some(1)).await;
    let status = |h: &Harness| {
        h.daemon.read(|store| {
            let (workspace, _) = store.workspaces.iter().next().expect("a workspace");
            let workspace = store.workspace_descriptor(workspace);
            (workspace.status, workspace.waiting_on)
        })
    };
    assert_eq!(status(&h), (StateBucket::Running, Some(2)));
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "waiting for the build", "the turn").await;
    h.until_running(&caller, false).await;
    assert_eq!(
        status(&h),
        (StateBucket::Waiting, Some(2)),
        "before its unread reply"
    );
    let updated = |h: &Harness| {
        (h.daemon).read(|store| store.agents.get(&child).map(|a| a.updated_at.clone()))
    };
    let before = updated(&h);
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 0,
        wakes: false,
    });
    until_waiting(&h, &child, None).await;
    until_waiting(&h, &caller, None).await;
    assert_eq!(updated(&h), before);
    h.until_running(&caller, false).await;
    assert_eq!(status(&h), (StateBucket::Attention, None));
    h.stop().await;
}

/// A CLI that exits takes its background work with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_whose_cli_exited_waits_on_nothing() {
    let mut h = harness().await;
    let (_caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.complete(&t);
    until_waiting(&h, &child, Some(1)).await;
    drop(cli);
    until_waiting(&h, &child, None).await;
    h.stop().await;
}

async fn until_waiting(h: &Harness, agent: &str, on: Option<u64>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let now = (h.daemon).read(|store| store.agents.get(agent).map(|a| a.waiting_on));
        if now == Some(on) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{agent} waits on {now:?}, never {on:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `finish-subscriptions.test.ts:820`, with the limit shortened: a child
/// that keeps its work pending gets a last `finished` once the follow limit
/// passes (24 hours by default; the rule itself is tested with the time
/// passed in, in `burrow_protocol::notices`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_follow_limit_ends_the_watch_with_a_last_finished() {
    let mut config = Config::ephemeral();
    config.timing.follow_limit = Duration::from_millis(800);
    let mut h = harness_with(config).await;
    let (caller, _child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "It still has background work", "the turn")
        .await;
    let notices = h
        .told(&caller, "stopped following it", "the follow limit")
        .await;
    let last = notices.last().unwrap().to_string();
    assert!(last.contains("waiting for the build"), "{last}");
    h.stop().await;
}

/// The plain case, which holds today: a turn's result reaches its caller
/// once, even with its notice held at each point on the way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turns_notice_reaches_its_caller_once_held_at_each_point() {
    let mut h = harness().await;
    let (caller, _child, cli, t) = child_running_t(&mut h).await;

    let claim = h.barriers.arm("notice-claim");
    let delivered = h.barriers.arm("notice-delivered");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&claim, "notice-claim").await;
    claim.release();
    reached(&delivered, "notice-delivered").await;
    delivered.release();

    let notices = h.told(&caller, "did t", "T's result").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let again = h.notices(&caller).await;
    assert_eq!(again.len(), notices.len(), "told twice: {again:#?}");
    assert_eq!(notices.len(), 1, "{notices:#?}");
    h.stop().await;
}

/// Codex's M6 review 10, Gemini's 1: T ends with background work pending,
/// and while T's notice is on its way the child's CLI runs a turn of its
/// own, U, and its work drains. The watch reads what the child did in
/// order: U's end is the last notice, with U's reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_the_child_runs_while_a_notice_is_sent_is_told_next() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    let claim = h.barriers.arm("notice-claim");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&claim, "notice-claim").await;
    cli.self_started("own-1");
    h.until_running(&child, true).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 0,
        wakes: false,
    });
    cli.reply("own-1", "did u");
    cli.complete("own-1");
    h.until_running(&child, false).await;
    claim.release();

    let notices = h.told(&caller, "did u", "U's end").await;
    let first = notices[0].to_string();
    assert!(first.contains("did t"), "{first}");
    assert!(first.contains("You will be notified again"), "{first}");
    let last = notices.last().unwrap().to_string();
    assert!(!last.contains("You will be notified again"), "{last}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.notices(&caller).await.len(), 2);
    h.stop().await;
}

/// Codex's M6 review 13: a second prompt of the caller's steered into the
/// turn its first runs in replaces the first's subscription once the turn
/// has it (`finish-subscriptions.test.ts:246`); the turn is told once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_prompts_in_one_turn_are_told_once() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    tokio::join!(h.prompt(&caller, &child, "more", "steer"), async {
        let steer = cli.steer().await;
        cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
    });
    cli.reply(&t, "did t");
    cli.complete(&t);
    h.told(&caller, "did t", "T's end").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = h.notices(&caller).await;
    assert_eq!(notices.len(), 1, "{notices:#?}");
    h.stop().await;
}

/// Codex's M6 review 14: a child followed for its background work whose
/// CLI then exits, before another turn, is told as closed, not finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_followed_child_whose_cli_exits_is_told_closed() {
    let mut h = harness().await;
    let (caller, _child, mut cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "It still has background work", "T's end")
        .await;
    cli.exit(None);
    let notices = h.told(&caller, "was closed", "the exit").await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    h.stop().await;
}

/// Gemini's M6 review 3: a child deleted while its turn runs is not told
/// as finished; it is told once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_deleted_mid_turn_is_not_told_finished() {
    let mut h = harness().await;
    let (caller, child, _cli, _t) = child_running_t(&mut h).await;
    h.request(json!({"type": "delete_agent_request", "agentId": child}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let notices = loop {
        let notices = h.notices(&caller).await;
        if !notices.is_empty() {
            break notices;
        }
        assert!(tokio::time::Instant::now() < deadline, "never told");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let text = notices[0].to_string();
    assert!(
        text.contains("is unavailable") || text.contains("was closed"),
        "{text}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.notices(&caller).await.len(), 1);
    h.stop().await;
}

/// Codex's M6 review 18, Gemini's 10 (`finish-subscriptions.test.ts:338`):
/// a child its caller created, then detached from it, tells it nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_created_child_detached_from_its_caller_tells_it_nothing() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (child, cli, t) = h.create_child(&caller).await;
    let detached = h
        .request(json!({"type": "agent.detach.request", "agentId": child}))
        .await;
    assert_eq!(detached["accepted"], true, "{detached}");
    cli.reply(&t, "did t");
    cli.complete(&t);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(h.notices(&caller).await, Vec::<Value>::new());
    h.stop().await;
}

/// The same child, not detached: its caller is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_created_child_tells_its_caller() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (_child, cli, t) = h.create_child(&caller).await;
    cli.reply(&t, "did t");
    cli.complete(&t);
    h.told(&caller, "did t", "T's end").await;
    h.stop().await;
}

/// Codex's M6 review 16, Gemini's 9: another agent's message steered into
/// the child's turn after the child reported to its caller is not work of
/// the child's (`observation.ts:88` excludes `agentMessage` rows).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_steered_into_the_child_does_not_undo_its_report() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let other = h.create("echo").await;
    h.prompt_with(&child, &caller, "here is my report", "steer", false)
        .await;
    let fyi = h.prompt_with(&other, &child, "fyi", "steer", false);
    tokio::join!(fyi, async {
        let steer = cli.steer().await;
        cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
    });
    cli.reply(&t, "reported to my caller");
    cli.complete(&t);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(h.notices(&caller).await, Vec::<Value>::new());
    h.stop().await;
}

/// Codex's M6 review 15: a report the caller's queue could not save was
/// never made; the child's turn is still told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_that_could_not_be_saved_does_not_stand_for_the_notice() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let mut config = Config::ephemeral();
    config.home = Some(home.clone());
    let mut h = harness_with(config).await;
    // The caller runs a turn of its own, so a message to it is queued.
    let caller = h.create("controlled").await;
    let work = json!({"type": "send_agent_message_request", "agentId": caller,
                      "text": "work", "messageId": "person-1"});
    h.request(work).await;
    let mut caller_cli = h.sessions.next().await;
    let ct = caller_cli.prompt().await.turn_id;
    caller_cli.started(&ct);
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);

    // The caller's queue cannot be written: the report is refused.
    let queue = home.join("queues").join(format!("{caller}.json"));
    let _ = std::fs::remove_file(&queue);
    std::fs::create_dir_all(&queue).unwrap();
    let report = h
        .prompt_with(&child, &caller, "here is my report", "queue", false)
        .await;
    assert_eq!(report["isError"], true, "{report}");
    std::fs::remove_dir_all(&queue).unwrap();

    cli.reply(&t, "did t");
    cli.complete(&t);
    caller_cli.complete(&ct);
    let told = caller_cli.prompt().await;
    assert!(told.text.contains("did t"), "{}", told.text);
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Paseo #13128 (`finish-subscriptions.test.ts`, "a lead waits only on the
/// workers it asked to hear from"): a caller whose turn ends while it waits
/// on a child raises no "finished" alert; the reply it gives once told does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_waiting_on_a_child_alerts_with_its_reply_after() {
    let mut h = harness().await;
    let mut changes = h.daemon.changes();
    let caller = h.create("controlled").await;
    let work = json!({"type": "send_agent_message_request", "agentId": caller,
                      "text": "work", "messageId": "person-1"});
    h.request(work).await;
    let mut caller_cli = h.sessions.next().await;
    let ct = caller_cli.prompt().await.turn_id;
    caller_cli.started(&ct);
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);

    caller_cli.reply(&ct, "handed off");
    caller_cli.complete(&ct);
    h.until_running(&caller, false).await;
    cli.reply(&t, "did t");
    cli.complete(&t);
    let told = caller_cli.prompt().await;
    assert!(told.text.contains("did t"), "{}", told.text);
    caller_cli.started(&told.turn_id);
    until_waiting(&h, &caller, None).await;
    caller_cli.reply(&told.turn_id, "final answer");
    caller_cli.complete(&told.turn_id);
    h.until_running(&caller, false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let bodies: Vec<Value> = (alerts(&mut changes, &caller).into_iter())
        .filter(|alert| alert["reason"] == "finished")
        .map(|alert| alert["notification"]["body"].clone())
        .collect();
    assert_eq!(bodies, [json!("final answer")]);
    h.stop().await;
}

/// The same, with the reply ending before the watch it answers is let go
/// of: its alert comes once the watch is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_that_ends_before_its_watch_does_still_alerts() {
    let mut h = harness().await;
    let mut changes = h.daemon.changes();
    let caller = h.create("controlled").await;
    let work = json!({"type": "send_agent_message_request", "agentId": caller,
                      "text": "work", "messageId": "person-1"});
    h.request(work).await;
    let mut caller_cli = h.sessions.next().await;
    let ct = caller_cli.prompt().await.turn_id;
    caller_cli.started(&ct);
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    caller_cli.reply(&ct, "handed off");
    caller_cli.complete(&ct);
    h.until_running(&caller, false).await;

    let delivered = h.barriers.arm("notice-delivered");
    cli.reply(&t, "did t");
    cli.complete(&t);
    let told = caller_cli.prompt().await;
    caller_cli.started(&told.turn_id);
    reached(&delivered, "notice-delivered").await;
    caller_cli.reply(&told.turn_id, "final answer");
    caller_cli.complete(&told.turn_id);
    h.until_running(&caller, false).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        alerts(&mut changes, &caller).is_empty(),
        "held while it waits"
    );
    delivered.release();
    until_waiting(&h, &caller, None).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let bodies: Vec<Value> = (alerts(&mut changes, &caller).into_iter())
        .filter(|alert| alert["reason"] == "finished")
        .map(|alert| alert["notification"]["body"].clone())
        .collect();
    assert_eq!(bodies, [json!("final answer")]);
    h.stop().await;
}

/// Paseo's `checkAndSetAttention`: a finish while one is unread alerts again,
/// on the same unread finish, for the notifier to tell once; a failure
/// outranks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finish_while_unread_alerts_on_the_same_finish_and_an_error_outranks_it() {
    let mut h = harness().await;
    let mut changes = h.daemon.changes();
    let agent = h.create("controlled").await;
    let work = json!({"type": "send_agent_message_request", "agentId": agent,
                      "text": "work", "messageId": "person-1"});
    h.request(work).await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.complete(&t);
    h.until_running(&agent, false).await;
    let unread = |h: &Harness| {
        h.daemon.read(|store| {
            let agent = store.agents.get(&agent).expect("the agent");
            (agent.attention_reason, agent.attention_timestamp.clone())
        })
    };
    let (reason, first) = unread(&h);
    assert_eq!(reason, Some(AttentionReason::Finished));

    cli.self_started("self-1");
    h.until_running(&agent, true).await;
    cli.complete("self-1");
    h.until_running(&agent, false).await;
    assert_eq!(unread(&h), (Some(AttentionReason::Finished), first.clone()));

    cli.self_started("self-2");
    h.until_running(&agent, true).await;
    cli.fail("self-2", "boom");
    h.until_running(&agent, false).await;
    let (reason, last) = unread(&h);
    assert_eq!(reason, Some(AttentionReason::Error));
    assert_ne!(last, first);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let reasons: Vec<Value> = (alerts(&mut changes, &agent).into_iter())
        .map(|alert| alert["reason"].clone())
        .collect();
    assert_eq!(reasons, ["finished", "finished", "error"]);
    h.stop().await;
}

/// The `agent_attention_required` payloads published for `agent` so far.
fn alerts(
    changes: &mut tokio::sync::broadcast::Receiver<Arc<burrow_daemon::store::StoreEvent>>,
    agent: &str,
) -> Vec<Value> {
    let mut alerts = Vec::new();
    loop {
        match changes.try_recv() {
            Ok(change) => {
                if let burrow_daemon::store::StoreEvent::Session { kind, payload } = &*change
                    && *kind == "agent_attention_required"
                    && payload["agentId"] == agent
                {
                    alerts.push(payload.clone());
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => return alerts,
        }
    }
}

/// Codex's M6 review 11 (`following.ts:76-101`): the follow limit runs
/// while a followed turn does, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_follow_limit_applies_while_a_followed_turn_runs() {
    let mut config = Config::ephemeral();
    config.timing.follow_limit = Duration::from_millis(800);
    let mut h = harness_with(config).await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "It still has background work", "T's end")
        .await;
    // A turn of the CLI's own, which does not end.
    cli.self_started("own-1");
    h.until_running(&child, true).await;
    h.told(&caller, "stopped following it", "the follow limit")
        .await;
    h.stop().await;
}

/// Codex's M6 review 8, Gemini's 4: a prompt to an archived child brings
/// it back; its subscription is accepted only once the prompt is
/// dispatched, so the child archived meanwhile is not told as closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_to_an_archived_child_is_told_once_it_runs() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    cli.reply(&t, "did t");
    cli.complete(&t);
    h.told(&caller, "did t", "T's end").await;
    let request = json!({"type": "archive_agent_request", "agentId": child,
                         "requestId": uuid::Uuid::new_v4().to_string()});
    let (archived, ()) = tokio::join!(h.client.request(request, WITHIN), async {
        cli.shutdown().await;
        cli.exit(None);
    });
    archived.expect("archived");

    h.prompt(&caller, &child, "again", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let u = cli.prompt().await.turn_id;
    cli.started(&u);
    cli.reply(&u, "did again");
    cli.complete(&u);
    let notices = h.told(&caller, "did again", "U's end").await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    assert!(
        !notices.iter().any(|n| n.to_string().contains("was closed")),
        "{notices:#?}"
    );
    h.stop().await;
}

/// Codex's M6 review 25: a Reef sends a routed notice again when it did
/// not hear its answer; one the caller's user withdrew meanwhile is told
/// already, and is not queued again. The Reef is answered once the notice
/// is taken up or withdrawn (Codex's M6b review 19), not while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_notice_the_user_withdrew_is_not_queued_again() {
    let mut h = harness().await;
    // The caller runs a turn its provider cannot be steered into, so a
    // notice to it waits behind the turn.
    let caller = h.create("deaf").await;
    let work = json!({"type": "send_agent_message_request", "agentId": caller,
                      "text": "work", "messageId": "person-1"});
    h.request(work).await;
    let mut cli = h.deaf.next().await;
    let ct = cli.prompt().await.turn_id;
    cli.started(&ct);

    let notice = |request: &str| {
        json!({"type": burrow_protocol::routing::FINISHED, "requestId": request,
               "noticeId": "route-1:final", "callerAgentId": caller,
               "agentId": "elsewhere-1", "title": "Builder", "serverId": "srv_other",
               "host": "other", "reason": "finished", "lastMessage": "did t"})
    };
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    // The answer the Reef would get: delivered, or not.
    let mut delivered = async || {
        let answer = tokio::time::timeout(Duration::from_secs(10), answers.recv()).await;
        let answer = answer.expect("answered").expect("an answer").to_string();
        answer.contains(r#""delivered":true"#)
    };
    let routed = burrow_daemon::mcp::finish::routed;
    assert!(routed(&h.daemon, &notice("r1"), &late));
    // Queued behind the turn: withdrawn once it is there.
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": caller,
                          "messageId": "route-1:final"});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let withdrawn = h.request(withdraw.clone()).await;
        if withdrawn["withdrawn"] == true {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{withdrawn}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(delivered().await, "a withdrawn notice counts as told");

    assert!(routed(&h.daemon, &notice("r2"), &late));
    assert!(delivered().await);
    cli.complete(&ct);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(cli.try_command().is_none(), "the notice was sent again");
    h.stop().await;
}

/// Codex's M6 review 4 and 9, Gemini's 3 and 5: a subscription saved by
/// Burrow 0.2 (without a `turnId`) observes its child as a whole after the
/// upgrade, and reads the child as its record is: never as finished. A
/// Burrow that starts has every agent closed until its CLI starts again
/// (`store.rs`), so a child that failed before the restart is told as
/// closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_subscription_reads_its_child_as_it_is_after_a_restart() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let config = || {
        let mut config = Config::ephemeral();
        config.home = Some(home.clone());
        config
    };
    let mut h = harness_with(config()).await;
    let caller = h.create("echo").await;
    let child = h.create("echo").await;
    let daemon = h.daemon.clone();
    h.stop().await;
    // Its last turn failed.
    daemon.apply(|store| {
        let mut agent = store.agents.get(&child).cloned().unwrap();
        agent.status = burrow_protocol::directory::AgentStatus::Error;
        ((), store.upsert_agent(agent))
    });
    daemon.close().unwrap();
    drop(daemon);
    let saved = json!([{"id": "s1", "callerAgentId": caller, "childAgentId": child}]);
    std::fs::write(home.join("finish-subscriptions.json"), saved.to_string()).unwrap();

    let mut h = harness_with(config()).await;
    let notices = h.told(&caller, "was closed", "the child's state").await;
    assert_eq!(notices.len(), 1, "{notices:#?}");
    assert!(!notices[0].to_string().contains("finished"), "{notices:#?}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// A person's message to `agent`, with `behavior`.
fn from_person(agent: &str, text: &str, behavior: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": uuid::Uuid::new_v4().to_string(), "activeTurnBehavior": behavior})
}

/// Waits until `caller` has `count` notices, then a while; all of them.
async fn settled(h: &mut Harness, caller: &str, count: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let notices = h.notices(caller).await;
        if notices.len() >= count {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{notices:#?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    h.notices(caller).await
}

/// Codex's M6b review 6, Gemini's 7: a watch observes its child from where
/// the CLI took the prompt up, however late its task gets to it: a turn cut
/// off meanwhile is told as canceled, not as finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_observes_from_where_its_prompt_was_taken_up() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    let opening = h.barriers.arm("watch-opening");
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    reached(&opening, "watch-opening").await;
    // Stopped before the watch looks.
    let stop = json!({"type": "cancel_agent_request", "agentId": child});
    let (_, ()) = tokio::join!(h.request(stop), async {
        cli.interrupt().await;
        cli.canceled(&t);
    });
    opening.release();
    let notices = h.told(&caller, "was canceled", "T's cut").await;
    assert_eq!(notices.len(), 1, "{notices:#?}");
    h.stop().await;
}

/// Codex's M6b review 7: a watch a newer prompt of the pair replaced while
/// its notice was on the way sends nothing (Paseo checks its signal before
/// it queues, `index.ts:315`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_watch_does_not_queue_its_notice() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let claim = h.barriers.arm("notice-claim");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&claim, "notice-claim").await;
    h.prompt(&caller, &child, "q", "interrupt").await;
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    // Q's subscription is accepted, and T's stopped, before T's is sent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while h.daemon.finish.records().len() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "T's watch stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    claim.release();
    cli.reply(&q, "did q");
    cli.complete(&q);
    let notices = h.told(&caller, "did q", "Q's end").await;
    let told: Vec<String> = notices.iter().map(Value::to_string).collect();
    assert!(!told.iter().any(|n| n.contains("did t")), "{told:#?}");
    h.stop().await;
}

/// Codex's M6b review 11, Gemini's 8: reports and turn ends are read in
/// one order. Two turns that each reported, both while the watch was busy
/// telling an earlier notice, are each read as reported: neither is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reports_are_read_in_order_with_the_turns_they_end() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    let claim = h.barriers.arm("notice-claim");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&claim, "notice-claim").await;
    for own in ["own-1", "own-2"] {
        cli.self_started(own);
        h.until_running(&child, true).await;
        h.prompt_with(&child, &caller, "my report", "steer", false)
            .await;
        if own == "own-2" {
            cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
                running: 0,
                wakes: false,
            });
        }
        cli.complete(own);
        h.until_running(&child, false).await;
    }
    claim.release();
    let notices = settled(&mut h, &caller, 1).await;
    assert_eq!(notices.len(), 1, "a reported turn was told: {notices:#?}");
    h.stop().await;
}

/// Gemini's M6b review 9: a turn cut off for a prompt that takes its place
/// is not the child's end; the turn that replaced it is (`isTerminal`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_replaced_by_anothers_prompt_is_not_told_canceled() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let interrupting = from_person(&child, "p", "interrupt");
    let (_, ()) = tokio::join!(h.request(interrupting), async {
        cli.interrupt().await;
        cli.canceled(&t);
    });
    let p = cli.prompt().await.turn_id;
    cli.started(&p);
    cli.reply(&p, "did p");
    cli.complete(&p);
    let notices = h.told(&caller, "did p", "P's end").await;
    let told: Vec<String> = notices.iter().map(Value::to_string).collect();
    let canceled = told.iter().any(|n| n.contains("was canceled"));
    assert!(!canceled, "{told:#?}");
    h.stop().await;
}

/// Codex's M6b review 25: the reply a notice carries is the turn's latest
/// assistant message, as Paseo reads it, even with a tool row after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notice_carries_the_reply_before_a_later_tool_row() {
    let mut h = harness().await;
    let (caller, _child, cli, t) = child_running_t(&mut h).await;
    cli.reply(&t, "the answer");
    cli.emit(burrow_provider::ProviderEvent::Item {
        turn: Some(t.clone()),
        item: json!({"type": "tool_call", "callId": "read-1", "name": "Read",
                     "status": "completed", "detail": {"type": "unknown"}}),
    });
    cli.complete(&t);
    h.told(&caller, "the answer", "T's reply").await;
    h.stop().await;
}

/// Codex's M6b review 12, Gemini's 3: a child deleted while the caller's
/// next prompt waits in its queue: the running turn's watch, no longer
/// waiting on that prompt, tells the deletion, and the prompt's own that it
/// never got there (#13284).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_deleted_with_a_prompt_queued_is_told() {
    let mut h = harness().await;
    let (caller, child, _cli, _t) = child_running_t(&mut h).await;
    let queued = h.prompt(&caller, &child, "q", "queue").await;
    h.request(json!({"type": "delete_agent_request", "agentId": child}))
        .await;
    let notices = settled(&mut h, &caller, 2).await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    assert_eq!(undelivered(&notices, &queued, "deleted"), 1, "{notices:#?}");
    until_no_subscriptions(&h, "the deleted child's").await;
    h.stop().await;
}

/// How many of `notices` say the child was `closed` (archived or deleted)
/// before it got the prompt `sent` answers, word for word as Paseo does.
fn undelivered(notices: &[Value], sent: &Value, closed: &str) -> usize {
    let id = sent["structuredContent"]["messageId"].as_str().unwrap();
    let text = format!(" was {closed} before your queued message ({id}) was delivered.");
    (notices.iter())
        .filter(|n| n["name"] == "agent_closed" && n.to_string().contains(&text))
        .count()
}

/// A child at work for a person, and its CLI.
async fn child_busy(h: &mut Harness) -> (String, Controller) {
    let child = h.create("controlled").await;
    h.request(from_person(&child, "busy", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    cli.reply(&turn, "for the person only");
    (child, cli)
}

/// Archives `child`, whose CLI is `cli`.
async fn archive(h: &mut Harness, child: &str, mut cli: Controller) {
    let request = json!({"type": "archive_agent_request", "agentId": child,
                         "requestId": uuid::Uuid::new_v4().to_string()});
    let running = h
        .daemon
        .read(|store| (store.agents.get(child)).is_some_and(|agent| agent.active_turn.is_some()));
    let (archived, ()) = tokio::join!(h.client.request(request, WITHIN), async {
        if running {
            let turn = cli.interrupt().await;
            cli.canceled(turn.as_deref().unwrap_or_default());
        }
        cli.shutdown().await;
        cli.exit(None);
    });
    archived.expect("archived");
}

/// #13284 ("live MCP archive/delete notifies subscribed queued callers …
/// and preserves reopen and silence controls"): each queued prompt of a
/// caller that asked to hear is told on its own, without the reply of a
/// turn that was not for it. One sent without asking, one withdrawn and an
/// archived caller's are not, and the child reopened gets none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompts_queued_for_an_archived_child_are_told_undelivered() {
    let mut h = harness().await;
    let (caller, gone) = (h.create("echo").await, h.create("echo").await);
    let (child, cli) = child_busy(&mut h).await;
    let first = h.prompt(&caller, &child, "first", "queue").await;
    let second = h.prompt(&caller, &child, "second", "queue").await;
    h.prompt_with(&caller, &child, "unasked", "queue", false)
        .await;
    let withdrawn = h.prompt(&caller, &child, "withdrawn", "queue").await;
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": child,
                          "messageId": withdrawn["structuredContent"]["messageId"]});
    assert_eq!(h.request(withdraw).await["withdrawn"], true);
    h.prompt(&gone, &child, "of one archived", "queue").await;
    h.request(json!({"type": "archive_agent_request", "agentId": gone}))
        .await;

    archive(&mut h, &child, cli).await;
    let notices = settled(&mut h, &caller, 2).await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    for sent in [&first, &second] {
        assert_eq!(undelivered(&notices, sent, "archived"), 1, "{notices:#?}");
    }
    assert!(
        !notices
            .iter()
            .any(|n| n.to_string().contains("for the person")),
        "{notices:#?}"
    );
    until_no_subscriptions(&h, "the archived child's").await;
    assert_eq!(h.notices(&gone).await, Vec::<Value>::new());

    h.request(from_person(&child, "again", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let again = cli.prompt().await;
    assert_eq!(again.text, "again");
    h.stop().await;
}

/// #13284 ("reopen accept preserves in-flight undelivered notices"): the
/// archived child gets a new prompt of the same caller before the caller
/// heard of the old one. Both are told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_prompt_does_not_replace_an_undelivered_ones_notice() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let mut config = Config::ephemeral();
    config.home = Some(home.clone());
    let mut h = harness_with(config).await;
    let caller = h.create("echo").await;
    let (child, cli) = child_busy(&mut h).await;
    let lost = h.prompt(&caller, &child, "lost", "queue").await;
    let claim = h.barriers.arm("notice-claim");
    let cleared = h.barriers.arm("prompt-cleared");
    archive(&mut h, &child, cli).await;
    // Saved as the archive is answered.
    let saved = std::fs::read_to_string(home.join("finish-subscriptions.json")).unwrap();
    assert!(
        saved.contains(r#""undeliveredReason": "archived""#),
        "{saved}"
    );
    cleared.release();
    reached(&claim, "notice-claim").await;
    let opening = h.barriers.arm("watch-opening");
    h.prompt(&caller, &child, "anew", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    // Accepted, and what it replaces is replaced.
    reached(&opening, "watch-opening").await;
    opening.release();
    claim.release();
    cli.reply(&turn, "did it anew");
    cli.complete(&turn);
    h.told(&caller, "did it anew", "the new prompt").await;
    let notices = settled(&mut h, &caller, 2).await;
    assert_eq!(undelivered(&notices, &lost, "archived"), 1, "{notices:#?}");
    until_no_subscriptions(&h, "the pair's").await;
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// An agent's steer the CLI refuses goes back into the queue. An archive
/// that comes before it is back there waits for it, and clears it with the
/// rest: the child stays archived, and the caller hears.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_refused_as_its_child_is_archived_does_not_reopen_it() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    h.request(from_person(&child, "busy", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    let (sent, refused) = tokio::join!(h.prompt(&caller, &child, "more", "steer"), async {
        let steer = cli.steer().await;
        let refused = h.barriers.arm("dispatch-sent");
        let answer = burrow_provider::SteerAnswer::Refused("no".into());
        cli.steered(&steer.message_id, answer);
        reached(&refused, "dispatch-sent").await;
        refused
    });
    tokio::join!(archive(&mut h, &child, cli), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        refused.release();
    });
    let notices = settled(&mut h, &caller, 1).await;
    assert_eq!(undelivered(&notices, &sent, "archived"), 1, "{notices:#?}");
    assert!(h.daemon.read(|store| store.archived.contains_key(&child)));
    h.stop().await;
}

/// #13284: Burrow stops before the caller is told. The next start tells it,
/// of a subscription saved as undelivered, and of one whose prompt is
/// nowhere: cleared with the archive, and the stop came before that was
/// saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undelivered_prompt_is_told_after_a_restart() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let config = || {
        let mut config = Config::ephemeral();
        config.home = Some(home.clone());
        config
    };
    let mut h = harness_with(config()).await;
    let (caller, child) = (h.create("echo").await, h.create("echo").await);
    let deleted = h.create("echo").await;
    h.request(json!({"type": "archive_agent_request", "agentId": child}))
        .await;
    h.request(json!({"type": "delete_agent_request", "agentId": deleted}))
        .await;
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);
    let saved = json!([
        {"id": "s1", "callerAgentId": caller, "childAgentId": deleted, "messageId": "m1",
         "undeliveredReason": "deleted"},
        {"id": "s2", "callerAgentId": caller, "childAgentId": child, "messageId": "m2"},
    ]);
    std::fs::write(home.join("finish-subscriptions.json"), saved.to_string()).unwrap();

    let config = config();
    let claim = config.barriers.arm("notice-claim");
    let mut h = harness_with(config).await;
    reached(&claim, "notice-claim").await;
    // What this start found out stands at the next, whatever the child does.
    let saved = std::fs::read_to_string(home.join("finish-subscriptions.json")).unwrap();
    assert!(
        saved.contains(r#""undeliveredReason": "archived""#),
        "{saved}"
    );
    claim.release();
    let notices = settled(&mut h, &caller, 2).await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    for (id, closed) in [("m1", "deleted"), ("m2", "archived")] {
        let sent = json!({"structuredContent": {"messageId": id}});
        assert_eq!(undelivered(&notices, &sent, closed), 1, "{notices:#?}");
    }
    until_no_subscriptions(&h, "the archived child's").await;
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Codex's M6b review 23, Gemini's 5 (`index.ts:549-563`): an agent whose
/// last delegation goes (its prompt withdrawn) has settled; who follows it
/// is told so at once, not at the follow limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawn_delegation_settles_its_caller() {
    let mut h = harness().await;
    // G watches P; P delegates to C, which is busy, so the prompt waits.
    let grand = h.create("echo").await;
    let parent = h.create("controlled").await;
    h.prompt(&grand, &parent, "plan", "interrupt").await;
    let mut parent_cli = h.sessions.next().await;
    let pt = parent_cli.prompt().await.turn_id;
    parent_cli.started(&pt);
    let child = h.create("controlled").await;
    h.request(from_person(&child, "busy", "interrupt")).await;
    let mut child_cli = h.sessions.next().await;
    let ct = child_cli.prompt().await.turn_id;
    child_cli.started(&ct);
    let queued = h.prompt(&parent, &child, "delegated", "queue").await;
    let message = queued["structuredContent"]["messageId"].clone();
    parent_cli.reply(&pt, "waiting on my helper");
    parent_cli.complete(&pt);
    h.told(&grand, "agents it is waiting on", "P's turn").await;
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": child,
                          "messageId": message});
    let withdrawn = h.request(withdraw).await;
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    let notices = settled(&mut h, &grand, 2).await;
    let last = notices.last().unwrap().to_string();
    assert!(!last.contains("You will be notified again"), "{last}");
    h.stop().await;
}

/// Codex's M6b review 15, Gemini's 14: `kill_agent` on an idle child that
/// is followed tells its caller it closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_followed_child_that_is_killed_is_told_closed() {
    let mut h = harness().await;
    let (caller, child, cli, t) = child_running_t(&mut h).await;
    cli.emit(burrow_provider::ProviderEvent::BackgroundWork {
        running: 1,
        wakes: true,
    });
    cli.reply(&t, "waiting for the build");
    cli.complete(&t);
    h.told(&caller, "It still has background work", "T's end")
        .await;
    let url = h.daemon.mcp.url().expect("the tools server").to_string();
    let token = h.daemon.mcp.token(&caller);
    let args = json!({"agentId": child});
    let killed = tokio::task::spawn_blocking(move || rpc(&url, &token, "kill_agent", args))
        .await
        .unwrap();
    assert!(killed["result"]["isError"] != true, "{killed}");
    let notices = h.told(&caller, "was closed", "the kill").await;
    assert_eq!(notices.len(), 2, "{notices:#?}");
    h.stop().await;
}

/// Codex's M6b review 29 (`bootstrap.ts:1641-1646`): an agent waiting to
/// hear from one it prompted keeps its CLI through an idle release.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_waiting_on_a_child_keeps_its_cli() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    h.request(from_person(&caller, "hi", "interrupt")).await;
    let wait = json!({"type": "wait_for_finish_request", "agentId": caller});
    h.request(wait).await;
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    let released = burrow_daemon::agents::release_idle(&h.daemon, Duration::ZERO).await;
    assert!(!released.contains(&caller), "{released:?}");
    cli.reply(&t, "did t");
    cli.complete(&t);
    h.told(&caller, "did t", "T's end").await;
    h.stop().await;
}

/// Codex's M6b review 5, Gemini's 6: a Reef's notice ends the subscription
/// of its own route only. One that comes back before the route's answer
/// ends the subscription saved for it before the prompt went; a late one
/// of an older route leaves the newer route's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_notice_ends_its_own_routes_subscription() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let notice = |route: &str| {
        json!({"type": burrow_protocol::routing::FINISHED, "requestId": route,
               "noticeId": format!("{route}:final"), "routeId": route,
               "callerAgentId": caller, "agentId": "elsewhere-1", "title": "Builder",
               "serverId": "srv_other", "host": "other", "reason": "finished",
               "lastMessage": "done"})
    };
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mut answered = async || {
        let answer = tokio::time::timeout(Duration::from_secs(10), answers.recv()).await;
        answer.expect("answered").expect("an answer")
    };
    let routes = |h: &Harness| -> Vec<Option<String>> {
        (h.daemon.finish.records().into_iter())
            .map(|r| r.message_id)
            .collect()
    };

    // The notice is back before the Reef's answer is.
    let fast = finish::register_remote(&h.daemon, &caller, "route-fast").unwrap();
    assert!(finish::routed(&h.daemon, &notice("route-fast"), &late));
    answered().await;
    fast.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let none: Vec<Option<String>> = Vec::new();
    assert_eq!(routes(&h), none, "a subscription stays");

    // An older route's notice, after a newer route replaced it.
    let old = finish::register_remote(&h.daemon, &caller, "route-old").unwrap();
    old.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let new = finish::register_remote(&h.daemon, &caller, "route-new").unwrap();
    new.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let newer = [Some("route-new".to_string())];
    assert_eq!(routes(&h), newer);
    assert!(finish::routed(&h.daemon, &notice("route-old"), &late));
    answered().await;
    assert_eq!(routes(&h), newer, "the newer one ended");
    h.stop().await;
}

/// Codex's M7 review 19: the first wait for a failed turn after a restart
/// says it failed, before anything else has loaded the agent's timeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_turn_is_an_error_after_a_restart() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let config = || {
        let mut config = Config::ephemeral();
        config.home = Some(home.clone());
        config
    };
    let mut h = harness_with(config()).await;
    let agent = h.create("controlled").await;
    h.request(from_person(&agent, "go", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.fail(&t, "rate limited");
    h.until_running(&agent, false).await;
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    let h = harness_with(config()).await;
    let wait = burrow_daemon::agents::wait_for_turn(&h.daemon, &agent, Some(&t), Some(1000));
    let answer = wait.await;
    assert_eq!(answer["status"], "error", "{answer}");
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(error.contains("rate limited"), "{answer}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Codex's M7b review 22: a prompt a sender gave the id `<turn>:error` is
/// not that turn's error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_named_like_a_turns_error_is_not_it() {
    let mut h = harness().await;
    let agent = h.create("controlled").await;
    h.request(from_person(&agent, "go", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    cli.reply(&t, "done");
    cli.complete(&t);
    h.until_running(&agent, false).await;
    let mut named = from_person(&agent, "not an error", "interrupt");
    named["messageId"] = format!("{t}:error").into();
    h.request(named).await;
    let next = cli.prompt().await.turn_id;
    cli.started(&next);
    cli.complete(&next);
    h.until_running(&agent, false).await;
    let wait = burrow_daemon::agents::wait_for_turn(&h.daemon, &agent, Some(&t), Some(1000));
    let answer = wait.await;
    assert_eq!(answer["status"], "idle", "{answer}");
    h.stop().await;
}

/// Codex's M7 review 9, Gemini's 13, and M7b's 9 and 3: the Reef's answers
/// for two routes of a pair come back in reverse. The older one, which the
/// Reef no longer follows (it retired it as it took the newer one), ends at
/// once, and the newer one's notice leaves no subscription behind; so too
/// when the newer one's notice came before the older one's answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_route_accepted_after_a_newer_one_ends_at_once() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let older = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    let newer = finish::register_remote(&h.daemon, &caller, "route-2").unwrap();
    newer.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    older.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", false);
    let routes: Vec<Option<String>> = (h.daemon.finish.records().into_iter())
        .map(|r| r.message_id)
        .collect();
    assert_eq!(routes, [Some("route-2".to_string())]);
    let notice = routed_notice(&caller, "route-2", "r2");
    assert!(finish::routed(&h.daemon, &notice, &late));
    next_answer(&mut answers).await;
    until_no_subscriptions(&h, "both routes ended").await;

    // The newer one is told of its end before the older one's answer.
    let older = finish::register_remote(&h.daemon, &caller, "route-3").unwrap();
    let newer = finish::register_remote(&h.daemon, &caller, "route-4").unwrap();
    newer.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let notice = routed_notice(&caller, "route-4", "r4");
    assert!(finish::routed(&h.daemon, &notice, &late));
    next_answer(&mut answers).await;
    older.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", false);
    until_no_subscriptions(&h, "the older route ended").await;
    h.stop().await;
}

/// Codex's M7b review 15: a route's notice queued for a busy caller is
/// taken back when a newer route of the pair replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_routes_queued_notice_is_taken_back() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("deaf").await;
    h.request(from_person(&caller, "work", "interrupt")).await;
    let mut cli = h.deaf.next().await;
    let ct = cli.prompt().await.turn_id;
    cli.started(&ct);
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let older = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    older.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let notice = routed_notice(&caller, "route-1", "r1");
    assert!(finish::routed(&h.daemon, &notice, &late));
    let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": caller}});
    let queued = |sync: &Value| sync["snapshot"]["items"].as_array().map_or(0, Vec::len);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while queued(&h.request(sync.clone()).await) != 1 {
        assert!(tokio::time::Instant::now() < deadline, "never queued");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let newer = finish::register_remote(&h.daemon, &caller, "route-2").unwrap();
    newer.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["delivered"], false, "{answer}");
    let now = h.request(sync).await;
    assert_eq!(queued(&now), 0, "{now}");
    h.stop().await;
}

/// Gemini's M7b review 3: the Reef took the older route last (it kept it
/// after the newer one), so the older one is followed and the newer one
/// retired. The older one stands, and its notice is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_route_the_reef_took_last_stands() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let older = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    let newer = finish::register_remote(&h.daemon, &caller, "route-2").unwrap();
    newer.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    older.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let routes: Vec<Option<String>> = (h.daemon.finish.records().into_iter())
        .map(|r| r.message_id)
        .collect();
    assert_eq!(routes, [Some("route-1".to_string())]);
    let notice = routed_notice(&caller, "route-1", "r1");
    assert!(finish::routed(&h.daemon, &notice, &late));
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["delivered"], true, "{answer}");
    until_no_subscriptions(&h, "the route told").await;
    h.stop().await;
}

/// Codex's M7 review 10: a route's notice that waits to be queued while a
/// newer route of the pair replaces it is not told: the caller hears only
/// of the route that stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_routes_notice_is_not_told() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let older = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    older.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let admit = h.barriers.arm("notice-admit");
    let notice = routed_notice(&caller, "route-1", "r1");
    assert!(finish::routed(&h.daemon, &notice, &late));
    reached(&admit, "notice-admit").await;
    let newer = finish::register_remote(&h.daemon, &caller, "route-2").unwrap();
    newer.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    admit.release();
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["delivered"], false, "{answer}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = h.notices(&caller).await;
    assert!(notices.is_empty(), "{notices:#?}");
    let routes: Vec<Option<String>> = (h.daemon.finish.records().into_iter())
        .map(|r| r.message_id)
        .collect();
    assert_eq!(routes, [Some("route-2".to_string())]);
    h.stop().await;
}

/// Codex's M6b review 16, Gemini's 12: a withdrawal is answered once the
/// subscription that waited on the message is gone from the file: a stop
/// right after it does not bring the subscription back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_withdrawal_takes_its_subscription_with_it() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    h.request(from_person(&child, "busy", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let ct = cli.prompt().await.turn_id;
    cli.started(&ct);
    let queued = h.prompt(&caller, &child, "q", "queue").await;
    let message = queued["structuredContent"]["messageId"].clone();
    assert_eq!(h.daemon.finish.records().len(), 1);
    let withdraw = json!({"type": "agent.queue.withdraw.request", "agentId": child,
                          "messageId": message});
    let withdrawn = h.request(withdraw).await;
    assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
    assert_eq!(h.daemon.finish.records(), Vec::new(), "still saved");
    h.stop().await;
}

/// Waits until no finish subscription is kept.
async fn until_no_subscriptions(h: &Harness, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let records = h.daemon.finish.records();
        if records.is_empty() {
            return;
        }
        let late = tokio::time::Instant::now() >= deadline;
        assert!(!late, "{what}: a subscription stays: {records:#?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A Reef's notice to `caller` about `elsewhere-1`, of the route `route`.
fn routed_notice(caller: &str, route: &str, request: &str) -> Value {
    json!({"type": burrow_protocol::routing::FINISHED, "requestId": request,
           "noticeId": format!("{route}:final"), "routeId": route,
           "callerAgentId": caller, "agentId": "elsewhere-1", "title": "Builder",
           "serverId": "srv_other", "host": "other", "reason": "finished",
           "lastMessage": "done"})
}

/// The next answer a routed notice got, within 10 s: its payload.
async fn next_answer(answers: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Value {
    let answer = tokio::time::timeout(Duration::from_secs(10), answers.recv()).await;
    let answer = answer.expect("answered").expect("an answer");
    answer["message"]["payload"].clone()
}

/// Gemini's M6c review 1, Codex's 6: a routed notice its caller took up
/// before Burrow restarted is in the caller's timeline. Sent again after
/// the restart, it is answered as delivered, not waited on for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notice_taken_up_before_a_restart_is_answered_after_it() {
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let config = || {
        let mut config = Config::ephemeral();
        config.home = Some(home.clone());
        config
    };
    let mut h = harness_with(config()).await;
    let caller = h.create("echo").await;
    let routed = burrow_daemon::mcp::finish::routed;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let notice = routed_notice(&caller, "route-1", "r1");
    assert!(routed(&h.daemon, &notice, &late));
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["delivered"], true, "{answer}");
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    let h = harness_with(config()).await;
    let notice = routed_notice(&caller, "route-1", "r2");
    assert!(routed(&h.daemon, &notice, &late));
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["delivered"], true, "{answer}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Gemini's M6c review 2: a child deleted after its CLI was sent the
/// caller's prompt, and before it said anything of it. The subscription
/// does not wait on that prompt for good: the caller is told, and it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_deleted_before_its_cli_took_the_prompt_up_is_told() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    cli.prompt().await;
    h.request(json!({"type": "delete_agent_request", "agentId": child}))
        .await;
    h.told(&caller, "is unavailable", "the deletion").await;
    until_no_subscriptions(&h, "the deleted child's").await;
    h.stop().await;
}

/// The same, the subscription accepted while the child is partly gone: it
/// must not follow a child that will never do anything more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_that_opens_as_its_child_is_deleted_tells_it() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    cli.prompt().await;
    let half = h.barriers.arm("agent-half-deleted");
    let opening = h.barriers.arm("watch-opening");
    let delete = json!({"type": "delete_agent_request", "agentId": child});
    tokio::join!(h.request(delete), async {
        reached(&half, "agent-half-deleted").await;
        reached(&opening, "watch-opening").await;
        opening.release();
        // It looks at the child once more on this side of the gap.
        tokio::time::sleep(Duration::from_millis(100)).await;
        half.release();
    });
    h.told(&caller, "is unavailable", "the deletion").await;
    until_no_subscriptions(&h, "the deleted child's").await;
    h.stop().await;
}

/// The same, the child gone before the subscription's own task ran at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_deleted_before_anyone_watched_its_prompt_is_told() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    let watch = h.barriers.arm("prompt-watch");
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let turn = cli.prompt().await.turn_id;
    cli.started(&turn);
    h.until_running(&child, true).await;
    reached(&watch, "prompt-watch").await;
    h.request(json!({"type": "delete_agent_request", "agentId": child}))
        .await;
    watch.release();
    h.told(&caller, "is unavailable", "the deletion").await;
    until_no_subscriptions(&h, "the deleted child's").await;
    h.stop().await;
}

/// Gemini's M6c review 3, Codex's 7: a turn cut off after its CLI said a
/// steer joined it, and before the pump reported the steer: the steer's
/// watch reads from the join, so the caller hears the turn was canceled,
/// not that the child finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_is_followed_from_where_it_joined() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let steered = async {
        let steer = cli.steer().await;
        // Not before the steer is out: T's own prompt passes there too.
        let sent = h.barriers.arm("dispatch-sent");
        cli.steered(&steer.message_id, burrow_provider::SteerAnswer::Joined);
        reached(&sent, "dispatch-sent").await;
        cli.canceled(&t);
        h.until_running(&child, false).await;
        sent.release();
    };
    tokio::join!(h.prompt(&caller, &child, "more", "steer"), steered);
    let notices = h.told(&caller, "was canceled", "the cut").await;
    let finished = notices.iter().any(|n| n.to_string().contains("finished."));
    assert!(!finished, "{notices:#?}");
    h.stop().await;
}

/// Codex's M6c review 15 (`isTerminal`): a turn that completes as a
/// person's prompt replaces it left the child running. It is not the
/// child's end; the replacing turn's is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_completes_as_it_is_replaced_is_not_told() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let interrupting = from_person(&child, "p", "interrupt");
    let (_, ()) = tokio::join!(h.request(interrupting), async {
        cli.interrupt().await;
        cli.reply(&t, "did t");
        cli.complete(&t);
    });
    let p = cli.prompt().await.turn_id;
    cli.started(&p);
    cli.reply(&p, "did p");
    cli.complete(&p);
    let notices = h.told(&caller, "did p", "P's end").await;
    let told: Vec<String> = notices.iter().map(Value::to_string).collect();
    assert!(!told.iter().any(|n| n.contains("did t")), "{told:#?}");
    h.stop().await;
}

/// Codex's M6c review 17: a watch a newer prompt of the pair replaced
/// between its last look and its notice's admission queues nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_replaced_as_its_notice_is_admitted_queues_nothing() {
    let mut h = harness().await;
    let (caller, child, mut cli, t) = child_running_t(&mut h).await;
    let admit = h.barriers.arm("notice-admit");
    cli.reply(&t, "did t");
    cli.complete(&t);
    reached(&admit, "notice-admit").await;
    h.prompt(&caller, &child, "q", "interrupt").await;
    let q = cli.prompt().await.turn_id;
    cli.started(&q);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while h.daemon.finish.records().len() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "T's watch stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    admit.release();
    cli.reply(&q, "did q");
    cli.complete(&q);
    let notices = h.told(&caller, "did q", "Q's end").await;
    let told: Vec<String> = notices.iter().map(Value::to_string).collect();
    assert!(!told.iter().any(|n| n.contains("did t")), "{told:#?}");
    h.stop().await;
}

/// Codex's M6c review 18: two requests asked together are both queued for
/// a caller that cannot take them yet, so one answered meanwhile is still
/// told, as Paseo queues a snapshot's requests before it waits on any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_requests_asked_together_are_both_told() {
    let mut h = harness().await;
    let caller = h.create("deaf").await;
    h.request(from_person(&caller, "work", "interrupt")).await;
    let mut caller_cli = h.deaf.next().await;
    let ct = caller_cli.prompt().await.turn_id;
    caller_cli.started(&ct);
    let child = h.create("controlled").await;
    let opening = h.barriers.arm("watch-opening");
    h.prompt(&caller, &child, "t", "interrupt").await;
    let mut cli = h.sessions.next().await;
    let t = cli.prompt().await.turn_id;
    cli.started(&t);
    reached(&opening, "watch-opening").await;
    for id in ["p1", "p2"] {
        let request = json!({"id": id, "kind": "tool", "name": "Bash",
                             "input": {"command": format!("echo {id}")}});
        cli.ask(id, request);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let asking = (h.daemon)
            .read(|store| (store.agents.get(&child)).map_or(0, |a| a.pending_permissions.len()));
        if asking == 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{asking} asked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    opening.release();
    // Queued behind the caller's turn, as far as each gets.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let deny = json!({"behavior": "deny", "message": "no"});
    burrow_daemon::agents::respond_permission(&h.daemon, &child, "p2", deny).unwrap();
    caller_cli.complete(&ct);
    let told = caller_cli.prompt().await;
    assert!(told.text.contains("echo p1"), "{}", told.text);
    let text = &told.text;
    assert!(text.contains("echo p2"), "p2 was not told: {text}");
    h.stop().await;
}

/// Codex's M6c review 16: a wait asked while a person's prompt is admitted
/// and not yet started waits for it, as Paseo's waits for the operation in
/// progress (`waitForDispatch`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_waits_for_a_persons_prompt_not_started_yet() {
    let mut h = harness().await;
    let agent = h.create("controlled").await;
    let drain = h.barriers.arm("queue-drain");
    let (daemon, id) = (h.daemon.clone(), agent.clone());
    let sending = tokio::spawn(async move {
        let asks = burrow_daemon::agents::Asks::behavior(Some("interrupt"));
        let sent = burrow_daemon::agents::send(&daemon, &id, "go", None, Vec::new(), asks, None);
        sent.await.map(|sent| sent.delivery)
    });
    reached(&drain, "queue-drain").await;
    let wait = json!({"type": "wait_for_finish_request", "agentId": agent, "timeoutMs": 600});
    let waited = h.request(wait).await;
    drain.release();
    assert_eq!(waited["status"], "timeout", "{waited}");
    let sent = tokio::time::timeout(Duration::from_secs(10), sending).await;
    let sent = sent.expect("sent").unwrap();
    assert_eq!(sent, Ok(burrow_daemon::agents::Delivery::Started));
    h.stop().await;
}

/// Gemini's M6c review 4, Codex's 9: a route's notice that comes back before
/// its answer ends the pair's older subscription too once the answer comes
/// (the Reef retired that route when it took this one), and a notice of a
/// route this host does not keep (one it refused, or lost to a restart,
/// which the Reef kept) ends the pair's subscriptions it does keep.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_routed_notice_ends_what_the_reef_retired() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (child, server) = ("elsewhere-1", "srv_other");

    let older = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    older.accept_remote(&h.daemon, &caller, child, server, true);
    let fast = finish::register_remote(&h.daemon, &caller, "route-2").unwrap();
    let notice = routed_notice(&caller, "route-2", "r1");
    assert!(finish::routed(&h.daemon, &notice, &late));
    next_answer(&mut answers).await;
    fast.accept_remote(&h.daemon, &caller, child, server, true);
    until_no_subscriptions(&h, "the older route's").await;

    let kept = finish::register_remote(&h.daemon, &caller, "route-3").unwrap();
    kept.accept_remote(&h.daemon, &caller, child, server, true);
    let notice = routed_notice(&caller, "route-lost", "r2");
    assert!(finish::routed(&h.daemon, &notice, &late));
    next_answer(&mut answers).await;
    until_no_subscriptions(&h, "the kept route's").await;
    h.stop().await;
}

/// Gemini's M6c review 4: a caller archived while a routed notice waits in
/// its queue is done with the child: its subscription ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_archived_while_told_ends_its_remote_subscription() {
    use burrow_daemon::mcp::finish;
    let mut h = harness().await;
    let caller = h.create("deaf").await;
    h.request(from_person(&caller, "work", "interrupt")).await;
    let mut cli = h.deaf.next().await;
    let ct = cli.prompt().await.turn_id;
    cli.started(&ct);
    let route = finish::register_remote(&h.daemon, &caller, "route-1").unwrap();
    route.accept_remote(&h.daemon, &caller, "elsewhere-1", "srv_other", true);
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let notice = routed_notice(&caller, "route-1", "r1");
    assert!(finish::routed(&h.daemon, &notice, &late));
    tokio::time::sleep(Duration::from_millis(800)).await;
    let request = json!({"type": "archive_agent_request", "agentId": caller,
                         "requestId": uuid::Uuid::new_v4().to_string()});
    let (archived, ()) = tokio::join!(h.client.request(request, WITHIN), async {
        cli.interrupt().await;
        cli.canceled(&ct);
    });
    archived.expect("archived");
    let answer = next_answer(&mut answers).await;
    assert_eq!(answer["gone"], true, "{answer}");
    until_no_subscriptions(&h, "the archived caller's").await;
    h.stop().await;
}

/// Codex's M6c review 24: a Reef that sends a notice again while the caller
/// cannot take it yet leaves one wait for it, not one more each time: the
/// newest request is answered, the older ones stop waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notice_sent_again_is_waited_on_once() {
    let mut h = harness().await;
    let caller = h.create("deaf").await;
    h.request(from_person(&caller, "work", "interrupt")).await;
    let mut cli = h.deaf.next().await;
    let ct = cli.prompt().await.turn_id;
    cli.started(&ct);
    let routed = burrow_daemon::mcp::finish::routed;
    let (late, mut answers) = tokio::sync::mpsc::unbounded_channel::<Value>();
    for request in ["r1", "r2", "r3"] {
        let notice = routed_notice(&caller, "route-1", request);
        assert!(routed(&h.daemon, &notice, &late));
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    cli.complete(&ct);
    let told = cli.prompt().await.turn_id;
    cli.started(&told);
    let first = next_answer(&mut answers).await;
    assert_eq!(first["requestId"], "r3", "{first}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(answers.try_recv().is_err(), "more than one wait answered");
    h.stop().await;
}

/// Codex's M6c review 8: a wait on the agent as a whole that saw turn A run
/// says how a turn ended only for the turn its answer is of: A cut off and
/// B finished before it looked again, its answer is B's, without A's cancel.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_agent_wait_does_not_mix_two_turns() {
    let mut h = harness().await;
    let agent = h.create("controlled").await;
    h.request(from_person(&agent, "a", "interrupt")).await;
    let mut cli = h.sessions.next().await;
    let a = cli.prompt().await.turn_id;
    cli.started(&a);
    let waiting = h.barriers.arm("wait-waiting");
    let (daemon, id) = (h.daemon.clone(), agent.clone());
    let wait = tokio::spawn(async move {
        burrow_daemon::agents::wait_for_finish(&daemon, &id, Some(20_000)).await
    });
    reached(&waiting, "wait-waiting").await;
    let (_, ()) = tokio::join!(h.request(from_person(&agent, "b", "interrupt")), async {
        cli.interrupt().await;
        cli.canceled(&a);
    });
    let b = cli.prompt().await.turn_id;
    cli.started(&b);
    cli.reply(&b, "did b");
    cli.complete(&b);
    h.until_running(&agent, false).await;
    waiting.release();
    let answer = tokio::time::timeout(Duration::from_secs(10), wait).await;
    let answer = answer.expect("answered").unwrap();
    assert_eq!(answer["lastMessage"], "did b", "{answer}");
    assert_eq!(answer["turnId"], b.as_str(), "{answer}");
    assert_ne!(answer["outcome"]["kind"], "canceled", "{answer}");
    h.stop().await;
}

/// Codex's M6c review 28 (`paseo-tools.ts:1809-1813`): a child whose first
/// prompt could not be saved promises its caller no notice.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_first_prompt_was_not_saved_promises_no_notice() {
    use std::os::unix::fs::PermissionsExt;
    let home = std::env::temp_dir().join(format!("burrow-notices-home-{}", uuid::Uuid::new_v4()));
    let mut config = Config::ephemeral();
    config.home = Some(home.clone());
    let mut h = harness_with(config).await;
    let caller = h.create("echo").await;
    let queues = home.join("queues");
    std::fs::set_permissions(&queues, std::fs::Permissions::from_mode(0o555)).unwrap();
    // A user the mode does not stop (root) cannot make the save fail.
    if std::fs::write(queues.join("probe"), "x").is_ok() {
        std::fs::set_permissions(&queues, std::fs::Permissions::from_mode(0o755)).unwrap();
        h.stop().await;
        let _ = std::fs::remove_dir_all(&home);
        return;
    }
    let url = h.daemon.mcp.url().expect("the tools server").to_string();
    let token = h.daemon.mcp.token(&caller);
    let args = json!({"title": "Child", "provider": "controlled/test-1",
                      "initialPrompt": "go", "settings": {"modeId": "default"}});
    let made = tokio::task::spawn_blocking(move || rpc(&url, &token, "create_agent", args))
        .await
        .unwrap();
    std::fs::set_permissions(&queues, std::fs::Permissions::from_mode(0o755)).unwrap();
    let guidance = made["result"]["structuredContent"]["guidance"].to_string();
    assert!(guidance.contains("Creation acknowledged"), "{made}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}
