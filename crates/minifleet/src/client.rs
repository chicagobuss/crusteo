//! One client per host, all of them through Reef's relay
//! (`ws://<reef>/daemon/<host>/ws`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use paseo_client::{Client, ConnState, Event};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::rows::Row;

/// Long enough for an echo `slow` turn (30 s) and the quiet window around it.
const RPC_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub struct Fleet {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    hosts: BTreeMap<String, Link>,
}

struct Link {
    client: Client,
    _drain: JoinHandle<()>,
}

/// A `send_agent_message_request`.
pub struct Outbound {
    pub agent: String,
    pub text: String,
    pub message_id: Option<String>,
    pub source_agent: Option<String>,
    pub behavior: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub accepted: bool,
    pub disposition: String,
    pub message_id: String,
    pub turn_id: Option<String>,
    pub error: Option<String>,
}

impl Fleet {
    pub async fn connect(config: Config) -> Result<Self, String> {
        if config.hosts.is_empty() {
            return Err("no hosts".into());
        }
        let mut hosts = BTreeMap::new();
        for name in config.names() {
            let name = name.to_string();
            hosts.insert(name.clone(), connect_host(&config, &name).await?);
        }
        Ok(Self {
            inner: Arc::new(Inner { config, hosts }),
        })
    }

    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    pub fn names(&self) -> Vec<&str> {
        self.inner.config.names()
    }

    pub async fn create_echo(&self, host: &str, title: &str) -> Result<String, String> {
        let cwd = self.inner.config.cwd_of(host).to_string();
        let reply = self
            .rpc(
                host,
                json!({
                    "type": "agent.create.request",
                    "labels": {},
                    "config": {"provider": "echo", "cwd": cwd, "title": title}
                }),
            )
            .await?;
        reply["agent"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("create on {host} gave no agent: {reply}"))
    }

    pub async fn send(&self, host: &str, outbound: Outbound) -> Result<Receipt, String> {
        let mut message = json!({
            "type": "send_agent_message_request",
            "agentId": outbound.agent,
            "text": outbound.text,
        });
        if let Some(id) = outbound.message_id {
            message["messageId"] = id.into();
        }
        if let Some(source) = outbound.source_agent {
            message["sourceAgentId"] = source.into();
        }
        if let Some(behavior) = outbound.behavior {
            message["activeTurnBehavior"] = behavior.into();
        }
        let reply = self.rpc(host, message).await?;
        Ok(Receipt {
            accepted: reply["accepted"] == true,
            disposition: reply["disposition"].as_str().unwrap_or("").to_string(),
            message_id: reply["messageId"].as_str().unwrap_or("").to_string(),
            turn_id: reply["turnId"].as_str().map(str::to_string),
            error: reply["error"].as_str().map(str::to_string),
        })
    }

    pub async fn cancel(&self, host: &str, agent: &str) -> Result<Value, String> {
        self.rpc(
            host,
            json!({"type": "cancel_agent_request", "agentId": agent}),
        )
        .await
    }

    pub async fn timeline(&self, host: &str, agent: &str) -> Result<Vec<Value>, String> {
        let page = self
            .rpc(
                host,
                json!({
                    "type": "fetch_agent_timeline_request",
                    "agentId": agent,
                    "direction": "tail",
                    "limit": 0,
                    "projection": "canonical"
                }),
            )
            .await?;
        if let Some(error) = page["error"].as_str() {
            return Err(error.to_string());
        }
        Ok(page["entries"].as_array().cloned().unwrap_or_default())
    }

    pub async fn rows(&self, host: &str, agent: &str) -> Result<Vec<Row>, String> {
        Ok(crate::rows::rows(&self.timeline(host, agent).await?))
    }

    pub async fn agent(&self, host: &str, agent: &str) -> Result<Value, String> {
        let reply = self
            .rpc(
                host,
                json!({"type": "fetch_agent_request", "agentId": agent}),
            )
            .await?;
        Ok(reply["agent"].clone())
    }

