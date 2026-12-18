//! An agent's queue as a synced collection ([`crate::synced`]):
//! `AgentQueueCollection` in Paseo's `sync/resources.ts`. Each agent's cell
//! keeps the [`View`], under its delivery lock: its items are the inbox's
//! waiting prompts, as `QueuedAgentMessagePayloadSchema` has them
//! (`messages.ts:2299`).

use burrow_protocol::queue::{QueuedMessage, QueuedSender, QueuedState};
use serde_json::{Value, json};

use super::envelope::{Body, OUTSIDE_PREFIX};
use super::inbox::{Sender, Waiting};
use crate::synced::View;

/// An empty queue, not held.
pub(super) fn empty() -> View {
    View::new("id", Vec::new(), meta(false))
}

pub(super) fn meta(held: bool) -> Value {
    json!({"held": held})
}

/// A waiting prompt as `QueuedAgentMessagePayloadSchema` has it
/// (`messages.ts:2299-2310`; `toQueuedAgentMessagePayload`,
/// `session/agent-queue-source.ts:41-55`). Images are left out: Paseo names
/// them as uploaded files with a size, which Burrow does not keep.
pub(super) fn item(waiting: &Waiting<'_, Body>) -> Value {
    let prompt = waiting.prompt;
    let message = QueuedMessage {
        id: prompt.id.clone(),
        seq: waiting.seq.max(1),
        enqueued_at: prompt.body.enqueued_at.clone(),
        text: prompt.body.text.clone(),
        attachments: None,
        sender: sender(&prompt.from, &prompt.body),
        held: waiting.held,
        state: match waiting.dispatching {
            true => QueuedState::Dispatching,
            false => QueuedState::Queued,
        },
        provider_switch: prompt.switch.as_ref().map(|switch| switch.to_json()),
    };
    serde_json::to_value(message).unwrap_or_default()
}

/// `QueuedMessageSenderSchema` (`messages.ts:2276-2297`): a person's
/// prompt, and a schedule's, are the user's; an outside sender is an agent
/// message from `external:<name>`. A sender's title is the one its message
/// was recorded with.
fn sender(from: &Sender, body: &Body) -> QueuedSender {
    let title = (body.user_message["agentMessage"]["sender"]["title"].as_str()).map(str::to_string);
    // A notice's row names its sender on the label: its title, else its id.
    let label = (body.user_message["detail"]["label"].as_str()).map(str::to_string);
    match from {
        Sender::Person | Sender::System => QueuedSender::User,
        Sender::Agent(agent_id) => QueuedSender::AgentMessage {
            agent_id: agent_id.clone(),
            server_id: body.server_id.clone(),
            title,
        },
        Sender::Outside(name) => QueuedSender::AgentMessage {
            agent_id: format!("{OUTSIDE_PREFIX}{name}"),
            server_id: None,
            title: Some(name.clone()),
        },
        Sender::Notice { child, event, .. } => QueuedSender::AgentNotification {
            agent_id: child.clone(),
            server_id: body.server_id.clone(),
            title: label.filter(|label| label != child),
            event: event.clone(),
        },
    }
}
