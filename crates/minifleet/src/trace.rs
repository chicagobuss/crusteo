//! One JSON object per round: the agents it used and when each step happened.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::check::{self, Ack};
use crate::report::Scenario;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Appends one JSON line per round. Creating the file truncates it.
pub struct Sink {
    file: Option<File>,
}

impl Sink {
    pub fn create(path: Option<&Path>) -> Result<Self, String> {
        let file = match path {
            Some(path) => Some(
                File::create(path).map_err(|error| format!("trace {}: {error}", path.display()))?,
            ),
            None => None,
        };
        Ok(Self { file })
    }

    pub fn write(&mut self, log: &Log, scenario: &Scenario) {
        let Some(file) = &mut self.file else {
            return;
        };
        let mut value = log.object();
        value["outcome"] = json!(outcome(scenario));
        if let Some(note) = scenario.unavailable.first() {
            value["detail"] = json!(note.detail);
            value["timing"] = json!(note.timing);
            if note.late_timeout {
                value["lateTimeout"] = json!(true);
            }
        } else if let Some(failure) = scenario.failures.first() {
            value["detail"] = json!(failure.detail);
        }
        let line = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
        if let Err(error) = writeln!(file, "{line}") {
            eprintln!("minifleet: trace: {error}");
            return;
        }
        if let Err(error) = file.flush() {
            eprintln!("minifleet: trace: {error}");
        }
    }
}

fn outcome(scenario: &Scenario) -> &'static str {
    if !scenario.passed {
        "fail"
    } else if !scenario.unavailable.is_empty() {
        "unavailable"
    } else {
        "pass"
    }
}

#[derive(Clone)]
pub struct Log {
    inner: Arc<Mutex<Body>>,
}

struct Body {
    scenario: String,
    round: u64,
    agents: Vec<AgentRec>,
    slow: Option<SlowRec>,
    sends: Vec<SendRec>,
    checks: Vec<CheckRec>,
}

struct AgentRec {
    id: String,
    host: String,
    created_at: u64,
}

struct SlowRec {
    host: String,
    agent: String,
    sent_at: u64,
    turn_id: String,
    started_at: Option<u64>,
    ended_at: Option<u64>,
}

struct SendRec {
    host: String,
    agent: String,
    text: String,
    sent_at: u64,
    answered_at: u64,
    disposition: String,
    message_id: String,
    turn_id: Option<String>,
    /// Set when the send answered an error, or a wait for it failed.
    error: Option<String>,
}

struct CheckRec {
    at: u64,
    name: String,
    ok: bool,
    detail: String,
}

