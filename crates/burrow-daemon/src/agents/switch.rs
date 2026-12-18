//! A chat moved to another provider mid-chat: Paseo 0.19.1's provider
//! switch (`agent-manager.ts` `switchAgentProvider`, `:2505-2995`,
//! `reconcilePendingProviderSwitchUnlocked`, `:2465-2498`;
//! `provider-switch-turn.ts`; paths under `packages/server/src/server/agent/`
//! at `v0.19.1`). Where the switch waits in the agent's queue is the inbox's
//! ([`super::inbox`]); what the new provider is told is [`crate::handoff`].
//!
//! A switch runs as its prompt's batch, under the agent's lock, and in
//! Paseo's order:
//!
//! 1. A queued switch released while a turn runs cuts that turn off first,
//!    once the provider it moves to is known to be usable (`cause:
//!    "switch"`, which holds nothing as a Stop does). Otherwise the agent
//!    must be idle and asking nothing: a switch the queue released for an
//!    idle agent waits for the turn's end; any other is refused.
//! 2. To the provider the chat is on already: a switch whose first turn
//!    never started there is that first turn (`tryResumeCommittedEmptySegmentSwitch`);
//!    else a direct one is refused (`AgentAlreadyOnProviderError`), and a
//!    queued one is a plain prompt with its settings (`runQueuedProviderSwitch`).
//! 3. The new provider's session opens first, and is waited for until it
//!    is up where its CLI says so: one that fails leaves the chat as it
//!    was. Then, the agent idle still, the switch is kept in the agent's
//!    record as under way (Paseo's `beginProviderSwitch` intent), and the
//!    commit: under the old session's gate, the agent idle and asking
//!    nothing still, the old session is let go of
//!    ([`Retire::Switch`](super::turn::Retire): the agent does not close,
//!    who follows it is not told it did, and nothing its CLI says after is
//!    the agent's), and
//!    the `provider_switch` row is written, the new provider's, with the
//!    agent's record moved to the new provider and model in the same step.
//!    The new session is the agent's from then on.
//! 4. The switch's prompt is the first turn there, with what was said
//!    before it ahead of it ([`handoff_due`]); a turn the provider refuses
//!    leaves the chat on the new provider, and the next prompt that starts
//!    a turn carries the history again, until the provider takes one up.
//!
//! A daemon that stopped mid-switch finds it at its next start
//! ([`recover_all`]): with the row written, the record is moved to the new
//! provider (closed, to start on its next prompt); without it, the switch
//! is dropped and the chat stays where it was (Paseo's `marker_committed`
//! and `preparing` phases). The row is the commit: it is written before
//! the record that says so, in one step of the store's writer.
//!
//! Where Burrow's differs: the new session is Burrow's CLI started fresh,
//! so the session id it gets comes in later (Paseo reads
//! `describePersistence` at once); the `provider_switch` row's
//! `toSessionId` is null, and a restart before the CLI names its session
//! starts the next one fresh, the history carried again, as Paseo's does
//! for a target with no session id yet.

use std::sync::Arc;

use burrow_protocol::directory::{AgentSnapshot, AgentStatus};
use burrow_protocol::timeline::Direction;
use burrow_provider::{Command, Provider, ProviderEvent, ProviderInfo, SessionSpec};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::cell::AgentCell;
use super::dispatch;
use super::inbox::{Batch, BatchKind, Dispatch, Switch};
use super::live::{Holding, active_run, install, interrupt, run_session, session_exited};
use super::placement::{AGENT_UNSET, agent_env};
use super::turn::{CancelCause, Retire};
use super::{Offered, capabilities, last_turn_number, modes, record, update};
use crate::clock;
use crate::daemon::Daemon;
use crate::handoff;
use crate::store::Store;

/// Where a switch under way is kept, in the agent's saved provider config.
const INTENT: &str = "providerSwitch";
/// The sessions a chat had before its switches (Paseo's
/// `previousSessions`), in the same place.
const PREVIOUS: &str = "previousSessions";
/// The seq of the switch's row whose history the provider has not taken
/// up yet ([`handoff_due`]), in the same place.
const HANDOFF: &str = "providerSwitchHandoff";
/// What became of the agent's switch requests, by message id
/// ([`receipt`]), in the same place.
const RECEIPTS: &str = "providerSwitchReceipts";
/// How many switch requests' receipts an agent keeps.
const KEPT_RECEIPTS: usize = 256;

/// What a switch request's receipt says: what it asked (its fingerprint),
/// and whether its first turn went, or is going (Paseo's message receipts,
/// `message-receipts/index.ts:7-11`, kept with the agent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Receipt {
    pub(super) fingerprint: u64,
    pub(super) completed: bool,
}

