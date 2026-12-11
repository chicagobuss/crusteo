//! A provider that runs no model. It answers each prompt from its text, which
//! makes every path of the agent manager testable for free:
//!
//! | Prompt | Turn |
//! |---|---|
//! | `tool <command>` | a running Bash tool call, a permission request; allowed: completed, denied: failed |
//! | `ask <question>` | a question (`kind: "question"`); the reply quotes the answers |
//! | `slow <text>` | like plain text, but waits `slow_delay` before the last chunk (to steer or interrupt) |
//! | `fail <error>` | the turn fails with that error |
//! | `send [queue\|steer\|interrupt\|auto] [notify] <agent> <text>` | calls this agent's `send_agent_prompt` MCP tool and replies `sent <disposition> <messageId>`; `notify` asks for a finish notice |
//! | `close <agent>` | calls this agent's `kill_agent` MCP tool and replies `closed <agent>` |
//! | anything else | `echo: <text>` in two chunks |
//!
//! A steer during a turn adds `steered: <text>` to the reply and ends the wait.
//! A prompt from another agent comes with Paseo's `<paseo-message …/>` marker
//! after it (an older `<paseo-system>` envelope around it); its command is
//! read from the text.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::{
    Capabilities, Command, McpServer, Mode, Model, Origin, Provider, ProviderError, ProviderEvent,
    ProviderInfo, Session, SessionSpec, SteerAnswer, ThinkingOption,
};

pub struct EchoProvider {
    /// Pause between the two chunks of a plain reply.
    pub chunk_delay: Duration,
    /// How long a `slow` turn waits before its last chunk.
    pub slow_delay: Duration,
}

impl Default for EchoProvider {
    fn default() -> Self {
        Self {
            chunk_delay: Duration::from_millis(5),
            slow_delay: Duration::from_secs(30),
        }
    }
}

impl Provider for EchoProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "echo".into(),
            label: "Echo".into(),
            description: Some("Answers from the prompt text; runs no model".into()),
            modes: vec![
                Mode {
                    id: "default".into(),
                    label: "Always Ask".into(),
                    description: Some("Asks before running tools".into()),
                    icon: Some("Shield".into()),
                    color_tier: Some("safe".into()),
                    unattended: false,
                },
                Mode {
                    id: "bypassPermissions".into(),
                    label: "Bypass".into(),
                    description: Some("Runs tools without asking".into()),
                    icon: Some("ShieldOff".into()),
                    color_tier: Some("dangerous".into()),
                    unattended: true,
                },
            ],
            default_mode_id: Some("default".into()),
            models: vec![Model {
                id: "echo-1".into(),
                label: "Echo".into(),
                description: None,
                is_default: true,
                context_window_max_tokens: None,
                thinking: vec![ThinkingOption {
                    id: "none".into(),
                    label: "None".into(),
                    is_default: true,
                }],
            }],
            capabilities: Capabilities {
                streaming: true,
                session_persistence: true,
                dynamic_modes: true,
                tool_invocations: true,
                steer: true,
                ..Capabilities::default()
            },
        }
    }

    fn start(&self, spec: SessionSpec) -> Result<Session, ProviderError> {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let session_id = spec
            .resume
            .clone()
            .unwrap_or_else(|| format!("echo-session-{}", unique()));
        let worker = Worker {
            events,
            commands: command_rx,
            chunk_delay: self.chunk_delay,
            slow_delay: self.slow_delay,
            bypass: spec.mode_id.as_deref() == Some("bypassPermissions"),
            mcp: spec.mcp_servers,
            next_id: 0,
            running: None,
        };
        tokio::spawn(worker.run(session_id));
        Ok(Session {
            commands,
            events: event_rx,
        })
    }
}

fn unique() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

