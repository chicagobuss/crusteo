//! What finish notices ([`crate::mcp::finish`]) see of an agent: what it
//! did, in order, from a cursor ([`Follow`]); where a prompt sent to it
//! stands; what will start its next turn by itself; and its record. Reads
//! only; the agent's cell keeps the facts.

use std::sync::Arc;

use burrow_protocol::directory::{AgentSnapshot, AgentStatus};
use burrow_protocol::notices::{Closure, Work};
use tokio::sync::watch;

use super::cell::AgentCell;
pub(crate) use super::cell::Happened;
use super::inbox::End;
use super::prompts::Stand;
pub(crate) use super::turn::{CancelCause, Retire, TurnOutcome};
use crate::daemon::Daemon;

/// Where a prompt sent to an agent stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PromptAt {
    /// In the agent's queue: waiting its turn, held, or being sent.
    Waiting,
    /// Bound to a turn. `taken`: where the agent's log was when its CLI
    /// took it up, once it has. `lost`: not taken up, and never will be:
    /// the session it was sent to was let go of (a delete, or a close or an
    /// archive whose interrupt timed out) before its CLI said anything of
    /// it (Gemini's M6c review 2).
    Bound { taken: Option<u64>, lost: bool },
    /// Its row is in the agent's timeline, and the table that would say
    /// more forgot it (Burrow restarted, or it was evicted): its CLI took
    /// it up, when is not known (Gemini's M6c review 1, Codex's 6).
    Recorded,
    /// It left the queue without a turn: taken back (`error` none), or not
    /// delivered.
    Ended { error: Option<String> },
    /// It left the queue as its agent was archived or deleted.
    Cleared(Closure),
    /// Neither the agent's table nor its timeline knows of it.
    Unknown,
}

/// Where the prompt `message_id` sent to `agent_id` stands: the cell's
/// table, else the agent's timeline (Burrow restarted since).
pub(crate) fn prompt_at(daemon: &Daemon, agent_id: &str, message_id: &str) -> PromptAt {
    let cell = daemon.agents.known_cell(agent_id);
    stand_in(daemon, cell.as_deref(), agent_id, message_id)
}

/// [`prompt_at`], by `cell`'s table.
fn stand_in(
    daemon: &Daemon,
    cell: Option<&AgentCell>,
    agent_id: &str,
    message_id: &str,
) -> PromptAt {
    match cell.and_then(|cell| cell.stand(message_id).map(|stand| (cell, stand))) {
        Some((_, Stand::Waiting { .. })) => PromptAt::Waiting,
        Some((cell, Stand::Bound { turn, taken, .. })) => {
            // A session still the agent's says of its turns in the end
            // (their start, or their end takes them up); one let go of
            // first says nothing more.
            let current = cell.session().map(|live| live.generation);
            let lost = taken.is_none() && current != Some(turn.generation);
            PromptAt::Bound { taken, lost }
        }
        Some((_, Stand::Ended(End::Withdrawn))) => PromptAt::Ended { error: None },
        Some((_, Stand::Ended(End::Cleared(closure)))) => PromptAt::Cleared(closure),
        Some((_, Stand::Ended(End::Rejected { error } | End::Undelivered { reason: error }))) => {
            PromptAt::Ended { error: Some(error) }
        }
        None => match super::messages::row_of(daemon, agent_id, message_id) {
            Some(_) => PromptAt::Recorded,
            None => PromptAt::Unknown,
        },
    }
}

/// [`super::cell::AgentCell::outcome`] as the wire says it, for a wait's
/// answer (Burrow's `outcome` extra, design-031 commit 26).
pub(crate) fn outcome_wire(
    daemon: &Daemon,
    agent_id: &str,
    turn_id: &str,
) -> Option<serde_json::Value> {
    let outcome = (daemon.agents.known_cell(agent_id)).and_then(|cell| cell.outcome(turn_id))?;
    Some(outcome.wire())
}

/// One agent followed from a cursor: what it did since, in order.
pub(crate) struct Follow {
    cell: Arc<AgentCell>,
    cursor: u64,
    changes: watch::Receiver<u64>,
}

impl Follow {
    /// Follows `agent_id` from now on.
    pub(crate) fn from_now(daemon: &Daemon, agent_id: &str) -> Follow {
        Self::from(daemon, agent_id, None)
    }

    /// Follows `agent_id` from `cursor` in its log, or from now.
    pub(crate) fn from(daemon: &Daemon, agent_id: &str, cursor: Option<u64>) -> Follow {
        let cell = daemon.agents.cell(agent_id);
        let changes = cell.changes();
        let cursor = cursor.unwrap_or_else(|| cell.head());
        Follow {
            cell,
            cursor,
            changes,
        }
    }

