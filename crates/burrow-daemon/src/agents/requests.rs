//! The agent requests that are not prompts, permissions or attention:
//! finishing, detaching, cancelling, archiving, deleting, refreshing, renaming
//! and configuring.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use burrow_protocol::directory::{AgentSnapshot, AgentStatus};
use burrow_protocol::notices::Closure;
use burrow_provider::{Command, ProviderInfo};
use serde_json::{Value, json};

use super::create::PARENT_AGENT_LABEL;
use super::live::{Holding, ensure_live, force_stop, interrupt, interrupt_turn};
use super::prompts::Stand;
use super::turn::{CancelCause, Retire};
use super::{last_assistant_text, last_turn, resolve, turn_error, turn_text, unarchive, update};
use crate::clock;
use crate::daemon::Daemon;
use crate::store::StoreEvent;

/// `wait_for_finish_request`, answered as Paseo answers it: once what is
/// queued for the agent when it is asked has gone to it, at once when the
/// agent waits for a permission or is not working, else as soon as it asks
/// for one or its turn ends; `timeout` after `timeout_ms`. The payload's
/// `status` is `idle`, `error`, `permission` or `timeout`, with the agent as
/// `final`, its last error, and its last reply as `lastMessage`.
pub async fn wait_for_finish(daemon: &Arc<Daemon>, key: &str, timeout_ms: Option<u64>) -> Value {
    wait_for_turn(daemon, key, None, timeout_ms).await
}