/// The receipt of the switch request `message_id` to the agent, if it got
/// as far as its first turn: the switch's prompt was about to go to the
/// provider (`pending`), or went (`completed`).
pub(super) fn receipt(daemon: &Daemon, agent_id: &str, message_id: &str) -> Option<Receipt> {
    let config = daemon.read(|store| store.provider_config(agent_id).cloned())?;
    let receipts = config.get(RECEIPTS)?.as_array()?;
    let found = receipts.iter().find(|r| r["messageId"] == message_id)?;
    let fingerprint = u64::from_str_radix(found["fingerprint"].as_str()?, 16).ok()?;
    let completed = found["state"] == "completed";
    Some(Receipt {
        fingerprint,
        completed,
    })
}

/// Whether the first turn of the switch request `message_id` went to its
/// provider: it has a receipt.
pub(crate) fn sent(daemon: &Daemon, agent_id: &str, message_id: &str) -> bool {
    receipt(daemon, agent_id, message_id).is_some()
}

/// Keeps the receipt of the switch request `message_id`, saved with the
/// agent: pending right before its prompt goes to the provider, completed
/// once it went (`sendOnce` and `complete`, `message-receipts/index.ts:
/// 53-58` and `:97-110`).
pub(super) fn keep_receipt(daemon: &Daemon, agent_id: &str, message_id: &str, receipt: Receipt) {
    daemon.apply(|store| {
        if store.agent(agent_id).is_none() {
            return ((), Vec::new());
        }
        let mut config = config_of(store, agent_id);
        let mut receipts = (config.remove(RECEIPTS))
            .and_then(|r| r.as_array().cloned())
            .unwrap_or_default();
        receipts.retain(|r| r["messageId"] != message_id);
        let state = match receipt.completed {
            true => "completed",
            false => "pending",
        };
        receipts.push(json!({"messageId": message_id, "state": state,
                             "fingerprint": format!("{:016x}", receipt.fingerprint)}));
        let over = receipts.len().saturating_sub(KEPT_RECEIPTS);
        receipts.drain(..over);
        config.insert(RECEIPTS.into(), receipts.into());
        store.save_provider_config(agent_id, Value::Object(config));
        ((), Vec::new())
    });
}

/// The switch's first turn. Its receipt is kept as Paseo's are: a
/// person's is pending once its prompt went to the provider, and complete
/// once its turn began ([`super::messages::send_switch`]); one released
/// from the queue is complete once its turn began, and has none before
/// (`accept` writes nothing; `complete` on delivery,
/// `message-receipts/index.ts:53-66`; Codex's M7b review 6, Gemini's 6).
fn first_turn(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    live: &super::live::Live,
    batch: &Batch,
) -> Dispatch {
    let receipt = (cell.fingerprint(&batch.lead)).map(|f| (batch.lead.clone(), f));
    dispatch::begin_with(daemon, agent_id, cell, live, batch, None, receipt)
}

