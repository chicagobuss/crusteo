//! What an agent waits on between turns: its CLI's background work and the
//! agents whose finish it is to be told, as one number in its record
//! (Paseo 0.21's `getAgentWaitingOn`, `agent-manager.ts`). Clients show an
//! idle agent with one as waiting rather than done.
//!
//! Both halves change under locks that must not be held while the record is
//! written (the run's, the finish subscriptions'), so a change only names
//! its agent here and one task counts again.

use std::sync::{Arc, Mutex};

use burrow_protocol::directory::{AgentStatus, AttentionReason, BackgroundWork};
use tokio::sync::mpsc;

use super::update_quietly;
use crate::daemon::Daemon;

pub struct Waiting {
    changed: mpsc::UnboundedSender<String>,
    queue: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
}

impl Default for Waiting {
    fn default() -> Self {
        let (changed, queue) = mpsc::unbounded_channel();
        Self {
            changed,
            queue: Mutex::new(Some(queue)),
        }
    }
}

impl Waiting {
    /// What `agent_id` waits on may have changed.
    pub fn changed(&self, agent_id: &str) {
        let _ = self.changed.send(agent_id.to_string());
    }
}

/// Counts again for each agent named, until the daemon is gone.
pub fn run(daemon: &Arc<Daemon>) {
    let queue = (daemon.waiting.queue.lock())
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let Some(mut queue) = queue else {
        return;
    };
    let daemon = Arc::downgrade(daemon);
    tokio::spawn(async move {
        while let Some(agent_id) = queue.recv().await {
            let Some(daemon) = daemon.upgrade() else {
                return;
            };
            count(&daemon, &agent_id);
        }
    });
}

fn count(daemon: &Daemon, agent_id: &str) {
    let background = (daemon.agents.live(agent_id))
        .map(|live| live.run().background)
        .filter(|count| *count > 0)
        .map(|count| BackgroundWork { count });
    let awaited = crate::mcp::finish::awaited(daemon, agent_id);
    let total = background.map_or(0, |work| work.count) + awaited as u64;
    let waiting_on = (total > 0).then_some(total);
    let before = daemon.read(|store| store.agents.get(agent_id).cloned());
    let Some(before) = before else {
        return;
    };
    if before.background_work == background && before.waiting_on == waiting_on {
        return;
    }
    let after = update_quietly(daemon, agent_id, |agent| {
        agent.background_work = background;
        agent.waiting_on = waiting_on;
    });
    // A finish's alert held while it waited (`permissions::attention`) may
    // have had no later finish to go with: its reply ended before the
    // agent it waited on was let go of. The notifier tells a finish once.
    if let Some(agent) = after
        && before.waiting_on.is_some()
        && waiting_on.is_none()
        && agent.status == AgentStatus::Idle
        && agent.requires_attention
        && agent.attention_reason == Some(AttentionReason::Finished)
    {
        super::permissions::attention(daemon, &agent, AttentionReason::Finished);
    }
}
