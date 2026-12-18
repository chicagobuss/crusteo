//! One Claude Code session: the CLI in stream-json control mode, as the
//! Agent SDK drives it, translated to provider events.
//!
//! The protocol (verified against Agent SDK 0.3.246, which Paseo pins):
//! - stdin takes `{"type":"user",...}` messages and our `control_request`s
//!   (`initialize`, `interrupt`, `set_permission_mode`, `set_model`);
//! - stdout gives `system`, `stream_event` (partial deltas), `assistant`,
//!   `user` (tool results) and `result` messages, `control_response`s to our
//!   requests, and the CLI's own `control_request`s, of which `can_use_tool`
//!   is a permission prompt answered with a `control_response`.
//!
//! The mapping to timeline items follows Paseo's Claude provider: text and
//! reasoning stream as deltas keyed by the API message id, a tool call opens
//! as `unknown` on its block start and gains a typed detail from the full
//! assistant frame, and finishes on its `tool_result`.

use std::collections::{HashMap, HashSet, VecDeque};

use burrow_provider::{Command, Image, Origin, ProviderEvent, SteerAnswer};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::process::{Output, Submitted, WriteOutcome};
use crate::tools;

/// The two ends of a CLI process (or a test double).
pub struct Transport {
    pub input: mpsc::UnboundedSender<Submitted>,
    pub output: mpsc::UnboundedReceiver<Output>,
}

/// Starts (or restarts) the CLI. `resume` is the session to continue.
pub trait Launcher: Send + 'static {
    fn launch(&mut self, resume: Option<&str>, settings: &Settings) -> std::io::Result<Transport>;

    /// Whether the last launch gave the CLI the token file's token.
    fn used_token(&self) -> bool {
        false
    }
}

/// What a turn that failed for want of a sign-in is explained with.
#[derive(Debug, Clone, Default)]
pub struct SignIn {
    /// The host's name, to say where to sign in.
    pub host: Option<String>,
    /// The token file agents are given (see
    /// [`crate::ClaudeProvider::with_token_file`]), there or not.
    pub token_file: Option<std::path::PathBuf>,
}

/// What Claude Code says when it has no sign-in, or one the API refused.
/// Its result names no code for it, and the assistant frame's `error` is
/// only sent by newer CLIs.
fn says_signed_out(text: &str) -> bool {
    const SAID: [&str; 7] = [
        // "Failed to authenticate. API Error: 401 Invalid bearer token"
        "API Error: 401",
        "authentication_error",
        "OAuth token has expired",
        "OAuth access token has expired",
        "Please run /login",
        "Invalid API key",
        "Not logged in",
    ];
    SAID.iter().any(|said| text.contains(said))
}

/// The plain words for a turn that failed for want of a sign-in: where to
/// sign in, or that the token file's token was refused.
pub fn signed_out_message(sign_in: &SignIn, used_token: bool, on_mac: bool) -> String {
    let host = sign_in.host.as_deref().unwrap_or("this host");
    if used_token && let Some(file) = &sign_in.token_file {
        return format!(
            "Claude Code's sign-in was refused: the token Burrow gives it, from {}, has \
             expired or been revoked. Make a new one with `claude setup-token` and save it \
             there, or remove the file to use {host}'s own sign-in.",
            file.display()
        );
    }
    let mut message = format!(
        "Claude Code is not signed in on {host}, or its sign-in has expired. Run \
         `claude auth login` on {host}, then send this again."
    );
    if on_mac {
        message.push_str(
            " Over ssh, run `security unlock-keychain` first, or the login made there \
             is hidden behind the old one in the keychain.",
        );
    }
    if let Some(file) = &sign_in.token_file {
        message.push_str(&format!(
            " To stay signed in without that, save a token from `claude setup-token` in {}.",
            file.display()
        ));
    }
    message
}

/// What a launch depends on that can change during a session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub model: Option<String>,
    pub mode: Option<String>,
    pub thinking: Option<String>,
    pub append_system_prompt: Option<String>,
    pub mcp_servers: Vec<burrow_provider::McpServer>,
}

enum Turn {
    /// A prompt's turn, by the daemon's id for it.
    Foreground(String),
    /// A run the CLI started by itself, by the name it is given here
    /// (`self-N`): the CLI has none for it.
    Autonomous(String),
}

impl Turn {
    /// What the daemon knows the turn by: on every event of the turn, and
    /// on an interrupt meant for it.
    fn token(&self) -> &str {
        match self {
            Turn::Foreground(token) | Turn::Autonomous(token) => token,
        }
    }
}

struct Tool {
    name: String,
    input: Value,
}

struct Permission {
    tool_name: String,
    input: Value,
    tool_use_id: Option<String>,
}

#[derive(Default)]
struct Usage {
    context_used: Option<u64>,
}

