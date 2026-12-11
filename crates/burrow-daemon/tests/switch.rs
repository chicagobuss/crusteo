//! A chat moved to another provider mid-chat, Paseo 0.19.1's provider
//! switch (`agent.provider.switch.request`), with both providers' CLIs
//! driven by hand: the request and its answers, the `provider_switch` row
//! and what the new provider is told, a switch while a turn runs and with
//! messages queued, a daemon stopped mid-switch, and a caller following the
//! chat across it. The cases follow Paseo's `provider-switching.e2e.test.ts`
//! and `provider-switch.integration.test.ts` at v0.19.1, by line.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::client::Client;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_protocol::barrier::{Barriers, Gate};
use burrow_provider::controlled::{ControlledProvider, Controller, Sessions};
use burrow_provider::echo::EchoProvider;
use serde_json::{Value, json};

const WITHIN: Option<Duration> = Some(Duration::from_secs(20));

struct Harness {
    running: Running,
    daemon: Arc<Daemon>,
    client: Client,
    cwd: PathBuf,
    /// The sessions of `controlled`, where chats start.
    first: Sessions,
    /// The sessions of `second`, where they move.
    second: Sessions,
    /// The sessions of `eager`, which say when they are up, as Codex's do.
    eager: Sessions,
    barriers: Barriers,
}

async fn harness() -> Harness {
    harness_with(Config::ephemeral()).await
}

