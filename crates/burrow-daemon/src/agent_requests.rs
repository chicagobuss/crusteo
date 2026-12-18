//! Agent requests: parsing, running them through [`crate::agents`], and the
//! reply shapes Paseo uses for each.
//!
//! Requests that wait (create, send, cancel, archive, delete, refresh) run as tasks
//! and send their reply through the connection's `late` channel; the rest
//! answer at once.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use burrow_protocol::codes::rpc;
use burrow_protocol::directory::AgentSnapshot;
use burrow_protocol::envelope::{rpc_error, session};
use burrow_protocol::queue;
use burrow_provider::Image;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::warn;

use crate::agents::{self, CreateAgent, Setting};
use crate::daemon::Daemon;
use crate::git;
use crate::workspace_requests::{self, WorktreeSpec, make_worktree_workspace};
use crate::worktrees;

/// Where a request that finishes later sends its reply.
pub type Late = mpsc::UnboundedSender<Value>;

/// What the connection knows about its client that changes reply shapes.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientShape {
    pub compact_provider_snapshots: bool,
    /// Terminal restores go as replay chunks (`terminal_chunked_replay`).
    pub chunked_terminal_replay: bool,
    /// The client lets the host assign subscription ids
    /// (`owned_subscriptions`). A checkout diff it names itself is refused.
    pub owned_subscriptions: bool,
    /// The client knows the active-turn behaviours
    /// (`agent_active_turn_behaviors`, Paseo 0.17.2): without it, an agent's
    /// message queues unless it asks to interrupt.
    pub active_turn_behaviors: bool,
    /// The client reads `provider_switch` timeline items
    /// (`timeline_provider_switches`, Paseo 0.18): without it, none are sent.
    pub provider_switches: bool,
    /// The client knows the workspace status `waiting`
    /// (`workspace_waiting_status`, Paseo 0.21).
    pub waiting_status: bool,
}

/// The kinds this module answers.
pub const KINDS: &[&str] = &[
    "agent.create.request",
    "create_agent_request",
    "send_agent_message_request",
    "wait_for_finish_request",
    "agent.detach.request",
    "cancel_agent_request",
    "archive_agent_request",
    "delete_agent_request",
    "refresh_agent_request",
    "agent_permission_response",
    "clear_agent_attention",
    "update_agent_request",
    "set_agent_mode_request",
    "set_agent_model_request",
    "set_agent_thinking_request",
    "get_providers_snapshot_request",
    "refresh_providers_snapshot_request",
    "list_commands_request",
    "agent.provider.switch.request",
    queue::WITHDRAW_REQUEST,
    queue::PROMOTE_REQUEST,
];

#[derive(Debug, Deserialize)]
pub(crate) struct ImagePayload {
    data: String,
    #[serde(rename = "mimeType")]
    mime_type: String,
}