pub struct Session<L: Launcher> {
    launcher: L,
    settings: Settings,
    transport: Option<Transport>,
    events: mpsc::UnboundedSender<ProviderEvent>,
    session_id: Option<String>,
    turn: Option<Turn>,
    /// Runs the CLI started by itself so far, for naming the next.
    own_runs: u64,
    restart_needed: bool,
    /// Messages to send once `initialize` is answered.
    held: Vec<Value>,
    /// The foreground turn whose prompt is among them: it starts once they
    /// are sent.
    started_on_init: Option<String>,
    initialized: bool,
    next_request: u64,
    /// Our control requests waiting for an answer: id to what they were.
    controls: HashMap<String, Value>,
    current_message: Option<String>,
    /// API message ids whose text (or thinking) already streamed as deltas.
    streamed: HashMap<String, (bool, bool)>,
    /// Content block index to tool_use id, for the current message.
    blocks: HashMap<u64, String>,
    tools: HashMap<String, Tool>,
    permissions: HashMap<String, Permission>,
    usage: Usage,
    mode: Option<String>,
    /// An interrupted turn whose aborted `result` the CLI has yet to send.
    /// A prompt sent right after the interrupt is a new turn by then, and
    /// that stale result must not end it.
    aborting: bool,
    /// The foreground turn's prompt, as the CLI's `command_lifecycle`
    /// frames tell of it.
    prompt: Option<Prompt>,
    /// The turn's steers, as the same frames tell of them.
    steers: Vec<Prompt>,
    sign_in: SignIn,
    /// The turn's reply was the CLI's own word that it is not signed in
    /// (an assistant frame with `error: authentication_failed`), already
    /// shown as the reply.
    signed_out: bool,
    /// How many background tasks the CLI last said it runs.
    background: u64,
    /// Tasks whose notification the CLI has yet to send: each starts a
    /// turn of its own, and may come after the task left the list
    /// (Paseo's `awaitingNotifications`, `runtime-safety.ts`).
    unnotified: HashSet<String>,
    /// Whether the daemon was last told a task will wake the CLI.
    wakes: bool,
}

/// Where a message is in the CLI's queue. A turn's prompt the CLI has
/// queued but not started waits behind another query, such as the one a
/// background task's notification starts: that query's `result` is not
/// this turn's. A steer waits for the tool calls that are running.
struct Prompt {
    uuid: String,
    queued: bool,
    started: bool,
}

impl Prompt {
    /// Queued, and not read yet. Only a CLI that reports its queue says
    /// so; with an older one no result is held back.
    fn waiting(&self) -> bool {
        self.queued && !self.started
    }
}

impl<L: Launcher> Session<L> {
    pub fn new(
        launcher: L,
        settings: Settings,
        resume: Option<String>,
        events: mpsc::UnboundedSender<ProviderEvent>,
    ) -> Self {
        Self {
            launcher,
            mode: settings.mode.clone(),
            settings,
            transport: None,
            events,
            session_id: resume,
            turn: None,
            own_runs: 0,
            restart_needed: false,
            held: Vec::new(),
            started_on_init: None,
            initialized: false,
            next_request: 0,
            controls: HashMap::new(),
            current_message: None,
            streamed: HashMap::new(),
            blocks: HashMap::new(),
            tools: HashMap::new(),
            permissions: HashMap::new(),
            usage: Usage::default(),
            aborting: false,
            prompt: None,
            steers: Vec::new(),
            sign_in: SignIn::default(),
            signed_out: false,
            background: 0,
            unnotified: HashSet::new(),
            wakes: false,
        }
    }

    /// Where a failed sign-in says to sign in.
    pub fn signing_in(mut self, sign_in: SignIn) -> Self {
        self.sign_in = sign_in;
        self
    }

    fn emit(&self, event: ProviderEvent) {
        let _ = self.events.send(event);
    }

    fn item(&self, item: Value) {
        self.emit(ProviderEvent::Item {
            turn: self.turn_id(),
            item,
        });
    }

    /// The CLI has the prompt of the foreground turn `turn`: it started,
    /// if it is still the running turn.
    fn prompt_taken(&self, turn: &str) {
        if self.turn_id().as_deref() == Some(turn) {
            self.emit(ProviderEvent::TurnStarted {
                turn: Some(turn.to_string()),
                origin: Origin::Prompt,
            });
        }
    }

    /// The running turn's token, a self-started run's included.
    fn turn_id(&self) -> Option<String> {
        self.turn.as_ref().map(|turn| turn.token().to_string())
    }

    /// Queues `message`. A user message sent before initialize has completed
    /// is held and not yet a write. Otherwise the transport reports whether
    /// the frame reached stdin.
    async fn write(&mut self, message: Value) -> Option<WriteOutcome> {
        if !self.initialized && message["type"] == "user" {
            self.held.push(message);
            return None;
        }
        let Some(transport) = &self.transport else {
            return Some(WriteOutcome::Lost);
        };
        let (done, result) = oneshot::channel();
        if transport
            .input
            .send(Submitted {
                frame: message,
                done,
            })
            .is_err()
        {
            return Some(WriteOutcome::Lost);
        }
        Some(result.await.unwrap_or(WriteOutcome::Lost))
    }

    /// Queues `frame` without waiting for the write. The transport still
    /// writes it and reports the result, which nobody is waiting on.
    fn send_frame(&self, frame: Value) {
        let Some(transport) = &self.transport else {
            return;
        };
        let (done, _result) = oneshot::channel();
        let _ = transport.input.send(Submitted { frame, done });
    }

    fn control(&mut self, request: Value) {
        self.next_request += 1;
        let id = format!("burrow-{}", self.next_request);
        self.controls.insert(id.clone(), request.clone());
        self.send_frame(json!({
            "type": "control_request", "request_id": id, "request": request,
        }));
    }

    fn start_process(&mut self) -> std::io::Result<()> {
        let transport = self
            .launcher
            .launch(self.session_id.as_deref(), &self.settings)?;
        self.transport = Some(transport);
        self.initialized = false;
        self.started_on_init = None;
        self.restart_needed = false;
        self.aborting = false;
        self.prompt = None;
        self.steers.clear();
        self.lose_background();
        let mut initialize = json!({"subtype": "initialize"});
        if let Some(prompt) = &self.settings.append_system_prompt {
            initialize["appendSystemPrompt"] = prompt.clone().into();
        }
        self.control(initialize);
        Ok(())
    }

