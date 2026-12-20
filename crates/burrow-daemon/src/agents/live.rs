//! One agent session: the provider's events turned into turns, permissions and
//! attention, and the runtime state the agent manager drives.
//!
//! A session starts lazily ([`ensure_live`]), runs in its own task
//! ([`drive`]), and ends when the provider says so: what it left running is
//! closed, and the agent is marked closed until a prompt resumes it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_protocol::directory::{ActiveTurn, AgentStatus, AttentionReason};
use burrow_provider::{
    Command, Origin, Provider, ProviderEvent, ProviderInfo, SessionSpec, SteerAnswer, TurnToken,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, warn};

use super::cell::{ActiveRun, AgentCell, Happened, Run, RunState};
use super::inbox::Facts;
use super::permissions::{attention, resolved};
use super::placement::{AGENT_UNSET, agent_env};
use super::turn::{CancelCause, Pending, Retire, TurnKey, TurnOutcome};
use super::{Offered, capabilities, last_turn_number, modes, publish, record, stream, update};
use crate::clock;
use crate::coalesce::{Coalescer, Entry, coalescable};
use crate::daemon::Daemon;
use crate::store::StoreEvent;

/// How long an interrupt may take before the daemon gives up on it.
const INTERRUPT_GRACE: Duration = Duration::from_secs(15);
/// The same for a Stop, whose turn is then ended anyway ([`force_stop`]):
/// before crusteo gives up on the request, at 15 s, so it hears that the
/// agent stopped.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// A running agent: the session's command channel and turn state.
pub(super) struct Live {
    /// Which of the agent's sessions this is ([`super::cell::AgentCell`]).
    pub(super) generation: u64,
    pub(super) commands: mpsc::UnboundedSender<Command>,
    pub(super) provider: Arc<dyn Provider>,
    /// Which install of the provider's CLI it runs ([`super::Offered`]).
    pub(super) install: u64,
    pub(super) info: ProviderInfo,
    /// The agent's cell, which holds its run ([`Live::run`]).
    pub(super) cell: Arc<AgentCell>,
    /// The run a session has once another has replaced it: its own, so
    /// what it still says touches nothing of the new one's.
    orphan: Mutex<RunState>,
    /// Set once the session has ended and its CLI is gone.
    pub(super) ended: watch::Sender<bool>,
    /// When it last did anything: a provider event, or a send.
    pub(super) active_at: Mutex<Instant>,
    /// Held while the session's event loop handles one event. A provider
    /// switch takes it to let go of the session ([`Live::detach`]), so no
    /// event of the old provider lands after the switch's row.
    gate: Mutex<()>,
    /// Set once a provider switch or a Stop its CLI ignored let go of the
    /// session: what the CLI says from then on touches nothing of the agent's.
    detached: std::sync::atomic::AtomicBool,
    /// Set by a Stop that ends the CLI ([`force_stop`]): whoever waits for an
    /// interrupt of its turn gives up, and lets go of the agent's lock.
    forced: watch::Sender<bool>,
    /// Rows the event loop holds to run together ([`Coalescer`]): written
    /// when it flushes them, or by a switch letting go of the session.
    held: Mutex<Coalescer>,
    /// The reply being written, for the images it names.
    reply: Mutex<crate::reply_images::Reply>,
}

/// A session's view of the agent's run ([`Live::run`]).
pub(super) enum RunGuard<'a> {
    Cell(std::sync::MutexGuard<'a, Run>),
    Orphan(std::sync::MutexGuard<'a, RunState>),
}

impl std::ops::Deref for RunGuard<'_> {
    type Target = RunState;
    fn deref(&self) -> &RunState {
        match self {
            RunGuard::Cell(run) => &run.state,
            RunGuard::Orphan(state) => state,
        }
    }
}

impl std::ops::DerefMut for RunGuard<'_> {
    fn deref_mut(&mut self) -> &mut RunState {
        match self {
            RunGuard::Cell(run) => &mut run.state,
            RunGuard::Orphan(state) => state,
        }
    }
}

/// Starts the agent's provider session if it is not running (lazy load).
pub(super) fn ensure_live(daemon: &Arc<Daemon>, agent_id: &str) -> Result<Arc<Live>, String> {
    // Held while the session starts, so two senders start one session.
    let mut cells = daemon.agents.cells_map();
    let cell = daemon.agents.cell_in(&mut cells, agent_id);
    if let Some(live) = cell.session() {
        return Ok(live);
    }
    let (snapshot, provider_config, turn_counter) = daemon.apply(|store| {
        let snapshot = store.agents.get(agent_id).cloned();
        let config = store.provider_config(agent_id).cloned();
        let counter = last_turn_number(store, agent_id);
        ((snapshot, config, counter), Vec::new())
    });
    let snapshot = snapshot.ok_or_else(|| format!("Agent not found: {agent_id}"))?;
    let offered = daemon.agents.offered(&snapshot.provider).ok_or_else(|| {
        format!(
            "Agent {agent_id} references unavailable provider '{}'",
            snapshot.provider
        )
    })?;
    let provider = &offered.provider;
    let resume = snapshot
        .persistence
        .as_ref()
        .and_then(|p| p["sessionId"].as_str())
        .map(str::to_string);
    let spec = SessionSpec {
        cwd: snapshot.cwd.clone(),
        model: snapshot.model.clone(),
        mode_id: snapshot.current_mode_id.clone(),
        thinking_option_id: snapshot.thinking_option_id.clone(),
        resume,
        system_prompt: provider_config
            .as_ref()
            .and_then(|c| c["systemPrompt"].as_str())
            .map(str::to_string),
        env: agent_env(
            daemon,
            agent_id,
            &snapshot.cwd,
            snapshot.workspace_id.as_deref(),
            provider_config.as_ref(),
        ),
        unset: AGENT_UNSET.iter().map(|key| key.to_string()).collect(),
        // Paseo's tools, as `paseo`; providers that take MCP servers use it.
        mcp_servers: crate::mcp::servers_for(daemon, agent_id),
    };
    if let Some(session_id) = &spec.resume {
        import_history(daemon, agent_id, provider, &spec.cwd, session_id);
    }
    let opening = provider.opening_items(&spec);
    let session = provider.start(spec).map_err(|err| err.to_string())?;
    for item in opening {
        record(daemon, agent_id, None, item);
    }
    let live = install(&cell, &offered, session.commands, turn_counter);
    drop(cells);
    run_session(daemon, agent_id, &cell, &live, Vec::new(), session.events);
    Ok(live)
}