    /// [`prompt_at`], by this agent's own cell: one deleted since keeps
    /// what became of its prompts (Codex's M6b review 12, Gemini's 3).
    pub(crate) fn prompt_at(&self, daemon: &Daemon, agent_id: &str, message_id: &str) -> PromptAt {
        stand_in(daemon, Some(&self.cell), agent_id, message_id)
    }

    /// [`AgentCell::cleared`].
    pub(crate) async fn queue_saved(&self) {
        self.cell.cleared().await;
    }

    /// What happened since the last call, in order, each with its place,
    /// and whether some of it was forgotten before it was read.
    pub(crate) fn read(&mut self) -> (Vec<(u64, Happened)>, bool) {
        let (new, next, missed) = self.cell.since(self.cursor);
        self.cursor = next;
        (new, missed)
    }

    /// Until the agent's cell changes (a happening, a prompt bound or held).
    pub(crate) async fn changed(&mut self) {
        if self.changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether what was queued for the agent has gone to it, or waits on
    /// something only its user can do: a permission, or a Stop's hold
    /// (Paseo's `waitForDispatch`, `delivery.ts:1505-1537` at v0.19.1).
    /// A person's prompt still being sent counts, a provider switch's first
    /// turn on the provider it moves to among them (Paseo's wait also waits
    /// for an active switch, `waitForProviderSwitchUnlessAborted`,
    /// `session.ts:10359-10360`).
    pub(crate) fn dispatch_settled(&self, daemon: &Daemon, agent_id: &str) -> bool {
        asking(daemon, agent_id) || !(self.cell.has_pending() || self.cell.has_people())
    }
}

fn asking(daemon: &Daemon, agent_id: &str) -> bool {
    daemon.read(|store| {
        (store.agents.get(agent_id)).is_some_and(|a| !a.pending_permissions.is_empty())
    })
}

/// Runs `look` with the agent's run held, if its CLI runs: a turn's end
/// changes the agent's record and is kept among its happenings under the
/// run, so what `look` reads of the two agrees.
pub(crate) fn under_run<T>(daemon: &Daemon, agent_id: &str, look: impl FnOnce() -> T) -> T {
    let live = daemon.agents.live(agent_id);
    let _run = live.as_ref().map(|live| live.run());
    look()
}

/// `agent_id` messaged `caller` itself, the message saved: its report,
/// kept among its happenings.
pub(crate) fn reported(daemon: &Daemon, agent_id: &str, caller: &str) {
    let (caller, cell) = (caller.to_string(), daemon.agents.cell(agent_id));
    cell.happened(Happened::Reported { caller });
}

/// Where the agent's next happening goes: a mark that what comes after it
/// happened later.
pub(crate) fn head(daemon: &Daemon, agent_id: &str) -> u64 {
    daemon.agents.cell(agent_id).head()
}

/// The agent's record: active, or archived.
pub(crate) fn snapshot(daemon: &Daemon, agent_id: &str) -> Option<AgentSnapshot> {
    daemon.read(|store| store.find_agent(agent_id).cloned())
}

/// Whether the agent runs a turn, or one is being started.
pub(crate) fn busy(agent: &AgentSnapshot) -> bool {
    agent.active_turn.is_some()
        || matches!(
            agent.status,
            AgentStatus::Running | AgentStatus::Initializing
        )
}

/// What will start the agent's next turn without a new prompt: a turn that
/// runs or is being started, its CLI's background work that wakes it, and prompts that
/// wait in its queue and are not held (Paseo's `pendingWork`,
/// `finish-subscriptions/internal/observation.ts:134-142`). Agents it waits
/// on are the notices' own to say. Finish notices do not count, waiting or
/// in a turn of their own: agents that follow each other would each be the
/// other's pending work for good (#11969).
pub(crate) fn pending_work(daemon: &Daemon, agent_id: &str) -> Vec<Work> {
    let cell = daemon.agents.known_cell(agent_id);
    let live = cell.as_ref().and_then(|cell| cell.session());
    // All read with the run held: a prompt that leaves the queue as its turn
    // begins is seen in one or the other, and a turn of notices is not taken
    // for another that begins meanwhile.
    let state = live.as_ref().map(|live| live.run());
    let run = state.as_ref().and_then(|state| state.run.as_ref());
    let notice_only = run.is_some_and(|run| run.notice_only);
    let mut work = Vec::new();
    if !notice_only && daemon.read(|store| store.agents.get(agent_id).is_some_and(busy)) {
        work.push(Work::Turn);
    }
    if state.as_ref().is_some_and(|state| state.wakes) {
        work.push(Work::BackgroundWork);
    }
    if cell.is_some_and(|cell| cell.has_pending_work()) {
        work.push(Work::QueuedMessages);
    }
    work
}

/// The agent's latest reply, as its timeline stood at row `upto` (now,
/// with none).
pub(crate) fn reply_of(daemon: &Daemon, agent_id: &str, upto: Option<u64>) -> Option<String> {
    super::reply_upto(daemon, agent_id, upto).filter(|text| !text.trim().is_empty())
}