/// [`wait_for_finish`], for one turn when `turn` names it: answered once it
/// is no longer the agent's running turn, from that turn's own rows, so a
/// turn that starts straight after it (a queued prompt's) is not taken for
/// it. A permission only counts while the turn runs. Beyond Paseo's fields,
/// `turnId` says which turn the answer is of: `turn`, else the running or
/// last one; and `outcome`, how it ended, for `turn`, or for a turn this
/// wait saw run, never a turn's that ended before it was asked (Codex's M6b
/// review 21).
pub async fn wait_for_turn(
    daemon: &Arc<Daemon>,
    key: &str,
    turn: Option<&str>,
    timeout_ms: Option<u64>,
) -> Value {
    type Seen<'a> = Option<&'a str>;
    type Of<'a> = Option<&'a AgentSnapshot>;
    let answer = |status: &str, agent: Of, error: Option<String>, seen: Seen| {
        // Read from the agent's timeline as saved, loaded if it is not yet
        // (Paseo reads the settled agent's last message; Codex's M6c review
        // 27).
        let (last, turn_id) = agent
            .map(|agent| {
                daemon.apply(|store| {
                    store.ensure_timeline(&agent.id);
                    let read = match turn {
                        Some(turn) => (turn_text(store, &agent.id, turn), Some(turn.to_string())),
                        None => {
                            let running = agent.active_turn.as_ref().map(|t| t.turn_id.clone());
                            let turn = running.or_else(|| last_turn(store, &agent.id));
                            (last_assistant_text(store, &agent.id), turn)
                        }
                    };
                    (read, Vec::new())
                })
            })
            .unwrap_or_default();
        // A wait that ran out says no reply, as Paseo's does
        // (`session.ts:10445-10448`).
        let last = Some(last).filter(|text| !text.is_empty() && status != "timeout");
        // Burrow's: how the turn ended, when it has and this start saw it
        // (design-031 commit 26): the turn the answer is of, never another
        // the wait saw before it, so one turn's cancel does not go with
        // another's reply (Codex's M6c review 8).
        let of_answer = |ended: &&str| turn_id.as_deref() == Some(*ended);
        let ended = turn.or(seen).filter(of_answer);
        let mut answer = json!({"status": status, "final": agent, "error": error,
                                "lastMessage": last, "turnId": turn_id});
        if let (Some(agent), Some(ended), "idle" | "error") = (agent, ended, status)
            && let Some(outcome) = super::observe::outcome_wire(daemon, &agent.id, ended)
        {
            answer["outcome"] = outcome;
        }
        answer
    };
    // Watched before the first look, so a change between the two is seen.
    let mut changes = daemon.changes();
    let agent_id = match resolve(daemon, key) {
        Ok(id) => id,
        Err(error) => return answer("error", None, Some(error), None),
    };
    let deadline = (timeout_ms.filter(|ms| *ms > 0))
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    // What is queued for the agent now goes to it first, unless only its
    // user can let it (a permission, a Stop's hold), and the agent is read
    // after that: Paseo's `waitForDispatch` (`session.ts:10357-10363` at
    // v0.19.1; Codex's M6b review 8 and 24, Gemini's 2).
    if turn.is_none() && !until_dispatched(daemon, &agent_id, deadline).await {
        let agent = daemon.read(|store| store.agent(&agent_id).cloned());
        return answer("timeout", agent.as_ref(), None, None);
    }
    let mut seen: Option<String> = None;
    loop {
        let Some(agent) = daemon.read(|store| store.agent(&agent_id).cloned()) else {
            let error = format!("Agent not found: {agent_id}");
            return answer("error", None, Some(error), None);
        };
        if let Some(running) = &agent.active_turn {
            seen = Some(running.turn_id.clone());
        }
        let answer = |status: &str, error: Option<String>| {
            answer(status, Some(&agent), error, seen.as_deref())
        };
        if let Some(turn) = turn {
            let running = (agent.active_turn.as_ref()).is_some_and(|t| t.turn_id == turn);
            if running && !agent.pending_permissions.is_empty() {
                return answer("permission", None);
            }
            if !running {
                // Read from the timeline as saved, loaded if it is not yet
                // (Codex's M7 review 19).
                let error = daemon.apply(|store| {
                    store.ensure_timeline(&agent_id);
                    (turn_error(store, &agent_id, turn), Vec::new())
                });
                return match error {
                    Some(error) => answer("error", Some(error)),
                    None => answer("idle", None),
                };
            }
        }
        let busy = matches!(
            agent.status,
            AgentStatus::Running | AgentStatus::Initializing
        ) || agent.active_turn.is_some();
        if !agent.pending_permissions.is_empty() {
            return answer("permission", None);
        }
        if !busy && agent.status == AgentStatus::Error {
            let error = (agent.last_error.clone())
                .filter(|error| !error.trim().is_empty())
                .unwrap_or_else(|| "Agent failed".into());
            return answer("error", Some(error));
        }
        if !busy {
            return answer("idle", None);
        }
        // For tests: the agent was read busy, and is not read again yet.
        daemon.pause("wait-waiting");
        // Until the agents change (or the stream skipped some, so look again).
        let changed = async {
            loop {
                match changes.recv().await {
                    Ok(event) if matches!(*event, StoreEvent::Agent { .. }) => return true,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        };
        let changed = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, changed).await {
                Ok(changed) => changed,
                Err(_) => return answer("timeout", None),
            },
            None => changed.await,
        };
        if !changed {
            return answer("error", Some("Burrow is stopping".into()));
        }
    }
}

/// Waits until the prompts waiting to go to the agent when it is called
/// have gone (or were taken back), or until what is left waits on its user:
/// a permission, or a Stop's hold (`waitForDispatch`, `delivery.ts:1505-
/// 1542`). False when `deadline` came first.
async fn until_dispatched(
    daemon: &Daemon,
    agent_id: &str,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    let Some(cell) = daemon.agents.known_cell(agent_id) else {
        return true;
    };
    let waiting = cell.waiting_ids();
    let mut moved = cell.changes();
    loop {
        let still = (waiting.iter())
            .any(|id| matches!(cell.stand(id), Some(Stand::Waiting { held: false })));
        let asking = daemon.read(|store| {
            (store.agents.get(agent_id)).is_some_and(|a| !a.pending_permissions.is_empty())
        });
        if !still || asking {
            return true;
        }
        let changed = moved.changed();
        let changed = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, changed).await {
                Ok(changed) => changed,
                Err(_) => return false,
            },
            None => changed.await,
        };
        if changed.is_err() {
            return true;
        }
    }
}

