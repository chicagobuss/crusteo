//! Letting go of sessions: the idle release Paseo 0.14 makes, the explicit
//! close, and the restart a prompt makes when its provider's CLI was upgraded.

use std::sync::Arc;
use std::time::Duration;

use burrow_protocol::directory::AgentStatus;
use burrow_provider::Command;
use tokio::sync::watch;
use tracing::{info, warn};

use super::cell::AgentCell;
use super::create::PARENT_AGENT_LABEL;
use super::live::{Holding, Live, interrupt};
use super::turn::{CancelCause, Retire};
use super::{resolve, update_quietly};
use crate::daemon::Daemon;

/// How long a session told to stop gets before its replacement starts
/// anyway. Codex's gives app-server 2 s to exit.
const SESSION_END_WAIT: Duration = Duration::from_secs(10);

/// Lets go of the agent's session `live`, under the agent's lock: first it
/// stops taking work (it is no longer the agent's session), then its CLI is
/// told to shut down. The next session waits for that CLI to exit
/// ([`until_retired`]). Every way of stopping a CLI goes through here (B8).
///
/// What waits in the agent's inbox stays there: it is the agent's, not the
/// session's, and the next batch the inbox releases starts a new CLI.
pub(super) fn retire(daemon: &Daemon, agent_id: &str, live: &Arc<Live>) {
    let cell = daemon.agents.cell(agent_id);
    cell.set_retiring(live);
    if (daemon.agents.live(agent_id)).is_some_and(|now| Arc::ptr_eq(&now, live)) {
        daemon.agents.forget(agent_id);
        daemon.waiting.changed(agent_id);
    }
    // What it asked goes with it: the next session starts with none.
    super::live::deny_pending(daemon, agent_id, live);
    let _ = live.commands.send(Command::Shutdown);
}

/// Ends the agent's session, if it has one, for good (`how`: a close or an
/// archive), under the agent's lock. Who follows the agent learns it closed
/// (Paseo's `closed` state; Codex's M6b review 15, Gemini's 14) before the
/// session goes, and the work it ran with it: after, they would find an
/// agent with nothing left to do, and take it for one that settled.
pub(super) async fn shut(daemon: &Arc<Daemon>, agent_id: &str, cell: &AgentCell, how: Retire) {
    let live = daemon.agents.live(agent_id);
    if let Some(live) = &live {
        let cause = CancelCause::Retire(how);
        let _ = interrupt(daemon, agent_id, live, cause, Holding::Op).await;
    }
    cell.happened(super::cell::Happened::Closed);
    if let Some(live) = &live {
        retire(daemon, agent_id, live);
    }
}

/// Waits, at most [`SESSION_END_WAIT`], for the CLI of the agent's session
/// last let go of to exit, before a new one starts.
pub(super) async fn until_retired(daemon: &Daemon, agent_id: &str) {
    let cell = daemon.agents.cell(agent_id);
    if !cell.until_retired(SESSION_END_WAIT).await {
        warn!(
            agent_id,
            "the session let go of did not end in time; starting the new one anyway"
        );
    }
}

/// Lets go of idle agents' CLIs every `idle_check`, as Paseo 0.14 releases
/// idle runtimes: the next prompt resumes the session in a new one.
pub async fn release_idle_loop(daemon: Arc<Daemon>, mut shutdown: watch::Receiver<bool>) {
    let Some(after) = daemon.config.timing.idle_release else {
        return;
    };
    loop {
        tokio::select! {
            _ = tokio::time::sleep(daemon.config.timing.idle_check) => {}
            _ = shutdown.changed() => return,
        }
        release_idle(&daemon, after).await;
    }
}