/// What a prompt asks: the text before Paseo 0.19's trailing
/// `<paseo-message …/>` marker, or inside the older `<paseo-system ...>`
/// envelope, for one another agent sent; the prompt itself otherwise.
fn words(prompt: &str) -> &str {
    if let Some((text, _)) = prompt.split_once("\n\n<paseo-message ") {
        return text.trim();
    }
    let Some(opened) = prompt.trim_start().strip_prefix("<paseo-system") else {
        return prompt;
    };
    let Some((_, inner)) = opened.split_once('>') else {
        return prompt;
    };
    (inner.rsplit_once("</paseo-system>"))
        .map_or(inner, |(body, _)| body)
        .trim()
}

struct Worker {
    events: mpsc::UnboundedSender<ProviderEvent>,
    commands: mpsc::UnboundedReceiver<Command>,
    chunk_delay: Duration,
    slow_delay: Duration,
    bypass: bool,
    /// The MCP servers Burrow handed this session, as it would a CLI.
    mcp: Vec<McpServer>,
    next_id: u64,
    /// The turn running, for telling an interrupt meant for another.
    running: Option<String>,
}

/// What interrupted a wait.
enum Wake {
    Elapsed,
    Steer(String),
    Answer(Value),
    Interrupt,
    Shutdown,
}

impl Worker {
    fn emit(&self, event: ProviderEvent) {
        let _ = self.events.send(event);
    }