/// `agent.detach.request` (`paseo detach`): the agent no longer belongs to
/// the agent that made it, so it stands on its own in clients.
pub fn detach(daemon: &Arc<Daemon>, key: &str) -> Result<String, String> {
    let agent_id = resolve(daemon, key)?;
    update(daemon, &agent_id, |agent| {
        agent.labels.remove(PARENT_AGENT_LABEL);
        agent.labels.remove("paseo.parent-server-id");
    });
    Ok(agent_id)
}

/// How long after a Stop another is someone who is done waiting, not a double
/// click (Paseo's `FORCE_INTERRUPT_MIN_ELAPSED_MS`).
const STOP_AGAIN: Duration = Duration::from_secs(2);

/// `cancel_agent_request`: Stop. Returns the agent once the turn has ended.
///
/// With a turn running, the turn is cut off and what waits in the agent's
/// inbox is held there until its next prompt (Paseo's `onStop`): a queued
/// message, and a steer or an interrupt not yet sent, start nothing after a
/// Stop. With nothing running, nothing happens, and the inbox is left as it
/// is. A Stop does not take the agent's lock, so it is not kept waiting by
/// a batch being sent, whose turn it then stops.
///
/// A CLI that does not end the turn is ended with it: once its grace is over,
/// or at once when someone presses Stop again ([`STOP_AGAIN`]).
pub async fn cancel(daemon: &Arc<Daemon>, key: &str) -> Result<Option<AgentSnapshot>, String> {
    let agent_id = resolve(daemon, key)?;
    if let Some(live) = daemon.agents.live(&agent_id) {
        let running = (live.run().run.as_ref()).map(|run| (run.turn_id.clone(), run.stop_asked));
        if let Some((turn, asked)) = running {
            let again = asked.is_some_and(|at| at.elapsed() >= STOP_AGAIN);
            let stop = CancelCause::Stop;
            let ended = !again
                && (interrupt_turn(
                    daemon,
                    &agent_id,
                    &live,
                    stop,
                    Holding::Nothing,
                    Some(&turn),
                )
                .await)
                    .is_ok();
            if !ended {
                force_stop(daemon, &agent_id, &live, &turn).await;
            }
        }
        // The queue it holds is on disk before the Stop is answered: a
        // restart then keeps it held (Codex's M6b review 2).
        if let Some(cell) = daemon.agents.known_cell(&agent_id) {
            (cell.saved().await)
                .map_err(|error| format!("Stopped, but the held queue is not saved: {error}"))?;
        }
    }
    Ok(daemon.read(|store| store.agent(&agent_id).cloned()))
}

/// `archive_agent_request`. Returns `archivedAt`.
pub async fn archive(daemon: &Arc<Daemon>, key: &str) -> Result<String, String> {
    let agent_id = resolve(daemon, key)?;
    if let Some(archived) = daemon.read(|store| {
        store
            .archived
            .get(&agent_id)
            .and_then(|a| a.archived_at.clone())
    }) {
        return Ok(archived);
    }
    // Held until the agent's record says archived. What is queued for it
    // is then rejected, as Paseo 0.19.1 clears an archived agent's queue
    // (`bootstrap.ts:1562-1566`); a message sent later unarchives it again.
    let cell = daemon.agents.cell(&agent_id);
    let _gate = cell.op.lock().await;
    super::idle::shut(daemon, &agent_id, &cell, Retire::Archive).await;
    let archived_at = clock::now_iso();
    daemon.apply(|store| {
        if let Some(mut agent) = store.agents.get(&agent_id).cloned() {
            agent.pending_permissions.clear();
            let mut events = store.upsert_agent(agent);
            events.extend(store.archive_agent(&agent_id, &archived_at));
            return ((), events);
        }
        ((), Vec::new())
    });
    let cleared = cell.archived();
    cell.cleared().await;
    crate::mcp::finish::recipient_closed(daemon, &cleared, Closure::Archived);
    // Its schedules end, as Paseo's `completeForAgent`.
    daemon.schedules.complete_for_agent(&agent_id);
    // Its CLI is gone, so its tools token goes too.
    daemon.mcp.forget(&agent_id);
    Ok(archived_at)
}

