//! A session against a scripted `agy acp`: no process, no model. The frames
//! are agy 1.5.32's, cut to what the session reads.

use std::time::Duration;

use burrow_provider::{Command, McpServer, ProviderEvent, SteerAnswer};
use burrow_provider_acp::process::{Output, Transport};
use burrow_provider_acp::session::{Launcher, Session, Settings};
use burrow_provider_antigravity::dialect::{Antigravity, persistence_id};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const CONVERSATION: &str = "dde70622-bb07-4618-a79a-c34a5aea42f8";

struct Once(Option<Transport>);

impl Launcher for Once {
    fn launch(&mut self) -> std::io::Result<Transport> {
        Ok(self.0.take().expect("launched once"))
    }
}

/// The CLI's end and the daemon's end of one session.
struct Rig {
    written: mpsc::UnboundedReceiver<Value>,
    agent: mpsc::UnboundedSender<Output>,
    commands: mpsc::UnboundedSender<Command>,
    events: mpsc::UnboundedReceiver<ProviderEvent>,
}

impl Rig {
    /// A session up to the answer to `initialize`.
    async fn start(settings: Settings) -> Rig {
        let (input, written) = mpsc::unbounded_channel();
        let (agent, output) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let settings = Settings {
            provider: "antigravity".into(),
            cwd: "/w".into(),
            ..settings
        };
        let launcher = Once(Some(Transport { input, output }));
        let session =
            Session::new(launcher, settings, events_tx).with_dialect(Antigravity::default());
        tokio::spawn(session.run(command_rx));
        let mut rig = Rig {
            written,
            agent,
            commands,
            events,
        };
        let (id, params) = rig.asked("initialize").await;
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        rig.answer(
            id,
            json!({"protocolVersion": 1, "agentCapabilities": {
                "loadSession": true, "mcpCapabilities": {"http": true},
                "sessionCapabilities": {"resume": {}, "close": {}}}}),
        );
        rig
    }

    /// A new session that is ready, its opening events read.
    async fn ready() -> Rig {
        let mut rig = Rig::start(Settings::default()).await;
        let (id, _) = rig.asked("session/new").await;
        rig.answer(id, opened());
        assert!(matches!(
            rig.event().await,
            ProviderEvent::SessionStarted { .. }
        ));
        rig
    }

    async fn next_written(&mut self) -> Value {
        (timeout(WAIT, self.written.recv()).await.expect("written")).expect("open")
    }

    /// The session's next frame, a request or notification for `method`:
    /// its id and parameters.
    async fn asked(&mut self, method: &str) -> (Value, Value) {
        let frame = self.next_written().await;
        assert_eq!(frame["method"], method, "{frame}");
        (frame["id"].clone(), frame["params"].clone())
    }

    fn out(&self, frame: Value) {
        self.agent.send(Output::Message(frame)).unwrap();
    }

    fn answer(&self, id: Value, result: Value) {
        self.out(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn refuse(&self, id: Value, message: &str) {
        self.out(
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}}),
        );
    }

    fn ended(&self, id: Value, reason: &str, tokens: u64) {
        self.answer(
            id,
            json!({"stopReason": reason, "usage": {"inputTokens": tokens, "outputTokens": 1,
                   "cachedReadTokens": 0, "thoughtTokens": 1}}),
        );
    }

    fn update(&self, update: Value) {
        self.out(json!({"jsonrpc": "2.0", "method": "session/update",
                        "params": {"sessionId": CONVERSATION, "update": update}}));
    }

    fn says(&self, step: &str, text: &str) {
        self.update(
            json!({"sessionUpdate": "agent_message_chunk", "messageId": step,
                           "content": {"type": "text", "text": text}}),
        );
    }

    /// Sends turn `t1`'s prompt, and has agy begin a command for it.
    async fn turn(&mut self) -> Value {
        self.commands
            .send(Command::Prompt {
                turn_id: "t1".into(),
                message_id: "m1".into(),
                text: "Run it.".into(),
                images: Vec::new(),
            })
            .unwrap();
        let (id, _) = self.asked("session/prompt").await;
        self.update(json!({"sessionUpdate": "tool_call", "toolCallId": "call_1",
                           "name": "run_command", "kind": "execute", "title": "sleep 9",
                           "status": "in_progress", "rawInput": {"CommandLine": "sleep 9"}}));
        id
    }

    fn steer(&self, message_id: &str, expected: &str) {
        self.commands
            .send(Command::Steer {
                expected: Some(expected.into()),
                message_id: message_id.into(),
                text: "Also this.".into(),
                images: Vec::new(),
            })
            .unwrap();
    }

    fn interrupt(&self) {
        let expected = Some("t1".into());
        self.commands.send(Command::Interrupt { expected }).unwrap();
    }

    async fn event(&mut self) -> ProviderEvent {
        (timeout(WAIT, self.events.recv()).await.expect("an event")).expect("open")
    }

    /// The next answer to a steer, or end of a turn or the session.
    async fn outcome(&mut self) -> ProviderEvent {
        loop {
            let event = self.event().await;
            if matches!(
                event,
                ProviderEvent::Steered { .. }
                    | ProviderEvent::TurnCompleted { .. }
                    | ProviderEvent::TurnFailed { .. }
                    | ProviderEvent::TurnCanceled { .. }
                    | ProviderEvent::Exited { .. }
            ) {
                return event;
            }
        }
    }
}