/// Stops the CLI of each agent that has done nothing for `after`, when it
/// has a provider session to resume, is idle, and none of its subagents is
/// busy. Returns the agents let go of.
pub async fn release_idle(daemon: &Arc<Daemon>, after: Duration) -> Vec<String> {
    let live: Vec<(String, Arc<Live>)> = daemon.agents.sessions();
    let busy: Vec<&str> = (live.iter())
        .filter(|(_, live)| live.busy())
        .map(|(id, _)| id.as_str())
        .collect();
    let mut released = Vec::new();
    for (agent_id, agent) in &live {
        let resumable = daemon.read(|store| {
            let snapshot = store.agents.get(agent_id)?;
            let children_busy = (store.agents.iter())
                .map(|(child, _)| child)
                .filter(|child| child.labels.get(PARENT_AGENT_LABEL) == Some(agent_id))
                .any(|child| busy.contains(&child.id.as_str()));
            let session = (snapshot.persistence.as_ref())
                .and_then(|p| p["sessionId"].as_str())
                .is_some();
            Some(session && snapshot.status == AgentStatus::Idle && !children_busy)
        });
        if resumable != Some(true) || agent.busy() || agent.idle_for() < after {
            continue;
        }
        // Kept while it waits to hear from an agent it prompted, or has
        // messages of its own to go (Paseo's `isProtected`,
        // `bootstrap.ts:1641-1646`; Codex's M6b review 29).
        let queued = daemon.agents.cell(agent_id).has_pending();
        if crate::mcp::finish::protects(daemon, agent_id) || queued {
            continue;
        }
        let cell = daemon.agents.cell(agent_id);
        let _gate = cell.op.lock().await;
        let still = (daemon.agents.live(agent_id)).is_some_and(|now| Arc::ptr_eq(&now, agent));
        if !still || agent.busy() || agent.idle_for() < after {
            continue;
        }
        info!(
            agent_id,
            provider = agent.info.id,
            "releasing the CLI of an agent idle for an hour; its next prompt resumes it"
        );
        retire(daemon, agent_id, agent);
        super::set_cli(daemon, agent_id, None);
        released.push(agent_id.clone());
    }
    released
}

/// `kill_agent` (Paseo's `closeAgent`): ends the agent's CLI, its turn
/// with it. The agent stays, `closed`, and a later prompt resumes it; so
/// does a message that waited in its inbox, which starts a new CLI once
/// this one is closed.
pub async fn close(daemon: &Arc<Daemon>, key: &str) -> Result<String, String> {
    let agent_id = resolve(daemon, key)?;
    // Held until the agent's record says closed, so a batch the turn's end
    // releases starts its CLI after that, not under it.
    let cell = daemon.agents.cell(&agent_id);
    let _gate = cell.op.lock().await;
    shut(daemon, &agent_id, &cell, Retire::Close).await;
    update_quietly(daemon, &agent_id, |agent| {
        agent.status = AgentStatus::Closed;
        agent.active_turn = None;
        agent.pending_permissions.clear();
        agent.cli = None;
    });
    Ok(agent_id)
}

/// Closes an idle agent's session when its provider's CLI was upgraded
/// since it started, so the batch about to be sent starts
/// the new CLI on the same provider session. A running agent keeps its CLI.
/// Called under the agent's lock, by the step sending the batch.
pub(super) async fn restart_superseded(daemon: &Arc<Daemon>, agent_id: &str) {
    until_retired(daemon, agent_id).await;
    let Some(live) = daemon.agents.live(agent_id) else {
        return;
    };
    let offered = daemon.agents.offered(&live.info.id);
    if offered.is_none_or(|offered| offered.install == live.install) {
        return;
    }
    let idle = {
        let run = live.run();
        run.run.is_none() && !run.asking()
    };
    let still = daemon
        .agents
        .live(agent_id)
        .is_some_and(|now| Arc::ptr_eq(&now, &live));
    if idle && still {
        info!(
            agent_id,
            provider = live.info.id,
            "restarting the agent's CLI, which was upgraded"
        );
        retire(daemon, agent_id, &live);
        // The old CLI lets go of the session before the new one resumes it.
        until_retired(daemon, agent_id).await;
    }
}