    fn text(&self, turn: &Option<String>, message_id: &str, text: &str) {
        self.emit(ProviderEvent::Item {
            turn: turn.clone(),
            item: json!({"type": "assistant_message", "text": text, "messageId": message_id}),
        });
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    async fn run(mut self, session_id: String) {
        self.emit(ProviderEvent::SessionStarted {
            session_id,
            model: None,
        });
        while let Some(command) = self.commands.recv().await {
            match command {
                Command::Prompt { turn_id, text, .. } => {
                    self.running = Some(turn_id.clone());
                    let goes_on = self.turn(Some(turn_id), text).await;
                    self.running = None;
                    if !goes_on {
                        break;
                    }
                }
                Command::SetMode(mode) => {
                    self.bypass = mode == "bypassPermissions";
                    self.emit(ProviderEvent::ModeChanged { mode_id: mode });
                }
                Command::Shutdown => break,
                // Nothing running: a steer has no turn to join.
                Command::Steer { message_id, .. } => self.emit(ProviderEvent::Steered {
                    message_id,
                    answer: SteerAnswer::TurnChanged,
                }),
                // Nothing running: interrupt and answers have nothing to act on.
                _ => {}
            }
        }
        self.emit(ProviderEvent::Exited { error: None });
    }

    /// Waits for `delay`, or for a command that matters to a running turn.
    async fn wait(&mut self, delay: Option<Duration>) -> Wake {
        loop {
            let next = async {
                match delay {
                    Some(delay) => tokio::time::timeout(delay, self.commands.recv()).await.ok(),
                    None => Some(self.commands.recv().await),
                }
            };
            match next.await {
                None => return Wake::Elapsed,
                Some(None) | Some(Some(Command::Shutdown)) => return Wake::Shutdown,
                // One meant for another turn (it ended since) is not this
                // turn's: the wait goes on.
                Some(Some(Command::Interrupt { expected })) => {
                    if expected.is_none() || expected == self.running {
                        return Wake::Interrupt;
                    }
                }
                Some(Some(Command::Steer {
                    message_id, text, ..
                })) => {
                    self.emit(ProviderEvent::Steered {
                        message_id,
                        answer: SteerAnswer::Joined,
                    });
                    return Wake::Steer(text);
                }
                Some(Some(Command::RespondPermission { response, .. })) => {
                    return Wake::Answer(response);
                }
                Some(Some(Command::SetMode(mode))) => {
                    self.bypass = mode == "bypassPermissions";
                    self.emit(ProviderEvent::ModeChanged { mode_id: mode });
                }
                Some(Some(_)) => {}
            }
        }
    }

    /// Runs one turn. Returns false when the session should end.
    async fn turn(&mut self, turn: Option<String>, prompt: String) -> bool {
        self.emit(ProviderEvent::TurnStarted {
            turn: turn.clone(),
            origin: Origin::Prompt,
        });
        let message_id = self.id("echo-msg");
        let words = words(&prompt);
        let (verb, rest) = words.split_once(' ').unwrap_or((words, ""));
        let rest = rest.to_string();
        let outcome = match verb {
            "tool" => self.tool(&turn, &message_id, &rest).await,
            "ask" => self.ask(&turn, &message_id, &rest).await,
            "fail" => {
                self.emit(ProviderEvent::TurnFailed {
                    turn,
                    error: rest,
                    code: Some("echo_failure".into()),
                    diagnostic: None,
                });
                return true;
            }
            "send" => match self.deliver_send(&rest).await {
                Ok(line) => {
                    self.text(&turn, &message_id, &line);
                    Wake::Elapsed
                }
                Err(error) => {
                    self.emit(ProviderEvent::TurnFailed {
                        turn,
                        error,
                        code: Some("echo_send".into()),
                        diagnostic: None,
                    });
                    return true;
                }
            },
            "close" => match self.deliver_close(&rest).await {
                Ok(line) => {
                    self.text(&turn, &message_id, &line);
                    Wake::Elapsed
                }
                Err(error) => {
                    self.emit(ProviderEvent::TurnFailed {
                        turn,
                        error,
                        code: Some("echo_close".into()),
                        diagnostic: None,
                    });
                    return true;
                }
            },
            "slow" => {
                self.text(&turn, &message_id, "echo: ");
                match self.wait(Some(self.slow_delay)).await {
                    Wake::Steer(steer) => {
                        self.text(&turn, &message_id, &format!("{rest} steered: {steer}"));
                        Wake::Elapsed
                    }
                    Wake::Elapsed => {
                        self.text(&turn, &message_id, &rest);
                        Wake::Elapsed
                    }
                    other => other,
                }
            }
            _ => {
                self.text(&turn, &message_id, "echo: ");
                match self.wait(Some(self.chunk_delay)).await {
                    Wake::Steer(steer) => {
                        self.text(&turn, &message_id, &format!("{prompt} steered: {steer}"));
                        Wake::Elapsed
                    }
                    Wake::Elapsed => {
                        self.text(&turn, &message_id, &prompt);
                        Wake::Elapsed
                    }
                    other => other,
                }
            }
        };
        match outcome {
            Wake::Interrupt => {
                self.emit(ProviderEvent::TurnCanceled {
                    turn,
                    reason: "Interrupted".into(),
                });
                true
            }
            Wake::Shutdown => false,
            _ => {
                self.emit(ProviderEvent::TurnCompleted {
                    turn,
                    usage: Some(json!({"inputTokens": 1, "outputTokens": 1})),
                });
                true
            }
        }
    }

    async fn tool(&mut self, turn: &Option<String>, message_id: &str, command: &str) -> Wake {
        let call_id = self.id("echo-call");
        let call = |status: &str, output: Option<&str>, error: Value| {
            let mut detail = json!({"type": "shell", "command": command});
            if let Some(output) = output {
                detail["output"] = output.into();
            }
            json!({"type": "tool_call", "callId": call_id, "name": "Bash",
                   "detail": detail, "status": status, "error": error})
        };
        self.emit(ProviderEvent::Item {
            turn: turn.clone(),
            item: call("running", None, Value::Null),
        });
        let answer = if self.bypass {
            json!({"behavior": "allow"})
        } else {
            let permission = self.id("echo-permission");
            self.emit(ProviderEvent::PermissionRequested {
                id: permission,
                request: json!({
                    "provider": "echo", "name": "Bash", "kind": "tool",
                    "title": "Run a command", "input": {"command": command},
                    "detail": {"type": "shell", "command": command},
                }),
            });
            match self.wait(None).await {
                Wake::Answer(answer) => answer,
                Wake::Interrupt => {
                    self.emit(ProviderEvent::Item {
                        turn: turn.clone(),
                        item: call("canceled", None, Value::Null),
                    });
                    return Wake::Interrupt;
                }
                other => return other,
            }
        };
        if answer["behavior"] == "allow" {
            let output = format!("ran: {command}");
            self.emit(ProviderEvent::Item {
                turn: turn.clone(),
                item: call("completed", Some(&output), Value::Null),
            });
            self.text(turn, message_id, "done");
        } else {
            let message = answer["message"].as_str().unwrap_or("Denied").to_string();
            self.emit(ProviderEvent::Item {
                turn: turn.clone(),
                item: call("failed", None, json!({"message": message})),
            });
            self.text(turn, message_id, &format!("denied: {message}"));
        }
        Wake::Elapsed
    }

    async fn ask(&mut self, turn: &Option<String>, message_id: &str, question: &str) -> Wake {
        let permission = self.id("echo-question");
        self.emit(ProviderEvent::PermissionRequested {
            id: permission,
            request: json!({
                "provider": "echo", "name": "AskUserQuestion", "kind": "question",
                "title": "Question",
                "input": {"questions": [{
                    "question": question, "header": "Answer", "multiSelect": false,
                    "options": [{"label": "Yes"}, {"label": "No"}],
                }]},
            }),
        });
        match self.wait(None).await {
            Wake::Answer(answer) if answer["behavior"] == "allow" => {
                let answers = answer["updatedInput"]["answers"].clone();
                self.text(turn, message_id, &format!("answered: {answers}"));
                Wake::Elapsed
            }
            Wake::Answer(_) => {
                self.text(turn, message_id, "dismissed");
                Wake::Elapsed
            }
            other => other,
        }
    }

    /// `send_agent_prompt` on the MCP server Burrow gave this session.
    /// The reply is `sent <disposition> <messageId>`. The token stays in
    /// the request header and is never put in the reply or an error.
    async fn deliver_send(&self, rest: &str) -> Result<String, String> {
        let SendCmd {
            behavior,
            notify,
            agent,
            text,
        } = parse_send(rest).ok_or_else(|| {
            "usage: send [queue|steer|interrupt|auto] [notify] <agent> <text>".to_string()
        })?;
        let mut arguments = json!({
            "agentId": agent,
            "prompt": text,
            "notifyOnFinish": notify,
        });
        if let Some(behavior) = behavior {
            arguments["activeTurnBehavior"] = behavior.into();
        }
        let result = mcp_tool(&self.mcp, "send_agent_prompt", arguments).await?;
        // A queued receipt says so in `deliveryStatus`, and has no
        // `disposition` (Paseo 0.19.1's output schema).
        let disposition = (result["disposition"].as_str())
            .or(result["deliveryStatus"].as_str())
            .ok_or_else(|| "send_agent_prompt gave no disposition".to_string())?;
        let message_id = result["messageId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "send_agent_prompt gave no messageId".to_string())?;
        Ok(format!("sent {disposition} {message_id}"))
    }

    /// `kill_agent` for `rest`, which is the agent's id.
    async fn deliver_close(&self, rest: &str) -> Result<String, String> {
        let agent = parse_close(rest)
            .ok_or_else(|| "usage: close <agent>".to_string())?
            .to_string();
        mcp_tool(&self.mcp, "kill_agent", json!({"agentId": agent})).await?;
        Ok(format!("closed {agent}"))
    }
}

struct SendCmd {
    behavior: Option<String>,
    notify: bool,
    agent: String,
    text: String,
}

/// `send [queue|steer|interrupt|auto] [notify] <agent> <text>`.
/// `notify` may sit before the behavior word. Without it, no finish notice
/// is asked for, so a later send is not delivered in the same turn as one.
fn parse_send(rest: &str) -> Option<SendCmd> {
    let mut behavior = None;
    let mut chosen = false;
    let mut notify = false;
    let mut rest = rest.trim();
    for _ in 0..2 {
        let (token, more) = split_token(rest)?;
        if !chosen && matches!(token, "queue" | "steer" | "interrupt" | "auto") {
            // `auto` is the tool's default, which is no behaviour at all.
            behavior = Some(token.to_string()).filter(|token| token != "auto");
            chosen = true;
            rest = more;
            continue;
        }
        if !notify && token == "notify" {
            notify = true;
            rest = more;
            continue;
        }
        break;
    }
    let (agent, text) = split_token(rest)?;
    if agent.is_empty() || text.is_empty() {
        return None;
    }
    Some(SendCmd {
        behavior,
        notify,
        agent: agent.to_string(),
        text: text.to_string(),
    })
}

/// `close <agent>`, one id and nothing after it.
fn parse_close(rest: &str) -> Option<&str> {
    let id = rest.trim();
    if id.is_empty() || id.split_whitespace().nth(1).is_some() {
        None
    } else {
        Some(id)
    }
}

fn split_token(text: &str) -> Option<(&str, &str)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match text.find(char::is_whitespace) {
        Some(at) => Some((&text[..at], text[at + 1..].trim())),
        None => Some((text, "")),
    }
}

/// How long one tool call may take. A send to an idle agent waits out the
/// quiet window; one steered into a slow turn returns when it joins.
const MCP_TIMEOUT: Duration = Duration::from_secs(60);

/// Calls `tool` on the session's paseo MCP server, the one named `paseo`
/// or the only one Burrow handed over. Returns the tool's structured
/// content. Errors name the status or the tool's text, never a header.
async fn mcp_tool(servers: &[McpServer], tool: &str, arguments: Value) -> Result<Value, String> {
    let server = (servers.iter().find(|server| server.name == "paseo"))
        .or_else(|| servers.first())
        .ok_or_else(|| "this session has no MCP server".to_string())?;
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": arguments},
    })
    .to_string();
    let raw = tokio::time::timeout(MCP_TIMEOUT, post_mcp(server, &body))
        .await
        .map_err(|_| "the MCP server did not answer in time".to_string())?
        .map_err(|error| format!("could not reach the MCP server: {error}"))?;
    tool_content(&raw)
}