/// Sends the batch of a prompt that switches providers ([`Batch::switch`]):
/// the switch, then its first turn. Called by [`dispatch::run`] under the
/// agent's lock; what it answers is the batch's.
pub(super) async fn run(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    batch: &Batch,
    to: &Switch,
) -> Dispatch {
    let _switching = cell.switching();
    recover(daemon, agent_id);
    if daemon.read(|store| store.agent(agent_id).is_none()) {
        return Dispatch::Failed(format!("Agent not found: {agent_id}"));
    }
    if daemon.read(|store| store.archived.contains_key(agent_id)) {
        return Dispatch::Failed(format!("Agent is archived: {agent_id}"));
    }
    // A provider not found yet at a start may still be (Codex's M7 review
    // 17, Gemini's 8).
    daemon.agents.until_found(&to.provider).await;
    // A session whose CLI has exited is cleaned up first.
    if let Some(live) = cell.session()
        && *live.ended.borrow()
    {
        session_exited(daemon, agent_id, &live);
    }
    // A queued switch released while a turn runs cuts it off, once the
    // provider it moves to is usable (`interruptRunForSwitch`, `:2557-
    // 2562`). A person's switch that does not wait does not
    // (`startProviderSwitchTurn` without `interruptRunning`).
    let interrupts = !batch.direct && batch.kind != BatchKind::Idle;
    let running = |live: &Arc<super::live::Live>| interrupts && active_run(live).is_some();
    if let Some(live) = cell.session().filter(running) {
        if let Err(error) = target(daemon, &to.provider) {
            return Dispatch::Failed(error);
        }
        let cause = CancelCause::Retire(Retire::Switch);
        if interrupt(daemon, agent_id, &live, cause, Holding::Op)
            .await
            .is_err()
        {
            return Dispatch::Failed(format!(
                "Cannot switch provider for agent {agent_id} because its active run cancellation was not acknowledged"
            ));
        }
    }
    if let Some(refused) = busy(cell, agent_id, batch) {
        return refused;
    }
    if !cell.stands(batch) {
        return Dispatch::Stopped;
    }
    // Read now, after any turn it cut off has ended and said what it would
    // (Gemini's M7 review 15).
    let Some(snapshot) = daemon.read(|store| store.agent(agent_id).cloned()) else {
        return Dispatch::Failed(format!("Agent not found: {agent_id}"));
    };
    let from = snapshot.provider.clone();
    if to.provider == from {
        return same_provider(daemon, agent_id, cell, batch, to).await;
    }
    let offered = match target(daemon, &to.provider) {
        Ok(offered) => offered,
        Err(error) => return Dispatch::Failed(error),
    };
    let provider = &offered.provider;
    // A session let go of before (an idle release, a close) has its CLI
    // exit first, as any opening waits for it (Codex's M7b review 4).
    super::idle::until_retired(daemon, agent_id).await;
    let spec = spec_for(daemon, agent_id, &snapshot, to);
    let opening = provider.opening_items(&spec);
    let session = match provider.start(spec) {
        Ok(session) => session,
        Err(error) => return Dispatch::Failed(error.to_string()),
    };
    let (commands, mut events) = (session.commands, session.events);
    // Up, or the chat stays where it was (Codex's M7 review 1).
    let mut early = match opened(&**provider, &mut events).await {
        Ok(early) => early,
        Err(error) => {
            let _ = commands.send(Command::Shutdown);
            return Dispatch::Failed(error);
        }
    };
    // For tests: the new provider's session is open, the old one still the
    // agent's, nothing written.
    daemon.pause("switch-opened");
    // Idle still (`:2896-2900`); a Stop or a withdrawal since voids the
    // batch. Looked at again at the commit, under the old session's gate.
    let voided = || (!cell.stands(batch)).then_some(Dispatch::Stopped);
    if let Some(refused) = busy(cell, agent_id, batch).or_else(voided) {
        let _ = commands.send(Command::Shutdown);
        return refused;
    }
    let same = |now: &Arc<AgentCell>| std::ptr::eq(&**now, cell);
    let Some(cell) = daemon.agents.known_cell(agent_id).filter(same) else {
        let _ = commands.send(Command::Shutdown);
        return Dispatch::Failed(format!("Agent not found: {agent_id}"));
    };
    // A chat imported and never opened since has its history only in its
    // provider's records: taken now, so it goes along (Codex's M7 review 14).
    if let Some(source) = daemon.agents.provider(&from)
        && let Some(session_id) =
            (snapshot.persistence.as_ref()).and_then(|p| p["sessionId"].as_str())
    {
        super::live::import_history(daemon, agent_id, &source, &snapshot.cwd, session_id);
    }
    let from_model = (snapshot.runtime_info.as_ref())
        .and_then(|runtime| runtime["model"].as_str().map(str::to_string))
        .or_else(|| snapshot.model.clone());
    // Where the timeline ends now, read from disk when it is not loaded: a
    // switch row of an earlier switch is never taken for this one's at a
    // restart (Codex's M7b review 8, Gemini's 8).
    let after = daemon.apply(|store| {
        let timeline = store.ensure_timeline(agent_id);
        let last = timeline.and_then(|t| t.rows().last().map(|row| row.seq));
        (last.unwrap_or(0), Vec::new())
    });
    let intent = json!({
        "phase": "preparing", "messageId": batch.lead, "fromProvider": from,
        "fromPersistence": snapshot.persistence, "fromModel": from_model,
        "toProvider": to.provider, "toConfig": to.to_json(), "afterSeq": after,
    });
    daemon.apply(|store| {
        let mut config = config_of(store, agent_id);
        config.insert(INTENT.into(), intent);
        store.save_provider_config(agent_id, Value::Object(config));
        ((), Vec::new())
    });
    // For tests: the switch is under way, and nothing committed.
    daemon.pause("switch-preparing");
    // Still up: a new session that ended since it opened never takes the
    // chat (Codex's M7b review 5, Gemini's 4).
    while let Ok(event) = events.try_recv() {
        early.push(event);
    }
    let gone = (early.iter()).find_map(|event| match event {
        ProviderEvent::Exited { error } => Some(error.clone()),
        _ => None,
    });
    if gone.is_some() || commands.is_closed() {
        let _ = commands.send(Command::Shutdown);
        abandon(daemon, agent_id);
        let error = gone.flatten();
        let id = &to.provider;
        return Dispatch::Failed(error.unwrap_or_else(|| format!("{id} exited as it started")));
    }
    // What the new session named itself as it opened (Codex's M7b review
    // 19).
    let named = early.iter().find_map(|event| match event {
        ProviderEvent::SessionStarted { session_id, model } => {
            Some((session_id.clone(), model.clone()))
        }
        _ => None,
    });
    let moving = Moving {
        offered: &offered,
        info: provider.info(),
        to,
        from: &from,
        named,
    };
    let live = match commit(daemon, agent_id, &cell, batch, commands.clone(), moving) {
        Ok(live) => live,
        Err(refused) => {
            let _ = commands.send(Command::Shutdown);
            abandon(daemon, agent_id);
            return refused;
        }
    };
    info!(agent_id, from, to = to.provider, "the chat moved");
    for item in opening {
        record(daemon, agent_id, None, item);
    }
    run_session(daemon, agent_id, &cell, &live, early, events);
    // For tests: the switch is committed, its first turn not begun.
    daemon.pause("switch-committed");
    first_turn(daemon, agent_id, &cell, &live, batch)
}

