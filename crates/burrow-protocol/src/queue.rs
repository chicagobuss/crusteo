//! The host queue on the wire, as Paseo 0.19.1 has it
//! (`packages/protocol/src/messages.ts`): what an agent's queue, a synced
//! collection ([`crate::synced`]), holds, withdrawing
//! and promoting one of its messages (`agent.queue.withdraw`,
//! `agent.queue.promote`), and the receipt a send gets at admission
//! (`send_agent_message_response`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SYNC_REQUEST: &str = "agent.queue.sync.request";
pub const UPDATE: &str = "agent.queue.update";
pub const WITHDRAW_REQUEST: &str = "agent.queue.withdraw.request";
pub const WITHDRAW_RESPONSE: &str = "agent.queue.withdraw.response";
pub const PROMOTE_REQUEST: &str = "agent.queue.promote.request";
pub const PROMOTE_RESPONSE: &str = "agent.queue.promote.response";

/// `AgentQueueCollection`'s args: whose queue.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueArgs {
    pub agent_id: String,
}

/// `QueuedMessageSenderSchema` (`messages.ts:2276-2297`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueuedSender {
    User,
    #[serde(rename_all = "camelCase")]
    AgentMessage {
        agent_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AgentNotification {
        agent_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// `finished`, `errored`, `permission-required` or `closed`.
        event: String,
    },
    ChangeRequestUpdate {
        url: String,
    },
}

/// Where a queued message is: waiting, or being handed to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedState {
    Queued,
    Dispatching,
}

/// `QueuedAgentMessagePayloadSchema` (`messages.ts:2299-2310`): one entry
/// of an agent's queue. `seq` is its place in admission order, from 1.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    pub id: String,
    pub seq: u64,
    pub enqueued_at: String,
    pub text: String,
    /// `AgentAttachment[]`; left out when there are none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Value>>,
    pub sender: QueuedSender,
    pub held: bool,
    pub state: QueuedState,
    /// `QueuedProviderSwitchSchema` (`messages.ts:1476-1482`): the provider
    /// the chat moves to before this message runs; left out for one that
    /// does not switch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_switch: Option<Value>,
}

/// `agent.queue.withdraw.request` (`messages.ts:2327-2332`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WithdrawRequest {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
}

/// `ActiveTurnBehaviorSchema`, what a promoted message does to a running
/// turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromoteBehavior {
    Interrupt,
    Steer,
}

/// `agent.queue.promote.request` (`messages.ts:2334-2340`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromoteRequest {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub active_turn_behavior: PromoteBehavior,
}

/// `AgentQueueMissReasonSchema` (`messages.ts:5664`): the message is not in
/// the queue, or the provider is being handed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissReason {
    NotFound,
    AlreadyDispatching,
}

/// `agent.queue.withdraw.response`'s payload (`messages.ts:5667-5678`).
/// `item` is the message taken out (a [`QueuedMessage`]); `reason` says why
/// none was; `error`, a request that failed (an unknown agent).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WithdrawResponse {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub withdrawn: bool,
    pub item: Option<Value>,
    pub reason: Option<MissReason>,
    pub error: Option<String>,
}

/// `agent.queue.promote.response`'s payload (`messages.ts:5680-5690`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromoteResponse {
    pub request_id: String,
    pub agent_id: String,
    pub message_id: String,
    pub promoted: bool,
    pub reason: Option<MissReason>,
    pub error: Option<String>,
}

