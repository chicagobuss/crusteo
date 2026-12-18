//! The tools' handlers: each reads its arguments as Paseo's schema has
//! them and does what Paseo's `paseo-tools.ts` does, through the same
//! operations the WebSocket requests use. Errors are the text the model
//! sees, as a thrown error is in Paseo.
//!
//! An agent caller's tools are scoped to it, as Paseo's are: what it makes
//! is its child in its workspace, paths are relative to its directory,
//! heartbeats are its own, and what it sends is from it.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use burrow_protocol::directory::{AgentSnapshot, AgentStatus, WorkspaceKind};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::finish;
use crate::agents::{self, CreateAgent, Setting};
use crate::clock;
use crate::daemon::Daemon;
use crate::schedules::{self, Cadence, Schedule, Target};
use crate::store::WorkspaceRecord;

/// The tools Burrow serves, of Paseo's 40. Not here: terminals, workspace
/// scripts and `speak`, which need what Burrow does not have.
pub const NAMES: &[&str] = &[
    "list_hosts",
    "create_workspace",
    "list_workspaces",
    "archive_workspace",
    "create_agent",
    "send_agent_prompt",
    "get_agent_status",
    "list_agents",
    "cancel_agent",
    "archive_agent",
    "kill_agent",
    "update_agent",
    "rename_workspace",
    "create_schedule",
    "create_heartbeat",
    "delete_heartbeat",
    "list_schedules",
    "inspect_schedule",
    "pause_schedule",
    "resume_schedule",
    "delete_schedule",
    "update_schedule",
    "schedule_logs",
    "run_schedule_once",
    "list_providers",
    "list_models",
    "list_profiles",
    "inspect_provider",
    "get_agent_activity",
    "set_agent_mode",
    "list_pending_permissions",
    "respond_to_permission",
];

/// The tools that take a `serverId` to act on another host (Paseo's host
/// tools). Another host's id goes through the Reef, when Burrow has one;
/// this host's id, or a name it goes by, runs here.
const HOST_TOOLS: &[&str] = &[
    "create_agent",
    "create_workspace",
    "list_workspaces",
    "send_agent_prompt",
    "get_agent_status",
    "get_agent_activity",
    "list_agents",
];

const NOTIFY_GUIDANCE: &str = "You will get notified when the prompted agent finishes, errors, or needs permission. Do not poll for status; continue with other work until the notification arrives.";

type Outcome = Result<Value, String>;

/// Runs tool `name` for `caller` (an agent's id, or none for a top-level
/// client).
pub async fn call(daemon: &Arc<Daemon>, caller: Option<&str>, name: &str, args: Value) -> Outcome {
    // Find's, through the Reef; its `host` is a filter, not where it runs.
    if matches!(name, crate::find::SEARCH_TOOL | crate::find::ASK_TOOL) {
        return crate::find::tool(daemon, name, &args).await;
    }
    let cx = Cx { daemon, caller };
    // Another host's, by its server id: run there, through the Reef. One
    // that names this host runs here, as if none were given.
    if let Some(server) = cx.other_host(&args) {
        return match name {
            "list_agents" => {
                let verbose = args["verbose"] == true;
                let listed = cx
                    .elsewhere(name, json!({"serverId": server}), args)
                    .await?;
                Ok(if verbose { listed } else { compacted(listed) })
            }
            "get_agent_status"
            | "get_agent_activity"
            | "cancel_agent"
            | "respond_to_permission" => {
                cx.elsewhere(name, json!({"serverId": server}), args).await
            }
            // Not looked for here: an id prefix or a name means the agent on
            // that host, not one of this host's that goes by the same.
            "send_agent_prompt" => cx.route_prompt(&parse(args)?, Some(&server)).await,
            _ => Err(format!(
                "{name} works on this host only ({}). On other hosts' agents these work by id, through this host's Reef: send_agent_prompt, get_agent_status, get_agent_activity, list_agents, cancel_agent and respond_to_permission.",
                daemon.config.server_id
            )),
        };
    }
    // A follow-up for an agent on another host: run it there.
    if ELSEWHERE_BY_ID.contains(&name)
        && let Some(key) = args["agentId"].as_str().map(str::to_string)
        && !daemon.read(|store| store.find_agent(&key).is_some())
    {
        return cx
            .elsewhere(name, json!({"targetAgentId": key}), args)
            .await;
    }
    if name == "list_agents" && args["fleet"] == true {
        return cx.fleet_agents(args).await;
    }
    here(cx, name, args).await
}

/// The follow-ups that reach an agent on another host by its id alone.
const ELSEWHERE_BY_ID: &[&str] = &[
    "get_agent_status",
    "get_agent_activity",
    "cancel_agent",
    "respond_to_permission",
];

/// Runs tool `name` on this host, for an agent here or a Reef.
async fn here(cx: Cx<'_>, name: &str, args: Value) -> Outcome {
    let daemon = cx.daemon;
    let mut result = match name {
        "list_hosts" => cx.list_hosts().await,
        "create_workspace" => cx.create_workspace(parse(args)?).await,
        "list_workspaces" => cx.list_workspaces(parse(args)?),
        "archive_workspace" => cx.archive_workspace(parse(args)?).await,
        "create_agent" => cx.create_agent(parse(args)?).await,
        "send_agent_prompt" => cx.send_agent_prompt(parse(args)?).await,
        "get_agent_status" => cx.get_agent_status(parse(args)?),
        "list_agents" => cx.list_agents(parse(args)?),
        "cancel_agent" => cx.cancel_agent(parse(args)?).await,
        "archive_agent" => {
            let AgentId { agent_id } = parse(args)?;
            agents::archive(daemon, &agent_id).await?;
            Ok(json!({"success": true}))
        }
        "kill_agent" => {
            let AgentId { agent_id } = parse(args)?;
            agents::close(daemon, &agent_id).await?;
            Ok(json!({"success": true}))
        }
        "update_agent" => {
            let args: UpdateAgentArgs = parse(args)?;
            agents::until_provider_of(daemon, &args.agent_id).await;
            cx.update_agent(args).await
        }
        "rename_workspace" => cx.rename_workspace(parse(args)?),
        "set_agent_mode" => {
            let SetMode { agent_id, mode_id } = parse(args)?;
            agents::until_provider_of(daemon, &agent_id).await;
            agents::configure(daemon, &agent_id, Setting::Mode(mode_id.clone()), None).await?;
            Ok(json!({"success": true, "newMode": mode_id}))
        }
        "list_pending_permissions" => Ok(cx.pending_permissions()),
        "respond_to_permission" => {
            let Respond {
                agent_id,
                request_id,
                response,
            } = parse(args)?;
            agents::respond_permission(daemon, &agent_id, &request_id, response)?;
            Ok(json!({"success": true}))
        }
        "get_agent_activity" => cx.get_agent_activity(parse(args)?),
        // For an agent on another host, through the Reef (a [`TOOLS`]);
        // no MCP tool of it: a CLI's `burrow wait`, not an agent's.
        "wait_for_finish" => {
            let args: WaitForFinishArgs = parse(args)?;
            Ok(agents::wait_for_finish(daemon, &args.agent_id, args.timeout_ms).await)
        }
        "list_providers" => Ok(json!({"providers": providers(daemon)})),
        "list_models" => cx.list_models(parse(args)?),
        // Burrow has no agent profiles (Paseo's `agentProfiles` setting).
        "list_profiles" => Ok(json!({"profiles": []})),
        "inspect_provider" => {
            let args: InspectProviderArgs = parse(args)?;
            if let Ok((provider, _)) = provider_model(&args.provider) {
                crate::discovery::recheck_if_unavailable(daemon, &provider).await;
            }
            cx.inspect_provider(args)
        }
        "create_schedule" => cx.create_schedule(parse(args)?),
        "create_heartbeat" => cx.create_heartbeat(parse(args)?),
        "delete_heartbeat" => {
            let ScheduleId { id } = parse(args)?;
            cx.own_heartbeat(&id)?;
            daemon.schedules.remove(&id);
            Ok(json!({"success": true}))
        }
        "list_schedules" => {
            let all: Vec<Value> = (daemon.schedules.list().iter())
                .filter(|s| matches!(s.target, Target::NewAgent { .. }))
                .map(Schedule::summary)
                .collect();
            Ok(json!({"schedules": all}))
        }
        "inspect_schedule" => {
            let ScheduleId { id } = parse(args)?;
            value(&cx.new_agent_schedule(&id)?)
        }
        "pause_schedule" | "resume_schedule" => {
            let ScheduleId { id } = parse(args)?;
            cx.new_agent_schedule(&id)?;
            if name == "pause_schedule" {
                schedules::pause(daemon, &id)?;
            } else {
                schedules::resume(daemon, &id)?;
            }
            Ok(json!({"success": true}))
        }
        "delete_schedule" => {
            let ScheduleId { id } = parse(args)?;
            cx.new_agent_schedule(&id)?;
            daemon.schedules.remove(&id);
            Ok(json!({"success": true}))
        }
        "update_schedule" => cx.update_schedule(parse(args)?),
        "schedule_logs" => {
            let ScheduleId { id } = parse(args)?;
            let mut runs = cx.new_agent_schedule(&id)?.runs;
            runs.sort_by(|a, b| a.started_at.cmp(&b.started_at));
            Ok(json!({"runs": runs}))
        }
        "run_schedule_once" => {
            let ScheduleId { id } = parse(args)?;
            cx.new_agent_schedule(&id)?;
            value(&schedules::run_once(daemon, &id).await?)
        }
        _ => Err(format!("Paseo tool not found: {name}")),
    };
    // A host tool's answer names the host it ran on.
    if HOST_TOOLS.contains(&name)
        && let Ok(Value::Object(fields)) = &mut result
    {
        fields.insert("serverId".into(), daemon.config.server_id.clone().into());
    }
    result
}