/// A session Burrow never recorded (started elsewhere, or imported and not
/// opened since): its conversation is taken from the provider's own
/// records, once, while the agent's timeline is empty.
pub(super) fn import_history(
    daemon: &Daemon,
    agent_id: &str,
    provider: &Arc<dyn Provider>,
    cwd: &str,
    session_id: &str,
) {
    let empty = daemon.apply(|store| {
        let empty = (store.ensure_timeline(agent_id)).is_some_and(|t| t.rows().is_empty());
        (empty, Vec::new())
    });
    if !empty {
        return;
    }
    let history = provider.history(cwd, session_id);
    daemon.apply(|store| {
        let events = (history.into_iter())
            .filter_map(|entry| {
                let at = entry.timestamp.unwrap_or_else(clock::now_iso);
                store.append_timeline(agent_id, entry.item, None, at)
            })
            .collect();
        ((), events)
    });
}

/// Makes a session the agent's: a new generation, its run started afresh,
/// in the cell's slot. Its event loop is not running yet ([`run_session`]).
pub(super) fn install(
    cell: &Arc<AgentCell>,
    offered: &Offered,
    commands: mpsc::UnboundedSender<Command>,
    turn_counter: u64,
) -> Arc<Live> {
    let generation = cell.next_generation();
    cell.start_run(generation, turn_counter);
    let live = Arc::new(Live {
        generation,
        commands,
        provider: offered.provider.clone(),
        install: offered.install,
        info: offered.provider.info(),
        cell: cell.clone(),
        orphan: Mutex::new(RunState::default()),
        ended: watch::channel(false).0,
        active_at: Mutex::new(Instant::now()),
        gate: Mutex::new(()),
        detached: Default::default(),
        forced: watch::channel(false).0,
        held: Mutex::new(Coalescer::default()),
        reply: Default::default(),
    });
    cell.set_session(live.clone());
    live
}

/// The agent's record says its session `live` is open, and the session's
/// event loop and the agent's pump run. `early`: what the session said
/// before it was the agent's (a switch waits for its new session to be up),
/// handled first.
pub(super) fn run_session(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &Arc<AgentCell>,
    live: &Arc<Live>,
    early: Vec<ProviderEvent>,
    events: mpsc::UnboundedReceiver<ProviderEvent>,
) {
    let info = live.info.clone();
    // Published before the event loop runs. A turn the CLI starts while
    // this returns would otherwise be overwritten with idle.
    update(daemon, agent_id, |agent| {
        if matches!(
            agent.status,
            AgentStatus::Initializing | AgentStatus::Closed | AgentStatus::Running
        ) {
            agent.status = AgentStatus::Idle;
        }
        agent.active_turn = None;
        agent.capabilities = capabilities(&info);
        agent.cli = super::live_cli(live, None);
        // A provider that lists no modes up front (ACP) reports the session's.
        if !info.modes.is_empty() {
            agent.available_modes = modes(&info);
        }
        if agent.current_mode_id.is_none() {
            agent.current_mode_id = info.default_mode_id.clone();
        }
    });
    super::pump::ensure(daemon, agent_id, cell);
    tokio::spawn(drive(
        daemon.clone(),
        agent_id.to_string(),
        live.clone(),
        early,
        events,
    ));
    // For tests: the session is open and its snapshot is published. A turn
    // the CLI starts here is the agent's.
    daemon.pause("session-open");
}

// --- the event loop of one session ------------------------------------------