async fn harness_with(config: Config) -> Harness {
    let cwd = std::env::temp_dir().join(format!("burrow-switch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let barriers = config.barriers.clone();
    let daemon = Daemon::open(config).unwrap();
    daemon.agents.register(Arc::new(EchoProvider {
        chunk_delay: Duration::from_millis(2),
        slow_delay: Duration::from_secs(30),
    }));
    let (first, first_sessions) = ControlledProvider::new("controlled");
    daemon.agents.register(Arc::new(first));
    let (second, second_sessions) = ControlledProvider::new("second");
    daemon.agents.register(Arc::new(second));
    // A provider whose sessions never open.
    let (broken, broken_sessions) = ControlledProvider::new("broken");
    drop(broken_sessions);
    daemon.agents.register(Arc::new(broken));
    let (eager, eager_sessions) = ControlledProvider::opening_at_start("eager");
    daemon.agents.register(Arc::new(eager));
    let running = start(daemon.clone()).await.expect("start");
    let client = Client::connect(&running.local_addr.to_string())
        .await
        .expect("connect");
    Harness {
        running,
        daemon,
        client,
        cwd,
        first: first_sessions,
        second: second_sessions,
        eager: eager_sessions,
        barriers,
    }
}

/// One request on `client`, answered.
async fn ask(client: &mut Client, mut request: Value) -> Value {
    request["requestId"] = uuid::Uuid::new_v4().to_string().into();
    client.request(request, WITHIN).await.expect("answered")
}

impl Harness {
    async fn request(&mut self, request: Value) -> Value {
        ask(&mut self.client, request).await
    }

    async fn create(&mut self, provider: &str) -> String {
        let created = self
            .request(json!({"type": "agent.create.request", "labels": {},
                            "config": {"provider": provider, "cwd": self.cwd.to_string_lossy()}}))
            .await;
        created["agent"]["id"].as_str().expect("an id").to_string()
    }

    /// A chat on `controlled` whose first turn said `reply`, and its CLI.
    async fn chat(&mut self, reply: &str) -> (String, Controller) {
        let agent = self.create("controlled").await;
        let hello = person(&agent, "hello there", "interrupt");
        self.request(hello).await;
        let mut cli = self.first.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        cli.reply(&t, reply);
        cli.complete(&t);
        self.until_running(&agent, false).await;
        (agent, cli)
    }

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

    fn provider_of(&self, agent: &str) -> Option<String> {
        self.daemon
            .read(|store| store.agent(agent).map(|a| a.provider.clone()))
    }

    /// The agent's timeline items, as a client that reads provider switches
    /// sees them, and its `activeSegmentStartSeq`.
    async fn timeline(&mut self, agent: &str) -> (Vec<Value>, u64) {
        let fetch = json!({"type": "fetch_agent_timeline_request", "agentId": agent,
                           "direction": "tail", "limit": 100, "projection": "canonical"});
        let page = self.request(fetch).await;
        let items = (page["entries"].as_array().unwrap().iter())
            .map(|e| e["item"].clone())
            .collect();
        (items, page["activeSegmentStartSeq"].as_u64().unwrap_or(0))
    }

    async fn stop(self) {
        self.client.close().await;
        self.running.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

/// A person's prompt `text` to `agent`.
fn person(agent: &str, text: &str, behavior: &str) -> Value {
    json!({"type": "send_agent_message_request", "agentId": agent, "text": text,
           "messageId": uuid::Uuid::new_v4().to_string(), "activeTurnBehavior": behavior})
}

/// `agent.provider.switch.request` to `second`.
fn switch(agent: &str, text: &str, message_id: &str) -> Value {
    json!({"type": "agent.provider.switch.request", "agentId": agent, "provider": "second",
           "text": text, "messageId": message_id})
}

/// [`switch`], to wait for the running turn's end.
fn switch_queued(agent: &str, text: &str, message_id: &str) -> Value {
    let mut request = switch(agent, text, message_id);
    request["activeTurnBehavior"] = "queue".into();
    request
}

async fn reached(gate: &Gate, point: &str) {
    tokio::time::timeout(Duration::from_secs(10), gate.reached())
        .await
        .unwrap_or_else(|_| panic!("the daemon never got to {point}"));
}

/// `provider-switching.e2e.test.ts:243` and `provider-switch.integration.
/// test.ts:301`: a switch moves the chat, keeping its history: one
/// `provider_switch` row, the new provider's, at `activeSegmentStartSeq`;
/// the new provider's first prompt carries the history before it, the
/// timeline's row only the prompt; the old session goes, and the agent's
/// record is on the new provider. A retry of the same request is answered
/// again, and starts nothing. A client without `timeline_provider_switches`
/// is not shown the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_moves_the_chat_and_keeps_its_history() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first reply on controlled").await;
    let switching = ask(&mut h.client, switch(&agent, "Continue on second", "sw-1"));
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let prompt = cli.prompt().await;
        assert!(
            prompt.text.contains("<chat-history-summary>"),
            "{}",
            prompt.text
        );
        let text = &prompt.text;
        assert!(text.contains("hello there"), "{text}");
        assert!(text.contains("first reply on controlled"), "{text}");
        assert!(text.ends_with("Continue on second"), "{text}");
        cli.started(&prompt.turn_id);
        cli.reply(&prompt.turn_id, "second reply");
        cli.complete(&prompt.turn_id);
        // Kept for the retry below, which must start nothing.
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    assert_eq!(answer["agent"]["provider"], "second", "{answer}");
    assert!(answer.get("deliveryStatus").is_none(), "{answer}");
    old.shutdown().await;
    assert_eq!(h.provider_of(&agent).as_deref(), Some("second"));

    let (items, start) = h.timeline(&agent).await;
    let markers: Vec<&Value> = (items.iter())
        .filter(|item| item["type"] == "provider_switch")
        .collect();
    assert_eq!(markers.len(), 1, "{items:#?}");
    assert_eq!(markers[0]["fromProvider"], "controlled");
    assert_eq!(markers[0]["toProvider"], "second");
    assert!(markers[0]["context"]["includedItems"].as_u64() > Some(0));
    assert!(start > 0);
    let prompted = (items.iter())
        .filter(|item| item["type"] == "user_message")
        .map(|item| item["text"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(prompted, ["hello there", "Continue on second"]);

    // A client that does not read provider switches does not see the row.
    let page = burrow_daemon::handlers::handle(
        &h.daemon,
        &mut burrow_daemon::subscriptions::Subscriptions::for_client(false),
        burrow_daemon::agent_requests::ClientShape::default(),
        &tokio::sync::mpsc::unbounded_channel().0,
        json!({"type": "fetch_agent_timeline_request", "requestId": "legacy",
               "agentId": agent, "direction": "tail", "limit": 100}),
    );
    let page = &page[0]["message"]["payload"];
    let entries = page["entries"].as_array().unwrap();
    let shown = |e: &Value| e["item"]["type"] != "provider_switch";
    assert!(entries.iter().all(shown));
    assert_eq!(page["activeSegmentStartSeq"].as_u64(), Some(start));

    let retry = switch(&agent, "Continue on second", "sw-1");
    let again = h.request(retry).await;
    assert_eq!(again["accepted"], true, "{again}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.second.try_next().is_none(), "a second session started");
    h.stop().await;
}

/// `provider-switching.e2e.test.ts:243`: a switch whose target does not
/// open leaves the chat where it was, with no row; one whose first turn
/// fails after the move answers with the error and the agent, now on the
/// new provider; and a switch to the provider the chat is on is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_that_fails_says_where_the_chat_is() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    let mut broken = switch(&agent, "To nowhere", "sw-broken");
    broken["provider"] = "broken".into();
    let answer = h.request(broken).await;
    assert_eq!(answer["accepted"], false, "{answer}");
    assert!(answer.get("agent").is_none(), "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    let (items, start) = h.timeline(&agent).await;
    assert!(items.iter().all(|item| item["type"] != "provider_switch"));
    assert_eq!(start, 0);

    let mut unknown = switch(&agent, "To nowhere", "sw-unknown");
    unknown["provider"] = "nope".into();
    let answer = h.request(unknown).await;
    let error = answer["error"].as_str().unwrap_or_default();
    let unknown = "Unknown provider 'nope'. Configured providers: ";
    assert!(error.starts_with(unknown), "{answer}");

    let mut same = switch(&agent, "Stay", "sw-same");
    same["provider"] = "controlled".into();
    let answer = h.request(same).await;
    let error = format!("Agent {agent} is already using provider 'controlled'");
    assert_eq!(answer["error"], error.as_str(), "{answer}");

    // The new provider's CLI exits as its first prompt comes: the chat has
    // moved, and says so.
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-2"));
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let _prompt = cli.prompt().await;
        cli.exit(Some("rate limited"));
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert_eq!(answer["agent"]["provider"], "second", "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("second"));
    h.stop().await;
}

/// `provider-switching.e2e.test.ts:974` and `:1003`: while a turn runs, a
/// switch that does not wait is refused; one that waits is queued, its
/// queue entry saying the provider, and runs on the new provider once the
/// turn ends. Sent now (promoted), it cuts the running turn off, and what
/// was queued after it goes to the new provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_while_a_turn_runs() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);

    let refused = h.request(switch(&agent, "Now", "sw-now")).await;
    assert_eq!(refused["accepted"], false, "{refused}");
    let running = format!("Cannot switch provider while agent {agent} is running");
    assert_eq!(refused["error"], running.as_str(), "{refused}");

    let queued = h.request(switch_queued(&agent, "Do Z", "sw-z")).await;
    assert_eq!(queued["accepted"], true, "{queued}");
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    assert_eq!(queued["messageId"], "sw-z", "{queued}");
    let sync = h
        .request(json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}}))
        .await;
    let items = sync["snapshot"]["items"].clone();
    assert_eq!(items.as_array().map(Vec::len), Some(1), "{sync}");
    let switched = &items[0]["value"]["providerSwitch"];
    assert_eq!(*switched, json!({"provider": "second"}), "{sync}");
    let opened = h.second.try_next().is_some();
    assert!(!opened, "opened before the turn ended");

    h.request(person(&agent, "and then this", "queue")).await;
    let promote = json!({"type": "agent.queue.promote.request", "agentId": agent,
                         "messageId": "sw-z", "activeTurnBehavior": "interrupt"});
    let promoted = h.request(promote).await;
    assert_eq!(promoted["promoted"], true, "{promoted}");
    assert!(old.interrupt().await.is_some());
    old.canceled(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await;
    assert!(z.text.ends_with("Do Z"), "{}", z.text);
    cli.started(&z.turn_id);
    cli.complete(&z.turn_id);
    let next = cli.prompt().await;
    let text = &next.text;
    assert!(text.contains("and then this"), "{text}");
    assert!(!text.contains("<chat-history-summary>"), "{text}");
    h.stop().await;
}

/// `delivery.test.ts:3108`, `:3153` and `provider-switching.e2e.test.ts:906`:
/// a person's switch with a message queued for the provider it leaves is
/// queued behind it, as an interrupt (`enqueueDirect`), so the message goes
/// there first, cutting the running turn off, and the switch after its
/// turn; a message that comes while the switch opens the new provider goes
/// to the new provider, after the switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_with_queued_messages() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    h.request(person(&agent, "for controlled", "queue")).await;
    let behind = h.request(switch(&agent, "Switch with M1", "sw-m1")).await;
    assert_eq!(behind["accepted"], true, "{behind}");
    assert_eq!(behind["deliveryStatus"], "queued", "{behind}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));

    let opened = h.barriers.arm("switch-opened");
    assert!(old.interrupt().await.is_some());
    old.canceled(&t);
    let queued = old.prompt().await;
    assert!(queued.text.contains("for controlled"), "{}", queued.text);
    old.started(&queued.turn_id);
    old.complete(&queued.turn_id);
    reached(&opened, "switch-opened").await;
    // While the new provider opens: a message for after the switch.
    let (_, ()) = tokio::join!(h.request(person(&agent, "Report M2", "queue")), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        opened.release();
    });
    let mut cli = h.second.next().await;
    let m1 = cli.prompt().await;
    assert!(m1.text.ends_with("Switch with M1"), "{}", m1.text);
    assert!(!m1.text.contains("Report M2"), "{}", m1.text);
    cli.started(&m1.turn_id);
    cli.complete(&m1.turn_id);
    let m2 = cli.prompt().await;
    assert!(m2.text.contains("Report M2"), "{}", m2.text);
    h.stop().await;
}

/// Paseo's crash rule (`reconcilePendingProviderSwitchUnlocked`,
/// `agent-manager.ts:2465-2498`; `provider-switch.integration.test.ts:424`):
/// a daemon that stopped with a switch under way and no `provider_switch`
/// row keeps the chat where it was; one that stopped after the row was
/// written moves the record to the new provider, closed, and the next
/// prompt starts the new provider with the history.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_cut_short_by_a_crash() {
    let home = scratch("home");
    let mut config = Config::ephemeral();
    config.home = Some(home.clone());
    let mut h = harness_with(config).await;
    let (agent, _old) = h.chat("before the crash").await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Moved on", "sw-crash"));
    // What is on disk as the switch is under way: a crash's home.
    let (crashed, committed) = (scratch("crashed"), scratch("committed"));
    let (_, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        let persist = h.daemon.read(|store| store.persist().cloned()).unwrap();
        let flushed = tokio::task::spawn_blocking(move || persist.flush()).await;
        flushed.unwrap().unwrap();
        copy_dir(&home, &crashed);
        copy_dir(&home, &committed);
        preparing.release();
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        std::mem::forget(cli);
    });
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    // Cut short before the row: still on `controlled`, nothing under way.
    let h = harness_with(home_at(&crashed)).await;
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    let config = (h.daemon).read(|store| store.provider_config(&agent).cloned());
    let under_way = config.is_some_and(|c| c.get("providerSwitch").is_some());
    assert!(!under_way, "still under way");
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    // Cut short after the row: on `second`, closed, the history carried
    // with its next prompt.
    let marker = json!({"type": "provider_switch", "fromProvider": "controlled",
                        "toProvider": "second", "fromModel": null, "toModel": null,
                        "fromSessionId": null, "toSessionId": null,
                        "context": {"includedItems": 2, "truncated": false,
                                    "charCount": 10, "budgetChars": 100000}});
    append_row(&committed, &agent, "second", marker);
    let mut h = harness_with(home_at(&committed)).await;
    assert_eq!(h.provider_of(&agent).as_deref(), Some("second"));
    let status = h.daemon.read(|store| store.agent(&agent).map(|a| a.status));
    let closed = burrow_protocol::directory::AgentStatus::Closed;
    assert_eq!(status, Some(closed));
    let after = person(&agent, "after the crash", "interrupt");
    h.request(after).await;
    let mut cli = h.second.next().await;
    let prompt = cli.prompt().await;
    assert!(prompt.text.contains("before the crash"), "{}", prompt.text);
    assert!(prompt.text.ends_with("after the crash"), "{}", prompt.text);
    h.stop().await;
    for dir in [&home, &crashed, &committed] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A caller following its child across a switch (`provider-switching.e2e.
/// test.ts:771`, for a finish notice): the child's turn ends with a switch
/// queued, so the caller is told it has queued messages and follows it;
/// the switch's first turn on the new provider is what it is told of next,
/// with the new provider's reply. Nothing says the child closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_follows_its_child_across_a_switch() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    let url = h.daemon.mcp.url().expect("the tools server").to_string();
    let token = h.daemon.mcp.token(&caller);
    let args = json!({"agentId": child, "prompt": "t", "notifyOnFinish": true,
                      "activeTurnBehavior": "interrupt"});
    let sent = tokio::task::spawn_blocking(move || rpc(&url, &token, "send_agent_prompt", args));
    let mut old = h.first.next().await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    sent.await.unwrap();
    let queued = h.request(switch_queued(&child, "Do Z", "sw-z")).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    old.reply(&t, "did t");
    old.complete(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.started(&z);
    cli.reply(&z, "did z on second");
    cli.complete(&z);
    let notices = told(&mut h, &caller, "did z on second").await;
    let texts: Vec<String> = notices.iter().map(Value::to_string).collect();
    let closed = texts.iter().any(|n| n.contains("was closed"));
    assert!(!closed, "{texts:#?}");
    let last = texts.last().unwrap();
    assert!(!last.contains("You will be notified again"), "{last}");
    h.stop().await;
}

/// `provider-switching.e2e.test.ts:771`: a wait for the agent asked while a
/// switch opens the new provider waits for the switch's first turn there,
/// and answers with its reply, not the old provider's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_follows_the_chat_across_a_switch() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("claude reply 1").await;
    let opened = h.barriers.arm("switch-opened");
    let switching = ask(&mut h.client, switch(&agent, "Switch", "sw-1"));
    let (answer, finish) = tokio::join!(switching, async {
        reached(&opened, "switch-opened").await;
        let (daemon, id) = (h.daemon.clone(), agent.clone());
        let wait = tokio::spawn(async move {
            burrow_daemon::agents::wait_for_finish(&daemon, &id, Some(15_000)).await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!wait.is_finished(), "answered while the switch opened");
        opened.release();
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!wait.is_finished(), "answered while the first turn ran");
        cli.reply(&t, "second reply 1");
        cli.complete(&t);
        wait.await.unwrap()
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    assert_eq!(finish["status"], "idle", "{finish}");
    assert_eq!(finish["final"]["provider"], "second", "{finish}");
    assert_eq!(finish["lastMessage"], "second reply 1", "{finish}");
    h.stop().await;
}

/// `provider-switching.e2e.test.ts:670`: a settings change meant for the
/// provider the chat left is refused once it moved; one that does not say
/// is refused while it moves; once it moved, both go to the new provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_settings_change_is_refused() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    let opened = h.barriers.arm("switch-opened");
    let model = |model: &str, expected: Option<&str>| {
        let mut request = json!({"type": "set_agent_model_request", "agentId": agent,
                                 "modelId": model});
        if let Some(expected) = expected {
            request["expectedProvider"] = expected.into();
        }
        request
    };
    let address = h.running.local_addr.to_string();
    let mut other = Client::connect(&address).await.expect("connect");
    let switching = ask(&mut h.client, switch(&agent, "Switch", "sw-1"));
    let (answer, mut cli) = {
        let during = async {
            reached(&opened, "switch-opened").await;
            let legacy = ask(&mut other, model("legacy", None)).await;
            let refused = "is switching providers without specifying expectedProvider";
            let error = legacy["error"].as_str().unwrap_or_default();
            assert!(error.contains(refused), "{legacy}");
            let stale = ask(&mut other, model("old", Some("controlled")));
            let ((), stale) = tokio::join!(
                async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    opened.release();
                },
                stale
            );
            let now = format!("because agent {agent} is now using 'second'");
            let error = stale["error"].as_str().unwrap_or_default();
            assert!(error.contains(&now), "{stale}");
            let mut cli = h.second.next().await;
            let t = cli.prompt().await.turn_id;
            cli.started(&t);
            cli
        };
        tokio::join!(switching, during)
    };
    assert_eq!(answer["accepted"], true, "{answer}");
    let ok = h.request(model("new", Some("second"))).await;
    assert_eq!(ok["accepted"], true, "{ok}");
    assert!(matches!(
        cli.next_command().await,
        burrow_provider::Command::SetModel(Some(model)) if model == "new"
    ));
    h.stop().await;
}

/// Codex's M7 review 1: a provider whose sessions open at once (Codex's)
/// is waited for before the chat leaves the provider it is on. One that
/// exits as it starts leaves the chat where it was, its session untouched;
/// one that comes up takes the chat, and what it said as it opened is the
/// agent's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_does_not_open_leaves_the_chat_working() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    let mut to_eager = switch(&agent, "To eager", "sw-e1");
    to_eager["provider"] = "eager".into();
    let switching = ask(&mut h.client, to_eager.clone());
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.eager.next().await;
        cli.exit(Some("could not start eager: not found"));
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(error.contains("could not start eager"), "{answer}");
    assert!(answer.get("agent").is_none(), "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    assert!(old.try_command().is_none(), "the old session was let go of");
    let (items, start) = h.timeline(&agent).await;
    assert!(items.iter().all(|item| item["type"] != "provider_switch"));
    assert_eq!(start, 0);
    h.request(person(&agent, "still here", "interrupt")).await;
    let still = old.prompt().await;
    assert!(still.text.ends_with("still here"), "{}", still.text);
    old.started(&still.turn_id);
    old.complete(&still.turn_id);
    h.until_running(&agent, false).await;

    to_eager["messageId"] = "sw-e2".into();
    let switching = ask(&mut h.client, to_eager);
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.eager.next().await;
        cli.session_started("eager-thread");
        let prompt = cli.prompt().await;
        cli.started(&prompt.turn_id);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    let persistence = (h.daemon).read(|store| store.agent(&agent)?.persistence.clone());
    assert_eq!(persistence.unwrap()["sessionId"], "eager-thread");
    // The switch's row names the session the new provider opened (Codex's
    // M7b review 19).
    let (items, _) = h.timeline(&agent).await;
    let marker = (items.iter()).find(|item| item["type"] == "provider_switch");
    assert_eq!(marker.unwrap()["toSessionId"], "eager-thread", "{items:#?}");
    h.stop().await;
}

/// Codex's M7 review 8: the old CLI exits on a promoted switch's interrupt
/// instead of saying its turn ended. The turn ends canceled, as one the CLI
/// canceled for the switch does; the caller following the chat is not told
/// it closed, and the switch goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_cli_exiting_on_the_switch_closes_nothing() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let child = h.create("controlled").await;
    let url = h.daemon.mcp.url().expect("the tools server").to_string();
    let token = h.daemon.mcp.token(&caller);
    let args = json!({"agentId": child, "prompt": "t", "notifyOnFinish": true,
                      "activeTurnBehavior": "interrupt"});
    let sent = tokio::task::spawn_blocking(move || rpc(&url, &token, "send_agent_prompt", args));
    let mut old = h.first.next().await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    sent.await.unwrap();
    let queued = h.request(switch_queued(&child, "Do Z", "sw-z")).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    let promote = json!({"type": "agent.queue.promote.request", "agentId": child,
                         "messageId": "sw-z", "activeTurnBehavior": "interrupt"});
    let promoted = h.request(promote).await;
    assert_eq!(promoted["promoted"], true, "{promoted}");
    assert!(old.interrupt().await.is_some());
    old.exit(None);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.started(&z);
    cli.complete(&z);
    let notices = told(&mut h, &caller, "was canceled").await;
    let texts: Vec<String> = notices.iter().map(Value::to_string).collect();
    let closed = texts.iter().any(|n| n.contains("was closed"));
    assert!(!closed, "{texts:#?}");
    h.stop().await;
}