    /// Runs until shut down or the CLI can no longer be started.
    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        if let Err(err) = self.start_process() {
            self.emit(ProviderEvent::Exited {
                error: Some(format!("could not start claude: {err}")),
            });
            return;
        }
        let mut waiting = VecDeque::new();
        loop {
            let next = async {
                match waiting.pop_front() {
                    Some(command) => Some(command),
                    None => commands.recv().await,
                }
            };
            let output = async {
                match self.transport.as_mut() {
                    Some(transport) => transport.output.recv().await,
                    None => std::future::pending().await,
                }
            };
            // Biased toward the CLI: what it already said (a permission
            // request, a result) is handled before a command that may answer it.
            tokio::select! {
                biased;
                output = output => match output {
                    Some(Output::Message(message)) => self.on_message(message),
                    Some(Output::Garbage(_)) => {}
                    Some(Output::Exited { stderr, .. }) => {
                        self.transport = None;
                        self.on_exit(stderr);
                    }
                    None => {
                        self.transport = None;
                        self.on_exit(String::new());
                    }
                },
                command = next => match command {
                    None | Some(Command::Shutdown) => break,
                    Some(command) => {
                        // A CLI that stopped reading keeps the write of a
                        // prompt for good, and must still be shut down.
                        let handled = self.on_command(command);
                        tokio::pin!(handled);
                        let shut = loop {
                            tokio::select! {
                                biased;
                                () = &mut handled => break false,
                                command = commands.recv() => match command {
                                    None | Some(Command::Shutdown) => break true,
                                    Some(command) => waiting.push_back(command),
                                },
                            }
                        };
                        if shut {
                            break;
                        }
                    }
                },
            }
        }
        self.transport = None;
        self.emit(ProviderEvent::Exited { error: None });
    }

    fn on_exit(&mut self, stderr: String) {
        let detail = stderr.trim().lines().last().unwrap_or_default().to_string();
        if self.turn.is_some() {
            self.cancel_tools("failed");
            let turn = self.turn_id();
            self.turn = None;
            self.emit(ProviderEvent::TurnFailed {
                turn,
                error: if detail.is_empty() {
                    "Claude Code exited unexpectedly".into()
                } else {
                    format!("Claude Code exited: {detail}")
                },
                code: None,
                diagnostic: None,
            });
        }
        warn!(%detail, "claude exited; it restarts with the next prompt");
        self.restart_needed = true;
        self.lose_background();
    }

    fn ensure_process(&mut self) -> bool {
        if self.transport.is_some() && !self.restart_needed {
            return true;
        }
        self.transport = None;
        match self.start_process() {
            Ok(()) => true,
            Err(err) => {
                self.emit(ProviderEvent::TurnFailed {
                    turn: self.turn_id(),
                    error: format!("could not start claude: {err}"),
                    code: None,
                    diagnostic: None,
                });
                self.turn = None;
                false
            }
        }
    }

    fn user_message(&self, text: &str, images: &[Image], uuid: &str, steer: bool) -> Value {
        let mut content = Vec::new();
        for image in images {
            if matches!(
                image.mime_type.as_str(),
                "image/jpeg" | "image/png" | "image/gif" | "image/webp"
            ) {
                content.push(json!({"type": "image", "source": {
                    "type": "base64", "media_type": image.mime_type, "data": image.data}}));
            }
        }
        if !text.is_empty() {
            // The CLI expands a slash command only in the last block.
            content.push(json!({"type": "text", "text": text}));
        }
        let mut message = json!({
            "type": "user",
            "message": {"role": "user", "content": content},
            "parent_tool_use_id": null,
            "uuid": uuid,
            "session_id": self.session_id.clone().unwrap_or_default(),
        });
        if steer {
            message["priority"] = "next".into();
        }
        message
    }

    async fn on_command(&mut self, command: Command) {
        match command {
            Command::Prompt {
                turn_id,
                message_id,
                text,
                images,
            } => {
                if !self.ensure_process() {
                    return;
                }
                self.turn = Some(Turn::Foreground(turn_id.clone()));
                let uuid = uuid_for(&message_id);
                let message = self.user_message(&text, &images, &uuid, false);
                self.prompt = Some(Prompt {
                    uuid,
                    queued: false,
                    started: false,
                });
                // Started once the prompt is in the CLI's input (Paseo's
                // `startTurn` returns once it hands the message over,
                // `claude/agent.ts:2863-2960` at v0.19.1); held until the
                // CLI is initialized, once it is written then. One that
                // never reached the CLI fails, never started.
                match self.write(message).await {
                    Some(WriteOutcome::Written | WriteOutcome::Ambiguous) => {
                        self.prompt_taken(&turn_id)
                    }
                    None => self.started_on_init = Some(turn_id),
                    Some(WriteOutcome::Lost) => {
                        if self.turn_id().as_deref() == Some(turn_id.as_str()) {
                            self.turn = None;
                            self.prompt = None;
                            self.emit(ProviderEvent::TurnFailed {
                                turn: Some(turn_id),
                                error: "Claude's input closed before the prompt was written".into(),
                                code: None,
                                diagnostic: None,
                            });
                        }
                    }
                }
            }
            Command::Steer {
                expected,
                message_id,
                text,
                images,
            } => {
                // Claude Code takes no expected turn on a user message, so
                // the check is here, when the command is taken. One meant
                // for a turn that has ended is not written into the next.
                // None is whichever is running (until design-031 commit 31).
                if expected
                    .as_ref()
                    .is_some_and(|expected| self.turn_id().as_deref() != Some(expected.as_str()))
                {
                    self.emit(ProviderEvent::Steered {
                        message_id,
                        answer: SteerAnswer::TurnChanged,
                    });
                    return;
                }
                let uuid = uuid_for(&message_id);
                let message = self.user_message(&text, &images, &uuid, true);
                // Joined only once the frame is in stdin. A closed stdin
                // lost it; a write that stopped part way may have delivered
                // some of it, so it is not sent again.
                let answer = match self.write(message).await {
                    Some(WriteOutcome::Written) => SteerAnswer::Joined,
                    Some(WriteOutcome::Ambiguous) => SteerAnswer::Failed(
                        "the write to Claude was interrupted after some of the message was written"
                            .into(),
                    ),
                    Some(WriteOutcome::Lost) => SteerAnswer::Failed(
                        "Claude's input closed before the message was written".into(),
                    ),
                    // Held until initialize completes, and answered as
                    // before: the flush writes it with the other messages
                    // that waited.
                    None => SteerAnswer::Joined,
                };
                if answer == SteerAnswer::Joined {
                    self.steers.push(Prompt {
                        uuid,
                        queued: false,
                        started: false,
                    });
                    self.free_the_turn();
                }
                self.emit(ProviderEvent::Steered { message_id, answer });
            }
            Command::Interrupt { expected } => {
                let Some(running) = self.turn_id() else {
                    return;
                };
                // The CLI's interrupt names no turn, so the check is made
                // here: one meant for a turn that has ended since must not
                // cancel the turn running now.
                if expected.is_some_and(|expected| expected != running) {
                    debug!(running, "an interrupt for another turn; ignored");
                    return;
                }
                self.cancel_tools("canceled");
                let turn = self.turn_id();
                self.turn = None;
                self.aborting = true;
                self.prompt = None;
                self.steers.clear();
                // A prompt held until initialize belongs to this turn. The
                // initialize response must not write it after the turn is
                // canceled.
                self.held.clear();
                self.started_on_init = None;
                self.emit(ProviderEvent::TurnCanceled {
                    turn,
                    reason: "Interrupted".into(),
                });
                for (id, _) in self.permissions.drain().collect::<Vec<_>>() {
                    self.emit(ProviderEvent::PermissionCanceled { id });
                }
                // Stop means stop: also withdraw messages still queued in the
                // CLI (older CLIs ignore the field).
                self.control(json!({"subtype": "interrupt", "cancel_queued": true}));
            }
            Command::SetMode(mode) => {
                self.mode = Some(mode.clone());
                self.settings.mode = Some(mode.clone());
                self.control(json!({"subtype": "set_permission_mode", "mode": mode}));
            }
            Command::SetModel(model) => {
                self.settings.model = model.clone();
                self.control(json!({"subtype": "set_model", "model": model}));
            }
            Command::SetThinking(thinking) => {
                // Thinking is a launch flag: it applies from the next turn.
                self.settings.thinking = thinking;
                self.restart_needed = true;
            }
            Command::RespondPermission { id, response } => self.answer(&id, &response),
            Command::Shutdown => {}
        }
    }

    /// Has the CLI move what the turn waits on (a command, a subagent) to
    /// the background, as Ctrl+B does in its terminal: nothing is cut off,
    /// and Claude reads a steer now rather than when a long command ends.
    ///
    /// `priority: "now"` does the same, but only for a message marked as a
    /// human's, which an agent's must not be; any other interrupts.
    fn free_the_turn(&mut self) {
        self.control(json!({"subtype": "background_tasks"}));
    }

    fn cancel_tools(&mut self, status: &str) {
        let tools: Vec<(String, Tool)> = self.tools.drain().collect();
        for (call_id, tool) in tools {
            self.item(
                json!({"type": "tool_call", "callId": call_id, "name": tool.name,
                "detail": tools::detail(&tool.name, &tool.input, None),
                "status": status, "error": null}),
            );
        }
    }

    fn answer(&mut self, id: &str, response: &Value) {
        let Some(permission) = self.permissions.remove(id) else {
            warn!(id, "an answer to a permission request that is not pending");
            return;
        };
        let body = if response["behavior"] == "allow" {
            let input = match response.get("updatedInput").filter(|v| v.is_object()) {
                Some(updated) if permission.tool_name == "AskUserQuestion" => {
                    question_answers(&permission.input, updated)
                }
                Some(updated) => updated.clone(),
                None => permission.input.clone(),
            };
            let mut body = json!({"behavior": "allow", "updatedInput": input});
            if let Some(rules) = response["updatedPermissions"].as_array() {
                body["updatedPermissions"] = rules.clone().into();
            }
            if let Some(tool_use_id) = &permission.tool_use_id {
                body["toolUseID"] = tool_use_id.clone().into();
            }
            body
        } else {
            json!({
                "behavior": "deny",
                "message": response["message"].as_str().unwrap_or("Permission request denied"),
                "interrupt": response["interrupt"].as_bool().unwrap_or(false),
            })
        };
        self.send_frame(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": id, "response": body
        }}));
        // An approved plan leaves plan mode, as in Paseo.
        if permission.tool_name == "ExitPlanMode" && response["behavior"] == "allow" {
            let mode = if response["selectedActionId"] == "implement_resume" {
                "bypassPermissions"
            } else {
                "acceptEdits"
            };
            self.mode = Some(mode.into());
            self.settings.mode = Some(mode.into());
            self.control(json!({"subtype": "set_permission_mode", "mode": mode}));
            self.emit(ProviderEvent::ModeChanged {
                mode_id: mode.into(),
            });
        }
    }

    fn on_message(&mut self, message: Value) {
        let kind = message["type"].as_str().unwrap_or_default();
        // Subagent traffic is not mapped yet (provider subagents are later work).
        let subagent = !message["parent_tool_use_id"].is_null()
            && matches!(kind, "assistant" | "user" | "stream_event");
        if subagent {
            return;
        }
        match kind {
            "system" => self.on_system(&message),
            "stream_event" => self.on_stream(&message["event"]),
            "assistant" => self.on_assistant(&message),
            "user" => self.on_user(&message),
            "result" => self.on_result(&message),
            // `/clear`: a new, empty conversation (its `init` follows), so
            // the meter starts from nothing rather than the old context.
            "conversation_reset" => self.usage.context_used = Some(0),
            "command_lifecycle" => self.on_lifecycle(&message),
            "control_request" => self.on_cli_request(&message),
            "control_response" => self.on_control_response(&message["response"]),
            "control_cancel_request" => {
                let id = message["request_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if self.permissions.remove(&id).is_some() {
                    self.emit(ProviderEvent::PermissionCanceled { id });
                }
            }
            _ => debug!(kind, "ignored claude message"),
        }
    }

    fn on_system(&mut self, message: &Value) {
        match message["subtype"].as_str() {
            Some("init") => {
                // Each turn opens with an `init`: one that came with no
                // result for the interrupted turn means none is coming.
                self.aborting = false;
                if let Some(session_id) = message["session_id"].as_str()
                    && self.session_id.as_deref() != Some(session_id)
                {
                    self.session_id = Some(session_id.to_string());
                    self.emit(ProviderEvent::SessionStarted {
                        session_id: session_id.to_string(),
                        model: message["model"].as_str().map(str::to_string),
                    });
                }
                if self.turn.is_none() {
                    // The CLI woke itself (a background task finished).
                    self.own_runs += 1;
                    let token = format!("self-{}", self.own_runs);
                    self.turn = Some(Turn::Autonomous(token.clone()));
                    self.emit(ProviderEvent::TurnStarted {
                        turn: Some(token),
                        origin: Origin::SelfStarted,
                    });
                }
                self.note_mode(message["permissionMode"].as_str());
            }
            Some("status") => self.note_mode(message["permissionMode"].as_str()),
            Some("session_state_changed") => {
                if message["state"] == "idle"
                    && let Some(Turn::Autonomous(token)) = &self.turn
                {
                    let turn = Some(token.clone());
                    self.turn = None;
                    self.steers.clear();
                    self.emit(ProviderEvent::TurnCompleted { turn, usage: None });
                }
            }
            // A command can be moved only from here on, a few seconds into
            // it: a steer that came before this is still unread.
            Some("task_started") => {
                if self.steers.iter().any(Prompt::waiting) {
                    self.free_the_turn();
                }
            }
            // The whole set, at each change.
            Some("background_tasks_changed") => {
                // Subagents and workflows have rows of their own, and Paseo
                // does not count them either (`background-work.ts`).
                let own_rows = |task: &Value| {
                    matches!(
                        task["task_type"].as_str(),
                        Some("local_agent" | "local_workflow")
                    )
                };
                let tasks = message["tasks"].as_array().map_or(&[][..], Vec::as_slice);
                let ids = tasks.iter().filter_map(|task| task["task_id"].as_str());
                self.unnotified.extend(ids.map(str::to_string));
                let running = tasks.iter().filter(|task| !own_rows(task)).count();
                self.note_background(running as u64);
            }
            Some("task_notification") => {
                if let Some(task) = message["task_id"].as_str() {
                    self.unnotified.remove(task);
                }
                self.note_background(self.background);
            }
            Some("compact_boundary") => {
                let meta = &message["compact_metadata"];
                let mut item = json!({"type": "compaction", "status": "completed"});
                if let Some(trigger) = meta["trigger"].as_str() {
                    item["trigger"] = trigger.into();
                }
                if let Some(tokens) = meta["pre_tokens"].as_u64() {
                    item["preTokens"] = tokens.into();
                }
                self.item(item);
            }
            _ => {}
        }
    }

    fn note_background(&mut self, running: u64) {
        let wakes = !self.unnotified.is_empty();
        if self.background != running || self.wakes != wakes {
            self.background = running;
            self.wakes = wakes;
            self.emit(ProviderEvent::BackgroundWork { running, wakes });
        }
    }

    /// The process ended, and its tasks with it.
    fn lose_background(&mut self) {
        self.unnotified.clear();
        self.note_background(0);
    }

    fn note_mode(&mut self, mode: Option<&str>) {
        let Some(mode) = mode else { return };
        let mode = if mode == "manual" { "default" } else { mode };
        if self.mode.as_deref() != Some(mode) {
            self.mode = Some(mode.to_string());
            self.emit(ProviderEvent::ModeChanged {
                mode_id: mode.to_string(),
            });
        }
    }

    fn on_stream(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("message_start") => {
                self.current_message = event["message"]["id"].as_str().map(str::to_string);
                self.blocks.clear();
                let usage = &event["message"]["usage"];
                let used = [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                ]
                .iter()
                .filter_map(|k| usage[*k].as_u64())
                .sum::<u64>();
                self.usage.context_used = Some(used);
            }
            Some("content_block_start") => {
                let block = &event["content_block"];
                if block["type"] == "tool_use"
                    && let Some(id) = block["id"].as_str()
                {
                    let name = block["name"].as_str().unwrap_or_default().to_string();
                    if let Some(index) = event["index"].as_u64() {
                        self.blocks.insert(index, id.to_string());
                    }
                    self.item(json!({"type": "tool_call", "callId": id, "name": name,
                        "detail": {"type": "unknown", "input": {}, "output": null},
                        "status": "running", "error": null}));
                    self.tools.insert(
                        id.to_string(),
                        Tool {
                            name,
                            input: json!({}),
                        },
                    );
                }
            }
            Some("content_block_delta") => {
                let delta = &event["delta"];
                let message_id = self.current_message.clone();
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or_default();
                        if let Some(id) = &message_id {
                            self.streamed.entry(id.clone()).or_default().0 = true;
                        }
                        let mut item = json!({"type": "assistant_message", "text": text});
                        if let Some(id) = message_id {
                            item["messageId"] = id.into();
                        }
                        self.item(item);
                    }
                    Some("thinking_delta") => {
                        if let Some(id) = &message_id {
                            self.streamed.entry(id.clone()).or_default().1 = true;
                        }
                        let text = delta["thinking"].as_str().unwrap_or_default();
                        self.item(json!({"type": "reasoning", "text": text}));
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let (Some(used), Some(output)) = (
                    self.usage.context_used,
                    event["usage"]["output_tokens"].as_u64(),
                ) {
                    self.usage.context_used = Some(used + output);
                }
            }
            _ => {}
        }
    }

    fn on_assistant(&mut self, message: &Value) {
        if message["error"] == "authentication_failed" {
            self.signed_out = true;
        }
        let id = message["message"]["id"].as_str().map(str::to_string);
        let (text_streamed, thinking_streamed) = id
            .as_ref()
            .and_then(|id| self.streamed.get(id).copied())
            .unwrap_or_default();
        for block in message["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
        {
            match block["type"].as_str() {
                Some("text") if !text_streamed => {
                    let mut item = json!({"type": "assistant_message", "text": block["text"]});
                    if let Some(id) = &id {
                        item["messageId"] = id.clone().into();
                    }
                    self.item(item);
                }
                Some("thinking") if !thinking_streamed => {
                    self.item(json!({"type": "reasoning", "text": block["thinking"]}));
                }
                Some("tool_use") => {
                    let call_id = block["id"].as_str().unwrap_or_default().to_string();
                    let name = block["name"].as_str().unwrap_or_default().to_string();
                    let input = block["input"].clone();
                    self.item(json!({"type": "tool_call", "callId": call_id, "name": name,
                        "detail": tools::detail(&name, &input, None),
                        "status": "running", "error": null}));
                    if name == "TodoWrite"
                        && let Some(todo) = tools::todo(&input)
                    {
                        self.item(todo);
                    }
                    self.tools.insert(call_id, Tool { name, input });
                }
                _ => {}
            }
        }
    }

    fn on_user(&mut self, message: &Value) {
        let content = &message["message"]["content"];
        for block in content.as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            let call_id = block["tool_use_id"].as_str().unwrap_or_default();
            let Some(tool) = self.tools.remove(call_id) else {
                continue;
            };
            let text = tools::result_text(&block["content"]);
            let failed = block["is_error"].as_bool().unwrap_or(false);
            let (name, status, detail, error) = if tool.name == "ExitPlanMode" {
                // Paseo shows a decided plan as plan_approval, completed either way.
                (
                    "plan_approval".to_string(),
                    "completed",
                    tools::detail(&tool.name, &tool.input, None),
                    Value::Null,
                )
            } else if failed {
                (
                    tool.name.clone(),
                    "failed",
                    tools::detail(&tool.name, &tool.input, None),
                    json!({"type": "tool_result", "content": text, "is_error": true,
                           "tool_use_id": call_id}),
                )
            } else {
                (
                    tool.name.clone(),
                    "completed",
                    tools::detail(&tool.name, &tool.input, Some(&text)),
                    Value::Null,
                )
            };
            let mut item = json!({"type": "tool_call", "callId": call_id, "name": name,
                "detail": detail, "status": status, "error": error});
            if tool.name == "ExitPlanMode" {
                item["metadata"] = json!({"approved": !failed});
            }
            self.item(item);
        }
    }

    /// The CLI's word on a message in its queue (`queued`, `started`,
    /// `completed`), kept for the turn's own prompt and its steers.
    fn on_lifecycle(&mut self, message: &Value) {
        let uuid = message["command_uuid"].as_str();
        let mut sent = self.prompt.iter_mut().chain(&mut self.steers);
        let Some(prompt) = sent.find(|prompt| uuid == Some(prompt.uuid.as_str())) else {
            return;
        };
        match message["state"].as_str() {
            Some("queued") => prompt.queued = true,
            Some("started") => prompt.started = true,
            _ => {}
        }
    }

    fn on_result(&mut self, message: &Value) {
        if std::mem::take(&mut self.aborting) {
            // The interrupted turn's own result, before the next turn's
            // `init`: it ends that turn, already closed, not this one.
            return;
        }
        if matches!(self.turn, Some(Turn::Foreground(_)))
            && self.prompt.as_ref().is_some_and(Prompt::waiting)
        {
            // The query ahead of the prompt ended (a background task's
            // notification, say); the prompt's own runs next.
            return;
        }
        self.prompt = None;
        self.steers.clear();
        let Some(_) = self.turn else {
            // A result after an interrupt or for a turn already closed.
            return;
        };
        let turn = self.turn_id();
        let session_lost = message["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|e| e.contains("No conversation found with session ID"));
        if session_lost {
            // Start the next turn as a new conversation.
            self.session_id = None;
            self.restart_needed = true;
        }
        self.cancel_tools("canceled");
        self.turn = None;
        self.streamed.clear();
        let signed_out_reply = std::mem::take(&mut self.signed_out);
        let ok = message["subtype"] == "success" && !message["is_error"].as_bool().unwrap_or(false);
        if ok {
            self.emit(ProviderEvent::TurnCompleted {
                turn,
                usage: Some(self.usage_of(message)),
            });
        } else {
            let errors: Vec<&str> = message["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let error = if errors.is_empty() {
                message["result"]
                    .as_str()
                    .unwrap_or("Claude Code reported an error")
                    .to_string()
            } else {
                errors.join("\n")
            };
            if signed_out_reply || says_signed_out(&error) {
                // The CLI's own words name no host and no way back; say
                // where to sign in. They stay as the reply when it gave
                // them as one, and are kept as the diagnostic otherwise.
                let plain = signed_out_message(
                    &self.sign_in,
                    self.launcher.used_token(),
                    cfg!(target_os = "macos"),
                );
                self.emit(ProviderEvent::TurnFailed {
                    turn,
                    error: plain,
                    code: Some("authentication_failed".into()),
                    diagnostic: (!signed_out_reply).then_some(error),
                });
                return;
            }
            self.emit(ProviderEvent::TurnFailed {
                turn,
                error,
                // A result flagged `is_error` still says `success`: no code.
                code: (message["subtype"].as_str())
                    .filter(|subtype| *subtype != "success")
                    .map(str::to_string),
                diagnostic: None,
            });
        }
    }

    fn usage_of(&self, message: &Value) -> Value {
        let usage = &message["usage"];
        let mut out = serde_json::Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                out.insert(key.into(), value);
            }
        };
        put(
            "inputTokens",
            usage["input_tokens"].as_u64().map(Value::from),
        );
        put(
            "cachedInputTokens",
            usage["cache_read_input_tokens"].as_u64().map(Value::from),
        );
        put(
            "outputTokens",
            usage["output_tokens"].as_u64().map(Value::from),
        );
        put(
            "totalCostUsd",
            message["total_cost_usd"].as_f64().map(Value::from),
        );
        let max = message["modelUsage"]
            .as_object()
            .into_iter()
            .flat_map(|models| models.values())
            .filter_map(|m| m["contextWindow"].as_u64())
            .max()
            .or_else(|| crate::catalog::context_window(self.settings.model.as_deref()));
        put("contextWindowMaxTokens", max.map(Value::from));
        put(
            "contextWindowUsedTokens",
            self.usage.context_used.map(Value::from),
        );
        Value::Object(out)
    }

    fn on_cli_request(&mut self, message: &Value) {
        let request_id = message["request_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let request = &message["request"];
        match request["subtype"].as_str() {
            Some("can_use_tool") => {
                let tool_name = request["tool_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let input = request["input"].clone();
                let tool_use_id = request["tool_use_id"].as_str().map(str::to_string);
                let permission =
                    permission_request(&tool_name, &input, request, self.mode.as_deref());
                self.permissions.insert(
                    request_id.clone(),
                    Permission {
                        tool_name,
                        input,
                        tool_use_id,
                    },
                );
                self.emit(ProviderEvent::PermissionRequested {
                    id: request_id,
                    request: permission,
                });
            }
            Some("hook_callback") => self.reply(&request_id, json!({})),
            other => {
                debug!(?other, "unsupported request from claude");
                if self.transport.is_some() {
                    self.send_frame(json!({"type": "control_response", "response": {
                        "subtype": "error", "request_id": request_id,
                        "error": format!("not supported by this host: {}", other.unwrap_or("?"))}}));
                }
            }
        }
    }

    fn reply(&self, request_id: &str, body: Value) {
        self.send_frame(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request_id, "response": body
        }}));
    }

    fn on_control_response(&mut self, response: &Value) {
        let id = response["request_id"].as_str().unwrap_or_default();
        let Some(request) = self.controls.remove(id) else {
            return;
        };
        let failed = response["subtype"] == "error";
        match request["subtype"].as_str() {
            Some("initialize") => {
                if failed {
                    warn!(error = %response["error"], "claude refused initialize");
                }
                self.initialized = true;
                for message in std::mem::take(&mut self.held) {
                    self.send_frame(message);
                }
                if let Some(turn) = self.started_on_init.take() {
                    self.prompt_taken(&turn);
                }
            }
            // Newer CLIs call Paseo's "default" mode "manual".
            Some("set_permission_mode") if failed && request["mode"] == "default" => {
                self.control(json!({"subtype": "set_permission_mode", "mode": "manual"}));
            }
            Some(subtype) if failed => {
                warn!(subtype, error = %response["error"], "claude refused a request");
            }
            _ => {}
        }
    }
}