/// `delete_agent_request`: stops the agent's session if it runs, then
/// forgets the agent, active or archived, with its record and timeline.
/// The provider's own session files are left, as in Paseo. Returns whether
/// there was such an agent; Paseo answers the same either way.
pub async fn delete(daemon: &Arc<Daemon>, agent_id: &str) -> bool {
    // First nothing more is admitted, and what waits in its inbox is
    // rejected: its senders hear the agent was deleted.
    if let Some(cell) = daemon.agents.known_cell(agent_id) {
        let cleared = cell.close(true);
        cell.cleared().await;
        crate::mcp::finish::recipient_closed(daemon, &cleared, Closure::Deleted);
        // Closed, not interrupted, as Paseo's `closeAgent`: no turn end and
        // no attention for an agent about to go. The session is looked for
        // under the agent's lock: a provider switch under way may have
        // replaced it by then, or refused to (Codex's M7 review 12).
        let _gate = cell.op.lock().await;
        if let Some(live) = daemon.agents.live(agent_id) {
            super::idle::retire(daemon, agent_id, &live);
        }
    }
    // Its record goes before its cell: who starts to follow it in between
    // finds no agent, or hears of the deletion from this cell. The other way
    // round, they would follow a new cell that nothing ever happens in, of
    // an agent that still reads as running.
    let cell = daemon.agents.known_cell(agent_id);
    let deleted = daemon.apply(|store| store.delete_agent(agent_id));
    // For tests: the record is gone, and the cell is not.
    daemon.pause("agent-half-deleted");
    daemon.agents.remove_cell(agent_id);
    daemon.mcp.forget(agent_id);
    daemon.clients.forget_agent(agent_id);
    // Who follows it learns it is gone (Paseo's `is unavailable`).
    if let Some(cell) = cell {
        cell.happened(super::cell::Happened::Deleted);
    }
    deleted
}

/// `refresh_agent_request`: unarchives and reloads the session. Returns the
/// timeline size.
pub async fn refresh(daemon: &Arc<Daemon>, key: &str) -> Result<usize, String> {
    let agent_id = resolve(daemon, key)?;
    super::until_provider_of(daemon, &agent_id).await;
    unarchive(daemon, &agent_id);
    if let Some(live) = daemon.agents.live(&agent_id) {
        let cell = daemon.agents.cell(&agent_id);
        let _gate = cell.op.lock().await;
        let refresh = CancelCause::Retire(Retire::Refresh);
        let _ = interrupt(daemon, &agent_id, &live, refresh, Holding::Op).await;
        super::idle::retire(daemon, &agent_id, &live);
        super::idle::until_retired(daemon, &agent_id).await;
    }
    ensure_live(daemon, &agent_id)?;
    Ok(daemon.apply(|store| {
        let size = store
            .ensure_timeline(&agent_id)
            .map_or(0, |t| t.rows().len());
        (size, Vec::new())
    }))
}

/// `update_agent_request`: rename and merge labels.
pub fn rename_and_label(
    daemon: &Arc<Daemon>,
    key: &str,
    name: Option<String>,
    labels: Option<BTreeMap<String, String>>,
) -> Result<String, String> {
    let agent_id = resolve(daemon, key)?;
    let name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    let labels = labels.filter(|l| !l.is_empty());
    if name.is_none() && labels.is_none() {
        return Err("Nothing to update (provide name and/or labels)".into());
    }
    let updated = update(daemon, &agent_id, |agent| {
        if let Some(name) = name {
            agent.title = Some(name);
        }
        if let Some(labels) = labels {
            agent.labels.extend(labels);
        }
    });
    updated
        .map(|_| agent_id)
        .ok_or_else(|| "Archived agents cannot be updated".into())
}

/// Mode, model and thinking changes.
pub enum Setting {
    Mode(String),
    Model(Option<String>),
    Thinking(Option<String>),
}