pub(crate) fn images(images: Option<Vec<ImagePayload>>) -> Vec<Image> {
    images
        .unwrap_or_default()
        .into_iter()
        .map(|i| Image {
            data: i.data,
            mime_type: i.mime_type,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentConfig {
    pub provider: String,
    pub cwd: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub mode_id: Option<String>,
    #[serde(default)]
    pub thinking_option_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// COMPAT(configEnv): `burrow run --env` before 0.3.0 sent the
    /// environment here; Paseo's place is the request's own `env`. Remove
    /// in 0.4.0.
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Create {
    request_id: String,
    config: AgentConfig,
    /// Set in the agent's environment (`paseo run --env`).
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    initial_prompt: Option<String>,
    #[serde(default)]
    client_message_id: Option<String>,
    #[serde(default)]
    images: Option<Vec<ImagePayload>>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    internal: Option<bool>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    caller_agent_id: Option<String>,
    /// The legacy form of `git: {createWorktree, createNewBranch, ...}`.
    #[serde(default)]
    worktree_name: Option<String>,
    #[serde(default)]
    git: Option<GitOptions>,
    #[serde(default)]
    worktree: Option<WorktreeTarget>,
}

/// `GitSetupOptionsSchema`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitOptions {
    #[serde(default)]
    base_branch: Option<String>,
    #[serde(default)]
    create_new_branch: Option<bool>,
    #[serde(default)]
    new_branch_name: Option<String>,
    #[serde(default)]
    create_worktree: Option<bool>,
    #[serde(default)]
    worktree_slug: Option<String>,
    #[serde(default)]
    ref_name: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    checkout_source: Option<Value>,
    #[serde(default)]
    github_pr_number: Option<u64>,
}

/// `CreateAgentWorktreeTargetSchema`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub(crate) enum WorktreeTarget {
    #[serde(rename_all = "camelCase")]
    BranchOff {
        new_branch: String,
        #[serde(default)]
        base: Option<String>,
    },
    CheckoutBranch {
        branch: String,
    },
    #[serde(rename_all = "camelCase")]
    CheckoutPr {
        pr_number: u64,
    },
}

/// `normalizeAgentCreationGitOptions`: what the git options ask for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GitIntent {
    pub base_branch: Option<String>,
    pub create_new_branch: bool,
    pub new_branch_name: Option<String>,
    pub create_worktree: bool,
    pub worktree_slug: Option<String>,
    pub ref_name: Option<String>,
    pub action: Option<String>,
    pub change_request: bool,
}

pub(crate) fn git_intent(
    git: Option<GitOptions>,
    legacy_name: Option<String>,
    target: Option<WorktreeTarget>,
) -> Result<Option<GitIntent>, String> {
    use crate::worktrees::{assert_safe_ref, slugify, validate_slug};
    if target.is_some() && git.is_some() {
        return Err("create_agent_request worktree cannot be combined with git options".into());
    }
    let from_target = target.map(|target| match target {
        WorktreeTarget::BranchOff { new_branch, base } => GitOptions {
            create_worktree: Some(true),
            create_new_branch: Some(true),
            new_branch_name: Some(new_branch),
            base_branch: base.clone(),
            action: Some("branch-off".into()),
            ref_name: base,
            ..GitOptions::default()
        },
        WorktreeTarget::CheckoutBranch { branch } => GitOptions {
            create_worktree: Some(true),
            action: Some("checkout".into()),
            ref_name: Some(branch),
            ..GitOptions::default()
        },
        WorktreeTarget::CheckoutPr { pr_number } => GitOptions {
            create_worktree: Some(true),
            action: Some("checkout".into()),
            github_pr_number: Some(pr_number),
            ..GitOptions::default()
        },
    });
    let legacy = legacy_name
        .filter(|n| !n.is_empty())
        .map(|name| GitOptions {
            create_worktree: Some(true),
            create_new_branch: Some(true),
            new_branch_name: Some(name.clone()),
            worktree_slug: Some(name),
            ..GitOptions::default()
        });
    let Some(options) = from_target.or(git).or(legacy) else {
        return Ok(None);
    };
    let trimmed = |value: Option<String>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let base_branch = trimmed(options.base_branch);
    let create_worktree = options.create_worktree == Some(true);
    let create_new_branch = options.create_new_branch == Some(true);
    let new_branch_name = options.new_branch_name.as_deref().map(slugify);
    let requested_slug = options.worktree_slug.as_deref().map(slugify);
    let worktree_slug = requested_slug.or(new_branch_name.clone());
    let ref_name = trimmed(options.ref_name);
    let change_request = options.checkout_source.is_some() || options.github_pr_number.is_some();
    if !create_worktree
        && !create_new_branch
        && base_branch.is_none()
        && ref_name.is_none()
        && options.action.is_none()
        && !change_request
    {
        return Ok(None);
    }
    if let Some(base) = &base_branch {
        assert_safe_ref(base, "base branch")?;
    }
    if create_new_branch {
        let name = new_branch_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .ok_or("New branch name is required")?;
        validate_slug(name).map_err(|error| format!("Invalid branch name: {error}"))?;
    }
    if let Some(slug) = &worktree_slug {
        validate_slug(slug).map_err(|error| format!("Invalid worktree name: {error}"))?;
    }
    Ok(Some(GitIntent {
        base_branch,
        create_new_branch,
        new_branch_name,
        create_worktree,
        worktree_slug,
        ref_name,
        action: options.action,
        change_request,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendRequest {
    request_id: String,
    agent_id: String,
    text: String,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    images: Option<Vec<ImagePayload>>,
    /// `AgentActiveTurnBehaviorSchema`: anything else does not validate.
    #[serde(default)]
    active_turn_behavior: Option<ActiveTurnBehavior>,
    /// The agent sending it, when one is (Paseo 0.12's provenance).
    #[serde(default)]
    source_agent_id: Option<String>,
    /// The host that agent is on, when not this one (Paseo 0.13).
    #[serde(default)]
    source_agent_server_id: Option<String>,
    /// Burrow's own: a sender outside Burrow, by name (`burrow send
    /// --from`). Shown as a message from it; `sourceAgentId` wins.
    #[serde(default)]
    source_name: Option<String>,
    /// Paseo 0.13: the mode to switch the agent to before the prompt.
    #[serde(default)]
    session_mode: Option<String>,
}

/// `AgentActiveTurnBehaviorSchema` (`messages.ts:1472` at v0.19.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ActiveTurnBehavior {
    Interrupt,
    Steer,
    Queue,
}

impl ActiveTurnBehavior {
    fn name(self) -> &'static str {
        match self {
            ActiveTurnBehavior::Interrupt => "interrupt",
            ActiveTurnBehavior::Steer => "steer",
            ActiveTurnBehavior::Queue => "queue",
        }
    }
}

/// The behaviour an agent's message gets from a client that does not say
/// it knows the behaviours (`agent_active_turn_behaviors`): Paseo's CLIs
/// and hosts before 0.17.2 sent `steer` for every agent's message, meaning
/// "wait for the turn to end", so only an interrupt stays one
/// (`agentSenderBehavior`, `session.ts:9913-9921` at v0.19.1,
/// `COMPAT(agentActiveTurnBehaviors)`).
fn older_agent_sender(requested: Option<ActiveTurnBehavior>) -> &'static str {
    match requested {
        Some(ActiveTurnBehavior::Interrupt) => "interrupt",
        _ => "queue",
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitRequest {
    request_id: String,
    agent_id: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Burrow's: the turn to wait for (a send's `turnId`), not whichever
    /// runs when this one ends.
    #[serde(default)]
    turn_id: Option<String>,
    /// Burrow's: a queued prompt, whose own turn is the one to wait for.
    #[serde(default)]
    message_id: Option<String>,
}

/// `wait_for_finish_request`; with a `turnId`, the finish of that turn;
/// with a prompt's `messageId`, of the turn that prompt is in, not of the
/// one it waited behind, and `error` when the prompt got no turn and will
/// get none (its agent was deleted or Burrow restarted first, or the
/// prompt could not be sent; a prompt outlives its agent's CLI). Paseo's statuses have no word for that, so it
/// is `error`, with no `lastMessage` and no `turnId`. A prompt a Stop holds
/// keeps the wait pending, until the agent's next prompt carries it.
async fn wait_for(daemon: &Arc<Daemon>, request: &WaitRequest) -> Value {
    let Some(message_id) = request.message_id.as_deref() else {
        let turn = request.turn_id.as_deref();
        return agents::wait_for_turn(daemon, &request.agent_id, turn, request.timeout_ms).await;
    };
    let agent_id = daemon
        .read(|store| store.find_agent(&request.agent_id).map(|a| a.id.clone()))
        .unwrap_or_else(|| request.agent_id.clone());
    let (waited, left) =
        agents::wait_bound_within(daemon, &agent_id, message_id, request.timeout_ms).await;
    match waited {
        agents::Waited::Bound { turn } => {
            agents::wait_for_turn(daemon, &agent_id, turn.as_deref(), left).await
        }
        agents::Waited::TimedOut => {
            let agent = daemon.read(|store| store.agent(&agent_id).cloned());
            json!({"status": "timeout", "final": agent, "error": null, "lastMessage": null,
                   "turnId": null})
        }
        agents::Waited::Ended { error } => {
            let agent = daemon.read(|store| store.agent(&agent_id).cloned());
            json!({"status": "error", "final": agent, "lastMessage": null, "turnId": null,
                   "error": error})
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentRequest {
    #[serde(default)]
    request_id: Option<String>,
    agent_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionResponse {
    agent_id: String,
    /// The permission id, not an RPC id.
    request_id: String,
    response: Value,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClearAttention {
    #[serde(default)]
    request_id: Option<String>,
    agent_id: OneOrMany,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAgent {
    request_id: String,
    agent_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetMode {
    request_id: String,
    agent_id: String,
    mode_id: String,
    /// Paseo 0.19: the provider the change is meant for.
    #[serde(default)]
    expected_provider: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetModel {
    request_id: String,
    agent_id: String,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    expected_provider: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetThinking {
    request_id: String,
    agent_id: String,
    #[serde(default)]
    thinking_option_id: Option<String>,
    #[serde(default)]
    expected_provider: Option<String>,
}

/// `agent.provider.switch.request` (`AgentProviderSwitchRequestSchema`,
/// `messages.ts:2500-2516` at v0.19.1). An uploaded image among its
/// attachments goes with its images; other attachments are not Burrow's
/// (as for a send): they are taken and left out.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchRequest {
    request_id: String,
    agent_id: String,
    provider: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode_id: Option<String>,
    #[serde(default)]
    thinking_option_id: Option<String>,
    #[serde(default)]
    provider_options: Option<serde_json::Map<String, Value>>,
    text: String,
    message_id: String,
    #[serde(default)]
    images: Option<Vec<ImagePayload>>,
    #[serde(default)]
    attachments: Option<Vec<Value>>,
    /// Only `"queue"` validates.
    #[serde(default)]
    active_turn_behavior: Option<String>,
    /// The settings sent as `null` ([`agents::Switch::nulls`]).
    #[serde(skip)]
    nulls: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshProviders {
    request_id: String,
    #[serde(default)]
    providers: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plain {
    request_id: String,
    #[serde(default)]
    agent_id: Option<String>,
}

/// A taken send's `send_agent_message_response` payload: Paseo's fields,
/// with the receipt of a prompt admitted to the queue (`messageId`,
/// `activeTurnBehavior`, `guidance`; `send_agent_message_response`,
/// `session.ts:10294-10310` at v0.19.1), and Burrow's own beyond them:
/// `disposition` (`queued`, or for a person's steer or interrupt what
/// became of it), `messageId` for any prompt, and `turnId` once it has its
/// turn. A queued prompt is answered at admission, with its receipt.
fn send_reply(request_id: &str, sent: agents::Delivered) -> Value {
    let mut payload = json!({"requestId": request_id, "agentId": sent.agent_id,
        "accepted": true, "error": null, "disposition": sent.delivery.name(),
        "messageId": sent.message_id});
    if sent.delivery == agents::Delivery::Queued {
        payload["deliveryStatus"] = "queued".into();
    }
    if let Some(receipt) = sent.receipt {
        payload["activeTurnBehavior"] = receipt.behavior.into();
        payload["guidance"] = receipt.guidance.into();
    }
    if let Some(turn) = sent.turn_id {
        payload["turnId"] = turn.into();
    }
    payload
}

/// `agent.provider.switch.response`'s payload for a switch request, as
/// Paseo answers one (`session.ts:9924-10112` at v0.19.1): accepted, with
/// the agent as it is then, once the first turn on the new provider has
/// started; `deliveryStatus: "queued"` and the `messageId` when it waits in
/// the queue (asked to, or behind prompts for the provider it leaves); a
/// retry of a switch that went is accepted again. A switch that failed is
/// not accepted, with the error, and with the agent when the chat moved
/// nonetheless (its first turn did not start: Paseo's
/// `AgentProviderSwitchStartError`).
async fn switch_provider(daemon: &Arc<Daemon>, request: SwitchRequest) -> Value {
    let refused = |agent_id: &str, error: String| {
        json!({"requestId": request.request_id, "agentId": agent_id,
               "accepted": false, "error": error})
    };
    let found = daemon.read(|store| store.find_agent(&request.agent_id).map(|a| a.id.clone()));
    let Some(agent_id) = found else {
        let error = format!("Agent not found: {}", request.agent_id);
        return refused(&request.agent_id, error);
    };
    agents::until_provider_of(daemon, &agent_id).await;
    let switch = agents::Switch {
        provider: request.provider.clone(),
        model: request.model.clone(),
        mode_id: request.mode_id.clone(),
        thinking_option_id: request.thinking_option_id.clone(),
        provider_options: request.provider_options.clone().map(Value::Object),
        nulls: request.nulls.clone(),
    };
    let provider_of = || daemon.read(|store| store.agent(&agent_id).map(|a| a.provider.clone()));
    let before = provider_of();
    let queue = request.active_turn_behavior.is_some();
    let (text, id) = (&request.text, request.message_id.clone());
    // Inline images first, then uploaded ones (`resolveAgentPrompt`,
    // `prompt-attachments.ts:59-117`; Codex's M7 review 25).
    let inline = (request.images.iter().flatten()).map(|image| Image {
        data: image.data.clone(),
        mime_type: image.mime_type.clone(),
    });
    let mut images: Vec<Image> = inline.collect();
    let uploaded: Vec<Value> = (request.attachments.iter().flatten())
        .filter(|a| a["type"] == "uploaded_file" && a["role"] == "image")
        .cloned()
        .collect();
    if !uploaded.is_empty() {
        let reader = daemon.clone();
        let read = tokio::task::spawn_blocking(move || {
            let read = uploaded.iter().map(|a| reader.attachments.uploaded(a));
            read.collect::<Result<Vec<_>, String>>()
        });
        match read.await.unwrap_or_else(|error| Err(error.to_string())) {
            Ok(read) => images.extend(read),
            Err(error) => return refused(&agent_id, error),
        }
    }
    let sent = agents::send_switch(daemon, &agent_id, text, id, images, &switch, queue).await;
    // Left out for an agent gone by now: Paseo's `agent` is optional, not
    // nullable (`messages.ts:5951`; Gemini's M7 review 16).
    let agent = daemon.read(|store| store.agent(&agent_id).cloned());
    let agent = agent.and_then(|agent| serde_json::to_value(agent).ok());
    match sent {
        Ok(sent) => {
            let mut payload = json!({"requestId": request.request_id, "agentId": agent_id,
                                     "accepted": true, "error": null});
            if let Some(agent) = agent {
                payload["agent"] = agent;
            }
            if sent.delivery == agents::Delivery::Queued {
                payload["deliveryStatus"] = "queued".into();
                payload["messageId"] = sent.message_id.into();
            }
            payload
        }
        Err(error) => {
            let mut payload = refused(&agent_id, error);
            // The chat moved, or this request's first turn went to the
            // provider and did not start there (a committed switch retried,
            // Paseo's `AgentProviderSwitchStartError`; Codex's M7b review 23).
            let moved = before.as_deref() != Some(switch.provider.as_str())
                && provider_of().as_deref() == Some(switch.provider.as_str());
            let sent = agents::switch_sent(daemon, &agent_id, &request.message_id);
            let agent = agent.filter(|_| moved || sent);
            if let Some(agent) = agent {
                payload["agent"] = agent;
            }
            payload
        }
    }
}

/// `agent.queue.withdraw.request`: the message taken out, or why not
/// (`not_found`, `already_dispatching`); an unknown agent is the `error`.
async fn withdraw(
    daemon: &Arc<Daemon>,
    request: queue::WithdrawRequest,
) -> queue::WithdrawResponse {
    let queue::WithdrawRequest {
        request_id,
        agent_id,
        message_id,
    } = request;
    let withdrawn = agents::withdraw_queued(daemon, &agent_id, &message_id).await;
    let (item, reason, error) = match withdrawn {
        Ok((_, Ok(item))) => (Some(item), None, None),
        Ok((_, Err(reason))) => (None, Some(reason), None),
        Err(error) => (None, None, Some(error)),
    };
    queue::WithdrawResponse {
        request_id,
        agent_id,
        message_id,
        withdrawn: item.is_some(),
        item,
        reason,
        error,
    }
}

/// `agent.queue.promote.request`: whether the message, and everything
/// before it, was sent now, or why not.
async fn promote(daemon: &Arc<Daemon>, request: queue::PromoteRequest) -> queue::PromoteResponse {
    let queue::PromoteRequest {
        request_id,
        agent_id,
        message_id,
        active_turn_behavior,
    } = request;
    let promoted =
        agents::promote_queued(daemon, &agent_id, &message_id, active_turn_behavior).await;
    let (promoted, reason, error) = match promoted {
        Ok((_, Ok(()))) => (true, None, None),
        Ok((_, Err(reason))) => (false, Some(reason), None),
        Err(error) => (false, None, Some(error)),
    };
    queue::PromoteResponse {
        request_id,
        agent_id,
        message_id,
        promoted,
        reason,
        error,
    }
}

/// `None`: the message did not validate.
pub fn handle(
    daemon: &Arc<Daemon>,
    kind: &str,
    message: &Value,
    shape: ClientShape,
    late: &Late,
) -> Option<Vec<Value>> {
    fn parse<T: for<'de> Deserialize<'de>>(message: &Value) -> Option<T> {
        T::deserialize(message).ok()
    }
    let spawn =
        |future: std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send>>| {
            let late = late.clone();
            tokio::spawn(async move {
                for frame in future.await {
                    let _ = late.send(frame);
                }
            });
            Some(Vec::new())
        };
    let daemon = daemon.clone();
    match kind {
        "agent.create.request" | "create_agent_request" => {
            let request: Create = parse(message)?;
            let legacy = kind == "create_agent_request";
            spawn(Box::pin(
                async move { create(&daemon, request, legacy).await },
            ))
        }
        "send_agent_message_request" => {
            let request: SendRequest = parse(message)?;
            spawn(Box::pin(async move {
                // As Paseo 0.18: a mode the agent cannot take fails the
                // send, and one it can is the agent's when the prompt's
                // turn begins, not while the prompt waits behind another.
                // A queued message is answered at admission, with its
                // receipt, as Paseo 0.19.1 answers every client
                // (`session.ts:10277-10310`).
                let agent_sender =
                    (request.source_agent_id.as_deref()).filter(|s| !s.trim().is_empty());
                let requested = request.active_turn_behavior;
                let from_agent = agent_sender.is_some() || request.source_name.is_some();
                let behavior = match (from_agent, shape.active_turn_behaviors) {
                    (true, false) => Some(older_agent_sender(requested)),
                    _ => requested.map(ActiveTurnBehavior::name),
                };
                let asks = agents::Asks {
                    behavior,
                    mode: request.session_mode.as_deref(),
                    at_admission: true,
                    source_server: (request.source_agent_server_id.as_deref())
                        .filter(|_| agent_sender.is_some()),
                    wanted: None,
                    switch: None,
                };
                let result = match (agent_sender, request.source_name.as_deref()) {
                    (None, Some(name)) => {
                        agents::send_from_outside(
                            &daemon,
                            &request.agent_id,
                            &request.text,
                            request.message_id,
                            images(request.images),
                            asks,
                            name,
                        )
                        .await
                    }
                    _ => {
                        agents::send(
                            &daemon,
                            &request.agent_id,
                            &request.text,
                            request.message_id,
                            images(request.images),
                            asks,
                            agent_sender,
                        )
                        .await
                    }
                };
                let payload = match result {
                    Ok(sent) => send_reply(&request.request_id, sent),
                    Err(error) => json!({"requestId": request.request_id,
                        "agentId": request.agent_id, "accepted": false, "error": error}),
                };
                vec![session("send_agent_message_response", payload)]
            }))
        }
        // Paseo 0.19.1's queue track: Cancel and Send now. Answered once the
        // queue is saved, after the update it causes (`session.ts:9639-9720`).
        queue::WITHDRAW_REQUEST => {
            let request: queue::WithdrawRequest = parse(message)?;
            spawn(Box::pin(async move {
                let response = withdraw(&daemon, request).await;
                vec![session(queue::WITHDRAW_RESPONSE, response)]
            }))
        }
        queue::PROMOTE_REQUEST => {
            let request: queue::PromoteRequest = parse(message)?;
            spawn(Box::pin(async move {
                let response = promote(&daemon, request).await;
                vec![session(queue::PROMOTE_RESPONSE, response)]
            }))
        }
        // `paseo send`, `paseo run` and `paseo wait` wait with it.
        "wait_for_finish_request" => {
            let request: WaitRequest = parse(message)?;
            spawn(Box::pin(async move {
                let mut payload = wait_for(&daemon, &request).await;
                payload["requestId"] = request.request_id.into();
                vec![session("wait_for_finish_response", payload)]
            }))
        }
        "agent.detach.request" => {
            let request: AgentRequest = parse(message)?;
            let (agent_id, error) = match agents::detach(&daemon, &request.agent_id) {
                Ok(id) => (id, Value::Null),
                Err(error) => (request.agent_id, error.into()),
            };
            Some(vec![session(
                "agent.detach.response",
                json!({"requestId": request.request_id, "agentId": agent_id,
                       "accepted": error.is_null(), "error": error}),
            )])
        }
        "cancel_agent_request" => {
            let request: AgentRequest = parse(message)?;
            spawn(Box::pin(async move {
                let result = agents::cancel(&daemon, &request.agent_id).await;
                let Some(request_id) = request.request_id else {
                    return Vec::new();
                };
                let (agent, error) = match result {
                    Ok(agent) => (
                        serde_json::to_value(agent).unwrap_or(Value::Null),
                        Value::Null,
                    ),
                    Err(error) => (Value::Null, error.into()),
                };
                vec![session(
                    "cancel_agent_response",
                    json!({"requestId": request_id, "agentId": request.agent_id,
                           "agent": agent, "error": error}),
                )]
            }))
        }
        "archive_agent_request" => {
            let request: AgentRequest = parse(message)?;
            let request_id = request.request_id.clone()?;
            spawn(Box::pin(async move {
                match agents::archive(&daemon, &request.agent_id).await {
                    Ok(archived_at) => vec![session(
                        "agent_archived",
                        json!({"agentId": request.agent_id, "archivedAt": archived_at,
                               "requestId": request_id}),
                    )],
                    Err(error) => vec![rpc_error(
                        &request_id,
                        Some("archive_agent_request"),
                        &format!("Request failed: {error}"),
                        rpc::HANDLER_ERROR,
                    )],
                }
            }))
        }
        "delete_agent_request" => {
            let request: Plain = parse(message)?;
            let agent_id = request.agent_id?;
            spawn(Box::pin(async move {
                // The exact id only: nothing destructive by prefix or title.
                agents::delete(&daemon, &agent_id).await;
                vec![session(
                    "agent_deleted",
                    json!({"agentId": agent_id, "requestId": request.request_id}),
                )]
            }))
        }
        "refresh_agent_request" => {
            let request: AgentRequest = parse(message)?;
            spawn(Box::pin(async move {
                let result = agents::refresh(&daemon, &request.agent_id).await;
                let Some(request_id) = request.request_id else {
                    return Vec::new();
                };
                match result {
                    Ok(size) => vec![session(
                        "status",
                        json!({"status": "agent_refreshed", "agentId": request.agent_id,
                               "requestId": request_id, "timelineSize": size}),
                    )],
                    Err(error) => vec![rpc_error(
                        &request_id,
                        Some("refresh_agent_request"),
                        &error,
                        "agent_refresh_failed",
                    )],
                }
            }))
        }
        "agent_permission_response" => {
            let request: PermissionResponse = parse(message)?;
            // Through the late channel: the reply follows the resolution
            // events it caused, as in Paseo.
            let frames = match agents::respond_permission(
                &daemon,
                &request.agent_id,
                &request.request_id,
                request.response,
            ) {
                Ok(resolution) => vec![session(
                    "agent_permission_resolved",
                    json!({"agentId": request.agent_id, "requestId": request.request_id,
                               "resolution": resolution}),
                )],
                Err(error) => vec![rpc_error(
                    &request.request_id,
                    Some("agent_permission_response"),
                    &format!("Request failed: {error}"),
                    rpc::HANDLER_ERROR,
                )],
            };
            spawn(Box::pin(async move { frames }))
        }
        "clear_agent_attention" => {
            let request: ClearAttention = parse(message)?;
            let (ids, echo) = match request.agent_id {
                OneOrMany::One(id) => (vec![id.clone()], Value::String(id)),
                OneOrMany::Many(ids) => (ids.clone(), json!(ids)),
            };
            let agents = agents::clear_attention(&daemon, &ids);
            Some(match request.request_id {
                Some(request_id) => vec![session(
                    "clear_agent_attention_response",
                    json!({"requestId": request_id, "agentId": echo, "agents": agents}),
                )],
                None => Vec::new(),
            })
        }
        "update_agent_request" => {
            let request: UpdateAgent = parse(message)?;
            let result =
                agents::rename_and_label(&daemon, &request.agent_id, request.name, request.labels);
            Some(vec![accepted_reply(
                "update_agent_response",
                &request.request_id,
                &request.agent_id,
                result,
                false,
            )])
        }
        "set_agent_mode_request" => {
            let request: SetMode = parse(message)?;
            let change = Change {
                reply: "set_agent_mode_response",
                request_id: request.request_id,
                agent_id: request.agent_id,
                setting: Setting::Mode(request.mode_id),
                with_notice: true,
                expected_provider: request.expected_provider,
            };
            change.answer(daemon, spawn)
        }
        "set_agent_model_request" => {
            let request: SetModel = parse(message)?;
            let change = Change {
                reply: "set_agent_model_response",
                request_id: request.request_id,
                agent_id: request.agent_id,
                setting: Setting::Model(request.model_id),
                with_notice: false,
                expected_provider: request.expected_provider,
            };
            change.answer(daemon, spawn)
        }
        "set_agent_thinking_request" => {
            let request: SetThinking = parse(message)?;
            let change = Change {
                reply: "set_agent_thinking_response",
                request_id: request.request_id,
                agent_id: request.agent_id,
                setting: Setting::Thinking(request.thinking_option_id),
                with_notice: true,
                expected_provider: request.expected_provider,
            };
            change.answer(daemon, spawn)
        }
        // Paseo 0.19's provider switch (`session.ts:9924-10112` at v0.19.1).
        "agent.provider.switch.request" => {
            let mut request: SwitchRequest = parse(message)?;
            // `providerOptions` is an object or absent in Paseo's queue
            // (`messages.ts:1481`): a `null` is not kept (Codex's M7b
            // review 23).
            let settings = ["model", "modeId", "thinkingOptionId"];
            request.nulls = (settings.into_iter())
                .filter(|key| message.get(*key).is_some_and(Value::is_null))
                .map(str::to_string)
                .collect();
            let queue = request.active_turn_behavior.as_deref();
            if request.message_id.is_empty() || queue.is_some_and(|b| b != "queue") {
                return None;
            }
            spawn(Box::pin(async move {
                let payload = switch_provider(&daemon, request).await;
                vec![session("agent.provider.switch.response", payload)]
            }))
        }
        "get_providers_snapshot_request" => {
            let request: Plain = parse(message)?;
            let mut payload = agents::providers_snapshot(&daemon, shape.compact_provider_snapshots);
            payload["requestId"] = request.request_id.into();
            Some(vec![session("get_providers_snapshot_response", payload)])
        }
        // Acknowledged at once; the snapshot follows as a
        // `providers_snapshot_update` once the probes are done, as in Paseo.
        "refresh_providers_snapshot_request" => {
            let request: RefreshProviders = parse(message)?;
            let daemon = daemon.clone();
            tokio::spawn(async move {
                crate::discovery::refresh(&daemon, request.providers.as_deref()).await;
            });
            Some(vec![session(
                "refresh_providers_snapshot_response",
                json!({"requestId": request.request_id, "acknowledged": true}),
            )])
        }
        "list_commands_request" => {
            let request: Plain = parse(message)?;
            Some(vec![session(
                "list_commands_response",
                json!({"requestId": request.request_id, "agentId": request.agent_id,
                       "commands": [], "error": null}),
            )])
        }
        _ => None,
    }
}

/// A mode, model or thinking change and how it is answered.
struct Change {
    reply: &'static str,
    request_id: String,
    agent_id: String,
    setting: Setting,
    with_notice: bool,
    /// The provider the change is meant for (`expectedProvider`).
    expected_provider: Option<String>,
}

impl Change {
    /// Answered once the agent's provider is offered (the providers may
    /// still be looked for at startup), and once a provider switch under
    /// way lets it ([`agents::configure`]).
    fn answer(
        self,
        daemon: Arc<Daemon>,
        spawn: impl FnOnce(
            std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send>>,
        ) -> Option<Vec<Value>>,
    ) -> Option<Vec<Value>> {
        spawn(Box::pin(async move {
            agents::until_provider_of(&daemon, &self.agent_id).await;
            let expected = self.expected_provider.as_deref();
            let (agent, setting) = (&self.agent_id, self.setting);
            let result = agents::configure(&daemon, agent, setting, expected).await;
            let (reply, notice, id) = (self.reply, self.with_notice, &self.request_id);
            vec![accepted_reply(reply, id, agent, result, notice)]
        }))
    }
}

fn accepted_reply(
    kind: &str,
    request_id: &str,
    agent_id: &str,
    result: Result<String, String>,
    with_notice: bool,
) -> Value {
    let (agent_id, error) = match result {
        Ok(id) => (id, Value::Null),
        Err(error) => (agent_id.to_string(), Value::String(error)),
    };
    let mut payload = json!({"requestId": request_id, "agentId": agent_id,
                             "accepted": error.is_null(), "error": error});
    if with_notice {
        payload["notice"] = Value::Null;
    }
    session(kind, payload)
}

async fn create(daemon: &Arc<Daemon>, request: Create, legacy: bool) -> Vec<Value> {
    let request_id = request.request_id.clone();
    let idempotency_key = request.idempotency_key.clone();
    let result = create_with_git(daemon, request).await;
    if legacy {
        return vec![match result {
            Ok(agent) => session(
                "status",
                json!({"status": "agent_created", "agentId": agent.id,
                       "requestId": request_id, "agent": agent}),
            ),
            Err(error) => session(
                "status",
                json!({"status": "agent_create_failed", "requestId": request_id,
                       "error": error}),
            ),
        }];
    }
    vec![match result {
        Ok(agent) => {
            let key = idempotency_key.unwrap_or_else(|| request_id.clone());
            session(
                "agent.create.response",
                json!({
                    "requestId": request_id, "agent": agent, "error": null,
                    "creation": {
                        "kind": "agent", "idempotencyKey": key, "revision": 3,
                        "phase": "completed", "error": null,
                        "workspaceId": agent.workspace_id, "agentId": agent.id, "agent": agent,
                    },
                }),
            )
        }
        Err(error) => session(
            "agent.create.response",
            json!({"requestId": request_id, "agent": null, "error": error}),
        ),
    }]
}

/// `createSessionAgent`: the refusals, then the git options (a new worktree
/// and workspace, or a branch made or switched to in place), then the agent.
/// A worktree made for an agent that then could not start is archived again.
async fn create_with_git(daemon: &Arc<Daemon>, request: Create) -> Result<AgentSnapshot, String> {
    if request.internal == Some(true) {
        return Err(
            "Public internal agents were removed; create a background workspace instead.".into(),
        );
    }
    let has_git =
        request.git.is_some() || request.worktree.is_some() || request.worktree_name.is_some();
    let intent = git_intent(request.git, request.worktree_name, request.worktree.clone())?;
    let creates_worktree = intent.as_ref().is_some_and(|i| i.create_worktree);
    if request.background.is_some()
        && (request.workspace_id.is_some()
            || (request.caller_agent_id.is_some() && !creates_worktree))
    {
        return Err(
            "background is workspace creation intent; configure the selected workspace at creation."
                .into(),
        );
    }
    let mut cwd = git::resolve(Path::new(&git::expand_tilde(&request.config.cwd)))
        .to_string_lossy()
        .into_owned();
    let needs_directory =
        has_git || (request.workspace_id.is_none() && request.caller_agent_id.is_none());
    if needs_directory && !Path::new(&cwd).is_dir() {
        return Err(format!(
            "Working directory does not exist or is not a directory: {cwd}"
        ));
    }
    let mut workspace_id = request.workspace_id.clone();
    let mut worktree = None;
    if let Some(intent) = intent {
        if intent.create_worktree {
            let caller_workspace = match &request.caller_agent_id {
                Some(id) => daemon
                    .read(|store| store.agents.get(id).map(|a| a.workspace_id.clone()))
                    .ok_or_else(|| format!("Caller agent {id} not found"))?,
                None => None,
            };
            let spec = WorktreeSpec {
                cwd: cwd.clone(),
                worktree_slug: intent.worktree_slug,
                action: intent.action,
                ref_name: intent.ref_name,
                change_request: intent.change_request,
                base_branch: intent.base_branch,
                first_prompt: request.initial_prompt.clone(),
                background: request.background,
                caller_workspace_id: caller_workspace,
                ..WorktreeSpec::default()
            };
            let made = make_worktree_workspace(daemon, spec)
                .await
                .map_err(|error| error.message)?;
            cwd = made.workspace_cwd.clone();
            workspace_id = Some(made.workspace_id.clone());
            // A `worktree` target sets the worktree up as a workspace does;
            // the other forms report it on the agent's timeline.
            if request.worktree.is_some() {
                workspace_requests::start_workspace_setup(daemon, &made);
            }
            worktree = Some((made, request.worktree.is_none()));
        } else {
            let (dir, intent) = (PathBuf::from(&cwd), intent.clone());
            tokio::task::spawn_blocking(move || {
                if intent.create_new_branch {
                    let base = match intent.base_branch {
                        Some(base) => base,
                        None => worktrees::require_default_branch(&dir)?,
                    };
                    let name = intent.new_branch_name.unwrap_or_default();
                    worktrees::create_branch(&dir, &base, &name)
                } else if let Some(base) = intent.base_branch {
                    worktrees::checkout_existing(&dir, &base)
                } else {
                    Ok(())
                }
            })
            .await
            .map_err(|err| err.to_string())??;
        }
    }
    let created = agents::create(
        daemon,
        CreateAgent {
            provider: request.config.provider,
            cwd,
            model: request.config.model,
            mode_id: request.config.mode_id,
            thinking_option_id: request.config.thinking_option_id,
            title: request.config.title,
            workspace_id,
            labels: request.labels.unwrap_or_default(),
            initial_prompt: request.initial_prompt,
            client_message_id: request.client_message_id,
            images: images(request.images),
            system_prompt: request.config.system_prompt,
            env: request.env.or(request.config.env).unwrap_or_default(),
            background: request.background == Some(true),
            agent_id: request.agent_id,
            caller_agent_id: request.caller_agent_id,
            mode_from_caller: false,
            unattended: false,
        },
    )
    .await;
    match (created, worktree) {
        (Ok(agent), Some((made, on_timeline))) => {
            if on_timeline {
                workspace_requests::start_agent_setup(daemon, &made, &agent.id);
            }
            Ok(agent)
        }
        (Ok(agent), None) => Ok(agent),
        (Err(error), Some((made, _))) => {
            if let Err(cleanup) =
                workspace_requests::archive_workspace(daemon, &made.workspace_id, false).await
            {
                warn!(%cleanup, "the worktree made for a failed agent was not cleaned up");
            }
            Err(error)
        }
        (Err(error), None) => Err(error),
    }
}