/// How long a new provider's session may take to say it is up.
const OPEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);

/// For a provider whose sessions open at once ([`Provider::opens_at_start`]),
/// waits until the new session says it is up (Paseo awaits the target's
/// `createSession` before the source goes, `:2888`): what it said by then,
/// or why it did not open. Others are up once started.
async fn opened(
    provider: &dyn Provider,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<ProviderEvent>,
) -> Result<Vec<ProviderEvent>, String> {
    if !provider.opens_at_start() {
        return Ok(Vec::new());
    }
    let id = provider.info().id;
    let up = async {
        let mut early = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                ProviderEvent::Exited { error } => {
                    let error = error.unwrap_or_else(|| format!("{id} exited as it started"));
                    return Err(error);
                }
                ProviderEvent::SessionStarted { .. } => {
                    early.push(event);
                    return Ok(early);
                }
                event => early.push(event),
            }
        }
        Err(format!("{id} exited as it started"))
    };
    match tokio::time::timeout(OPEN_WITHIN, up).await {
        Ok(up) => up,
        Err(_) => Err(format!(
            "{id} did not open a session within {OPEN_WITHIN:?}"
        )),
    }
}

/// Why the switch cannot go now, if it cannot: a turn runs (a switch the
/// queue released for an idle agent waits for its end, `AgentTurnBusyError`
/// with `idleOnly`, `provider-switch-turn.ts:127`; any other is refused,
/// `assertSourceAgentIdleForSwitch`, `:2541-2554`), or the agent asks for a
/// permission.
fn busy(cell: &AgentCell, agent_id: &str, batch: &Batch) -> Option<Dispatch> {
    let live = cell.session()?;
    let (running, asking) = {
        let run = live.run();
        (run.run.is_some(), run.asking())
    };
    if running {
        let waits = !batch.direct && batch.kind == BatchKind::Idle;
        return Some(match waits {
            true => Dispatch::Busy,
            false => Dispatch::Failed(format!(
                "Cannot switch provider while agent {agent_id} is running"
            )),
        });
    }
    asking.then(|| {
        Dispatch::Failed(format!(
            "Cannot switch provider while agent {agent_id} has pending permission requests"
        ))
    })
}

/// A switch to the provider the chat is on: the first turn of a switch
/// committed already, with no prompt since (the history goes with it when
/// none reached the provider, [`handoff_due`]); else a person's is refused,
/// and a queued one is a plain prompt with its settings
/// (`provider-switch-turn.ts:119-126`).
async fn same_provider(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    batch: &Batch,
    to: &Switch,
) -> Dispatch {
    let due = daemon.apply(|store| (empty_segment(store, agent_id), Vec::new()));
    if !due && batch.direct {
        return Dispatch::Failed(format!(
            "Agent {agent_id} is already using provider '{}'",
            to.provider
        ));
    }
    let live = match dispatch::open(daemon, agent_id).await {
        Ok(live) => live,
        Err(error) => return Dispatch::Failed(error),
    };
    if !due && let Err(error) = settle(daemon, agent_id, &live, to) {
        return Dispatch::Failed(error);
    }
    first_turn(daemon, agent_id, cell, &live, batch)
}