async fn drive(
    daemon: Arc<Daemon>,
    agent_id: String,
    live: Arc<Live>,
    early: Vec<ProviderEvent>,
    mut events: mpsc::UnboundedReceiver<ProviderEvent>,
) {
    let mut early = early.into_iter();
    loop {
        let event = match early.next() {
            Some(event) => Some(event),
            None => {
                let deadline = live.held().deadline();
                tokio::select! {
                    event = events.recv() => event,
                    _ = sleep_until_opt(deadline), if deadline.is_some() => {
                        let _gate = live.gate();
                        if !live.is_detached() {
                            live.flush_whole(&daemon, &agent_id);
                        }
                        continue;
                    }
                }
            }
        };
        let Some(event) = event else { break };
        debug!(agent_id, ?event, "provider event");
        // One event at a time, under the session's gate: a provider switch
        // letting go of the session waits for the event, and from then on
        // what the old CLI says is not the agent's (Codex's M7 review 4,
        // Gemini's 1). It is only waited out to its end.
        let _gate = live.gate();
        if live.is_detached() {
            if matches!(event, ProviderEvent::Exited { .. }) {
                break;
            }
            continue;
        }
        live.touch();
        if let ProviderEvent::Item { turn, item } = event {
            // A row names its turn as the adapter does; one that names
            // none is the running turn's.
            let turn = match turn {
                Some(token) => {
                    let public = live.run().public_turn(&token).map(str::to_string);
                    Some(public.unwrap_or(token))
                }
                None => active_turn(&live),
            };
            // The CLI is at work on the turn: it has started.
            if let Some(turn) = &turn {
                heard(&daemon, &agent_id, &live, turn);
            }
            // A tool of its own, as it happens, before rows are coalesced:
            // finish notices weigh it against a report to the caller (an
            // agent's message steered in is not one, `observation.ts:84-91`
            // at v0.19.1).
            if item["type"] == "tool_call" && item.get("agentMessage").is_none() {
                let text = |key: &str| item[key].as_str().unwrap_or_default().to_string();
                live.cell.happened(Happened::ToolCall {
                    call_id: text("callId"),
                    name: text("name"),
                    running: item["status"] == "running",
                });
            }
            if coalescable(&item) {
                let full = live.held().push(turn, item, Instant::now());
                if full {
                    live.flush_whole(&daemon, &agent_id);
                }
            } else {
                live.flush_held(&daemon, &agent_id);
                live.record(&daemon, &agent_id, turn, item);
            }
            continue;
        }
        // Some CLIs report usage in the middle of a sentence.
        let aside = matches!(
            event,
            ProviderEvent::UsageUpdated { .. }
                | ProviderEvent::RuntimeInfo { .. }
                | ProviderEvent::BackgroundWork { .. }
                | ProviderEvent::ModeChanged { .. }
                | ProviderEvent::ModesAvailable { .. }
        );
        if aside {
            live.flush_whole(&daemon, &agent_id);
        } else {
            live.flush_held(&daemon, &agent_id);
        }
        if !on_event(&daemon, &agent_id, &live, event) {
            break;
        }
    }
    {
        let _gate = live.gate();
        if !live.is_detached() {
            live.flush_held(&daemon, &agent_id);
        }
    }
    // Marked first, so what holds the gate (a prompt starting, an interrupt)
    // sees the end and lets go.
    live.ended.send_replace(true);
    // For tests: the end is marked and nothing is cleaned up yet (B6).
    daemon.pause("session-exit");
    // Under the agent's lock, so a prompt starting a turn is not halfway
    // through. A sender that got the lock first may have cleaned it up.
    // The session's own cell: a deleted agent's is not in the registry.
    let gate = live.cell.op.lock().await;
    session_exited(&daemon, &agent_id, &live);
    drop(gate);
}

/// Cleans up after a session whose CLI has ended: whatever was running is
/// over, and the agent is closed. What waits in the agent's inbox stays: the
/// turn's end releases it, and the batch starts a new CLI once this cleanup
/// lets go of the agent's lock. Called under that lock by whoever finds the
/// ended session first, the session's own event loop or a sender; done
/// once, for the session still registered, so a session started after it is
/// not the one marked closed.
pub(super) fn session_exited(daemon: &Arc<Daemon>, agent_id: &str, live: &Arc<Live>) {
    let still_registered = daemon
        .agents
        .live(agent_id)
        .is_some_and(|current| Arc::ptr_eq(&current, live));
    if still_registered {
        debug!(
            agent_id,
            generation = live.generation,
            "the agent's CLI session ended"
        );
        finish_turn(daemon, agent_id, live, None, TurnEnd::Closed);
        deny_pending(daemon, agent_id, live);
        update(daemon, agent_id, |agent| {
            agent.status = AgentStatus::Closed;
            agent.active_turn = None;
            agent.pending_permissions.clear();
            agent.cli = None;
        });
        // Who follows the agent learns it closed (Paseo's terminal `closed`
        // state, `observation-stream.ts:17-23` at v0.19.1).
        live.cell.happened(Happened::Closed);
        // Forgotten last: until then, a sender finds this session and
        // waits for the lock.
        daemon.agents.forget(agent_id);
        daemon.waiting.changed(agent_id);
    } else {
        // Let go of already, or replaced: what it asked since goes too.
        deny_pending(daemon, agent_id, live);
    }
}

/// What a request still pending is denied with when its session goes.
const SESSION_ENDED: &str = "Session ended";

/// Denies every question and permission request the session still has
/// pending: those asked with no turn running, and those of a turn that is
/// going with the session. Called as the session ends or is let go of, so
/// none outlives the CLI that asked it.
pub(super) fn deny_pending(daemon: &Daemon, agent_id: &str, live: &Live) {
    let mut state = live.run();
    let pending = state.take_all_pending();
    deny_all(daemon, agent_id, live, pending, SESSION_ENDED);
}