    pub async fn list_agents(&self, host: &str) -> Result<Vec<Value>, String> {
        let reply = self
            .rpc(
                host,
                json!({"type": "fetch_agents_request", "page": {"limit": 500}}),
            )
            .await?;
        Ok(reply["entries"]
            .as_array()
            .map(|entries| entries.iter().map(|entry| entry["agent"].clone()).collect())
            .unwrap_or_default())
    }

    pub async fn status(&self, host: &str) -> Result<Value, String> {
        self.rpc(host, json!({"type": "daemon.get_status.request"}))
            .await
    }

    /// Polls until the host answers `daemon.get_status` again.
    pub async fn until_up(&self, host: &str, timeout: Duration) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last = String::from("no answer");
        while tokio::time::Instant::now() < deadline {
            match self.status(host).await {
                Ok(status) => return Ok(status),
                Err(error) => last = error,
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(format!("{host} did not come back: {last}"))
    }

    pub async fn wait_turn(
        &self,
        host: &str,
        agent: &str,
        turn: &str,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.rpc(
            host,
            json!({
                "type": "wait_for_finish_request",
                "agentId": agent,
                "turnId": turn,
                "timeoutMs": timeout_ms
            }),
        )
        .await
    }

    pub async fn wait_message(
        &self,
        host: &str,
        agent: &str,
        message_id: &str,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.rpc(
            host,
            json!({
                "type": "wait_for_finish_request",
                "agentId": agent,
                "messageId": message_id,
                "timeoutMs": timeout_ms
            }),
        )
        .await
    }

    pub async fn delete(&self, host: &str, agent: &str) -> Result<(), String> {
        self.rpc(
            host,
            json!({"type": "delete_agent_request", "agentId": agent}),
        )
        .await
        .map(|_| ())
    }

    /// Runs `hook` (`restart`, `stop`, `start`) as a shell command, unchanged.
    pub async fn hook(&self, host: &str, hook: &str) -> Result<(), String> {
        let command = self
            .inner
            .config
            .hook(host, hook)
            .ok_or_else(|| format!("{host} has no {hook} hook"))?
            .to_string();
        let output = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .output()
            .await
            .map_err(|error| format!("{hook} on {host} did not start: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let clipped: String = stderr.chars().take(400).collect();
        Err(format!(
            "{hook} on {host} exited {}: {clipped}",
            output.status
        ))
    }

    async fn rpc(&self, host: &str, message: Value) -> Result<Value, String> {
        let link = self
            .inner
            .hosts
            .get(host)
            .ok_or_else(|| format!("no host {host}"))?;
        link.client
            .request_with_timeout(message, RPC_TIMEOUT)
            .await
            .map_err(|error| format!("{host}: {error}"))
    }
}

async fn connect_host(config: &Config, name: &str) -> Result<Link, String> {
    let mut client_config = paseo_client::Config::new(
        relay_url(&config.reef, name),
        paseo_client::generate_client_id(),
    );
    client_config.relayed = true;
    if let Some(token) = &config.token {
        client_config.bearer = Some(token.clone());
    }
    let client = Client::connect(client_config);
    let events = client.events();
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            match events.recv().await {
                Ok(Event::State(ConnState::Connected(_))) => return Ok(()),
                Ok(Event::State(ConnState::Disconnected { .. })) => {}
                Ok(_) => {}
                Err(_) => return Err(format!("{name} closed the connection")),
            }
        }
    })
    .await
    .map_err(|_| format!("{name} did not connect through the reef"))??;
    let drain = tokio::spawn(async move { while events.recv().await.is_ok() {} });
    Ok(Link {
        client,
        _drain: drain,
    })
}

/// `http://reef:port` and a host name become the relay WebSocket.
fn relay_url(reef: &str, host: &str) -> String {
    let base = reef.trim().trim_end_matches('/');
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws}/daemon/{}/ws", encode_path(host))
}

fn encode_path(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