/// The receipt fields of `send_agent_message_response`
/// (`messages.ts:5928-5940`), for a message admitted to the queue:
/// `deliveryStatus: "queued"`, its id, the behaviour it got
/// (`queue`, `steer` or `interrupt`) and what its sender is told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub delivery_status: &'static str,
    pub message_id: String,
    pub active_turn_behavior: &'static str,
    pub guidance: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `QueuedAgentMessagePayloadSchema` with each sender kind.
    #[test]
    fn a_queued_message_has_paseos_shape() {
        let message = QueuedMessage {
            id: "m1".into(),
            seq: 3,
            enqueued_at: "2026-12-04T00:00:00.000Z".into(),
            text: "check it".into(),
            attachments: None,
            sender: QueuedSender::AgentMessage {
                agent_id: "a2".into(),
                server_id: None,
                title: Some("planner".into()),
            },
            held: false,
            state: QueuedState::Dispatching,
            provider_switch: None,
        };
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            json!({"id": "m1", "seq": 3, "enqueuedAt": "2026-12-04T00:00:00.000Z",
                   "text": "check it", "held": false, "state": "dispatching",
                   "sender": {"kind": "agent_message", "agentId": "a2", "title": "planner"}})
        );
        // One that switches providers says so (`providerSwitch`).
        let switching = QueuedMessage {
            provider_switch: Some(json!({"provider": "codex"})),
            ..message.clone()
        };
        let value = serde_json::to_value(&switching).unwrap();
        assert_eq!(value["providerSwitch"], json!({"provider": "codex"}));
        let senders = [
            (QueuedSender::User, json!({"kind": "user"})),
            (
                QueuedSender::AgentNotification {
                    agent_id: "c1".into(),
                    server_id: Some("srv".into()),
                    title: None,
                    event: "finished".into(),
                },
                json!({"kind": "agent_notification", "agentId": "c1", "serverId": "srv",
                       "event": "finished"}),
            ),
            (
                QueuedSender::ChangeRequestUpdate {
                    url: "https://example.com/pr/1".into(),
                },
                json!({"kind": "change_request_update", "url": "https://example.com/pr/1"}),
            ),
        ];
        for (sender, wire) in senders {
            assert_eq!(serde_json::to_value(&sender).unwrap(), wire);
        }
    }

    #[test]
    fn withdraw_and_promote_have_paseos_shapes() {
        let withdraw: WithdrawRequest = serde_json::from_value(json!({
            "type": WITHDRAW_REQUEST, "requestId": "r1", "agentId": "a1", "messageId": "m1",
        }))
        .unwrap();
        assert_eq!(withdraw.message_id, "m1");
        let promote: PromoteRequest = serde_json::from_value(json!({
            "type": PROMOTE_REQUEST, "requestId": "r2", "agentId": "a1", "messageId": "m1",
            "activeTurnBehavior": "steer",
        }))
        .unwrap();
        assert_eq!(promote.active_turn_behavior, PromoteBehavior::Steer);
        // The behaviour is required, and `queue` is not one.
        for behavior in [json!(null), json!("queue")] {
            let request = json!({"requestId": "r3", "agentId": "a1", "messageId": "m1",
                                 "activeTurnBehavior": behavior});
            assert!(serde_json::from_value::<PromoteRequest>(request).is_err());
        }

        let missed = WithdrawResponse {
            request_id: "r1".into(),
            agent_id: "a1".into(),
            message_id: "m1".into(),
            withdrawn: false,
            item: None,
            reason: Some(MissReason::AlreadyDispatching),
            error: None,
        };
        assert_eq!(
            serde_json::to_value(&missed).unwrap(),
            json!({"requestId": "r1", "agentId": "a1", "messageId": "m1", "withdrawn": false,
                   "item": null, "reason": "already_dispatching", "error": null})
        );
        let promoted = PromoteResponse {
            request_id: "r2".into(),
            agent_id: "a1".into(),
            message_id: "m1".into(),
            promoted: false,
            reason: Some(MissReason::NotFound),
            error: None,
        };
        assert_eq!(
            serde_json::to_value(&promoted).unwrap(),
            json!({"requestId": "r2", "agentId": "a1", "messageId": "m1", "promoted": false,
                   "reason": "not_found", "error": null})
        );
    }

    #[test]
    fn a_receipt_has_paseos_fields() {
        let receipt = Receipt {
            delivery_status: "queued",
            message_id: "m1".into(),
            active_turn_behavior: "steer",
            guidance: "Steering the running turn.".into(),
        };
        assert_eq!(
            serde_json::to_value(&receipt).unwrap(),
            json!({"deliveryStatus": "queued", "messageId": "m1", "activeTurnBehavior": "steer",
                   "guidance": "Steering the running turn."})
        );
    }
}
