//! An agent's queue as Paseo 0.19.1's synced collection: what
//! `agent.queue.sync.request` reads and `agent.queue.update` pushes
//! (`packages/protocol/src/sync/`, `AgentQueueCollection` in
//! `sync/resources.ts`; the server's `sync/memory-collection.ts` and
//! `versioned-collection.ts`, which this ports).
//!
//! Each agent's cell keeps one [`QueueView`]: its items (the inbox's waiting
//! prompts, as `QueuedAgentMessagePayloadSchema` has them, `messages.ts:2299`)
//! and its meta (`{held}`), under one sequence, so a cursor covers both. The
//! epoch is new with each cell, so a client's cursor from before a restart
//! gets a snapshot. The cell replaces the whole state after every change
//! ([`QueueView::replace`]); what differs gets a new sequence number and is
//! published as one delta. Removals are remembered (up to [`MAX_TOMBSTONES`])
//! so a client that comes back with a cursor gets only the changes since.
//!
//! Pure: the cell owns it under its delivery lock.

use std::collections::{HashMap, VecDeque};

use burrow_protocol::queue::{QueuedMessage, QueuedSender, QueuedState};
use serde_json::{Value, json};

use super::envelope::{Body, OUTSIDE_PREFIX};
use super::inbox::{Sender, Waiting};

/// Removals remembered before an older cursor gets a snapshot (Paseo's
/// default, `versioned-collection.ts:56`).
pub const MAX_TOMBSTONES: usize = 5_000;

/// The meta entry's id; items are `item:<message id>`
/// (`memory-collection.ts:78-79`).
const META_ID: &str = "meta";
const ITEM_PREFIX: &str = "item:";

/// One change, as `agent.queue.update` carries it: the sequence before and
/// after, and the delta (`{upserts, removals, meta?}`).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub epoch: String,
    pub prev_seq: u64,
    pub seq: u64,
    pub delta: Value,
}

/// A cursor a client holds: the epoch and the last sequence it has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub epoch: String,
    pub after_seq: u64,
}

#[derive(Debug)]
pub struct QueueView {
    epoch: String,
    head: u64,
    /// Entry id to its sequence and value: `meta`, and `item:<id>`.
    entries: HashMap<String, (u64, Value)>,
    /// Removed entry ids with the sequence of their removal, oldest first.
    tombstones: VecDeque<(String, u64)>,
    /// Cursors at or before this sequence missed a removal no longer known.
    expired_through: u64,
}

impl Default for QueueView {
    fn default() -> Self {
        Self::new(uuid::Uuid::new_v4().to_string())
    }
}

