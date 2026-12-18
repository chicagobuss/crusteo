//! Paseo's synced collections (`packages/protocol/src/sync/`; the server's
//! `sync/memory-collection.ts` and `versioned-collection.ts`, which this
//! ports): what `<prefix>.sync.request` reads and `<prefix>.update` pushes.
//!
//! A [`View`] holds a collection's items and its meta under one sequence, so
//! a cursor covers both. Its epoch is new with each view, so a client's
//! cursor from before a restart gets a snapshot. The owner replaces the whole
//! state after every change ([`View::replace`]); what differs gets a new
//! sequence number and is published as one delta. Removals are remembered (up
//! to [`MAX_TOMBSTONES`]) so a client that comes back with a cursor gets only
//! the changes since.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use burrow_protocol::synced::Cursor;
use serde_json::{Value, json};

use crate::archive_lists::Archive;

/// Removals remembered before an older cursor gets a snapshot (Paseo's
/// default, `versioned-collection.ts:56`).
pub const MAX_TOMBSTONES: usize = 5_000;

/// Which collection (`sync/resources.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    Queue { agent_id: String },
    Archive(Archive),
}

impl Resource {
    /// Its messages are `<prefix>.sync.request`, `<prefix>.sync.response`
    /// and `<prefix>.update`.
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Queue { .. } => "agent.queue",
            Self::Archive(Archive::Workspaces) => "workspace.archive",
            Self::Archive(Archive::Agents { .. }) => "agent.archive",
        }
    }
}

/// One change, as `<prefix>.update` carries it: the sequence after it, and
/// the delta (`{upserts, removals, meta?}`).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub epoch: String,
    pub seq: u64,
    pub delta: Value,
}

/// A read of a collection: the response's `sync` and `snapshot` or `delta`,
/// and the epoch and head it was read at, for a subscription to go on from.
#[derive(Debug)]
pub struct Read {
    pub resource: Resource,
    pub body: Value,
    pub epoch: String,
    pub head: u64,
    /// Kept by the subscription, for an owner that keeps a view up to date
    /// only while someone watches it.
    pub watch: Option<Arc<()>>,
}

#[derive(Debug, Clone)]
pub struct View {
    /// The field an item is known by.
    id_field: &'static str,
    epoch: String,
    head: u64,
    meta: (u64, Value),
    items: HashMap<String, (u64, Value)>,
    /// Removed ids with the sequence of their removal, oldest first.
    tombstones: VecDeque<(String, u64)>,
    /// Cursors before this sequence missed a removal no longer known.
    expired_through: u64,
}

impl View {
    pub fn new(id_field: &'static str, items: Vec<Value>, meta: Value) -> Self {
        Self::in_epoch(uuid::Uuid::new_v4().to_string(), id_field, items, meta)
    }

    fn in_epoch(epoch: String, id_field: &'static str, items: Vec<Value>, meta: Value) -> Self {
        let mut view = Self {
            id_field,
            epoch,
            head: 0,
            meta: (0, Value::Null),
            items: HashMap::new(),
            tombstones: VecDeque::new(),
            expired_through: 0,
        };
        view.replace(items, meta);
        view
    }

    fn id(&self, item: &Value) -> String {
        item[self.id_field].as_str().unwrap_or_default().to_string()
    }