impl Log {
    pub fn new(scenario: &str, round: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Body {
                scenario: scenario.to_string(),
                round,
                agents: Vec::new(),
                slow: None,
                sends: Vec::new(),
                checks: Vec::new(),
            })),
        }
    }

    pub fn agent(&self, host: &str, id: &str) {
        let mut body = self.inner.lock().expect("trace");
        body.agents.push(AgentRec {
            id: id.to_string(),
            host: host.to_string(),
            created_at: now_ms(),
        });
    }

    pub fn slow(&self, host: &str, agent: &str, sent_at: u64, turn_id: &str) {
        let mut body = self.inner.lock().expect("trace");
        body.slow = Some(SlowRec {
            host: host.to_string(),
            agent: agent.to_string(),
            sent_at,
            turn_id: turn_id.to_string(),
            started_at: None,
            ended_at: None,
        });
    }

    pub fn slow_bounds(&self, started_at: Option<u64>, ended_at: Option<u64>) {
        let mut body = self.inner.lock().expect("trace");
        if let Some(slow) = &mut body.slow {
            slow.started_at = started_at;
            slow.ended_at = ended_at;
        }
    }

    fn send(&self, send: SendRec) {
        self.inner.lock().expect("trace").sends.push(send);
    }

    pub fn set_turn(&self, message_id: &str, turn_id: Option<String>) {
        let mut body = self.inner.lock().expect("trace");
        if let Some(send) = body
            .sends
            .iter_mut()
            .rev()
            .find(|send| send.message_id == message_id)
        {
            send.turn_id = turn_id;
        }
    }

    pub fn check(&self, name: &str, ok: bool, detail: &str) {
        self.inner.lock().expect("trace").checks.push(CheckRec {
            at: now_ms(),
            name: name.to_string(),
            ok,
            detail: detail.to_string(),
        });
    }

    /// Agents this round created, as `(host, id)`.
    pub fn created(&self) -> Vec<(String, String)> {
        self.inner
            .lock()
            .expect("trace")
            .agents
            .iter()
            .map(|agent| (agent.host.clone(), agent.id.clone()))
            .collect()
    }

    /// Sends that answered with a message id and a disposition. The host
    /// and agent are the target the id should show up on.
    pub fn acknowledged(&self) -> Vec<Ack> {
        let body = self.inner.lock().expect("trace");
        body.sends
            .iter()
            .filter(|send| !send.message_id.is_empty() && !send.disposition.is_empty())
            .map(|send| {
                let (host, agent) = target_of(send, &body.agents);
                Ack {
                    host,
                    agent,
                    message_id: send.message_id.clone(),
                    excused: check::told_not_delivered(&send.disposition, send.error.as_deref()),
                }
            })
            .collect()
    }

    pub fn hosts(&self) -> Vec<String> {
        let body = self.inner.lock().expect("trace");
        let mut hosts = BTreeSet::new();
        for agent in &body.agents {
            hosts.insert(agent.host.clone());
        }
        if let Some(slow) = &body.slow {
            hosts.insert(slow.host.clone());
        }
        for send in &body.sends {
            hosts.insert(send.host.clone());
        }
        hosts.into_iter().collect()
    }

    pub fn object(&self) -> Value {
        let body = self.inner.lock().expect("trace");
        let mut value = json!({
            "scenario": body.scenario,
            "round": body.round,
            "agents": body.agents.iter().map(|agent| json!({
                "id": agent.id,
                "host": agent.host,
                "createdAt": agent.created_at,
            })).collect::<Vec<_>>(),
            "sends": body.sends.iter().map(|send| {
                let mut step = json!({
                    "host": send.host,
                    "agent": send.agent,
                    "text": send.text,
                    "sentAt": send.sent_at,
                    "answeredAt": send.answered_at,
                    "disposition": send.disposition,
                    "messageId": send.message_id,
                    "turnId": send.turn_id,
                });
                if let Some(error) = &send.error {
                    step["error"] = json!(error);
                }
                step
            }).collect::<Vec<_>>(),
            "checks": body.checks.iter().map(|check| {
                let mut step = json!({
                    "at": check.at,
                    "name": check.name,
                    "ok": check.ok,
                });
                if !check.detail.is_empty() {
                    step["detail"] = json!(check.detail);
                }
                step
            }).collect::<Vec<_>>(),
        });
        if let Some(slow) = &body.slow {
            value["slow"] = json!({
                "host": slow.host,
                "agent": slow.agent,
                "sentAt": slow.sent_at,
                "turnId": slow.turn_id,
                "startedAt": slow.started_at,
                "endedAt": slow.ended_at,
            });
        }
        value
    }
}

pub struct SentAt {
    pub host: String,
    pub agent: String,
    pub text: String,
    pub sent_at: u64,
    pub answered_at: u64,
    pub disposition: String,
    pub message_id: String,
    pub turn_id: Option<String>,
    pub error: Option<String>,
}

impl Log {
    pub fn record_send(&self, sent: SentAt) {
        self.send(SendRec {
            host: sent.host,
            agent: sent.agent,
            text: sent.text,
            sent_at: sent.sent_at,
            answered_at: sent.answered_at,
            disposition: sent.disposition,
            message_id: sent.message_id,
            turn_id: sent.turn_id,
            error: sent.error,
        });
    }
}

/// The target of an echo `send` command, when `text` is one.
fn command_target(text: &str) -> Option<String> {
    let mut rest = text.trim().strip_prefix("send ")?.trim();
    for _ in 0..2 {
        let (token, more) = split_token(rest)?;
        if matches!(token, "queue" | "steer" | "interrupt" | "auto" | "notify") {
            rest = more;
            continue;
        }
        break;
    }
    let (agent, more) = split_token(rest)?;
    if agent.is_empty() || more.is_empty() {
        return None;
    }
    Some(agent.to_string())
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

/// Where an acknowledged id is delivered. An echo `send` names the target
/// in the command; a direct send is already addressed to it.
fn target_of(send: &SendRec, agents: &[AgentRec]) -> (String, String) {
    if let Some(agent) = command_target(&send.text) {
        let host = agents
            .iter()
            .find(|known| known.id == agent)
            .map(|known| known.host.clone())
            .unwrap_or_else(|| send.host.clone());
        return (host, agent);
    }
    (send.host.clone(), send.agent.clone())
}