/// A Reef asks this host to run, for an agent on another host, one of the
/// tools it may ([`burrow_protocol::routing::TOOL_REQUEST`]), as if no agent
/// called it; only while that Reef routes. `false` for a malformed request.
pub fn for_reef(
    daemon: &Arc<Daemon>,
    message: &Value,
    late: &crate::agent_requests::Late,
    routing: bool,
) -> bool {
    use burrow_protocol::routing::{TOOL_RESPONSE, TOOLS};
    let Some(request_id) = message["requestId"].as_str().map(str::to_string) else {
        return false;
    };
    let tool = message["tool"].as_str().unwrap_or_default().to_string();
    let mut args = (message.get("args").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    // It runs here, whatever host the agent asking named.
    if let Some(fields) = args.as_object_mut() {
        fields.remove("serverId");
    }
    // A host answers the Reef with full snapshots, and the Burrow that asked
    // compacts them for its own caller: a caller older than compact lists
    // (a Burrow, a CLI) then reads every host's agents as it always has.
    if tool == "list_agents" {
        args["verbose"] = true.into();
    }
    let (daemon, late) = (daemon.clone(), late.clone());
    tokio::spawn(async move {
        let outcome = if !routing {
            Err("This host's Reef does not route between hosts now.".to_string())
        } else if !TOOLS.contains(&tool.as_str()) {
            Err(format!(
                "{tool} is not one this host runs for agents on other hosts."
            ))
        } else {
            // Here only: a Reef never has it sent on again.
            let cx = Cx {
                daemon: &daemon,
                caller: None,
            };
            here(cx, &tool, args).await
        };
        let payload = match outcome {
            Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
            Err(error) => json!({"requestId": request_id, "ok": false, "error": error}),
        };
        let _ = late.send(burrow_protocol::envelope::session(TOOL_RESPONSE, payload));
    });
    true
}

/// Every connected host's agents, as `list_agents` lists them with `args`,
/// each with its `host` and `serverId`, asked of the Reef that routes for
/// this host; `hosts` says which hosts answered.
async fn fleet_agents(daemon: &Daemon, args: Value) -> Outcome {
    use crate::router::{Reach, fleet_unreachable};
    let reach = daemon.router.reach();
    if reach != Reach::On {
        return Err(fleet_unreachable(&reach));
    }
    (daemon.router)
        .ask(
            burrow_protocol::routing::op::LIST_AGENTS,
            json!({"args": args}),
        )
        .await
        .map_err(|refused| match refused.code.as_str() {
            burrow_protocol::routing::code::OFF => fleet_unreachable(&Reach::Off),
            _ => format!("The fleet's agents could not be listed: {}", refused.error),
        })
}

/// A client of this Burrow asks one of the fleet's tools on the agent's
/// host (`burrow logs` and `wait` for an agent elsewhere)
/// ([`burrow_protocol::routing::FLEET_TOOL_REQUEST`]).
pub fn fleet_tool_for_client(
    daemon: &Arc<Daemon>,
    message: &Value,
    late: &crate::agent_requests::Late,
) {
    use burrow_protocol::routing::FLEET_TOOL_RESPONSE;
    let request_id = message["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let mut at = json!({"tool": message["tool"].as_str().unwrap_or_default()});
    if let Some(key) = message["targetAgentId"].as_str() {
        at["targetAgentId"] = key.into();
    }
    if let Some(server) = message["serverId"].as_str() {
        at["serverId"] = server.into();
    }
    if let Some(within) = message.get("timeoutMs").cloned().filter(Value::is_number) {
        at["timeoutMs"] = within;
    }
    let args = (message.get("args").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let (daemon, late) = (daemon.clone(), late.clone());
    tokio::spawn(async move {
        let payload = if daemon.router.reach() != crate::router::Reach::On {
            json!({"requestId": request_id, "ok": false, "code": "unreachable",
                   "error": crate::router::fleet_unreachable(&daemon.router.reach())})
        } else {
            at["args"] = args;
            match daemon
                .router
                .ask(burrow_protocol::routing::op::TOOL, at)
                .await
            {
                Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
                Err(refused) => json!({"requestId": request_id, "ok": false, "code": refused.code,
                                       "error": refused.error, "detail": refused.detail}),
            }
        };
        let _ = late.send(burrow_protocol::envelope::session(
            FLEET_TOOL_RESPONSE,
            payload,
        ));
    });
}

/// A client of this Burrow asks for the fleet's agents
/// ([`burrow_protocol::routing::FLEET_AGENTS_REQUEST`]).
pub fn fleet_agents_for_client(
    daemon: &Arc<Daemon>,
    message: &Value,
    late: &crate::agent_requests::Late,
) {
    use burrow_protocol::routing::FLEET_AGENTS_RESPONSE;
    let request_id = message["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let args = (message.get("args").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let (daemon, late) = (daemon.clone(), late.clone());
    tokio::spawn(async move {
        let payload = match fleet_agents(&daemon, args).await {
            Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
            Err(error) => json!({"requestId": request_id, "ok": false, "error": error}),
        };
        let _ = late.send(burrow_protocol::envelope::session(
            FLEET_AGENTS_RESPONSE,
            payload,
        ));
    });
}

/// A list of other hosts' full snapshots in the compact shape an agent
/// gets by default.
fn compacted(mut listed: Value) -> Value {
    let now = time::OffsetDateTime::now_utc();
    if let Some(agents) = listed["agents"].as_array_mut() {
        for agent in agents.iter_mut() {
            *agent = crate::commands::compact_agent(agent, now);
        }
    }
    listed
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("Invalid arguments: {e}"))
}

fn value<T: serde::Serialize>(value: &T) -> Outcome {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

/// `~` expanded, as Paseo's `expandUserPath`.
fn expand(path: &str) -> String {
    match (path.strip_prefix('~'), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if rest.is_empty() || rest.starts_with('/') => {
            format!("{home}{rest}")
        }
        _ => path.to_string(),
    }
}

/// `path` under `base` unless it is absolute.
fn under(base: &str, path: &str) -> String {
    let path = expand(path);
    if Path::new(&path).is_absolute() {
        path
    } else {
        Path::new(base).join(path).to_string_lossy().into_owned()
    }
}

/// Paseo's `parseDurationString`: seconds, or `2h30m`-style parts.
fn duration_ms(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse::<i64>()
            .map(|s| s * 1000)
            .map_err(|e| e.to_string());
    }
    let (mut total, mut digits, mut matched) = (0i64, String::new(), false);
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            _ => {
                digits.clear();
                continue;
            }
        };
        if let Ok(n) = digits.parse::<i64>() {
            total += n * unit;
            matched = true;
        }
        digits.clear();
    }
    if !matched {
        return Err(format!(
            "Invalid duration format: {text}. Use formats like: 5m, 30s, 1h, 2h30m"
        ));
    }
    Ok(total)
}

/// `provider` or `provider/model`.
fn provider_model(text: &str) -> Result<(String, Option<String>), String> {
    let text = text.trim();
    match text.split_once('/') {
        None if !text.is_empty() => Ok((text.to_string(), None)),
        Some((provider, model)) if !provider.trim().is_empty() && !model.trim().is_empty() => {
            Ok((provider.trim().into(), Some(model.trim().into())))
        }
        _ => Err("provider must be <provider> or <provider>/<model>".into()),
    }
}

fn status_name(status: AgentStatus) -> Value {
    serde_json::to_value(status).unwrap_or(Value::Null)
}

/// Paseo's `toWorkspaceAutomationSummary`.
fn workspace_summary(workspace: &WorkspaceRecord) -> Value {
    let kind = serde_json::to_value(workspace.kind).unwrap_or(Value::Null);
    let isolation = if workspace.kind == WorkspaceKind::Worktree {
        "worktree"
    } else {
        "local"
    };
    json!({
        "workspaceId": workspace.workspace_id, "projectId": workspace.project_id,
        "cwd": workspace.cwd, "isolation": isolation, "kind": kind,
        "title": workspace.title, "background": workspace.background,
    })
}

/// The plain providers snapshot as Paseo's `toProviderSummary`s.
fn providers(daemon: &Daemon) -> Vec<Value> {
    let snapshot = agents::providers_snapshot(daemon, false);
    (snapshot["entries"].as_array().into_iter().flatten())
        .map(|entry| {
            let status = match entry["status"].as_str() {
                Some("ready") | None => "available",
                Some(other) => other,
            };
            let mut summary = json!({
                "id": entry["provider"], "label": entry.get("label").unwrap_or(&entry["provider"]),
                "description": entry["description"].as_str().unwrap_or_default(),
                "enabled": entry["enabled"].as_bool().unwrap_or(true),
                "modes": entry.get("modes").cloned().unwrap_or(json!([])),
                "status": status,
            });
            if let Some(error) = entry["error"].as_str() {
                summary["error"] = error.into();
            }
            summary
        })
        .collect()
}

// --- arguments ---------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentId {
    agent_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetMode {
    agent_id: String,
    mode_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Respond {
    agent_id: String,
    request_id: String,
    response: Value,
}

#[derive(Deserialize)]
struct ScheduleId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateWorkspaceArgs {
    isolation: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    worktree_slug: Option<String>,
    #[serde(default)]
    branch_name: Option<String>,
    #[serde(default)]
    base_branch: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    pr_number: Option<u64>,
    #[serde(default)]
    forge: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListWorkspacesArgs {
    #[serde(default)]
    include_background: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveWorkspaceArgs {
    workspace_id: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CreateSettings {
    #[serde(default)]
    mode_id: Option<String>,
    #[serde(default)]
    thinking_option_id: Option<String>,
    #[serde(default)]
    features: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateAgentArgs {
    title: String,
    provider: String,
    initial_prompt: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    settings: Option<CreateSettings>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    notify_on_finish: Option<bool>,
    /// Legacy top-level placement (Paseo's `COMPAT(nestedCreateAgentPlacement)`).
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendArgs {
    agent_id: String,
    prompt: String,
    #[serde(default)]
    session_mode: Option<String>,
    #[serde(default)]
    active_turn_behavior: Option<String>,
    #[serde(default)]
    notify_on_finish: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAgentsArgs {
    #[serde(default)]
    include_background: bool,
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    since_hours: Option<i64>,
    #[serde(default)]
    statuses: Option<Vec<AgentStatus>>,
    #[serde(default)]
    limit: Option<usize>,
    /// Burrow's own: workspace label names an agent's workspace must have.
    #[serde(default)]
    workspace_labels: Option<Vec<String>>,
    /// Burrow's own: the full snapshots, not the compact ones.
    #[serde(default)]
    verbose: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct UpdateSettings {
    #[serde(default)]
    mode_id: Option<String>,
    #[serde(default, deserialize_with = "double")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "double")]
    thinking_option_id: Option<Option<String>>,
    #[serde(default)]
    features: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateAgentArgs {
    agent_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    settings: Option<UpdateSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityArgs {
    agent_id: String,
    #[serde(default)]
    limit: Option<f64>,
}

/// `wait_for_finish`, for an agent on another host (a [`super::super::routing`]
/// tool run through the Reef, as for a finish notice).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitForFinishArgs {
    agent_id: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
struct ListModelsArgs {
    provider: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectProviderArgs {
    provider: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    settings: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateScheduleArgs {
    prompt: String,
    cron: String,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    isolation: Option<String>,
    #[serde(default)]
    max_runs: Option<u64>,
    #[serde(default)]
    expires_in: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeartbeatArgs {
    prompt: String,
    cron: String,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    max_runs: Option<u64>,
    #[serde(default)]
    expires_in: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateScheduleArgs {
    id: String,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default, deserialize_with = "double")]
    name: Option<Option<String>>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "double")]
    max_runs: Option<Option<u64>>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default, deserialize_with = "double")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "double")]
    mode: Option<Option<String>>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    expires_in: Option<String>,
    #[serde(default)]
    clear_expires: Option<bool>,
}

/// `null` or a value, told apart from a field left out.
fn double<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

// --- the handlers --------------------------------------------------------------------

struct Cx<'a> {
    daemon: &'a Arc<Daemon>,
    caller: Option<&'a str>,
}

impl Cx<'_> {
    /// The calling agent, when there is one; an error if it is gone.
    fn caller_agent(&self) -> Result<Option<AgentSnapshot>, String> {
        let Some(id) = self.caller else {
            return Ok(None);
        };
        self.daemon
            .read(|store| store.agents.get(id).cloned())
            .map(Some)
            .ok_or_else(|| format!("Parent agent {id} not found"))
    }

    /// A directory the call names: relative to the caller's own, which it
    /// defaults to; required without a caller.
    fn scoped_cwd(&self, requested: Option<&str>) -> Result<String, String> {
        let requested = requested.map(str::trim).filter(|p| !p.is_empty());
        match (self.caller_agent()?, requested) {
            (Some(parent), Some(path)) => Ok(under(&parent.cwd, path)),
            (Some(parent), None) => Ok(parent.cwd),
            (None, Some(path)) => Ok(expand(path)),
            (None, None) => Err("cwd is required outside an agent-scoped session".into()),
        }
    }

    /// The server id a host tool names, when it is not this host's (by its
    /// server id or a name it goes by).
    fn other_host(&self, args: &Value) -> Option<String> {
        (args.get("serverId").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty() && !self.daemon.config.names_this_host(id))
            .map(str::to_string)
    }

    /// Runs `tool` on the host `at` names (`targetAgentId` or `serverId`),
    /// through the Reef that routes for this host; its answer, with the
    /// host it ran on.
    async fn elsewhere(&self, tool: &str, at: Value, args: Value) -> Outcome {
        use crate::router::{Reach, not_here};
        let reach = self.daemon.router.reach();
        let agent = at["targetAgentId"].as_str().map(str::to_string);
        let server = at["serverId"].as_str().unwrap_or_default().to_string();
        let refused = |reach: &Reach, refused: Option<&crate::router::Refused>| match &agent {
            Some(key) => not_here(key, reach, refused),
            None => {
                crate::router::host_not_here(&server, &self.daemon.config.server_id, reach, refused)
            }
        };
        if reach != Reach::On {
            return Err(refused(&reach, None));
        }
        let mut ask = at.clone();
        ask["tool"] = tool.into();
        ask["args"] = args;
        (self.daemon.router)
            .ask(burrow_protocol::routing::op::TOOL, ask)
            .await
            .map_err(|r| refused(&Reach::On, Some(&r)))
    }

    /// `list_agents` with `fleet`: every connected host's, through the Reef.
    async fn fleet_agents(&self, mut args: Value) -> Outcome {
        let verbose = args["verbose"] == true;
        if let Some(fields) = args.as_object_mut() {
            fields.remove("fleet");
            fields.remove("serverId");
        }
        args["verbose"] = true.into();
        let mut listed = fleet_agents(self.daemon, args).await?;
        // A fleet list cut to its limit says so, as a host's does.
        if let Some(more) = crate::commands::cut_short(&listed) {
            listed["note"] = format!(
                "{more} more agents in the fleet: pass a larger limit, or narrow by workspaceLabels or statuses."
            )
            .into();
        }
        Ok(if verbose { listed } else { compacted(listed) })
    }

    /// Paseo's host directory: this host, and the fleet's others when a
    /// Reef routes for it; else a `note` says why there are none.
    async fn list_hosts(&self) -> Outcome {
        use crate::router::Reach;
        let label = (self.daemon.config.hostname.clone())
            .unwrap_or_else(|| self.daemon.config.server_id.clone());
        let mut answer = json!({
            "self": {"serverId": self.daemon.config.server_id, "label": label},
            "hosts": [],
        });
        let reach = self.daemon.router.reach();
        if reach == Reach::On {
            let asked = (self.daemon.router)
                .ask(burrow_protocol::routing::op::LIST_HOSTS, json!({}))
                .await;
            match asked {
                Ok(listed) => answer["hosts"] = listed["hosts"].clone(),
                Err(refused) => answer["note"] = refused.error.into(),
            }
        } else {
            answer["note"] = crate::router::fleet_unreachable(&reach).into();
        }
        Ok(answer)
    }

    async fn create_workspace(&self, args: CreateWorkspaceArgs) -> Outcome {
        let background = match args.background {
            Some(background) => background,
            None => self.caller_agent()?.is_some_and(|caller| {
                let workspace = caller.workspace_id.clone().unwrap_or_default();
                self.daemon.read(|store| {
                    store
                        .workspaces
                        .get(&workspace)
                        .is_some_and(|w| w.background)
                })
            }),
        };
        let source = match args.isolation.as_str() {
            "local" => {
                let options = [
                    args.mode.is_some(),
                    args.worktree_slug.is_some(),
                    args.branch_name.is_some(),
                    args.base_branch.is_some(),
                    args.branch.is_some(),
                    args.pr_number.is_some(),
                    args.forge.is_some(),
                ];
                if options.contains(&true) {
                    return Err("Worktree options require isolation worktree".into());
                }
                let cwd = self.scoped_cwd(args.path.as_deref())?;
                if !Path::new(&cwd).is_dir() {
                    return Err(format!("Directory not found: {cwd}"));
                }
                json!({"kind": "directory", "path": cwd, "projectId": args.project_id})
            }
            "worktree" => {
                let cwd = match (&args.path, &args.project_id) {
                    (None, Some(project)) => self
                        .daemon
                        .read(|store| store.projects.get(project).map(|p| p.root_path.clone()))
                        .ok_or_else(|| format!("Project {project} not found"))?,
                    _ => self.scoped_cwd(args.path.as_deref())?,
                };
                let mut source = json!({"kind": "worktree", "cwd": cwd,
                    "projectId": args.project_id, "worktreeSlug": args.worktree_slug});
                match args.mode.as_deref().unwrap_or("branch-off") {
                    "branch-off" => {
                        if args.branch.is_some() || args.pr_number.is_some() || args.forge.is_some()
                        {
                            return Err(
                                "branch, prNumber, and forge require a checkout mode".into()
                            );
                        }
                        source["action"] = "branch-off".into();
                        source["branchName"] = args.branch_name.into();
                        source["refName"] = args.base_branch.into();
                    }
                    "checkout-branch" => {
                        let branch = args
                            .branch
                            .ok_or("branch is required for checkout-branch mode")?;
                        source["action"] = "checkout".into();
                        source["refName"] = branch.into();
                    }
                    "checkout-pr" => {
                        let number = args
                            .pr_number
                            .ok_or("prNumber is required for checkout-pr mode")?;
                        source["action"] = "checkout".into();
                        source["checkoutSource"] = json!({"kind": "change_request",
                            "forge": args.forge, "number": number});
                    }
                    other => return Err(format!("Unknown worktree mode: {other}")),
                }
                source
            }
            other => return Err(format!("Unknown isolation: {other}")),
        };
        let title = args
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let (workspace_id, _) =
            crate::workspace_requests::make_workspace(self.daemon, source, title, background, None)
                .await?;
        let workspace = self
            .daemon
            .read(|store| store.workspaces.get(&workspace_id).cloned())
            .ok_or("The workspace was not made")?;
        Ok(workspace_summary(&workspace))
    }

    fn list_workspaces(&self, args: ListWorkspacesArgs) -> Outcome {
        let workspaces: Vec<Value> = self.daemon.read(|store| {
            (store.workspaces.iter())
                .map(|(w, _)| w)
                .filter(|w| args.include_background || !w.background)
                .map(workspace_summary)
                .collect()
        });
        Ok(json!({"workspaces": workspaces}))
    }

    async fn archive_workspace(&self, args: ArchiveWorkspaceArgs) -> Outcome {
        let id = args.workspace_id;
        let (found, agents) = self.daemon.read(|store| {
            let agents: Vec<String> = (store.agents.iter())
                .map(|(a, _)| a)
                .filter(|a| a.workspace_id.as_deref() == Some(&id))
                .map(|a| a.id.clone())
                .collect();
            (store.workspaces.get(&id).is_some(), agents)
        });
        if !found {
            return Err(format!("Workspace {id} not found"));
        }
        let archived =
            crate::workspace_requests::archive_workspace(self.daemon, &id, args.force).await?;
        let mut reply = archived.folder.reply();
        reply["workspaceId"] = id.into();
        reply["archivedAgentIds"] = agents.into();
        Ok(reply)
    }

    async fn create_agent(&self, args: CreateAgentArgs) -> Outcome {
        let title = args.title.trim().to_string();
        if title.is_empty() {
            return Err("Title is required".into());
        }
        if title.chars().count() > 60 {
            return Err("Title must be 60 characters or fewer".into());
        }
        let prompt = args.initial_prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("initialPrompt is required".into());
        }
        let (provider, model) = provider_model(&args.provider)?;
        let model = model.ok_or("provider must be provider/model, for example codex/gpt-5.4")?;
        let settings = args.settings.unwrap_or_default();
        if settings.features.as_ref().is_some_and(|f| !f.is_empty()) {
            return Err("Provider features are not supported by this host".into());
        }
        let caller = self.caller_agent()?;
        let notify = args.notify_on_finish.unwrap_or(caller.is_some()) && caller.is_some();
        let (workspace_id, cwd) = match (&args.workspace_id, &caller, &args.cwd) {
            (Some(id), _, _) => {
                let workspace = (self.daemon)
                    .read(|store| store.workspaces.get(id).cloned())
                    .ok_or_else(|| format!("Workspace {id} not found"))?;
                (Some(id.clone()), workspace.cwd)
            }
            (None, Some(parent), _) => {
                let workspace = (parent.workspace_id.clone()).ok_or_else(|| {
                    format!("Caller agent {} has no current workspace", parent.id)
                })?;
                (Some(workspace), parent.cwd.clone())
            }
            // A top-level call without a workspace gets a new local one, for
            // its (legacy) `cwd` or the daemon's own directory.
            (None, None, cwd) => {
                let cwd = match cwd {
                    Some(cwd) => expand(cwd.trim()),
                    None => std::env::current_dir()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| "/".into()),
                };
                let source = json!({"kind": "directory", "path": cwd});
                let (id, dir) = crate::workspace_requests::make_workspace(
                    self.daemon,
                    source,
                    None,
                    false,
                    Some(&prompt),
                )
                .await?;
                (Some(id), dir)
            }
        };
        let mut labels = args.labels;
        if caller.is_some() {
            labels.insert(
                "paseo.parent-server-id".into(),
                self.daemon.config.server_id.clone(),
            );
        }
        let request = CreateAgent {
            provider,
            cwd,
            model: Some(model),
            mode_id: settings.mode_id,
            thinking_option_id: settings.thinking_option_id,
            title: Some(title),
            workspace_id,
            labels,
            initial_prompt: Some(prompt),
            client_message_id: Some(uuid::Uuid::new_v4().to_string()),
            images: Vec::new(),
            system_prompt: None,
            env: BTreeMap::new(),
            background: false,
            agent_id: None,
            caller_agent_id: self.caller.map(str::to_string),
            mode_from_caller: true,
            unattended: false,
        };
        // The caller's subscription to its child, saved once the child
        // exists and before its first prompt goes, pending until it went;
        // it stops reporting once the child is detached from the caller
        // (Paseo's creation, `create.ts:198-221` at v0.19.1; Codex's M6b
        // review 17).
        // Accepted from where the child's CLI took the first prompt up.
        let daemon = self.daemon;
        let first = request.client_message_id.clone().unwrap_or_default();
        let made = |child: &str| match (notify, self.caller) {
            (true, Some(caller)) => {
                let registered = finish::register(daemon, (caller, child, None), None, true, true);
                registered.map(|registration| Some((registration, child.to_string())))
            }
            _ => Ok(None),
        };
        type Made = Option<(finish::Registration, String)>;
        // Whether the first prompt went, so a notice is promised only then
        // (Paseo's `initialPromptStarted`, `paseo-tools.ts:1809-1813`;
        // Codex's M6c review 28).
        let started = std::sync::atomic::AtomicBool::new(false);
        let sent = |registration: Made, went: bool| {
            started.store(went, std::sync::atomic::Ordering::SeqCst);
            match (registration, went) {
                (Some((registration, child)), true) => {
                    registration.accept_on_dispatch(daemon, &child, &first);
                }
                (Some((registration, _)), false) => registration.reject(daemon),
                (None, _) => {}
            }
        };
        let agent = agents::create_then(self.daemon, request, made, sent).await?;
        let started = started.load(std::sync::atomic::Ordering::SeqCst);
        let guidance = if notify && self.caller.is_some() && started {
            "You will get notified when the created agent finishes, errors, or needs permission. Do not poll for status; continue with other work until the notification arrives."
        } else {
            "Creation acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs."
        };
        let mut result = json!({
            "agentId": agent.id, "type": agent.provider, "status": status_name(agent.status),
            "cwd": agent.cwd, "currentModeId": agent.current_mode_id,
            "availableModes": agent.available_modes, "guidance": guidance,
        });
        if let Some(workspace) = &agent.workspace_id {
            result["workspaceId"] = workspace.clone().into();
        }
        Ok(result)
    }

    async fn send_agent_prompt(&self, args: SendArgs) -> Outcome {
        let exists = self
            .daemon
            .read(|store| store.find_agent(&args.agent_id).is_some());
        if !exists {
            return self.route_prompt(&args, None).await;
        }
        // A mode the agent cannot take fails the call, before anything is
        // sent (an interrupt is sent in the background). One it can is the
        // prompt's: the agent is in it when the prompt's turn begins.
        let mode = args.session_mode.clone().filter(|mode| !mode.is_empty());
        if let Some(mode) = &mode {
            agents::until_provider_of(self.daemon, &args.agent_id).await;
            agents::check_mode(self.daemon, &args.agent_id, mode)?;
        }
        let asked = args.active_turn_behavior.as_deref();
        let busy = agents::Busy::parse(asked, self.caller.is_some())?;
        let behavior = busy.name();
        let notify = self.caller.is_some() && args.notify_on_finish.unwrap_or(true);
        let status = |cx: &Self| {
            cx.daemon
                .read(|store| {
                    store
                        .find_agent(&args.agent_id)
                        .map(|a| status_name(a.status))
                })
                .unwrap_or_else(|| "idle".into())
        };
        let Some(caller) = self.caller else {
            let sent = agents::send(
                self.daemon,
                &args.agent_id,
                &args.prompt,
                None,
                Vec::new(),
                agents::Asks {
                    behavior: Some(behavior),
                    mode: mode.as_deref(),
                    at_admission: busy == agents::Busy::Queue,
                    ..agents::Asks::default()
                },
                None,
            )
            .await?;
            // Still waiting: the queued receipt (`formatQueuedResponse`,
            // `paseo-tools.ts:2154-2171` at v0.19.1).
            if let (agents::Delivery::Queued, Some(receipt)) = (&sent.delivery, &sent.receipt) {
                return Ok(json!({
                    "success": true, "deliveryStatus": "queued", "messageId": sent.message_id,
                    "activeTurnBehavior": receipt.behavior, "status": status(self),
                    "guidance": agents::TOP_LEVEL_QUEUED,
                }));
            }
            let disposition = match sent.delivery {
                agents::Delivery::Steered => "steered",
                _ => "turn_started",
            };
            return Ok(json!({
                "success": true, "disposition": disposition, "status": status(self),
                "guidance": "Dispatch acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs.",
            }));
        };
        let target = self.target(&args.agent_id);
        let message_id = uuid::Uuid::new_v4().to_string();
        let (daemon, caller, agent, prompt, id) = (
            self.daemon.clone(),
            caller.to_string(),
            args.agent_id.clone(),
            args.prompt.clone(),
            message_id.clone(),
        );
        // The caller's subscription to the child, saved before the prompt is
        // sent and pending until the child takes the prompt up; then it
        // replaces the pair's earlier ones (`paseo-tools.ts:2134-2156` at
        // v0.19.1).
        let child = self
            .daemon
            .read(|store| store.find_agent(&args.agent_id).map(|a| a.id.clone()));
        let watched = child.filter(|_| notify);
        let registration = match &watched {
            Some(child) => Some((
                finish::register(self.daemon, (&caller, child, None), Some(&id), false, true)?,
                child.clone(),
            )),
            None => None,
        };
        // Answered at admission, once the message is saved, as Paseo 0.19.1
        // answers an agent (`paseo-tools.ts:2173-2192`): the response says
        // what the message will do, and its guidance how to change that.
        // The interrupt and the turn it starts follow in the background.
        let sent = agents::send(
            &daemon,
            &agent,
            &prompt,
            Some(id.clone()),
            Vec::new(),
            agents::Asks {
                behavior: Some(behavior),
                mode: mode.as_deref(),
                at_admission: true,
                ..agents::Asks::default()
            },
            Some(&caller),
        )
        .await;
        let sent = match (sent, registration) {
            (Ok(sent), Some((registration, child))) => {
                registration.accept_on_dispatch(self.daemon, &child, &id);
                sent
            }
            (Ok(sent), None) => sent,
            (Err(error), Some((registration, _))) => {
                registration.reject(self.daemon);
                return Err(error);
            }
            (Err(error), None) => return Err(error),
        };
        // Paseo's queued response has no `disposition`: its schema allows
        // only `turn_started`, `out_of_band` and `steered` there
        // (`paseo-tools.ts:2108-2116`, `formatQueuedResponse`).
        let mut result = json!({
            "success": true, "messageId": message_id, "target": target, "status": status(self),
        });
        let mut guidance = match &sent.receipt {
            Some(receipt) => {
                result["deliveryStatus"] = "queued".into();
                result["activeTurnBehavior"] = receipt.behavior.into();
                receipt.guidance.clone()
            }
            None => "Already delivered.".to_string(),
        };
        if notify {
            guidance = format!("{guidance} {NOTIFY_GUIDANCE}");
        }
        result["guidance"] = guidance.into();
        Ok(result)
    }

    /// `send_agent_prompt` for an agent not on this host: through the Reef
    /// that routes for it, when there is one and its owner allows it. When
    /// the caller named a host (`server`, not this one), the agent is looked
    /// for there only. The receipt reads as a local one, with the target's
    /// host; the Reef sends the finish notice when the turn ends.
    async fn route_prompt(&self, args: &SendArgs, server: Option<&str>) -> Outcome {
        use crate::router::{Reach, Refused, not_here, not_there};
        let reach = self.daemon.router.reach();
        let refused = |reach: &Reach, refused: Option<&Refused>| match server {
            Some(server) => not_there(
                &args.agent_id,
                server,
                &self.daemon.config.server_id,
                reach,
                refused,
            ),
            None => not_here(&args.agent_id, reach, refused),
        };
        if reach != Reach::On {
            return Err(refused(&reach, None));
        }
        if args.session_mode.is_some() {
            return Err(format!(
                "Agent {} is on another host: its mode cannot be changed from here. Send without sessionMode.",
                args.agent_id
            ));
        }
        let asked = args.active_turn_behavior.as_deref();
        let busy = agents::Busy::parse(asked, self.caller.is_some())?;
        let behavior = busy.name();
        let notify = self.caller.is_some() && args.notify_on_finish.unwrap_or(true);
        // The prompt's id on the target, and its route's: the caller's
        // subscription is kept under it, saved before the prompt goes
        // (Paseo's remote send, `paseo-tools.ts:736-750`, `:854-877`).
        let route = format!("route-{}", uuid::Uuid::new_v4());
        let registration = match (notify, self.caller) {
            (true, Some(caller)) => Some(finish::register_remote(self.daemon, caller, &route)?),
            _ => None,
        };
        let mut ask = json!({
            "targetAgentId": args.agent_id, "prompt": args.prompt,
            "sourceAgentId": self.caller, "sourceServerId": self.daemon.config.server_id,
            "activeTurnBehavior": behavior, "notifyOnFinish": notify, "messageId": route,
        });
        // A Reef from before this ignores it, and looks everywhere.
        if let Some(server) = server {
            ask["serverId"] = server.into();
        }
        let asked = (self.daemon.router)
            .ask(burrow_protocol::routing::op::ROUTE_PROMPT, ask)
            .await;
        let routed = match (asked, &registration) {
            (Ok(routed), _) => routed,
            // The target's host did not answer, and may have taken it: the
            // subscription stays, as Paseo's does when a remote send's
            // answer is lost.
            (Err(refusal), Some(registration))
                if refusal.code == burrow_protocol::routing::code::UNCERTAIN =>
            {
                let detail = &refusal.detail;
                match (detail["agentId"].as_str(), detail["serverId"].as_str()) {
                    (Some(child), Some(server)) if !server.is_empty() => {
                        let caller = self.caller.unwrap_or_default();
                        let followed = detail["followed"] != false;
                        registration.accept_remote(self.daemon, caller, child, server, followed);
                    }
                    _ => registration.reject(self.daemon),
                }
                return Err(refused(&Reach::On, Some(&refusal)));
            }
            (Err(refusal), registration) => {
                if let Some(registration) = registration {
                    registration.reject(self.daemon);
                }
                return Err(refused(&Reach::On, Some(&refusal)));
            }
        };
        // The target host's receipt, through the Reef, as a local one reads
        // (Paseo 0.19.1's queued response; `paseo-tools.ts:2154-2171`).
        let target = routed["target"].clone();
        let name = target["title"].as_str().unwrap_or("The agent");
        let host = target["host"].as_str().unwrap_or("another host");
        let mut receipt = json!({
            "success": true, "messageId": routed["messageId"], "target": target,
            "status": routed["status"].as_str().unwrap_or("running"),
        });
        let mut guidance = match routed["guidance"].as_str() {
            Some(guidance) => {
                let guidance = match self.caller {
                    Some(_) => guidance,
                    None => agents::TOP_LEVEL_QUEUED,
                };
                receipt["deliveryStatus"] = routed["deliveryStatus"].clone();
                receipt["activeTurnBehavior"] = routed["activeTurnBehavior"].clone();
                format!("{guidance} ({name} is on {host}.)")
            }
            // A host without receipts started a turn with it.
            None => {
                receipt["disposition"] = "turn_started".into();
                format!("Started a turn on {name}, on {host}.")
            }
        };
        if notify {
            guidance = format!("{guidance} {NOTIFY_GUIDANCE}");
        }
        receipt["guidance"] = guidance.into();
        // The caller's subscription to its child on the other host, now
        // that host took the prompt: it is the caller's pending work until
        // the Reef's notice ends it. A Reef that does not say the host
        // leaves none.
        let child = target["agentId"].as_str();
        let child_server = (routed["targetServerId"].as_str()).filter(|s| !s.is_empty());
        if let Some(registration) = registration {
            match (child, child_server) {
                (Some(child), Some(server)) => {
                    let caller = self.caller.unwrap_or_default();
                    // A Reef from before this says nothing: it follows it.
                    let followed = routed["followed"] != false;
                    registration.accept_remote(self.daemon, caller, child, server, followed);
                }
                _ => registration.reject(self.daemon),
            }
        }
        Ok(receipt)
    }

    /// Who a receipt went to: the agent's id, title and host.
    fn target(&self, key: &str) -> Value {
        let (id, title) = self
            .daemon
            .read(|store| {
                store
                    .find_agent(key)
                    .map(|a| (a.id.clone(), a.title.clone()))
            })
            .unwrap_or_else(|| (key.to_string(), None));
        let host = (self.daemon.config.hostname.clone())
            .unwrap_or_else(|| self.daemon.config.server_id.clone());
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        json!({"agentId": id, "title": title, "host": host})
    }

    fn get_agent_status(&self, args: AgentId) -> Outcome {
        let agent = self
            .daemon
            .read(|store| store.find_agent(&args.agent_id).cloned())
            .ok_or_else(|| format!("Agent {} not found", args.agent_id))?;
        Ok(json!({"status": status_name(agent.status), "snapshot": agent}))
    }

    /// Paseo's `selectAgentListItems`: attention first, then running, then
    /// by latest activity; archived ones only when recent. An agent
    /// caller's list is of its own directory unless it names another.
    fn list_agents(&self, args: ListAgentsArgs) -> Outcome {
        use burrow_protocol::labels::key;
        let wanted: Vec<String> = (args.workspace_labels.iter().flatten())
            .map(|name| key(name))
            .filter(|name| !name.is_empty())
            .collect();
        let cwd = match args.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            Some(cwd) => Some(expand(cwd)),
            // Labels cut across directories, so they look in all of them.
            None if !wanted.is_empty() => None,
            None => self.caller_agent()?.map(|caller| caller.cwd),
        };
        let since = clock::now_ms() - args.since_hours.unwrap_or(48) * 3_600_000;
        let limit = args.limit.unwrap_or(50);
        let (mut agents, labels): (Vec<AgentSnapshot>, HashMap<String, Vec<String>>) =
            self.daemon.read(|store| {
                let active = (store.agents.iter()).map(|(a, _)| a);
                let archived = (store.archived.values()).filter(|_| args.include_archived);
                let agents: Vec<AgentSnapshot> = active
                    .chain(archived)
                    .filter(|a| args.include_background || !store.in_background(a))
                    .cloned()
                    .collect();
                let labels = (agents.iter())
                    .map(|a| (a.id.clone(), store.workspace_labels(a)))
                    .collect();
                (agents, labels)
            });
        let labels_of = |a: &AgentSnapshot| labels.get(&a.id).cloned().unwrap_or_default();
        agents.retain(|a| {
            let theirs = labels_of(a);
            (wanted.iter()).all(|name| theirs.iter().any(|l| key(l) == *name))
        });
        let activity = |a: &AgentSnapshot| {
            [
                Some(a.updated_at.as_str()),
                a.last_user_message_at.as_deref(),
                a.attention_timestamp.as_deref(),
                a.archived_at.as_deref(),
                Some(a.created_at.as_str()),
            ]
            .into_iter()
            .flatten()
            .filter_map(clock::parse_iso_ms)
            .max()
            .unwrap_or(0)
        };
        // A stopped CLI (`closed`) ranks as idle, as the lists show it.
        let rank = |status: AgentStatus| match status {
            AgentStatus::Running => 0,
            AgentStatus::Initializing => 1,
            AgentStatus::Idle | AgentStatus::Closed => 2,
            AgentStatus::Error => 3,
        };
        agents.retain(|a| {
            cwd.as_ref()
                .is_none_or(|cwd| a.cwd == *cwd || Path::new(&a.cwd).starts_with(cwd))
                // `idle` also finds an agent whose CLI is stopped (Paseo's
                // `closed`): the lists show it as idle.
                && (args.statuses.as_ref()).is_none_or(|s| {
                    s.is_empty()
                        || s.contains(&a.status)
                        || (a.status == AgentStatus::Closed && s.contains(&AgentStatus::Idle))
                })
                && (a.archived_at.is_none() || activity(a) >= since)
        });
        agents.sort_by(|a, b| {
            (b.requires_attention.cmp(&a.requires_attention))
                .then(rank(a.status).cmp(&rank(b.status)))
                .then(activity(b).cmp(&activity(a)))
        });
        // Compact by default: the fields an agent needs to find and choose,
        // the rest behind `verbose: true`.
        let verbose = args.verbose.unwrap_or(false);
        let now = time::OffsetDateTime::now_utc();
        // How many matched before the limit, so a list cut short says so
        // (and a Reef can add up the fleet's).
        let total = agents.len();
        let items: Vec<Value> = (agents.iter().take(limit))
            .map(|a| {
                let model = (a.runtime_info.as_ref())
                    .and_then(|r| r["model"].as_str().map(str::to_string))
                    .or_else(|| a.model.clone());
                let full = json!({
                    "id": a.id, "shortId": a.id.chars().take(7).collect::<String>(),
                    "title": a.title, "provider": a.provider, "model": model,
                    "thinkingOptionId": a.thinking_option_id,
                    "effectiveThinkingOptionId": a.effective_thinking_option_id,
                    "status": status_name(a.status), "cwd": a.cwd,
                    "createdAt": a.created_at, "updatedAt": a.updated_at,
                    "lastUserMessageAt": a.last_user_message_at, "archivedAt": a.archived_at,
                    "requiresAttention": a.requires_attention,
                    "attentionReason": a.attention_reason,
                    "attentionTimestamp": a.attention_timestamp, "labels": a.labels,
                    "workspaceLabels": labels_of(a),
                });
                if verbose {
                    full
                } else {
                    crate::commands::compact_agent(&full, now)
                }
            })
            .collect();
        let mut listed = json!({"agents": items, "total": total});
        if let Some(more) = crate::commands::cut_short(&listed) {
            listed["note"] = format!(
                "{more} more agents match: pass a larger limit, or narrow by cwd, workspaceLabels or statuses."
            )
            .into();
        }
        Ok(listed)
    }

    async fn cancel_agent(&self, args: AgentId) -> Outcome {
        // The agent an id, a prefix of it or a name finds, as `cancel` does.
        let (id, running) = (self.daemon)
            .read(|store| {
                (store.find_agent(&args.agent_id)).map(|a| (a.id.clone(), a.active_turn.is_some()))
            })
            .unwrap_or_else(|| (args.agent_id.clone(), false));
        agents::cancel(self.daemon, &id).await?;
        Ok(json!({"success": running}))
    }

    async fn update_agent(&self, args: UpdateAgentArgs) -> Outcome {
        let settings = args.settings.unwrap_or_default();
        if settings.features.as_ref().is_some_and(|f| !f.is_empty()) {
            return Err("Provider features are not supported by this host".into());
        }
        let (daemon, agent) = (self.daemon, &args.agent_id);
        if let Some(mode) = settings.mode_id {
            agents::configure(daemon, agent, Setting::Mode(mode), None).await?;
        }
        if let Some(model) = settings.model {
            agents::configure(daemon, agent, Setting::Model(model), None).await?;
        }
        if let Some(thinking) = settings.thinking_option_id {
            agents::configure(daemon, agent, Setting::Thinking(thinking), None).await?;
        }
        let named = args.name.as_deref().is_some_and(|n| !n.trim().is_empty());
        let labelled = args.labels.as_ref().is_some_and(|l| !l.is_empty());
        if named || labelled {
            agents::rename_and_label(self.daemon, &args.agent_id, args.name, args.labels)?;
        }
        Ok(json!({"success": true}))
    }

    fn rename_workspace(&self, args: RenameArgs) -> Outcome {
        let title = args.title.trim().to_string();
        if title.is_empty() {
            return Err("title is required".into());
        }
        let id = match args
            .workspace_id
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
        {
            Some(id) => id,
            None => match self.caller_agent()? {
                Some(caller) => caller.workspace_id.ok_or_else(|| {
                    format!("Caller agent {} has no current workspace", caller.id)
                })?,
                None => {
                    return Err("workspaceId is required outside an agent-scoped session".into());
                }
            },
        };
        let renamed = self
            .daemon
            .apply(|store| match store.workspaces.get(&id).cloned() {
                Some(mut workspace) => {
                    workspace.title = Some(title.clone());
                    (true, store.upsert_workspace(workspace))
                }
                None => (false, Vec::new()),
            });
        if !renamed {
            let archived = self
                .daemon
                .read(|store| store.archived_workspaces.contains_key(&id));
            return Err(if archived {
                format!("Workspace {id} is archived")
            } else {
                format!("Workspace {id} not found")
            });
        }
        Ok(json!({"success": true, "workspaceId": id, "title": title}))
    }

    fn pending_permissions(&self) -> Value {
        let permissions: Vec<Value> = self.daemon.read(|store| {
            (store.agents.iter())
                .map(|(a, _)| a)
                .flat_map(|a| {
                    (a.pending_permissions.iter()).map(move |request| {
                        json!({"agentId": a.id, "status": status_name(a.status), "request": request})
                    })
                })
                .collect()
        });
        json!({"permissions": permissions})
    }

    /// Paseo's `summarizeAgentActivity`, through crusteo's own timeline
    /// model: its rows folded as clients show them, one line or more each.
    fn get_agent_activity(&self, args: ActivityArgs) -> Outcome {
        let key = args.agent_id;
        let (agent, page) = self.daemon.apply(|store| {
            let agent = store.find_agent(&key).cloned();
            // By the agent's id: the key may be a prefix of it, or its name.
            let id = agent.as_ref().map(|a| a.id.clone()).unwrap_or_default();
            let page = agent
                .as_ref()
                .and_then(|_| store.ensure_timeline(&id))
                .map(|t| {
                    let tail = burrow_protocol::timeline::Direction::Tail;
                    let page = t.fetch(tail, None, usize::MAX, false, true);
                    let payload = json!({
                        "agentId": id, "direction": "tail", "reset": true, "epoch": page.epoch,
                        "window": page.window, "startCursor": page.start_cursor,
                        "endCursor": page.end_cursor, "hasOlder": false, "hasNewer": false,
                        "entries": page.entries,
                    });
                    (t.rows().len(), payload)
                });
            ((agent, page), Vec::new())
        });
        let agent = agent.ok_or_else(|| format!("Agent {key} not found"))?;
        let (updates, payload) = page.unwrap_or((0, json!({"entries": []})));
        let mut model = fleet::timeline::Timeline::default();
        model.apply_page(&payload);
        let items: Vec<&fleet::timeline::Item> = model.items().collect();
        let total = items.len();
        let limit = args.limit.filter(|l| *l >= 1.0).map(|l| l as usize);
        let shown = &items[total - limit.unwrap_or(total).min(total)..];
        let noun = if total == 1 { "activity" } else { "activities" };
        let header = match limit {
            Some(limit) if shown.len() < total => {
                format!(
                    "Showing {} of {total} {noun} (limited to {limit})",
                    shown.len()
                )
            }
            _ => format!("Showing all {total} {noun}"),
        };
        let lines = curate(shown, &agent.cwd);
        let text = if lines.is_empty() {
            "No activity to display.".to_string()
        } else {
            lines.join("\n")
        };
        Ok(json!({
            "agentId": agent.id, "updateCount": updates, "currentModeId": agent.current_mode_id,
            "content": format!("{header}\n\n{text}"),
        }))
    }

    fn list_models(&self, args: ListModelsArgs) -> Outcome {
        let snapshot = agents::providers_snapshot(self.daemon, false);
        let models = (snapshot["entries"].as_array().into_iter().flatten())
            .find(|entry| entry["provider"] == args.provider.as_str())
            .map(|entry| entry.get("models").cloned().unwrap_or(json!([])))
            .ok_or_else(|| format!("Provider '{}' is not available", args.provider))?;
        Ok(json!({"provider": args.provider, "models": models}))
    }

    fn inspect_provider(&self, args: InspectProviderArgs) -> Outcome {
        let (provider, model) = provider_model(&args.provider)?;
        self.scoped_cwd(args.cwd.as_deref())?;
        let summary = providers(self.daemon)
            .into_iter()
            .find(|p| p["id"] == provider.as_str())
            .ok_or_else(|| format!("Provider '{provider}' is unavailable"))?;
        if summary["enabled"] == false {
            return Err(format!("Provider '{provider}' is disabled"));
        }
        if summary["status"] != "available" {
            return Err((summary["error"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Provider '{provider}' is unavailable")));
        }
        let selected = (args.settings.as_ref())
            .and_then(|s| s.get("model").and_then(Value::as_str).map(str::to_string))
            .or(model);
        Ok(json!({
            "provider": provider, "label": summary["label"], "description": summary["description"],
            "enabled": summary["enabled"], "status": summary["status"], "modes": summary["modes"],
            "selectedModel": selected, "features": [],
        }))
    }

    fn cadence(cron: &str, timezone: Option<&str>) -> Result<Cadence, String> {
        let expression = cron.trim();
        if expression.is_empty() {
            return Err("cron is required".into());
        }
        let cadence = Cadence::Cron {
            expression: expression.into(),
            timezone: timezone
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string),
        };
        schedules::validate(&cadence)?;
        Ok(cadence)
    }

    fn expiry(expires_in: Option<&str>) -> Result<Option<String>, String> {
        expires_in
            .map(|text| duration_ms(text).map(|ms| clock::iso_from_ms(clock::now_ms() + ms)))
            .transpose()
    }

    /// A new-agent schedule's target, from the caller's own setup when
    /// there is a caller (Paseo's `resolveNewAgentScheduleTarget`).
    fn new_agent_target(
        &self,
        provider: Option<&str>,
        cwd: Option<&str>,
        isolation: Option<&str>,
    ) -> Result<Target, String> {
        let mut config = Map::new();
        match self.caller_agent()? {
            Some(parent) => {
                let (provider, model) = match provider {
                    Some(text) => provider_model(text)?,
                    None => (parent.provider.clone(), parent.model.clone()),
                };
                if provider == parent.provider
                    && let Some(mode) = &parent.current_mode_id
                {
                    config.insert("modeId".into(), mode.clone().into());
                }
                if let Some(model) = model {
                    config.insert("model".into(), model.into());
                }
                if let Some(thinking) = &parent.thinking_option_id {
                    config.insert("thinkingOptionId".into(), thinking.clone().into());
                }
                let cwd = cwd.map(str::trim).filter(|c| !c.is_empty());
                config.insert("provider".into(), provider.into());
                config.insert(
                    "cwd".into(),
                    cwd.map(expand).unwrap_or_else(|| parent.cwd.clone()).into(),
                );
            }
            None => {
                let text = provider
                    .filter(|p| !p.trim().is_empty())
                    .ok_or("provider is required when target is new-agent")?;
                let (provider, model) = provider_model(text)?;
                let cwd = match cwd.map(str::trim).filter(|c| !c.is_empty()) {
                    Some(cwd) => expand(cwd),
                    None => std::env::current_dir()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| "/".into()),
                };
                config.insert("provider".into(), provider.into());
                config.insert("cwd".into(), cwd.into());
                if let Some(model) = model {
                    config.insert("model".into(), model.into());
                }
            }
        }
        if let Some(isolation) = isolation {
            config.insert("isolation".into(), isolation.into());
        }
        Ok(Target::NewAgent { config })
    }

    fn create_schedule(&self, args: CreateScheduleArgs) -> Outcome {
        let cadence = Self::cadence(&args.cron, args.timezone.as_deref())?;
        let target = self.new_agent_target(
            args.provider.as_deref(),
            args.cwd.as_deref(),
            args.isolation.as_deref(),
        )?;
        let expires = Self::expiry(args.expires_in.as_deref())?;
        let schedule = schedules::create_or_replace(
            self.daemon,
            args.name,
            &args.prompt,
            cadence,
            target,
            args.max_runs,
            expires,
        )?;
        Ok(schedule.summary())
    }

    fn create_heartbeat(&self, args: HeartbeatArgs) -> Outcome {
        let caller = self
            .caller
            .ok_or("create_heartbeat requires an agent-scoped session")?;
        self.caller_agent()?;
        let cadence = Self::cadence(&args.cron, args.timezone.as_deref())?;
        let expires = Self::expiry(args.expires_in.as_deref())?;
        let target = Target::Agent {
            agent_id: caller.to_string(),
        };
        let schedule = schedules::create_or_replace(
            self.daemon,
            args.name,
            &args.prompt,
            cadence,
            target,
            args.max_runs,
            expires,
        )?;
        Ok(schedule.summary())
    }

    /// A heartbeat of the caller's own.
    fn own_heartbeat(&self, id: &str) -> Result<Schedule, String> {
        let caller = self
            .caller
            .ok_or("Heartbeat operations require an agent-scoped session")?;
        let schedule = self.daemon.schedules.get_or_not_found(id)?;
        match &schedule.target {
            Target::Agent { agent_id } if agent_id == caller => Ok(schedule),
            Target::Agent { .. } => {
                Err(format!("Heartbeat {id} does not belong to caller {caller}"))
            }
            Target::NewAgent { .. } => Err(format!("Heartbeat not found: {id}")),
        }
    }

    /// A schedule that starts new agents (heartbeats are not "schedules"
    /// to these tools).
    fn new_agent_schedule(&self, id: &str) -> Result<Schedule, String> {
        let schedule = self.daemon.schedules.get_or_not_found(id)?;
        match schedule.target {
            Target::NewAgent { .. } => Ok(schedule),
            Target::Agent { .. } => Err(format!("Schedule not found: {id}")),
        }
    }

    fn update_schedule(&self, args: UpdateScheduleArgs) -> Outcome {
        self.new_agent_schedule(&args.id)?;
        let cron = args
            .cron
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let timezone = args
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if timezone.is_some() && cron.is_none() {
            return Err("timezone can only be used with cron".into());
        }
        if args.expires_in.is_some() && args.clear_expires == Some(true) {
            return Err("Specify at most one of expiresIn or clearExpires".into());
        }
        let mut fields = json!({"scheduleId": args.id});
        if let Some(cron) = cron {
            fields["cadence"] =
                serde_json::to_value(Self::cadence(cron, timezone)?).map_err(|e| e.to_string())?;
        }
        if let Some(name) = args.name {
            fields["name"] = name.into();
        }
        if let Some(prompt) = args.prompt {
            fields["prompt"] = prompt.into();
        }
        if let Some(max_runs) = args.max_runs {
            fields["maxRuns"] = max_runs.into();
        }
        if let Some(at) = Self::expiry(args.expires_in.as_deref())? {
            fields["expiresAt"] = at.into();
        } else if args.clear_expires == Some(true) {
            fields["expiresAt"] = Value::Null;
        }
        let mut patch = Map::new();
        if let Some(text) = &args.provider {
            let (provider, model) = provider_model(text)?;
            patch.insert("provider".into(), provider.into());
            if let Some(model) = model {
                patch.insert("model".into(), model.into());
            }
        }
        if let Some(model) = args.model {
            patch.insert("model".into(), model.into());
        }
        if let Some(mode) = args.mode {
            patch.insert("modeId".into(), mode.into());
        }
        if let Some(cwd) = args.cwd {
            patch.insert("cwd".into(), cwd.into());
        }
        if !patch.is_empty() {
            fields["newAgentConfig"] = Value::Object(patch);
        }
        value(&schedules::update_from(self.daemon, fields)?)
    }
}

/// Paseo's `curateProjectedActivityEntries`, over crusteo's timeline
/// items and its tool labels.
pub(super) fn curate(items: &[&fleet::timeline::Item], cwd: &str) -> Vec<String> {
    use fleet::timeline::ItemKind;
    let mut lines = Vec::new();
    for item in items {
        match &item.kind {
            ItemKind::User { text, .. } => lines.push(format!("[User] {}", text.trim())),
            ItemKind::Assistant { text, .. } if !text.trim().is_empty() => {
                lines.push(text.trim().to_string())
            }
            ItemKind::Thought { text, .. } if !text.trim().is_empty() => {
                lines.push(format!("[Thought] {}", text.trim()))
            }
            ItemKind::Tool(tool) => {
                let display = fleet::display::tool_display(tool, cwd);
                let summary = (display.summary.as_deref())
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s.chars().count() > 200 {
                            format!("{}...", s.chars().take(197).collect::<String>())
                        } else {
                            s
                        }
                    });
                lines.push(match summary {
                    Some(summary) => format!("[{}] {summary}", display.name),
                    None => format!("[{}]", display.name),
                });
                if let Some(message) = &tool.agent_message
                    && !message.text.trim().is_empty()
                {
                    lines.push(message.text.trim().to_string());
                }
            }
            ItemKind::Todo { items, .. } => {
                lines.push("[Tasks]".into());
                for task in items {
                    let mark = if task.status == "completed" {
                        "[x]"
                    } else {
                        "[ ]"
                    };
                    lines.push(format!("- {mark} {}", task.text));
                }
            }
            ItemKind::Notification { level, message } if level == "error" => {
                lines.push(format!("[Error] {message}"))
            }
            ItemKind::Compaction { .. } => lines.push("[Compacted]".into()),
            // As Paseo 0.19.1's activity curator words it.
            ItemKind::ProviderSwitch { from, to, .. } => {
                lines.push(format!("[Switched provider: {from} -> {to}]"))
            }
            _ => {}
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_as_paseos() {
        assert_eq!(duration_ms("90"), Ok(90_000));
        assert_eq!(duration_ms("2h30m"), Ok(9_000_000));
        assert_eq!(duration_ms("45s"), Ok(45_000));
        assert!(duration_ms("soon").is_err());
    }

    #[test]
    fn provider_and_model_split_on_the_slash() {
        assert_eq!(provider_model("codex"), Ok(("codex".into(), None)));
        assert_eq!(
            provider_model(" codex/gpt-6.1-sol "),
            Ok(("codex".into(), Some("gpt-6.1-sol".into())))
        );
        assert!(provider_model("codex/").is_err());
    }

    #[test]
    fn paths_resolve_against_the_caller() {
        let base = std::env::temp_dir().join("repo");
        let base = base.to_string_lossy();
        assert_eq!(
            Path::new(&under(&base, "sub")),
            Path::new(&*base).join("sub")
        );
        let elsewhere = std::env::temp_dir().join("elsewhere");
        let elsewhere = elsewhere.to_string_lossy();
        assert_eq!(under(&base, &elsewhere), elsewhere);
    }
}