    /// Makes `items` and `meta` the whole state. What changed gets new
    /// sequence numbers, items first, then the meta, then the removals
    /// (Paseo's `replaceAll`); the change, if any.
    pub fn replace(&mut self, items: Vec<Value>, meta: Value) -> Option<Change> {
        let before = self.head;
        let mut kept = HashSet::with_capacity(items.len());
        for item in items {
            let id = self.id(&item);
            kept.insert(id.clone());
            if self.items.get(&id).is_some_and(|(_, old)| *old == item) {
                continue;
            }
            self.head += 1;
            self.tombstones.retain(|(dead, _)| *dead != id);
            self.items.insert(id, (self.head, item));
        }
        if self.meta.1 != meta {
            self.head += 1;
            self.meta = (self.head, meta);
        }
        let mut gone: Vec<(String, u64)> = (self.items.iter())
            .filter(|(id, _)| !kept.contains(*id))
            .map(|(id, (seq, _))| (id.clone(), *seq))
            .collect();
        // Oldest write first (Paseo goes by its map's insertion order).
        gone.sort_by_key(|(_, seq)| *seq);
        for (id, _) in gone {
            self.items.remove(&id);
            self.head += 1;
            self.tombstones.push_back((id, self.head));
        }
        while self.tombstones.len() > MAX_TOMBSTONES {
            if let Some((_, seq)) = self.tombstones.pop_front() {
                self.expired_through = self.expired_through.max(seq);
            }
        }
        (self.head != before).then(|| Change {
            epoch: self.epoch.clone(),
            seq: self.head,
            delta: self.delta_after(before),
        })
    }

    /// Whether `items` and `meta` are the state now.
    pub fn is(&self, items: &[Value], meta: &Value) -> bool {
        self.meta.1 == *meta
            && self.items.len() == items.len()
            && (items.iter()).all(|item| {
                (self.items.get(&self.id(item))).is_some_and(|(_, value)| value == item)
            })
    }

    /// Items written after `after`, in sequence order, as `{seq, value}`.
    fn items_after(&self, after: u64) -> Vec<Value> {
        let mut items: Vec<&(u64, Value)> = (self.items.values())
            .filter(|(seq, _)| *seq > after)
            .collect();
        items.sort_by_key(|(seq, _)| *seq);
        (items.into_iter())
            .map(|(seq, value)| json!({"seq": seq, "value": value}))
            .collect()
    }

    fn snapshot(&self) -> Value {
        json!({"items": self.items_after(0), "meta": self.meta.1})
    }

    fn delta_after(&self, after: u64) -> Value {
        let removals: Vec<Value> = (self.tombstones.iter())
            .filter(|(_, seq)| *seq > after)
            .map(|(id, seq)| json!({"id": id, "seq": seq}))
            .collect();
        let mut delta = json!({"upserts": self.items_after(after), "removals": removals});
        if self.meta.0 > after {
            delta["meta"] = self.meta.1.clone();
        }
        delta
    }

