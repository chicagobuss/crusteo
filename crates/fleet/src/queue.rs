//! An agent's message queue as its host keeps it (Paseo 0.19's host queue,
//! `features.agentMessageQueue`): a synced collection a client subscribes
//! to with `agent.queue.sync`, then keeps current from `agent.queue.update`.
//!
//! The wire is Paseo's `defineSyncCollectionSchemas`
//! (`packages/protocol/src/sync/schemas.ts@v0.19.1`): a response carries a
//! snapshot, or the changes since a cursor; an update carries the changes
//! from `prevSeq` to `seq` under one epoch. Items sort by their own `seq`
//! (`sync/resources.ts`, `AgentQueueCollection.compare`). A client that
//! misses an update (another epoch, or a `prevSeq` that is not its head)
//! syncs again from its cursor.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The feature a host advertises when it keeps agents' queues.
pub const FEATURE: &str = "agentMessageQueue";

/// One message waiting for its agent (`QueuedAgentMessagePayload`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: String,
    /// Its place in delivery order.
    pub seq: u64,
    pub enqueued_at: String,
    pub text: String,
    /// `user`, `agent`, `agent_notification` or `change_request_update`.
    pub sender_kind: String,
    /// The sending agent's title (or id), for an agent's message or notice.
    pub sender: Option<String>,
    /// Waiting for the next prompt after a Stop.
    pub held: bool,
    /// Already on its way to the provider: it can no longer be withdrawn.
    pub dispatching: bool,
    /// The provider it moves the agent to before it runs (Paseo 0.19).
    pub switch_to: Option<String>,
}

impl QueuedMessage {
    fn from_value(value: &Value) -> Option<Self> {
        let sender = &value["sender"];
        let named = (sender["title"].as_str())
            .or(sender["agentId"].as_str())
            .map(str::to_string);
        Some(Self {
            id: value["id"].as_str()?.to_string(),
            seq: value["seq"].as_u64()?,
            enqueued_at: value["enqueuedAt"].as_str().unwrap_or_default().to_string(),
            text: value["text"].as_str().unwrap_or_default().to_string(),
            sender_kind: sender["kind"].as_str().unwrap_or("user").to_string(),
            sender: named,
            held: value["held"].as_bool().unwrap_or(false),
            dispatching: value["state"] == "dispatching",
            switch_to: value["providerSwitch"]["provider"]
                .as_str()
                .map(str::to_string),
        })
    }
}

/// A host's queue for one agent, as far as this client has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentQueue {
    /// The subscription its updates come under.
    pub subscription: Option<String>,
    epoch: String,
    /// The last update applied: the cursor to sync again from.
    head_seq: u64,
    /// By item id.
    items: BTreeMap<String, QueuedMessage>,
    /// The whole queue waits for the next prompt (after a Stop).
    pub held: bool,
}

/// What an update did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Applied,
    /// It does not follow what this client has: sync again from
    /// [`AgentQueue::cursor`].
    Resync,
}