/// Whether the chat switched and no prompt is in its new provider's part
/// of the timeline since: a switch to that provider is the switch's first
/// turn, retried, whatever history it has to carry (the tail's prompts in
/// `tryResumeCommittedEmptySegmentSwitch`, `:2692-2712`; Codex's M7 review
/// 15, Gemini's 11).
fn empty_segment(store: &mut Store, agent_id: &str) -> bool {
    // No prompt the provider took since: one it refused leaves the segment
    // empty, its row notwithstanding (Gemini's M7b review 5).
    if handoff_pending(store, agent_id) {
        return true;
    }
    let Some(timeline) = store.ensure_timeline(agent_id) else {
        return false;
    };
    let start = timeline.active_segment_start();
    let prompted =
        |row: &crate::timeline::Row| row.seq > start && row.item["type"] == "user_message";
    start > 0 && !timeline.rows().iter().any(prompted)
}

/// The settings a queued switch asked for, on the provider the chat is on
/// already (`applySettings`, `provider-switch-turn.ts:135-145`): a mode it
/// does not take stops it, as Paseo's adapters refuse one (Codex's M7
/// review 26). Provider options are not Burrow's to set.
fn settle(
    daemon: &Daemon,
    agent_id: &str,
    live: &super::live::Live,
    to: &Switch,
) -> Result<(), String> {
    if let Some(mode) = &to.mode_id {
        super::requests::takes_mode(daemon, agent_id, Some(&live.info), mode)?;
    }
    if let Some(model) = &to.model {
        let _ = live.commands.send(Command::SetModel(Some(model.clone())));
    }
    if let Some(mode) = &to.mode_id {
        let _ = live.commands.send(Command::SetMode(mode.clone()));
    }
    if let Some(thinking) = &to.thinking_option_id {
        let thinking = Command::SetThinking(Some(thinking.clone()));
        let _ = live.commands.send(thinking);
    }
    update(daemon, agent_id, |agent| {
        if let Some(model) = &to.model {
            agent.model = Some(model.clone());
        }
        if let Some(mode) = &to.mode_id {
            agent.current_mode_id = Some(mode.clone());
        }
        if let Some(thinking) = &to.thinking_option_id {
            agent.thinking_option_id = Some(thinking.clone());
            agent.effective_thinking_option_id = Some(thinking.clone());
        }
    });
    Ok(())
}

/// The provider `name`, if the chat can move to it (`requireEnabledProvider`
/// and `requireAvailableClient`, `:8318-8353`, in their words).
fn target(daemon: &Daemon, name: &str) -> Result<Offered, String> {
    let list = |ids: Vec<String>| match ids.is_empty() {
        true => "none".to_string(),
        false => ids.join(", "),
    };
    let all = daemon.agents.by_id();
    let Some(found) = daemon.agents.offered(name) else {
        let configured = all.iter().map(|(id, _)| id.clone()).collect();
        return Err(format!(
            "Unknown provider '{name}'. Configured providers: {}.",
            list(configured)
        ));
    };
    if let Some(reason) = found.provider.unavailable() {
        let available = (all.iter())
            .filter(|(_, provider)| provider.unavailable().is_none())
            .map(|(id, _)| id.clone())
            .collect();
        return Err(format!(
            "Provider '{name}' is not available. Reason: {reason}. Available providers: {}. Use one of those providers, or install/configure '{name}'.",
            list(available)
        ));
    }
    Ok(found)
}

/// How the new provider's session starts: in the chat's directory, with
/// the switch's own model, mode and thinking (none inherited from the
/// provider it leaves), and what the agent's every session gets, its
/// system prompt, environment and tools (`buildSwitchTargetSessionConfig`,
/// `:1142-1164`). No session to resume: a new one.
fn spec_for(daemon: &Daemon, agent_id: &str, snapshot: &AgentSnapshot, to: &Switch) -> SessionSpec {
    let config = daemon.read(|store| store.provider_config(agent_id).cloned());
    let workspace = snapshot.workspace_id.as_deref();
    SessionSpec {
        cwd: snapshot.cwd.clone(),
        model: to.model.clone(),
        mode_id: to.mode_id.clone(),
        thinking_option_id: to.thinking_option_id.clone(),
        resume: None,
        system_prompt: (config.as_ref())
            .and_then(|c| c["systemPrompt"].as_str())
            .map(str::to_string),
        env: agent_env(daemon, agent_id, &snapshot.cwd, workspace, config.as_ref()),
        unset: AGENT_UNSET.iter().map(|key| key.to_string()).collect(),
        mcp_servers: crate::mcp::servers_for(daemon, agent_id),
    }
}

/// Where a switch moves the chat: the provider, what it offers, the
/// switch, and the provider it leaves.
struct Moving<'a> {
    offered: &'a Offered,
    info: ProviderInfo,
    to: &'a Switch,
    from: &'a str,
    /// The session id and model the new session named as it opened.
    named: Option<(String, Option<String>)>,
}