    /// Reads the collection for a client holding `cursor`
    /// (`memory-collection.ts:228-251`): the changes after a cursor of this
    /// epoch that is still covered, else a snapshot saying why.
    pub fn read(&self, resource: Resource, cursor: Option<&Cursor>) -> Read {
        let after = match cursor {
            None => Err("no_cursor"),
            Some(cursor) if cursor.epoch != self.epoch => Err("epoch_changed"),
            Some(cursor) if !(self.expired_through..=self.head).contains(&cursor.after_seq) => {
                Err("cursor_expired")
            }
            Some(cursor) => Ok(cursor.after_seq),
        };
        let body = match after {
            Ok(after) => json!({
                "sync": {"mode": "changes", "epoch": self.epoch, "headSeq": self.head},
                "delta": self.delta_after(after),
            }),
            Err(reason) => json!({
                "sync": {"mode": "snapshot", "epoch": self.epoch, "headSeq": self.head,
                         "reason": reason},
                "snapshot": self.snapshot(),
            }),
        };
        Read {
            resource,
            body,
            epoch: self.epoch.clone(),
            head: self.head,
            watch: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUEUE: Resource = Resource::Queue {
        agent_id: String::new(),
    };

    fn entry(id: &str, text: &str) -> Value {
        json!({"id": id, "text": text})
    }

    fn held(held: bool) -> Value {
        json!({"held": held})
    }

    fn view(items: Vec<Value>) -> View {
        View::in_epoch("e1".into(), "id", items, held(false))
    }

    fn read(view: &View, epoch: &str, after_seq: u64) -> Value {
        let cursor = Cursor {
            epoch: epoch.into(),
            after_seq,
        };
        view.read(QUEUE, Some(&cursor)).body
    }

    /// `versioned-collection.test.ts` and `memory-collection.test.ts` at
    /// v0.19.1: one sequence for items and meta; only what changed moves.
    #[test]
    fn a_change_is_published_as_what_differs() {
        let mut view = view(Vec::new());
        assert_eq!(view.head, 1, "the meta is the first entry");
        assert_eq!(view.snapshot(), json!({"items": [], "meta": held(false)}));

        let one = view.replace(vec![entry("a", "1")], held(false)).unwrap();
        assert_eq!(one.seq, 2);
        assert_eq!(
            one.delta,
            json!({"upserts": [{"seq": 2, "value": entry("a", "1")}], "removals": []})
        );
        let same = view.replace(vec![entry("a", "1")], held(false));
        assert_eq!(same, None, "no change");
        assert!(view.is(&[entry("a", "1")], &held(false)));
        assert!(!view.is(&[entry("a", "1")], &held(true)));

        let two = view
            .replace(vec![entry("a", "1"), entry("b", "2")], held(true))
            .unwrap();
        assert_eq!(two.seq, 4);
        assert_eq!(
            two.delta,
            json!({"upserts": [{"seq": 3, "value": entry("b", "2")}], "removals": [],
                   "meta": held(true)})
        );

        let three = view.replace(vec![entry("b", "2")], held(true)).unwrap();
        assert_eq!(
            three.delta,
            json!({"upserts": [], "removals": [{"id": "a", "seq": 5}]})
        );
        assert_eq!(
            view.snapshot(),
            json!({"items": [{"seq": 3, "value": entry("b", "2")}], "meta": held(true)})
        );
    }

    /// `memory-collection.ts:228-251`: no cursor or another epoch gets a
    /// snapshot that says why; a cursor of this epoch gets the changes
    /// since, removals included; one past the head or before the
    /// tombstones kept is expired.
    #[test]
    fn a_read_is_the_changes_since_a_cursor_or_a_snapshot() {
        let mut view = view(vec![entry("a", "1"), entry("b", "2")]);
        let at = view.head;
        view.replace(vec![entry("b", "2"), entry("c", "3")], held(false));

        let fresh = view.read(QUEUE, None).body;
        assert_eq!(fresh["sync"]["mode"], "snapshot");
        assert_eq!(fresh["sync"]["reason"], "no_cursor");
        assert_eq!(fresh["sync"]["headSeq"], view.head);
        assert_eq!(fresh["snapshot"]["items"].as_array().unwrap().len(), 2);

        assert_eq!(read(&view, "e0", at)["sync"]["reason"], "epoch_changed");

        let changes = read(&view, "e1", at);
        assert_eq!(changes["sync"]["mode"], "changes");
        assert!(changes["sync"].get("reason").is_none());
        assert_eq!(
            changes["delta"],
            json!({"upserts": [{"seq": 4, "value": entry("c", "3")}],
                   "removals": [{"id": "a", "seq": 5}]})
        );

        let ahead = read(&view, "e1", view.head + 1);
        assert_eq!(ahead["sync"]["reason"], "cursor_expired");
    }

    #[test]
    fn an_old_cursor_past_the_kept_removals_gets_a_snapshot() {
        let mut view = view(Vec::new());
        let start = view.head;
        for n in 0..=MAX_TOMBSTONES {
            view.replace(vec![entry(&format!("m{n}"), "x")], held(false));
        }
        view.replace(Vec::new(), held(false));
        let old = read(&view, "e1", start);
        assert_eq!(old["sync"]["reason"], "cursor_expired");
        let recent = read(&view, "e1", view.head - 1);
        assert_eq!(recent["sync"]["mode"], "changes");
    }

    #[test]
    fn an_entry_that_comes_back_is_no_longer_removed() {
        let mut view = view(vec![entry("a", "1")]);
        view.replace(Vec::new(), held(false));
        let at = view.head;
        view.replace(vec![entry("a", "1")], held(false));
        let delta = &read(&view, "e1", at - 1)["delta"];
        assert_eq!(delta["removals"], json!([]), "{delta}");
        assert_eq!(delta["upserts"][0]["value"], entry("a", "1"));
    }
}