async fn post_mcp(server: &McpServer, body: &str) -> std::io::Result<String> {
    let (host, port, path) = split_http(&server.url).map_err(std::io::Error::other)?;
    let mut stream = TcpStream::connect((host.as_str(), port)).await?;
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in &server.headers {
        // Written onto the wire and nowhere else.
        if name.eq_ignore_ascii_case("authorization") {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let read = stream.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..read]);
        if raw.len() > 1_048_576 {
            return Err(std::io::Error::other("MCP response is too large"));
        }
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    http_body(&text).map_err(std::io::Error::other)
}

fn split_http(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "MCP server url is not http".to_string())?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| "MCP server url has no port".to_string())?;
    if host.is_empty() {
        return Err("MCP server url has no host".into());
    }
    let port = port
        .parse()
        .map_err(|_| "MCP server url has a bad port".to_string())?;
    Ok((host.to_string(), port, format!("/{path}")))
}

fn http_body(raw: &str) -> Result<String, String> {
    let (head, rest) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| "MCP response had no body".to_string())?;
    let status = head.lines().next().unwrap_or(head);
    if !status.contains(" 200 ") && !status.contains(" 202 ") {
        return Err(format!("MCP server answered {status}"));
    }
    let chunked = head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    if chunked {
        decode_chunks(rest)
    } else {
        Ok(rest.to_string())
    }
}

