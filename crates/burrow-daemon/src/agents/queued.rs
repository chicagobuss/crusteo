//! An agent's queue on the wire: reading it (`agent.queue.sync`),
//! withdrawing a message from it (`agent.queue.withdraw`) and sending one
//! now (`agent.queue.promote`), as Paseo 0.19.1's session serves them
//! (`session.ts:9611-9720`, `handleAgentQueue*Request`). The changes after a
//! read reach subscribers from the cell itself ([`super::queue_sync`]).

use std::sync::Arc;

use burrow_protocol::queue::{MissReason, PromoteBehavior, QueueCursor};
use serde_json::Value;

use super::cell::Withdrawal;
use super::inbox::{Promotion, Urgency};
use super::pump;
use super::queue_sync::Cursor;
use crate::daemon::Daemon;

/// The agent `key` names, if a client may act on its queue: Paseo's
/// `resolveVisibleAgent` (`session.ts:9732-9744` at v0.19.1) refuses an
/// unknown agent and an archived one, with these words.
fn visible(daemon: &Daemon, key: &str) -> Result<String, String> {
    let (id, archived) = daemon
        .read(|store| {
            let agent = store.find_agent(key)?;
            Some((agent.id.clone(), store.archived.contains_key(&agent.id)))
        })
        .ok_or_else(|| format!("Unknown agent '{key}'"))?;
    if archived {
        return Err(format!("Agent is archived: {key}"));
    }
    Ok(id)
}

/// A read of an agent's queue: its id, the response's `sync` and
/// `snapshot` or `delta`, and the epoch and head it was read at.
pub struct QueueRead {
    pub agent_id: String,
    pub read: Value,
    pub epoch: String,
    pub head: u64,
}

/// Reads the queue of the agent `key` names, after `cursor` if the client
/// has one.
pub fn read_queue(
    daemon: &Daemon,
    key: &str,
    cursor: Option<&QueueCursor>,
) -> Result<QueueRead, String> {
    let agent_id = visible(daemon, key)?;
    let cursor = cursor.map(|cursor| Cursor {
        epoch: cursor.epoch.clone(),
        after_seq: cursor.after_seq,
    });
    let cell = daemon.agents.cell(&agent_id);
    let (read, epoch, head) = cell.queue_read(cursor.as_ref());
    Ok(QueueRead {
        agent_id,
        read,
        epoch,
        head,
    })
}

/// Takes `message_id` out of the queue of the agent `key` names: the
/// agent's id, and the message as it was, or why it was not taken (it is
/// not queued, or the provider is being handed it). Its sender, if it
/// waits, hears it was taken back. The queue without it is saved first: a
/// save that fails is the error, and nothing changed.
pub async fn withdraw_queued(
    daemon: &Arc<Daemon>,
    key: &str,
    message_id: &str,
) -> Result<(String, Result<Value, MissReason>), String> {
    let agent_id = visible(daemon, key)?;
    let Some(cell) = daemon.agents.known_cell(&agent_id) else {
        return Ok((agent_id, Err(MissReason::NotFound)));
    };
    let taken = match cell.withdraw_queued(message_id).await? {
        Withdrawal::Withdrawn(item) => Ok(item),
        Withdrawal::NotFound => Err(MissReason::NotFound),
        Withdrawal::AlreadyDispatching => Err(MissReason::AlreadyDispatching),
    };
    if taken.is_ok() {
        // The finish subscriptions that waited on it go before the
        // withdrawal is answered, as Paseo awaits its withdrawal listeners
        // (`delivery.ts:1438`; Codex's M6b review 16, Gemini's 12).
        // One whose removal cannot be saved is tried again until it is,
        // and observes meanwhile (Codex's M6c review 19).
        if let Err(error) = crate::mcp::finish::withdrawn(daemon, message_id) {
            tracing::warn!(agent_id, message_id, %error, "a withdrawn message's subscription is still saved; trying again");
            crate::mcp::finish::withdrawn_later(daemon, message_id);
        }
        // What the withdrawal released (a queue it no longer holds) goes.
        pump::ensure(daemon, &agent_id, &cell);
    }
    Ok((agent_id, taken))
}

/// Takes the notice `notice_id` out of the agent's queue while it waits
/// there, not yet sent: one whose watch ended says nothing more. Whether it
/// was taken out.
pub(crate) async fn withdraw_notice(daemon: &Arc<Daemon>, agent_id: &str, notice_id: &str) -> bool {
    let Some(cell) = daemon.agents.known_cell(agent_id) else {
        return false;
    };
    let taken = matches!(
        cell.withdraw_queued(notice_id).await,
        Ok(Withdrawal::Withdrawn(_))
    );
    if taken {
        pump::ensure(daemon, agent_id, &cell);
    }
    taken
}

/// Sends `message_id`, and everything queued before it, to the agent `key`
/// names now, steering its running turn or interrupting it: the agent's id,
/// and whether it was promoted, or why not. A held queue is released by it.
pub async fn promote_queued(
    daemon: &Arc<Daemon>,
    key: &str,
    message_id: &str,
    behavior: PromoteBehavior,
) -> Result<(String, Result<(), MissReason>), String> {
    let agent_id = visible(daemon, key)?;
    let Some(cell) = daemon.agents.known_cell(&agent_id) else {
        return Ok((agent_id, Err(MissReason::NotFound)));
    };
    let urgency = match behavior {
        PromoteBehavior::Steer => Urgency::Steer,
        PromoteBehavior::Interrupt => Urgency::Interrupt,
    };
    let promoted = match cell.promote(message_id, urgency).await? {
        Promotion::Promoted => Ok(()),
        Promotion::NotFound => Err(MissReason::NotFound),
        Promotion::AlreadyDispatching => Err(MissReason::AlreadyDispatching),
    };
    if promoted.is_ok() {
        pump::ensure(daemon, &agent_id, &cell);
    }
    Ok((agent_id, promoted))
}