/// Tells clients each of `pending` is denied, with `message`. Called with
/// the run held, so the agent's record and the run agree.
fn deny_all(daemon: &Daemon, agent_id: &str, live: &Live, pending: Vec<Pending>, message: &str) {
    for pending in pending {
        let denied = json!({"behavior": "deny", "message": message});
        resolved(daemon, live, agent_id, &pending.client_id, denied);
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The CLI said something of the turn `turn`: the first time, the turn is
/// taken up, and the agent's cell keeps that it began.
fn heard(daemon: &Daemon, agent_id: &str, live: &Live, turn: &str) {
    let mut state = live.run();
    let first = state.heard(turn);
    let current = matches!(state, RunGuard::Cell(_));
    drop(state);
    if first && current {
        began(daemon, agent_id, live, turn);
    }
}

/// The CLI began the turn `turn`: the cell keeps it, and the turn's prompts
/// are taken up from there. One that carried the chat's history after a
/// switch took it ([`super::switch::handed_off`]).
fn began(daemon: &Daemon, agent_id: &str, live: &Live, turn: &str) {
    let at = (live.cell).happened(Happened::TurnStarted {
        turn: turn.to_string(),
    });
    // Known as begun before its prompts are taken up: who waits on them
    // reads it so.
    live.cell.began(turn);
    live.cell.took_up(turn, at);
    let state = live.run();
    let run = state.run.as_ref().filter(|run| run.turn_id == turn);
    let handoff = run.is_some_and(|run| run.handoff);
    let receipt = run.and_then(|run| run.receipt.clone());
    drop(state);
    if handoff {
        super::switch::handed_off(daemon, agent_id);
    }
    // A queued switch's first turn went: its receipt is complete
    // (`complete` on delivery, `message-receipts/index.ts:60-66`).
    if let Some((message_id, fingerprint)) = receipt {
        let completed = super::switch::Receipt {
            fingerprint,
            completed: true,
        };
        super::switch::keep_receipt(daemon, agent_id, &message_id, completed);
    }
}

pub(super) fn active_turn(live: &Live) -> Option<String> {
    live.run().active_turn().map(str::to_string)
}

/// The turn running, if any: its public id, and what its adapter calls it.
pub(super) fn active_run(live: &Live) -> Option<(String, TurnToken)> {
    let state = live.run();
    let run = state.run.as_ref()?;
    Some((run.turn_id.clone(), run.token.clone()))
}

enum TurnEnd {
    Completed(Option<Value>),
    Failed {
        error: String,
        code: Option<String>,
        diagnostic: Option<String>,
    },
    Canceled(String),
    Closed,
}

impl TurnEnd {
    /// The outcome the turn's waiters learn; `cause`, why it was cut off,
    /// if someone asked.
    fn outcome(&self, cause: Option<CancelCause>) -> TurnOutcome {
        match self {
            TurnEnd::Completed(usage) => TurnOutcome::Completed {
                usage: usage.clone(),
            },
            TurnEnd::Failed {
                error,
                code,
                diagnostic,
            } => TurnOutcome::Failed {
                error: error.clone(),
                code: code.clone(),
                diagnostic: diagnostic.clone(),
            },
            TurnEnd::Canceled(reason) => TurnOutcome::Canceled {
                cause: cause.unwrap_or(CancelCause::Provider),
                reason: reason.clone(),
            },
            TurnEnd::Closed => TurnOutcome::SessionClosed,
        }
    }
}

/// Handles one non-item provider event. Returns false when the session is over.
fn on_event(daemon: &Arc<Daemon>, agent_id: &str, live: &Arc<Live>, event: ProviderEvent) -> bool {
    let provider = live.info.id.clone();
    match event {
        ProviderEvent::SessionStarted { session_id, model } => {
            let changed = update(daemon, agent_id, |agent| {
                agent.persistence = Some(json!({
                    "provider": provider, "sessionId": session_id, "nativeHandle": session_id,
                    "metadata": {"provider": provider, "cwd": agent.cwd,
                                   "modeId": agent.current_mode_id, "model": agent.model},
                }));
                let mut runtime = json!({
                    "provider": provider, "sessionId": session_id,
                    "model": agent.model, "modeId": agent.current_mode_id,
                });
                if let Some(model) = &model {
                    runtime["extra"] = json!({"runtimeModel": model});
                }
                agent.runtime_info = Some(runtime);
            });
            if changed.is_some() {
                stream(
                    daemon,
                    agent_id,
                    json!({"type": "thread_started", "sessionId": session_id, "provider": provider}),
                );
            }
        }
        ProviderEvent::BackgroundWork { running, wakes } => {
            let (current, before) = {
                let mut state = live.run();
                state.background = running;
                let before = std::mem::replace(&mut state.wakes, wakes);
                (matches!(state, RunGuard::Cell(_)), before)
            };
            // A followed agent may have settled (`crate::mcp::finish`).
            if current && wakes != before {
                live.cell.happened(Happened::BackgroundWork { wakes });
            }
            daemon.waiting.changed(agent_id);
        }
        ProviderEvent::Steered { message_id, answer } => {
            // The steer's own turn: one answered after that turn ended has
            // nobody waiting, and was told so by the turn's end.
            let waiting = {
                let mut state = live.run();
                match state.run.as_mut() {
                    Some(run) => {
                        let turn_id = run.turn_id.clone();
                        let steer = run.take_steer(&message_id);
                        if answer == SteerAnswer::Joined
                            && steer.as_ref().is_some_and(|steer| !steer.notice_only)
                        {
                            run.notice_only = false;
                        }
                        steer.map(|steer| (turn_id, steer))
                    }
                    None => None,
                }
            };
            let Some((turn_id, mut steer)) = waiting else {
                debug!(agent_id, message_id, ?answer, "an answer to no steer");
                return true;
            };
            if answer == SteerAnswer::Joined {
                // Taken up here, before anything the CLI says after it:
                // the pump binds its prompts only once it hears the answer
                // (Gemini's M6c review 3, Codex's 7).
                live.cell.joined(&message_id);
                // Its prompts are in the turn: one row each, here, so they
                // come before whatever the CLI says next.
                for row in std::mem::take(&mut steer.rows) {
                    record(daemon, agent_id, Some(turn_id.clone()), row);
                }
                update(daemon, agent_id, |agent| {
                    let now = clock::now_iso();
                    agent.last_user_message_at = Some(now.clone());
                    agent.last_activity_at = Some(now);
                });
            }
            steer.answer(answer);
        }
        ProviderEvent::TurnStarted { turn, origin } => {
            let (started, heard) = {
                let mut state = live.run();
                let current = matches!(state, RunGuard::Cell(_));
                let started = match (origin, turn) {
                    // The foreground turn the manager already announced:
                    // nothing new, but it has started now.
                    (Origin::Prompt, Some(turn)) if state.run.is_some() => {
                        let public = state.public_turn(&turn).map(str::to_string);
                        let heard = public.filter(|public| state.heard(public));
                        drop(state);
                        if let (Some(turn), true) = (heard, current) {
                            began(daemon, agent_id, live, &turn);
                        }
                        return true;
                    }
                    (Origin::Prompt, Some(turn)) => {
                        state.run = Some(ActiveRun::new(turn.clone()));
                        Some(turn)
                    }
                    // A run the CLI started by itself: it gets a public id,
                    // and is known to its adapter by the token.
                    (_, token) => state.start_own(token),
                };
                let heard = (started.as_deref()).is_some_and(|turn| state.heard(turn) && current);
                (started, heard)
            };
            if let (Some(turn), true) = (&started, heard) {
                began(daemon, agent_id, live, turn);
            }
            if let Some(turn) = started {
                let now = clock::now_iso();
                stream(
                    daemon,
                    agent_id,
                    json!({"type": "turn_started", "provider": provider, "turnId": turn}),
                );
                update(daemon, agent_id, |agent| {
                    agent.status = AgentStatus::Running;
                    agent.last_error = None;
                    agent.active_turn = Some(ActiveTurn {
                        turn_id: turn,
                        started_at: Some(now),
                    });
                });
            }
        }
        ProviderEvent::Item { .. } => {}
        ProviderEvent::PermissionRequested { id, request } => {
            // A request that names its own id keeps it (ACP's are UUIDs).
            let client_id = request["id"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("permission-{}", uuid::Uuid::new_v4()));
            let mut request = match request {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            request.insert("id".into(), client_id.clone().into());
            request
                .entry("provider")
                .or_insert_with(|| provider.clone().into());
            let request = Value::Object(request);
            // The running turn's, or the session's when none runs.
            let first = live.run().ask(Pending {
                client_id: client_id.clone(),
                provider_id: id,
                request: request.clone(),
            });
            let agent = update(daemon, agent_id, |agent| {
                agent.pending_permissions.push(request.clone());
            });
            live.cell.happened(Happened::PermissionRequested {
                request: request.clone(),
            });
            stream(
                daemon,
                agent_id,
                json!({"type": "permission_requested", "provider": provider, "request": request}),
            );
            publish(
                daemon,
                vec![StoreEvent::Session {
                    kind: "agent_permission_request",
                    payload: json!({"agentId": agent_id, "request": request}),
                }],
            );
            if first && let Some(agent) = agent {
                attention(daemon, &agent, AttentionReason::Permission);
            }
        }
        ProviderEvent::PermissionCanceled { id } => {
            let withdrawn = live.run().take_pending(|pending| pending.provider_id == id);
            if let Some(pending) = withdrawn {
                let denied = json!({"behavior": "deny", "message": "Permission request canceled"});
                resolved(daemon, live, agent_id, &pending.client_id, denied);
            }
        }
        ProviderEvent::ModeChanged { mode_id } => {
            update(daemon, agent_id, |agent| {
                agent.current_mode_id = Some(mode_id);
            });
        }
        ProviderEvent::ModesAvailable { modes: listed } => {
            let info = ProviderInfo {
                modes: listed,
                ..ProviderInfo::default()
            };
            update(daemon, agent_id, |agent| {
                agent.available_modes = modes(&info);
            });
        }
        ProviderEvent::RuntimeInfo { info } => {
            update(daemon, agent_id, |agent| {
                // Paseo's `resolveEffectiveThinkingOptionId`: the runtime's
                // value wins whenever it has one, even `null`.
                if let Some(thinking) = info.get("thinkingOptionId") {
                    agent.effective_thinking_option_id = thinking.as_str().map(str::to_string);
                }
                agent.runtime_info = Some(info);
            });
        }
        ProviderEvent::UsageUpdated { usage } => {
            update(daemon, agent_id, |agent| {
                agent.last_usage = Some(usage);
            });
        }
        ProviderEvent::TurnCompleted { turn, usage } => {
            finish_turn(daemon, agent_id, live, turn, TurnEnd::Completed(usage));
        }
        ProviderEvent::TurnFailed {
            turn,
            error,
            code,
            diagnostic,
        } => {
            finish_turn(
                daemon,
                agent_id,
                live,
                turn,
                TurnEnd::Failed {
                    error,
                    code,
                    diagnostic,
                },
            );
        }
        ProviderEvent::TurnCanceled { turn, reason } => {
            finish_turn(daemon, agent_id, live, turn, TurnEnd::Canceled(reason));
        }
        ProviderEvent::Exited { error } => {
            if let Some(error) = error {
                warn!(agent_id, %error, "provider session ended with an error");
            }
            return false;
        }
    }
    true
}

fn finish_turn(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    live: &Arc<Live>,
    turn: Option<String>,
    end: TurnEnd,
) {
    // Held until the agent's record says the turn ended and its outcome is
    // published, so no turn starts in between and no wait for the turn
    // learns of its end before the record has it (B3, B6).
    let mut state = live.run();
    let Some(active) = state.run.as_ref() else {
        return; // already finished: a repeated terminal event
    };
    if turn.as_ref().is_some_and(|t| *t != active.token) {
        return; // a stale terminal event for an older turn
    }
    let Some(mut run) = state.run.take() else {
        return;
    };
    let (turn_id, replacing) = (run.turn_id.clone(), run.replacing());
    // What the turn asked ends with it, however it ended: a turn cut off
    // may end as completed, and its question must not outlive it. What was
    // asked with no turn running is the session's, and stays.
    let provider = live.info.id.clone();
    let deny = match &end {
        TurnEnd::Completed(_) => "Turn ended",
        TurnEnd::Failed { .. } => "Turn failed",
        TurnEnd::Canceled(_) => "Interrupted",
        TurnEnd::Closed => SESSION_ENDED,
    };
    deny_all(
        daemon,
        agent_id,
        live,
        std::mem::take(&mut run.permissions),
        deny,
    );
    let event = match &end {
        TurnEnd::Completed(usage) => {
            let mut event =
                json!({"type": "turn_completed", "provider": provider, "turnId": turn_id});
            if let Some(usage) = usage {
                event["usage"] = usage.clone();
            }
            Some(event)
        }
        TurnEnd::Failed {
            error,
            code,
            diagnostic,
        } => {
            let mut parts = vec![if error.trim().is_empty() {
                "Provider run failed".to_string()
            } else {
                error.trim().to_string()
            }];
            if let Some(code) = code.as_deref().filter(|c| !c.trim().is_empty()) {
                parts.push(format!("code: {code}"));
            }
            if let Some(diag) = diagnostic
                .as_deref()
                .filter(|d| !d.trim().is_empty() && *d != error)
            {
                parts.push(diag.to_string());
            }
            // A message of its own, so it does not run on from the reply.
            record(
                daemon,
                agent_id,
                None,
                json!({"type": "assistant_message", "text": format!("[System Error] {}", parts.join("\n\n")),
                       "messageId": format!("{turn_id}:error")}),
            );
            let mut event = json!({"type": "turn_failed", "provider": provider,
                                   "turnId": turn_id, "error": error});
            if let Some(code) = code {
                event["code"] = code.clone().into();
            }
            if let Some(diagnostic) = diagnostic {
                event["diagnostic"] = diagnostic.clone().into();
            }
            Some(event)
        }
        TurnEnd::Canceled(reason) => Some(
            json!({"type": "turn_canceled", "provider": provider, "turnId": turn_id, "reason": reason}),
        ),
        TurnEnd::Closed => None,
    };
    if let Some(event) = event {
        stream(daemon, agent_id, event);
    }
    let failed = matches!(end, TurnEnd::Failed { .. });
    // The reply the turn ended with, for lists and searches: a failed turn
    // shows its error instead and keeps the last good reply.
    let reply = matches!(end, TurnEnd::Completed(_) | TurnEnd::Canceled(_))
        .then(|| daemon.read(|store| super::last_assistant_text(store, agent_id)))
        .filter(|text| !text.trim().is_empty())
        .map(|text| super::preview(&text));
    let cause = run.cancel.clone();
    let outcome = end.outcome(cause.clone());
    // Known before the record says the turn ended, so a notice that sees
    // the record learns how (`crate::mcp::finish`).
    if let RunGuard::Cell(_) = &state {
        live.cell.turn_ended(&turn_id, &outcome);
    }
    let mut raised = None;
    let agent = update(daemon, agent_id, |agent| {
        let was_running = agent.status == AgentStatus::Running;
        agent.active_turn = None;
        // A turn ending is activity; a session closing while idle is not.
        if was_running {
            agent.last_activity_at = Some(clock::now_iso());
        }
        if let Some(reply) = reply {
            agent.last_reply_preview = Some(reply);
        }
        if let TurnEnd::Completed(Some(usage)) = &end {
            let mut merged = agent
                .last_usage
                .as_ref()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(usage) = usage.as_object() {
                merged.extend(usage.clone());
            }
            agent.last_usage = Some(Value::Object(merged));
        }
        if let TurnEnd::Failed { error, .. } = &end {
            agent.last_error = Some(error.clone());
        }
        if replacing && !failed {
            return; // a new turn takes over; stay running, no attention
        }
        agent.status = if failed {
            AgentStatus::Error
        } else if matches!(end, TurnEnd::Closed) {
            AgentStatus::Closed
        } else {
            AgentStatus::Idle
        };
        let unread = agent
            .requires_attention
            .then_some(agent.attention_reason)
            .flatten();
        if !matches!(end, TurnEnd::Closed) {
            // An error outranks an unread finish, which would show the
            // failure as done (Paseo's `raiseErrorAttention`).
            let reason = if failed {
                matches!(unread, None | Some(AttentionReason::Finished))
                    .then_some(AttentionReason::Error)
            } else if was_running {
                Some(AttentionReason::Finished)
            } else {
                None
            };
            match (reason, unread) {
                // The unread finish stays as it was; the notifier knows
                // whether the person heard of it yet.
                (Some(AttentionReason::Finished), Some(AttentionReason::Finished)) => {
                    raised = reason;
                }
                (Some(reason), _) if !agent.requires_attention || failed => {
                    agent.requires_attention = true;
                    agent.attention_reason = Some(reason);
                    agent.attention_timestamp = Some(clock::now_iso());
                    raised = Some(reason);
                }
                _ => {}
            }
        }
    });
    // The inbox hears of the end with the run still held, so what it
    // releases is released for an agent that is idle, and nothing gets in
    // between. A turn a Stop canceled before its CLI said it started gives
    // its prompts back first: they wait, held, for the agent's next prompt.
    // A session another has replaced tells the inbox nothing.
    if let RunGuard::Cell(_) = &state {
        let stopped = matches!(end, TurnEnd::Canceled(_)) && cause == Some(CancelCause::Stop);
        // A queued batch's turn that failed or closed before its CLI took
        // the prompt (the adapters say a turn started only once the CLI has
        // it): the provider refused it, and the queue keeps what it carried,
        // held (a rejected turn start, `AgentTurnStartRejectedError`,
        // `provider-switch-turn.ts:107-133` and `delivery.ts` at v0.19.1;
        // Codex's M7 review 2 and M7b 6, Gemini's M7 2 and M7b 1 and 4).
        // Only prompts not taken up are in `starting`.
        let refused = failed || matches!(end, TurnEnd::Closed);
        let mut back = match stopped || refused {
            true => std::mem::take(&mut run.starting),
            false => Vec::new(),
        };
        // Their rows of this attempt are in the timeline already: a restart
        // that finds them must not take the next attempt as done.
        if !back.is_empty() {
            let upto = daemon.read(|store| super::last_seq(store, agent_id));
            for prompt in &mut back {
                prompt.body.attempted_upto = Some(upto);
            }
        }
        live.cell.turn_settled(&Facts::default(), back);
        // Kept once the record says the turn ended and the inbox heard of
        // it, still under the run: who follows the agent reads its state as
        // the end left it (`crate::mcp::finish`).
        let turn = turn_id.clone();
        let ended = outcome.clone();
        let upto = daemon.read(|store| super::last_seq(store, agent_id));
        // A replacement keeps the agent running: no end of its (Codex's
        // M6c review 15).
        let running = (agent.as_ref()).is_some_and(|a| a.status == AgentStatus::Running);
        let at = live.cell.happened(Happened::TurnEnded {
            turn,
            outcome: ended,
            upto,
            running,
            notice_only: run.notice_only,
        });
        // A turn that ended without its CLI saying it began still had its
        // prompts: they are taken up at its end. A Stop's hand-back made
        // its own wait again first.
        live.cell.took_up(&turn_id, at);
    }
    run.complete(outcome);
    drop(state);
    if let (Some(agent), Some(reason)) = (agent, raised) {
        attention(daemon, &agent, reason);
    }
    // For tests: the turn's end is published, and what waited behind it
    // not yet started.
    daemon.pause("turn-end");
}

/// A turn whose prompt never reached the session, because the session ended
/// as it went: announced, so it is ended for clients (canceled) and the
/// agent is left closed, not running. Nothing when the session's own end
/// closed it already.
pub(super) fn abandon_turn(daemon: &Daemon, agent_id: &str, live: &Live, turn_id: &str) {
    let mut state = live.run();
    if state.active_turn() != Some(turn_id) {
        return;
    }
    let Some(run) = state.run.take() else { return };
    let reason = "the agent's session ended before the prompt reached it";
    let outcome = TurnOutcome::Undelivered {
        reason: reason.into(),
    };
    if let RunGuard::Cell(_) = &state {
        live.cell.turn_ended(turn_id, &outcome);
    }
    stream(
        daemon,
        agent_id,
        json!({"type": "turn_canceled", "provider": live.info.id, "turnId": turn_id,
               "reason": reason}),
    );
    // Kept, as a failed turn's error is, so a wait for this turn, even one
    // asked later, says it was not delivered rather than that it finished.
    record(
        daemon,
        agent_id,
        None,
        json!({"type": "assistant_message",
               "text": format!("[System Error] The prompt was not delivered: {reason}"),
               "messageId": format!("{turn_id}:error")}),
    );
    update(daemon, agent_id, |agent| {
        if agent
            .active_turn
            .as_ref()
            .is_some_and(|t| t.turn_id == turn_id)
        {
            agent.active_turn = None;
        }
        agent.status = AgentStatus::Closed;
    });
    if let RunGuard::Cell(_) = &state {
        let turn = turn_id.to_string();
        let ended = outcome.clone();
        let upto = daemon.read(|store| super::last_seq(store, agent_id));
        live.cell.happened(Happened::TurnEnded {
            turn,
            outcome: ended,
            upto,
            running: false,
            notice_only: run.notice_only,
        });
    }
    run.complete(outcome);
}

/// Whether whoever interrupts a turn holds the agent's operation lock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Holding {
    /// It does: a batch replacing the turn, or a session being let go of.
    Op,
    /// It does not: a Stop, which must not wait behind a batch being sent.
    Nothing,
}

/// Interrupts the running turn, if any, for `cause`, and waits for that
/// turn's own end: not another's, so a turn that ended just before, whose
/// end was still being published, does not pass for it (B3). A Stop also
/// holds the agent's inbox, in the same step that marks the turn as
/// stopped: what waits there, steers and interrupts included, stays until
/// the agent's next prompt. A CLI that exits instead is cleaned up here,
/// under the agent's lock (taken now by a caller that does not hold it), so
/// what the caller reads next says the agent is closed, not running (B6).
pub(super) async fn interrupt(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    live: &Arc<Live>,
    cause: CancelCause,
    holding: Holding,
) -> Result<(), ()> {
    (interrupt_turn(daemon, agent_id, live, cause, holding, None).await).map(drop)
}

/// [`interrupt`], for the turn `only` when it names one: another turn
/// running by now is left alone (a person's steer that replaces the turn
/// that would not take it must not cut off a newer one). Whether a turn was
/// interrupted.
pub(super) async fn interrupt_turn(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    live: &Arc<Live>,
    cause: CancelCause,
    holding: Holding,
    only: Option<&str>,
) -> Result<bool, ()> {
    let (turn_id, token, before, mut completion) = {
        let mut state = live.run();
        let Some(run) = state.run.as_mut() else {
            return Ok(false);
        };
        if only.is_some_and(|only| only != run.turn_id) {
            return Ok(false);
        }
        let before = run.cancel_for(cause.clone());
        debug!(agent_id, turn = %run.turn_id, token = %run.token, origin = ?run.origin,
               "interrupting the agent's turn");
        let waited = (
            run.turn_id.clone(),
            run.token.clone(),
            before,
            run.completion(),
        );
        if cause == CancelCause::Stop
            && let RunGuard::Cell(_) = &state
        {
            let facts = Facts {
                run: Some(TurnKey {
                    generation: live.generation,
                    turn_id: waited.0.clone(),
                }),
                can_steer: live.info.capabilities.steer,
                // Nothing is admitted on a Stop.
                starting: 0,
            };
            live.cell.stopped(&facts);
        }
        waited
    };
    // By the adapter's name for it, so a CLI that has moved on to another
    // turn by the time it reads this leaves that one alone. A turn already
    // asked to end (a replacement is waiting for it, and now a Stop came)
    // is not asked twice.
    if before.is_none() {
        let _ = live.commands.send(Command::Interrupt {
            expected: Some(token),
        });
    }
    let mut ended = live.ended.subscribe();
    let mut forced = live.forced.subscribe();
    let finished = async {
        tokio::select! {
            // Closed: the run was dropped unfinished, with its session's run.
            _ = completion.wait_for(Option::is_some) => {}
            _ = ended.wait_for(|ended| *ended) => {}
        }
    };
    let grace = match cause {
        CancelCause::Stop => STOP_GRACE,
        _ => INTERRUPT_GRACE,
    };
    let gave_up = tokio::select! {
        biased;
        () = finished => false,
        _ = forced.wait_for(|forced| *forced) => true,
        () = tokio::time::sleep(grace) => true,
    };
    if gave_up {
        // Not cut off after all: the turn ends as if nobody had asked. A
        // stronger ask made since (a Stop over this replacement) stands, as
        // does a Stop's own, which ends the turn yet.
        let mut state = live.run();
        if let Some(run) = state.run.as_mut().filter(|run| run.turn_id == turn_id)
            && run.cancel.as_ref() == Some(&cause)
            && cause != CancelCause::Stop
        {
            run.cancel = None;
        }
        return Err(());
    }
    if *live.ended.borrow() {
        let _gate = match holding {
            Holding::Op => None,
            Holding::Nothing => Some(live.cell.op.lock().await),
        };
        match cause {
            CancelCause::Retire(Retire::Switch) => let_go_ended(daemon, agent_id, live),
            _ => session_exited(daemon, agent_id, live),
        }
    }
    Ok(true)
}

/// Ends the turn `turn_id`, which its CLI did not when a Stop asked: it may
/// be stuck, or have taken the interrupt and gone on (Paseo's
/// `forceInterrupt`, #12505). The CLI goes with the turn, since nothing else
/// is sure to stop it, and the agent's next prompt starts another on the
/// same conversation.
pub(super) async fn force_stop(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    live: &Arc<Live>,
    turn_id: &str,
) {
    live.forced.send_replace(true);
    let _op = live.cell.op.lock().await;
    {
        let _gate = live.gate();
        if live.run().active_turn() != Some(turn_id) {
            // It ended by itself: the session goes on.
            live.forced.send_replace(false);
            return;
        }
        warn!(
            agent_id,
            turn = turn_id,
            "the agent's CLI did not stop its turn; ending the CLI"
        );
        // What it said until now is the chat's, and nothing after.
        live.flush_held(daemon, agent_id);
        live.detach();
        let canceled = TurnEnd::Canceled("Interrupted".into());
        finish_turn(daemon, agent_id, live, None, canceled);
    }
    super::idle::retire(daemon, agent_id, live);
    update(daemon, agent_id, |agent| agent.cli = None);
}

/// A session whose CLI ended as a provider switch cut its turn off: the
/// turn ends canceled, for the switch, as one the CLI canceled would; what
/// it asked is denied, and the session is let go of. The agent does not
/// close, and who follows it is not told it did: the switch goes on to the
/// new provider (Codex's M7 review 8). Called under the agent's lock.
fn let_go_ended(daemon: &Arc<Daemon>, agent_id: &str, live: &Arc<Live>) {
    let current = (daemon.agents.live(agent_id)).is_some_and(|now| Arc::ptr_eq(&now, live));
    if current {
        let canceled = TurnEnd::Canceled("Interrupted".into());
        finish_turn(daemon, agent_id, live, None, canceled);
        deny_pending(daemon, agent_id, live);
        update(daemon, agent_id, |agent| agent.cli = None);
        daemon.agents.forget(agent_id);
        daemon.waiting.changed(agent_id);
    } else {
        deny_pending(daemon, agent_id, live);
    }
}

impl Live {
    /// The session's gate: while it is held, its event loop handles nothing.
    /// After the agents' registry in the lock order, before the run
    /// ([`super::Agents`]).
    pub(super) fn gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.gate.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The rows held to run together. A leaf: held briefly.
    fn held(&self) -> std::sync::MutexGuard<'_, Coalescer> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Writes the rows held to run together. Called under the gate.
    pub(super) fn flush_held(&self, daemon: &Daemon, agent_id: &str) {
        self.flush(daemon, agent_id, Coalescer::take);
    }

    /// [`flush_held`](Self::flush_held) while the agent is still writing: an
    /// image link it has not finished stays held.
    fn flush_whole(&self, daemon: &Daemon, agent_id: &str) {
        self.flush(daemon, agent_id, Coalescer::take_whole);
    }

    fn flush(
        &self,
        daemon: &Daemon,
        agent_id: &str,
        take: fn(&mut Coalescer, Instant) -> Vec<Entry>,
    ) {
        let entries = {
            let mut held = self.held();
            if held.is_empty() {
                return;
            }
            take(&mut held, Instant::now())
        };
        for entry in entries {
            self.record(daemon, agent_id, entry.turn, entry.item);
        }
    }

    /// Records a row the session said.
    fn record(&self, daemon: &Daemon, agent_id: &str, turn: Option<String>, mut item: Value) {
        (self.reply.lock().unwrap_or_else(|p| p.into_inner())).row(
            daemon,
            agent_id,
            turn.as_deref(),
            &mut item,
        );
        record(daemon, agent_id, turn, item);
    }

    /// Whether the session was let go of with its CLI still talking.
    pub(super) fn is_detached(&self) -> bool {
        self.detached.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Lets go of the session: from now on nothing its CLI says is the
    /// agent's. Called with [`gate`](Self::gate) held.
    pub(super) fn detach(&self) {
        self.detached
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(super) fn touch(&self) {
        *self.active_at.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    /// A turn, a question, work outside a turn, or prompts in the inbox
    /// that will go without a new one (not ones a Stop holds): anything
    /// that stopping its CLI would lose or delay.
    pub(super) fn busy(&self) -> bool {
        let pending = self.current() && self.cell.has_pending();
        let run = self.run();
        run.run.is_some() || run.asking() || run.background > 0 || run.wakes || pending
    }

    /// Whether this is still the agent's session: not let go of, and not
    /// replaced by another.
    fn current(&self) -> bool {
        (self.cell.session()).is_some_and(|now| now.generation == self.generation)
    }

    /// The agent's run, while this is its session; once another session
    /// has replaced this one, this one's own (empty when replaced). Held
    /// briefly: the agent's queue may be taken under it, not the reverse.
    pub(super) fn run(&self) -> RunGuard<'_> {
        match self.cell.run_of(self.generation) {
            Some(run) => RunGuard::Cell(run),
            None => RunGuard::Orphan(self.orphan.lock().unwrap_or_else(|p| p.into_inner())),
        }
    }

    pub(super) fn idle_for(&self) -> Duration {
        self.active_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
    }
}