/// A stable UUID for a client message id (the CLI wants a UUID).
fn uuid_for(message_id: &str) -> String {
    match uuid::Uuid::parse_str(message_id) {
        Ok(uuid) => uuid.to_string(),
        Err(_) => uuid::Uuid::new_v4().to_string(),
    }
}

/// An `AgentPermissionRequest` (without `id`) for a `can_use_tool` request.
pub fn permission_request(
    tool_name: &str,
    input: &Value,
    request: &Value,
    mode: Option<&str>,
) -> Value {
    let questions = input["questions"].as_array().filter(|q| !q.is_empty());
    let kind = if tool_name == "ExitPlanMode" {
        "plan"
    } else if tool_name == "AskUserQuestion" && questions.is_some() {
        "question"
    } else {
        "tool"
    };
    let mut permission = json!({"provider": "claude", "name": tool_name, "kind": kind});
    let mut metadata = serde_json::Map::new();
    if let Some(id) = request["tool_use_id"].as_str() {
        metadata.insert("toolUseId".into(), id.into());
    }
    match kind {
        "question" => {
            let questions = questions.cloned().unwrap_or_default();
            if let Some(first) = questions.first() {
                if let Some(text) = first["question"].as_str() {
                    permission["title"] = text.into();
                }
                let labels: Vec<&str> = first["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|o| o["label"].as_str())
                    .collect();
                if !labels.is_empty() {
                    permission["description"] = labels.join(" / ").into();
                }
            }
            let mut input = input.clone();
            if let Some(list) = input["questions"].as_array_mut() {
                for question in list {
                    question["allowOther"] = true.into();
                }
            }
            permission["input"] = input;
        }
        "plan" => {
            permission["input"] = input.clone();
            if let Some(plan) = input["plan"].as_str() {
                metadata.insert("planText".into(), plan.into());
            }
            let mut actions = vec![
                json!({"id": "reject", "label": "Reject", "behavior": "deny",
                       "variant": "danger", "intent": "dismiss"}),
                json!({"id": "implement", "label": "Implement", "behavior": "allow",
                       "variant": "primary", "intent": "implement"}),
            ];
            if mode == Some("bypassPermissions") {
                actions.push(
                    json!({"id": "implement_resume", "label": "Implement with Bypass",
                    "behavior": "allow", "variant": "secondary", "intent": "implement_resume"}),
                );
            }
            permission["actions"] = actions.into();
        }
        _ => {
            permission["input"] = input.clone();
            permission["detail"] = tools::detail(tool_name, input, None);
            for (from, to) in [("title", "title"), ("description", "description")] {
                if let Some(text) = request[from].as_str() {
                    permission[to] = text.into();
                }
            }
            if let Some(suggestions) = request["permission_suggestions"].as_array() {
                permission["suggestions"] = suggestions.clone().into();
            }
        }
    }
    if !metadata.is_empty() {
        permission["metadata"] = Value::Object(metadata);
    }
    permission
}

/// Paseo's AskUserQuestion translation: clients key answers by header (or
/// by the question text); Claude wants them keyed by the full question text,
/// with the original questions and without the client-only `allowOther`.
pub fn question_answers(original: &Value, updated: &Value) -> Value {
    let mut merged = original.clone();
    if let (Some(target), Some(source)) = (merged.as_object_mut(), updated.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    if let Some(questions) = merged["questions"].as_array_mut() {
        for question in questions.iter_mut() {
            if let Some(q) = question.as_object_mut() {
                q.remove("allowOther");
            }
        }
    }
    let answers = updated["answers"].clone();
    let mut normalized = serde_json::Map::new();
    for question in merged["questions"].as_array().into_iter().flatten() {
        let text = question["question"].as_str().unwrap_or_default();
        let header = question["header"].as_str().unwrap_or_default();
        if let Some(answer) = answers.get(text).or_else(|| answers.get(header))
            && !answer.is_null()
        {
            normalized.insert(text.to_string(), answer.clone());
        }
    }
    if !normalized.is_empty() {
        merged["answers"] = Value::Object(normalized);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_answers_are_keyed_by_question_text() {
        let original = json!({"questions": [
            {"question": "Which file?", "header": "File", "options": [{"label": "a"}], "multiSelect": false}
        ]});
        let updated = json!({"questions": [
            {"question": "Which file?", "header": "File", "options": [{"label": "a"}],
             "multiSelect": false, "allowOther": true}
        ], "answers": {"File": "a"}});
        let merged = question_answers(&original, &updated);
        assert_eq!(merged["answers"], json!({"Which file?": "a"}));
        assert!(merged["questions"][0].get("allowOther").is_none());
    }

    #[test]
    fn a_failed_sign_in_says_where_to_sign_in_or_which_token_was_refused() {
        assert!(says_signed_out("Invalid API key · Please run /login"));
        // What 2.1.323 says for a refused token, besides its frame's `error`.
        assert!(says_signed_out(
            "Failed to authenticate. API Error: 401 Invalid bearer token"
        ));
        assert!(says_signed_out(
            r#"API Error: 401 {"type":"error","error":{"type":"authentication_error"}}"#
        ));
        assert!(!says_signed_out("Failed to authenticate. API Error: 403"));
        let mut sign_in = SignIn {
            host: Some("buildbox".into()),
            token_file: None,
        };
        let plain = signed_out_message(&sign_in, false, false);
        assert_eq!(
            plain,
            "Claude Code is not signed in on buildbox, or its sign-in has expired. Run \
             `claude auth login` on buildbox, then send this again."
        );
        assert!(signed_out_message(&sign_in, false, true).contains("security unlock-keychain"));
        sign_in.token_file = Some("/home/user/.burrow/claude-token".into());
        assert!(signed_out_message(&sign_in, false, false).ends_with(
            "save a token from `claude setup-token` in /home/user/.burrow/claude-token."
        ));
        let refused = signed_out_message(&sign_in, true, false);
        assert!(
            refused.starts_with("Claude Code's sign-in was refused: the token Burrow gives it, from /home/user/.burrow/claude-token"),
            "{refused}"
        );
    }

    #[test]
    fn plan_requests_offer_resume_only_from_bypass() {
        let input = json!({"plan": "# Plan"});
        let request = json!({"tool_use_id": "toolu_1"});
        let plain = permission_request("ExitPlanMode", &input, &request, Some("plan"));
        assert_eq!(plain["kind"], "plan");
        assert_eq!(plain["actions"].as_array().unwrap().len(), 2);
        assert_eq!(plain["metadata"]["planText"], "# Plan");
        let bypass =
            permission_request("ExitPlanMode", &input, &request, Some("bypassPermissions"));
        assert_eq!(bypass["actions"].as_array().unwrap().len(), 3);
    }
}
