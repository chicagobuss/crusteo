//! Agents' queues across a restart (`crusteo/design-030-northstar.md` §4.1,
//! milestone M3; Paseo 0.19.1's `delivery.ts` `start`, `restore` and
//! `reconcile`, `:1163-1223`, `:1323-1348`).
//!
//! Each agent's cell saves its inbox's waiting prompts as they change
//! ([`to_saved`]). At start, [`restore`] puts each saved queue back into
//! its agent's inbox, held state included:
//!
//! - a queue of an agent that no longer exists is removed; an archived
//!   agent keeps only what would unarchive it (`:1331-1341`);
//! - a prompt saved as `dispatching` may have reached the agent before the
//!   daemon stopped: when the agent's timeline has its row, it did, and it
//!   is not sent again; else it goes back to waiting and is sent once more
//!   (`reconcile`, `:1164-1183`: a repeat is recoverable, a lost message is
//!   not).
//!
//! The pumps start once the server does ([`resume`]), each after its
//! agent's provider is found, so a restored queue is not sent to a provider
//! that is still being looked for.

use std::sync::Arc;

use tracing::{info, warn};

use super::envelope::Body;
use super::inbox::{Prompt, Saved, Sender, Switch, Urgency, Waiting};
use super::messages::row_after;
use crate::daemon::Daemon;
use crate::persist::{QueuedMessage, SavedSender, SavedState, SavedUrgency};

/// A waiting prompt as it is saved.
pub(super) fn to_saved(waiting: Waiting<'_, Body>) -> QueuedMessage {
    let prompt = waiting.prompt;
    QueuedMessage {
        id: prompt.id.clone(),
        seq: waiting.seq,
        enqueued_at: prompt.body.enqueued_at.clone(),
        text: prompt.body.text.clone(),
        images: prompt.body.kept.clone(),
        sender: match &prompt.from {
            Sender::Person => SavedSender::Person,
            Sender::Agent(agent_id) => SavedSender::Agent {
                agent_id: agent_id.clone(),
                server_id: prompt.body.server_id.clone(),
            },
            Sender::Outside(name) => SavedSender::Outside { name: name.clone() },
            Sender::Notice {
                child,
                event,
                title,
            } => SavedSender::Notice {
                agent_id: child.clone(),
                event: event.clone(),
                server_id: prompt.body.server_id.clone(),
                title: title.clone(),
            },
            Sender::System => SavedSender::System,
        },
        session_mode: prompt.mode.clone(),
        provider_switch: prompt.switch.as_deref().map(Switch::to_json),
        unarchive: prompt.unarchive,
        alone: prompt.alone,
        urgency: waiting.urgency.map(|urgency| match urgency {
            Urgency::Steer => SavedUrgency::Steer,
            Urgency::Interrupt => SavedUrgency::Interrupt,
        }),
        held: waiting.held,
        promoted: waiting.promoted,
        state: match waiting.dispatching {
            true => SavedState::Dispatching,
            false => SavedState::Queued,
        },
        fingerprint: Some(format!("{:016x}", prompt.body.fingerprint)),
        attempted_upto: prompt.body.attempted_upto,
    }
}

/// The prompt a saved message is again: its provider text made anew from
/// what was sent, its images read back from where they were kept.
fn from_saved(daemon: &Daemon, saved: QueuedMessage) -> Saved<Body> {
    let mut server = None;
    let from = match saved.sender {
        SavedSender::Person => Sender::Person,
        SavedSender::Agent {
            agent_id,
            server_id,
        } => {
            server = server_id;
            Sender::Agent(agent_id)
        }
        SavedSender::Outside { name } => Sender::Outside(name),
        SavedSender::Notice {
            agent_id,
            event,
            server_id,
            title,
        } => {
            server = server_id;
            Sender::Notice {
                child: agent_id,
                event,
                title,
            }
        }
        SavedSender::System => Sender::System,
    };
    let images = daemon.attachments.images(&saved.images);
    let mut body = Body::new(daemon, &from, server.as_deref(), &saved.id, &saved.text);
    body = body.with_images(&from, images, saved.images);
    body.enqueued_at = saved.enqueued_at;
    body.fingerprint = (saved.fingerprint.as_deref())
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .unwrap_or_default();
    body.attempted_upto = saved.attempted_upto;
    Saved {
        prompt: Prompt {
            id: saved.id,
            from,
            body,
            mode: saved.session_mode,
            unarchive: saved.unarchive,
            alone: saved.alone,
            switch: (saved.provider_switch.as_ref())
                .and_then(Switch::from_json)
                .map(Box::new),
        },
        seq: saved.seq,
        urgency: saved.urgency.map(|urgency| match urgency {
            SavedUrgency::Steer => Urgency::Steer,
            SavedUrgency::Interrupt => Urgency::Interrupt,
        }),
        held: saved.held,
        promoted: saved.promoted,
    }
}

/// Puts each saved queue back into its agent's inbox (see the module's
/// rules), and saves it again as it now stands. Called once, as the daemon
/// opens its home, before anything is admitted.
pub(crate) fn restore(daemon: &Arc<Daemon>, queues: Vec<(String, Vec<QueuedMessage>)>) {
    for (agent_id, messages) in queues {
        let (active, archived) = daemon.read(|store| {
            (
                store.agents.get(&agent_id).is_some(),
                store.archived.contains_key(&agent_id),
            )
        });
        let cell = daemon.agents.cell(&agent_id);
        if !active && !archived {
            warn!(agent_id, "removing the saved queue of a gone agent");
            cell.restore_saved(Vec::new());
            daemon.agents.forget_cell(&agent_id);
            continue;
        }
        let mut kept = Vec::new();
        for message in messages {
            let message_id = message.id.as_str();
            if archived && !message.unarchive {
                info!(agent_id, message_id, "dropped: an archived agent's");
                continue;
            }
            // A row of its last attempt says it reached the agent; one of
            // an attempt a Stop handed back before it began says nothing
            // (Codex's M6b review 3, Gemini's 10).
            if message.state == SavedState::Dispatching
                && row_after(daemon, &agent_id, message_id, message.attempted_upto).is_some()
            {
                info!(agent_id, message_id, "dropped: it reached the agent");
                continue;
            }
            kept.push(from_saved(daemon, message));
        }
        let restored = kept.len();
        cell.restore_saved(kept);
        if restored > 0 {
            info!(agent_id, restored, "restored the agent's queue");
            daemon.agents.restored(&agent_id);
        }
    }
}

/// Starts the pumps of the agents whose queues were restored, each once its
/// provider is found. Called as the server starts.
pub(crate) fn resume(daemon: &Arc<Daemon>) {
    for agent_id in daemon.agents.take_restored() {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            super::until_provider_of(&daemon, &agent_id).await;
            let cell = daemon.agents.cell(&agent_id);
            super::pump::ensure(&daemon, &agent_id, &cell);
        });
    }
}
