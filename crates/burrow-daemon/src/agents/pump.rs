//! The agent's pump: one small task per agent, which keeps the inbox's
//! timers (the quiet window, the look-again while a turn runs) and sends
//! the batches the inbox releases, one at a time under the agent's lock
//! ([`dispatch::run`]): Paseo's "one operation in flight per recipient". It
//! sleeps until it is woken ([`AgentCell::wake`]) or a timer is due, and
//! ends when its agent is deleted or the daemon stops
//! ([`AgentCell::close`]), once it has answered what was in flight.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use super::cell::AgentCell;
use super::dispatch;
use crate::daemon::Daemon;

/// Starts the agent's pump, unless it runs already or the agent is closed.
pub(super) fn ensure(daemon: &Arc<Daemon>, agent_id: &str, cell: &Arc<AgentCell>) {
    if !cell.claim_pump() {
        return;
    }
    let running = Running::new(daemon.agents.pumps.clone());
    tokio::spawn(run(
        Arc::downgrade(daemon),
        agent_id.to_string(),
        cell.clone(),
        running,
    ));
}

/// Counts a pump for as long as its task lives.
struct Running(Arc<AtomicUsize>);

impl Running {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn run(daemon: Weak<Daemon>, agent_id: String, cell: Arc<AgentCell>, _running: Running) {
    loop {
        let timer = cell.next_wake().map(tokio::time::Instant::from_std);
        tokio::select! {
            _ = cell.woken() => {}
            _ = sleep_until(timer) => {}
        }
        // The daemon is gone without having stopped its agents.
        let Some(daemon) = daemon.upgrade() else {
            return;
        };
        while let Some(batch) = cell.next_batch() {
            // For tests: a batch is released (a turn ended, say), and not
            // sent yet.
            daemon.pause("queue-drain");
            // Held until the inbox has the answer: an archive in between
            // would clear the queue without this batch, which then goes back
            // into it and runs in the archived agent.
            let _gate = cell.op.lock().await;
            let result = dispatch::run(&daemon, &agent_id, &cell, &batch).await;
            // For tests: the command has been sent, and the pump has not
            // yet reported the batch. A successful start has already bound
            // its prompts under the run lock; a Stop can still settle the
            // turn before this report.
            daemon.pause("dispatch-sent");
            cell.dispatched(batch.step, result);
        }
        // Closed: what was in flight has its answer, and nothing follows.
        if cell.closed() {
            return;
        }
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use burrow_provider::echo::EchoProvider;

    use super::super::{CreateAgent, create, delete};
    use super::*;
    use crate::daemon::Config;

    async fn daemon_with_agents(count: usize) -> (Arc<Daemon>, Vec<String>, std::path::PathBuf) {
        let daemon = Daemon::new(Config::ephemeral());
        daemon.agents.register(Arc::new(EchoProvider {
            chunk_delay: Duration::ZERO,
            slow_delay: Duration::ZERO,
        }));
        let cwd = std::env::temp_dir().join(format!("burrow-pump-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let mut agents = Vec::new();
        for _ in 0..count {
            let request = CreateAgent {
                provider: "echo".into(),
                cwd: cwd.to_string_lossy().into(),
                ..Default::default()
            };
            agents.push(create(&daemon, request).await.expect("create").id);
        }
        (daemon, agents, cwd)
    }

    async fn until_pumps(daemon: &Daemon, count: usize) {
        let ended = async {
            while daemon.agents.pumps() != count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let left = tokio::time::timeout(Duration::from_secs(5), ended).await;
        assert!(left.is_ok(), "{} pumps, not {count}", daemon.agents.pumps());
    }

    #[tokio::test]
    async fn an_agents_pump_ends_when_the_agent_is_deleted() {
        let (daemon, agents, cwd) = daemon_with_agents(2).await;
        assert_eq!(daemon.agents.pumps(), 2, "one each");
        assert!(delete(&daemon, &agents[0]).await);
        until_pumps(&daemon, 1).await;
        // The other agent's is untouched, and starts no second one.
        ensure(&daemon, &agents[1], &daemon.agents.cell(&agents[1]));
        assert_eq!(daemon.agents.pumps(), 1);
        daemon.agents.shutdown();
        until_pumps(&daemon, 0).await;
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn every_pump_ends_when_the_daemon_stops() {
        let (daemon, agents, cwd) = daemon_with_agents(3).await;
        assert_eq!(daemon.agents.pumps(), 3);
        daemon.agents.shutdown();
        until_pumps(&daemon, 0).await;
        // A stopped daemon starts none.
        ensure(&daemon, &agents[0], &daemon.agents.cell(&agents[0]));
        assert_eq!(daemon.agents.pumps(), 0);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