fn decode_chunks(mut rest: &str) -> Result<String, String> {
    let mut out = String::new();
    loop {
        let (size, more) = rest
            .split_once("\r\n")
            .ok_or_else(|| "truncated MCP chunk".to_string())?;
        let size = size.split(';').next().unwrap_or(size).trim();
        let len = usize::from_str_radix(size, 16).map_err(|_| "bad MCP chunk size".to_string())?;
        if len == 0 {
            break;
        }
        if more.len() < len + 2 {
            return Err("truncated MCP chunk".into());
        }
        out.push_str(&more[..len]);
        rest = &more[len + 2..];
    }
    Ok(out)
}

/// The tool's structured content, or its error text.
fn tool_content(body: &str) -> Result<Value, String> {
    let body = body.trim();
    let json = if body.starts_with('{') || body.starts_with('[') {
        body
    } else {
        body.lines()
            .find_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .ok_or_else(|| "MCP response was not JSON".to_string())?
    };
    let value: Value =
        serde_json::from_str(json).map_err(|_| "MCP response was not JSON".to_string())?;
    if let Some(message) = value["error"]["message"].as_str() {
        return Err(message.to_string());
    }
    let result = &value["result"];
    if result["isError"] == true {
        return Err(result["content"][0]["text"]
            .as_str()
            .unwrap_or("the tool failed")
            .to_string());
    }
    if result["structuredContent"].is_null() {
        return Err("MCP tool gave no structured content".into());
    }
    Ok(result["structuredContent"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn until_turn_end(session: &mut Session) -> Vec<ProviderEvent> {
        let mut seen = Vec::new();
        while let Some(event) = session.events.recv().await {
            let done = matches!(
                event,
                ProviderEvent::TurnCompleted { .. }
                    | ProviderEvent::TurnCanceled { .. }
                    | ProviderEvent::TurnFailed { .. }
            );
            seen.push(event);
            if done {
                break;
            }
        }
        seen
    }

    async fn next_permission(session: &mut Session) -> (String, Value) {
        while let Some(event) = session.events.recv().await {
            if let ProviderEvent::PermissionRequested { id, request } = event {
                return (id, request);
            }
        }
        panic!("no permission request");
    }

    fn prompt(turn: &str, text: &str) -> Command {
        Command::Prompt {
            turn_id: turn.into(),
            message_id: "m".into(),
            text: text.into(),
            images: Vec::new(),
        }
    }

    fn text_of(events: &[ProviderEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Item { item, .. } if item["type"] == "assistant_message" => {
                    item["text"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn echoes_a_prompt_as_one_turn() {
        let mut session = EchoProvider::default()
            .start(SessionSpec::default())
            .unwrap();
        session
            .commands
            .send(prompt("foreground-turn-1", "hi"))
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert!(matches!(events[0], ProviderEvent::SessionStarted { .. }));
        assert_eq!(
            events[1],
            ProviderEvent::TurnStarted {
                turn: Some("foreground-turn-1".into()),
                origin: Origin::Prompt,
            }
        );
        assert_eq!(text_of(&events), "echo: hi");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::TurnCompleted { .. })
        ));
    }

    #[tokio::test]
    async fn a_tool_waits_for_permission() {
        let mut session = EchoProvider::default()
            .start(SessionSpec::default())
            .unwrap();
        session.commands.send(prompt("t1", "tool ls")).unwrap();
        let (id, request) = next_permission(&mut session).await;
        assert_eq!(request["kind"], "tool");
        session
            .commands
            .send(Command::RespondPermission {
                id,
                response: json!({"behavior": "deny", "message": "no"}),
            })
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert_eq!(text_of(&events), "denied: no");
    }

    #[tokio::test]
    async fn steer_and_interrupt_reach_a_slow_turn() {
        let mut session = EchoProvider::default()
            .start(SessionSpec::default())
            .unwrap();
        session.commands.send(prompt("t1", "slow a")).unwrap();
        session
            .commands
            .send(Command::Steer {
                expected: Some("t1".into()),
                message_id: "m2".into(),
                text: "b".into(),
                images: Vec::new(),
            })
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert_eq!(text_of(&events), "echo: a steered: b");
        assert!(events.contains(&ProviderEvent::Steered {
            message_id: "m2".into(),
            answer: SteerAnswer::Joined,
        }));

        session.commands.send(prompt("t2", "slow c")).unwrap();
        session
            .commands
            .send(Command::Interrupt {
                expected: Some("t2".into()),
            })
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::TurnCanceled { reason, .. }) if reason == "Interrupted"
        ));
    }

    #[tokio::test]
    async fn an_interrupt_for_another_turn_leaves_the_running_one() {
        let mut session = EchoProvider::default()
            .start(SessionSpec::default())
            .unwrap();
        session.commands.send(prompt("t2", "slow c")).unwrap();
        // Meant for a turn that ended before: `t2` waits on, and the steer
        // after it is what ends the wait.
        session
            .commands
            .send(Command::Interrupt {
                expected: Some("t1".into()),
            })
            .unwrap();
        session
            .commands
            .send(Command::Steer {
                expected: Some("t2".into()),
                message_id: "m2".into(),
                text: "d".into(),
                images: Vec::new(),
            })
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert_eq!(text_of(&events), "echo: c steered: d");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::TurnCompleted { turn: Some(t), .. }) if t == "t2"
        ));
    }

    #[test]
    fn another_agents_prompt_is_read_from_inside_its_envelope() {
        let sent = "<paseo-system version=\"1\" kind=\"agent-message\" message-id=\"m\">\n\
                    slow work\n</paseo-system>";
        assert_eq!(words(sent), "slow work");
        let marked = "slow work\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" \
                      source-agent-id=\"a\" length=\"9\"/>";
        assert_eq!(words(marked), "slow work");
        assert_eq!(words("slow work"), "slow work");
        assert_eq!(words("<paseo-system unclosed"), "<paseo-system unclosed");
    }

    #[test]
    fn send_and_close_parse_as_commands() {
        let send = parse_send("queue agt_1 hello there").unwrap();
        assert_eq!(send.behavior.as_deref(), Some("queue"));
        assert!(!send.notify);
        assert_eq!(send.agent, "agt_1");
        assert_eq!(send.text, "hello there");
        let plain = parse_send("agt_1 hello").unwrap();
        assert!(plain.behavior.is_none());
        assert!(!plain.notify);
        let notified = parse_send("notify steer agt_1 hello").unwrap();
        assert_eq!(notified.behavior.as_deref(), Some("steer"));
        assert!(notified.notify);
        assert!(parse_send("queue only-agent").is_none());
        assert_eq!(parse_close("agt_1"), Some("agt_1"));
        assert!(parse_close("agt_1 extra").is_none());
    }

    #[tokio::test]
    async fn send_calls_the_sessions_mcp_server_and_reports_the_receipt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            loop {
                let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut tmp))
                    .await
                    .unwrap()
                    .unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n")
                    && buf.windows(17).any(|w| w == b"send_agent_prompt")
                {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buf).into_owned();
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-token"),
                "the session's header is sent"
            );
            assert!(request.contains("send_agent_prompt"));
            assert!(request.contains("\"notifyOnFinish\":false"));
            let reply = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":false,"structuredContent":{"disposition":"queued","messageId":"mid-1"}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let mut spec = SessionSpec::default();
        spec.mcp_servers.push(McpServer {
            name: "paseo".into(),
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: vec![("Authorization".into(), "Bearer test-token".into())],
            stdio: None,
        });
        let mut session = EchoProvider::default().start(spec).unwrap();
        session
            .commands
            .send(prompt("t1", "send queue agt_target hello there"))
            .unwrap();
        let events = until_turn_end(&mut session).await;
        assert_eq!(text_of(&events), "sent queued mid-1");
        served.await.unwrap();
    }
}