/// Codex's M7 review 4, Gemini's 1: what the old CLI says once the switch
/// let go of it is not the chat's: not in its record, and no row after the
/// switch's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_cli_says_nothing_after_the_switch() {
    let mut h = harness().await;
    let (agent, old) = h.chat("first").await;
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-1"));
    let (answer, cli) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        cli
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    old.session_started("old-thread");
    let late = json!({"type": "assistant_message", "text": "late from controlled"});
    old.emit(burrow_provider::ProviderEvent::Item {
        turn: None,
        item: late,
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let persistence = (h.daemon).read(|store| store.agent(&agent)?.persistence.clone());
    let named = persistence.is_some_and(|p| p["sessionId"] == "old-thread");
    assert!(!named, "the old session named itself the chat's");
    let (items, _) = h.timeline(&agent).await;
    let late = |item: &Value| item["text"] == "late from controlled";
    assert!(!items.iter().any(late), "{items:#?}");
    drop(cli);
    h.stop().await;
}

/// Codex's M7 review 5: a permission the old CLI asks for while the switch
/// prepares stops it at its commit, and the chat stays, asking.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_while_the_switch_prepares_stops_it() {
    let mut h = harness().await;
    let (agent, old) = h.chat("first").await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-p"));
    let (answer, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        old.ask("q1", json!({"name": "Bash", "kind": "tool"}));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let asking =
            || (h.daemon).read(|store| store.agent(&agent).map(|a| a.pending_permissions.len()));
        while asking() != Some(1) {
            assert!(tokio::time::Instant::now() < deadline, "never asked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        preparing.release();
        let mut cli = h.second.next().await;
        let command = cli.next_command().await;
        let shut = matches!(command, burrow_provider::Command::Shutdown);
        assert!(shut, "{command:?}");
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    let asks = "has pending permission requests";
    let asks = format!("Cannot switch provider while agent {agent} {asks}");
    assert_eq!(answer["error"], asks.as_str(), "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    let config = (h.daemon).read(|store| store.provider_config(&agent).cloned());
    let under_way = config.is_some_and(|c| c.get("providerSwitch").is_some());
    assert!(!under_way, "still under way");
    h.stop().await;
}

/// Codex's M7 review 12: an agent deleted while its switch prepares leaves
/// no CLI of the new provider running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_mid_switch_leaves_no_new_cli() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-d"));
    let (answer, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        let (daemon, id) = (h.daemon.clone(), agent.clone());
        let deleting =
            tokio::spawn(async move { burrow_daemon::agents::delete(&daemon, &id).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        preparing.release();
        assert!(deleting.await.unwrap(), "not deleted");
        let mut cli = h.second.next().await;
        loop {
            let command = cli.next_command().await;
            if matches!(command, burrow_provider::Command::Shutdown) {
                break;
            }
        }
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert!(!h.daemon.agents.is_live(&agent));
    h.stop().await;
}

/// Gemini's M7 review 15: what the old session said while a promoted
/// switch cut its turn off is in the switch's row: the session it left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switch_row_names_the_session_it_left() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    let queued = h.request(switch_queued(&agent, "Do Z", "sw-z")).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    let promote = json!({"type": "agent.queue.promote.request", "agentId": agent,
                         "messageId": "sw-z", "activeTurnBehavior": "interrupt"});
    h.request(promote).await;
    assert!(old.interrupt().await.is_some());
    old.session_started("old-thread");
    old.canceled(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.started(&z);
    let (items, _) = h.timeline(&agent).await;
    let marker = (items.iter())
        .find(|item| item["type"] == "provider_switch")
        .expect("a switch row");
    assert_eq!(marker["fromSessionId"], "old-thread", "{marker}");
    h.stop().await;
}

/// Codex's M7 review 2 and 15, Gemini's 2 and 3: a first turn the new
/// provider refuses before it begins is the switch's failure, the chat
/// moved; the history goes with the next prompt the provider takes, of any
/// kind (here another agent's), and with none after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_history_goes_with_the_first_prompt_the_provider_takes() {
    let mut h = harness().await;
    let caller = h.create("echo").await;
    let (agent, _old) = h.chat("first reply on controlled").await;
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-r"));
    let (answer, mut cli) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let prompt = cli.prompt().await;
        let text = &prompt.text;
        assert!(text.contains("first reply on controlled"), "{text}");
        cli.fail(&prompt.turn_id, "rate limited");
        cli
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert_eq!(answer["agent"]["provider"], "second", "{answer}");
    let error = answer["error"].as_str().unwrap_or_default();
    assert!(error.contains("rate limited"), "{answer}");

    let url = h.daemon.mcp.url().expect("the tools server").to_string();
    let token = h.daemon.mcp.token(&caller);
    let args = json!({"agentId": agent, "prompt": "from the caller",
                      "activeTurnBehavior": "interrupt"});
    let sent = tokio::task::spawn_blocking(move || rpc(&url, &token, "send_agent_prompt", args));
    let message = cli.prompt().await;
    let text = &message.text;
    assert!(text.contains("<chat-history-summary>"), "{text}");
    assert!(text.contains("first reply on controlled"), "{text}");
    assert!(text.contains("from the caller"), "{text}");
    cli.started(&message.turn_id);
    cli.complete(&message.turn_id);
    sent.await.unwrap();
    h.until_running(&agent, false).await;

    h.request(person(&agent, "plain", "interrupt")).await;
    let plain = cli.prompt().await.text;
    assert!(!plain.contains("<chat-history-summary>"), "{plain}");
    assert!(plain.ends_with("plain"), "{plain}");
    h.stop().await;
}

/// Codex's M7 review 2: a queued switch whose first turn the new provider
/// refuses before it begins stays queued, held, for the chat's next prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_queued_switch_stays_queued() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    let queued = h.request(switch_queued(&agent, "Do Z", "sw-q")).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    old.complete(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.fail(&z, "rate limited");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}});
        let sync = h.request(sync).await;
        let items = queued_items(&sync);
        if items.len() == 1 {
            assert_eq!(items[0]["value"]["id"], "sw-q", "{sync}");
            assert_eq!(sync["snapshot"]["meta"]["held"], true, "{sync}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "not kept: {sync}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.stop().await;
}

/// Codex's M7 review 16, Gemini's 7: the first prompt carries the history
/// its switch's row says it does, read before that row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_prompt_carries_what_the_row_says() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    h.daemon.apply(|store| {
        let events = (0..80)
            .filter_map(|n| {
                let item = json!({"type": "user_message", "text": format!("item-{n:03}")});
                let at = "2026-12-04T00:00:00.000Z".to_string();
                store.append_timeline(&agent, item, None, at)
            })
            .collect();
        ((), events)
    });
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-80"));
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let prompt = cli.prompt().await;
        assert!(prompt.text.contains("item-000"), "{}", prompt.text);
        assert!(prompt.text.contains("item-079"), "{}", prompt.text);
        cli.started(&prompt.turn_id);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    h.stop().await;
}

/// Codex's M7 review 15, Gemini's M7 11 and M7b 5: a switch whose first
/// turn the new provider refused is retried as that first turn, history or
/// not, its refused prompt's row notwithstanding.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_is_retried_on_a_chat_with_no_history() {
    let mut h = harness().await;
    let agent = h.create("controlled").await;
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-a"));
    let (answer, mut cli) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let prompt = cli.prompt().await;
        cli.fail(&prompt.turn_id, "gone");
        cli
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert_eq!(answer["agent"]["provider"], "second", "{answer}");
    let switching = ask(&mut h.client, switch(&agent, "Go again", "sw-b"));
    let (answer, ()) = tokio::join!(switching, async {
        let prompt = cli.prompt().await;
        assert!(prompt.text.ends_with("Go again"), "{}", prompt.text);
        cli.started(&prompt.turn_id);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    h.stop().await;
}

/// Codex's M7b review 5, Gemini's 4: a new session whose CLI ended after
/// it opened, while the switch prepared, never takes the chat; the old
/// session stays, untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_ends_before_the_commit_takes_nothing() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-e"));
    let (answer, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        let mut cli = h.second.next().await;
        cli.close_commands();
        cli.exit(Some("crashed"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        preparing.release();
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert!(answer.get("agent").is_none(), "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    assert!(old.try_command().is_none(), "the old session was let go of");
    h.stop().await;
}

/// Codex's M7 review 26: a queued switch to the provider the chat is on
/// with a mode it does not take is not sent, and stays queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_switch_with_a_mode_the_provider_lacks() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    let mut same = switch_queued(&agent, "Plan it", "sw-mode");
    same["provider"] = "controlled".into();
    same["modeId"] = "bogus".into();
    let queued = h.request(same).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    old.complete(&t);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let sent = old.try_command();
    assert!(sent.is_none(), "{sent:?}");
    let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}});
    let sync = h.request(sync).await;
    assert_eq!(queued_items(&sync).len(), 1, "{sync}");
    h.stop().await;
}

/// The items of a queue sync's snapshot.
fn queued_items(sync: &Value) -> Vec<Value> {
    let items = sync["snapshot"]["items"].as_array();
    items.cloned().unwrap_or_default()
}

/// Codex's M7 review 17, Gemini's 8: a switch to a provider not found yet
/// as the daemon starts waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_waits_for_its_provider_to_be_found() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    h.daemon.agents.set_discovering(true);
    let mut to_late = switch(&agent, "Late", "sw-late");
    to_late["provider"] = "late".into();
    let switching = ask(&mut h.client, to_late);
    let (answer, ()) = tokio::join!(switching, async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (late, mut sessions) = ControlledProvider::new("late");
        h.daemon.agents.register(Arc::new(late));
        h.daemon.agents.set_discovering(false);
        let mut cli = sessions.next().await;
        let prompt = cli.prompt().await;
        cli.started(&prompt.turn_id);
        std::mem::forget(cli);
        std::mem::forget(sessions);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("late"));
    h.stop().await;
}