/// The switch's commit, in one step under the agents' registry, so no
/// session starts between, and under the old session's gate, so nothing it
/// says lands after (Codex's M7 review 4, Gemini's 1). The agent is looked
/// at a last time: idle, asking nothing, not deleted, and the batch not
/// voided (Paseo's check and `reserveProviderSwitch`, `:2896-2900`; Codex's
/// 5 and 12), or the switch is refused with what changed. Then the old
/// session is let go of (not closed: who follows the agent is not told it
/// was), the `provider_switch` row is written, the new provider's, with
/// what was said before it as its context, then the record that says the
/// chat is on the new provider, and the new session is the agent's.
fn commit(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &Arc<AgentCell>,
    batch: &Batch,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    moving: Moving<'_>,
) -> Result<Arc<super::live::Live>, Dispatch> {
    let Moving {
        offered,
        info,
        to,
        from,
        named,
    } = moving;
    let cells = daemon.agents.cells_map();
    if cell.closed() {
        return Err(Dispatch::Failed(format!("Agent not found: {agent_id}")));
    }
    let old = cell.session();
    let gate = old.as_ref().map(|old| old.gate());
    let voided = || (!cell.stands(batch)).then_some(Dispatch::Stopped);
    if let Some(refused) = busy(cell, agent_id, batch).or_else(voided) {
        return Err(refused);
    }
    if let Some(old) = &old {
        // What it said before the cut is the chat's, coalesced rows too
        // (Codex's M7b review 20).
        old.flush_held(daemon, agent_id);
        old.detach();
        cell.take_session();
        let _ = old.commands.send(Command::Shutdown);
    }
    drop(gate);
    // A session let go of earlier whose CLI has not ended yet says nothing
    // more either (Codex's M7b review 4).
    if let Some(retired) = cell.retired_session() {
        let _gate = retired.gate();
        retired.detach();
    }
    let counted = daemon.apply(|store| {
        let agent = store.agents.get(agent_id).cloned();
        // What the old session said is all in: the record and the history
        // as it left them.
        let from_model = (agent.as_ref())
            .and_then(|a| a.runtime_info.as_ref())
            .and_then(|runtime| runtime["model"].as_str().map(str::to_string))
            .or_else(|| agent.as_ref().and_then(|a| a.model.clone()));
        let from_persistence = agent.as_ref().and_then(|a| a.persistence.clone());
        let session_id = |p: &Value| p["sessionId"].as_str().map(str::to_string);
        let summary = handoff_of(store, agent_id, None, from, &to.provider)
            .map(|handoff| handoff.summary.to_json());
        // The new session as it named itself, when it did (`toSessionId`
        // and the runtime's model, `:2927-2936`).
        let to_session = named.as_ref().map(|(session, _)| session.clone());
        let to_model =
            (named.as_ref().and_then(|(_, model)| model.clone())).or_else(|| to.model.clone());
        let marker = json!({
            "type": "provider_switch", "fromProvider": from, "toProvider": to.provider,
            "fromModel": from_model, "toModel": to_model,
            "fromSessionId": from_persistence.as_ref().and_then(session_id),
            "toSessionId": to_session, "context": summary,
        });
        let at = clock::now_iso();
        let row = store.append_timeline_of(agent_id, &to.provider, marker, None, at);
        let start = row.as_ref().map(|row| match row {
            crate::store::StoreEvent::Timeline { row, .. } => row.seq,
            _ => 0,
        });
        let mut events: Vec<_> = row.into_iter().collect();
        let mut config = config_of(store, agent_id);
        config.remove(INTENT);
        add_previous(&mut config, &from_persistence.unwrap_or(Value::Null));
        if let Some(start) = start {
            config.insert(HANDOFF.into(), start.into());
        }
        store.set_provider_config(agent_id, Value::Object(config));
        if let Some(mut agent) = agent {
            moved(&mut agent, to, Some(&info));
            // Its handle is the chat's from the commit, so a restart
            // resumes it (`registerSession` with the target's persistence).
            if let Some(session) = &to_session {
                agent.persistence = Some(json!({
                    "provider": to.provider, "sessionId": session, "nativeHandle": session,
                    "metadata": {"provider": to.provider, "cwd": agent.cwd,
                                 "modeId": agent.current_mode_id, "model": agent.model},
                }));
            }
            agent.status = AgentStatus::Idle;
            agent.updated_at = clock::after(&agent.updated_at);
            events.extend(store.upsert_agent(agent));
        }
        (last_turn_number(store, agent_id), events)
    });
    let live = install(cell, offered, commands, counted);
    drop(cells);
    // The old session's background work went with it, untold.
    daemon.waiting.changed(agent_id);
    Ok(live)
}