impl AgentQueue {
    /// The messages, in delivery order.
    pub fn messages(&self) -> Vec<&QueuedMessage> {
        let mut messages: Vec<&QueuedMessage> = self.items.values().collect();
        messages.sort_by_key(|message| message.seq);
        messages
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Where a new sync request continues from, once this client has any.
    pub fn cursor(&self) -> Option<(&str, u64)> {
        (!self.epoch.is_empty()).then_some((self.epoch.as_str(), self.head_seq))
    }

    /// Takes an `agent.queue.sync.response` payload: a snapshot replaces
    /// what this client had, changes apply on top. An error leaves it.
    pub fn apply_response(&mut self, payload: &Value) -> Result<(), String> {
        if let Some(error) = payload["error"].as_str() {
            return Err(error.to_string());
        }
        let sync = &payload["sync"];
        let epoch = sync["epoch"].as_str().unwrap_or_default().to_string();
        // Changes, or a snapshot, of this epoch up to a head older than this
        // client's are from a sync overtaken by a newer one: applied, they
        // would bring back what left since, and move the cursor back
        // (Gemini's M5 review 8; Codex's M6b review 28).
        let head = sync["headSeq"].as_u64();
        if !self.epoch.is_empty()
            && epoch == self.epoch
            && head.is_some_and(|head| head < self.head_seq)
        {
            return Err(format!(
                "a stale queue sync: {} up to {} after {}",
                sync["mode"].as_str().unwrap_or("changes"),
                head.unwrap_or_default(),
                self.head_seq
            ));
        }
        if sync["mode"] == "changes" && epoch == self.epoch {
            self.apply_delta(&payload["delta"]);
        } else {
            self.items.clear();
            for entry in payload["snapshot"]["items"]
                .as_array()
                .into_iter()
                .flatten()
            {
                self.upsert(entry);
            }
            self.held = payload["snapshot"]["meta"]["held"]
                .as_bool()
                .unwrap_or(false);
        }
        self.epoch = epoch;
        self.head_seq = sync["headSeq"].as_u64().unwrap_or(self.head_seq);
        if let Some(id) = payload["subscriptionId"].as_str() {
            self.subscription = Some(id.to_string());
        }
        Ok(())
    }

    /// Takes an `agent.queue.update` payload.
    pub fn apply_update(&mut self, payload: &Value) -> Applied {
        let follows = payload["epoch"].as_str() == Some(self.epoch.as_str())
            && payload["prevSeq"].as_u64() == Some(self.head_seq);
        if !follows {
            return Applied::Resync;
        }
        self.apply_delta(&payload["event"]);
        self.head_seq = payload["seq"].as_u64().unwrap_or(self.head_seq);
        Applied::Applied
    }

    fn apply_delta(&mut self, delta: &Value) {
        for removal in delta["removals"].as_array().into_iter().flatten() {
            if let Some(id) = removal["id"].as_str() {
                self.items.remove(id);
            }
        }
        for entry in delta["upserts"].as_array().into_iter().flatten() {
            self.upsert(entry);
        }
        if let Some(held) = delta["meta"]["held"].as_bool() {
            self.held = held;
        }
    }

    /// A `{seq, value}` entry.
    fn upsert(&mut self, entry: &Value) {
        if let Some(message) = QueuedMessage::from_value(&entry["value"]) {
            self.items.insert(message.id.clone(), message);
        }
    }
}

/// Subscribes to `agent_id`'s queue, from `cursor` when this client has one.
pub fn sync_request(agent_id: &str, cursor: Option<(&str, u64)>) -> Value {
    let mut request = json!({
        "type": "agent.queue.sync.request",
        "args": { "agentId": agent_id },
        "subscribe": {},
    });
    if let Some((epoch, after)) = cursor {
        request["sync"] = json!({ "epoch": epoch, "afterSeq": after });
    }
    request
}

/// Takes a queued message back before it is sent.
pub fn withdraw_request(agent_id: &str, message_id: &str) -> Value {
    json!({ "type": "agent.queue.withdraw.request", "agentId": agent_id, "messageId": message_id })
}

/// Sends a queued message now, and everything queued before it, steering
/// the running turn (Paseo 0.19's "Send now", which steers, #11827).
pub fn promote_request(agent_id: &str, message_id: &str) -> Value {
    json!({ "type": "agent.queue.promote.request", "agentId": agent_id,
            "messageId": message_id, "activeTurnBehavior": "steer" })
}

/// Why a withdraw or promote did nothing, from its response: None when it
/// took effect.
pub fn missed(payload: &Value, done: &str) -> Option<String> {
    if payload[done] == true {
        return None;
    }
    if let Some(error) = payload["error"].as_str() {
        return Some(error.to_string());
    }
    Some(match payload["reason"].as_str() {
        Some("already_dispatching") => "It is already being sent".into(),
        Some("not_found") => "It is no longer queued".into(),
        _ => "The host did not take it".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, seq: u64, state: &str) -> Value {
        json!({"seq": seq, "value": {"id": id, "seq": seq, "enqueuedAt": "t", "text": format!("text {id}"),
               "sender": {"kind": "agent", "agentId": "a9", "title": "Reviewer"},
               "held": false, "state": state}})
    }

    #[test]
    fn a_snapshot_then_updates_in_order_keep_the_queue() {
        let mut queue = AgentQueue::default();
        queue
            .apply_response(
                &json!({"requestId": "r", "subscriptionId": "sub-1", "error": null,
                "sync": {"mode": "snapshot", "epoch": "e1", "headSeq": 4},
                "snapshot": {"items": [item("m2", 2, "queued"), item("m1", 1, "dispatching")],
                             "meta": {"held": false}}}),
            )
            .unwrap();
        assert_eq!(queue.subscription.as_deref(), Some("sub-1"));
        let ids: Vec<&str> = queue.messages().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2"]);
        assert!(queue.messages()[0].dispatching);
        assert_eq!(queue.messages()[0].sender.as_deref(), Some("Reviewer"));

        // m1 left (its turn began), m3 came, the queue is held.
        let update = json!({"subscriptionId": "sub-1", "epoch": "e1", "prevSeq": 4, "seq": 6,
            "event": {"upserts": [item("m3", 3, "queued")], "removals": [{"id": "m1", "seq": 5}],
                      "meta": {"held": true}}});
        assert_eq!(queue.apply_update(&update), Applied::Applied);
        let ids: Vec<&str> = queue.messages().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m2", "m3"]);
        assert!(queue.held);
        assert_eq!(queue.cursor(), Some(("e1", 6)));
    }

    #[test]
    fn a_missed_update_or_a_new_epoch_asks_for_a_resync() {
        let mut queue = AgentQueue::default();
        queue
            .apply_response(
                &json!({"error": null, "sync": {"mode": "snapshot", "epoch": "e1", "headSeq": 2},
                "snapshot": {"items": [item("m1", 1, "queued")], "meta": {"held": false}}}),
            )
            .unwrap();
        let gap = json!({"epoch": "e1", "prevSeq": 3, "seq": 4,
            "event": {"upserts": [], "removals": [{"id": "m1", "seq": 4}]}});
        assert_eq!(queue.apply_update(&gap), Applied::Resync);
        assert_eq!(queue.messages().len(), 1, "a missed update changes nothing");
        let restarted = json!({"epoch": "e2", "prevSeq": 2, "seq": 3,
            "event": {"upserts": [], "removals": []}});
        assert_eq!(queue.apply_update(&restarted), Applied::Resync);
        // Syncing again from the cursor brings the changes.
        assert_eq!(
            sync_request("a1", queue.cursor())["sync"],
            json!({"epoch": "e1", "afterSeq": 2})
        );
        queue
            .apply_response(
                &json!({"error": null, "sync": {"mode": "changes", "epoch": "e1", "headSeq": 4},
                "delta": {"upserts": [], "removals": [{"id": "m1", "seq": 4}]}}),
            )
            .unwrap();
        assert!(queue.is_empty());
    }

    /// Gemini's M5 review 8: of two syncs from one cursor, the one that
    /// lands last may be the older; its changes are refused, not applied
    /// over the newer state.
    #[test]
    fn a_stale_sync_does_not_bring_back_what_left() {
        let mut queue = AgentQueue::default();
        queue
            .apply_response(
                &json!({"error": null, "sync": {"mode": "snapshot", "epoch": "e1", "headSeq": 1},
                "snapshot": {"items": [], "meta": {"held": false}}}),
            )
            .unwrap();
        let upsert = json!({"error": null, "subscriptionId": "sub-2",
            "sync": {"mode": "changes", "epoch": "e1", "headSeq": 4},
            "delta": {"upserts": [item("m2", 2, "queued")], "removals": []}});
        queue.apply_response(&upsert).unwrap();
        let removal = json!({"subscriptionId": "sub-2", "epoch": "e1", "prevSeq": 4, "seq": 5,
            "event": {"upserts": [], "removals": [{"id": "m2", "seq": 5}]}});
        assert_eq!(queue.apply_update(&removal), Applied::Applied);
        let mut stale = upsert.clone();
        stale["subscriptionId"] = json!("sub-3");
        assert!(queue.apply_response(&stale).is_err());
        assert!(queue.is_empty(), "m2 came back");
        assert_eq!(queue.cursor(), Some(("e1", 5)));
        assert_eq!(queue.subscription.as_deref(), Some("sub-2"));
    }

    /// Codex's M6b review 28: a snapshot of this epoch that lands late is
    /// as stale as changes are, and does not move the queue back.
    #[test]
    fn a_late_snapshot_does_not_move_the_queue_back() {
        let mut queue = AgentQueue::default();
        let snapshot = |head: u64, items: Vec<Value>| {
            json!({"error": null, "sync": {"mode": "snapshot", "epoch": "e1", "headSeq": head},
                   "snapshot": {"items": items, "meta": {"held": false}}})
        };
        queue.apply_response(&snapshot(5, Vec::new())).unwrap();
        let late = snapshot(3, vec![item("m2", 2, "queued")]);
        assert!(queue.apply_response(&late).is_err());
        assert!(queue.is_empty(), "m2 came back");
        assert_eq!(queue.cursor(), Some(("e1", 5)));
        // Another epoch's is the host's new queue, whatever its head.
        let restarted = json!({"error": null, "sync": {"mode": "snapshot", "epoch": "e2",
            "headSeq": 1}, "snapshot": {"items": [item("m9", 1, "queued")], "meta": {}}});
        queue.apply_response(&restarted).unwrap();
        assert_eq!(queue.cursor(), Some(("e2", 1)));
    }

    #[test]
    fn requests_and_misses_have_paseos_shapes() {
        assert_eq!(
            sync_request("a1", None),
            json!({"type": "agent.queue.sync.request", "args": {"agentId": "a1"}, "subscribe": {}})
        );
        assert_eq!(promote_request("a1", "m1")["activeTurnBehavior"], "steer");
        assert_eq!(withdraw_request("a1", "m1")["messageId"], "m1");
        assert_eq!(
            missed(&json!({"withdrawn": true, "error": null}), "withdrawn"),
            None
        );
        assert_eq!(
            missed(
                &json!({"withdrawn": false, "reason": "already_dispatching", "error": null}),
                "withdrawn"
            )
            .as_deref(),
            Some("It is already being sent")
        );
        assert!(
            AgentQueue::default()
                .apply_response(&json!({"error": "Agent is archived: a1"}))
                .is_err()
        );
    }
}