/// Whether the agent `key` names can be put in `mode`, for a prompt that
/// asks for it (`sessionMode`): checked when the prompt is taken, so a mode
/// the agent cannot take refuses the send. Starts no CLI: the modes are the
/// ones the agent's session listed, or its provider's.
pub fn check_mode(daemon: &Daemon, key: &str, mode: &str) -> Result<(), String> {
    let agent_id = resolve(daemon, key)?;
    let info = match daemon.agents.live(&agent_id) {
        // As the provider says now: an ACP agent's modes may have come in
        // since the session began.
        Some(live) => Some(live.provider.info()),
        None => {
            let provider =
                daemon.read(|store| store.find_agent(&agent_id).map(|a| a.provider.clone()));
            (provider.and_then(|id| daemon.agents.provider(&id))).map(|provider| provider.info())
        }
    };
    takes_mode(daemon, &agent_id, info.as_ref(), mode)
}

/// [`check_mode`] for a caller that knows the agent's provider (`info`),
/// and may hold the agent's run: it looks at no cell.
pub(super) fn takes_mode(
    daemon: &Daemon,
    agent_id: &str,
    info: Option<&ProviderInfo>,
    mode: &str,
) -> Result<(), String> {
    // The provider's modes, or the ones the session listed itself.
    let listed = daemon.read(|store| {
        (store.find_agent(agent_id)).is_some_and(|a| a.available_modes.iter().any(|m| m.id == mode))
    });
    if listed || info.is_some_and(|info| info.modes.iter().any(|m| m.id == mode)) {
        return Ok(());
    }
    Err(format!("Unknown mode '{mode}'"))
}

/// A mode, model or thinking change to the agent `key` names, meant for
/// `expected`'s provider when its client says (Paseo 0.19's
/// `expectedProvider`). One that does not say is refused while the agent's
/// chat moves to another provider (`assertSettingsMutationAllowedDuringSwitch`,
/// `agent-manager.ts:3764-3773` at v0.19.1), the agents' tools' too. Every
/// change is made under the agent's lock, as Paseo's wait in the agent's
/// lane, so none lands across a switch: one that says waits for a switch
/// under way, and the provider it names is the chat's when it is made, or
/// it is refused (Paseo's words; Codex's M7 review 7 and M7b 10, Gemini's
/// M7 6 and M7b 7). Its provider must be offered: while the
/// providers are still being looked for at startup, callers wait first
/// with [`super::until_provider_of`].
pub async fn configure(
    daemon: &Arc<Daemon>,
    key: &str,
    setting: Setting,
    expected: Option<&str>,
) -> Result<String, String> {
    let agent_id = resolve(daemon, key)?;
    let cell = daemon.agents.cell(&agent_id);
    if expected.is_none() && cell.is_switching() {
        return Err(format!(
            "Cannot update settings while agent {agent_id} is switching providers without specifying expectedProvider"
        ));
    }
    // Every change in the agent's lane, as Paseo's `runLifecycleMutation`
    // runs them all (Codex's M7b review 10, Gemini's 7).
    let _gate = cell.op.lock().await;
    let provider = daemon.read(|store| store.find_agent(&agent_id).map(|a| a.provider.clone()));
    if let (Some(expected), Some(provider)) = (expected, provider)
        && provider != expected
    {
        return Err(format!(
            "Cannot update settings for provider '{expected}' because agent {agent_id} is now using '{provider}'"
        ));
    }
    let live = ensure_live(daemon, &agent_id)?;
    let command = match &setting {
        Setting::Mode(mode) => {
            takes_mode(daemon, &agent_id, Some(&live.info), mode)?;
            Command::SetMode(mode.clone())
        }
        Setting::Model(model) => Command::SetModel(model.clone()),
        Setting::Thinking(option) => Command::SetThinking(option.clone()),
    };
    let _ = live.commands.send(command);
    update(daemon, &agent_id, |agent| match setting {
        Setting::Mode(mode) => agent.current_mode_id = Some(mode),
        Setting::Model(model) => agent.model = model,
        Setting::Thinking(option) => {
            agent.effective_thinking_option_id = option.clone();
            agent.thinking_option_id = option;
        }
    });
    Ok(agent_id)
}