/// A switch refused after it was kept as under way: it is not any more
/// (Paseo's `abandonProviderSwitch`).
fn abandon(daemon: &Daemon, agent_id: &str) {
    daemon.apply(|store| {
        let mut config = config_of(store, agent_id);
        if config.remove(INTENT).is_some() {
            store.save_provider_config(agent_id, Value::Object(config));
        }
        ((), Vec::new())
    });
}

/// The agent's record moved to the switch's provider and settings: no
/// session of it yet, nothing of the provider it left carried over
/// (attention, last error and usage; `registerSession` for a switch,
/// `:2950-2964`).
fn moved(agent: &mut AgentSnapshot, to: &Switch, info: Option<&ProviderInfo>) {
    let default = || info.and_then(|i| i.default_mode_id.clone());
    let mode = to.mode_id.clone().or_else(default);
    agent.provider = to.provider.clone();
    agent.model = to.model.clone();
    agent.thinking_option_id = to.thinking_option_id.clone();
    agent.effective_thinking_option_id = to.thinking_option_id.clone();
    agent.current_mode_id = mode.clone();
    if let Some(info) = info {
        agent.capabilities = capabilities(info);
        agent.available_modes = modes(info);
    }
    agent.persistence = None;
    agent.runtime_info = Some(json!({
        "provider": to.provider, "sessionId": null, "model": to.model, "modeId": mode,
    }));
    agent.active_turn = None;
    agent.pending_permissions.clear();
    agent.last_error = None;
    agent.last_usage = None;
    agent.requires_attention = false;
    agent.attention_reason = None;
    agent.attention_timestamp = None;
    agent.cli = None;
}