fn opened() -> Value {
    json!({
        "sessionId": CONVERSATION,
        "models": {"currentModelId": "gemini-4-neon-high", "availableModels": [
            {"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"},
            {"modelId": "gemini-4-neon-low", "name": "Gemini 4 Neon (Low)"}]},
        "modes": {"currentModeId": "default", "availableModes": [
            {"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]},
        "configOptions": options("high"),
    })
}

fn options(effort: &str) -> Value {
    json!([
        {"id": "model", "category": "model", "type": "select", "currentValue": "gemini-4-neon",
         "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]},
        {"id": "thought_level", "category": "thought_level", "type": "select",
         "currentValue": effort, "options": [{"value": "low", "name": "Low"},
                                             {"value": "high", "name": "High"}]},
        {"id": "mode", "category": "mode", "type": "select", "currentValue": "default",
         "options": [{"value": "default", "name": "Default"}]},
    ])
}

fn steered(message_id: &str, answer: SteerAnswer) -> ProviderEvent {
    ProviderEvent::Steered {
        message_id: message_id.into(),
        answer,
    }
}

fn completed(tokens: u64, prompts: u64) -> ProviderEvent {
    ProviderEvent::TurnCompleted {
        turn: Some("t1".into()),
        usage: Some(
            json!({"inputTokens": tokens, "outputTokens": prompts, "cachedInputTokens": 0}),
        ),
    }
}

/// agy answers a prompt as done the moment another joins its turn, with the
/// turn's command still running.
#[tokio::test]
async fn a_steer_joins_the_turn_which_ends_with_the_last_answer() {
    let mut rig = Rig::ready().await;
    let first = rig.turn().await;
    rig.steer("m2", "t1");
    rig.steer("m3", "t1");
    let (second, params) = rig.asked("session/prompt").await;
    assert_eq!(params["prompt"][0]["text"], "Also this.");
    let (third, _) = rig.asked("session/prompt").await;
    rig.ended(first, "end_turn", 100);
    assert_eq!(rig.outcome().await, steered("m2", SteerAnswer::Joined));
    rig.ended(second, "end_turn", 20);
    assert_eq!(rig.outcome().await, steered("m3", SteerAnswer::Joined));
    rig.says("step-5", "DONE");
    rig.ended(third, "end_turn", 3);
    assert_eq!(rig.outcome().await, completed(123, 3));
}

#[tokio::test]
async fn a_steer_for_a_turn_that_is_over_or_stopping_goes_nowhere() {
    let mut rig = Rig::ready().await;
    rig.steer("m0", "t0");
    let changed = |id| steered(id, SteerAnswer::TurnChanged);
    assert_eq!(rig.outcome().await, changed("m0"));
    let first = rig.turn().await;
    rig.steer("m2", "t0");
    assert_eq!(rig.outcome().await, changed("m2"));
    rig.interrupt();
    rig.asked("session/cancel").await;
    // agy would begin a turn of its own with it once it has stopped.
    rig.steer("m3", "t1");
    assert_eq!(rig.outcome().await, changed("m3"));
    rig.ended(first, "cancelled", 1);
    assert!(matches!(
        rig.outcome().await,
        ProviderEvent::TurnCanceled { .. }
    ));
}

#[tokio::test]
async fn stopping_a_turn_gives_back_a_steer_it_had_not_taken() {
    let mut rig = Rig::ready().await;
    let first = rig.turn().await;
    rig.steer("m2", "t1");
    let (second, _) = rig.asked("session/prompt").await;
    rig.interrupt();
    rig.asked("session/cancel").await;
    rig.ended(first, "cancelled", 1);
    rig.ended(second, "cancelled", 1);
    assert_eq!(rig.outcome().await, steered("m2", SteerAnswer::TurnChanged));
    assert!(matches!(
        rig.outcome().await,
        ProviderEvent::TurnCanceled { .. }
    ));
}

#[tokio::test]
async fn an_error_for_one_prompt_leaves_the_turn_to_the_other() {
    let mut rig = Rig::ready().await;
    let first = rig.turn().await;
    rig.steer("m2", "t1");
    let (second, _) = rig.asked("session/prompt").await;
    rig.refuse(second, "busy");
    let refused = SteerAnswer::Refused("busy".into());
    assert_eq!(rig.outcome().await, steered("m2", refused));
    rig.ended(first, "end_turn", 7);
    assert_eq!(rig.outcome().await, completed(7, 1));

    let first = rig.turn().await;
    rig.steer("m3", "t1");
    let (second, _) = rig.asked("session/prompt").await;
    rig.refuse(first, "lost the model");
    rig.says("step-9", "Carrying on.");
    assert_eq!(rig.outcome().await, steered("m3", SteerAnswer::Joined));
    rig.ended(second, "end_turn", 7);
    assert_eq!(rig.outcome().await, completed(7, 1));

    let first = rig.turn().await;
    rig.steer("m4", "t1");
    let (second, _) = rig.asked("session/prompt").await;
    rig.refuse(first, "lost the model");
    rig.refuse(second, "busy");
    let refused = SteerAnswer::Refused("busy".into());
    assert_eq!(rig.outcome().await, steered("m4", refused));
    let ProviderEvent::TurnFailed { error, .. } = rig.outcome().await else {
        panic!("the turn failed");
    };
    assert_eq!(error, "lost the model");
}

/// Whichever answer comes last, the turn ends as its latest prompt did.
#[tokio::test]
async fn answers_out_of_order_do_not_change_how_the_turn_ends() {
    let mut rig = Rig::ready().await;
    let first = rig.turn().await;
    rig.steer("m2", "t1");
    let (second, _) = rig.asked("session/prompt").await;
    rig.interrupt();
    rig.asked("session/cancel").await;
    rig.ended(second, "cancelled", 1);
    rig.ended(first, "end_turn", 1);
    assert_eq!(rig.outcome().await, steered("m2", SteerAnswer::TurnChanged));
    assert!(matches!(
        rig.outcome().await,
        ProviderEvent::TurnCanceled { .. }
    ));
}

/// A turn, and steers for it and another, sent before agy has opened the
/// session: the request to answer to open it.
async fn steered_early(rig: &mut Rig) -> Value {
    let (id, _) = rig.asked("session/new").await;
    let prompt = Command::Prompt {
        turn_id: "t1".into(),
        message_id: "m1".into(),
        text: "Run it.".into(),
        images: Vec::new(),
    };
    rig.commands.send(prompt).unwrap();
    rig.steer("m2", "t1");
    // Both are with the session by the time it answers.
    tokio::time::sleep(Duration::from_millis(50)).await;
    id
}

#[tokio::test]
async fn a_steer_before_the_session_is_up_follows_its_turns_prompt() {
    let mut rig = Rig::start(Settings::default()).await;
    let id = steered_early(&mut rig).await;
    rig.answer(id, opened());
    let (first, _) = rig.asked("session/prompt").await;
    let (second, _) = rig.asked("session/prompt").await;
    rig.ended(first, "end_turn", 5);
    assert_eq!(rig.outcome().await, steered("m2", SteerAnswer::Joined));
    rig.ended(second, "end_turn", 5);
    assert_eq!(rig.outcome().await, completed(10, 2));
}

/// By then the daemon has given up on it, and sends it again later.
#[tokio::test(start_paused = true)]
async fn a_steer_that_waited_too_long_for_the_session_is_not_sent() {
    let mut rig = Rig::start(Settings::default()).await;
    let id = steered_early(&mut rig).await;
    tokio::time::advance(Duration::from_secs(11)).await;
    rig.answer(id, opened());
    let (first, _) = rig.asked("session/prompt").await;
    let ProviderEvent::Steered { answer, .. } = rig.outcome().await else {
        panic!("answered");
    };
    assert!(matches!(answer, SteerAnswer::Refused(_)));
    rig.ended(first, "end_turn", 5);
    assert_eq!(rig.outcome().await, completed(5, 1));
}

/// Nor is it lost: not said to be in the turn, it is the daemon's to send.
#[tokio::test]
async fn stopping_before_the_session_is_up_gives_back_a_steer() {
    let mut rig = Rig::start(Settings::default()).await;
    let id = steered_early(&mut rig).await;
    rig.interrupt();
    assert!(matches!(
        rig.outcome().await,
        ProviderEvent::TurnCanceled { .. }
    ));
    rig.answer(id, opened());
    assert_eq!(rig.outcome().await, steered("m2", SteerAnswer::TurnChanged));
}

#[tokio::test]
async fn a_turn_without_usage_does_not_repeat_the_last_ones() {
    let mut rig = Rig::ready().await;
    let id = rig.turn().await;
    rig.ended(id, "end_turn", 1000);
    assert_eq!(rig.outcome().await, completed(1000, 1));
    let id = rig.turn().await;
    rig.answer(id, json!({"stopReason": "end_turn"}));
    let turn = Some("t1".to_string());
    let expected = ProviderEvent::TurnCompleted { turn, usage: None };
    assert_eq!(rig.outcome().await, expected);
}

#[tokio::test]
async fn an_internal_failure_fails_the_turn() {
    let mut rig = Rig::ready().await;
    let first = rig.turn().await;
    rig.says("step-3", "\n⚠ agent executor error: ");
    rig.says("step-3", "model stream ended\n");
    rig.ended(first, "end_turn", 1);
    let ProviderEvent::TurnFailed { error, .. } = rig.outcome().await else {
        panic!("the turn failed");
    };
    assert_eq!(error, "agent executor error: model stream ended");
}

#[tokio::test]
async fn the_model_names_its_effort_and_full_access_is_the_only_mode() {
    let server = McpServer {
        name: "paseo".into(),
        url: "http://127.0.0.1:1/mcp".into(),
        headers: Vec::new(),
        stdio: None,
    };
    let mut rig = Rig::start(Settings {
        model: Some("gemini-4-neon-low".into()),
        mcp_servers: vec![server],
        ..Settings::default()
    })
    .await;
    let (id, params) = rig.asked("session/new").await;
    assert_eq!(params["mcpServers"][0]["name"], "paseo");
    assert_eq!(
        params["_meta"]["antigravity"]["eagerMcpServers"],
        json!(["paseo"])
    );
    rig.answer(id, opened());
    assert_eq!(
        rig.event().await,
        ProviderEvent::SessionStarted {
            session_id: persistence_id(CONVERSATION),
            model: Some("gemini-4-neon-high".into()),
        }
    );
    let mode_id = "full-access".to_string();
    assert_eq!(rig.event().await, ProviderEvent::ModeChanged { mode_id });
    let (id, params) = rig.asked("session/set_model").await;
    assert_eq!(params["modelId"], "gemini-4-neon-low");
    rig.answer(id, json!({}));
    rig.update(json!({"sessionUpdate": "config_option_update", "configOptions": options("low")}));
    rig.update(json!({"sessionUpdate": "session_info_update", "title": "Named"}));
    let last = loop {
        match rig.event().await {
            ProviderEvent::RuntimeInfo { info } if info["extra"]["title"] == "Named" => break info,
            ProviderEvent::RuntimeInfo { .. } => {}
            other => panic!("nothing else changed: {other:?}"),
        }
    };
    assert_eq!(
        last,
        json!({"provider": "antigravity", "sessionId": persistence_id(CONVERSATION),
               "model": "gemini-4-neon-low", "thinkingOptionId": null, "modeId": "full-access",
               "extra": {"title": "Named", "updatedAt": null}})
    );
}

#[tokio::test]
async fn a_conversation_is_resumed_or_the_session_fails() {
    let resumed = || Settings {
        resume: Some(CONVERSATION.into()),
        ..Settings::default()
    };
    let mut rig = Rig::start(resumed()).await;
    let (id, params) = rig.asked("session/resume").await;
    assert_eq!(params["sessionId"], CONVERSATION);
    assert_eq!(params["cwd"], "/w");
    let mut state = opened();
    state.as_object_mut().unwrap().remove("sessionId");
    rig.answer(id, state);
    let ProviderEvent::SessionStarted { session_id, .. } = rig.event().await else {
        panic!("resumed");
    };
    assert_eq!(session_id, persistence_id(CONVERSATION));

    let mut rig = Rig::start(resumed()).await;
    let (id, _) = rig.asked("session/resume").await;
    rig.refuse(id, "Failed to read session; retry, or load it");
    let (id, params) = rig.asked("session/load").await;
    assert_eq!(params["sessionId"], CONVERSATION);
    rig.refuse(id, "trajectory not found");
    let ProviderEvent::Exited { error } = rig.outcome().await else {
        panic!("over");
    };
    assert!(error.unwrap().ends_with("trajectory not found"));
}