/// Codex's M7 review 6: a switch that went is known to have gone after a
/// restart: replayed then, it is accepted, and starts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_that_went_is_not_replayed_after_a_restart() {
    let home = scratch("receipts");
    let mut h = harness_with(home_at(&home)).await;
    let (agent, _old) = h.chat("first").await;
    let switching = ask(&mut h.client, switch(&agent, "To second", "sw-x"));
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        cli.complete(&t);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    h.until_running(&agent, false).await;
    let mut back = switch(&agent, "Back", "sw-y");
    back["provider"] = "controlled".into();
    let switching = ask(&mut h.client, back);
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.first.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        cli.complete(&t);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    let mut h = harness_with(home_at(&home)).await;
    let again = h.request(switch(&agent, "To second", "sw-x")).await;
    assert_eq!(again["accepted"], true, "{again}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.second.try_next().is_none(), "it went again");
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Codex's M7 review 13, Gemini's 5: a retry of a switch still under way
/// waits for it, and is answered by what became of it: here, refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_waits_for_the_switch_under_way() {
    let mut h = harness().await;
    let (agent, old) = h.chat("first").await;
    let opened = h.barriers.arm("switch-opened");
    let address = h.running.local_addr.to_string();
    let mut other = Client::connect(&address).await.expect("connect");
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-1"));
    let id = agent.clone();
    let (first, retried) = tokio::join!(switching, async {
        reached(&opened, "switch-opened").await;
        let retry = tokio::spawn(async move {
            let answer = ask(&mut other, switch(&id, "Go", "sw-1")).await;
            other.close().await;
            answer
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let early = retry.is_finished();
        assert!(!early, "answered while the switch was under way");
        old.ask("q1", json!({"name": "Bash", "kind": "tool"}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        opened.release();
        retry.await.unwrap()
    });
    assert_eq!(first["accepted"], false, "{first}");
    assert_eq!(retried["accepted"], false, "{retried}");
    h.stop().await;
}

/// Codex's M7 review 27: a retry of a queued switch that went is answered
/// as queued, with its message id, whatever behaviour it asks; and a
/// setting sent as `null` is kept so in the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_switch_retried_after_it_went() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    let mut queued = switch_queued(&agent, "Do Z", "sw-q");
    queued["model"] = Value::Null;
    let answer = h.request(queued.clone()).await;
    assert_eq!(answer["deliveryStatus"], "queued", "{answer}");
    let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}});
    let sync = h.request(sync).await;
    let switched = &queued_items(&sync)[0]["value"]["providerSwitch"];
    let kept = json!({"provider": "second", "model": null});
    assert_eq!(*switched, kept, "{sync}");
    old.complete(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.started(&z);
    cli.complete(&z);
    h.until_running(&agent, false).await;
    let again = h.request(queued.clone()).await;
    assert_eq!(again["accepted"], true, "{again}");
    assert_eq!(again["deliveryStatus"], "queued", "{again}");
    assert_eq!(again["messageId"], "sw-q", "{again}");
    let mut direct = queued;
    direct.as_object_mut().unwrap().remove("activeTurnBehavior");
    let again = h.request(direct).await;
    assert_eq!(again["accepted"], true, "{again}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(cli.try_command().is_none(), "it went again");
    h.stop().await;
}

/// Codex's M7 review 11: a person's switch with an image takes its place
/// in line before its image is written, so a message sent after it goes
/// after it, to the new provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_with_an_image_keeps_its_place() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    h.request(person(&agent, "for controlled", "queue")).await;
    let keeping = h.barriers.arm("attachments-keep");
    let mut pictured = switch(&agent, "Switch with a picture", "sw-img");
    pictured["images"] = json!([{"data": "iVBORw0KGgo=", "mimeType": "image/png"}]);
    let address = h.running.local_addr.to_string();
    let mut other = Client::connect(&address).await.expect("connect");
    let switching = ask(&mut h.client, pictured);
    let later = person(&agent, "after the switch", "queue");
    let (answer, other) = tokio::join!(switching, async {
        reached(&keeping, "attachments-keep").await;
        // It waits in line behind the switch while its images are kept.
        let after = tokio::spawn(async move {
            let after = ask(&mut other, later).await;
            (after, other)
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!after.is_finished(), "admitted ahead of the switch");
        keeping.release();
        let (after, other) = after.await.unwrap();
        assert_eq!(after["accepted"], true, "{after}");
        other
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    assert!(old.interrupt().await.is_some());
    old.canceled(&t);
    let queued = old.prompt().await;
    assert!(queued.text.contains("for controlled"), "{}", queued.text);
    assert!(!queued.text.contains("after the switch"), "{}", queued.text);
    old.started(&queued.turn_id);
    old.complete(&queued.turn_id);
    let mut cli = h.second.next().await;
    let moved = cli.prompt().await;
    let text = &moved.text;
    assert!(text.ends_with("Switch with a picture"), "{text}");
    assert_eq!(moved.images.len(), 1);
    cli.started(&moved.turn_id);
    cli.complete(&moved.turn_id);
    let next = cli.prompt().await;
    assert!(next.text.contains("after the switch"), "{}", next.text);
    other.close().await;
    h.stop().await;
}

/// Codex's M7 review 25: an uploaded image among a switch's attachments
/// goes with it, read from the uploads as Paseo reads one; one outside
/// them refuses the switch, in Paseo's words.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_takes_its_uploaded_image() {
    let home = scratch("uploads");
    let mut h = harness_with(home_at(&home)).await;
    let (agent, _old) = h.chat("first").await;
    let upload = home.join("uploads").join("upload_1");
    std::fs::create_dir_all(&upload).unwrap();
    let png = b"\x89PNG\r\n\x1a\nrest of it";
    std::fs::write(upload.join("image.png"), png).unwrap();
    let attachment = |path: &Path| {
        json!({"type": "uploaded_file", "role": "image", "id": "upload_1",
               "fileName": "image.png", "mimeType": "image/jpeg", "size": png.len(),
               "path": path.to_string_lossy()})
    };
    let outside = home.join("image.png");
    std::fs::write(&outside, png).unwrap();
    let mut refused = switch(&agent, "Look", "sw-out");
    refused["attachments"] = json!([attachment(&outside)]);
    let answer = h.request(refused).await;
    assert_eq!(answer["accepted"], false, "{answer}");
    let outside = "Uploaded image path is outside the uploads directory.";
    assert_eq!(answer["error"], outside, "{answer}");

    let mut looked = switch(&agent, "Look", "sw-up");
    looked["attachments"] = json!([attachment(&upload.join("image.png"))]);
    let switching = ask(&mut h.client, looked);
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let prompt = cli.prompt().await;
        assert_eq!(prompt.images.len(), 1);
        assert_eq!(prompt.images[0].mime_type, "image/png", "as its bytes say");
        cli.started(&prompt.turn_id);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Codex's M7b review 6, Gemini's 4 and 6: a direct switch whose new CLI
/// exits before its first turn begins is not accepted, and its receipt is
/// not complete: a retry is not answered as done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_turn_whose_cli_exits_before_it_begins_is_not_accepted() {
    let mut h = harness().await;
    let (agent, _old) = h.chat("first").await;
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-x"));
    let (answer, ()) = tokio::join!(switching, async {
        let mut cli = h.second.next().await;
        let _prompt = cli.prompt().await;
        cli.exit(Some("crashed"));
    });
    assert_eq!(answer["accepted"], false, "{answer}");
    assert_eq!(answer["agent"]["provider"], "second", "{answer}");
    let again = h.request(switch(&agent, "Go", "sw-x")).await;
    assert_eq!(again["accepted"], false, "{again}");
    assert_eq!(again["error"], "agent_request_outcome_unknown", "{again}");
    h.stop().await;
}

/// Gemini's M7b review 6: a queued switch the provider refused waits held,
/// with no receipt saying it went: a retry finds it queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_queued_switch_is_not_answered_as_done() {
    let mut h = harness().await;
    let (agent, mut old) = h.chat("first").await;
    h.request(person(&agent, "long turn", "interrupt")).await;
    let t = old.prompt().await.turn_id;
    old.started(&t);
    let queued = h.request(switch_queued(&agent, "Do Z", "sw-q")).await;
    assert_eq!(queued["deliveryStatus"], "queued", "{queued}");
    old.complete(&t);
    let mut cli = h.second.next().await;
    let z = cli.prompt().await.turn_id;
    cli.fail(&z, "rate limited");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let sync = json!({"type": "agent.queue.sync.request", "args": {"agentId": agent}});
        if queued_items(&h.request(sync).await).len() == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "not kept");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let again = h.request(switch(&agent, "Do Z", "sw-q")).await;
    assert_eq!(again["deliveryStatus"], "queued", "{again}");
    h.stop().await;
}

/// Codex's M7b review 8, Gemini's 8: a chat that switched before, its
/// timeline not loaded since a restart, keeps where its timeline ended
/// with a switch under way: cut short before its row, it stays where it
/// was, never taken for an earlier switch's row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_earlier_switch_row_is_not_taken_for_this_one() {
    let home = scratch("earlier");
    let mut h = harness_with(home_at(&home)).await;
    let (agent, _old) = h.chat("first").await;
    for (to, id) in [("second", "sw-1"), ("controlled", "sw-2")] {
        let mut request = switch(&agent, "Go", id);
        request["provider"] = to.into();
        let switching = ask(&mut h.client, request);
        let sessions = match to {
            "second" => &mut h.second,
            _ => &mut h.first,
        };
        let (answer, ()) = tokio::join!(switching, async {
            let mut cli = sessions.next().await;
            let t = cli.prompt().await.turn_id;
            cli.started(&t);
            cli.complete(&t);
            std::mem::forget(cli);
        });
        assert_eq!(answer["accepted"], true, "{answer}");
        h.until_running(&agent, false).await;
    }
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    let crashed = scratch("earlier-crashed");
    let mut h = harness_with(home_at(&home)).await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Again", "sw-3"));
    let (_, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        let persist = h.daemon.read(|store| store.persist().cloned()).unwrap();
        let flushed = tokio::task::spawn_blocking(move || persist.flush()).await;
        flushed.unwrap().unwrap();
        copy_dir(&home, &crashed);
        preparing.release();
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        std::mem::forget(cli);
    });
    let daemon = h.daemon.clone();
    h.stop().await;
    daemon.close().unwrap();
    drop(daemon);

    let h = harness_with(home_at(&crashed)).await;
    assert_eq!(h.provider_of(&agent).as_deref(), Some("controlled"));
    h.stop().await;
    for dir in [&home, &crashed] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Codex's M7b review 4: a session let go of earlier (a close) whose CLI