/// The agent's saved provider config, as an object.
fn config_of(store: &Store, agent_id: &str) -> serde_json::Map<String, Value> {
    (store.provider_config(agent_id))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Keeps the session a switch left among the chat's earlier ones, once
/// (`appendUniquePreviousSession`).
fn add_previous(config: &mut serde_json::Map<String, Value>, session: &Value) {
    if !session.is_object() {
        return;
    }
    let previous = config.entry(PREVIOUS).or_insert_with(|| json!([]));
    let Some(list) = previous.as_array_mut() else {
        return;
    };
    let same = |known: &Value| {
        known["sessionId"] == session["sessionId"] && known["provider"] == session["provider"]
    };
    if !list.iter().any(same) {
        list.push(session.clone());
    }
}

/// What the chat's new provider is told: the last 80 entries of its
/// history in whole turns, before the row `before` (Paseo's page before the
/// switch's row, `maybeAttachEmptySegmentHandoff`, `:4596-4633`; Codex's M7
/// review 16, Gemini's 7), or of all of it with none, as the switch reads
/// it right before its row (`buildActiveSwitchHandoff`, `:2790-2812`).
fn handoff_of(
    store: &mut Store,
    agent_id: &str,
    before: Option<u64>,
    from: &str,
    to: &str,
) -> Option<handoff::Handoff> {
    let agent = store.agent(agent_id).cloned()?;
    let timeline = store.ensure_timeline(agent_id)?;
    let page = match before {
        Some(seq) => {
            let cursor = burrow_protocol::timeline::TimelineCursor {
                epoch: timeline.epoch.clone(),
                seq,
            };
            let limit = handoff::TAIL_LIMIT;
            timeline.fetch(Direction::Before, Some(&cursor), limit, true, true)
        }
        None => timeline.fetch(Direction::Tail, None, handoff::TAIL_LIMIT, true, true),
    };
    let items: Vec<Value> = (page.entries.iter())
        .filter(|entry| before.is_none_or(|before| entry.seq_end < before))
        .map(|entry| entry.item.clone())
        .collect();
    Some(handoff::build(handoff::Input {
        items: &items,
        has_older: page.has_older,
        from,
        to,
        title: agent.title.as_deref(),
        cwd: Some(&agent.cwd),
        budget: None,
    }))
}

/// The history the chat's provider is to get ahead of the prompt that
/// starts its next turn, of any kind (empty when there is none to tell):
/// while none of its prompts has reached
/// it since the chat's latest switch (kept in the agent's saved config from
/// the switch's commit until the CLI takes a turn up, [`handed_off`]), what
/// was said before the switch's row (`maybeAttachEmptySegmentHandoff`,
/// `:4596-4633`: a prompt the provider refused leaves it due; Codex's M7
/// review 2 and 15, Gemini's 2 and 3).
pub(super) fn handoff_due(store: &mut Store, agent_id: &str) -> Option<String> {
    let due = store.provider_config(agent_id)?.get(HANDOFF)?.as_u64()?;
    let timeline = store.ensure_timeline(agent_id)?;
    let start = timeline.active_segment_start();
    if start == 0 || start != due {
        return None;
    }
    let marker = timeline.rows().iter().find(|row| row.seq == start)?;
    let marker = marker.item.clone();
    let from = marker["fromProvider"].as_str().unwrap_or_default();
    let to = marker["toProvider"].as_str().unwrap_or_default();
    let handoff = handoff_of(store, agent_id, Some(start), from, to);
    Some(handoff.and_then(|handoff| handoff.text).unwrap_or_default())
}

/// Whether the history of the chat's latest switch is still to be taken
/// up by its new provider ([`handoff_due`]): no prompt of the provider's
/// began since.
pub(super) fn handoff_pending(store: &mut Store, agent_id: &str) -> bool {
    let due = (store.provider_config(agent_id)).and_then(|config| config.get(HANDOFF)?.as_u64());
    let timeline = store.ensure_timeline(agent_id);
    let start = timeline.map(|t| t.active_segment_start());
    due.is_some_and(|due| due > 0 && Some(due) == start)
}

/// The CLI took up a turn whose prompt carried the chat's history: no
/// prompt after it carries it again.
pub(super) fn handed_off(daemon: &Daemon, agent_id: &str) {
    daemon.apply(|store| {
        let mut config = config_of(store, agent_id);
        if config.remove(HANDOFF).is_some() {
            store.save_provider_config(agent_id, Value::Object(config));
        }
        ((), Vec::new())
    });
}

/// At start: the switches a stopped daemon left under way
/// ([`recover`]).
pub(crate) fn recover_all(daemon: &Daemon) {
    let under_way: Vec<String> = daemon.read(|store| {
        (store.agents.iter().map(|(agent, _)| agent.id.clone()))
            .chain(store.archived.keys().cloned())
            .filter(|id| (store.provider_config(id)).is_some_and(|c| c.get(INTENT).is_some()))
            .collect()
    });
    for agent_id in under_way {
        recover(daemon, &agent_id);
    }
}

/// A switch of `agent_id`'s left under way: with its `provider_switch` row
/// written, the record moves to the new provider, closed until its next
/// prompt starts it; without, the switch is dropped (Paseo's
/// `marker_committed` and `preparing`, `:2465-2498`).
fn recover(daemon: &Daemon, agent_id: &str) {
    let to = daemon.read(|store| {
        let intent = store.provider_config(agent_id)?.get(INTENT)?;
        intent["toProvider"].as_str().map(str::to_string)
    });
    let Some(to) = to else {
        return;
    };
    // Its modes and capabilities, when the provider is found already; else
    // its session's start says them.
    let info = daemon.agents.provider(&to).map(|provider| provider.info());
    daemon.apply(|store| {
        let mut config = config_of(store, agent_id);
        let Some(intent) = config.remove(INTENT) else {
            return ((), Vec::new());
        };
        let after = intent["afterSeq"].as_u64().unwrap_or(0);
        let mut to = Switch::from_json(&intent["toConfig"]);
        if let Some(to) = &mut to {
            to.provider = intent["toProvider"].as_str().unwrap_or(&to.provider).to_string();
        }
        let committed = to.as_ref().and_then(|to| {
            let timeline = store.ensure_timeline(agent_id)?;
            let row = (timeline.rows().iter()).find(|row| {
                row.seq > after
                    && row.item["type"] == "provider_switch"
                    && row.item["toProvider"] == to.provider.as_str()
            })?;
            Some(row.seq)
        });
        let mut events = Vec::new();
        match (committed, to) {
            (Some(start), Some(to)) => {
                warn!(agent_id, to = to.provider, "a provider switch was cut short after its commit: the chat is on the new provider");
                add_previous(&mut config, &intent["fromPersistence"]);
                config.insert(HANDOFF.into(), start.into());
                store.set_provider_config(agent_id, Value::Object(config));
                if let Some(mut agent) = store.agents.get(agent_id).cloned() {
                    moved(&mut agent, &to, info.as_ref());
                    agent.status = AgentStatus::Closed;
                    events.extend(store.upsert_agent(agent));
                } else if let Some(mut agent) = store.archived.get(agent_id).cloned() {
                    moved(&mut agent, &to, info.as_ref());
                    store.insert_archived_agent(agent);
                }
            }
            _ => {
                warn!(agent_id, "a provider switch was cut short before its commit: the chat stays where it was");
                store.save_provider_config(agent_id, Value::Object(config));
            }
        }
        ((), events)
    });
}