impl QueueView {
    /// An empty view in `epoch`, not held.
    pub fn new(epoch: String) -> Self {
        let mut view = Self {
            epoch,
            head: 0,
            entries: HashMap::new(),
            tombstones: VecDeque::new(),
            expired_through: 0,
        };
        view.replace(Vec::new(), false);
        view
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn head(&self) -> u64 {
        self.head
    }

    /// Makes `items` (in queue order) and `held` the whole state. What
    /// changed gets new sequence numbers, items first, then the meta, then
    /// the removals (Paseo's `replaceAll`); the change, if any.
    pub fn replace(&mut self, items: Vec<Value>, held: bool) -> Option<Change> {
        let before = self.head;
        let mut kept = Vec::with_capacity(items.len() + 1);
        for item in items {
            let id = format!("{ITEM_PREFIX}{}", item["id"].as_str().unwrap_or_default());
            kept.push(id.clone());
            self.upsert(id, item);
        }
        kept.push(META_ID.to_string());
        self.upsert(META_ID.to_string(), json!({"held": held}));
        let mut gone: Vec<(String, u64)> = (self.entries.iter())
            .filter(|(id, _)| !kept.contains(id))
            .map(|(id, (seq, _))| (id.clone(), *seq))
            .collect();
        // Oldest write first (Paseo goes by its map's insertion order).
        gone.sort_by_key(|(_, seq)| *seq);
        for (id, _) in gone {
            self.entries.remove(&id);
            self.head += 1;
            self.tombstones.retain(|(dead, _)| *dead != id);
            self.tombstones.push_back((id, self.head));
        }
        while self.tombstones.len() > MAX_TOMBSTONES {
            if let Some((_, seq)) = self.tombstones.pop_front() {
                self.expired_through = self.expired_through.max(seq);
            }
        }
        (self.head != before).then(|| Change {
            epoch: self.epoch.clone(),
            prev_seq: before,
            seq: self.head,
            delta: self.delta_after(before),
        })
    }

    /// Whether `items` and `held` are the state now.
    pub fn is(&self, items: &[Value], held: bool) -> bool {
        let meta = (self.entries.get(META_ID)).is_some_and(|(_, meta)| meta["held"] == held);
        meta && self.entries.len() == items.len() + 1
            && items.iter().all(|item| {
                let id = format!("{ITEM_PREFIX}{}", item["id"].as_str().unwrap_or_default());
                let entry = self.entries.get(&id);
                entry.is_some_and(|(_, value)| value == item)
            })
    }

    fn upsert(&mut self, id: String, value: Value) {
        if self.entries.get(&id).is_some_and(|(_, old)| *old == value) {
            return;
        }
        self.head += 1;
        self.tombstones.retain(|(dead, _)| *dead != id);
        self.entries.insert(id, (self.head, value));
    }

    /// The whole state: `{items: [{seq, value}], meta}`, items in sequence
    /// order.
    pub fn snapshot(&self) -> Value {
        let mut items: Vec<(u64, &Value)> = (self.entries.iter())
            .filter(|(id, _)| id.as_str() != META_ID)
            .map(|(_, (seq, value))| (*seq, value))
            .collect();
        items.sort_by_key(|(seq, _)| *seq);
        let items: Vec<Value> = (items.into_iter())
            .map(|(seq, value)| json!({"seq": seq, "value": value}))
            .collect();
        let meta = (self.entries.get(META_ID)).map_or(json!({"held": false}), |(_, v)| v.clone());
        json!({"items": items, "meta": meta})
    }

    /// What changed after `after`: `{upserts, removals, meta?}`.
    fn delta_after(&self, after: u64) -> Value {
        let mut upserts: Vec<(u64, &Value)> = (self.entries.iter())
            .filter(|(id, (seq, _))| *seq > after && id.as_str() != META_ID)
            .map(|(_, (seq, value))| (*seq, value))
            .collect();
        upserts.sort_by_key(|(seq, _)| *seq);
        let upserts: Vec<Value> = (upserts.into_iter())
            .map(|(seq, value)| json!({"seq": seq, "value": value}))
            .collect();
        let removals: Vec<Value> = (self.tombstones.iter())
            .filter(|(_, seq)| *seq > after)
            .map(|(id, seq)| {
                let id = id.strip_prefix(ITEM_PREFIX).unwrap_or(id);
                json!({"id": id, "seq": seq})
            })
            .collect();
        let mut delta = json!({"upserts": upserts, "removals": removals});
        if let Some((seq, meta)) = self.entries.get(META_ID)
            && *seq > after
        {
            delta["meta"] = meta.clone();
        }
        delta
    }

    /// The `sync`, and `snapshot` or `delta`, fields of a
    /// `agent.queue.sync.response` for a client holding `cursor`
    /// (`memory-collection.ts:228-251`): the changes after a cursor of this
    /// epoch that is still covered, else a snapshot saying why.
    pub fn read(&self, cursor: Option<&Cursor>) -> Value {
        let reason = match cursor {
            None => Some("no_cursor"),
            Some(cursor) if cursor.epoch != self.epoch => Some("epoch_changed"),
            Some(cursor) if cursor.after_seq < self.expired_through => Some("cursor_expired"),
            Some(cursor) if cursor.after_seq > self.head => Some("cursor_expired"),
            Some(_) => None,
        };
        match (reason, cursor) {
            (None, Some(cursor)) => json!({
                "sync": {"mode": "changes", "epoch": self.epoch, "headSeq": self.head},
                "delta": self.delta_after(cursor.after_seq),
            }),
            (reason, _) => json!({
                "sync": {"mode": "snapshot", "epoch": self.epoch, "headSeq": self.head,
                         "reason": reason},
                "snapshot": self.snapshot(),
            }),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, text: &str) -> Value {
        json!({"id": id, "text": text})
    }

    /// `versioned-collection.test.ts` and `memory-collection.test.ts` at
    /// v0.19.1: one sequence for items and meta; only what changed moves.
    #[test]
    fn a_change_is_published_as_what_differs() {
        let mut view = QueueView::new("e1".into());
        assert_eq!(view.head(), 1, "the meta is the first entry");
        assert_eq!(
            view.snapshot(),
            json!({"items": [], "meta": {"held": false}})
        );

        let one = view.replace(vec![entry("a", "1")], false).unwrap();
        assert_eq!((one.prev_seq, one.seq), (1, 2));
        assert_eq!(
            one.delta,
            json!({"upserts": [{"seq": 2, "value": entry("a", "1")}], "removals": []})
        );
        let same = view.replace(vec![entry("a", "1")], false);
        assert_eq!(same, None, "no change");

        let two = view
            .replace(vec![entry("a", "1"), entry("b", "2")], true)
            .unwrap();
        assert_eq!((two.prev_seq, two.seq), (2, 4));
        assert_eq!(
            two.delta,
            json!({"upserts": [{"seq": 3, "value": entry("b", "2")}], "removals": [],
                   "meta": {"held": true}})
        );

        let three = view.replace(vec![entry("b", "2")], true).unwrap();
        assert_eq!(
            three.delta,
            json!({"upserts": [], "removals": [{"id": "a", "seq": 5}]})
        );
        assert_eq!(
            view.snapshot(),
            json!({"items": [{"seq": 3, "value": entry("b", "2")}], "meta": {"held": true}})
        );
    }

    /// `memory-collection.ts:228-251`: no cursor or another epoch gets a
    /// snapshot that says why; a cursor of this epoch gets the changes
    /// since, removals included; one past the head or before the
    /// tombstones kept is expired.
    #[test]
    fn a_read_is_the_changes_since_a_cursor_or_a_snapshot() {
        let mut view = QueueView::new("e1".into());
        view.replace(vec![entry("a", "1"), entry("b", "2")], false);
        let at = view.head();
        view.replace(vec![entry("b", "2"), entry("c", "3")], false);

        let fresh = view.read(None);
        assert_eq!(fresh["sync"]["mode"], "snapshot");
        assert_eq!(fresh["sync"]["reason"], "no_cursor");
        assert_eq!(fresh["sync"]["headSeq"], view.head());
        assert_eq!(fresh["snapshot"]["items"].as_array().unwrap().len(), 2);

        let other = Cursor {
            epoch: "e0".into(),
            after_seq: at,
        };
        assert_eq!(view.read(Some(&other))["sync"]["reason"], "epoch_changed");

        let mine = Cursor {
            epoch: "e1".into(),
            after_seq: at,
        };
        let changes = view.read(Some(&mine));
        assert_eq!(changes["sync"]["mode"], "changes");
        assert!(changes["sync"].get("reason").is_none());
        assert_eq!(
            changes["delta"],
            json!({"upserts": [{"seq": 4, "value": entry("c", "3")}],
                   "removals": [{"id": "a", "seq": 5}]})
        );

        let ahead = Cursor {
            epoch: "e1".into(),
            after_seq: view.head() + 1,
        };
        assert_eq!(view.read(Some(&ahead))["sync"]["reason"], "cursor_expired");
    }

    #[test]
    fn an_old_cursor_past_the_kept_removals_gets_a_snapshot() {
        let mut view = QueueView::new("e1".into());
        let start = view.head();
        for n in 0..=MAX_TOMBSTONES {
            view.replace(vec![entry(&format!("m{n}"), "x")], false);
        }
        view.replace(Vec::new(), false);
        let old = Cursor {
            epoch: "e1".into(),
            after_seq: start,
        };
        assert_eq!(view.read(Some(&old))["sync"]["reason"], "cursor_expired");
        let recent = Cursor {
            epoch: "e1".into(),
            after_seq: view.head() - 1,
        };
        assert_eq!(view.read(Some(&recent))["sync"]["mode"], "changes");
    }

    #[test]
    fn an_entry_that_comes_back_is_no_longer_removed() {
        let mut view = QueueView::new("e1".into());
        view.replace(vec![entry("a", "1")], false);
        view.replace(Vec::new(), false);
        let at = view.head();
        view.replace(vec![entry("a", "1")], false);
        let cursor = Cursor {
            epoch: "e1".into(),
            after_seq: at - 1,
        };
        let delta = &view.read(Some(&cursor))["delta"];
        assert_eq!(delta["removals"], json!([]), "{delta}");
        assert_eq!(delta["upserts"][0]["value"], entry("a", "1"));
    }
}