/// has not exited says nothing into the chat once it moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_let_go_of_earlier_says_nothing_after_the_switch() {
    let mut h = harness().await;
    let (agent, old) = h.chat("first").await;
    let closed = burrow_daemon::agents::close(&h.daemon, &agent).await;
    closed.unwrap();
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-c"));
    let (answer, cli) = tokio::join!(switching, async {
        // The switch waits a while for the old CLI to exit, as an opening
        // does; this one never does.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut cli = loop {
            if let Some(cli) = h.second.try_next() {
                break cli;
            }
            assert!(tokio::time::Instant::now() < deadline, "no new session");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        cli
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    old.session_started("old-thread");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let persistence = (h.daemon).read(|store| store.agent(&agent)?.persistence.clone());
    let named = persistence.is_some_and(|p| p["sessionId"] == "old-thread");
    assert!(!named, "the old session named itself the chat's");
    drop(cli);
    h.stop().await;
}

/// Codex's M7b review 20: a row the old session held to run together when
/// the switch let go of it is in the chat's history, before the switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rows_held_when_the_switch_cuts_off_are_kept() {
    let mut h = harness().await;
    let (agent, old) = h.chat("first").await;
    let preparing = h.barriers.arm("switch-preparing");
    let switching = ask(&mut h.client, switch(&agent, "Go", "sw-h"));
    let (answer, ()) = tokio::join!(switching, async {
        reached(&preparing, "switch-preparing").await;
        for text in ["first chunk", "second chunk"] {
            let item = json!({"type": "assistant_message", "text": text, "messageId": text});
            old.emit(burrow_provider::ProviderEvent::Item { turn: None, item });
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        preparing.release();
        let mut cli = h.second.next().await;
        let t = cli.prompt().await.turn_id;
        cli.started(&t);
        std::mem::forget(cli);
    });
    assert_eq!(answer["accepted"], true, "{answer}");
    let (items, start) = h.timeline(&agent).await;
    let at = |text: &str| (items.iter()).position(|item| item["text"] == text);
    let marker = (items.iter()).position(|item| item["type"] == "provider_switch");
    let (held, marker) = (at("second chunk"), marker);
    assert!(held.is_some() && held < marker, "{items:#?}");
    assert!(start > 0);
    h.stop().await;
}

fn scratch(what: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("burrow-switch-{what}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn home_at(home: &Path) -> Config {
    let mut config = Config::ephemeral();
    config.home = Some(home.to_path_buf());
    config
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Appends a row to the agent's timeline file in `home`, as the store
/// writes one.
fn append_row(home: &Path, agent: &str, provider: &str, item: Value) {
    use std::io::Write;
    let path = home.join("timelines").join(format!("{agent}.jsonl"));
    let text = std::fs::read_to_string(&path).unwrap();
    let last = (text.lines().rev())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|row| row["seq"].as_u64())
        .unwrap_or(0);
    let row = json!({"seq": last + 1, "provider": provider, "item": item,
                     "timestamp": "2026-12-04T00:00:00.000Z"});
    let file = std::fs::OpenOptions::new().append(true).open(&path);
    writeln!(file.unwrap(), "{row}").unwrap();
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

/// Waits until a finish notice to `caller` mentions `text`; all of them.
async fn told(h: &mut Harness, caller: &str, text: &str) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (items, _) = h.timeline(caller).await;
        let notices: Vec<Value> = (items.into_iter())
            .filter(|item| {
                let name = item["name"].as_str().unwrap_or_default();
                name.starts_with("agent_") && name != "agent_message"
            })
            .collect();
        if notices.iter().any(|n| n.to_string().contains(text)) {
            return notices;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no notice mentions {text:?}: {notices:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
