//! Find's built-in index reads each agent's history once, slowly, behind
//! live recording. The index's sink starts at each agent's end like any
//! sink that starts from now, so new activity is searchable at once; this
//! reads what came before, back to the start of the agent's timeline as the
//! daemon still holds it, up to where live recording began.
//!
//! It is gentle on purpose: a fleet of a hundred agents and more, on a
//! small box. One agent at a time on each host, small pages, a pause after
//! each, and nothing at all while a host is not connected. How far it got
//! on each agent is kept in the index with the page's records, so a Reef
//! started again goes on from there and does not read anything twice.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::index::Progress;
use crate::record::{Cursor, Key};

/// Entries in one page of history.
pub const PAGE: u32 = 50;
/// The pause after each page, on each host.
pub const PAUSE: Duration = Duration::from_secs(2);

/// What to ask a daemon for next about an agent's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The end of its timeline, to learn where it begins and ends.
    Bounds,
    /// The page after this point.
    After { epoch: String, seq: u64 },
}

/// What a page that came back means.
#[derive(Debug, Clone, PartialEq)]
pub enum Landed {
    /// The bounds: nothing to index; save this progress.
    Begin(Progress),
    /// Entries to index (as `fleet-event/1` records, made by the caller
    /// from `entries` in `epoch`), then save this progress.
    Page {
        epoch: String,
        entries: Vec<Value>,
        progress: Progress,
    },
    /// The read failed; tried again after a pause.
    Failed(String),
}

/// One host's turn: which agent it is reading, if one, and when it may ask
/// next.
#[derive(Debug, Default)]
struct Turn {
    agent: Option<String>,
    asking: bool,
    not_before: Option<Instant>,
}

#[derive(Debug)]
pub struct Backfill {
    /// Where pages go; none in a test of the turns alone.
    pub index: Option<std::sync::Arc<super::Index>>,
    pub page: u32,
    pub pause: Duration,
    /// Each agent's progress, as saved.
    progress: HashMap<Key, Progress>,
    /// Agents forgotten so an in-flight read cannot re-insert progress.
    forgotten: HashSet<Key>,
    /// Consecutive failure count and earliest retry time per agent.
    backoff: HashMap<Key, (u32, Instant)>,
    /// Where live recording started (or resumed) per agent, so backfill's
    /// upper bound meets it with no gap.
    live: HashMap<Key, Cursor>,
    /// When true (the recorder is running), wait for live recording to
    /// establish each agent's starting cursor before backfilling it.
    wait_for_live: bool,
    hosts: HashMap<String, Turn>,
}

impl Backfill {
    /// A backfill with the progress the index had saved.
    pub fn new(saved: Vec<(String, String, Progress)>, page: u32, pause: Duration) -> Self {
        Self {
            index: None,
            page: page.max(1),
            pause,
            progress: (saved.into_iter())
                .map(|(host, agent, progress)| ((host, agent), progress))
                .collect(),
            forgotten: HashSet::new(),
            backoff: HashMap::new(),
            live: HashMap::new(),
            wait_for_live: false,
            hosts: HashMap::new(),
        }
    }

    /// Requires live recording to establish each agent's starting cursor
    /// before backfill reads it.
    pub fn require_live(&mut self) {
        self.wait_for_live = true;
    }

    /// Records a live sink cursor already loaded from disk at startup.
    pub fn note_existing_live(&mut self, key: &Key, cursor: Cursor) {
        self.live.insert(key.clone(), cursor.clone());
        if let Some(progress) = self.progress.get_mut(key)
            && !progress.done
            && progress.epoch == cursor.epoch
            && progress.until < cursor.seq
        {
            progress.until = cursor.seq;
        }
    }

    /// Records the cursor where live recording just started for `key`,
    /// extending any reopened backfill progress up to it.
    pub fn live_started(&mut self, key: &Key, cursor: Cursor) {
        self.live.insert(key.clone(), cursor.clone());
        if let Some(progress) = self.progress.get_mut(key) {
            if progress.epoch == cursor.epoch {
                if progress.until < cursor.seq {
                    progress.until = cursor.seq;
                    progress.done = progress.seq >= progress.until;
                }
            } else {
                // Epoch changed while away; re-read bounds in the new epoch.
                self.progress.remove(key);
            }
        }
    }

    /// Reopens all saved backfill progress (e.g. after restoring an older
    /// index database) so gaps up to the new live cursors are filled.
    pub fn reopen_all(&mut self) {
        for progress in self.progress.values_mut() {
            progress.done = false;
            progress.until = 0;
        }
    }

    /// The read to make now on `host`, if it is time: the agent it is
    /// reading, else the next of `agents` (those the host lists) with
    /// history left to read. None while a read is out or the pause runs.
    pub fn due<'a>(
        &mut self,
        host: &str,
        agents: impl IntoIterator<Item = &'a str>,
        now: Instant,
    ) -> Option<(String, Step)> {
        let turn = self.hosts.entry(host.to_string()).or_default();
        if turn.asking || turn.not_before.is_some_and(|at| now < at) {
            return None;
        }
        let listed: HashSet<&str> = agents.into_iter().collect();
        let active = |agent: &str| {
            let key = (host.to_string(), agent.to_string());
            !self.forgotten.contains(&key)
                && !self.index.as_ref().is_some_and(|i| i.is_gone(host, agent))
                && !self
                    .backoff
                    .get(&key)
                    .is_some_and(|(_, retry_at)| now < *retry_at)
                && (!self.wait_for_live || self.live.contains_key(&key))
        };
        // The agent being read, while the host still lists it and it is not gone.
        let current =
            (turn.agent.take()).filter(|agent| listed.contains(agent.as_str()) && active(agent));
        let agent = current.or_else(|| {
            let mut waiting: Vec<&str> = (listed.iter().copied())
                .filter(|agent| {
                    let key = (host.to_string(), agent.to_string());
                    active(agent) && !self.progress.get(&key).is_some_and(|p| p.done)
                })
                .collect();
            // Healthy agents run ahead of failed ones, then steadily by name.
            waiting.sort_by_key(|agent| {
                let failures = self
                    .backoff
                    .get(&(host.to_string(), (*agent).to_string()))
                    .map_or(0, |(n, _)| *n);
                (failures, *agent)
            });
            waiting.first().map(|agent| agent.to_string())
        })?;
        let step = match self.progress.get(&(host.to_string(), agent.clone())) {
            Some(progress) => Step::After {
                epoch: progress.epoch.clone(),
                seq: progress.seq,
            },
            None => Step::Bounds,
        };
        let turn = self.hosts.get_mut(host).expect("the host's turn");
        turn.agent = Some(agent.clone());
        turn.asking = true;
        Some((agent, step))
    }

    /// The daemon's answer to `step` for an agent.
    pub fn landed(&self, key: &Key, step: &Step, page: Result<Value, String>) -> Landed {
        let page = match page {
            Ok(page) => page,
            Err(err) => return Landed::Failed(err),
        };
        let epoch = page["epoch"].as_str().unwrap_or_default().to_string();
        let min = page["window"]["minSeq"].as_u64().unwrap_or(1);
        let max = page["window"]["maxSeq"].as_u64();
        match step {
            Step::Bounds => {
                let until = match self.live.get(key) {
                    Some(live) if live.epoch == epoch => live.seq,
                    _ => max.or(page["endCursor"]["seq"].as_u64()).unwrap_or(0),
                };
                Landed::Begin(Progress {
                    epoch,
                    seq: min.saturating_sub(1),
                    until,
                    done: until == 0 || until < min,
                })
            }
            Step::After { epoch: was, seq } => {
                let saved = self.progress.get(key);
                let until = saved.map_or(0, |p| p.until);
                // The timeline started a new epoch, and live recording has only
                // its last page: its history is read from the beginning.
                if epoch != *was {
                    return self.landed(key, &Step::Bounds, Ok(page));
                }
                // Same-epoch window trim (`cursor.seq + 1 < window.minSeq`):
                // jump to `minSeq - 1` so history up to `until` is still read.
                if page["reset"] == true {
                    let next = min.saturating_sub(1);
                    let done = until == 0 || min > until || next <= *seq;
                    return Landed::Page {
                        epoch: epoch.clone(),
                        entries: Vec::new(),
                        progress: Progress {
                            epoch,
                            seq: if done { *seq } else { next },
                            until,
                            done,
                        },
                    };
                }
                let entries: Vec<Value> = (page["entries"].as_array().into_iter().flatten())
                    .filter(|entry| entry["seqStart"].as_u64().is_some_and(|s| s <= until))
                    .cloned()
                    .collect();
                let end = page["endCursor"]["seq"].as_u64().unwrap_or(*seq).max(*seq);
                let more = page["hasNewer"].as_bool().unwrap_or(false);
                Landed::Page {
                    epoch: epoch.clone(),
                    entries,
                    progress: Progress {
                        epoch,
                        seq: end,
                        until,
                        done: !more || end >= until || end == *seq,
                    },
                }
            }
        }
    }

    /// The page's records are in the index with this progress: the host's
    /// pause starts, and when the agent is done its next agent follows.
    pub fn saved(&mut self, key: &Key, progress: Option<Progress>, now: Instant) {
        self.backoff.remove(key);
        let gone = self.forgotten.contains(key)
            || self
                .index
                .as_ref()
                .is_some_and(|i| i.is_gone(&key.0, &key.1));
        if let Some(progress) = progress
            && !gone
        {
            let done = progress.done;
            self.progress.insert(key.clone(), progress);
            if done && let Some(turn) = self.hosts.get_mut(&key.0) {
                turn.agent = None;
            }
        } else if gone
            && let Some(turn) = self.hosts.get_mut(&key.0)
            && turn.agent.as_deref() == Some(key.1.as_str())
        {
            turn.agent = None;
        }
        let turn = self.hosts.entry(key.0.clone()).or_default();
        turn.asking = false;
        turn.not_before = Some(now + self.pause);
    }

    /// A read that could not be made, or failed: this agent backs off so
    /// healthy agents on the host are not starved while it is retried later.
    pub fn failed(&mut self, key: &Key, now: Instant) {
        let count = self
            .backoff
            .get(key)
            .map_or(1, |(n, _)| n.saturating_add(1));
        let factor = 5u32.saturating_mul(1u32 << (count - 1).min(8));
        let wait = self
            .pause
            .saturating_mul(factor)
            .min(Duration::from_secs(3600));
        self.backoff.insert(key.clone(), (count, now + wait));
        let turn = self.hosts.entry(key.0.clone()).or_default();
        if turn.agent.as_deref() == Some(key.1.as_str()) {
            turn.agent = None;
        }
        turn.asking = false;
        turn.not_before = Some(now + self.pause);
    }

    /// An agent that is gone: its progress goes with it.
    pub fn forget(&mut self, key: &Key) {
        self.forgotten.insert(key.clone());
        self.backoff.remove(key);
        self.progress.remove(key);
        self.live.remove(key);
        if let Some(turn) = self.hosts.get_mut(&key.0)
            && turn.agent.as_deref() == Some(key.1.as_str())
        {
            turn.agent = None;
        }
    }

    /// How many agents still have history to read, of those begun.
    pub fn left(&self) -> usize {
        self.progress.values().filter(|p| !p.done).count()
    }

    /// Agents on `host` that backfill has saved progress for.
    pub fn keys_for_host(&self, host: &str) -> Vec<Key> {
        self.progress
            .keys()
            .filter(|k| k.0 == host)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn key(agent: &str) -> Key {
        ("box".into(), agent.into())
    }

    #[test]
    fn one_agent_at_a_time_per_host_with_a_pause_between_pages() {
        let mut backfill = Backfill::new(Vec::new(), 2, Duration::from_secs(2));
        let t0 = Instant::now();
        let agents = ["b", "a"];
        // The first agent, by name: its bounds first.
        assert_eq!(
            backfill.due("box", agents, t0),
            Some(("a".into(), Step::Bounds))
        );
        // Nothing more on that host while it is out; another host may go.
        assert_eq!(backfill.due("box", agents, t0), None);
        assert!(backfill.due("other", ["x"], t0).is_some());

        let bounds = json!({ "epoch": "e1", "window": { "minSeq": 1, "maxSeq": 5 } });
        let Landed::Begin(progress) = backfill.landed(&key("a"), &Step::Bounds, Ok(bounds)) else {
            panic!("the bounds");
        };
        assert_eq!((progress.seq, progress.until, progress.done), (0, 5, false));
        backfill.saved(&key("a"), Some(progress), t0);
        // The pause, then the same agent's first page.
        assert_eq!(
            backfill.due("box", agents, t0 + Duration::from_secs(1)),
            None
        );
        let step = Step::After {
            epoch: "e1".into(),
            seq: 0,
        };
        assert_eq!(
            backfill.due("box", agents, t0 + Duration::from_secs(2)),
            Some(("a".into(), step.clone()))
        );
        let page = json!({ "epoch": "e1", "hasNewer": true, "endCursor": { "seq": 2 },
            "entries": [ { "seqStart": 1 }, { "seqStart": 2 } ] });
        let Landed::Page {
            entries, progress, ..
        } = backfill.landed(&key("a"), &step, Ok(page))
        else {
            panic!("a page");
        };
        assert_eq!((entries.len(), progress.seq, progress.done), (2, 2, false));
        backfill.saved(&key("a"), Some(progress), t0 + Duration::from_secs(2));
        // The last page stops where live recording began.
        let t1 = t0 + Duration::from_secs(4);
        let (_, step) = backfill.due("box", agents, t1).unwrap();
        let page = json!({ "epoch": "e1", "hasNewer": true, "endCursor": { "seq": 7 },
            "entries": [ { "seqStart": 3 }, { "seqStart": 5 }, { "seqStart": 7 } ] });
        let Landed::Page {
            entries, progress, ..
        } = backfill.landed(&key("a"), &step, Ok(page))
        else {
            panic!("a page");
        };
        assert_eq!(entries.len(), 2, "not past where live recording began");
        assert!(progress.done);
        backfill.saved(&key("a"), Some(progress), t1);
        // Then the next agent.
        let next = backfill.due("box", agents, t1 + Duration::from_secs(2));
        assert_eq!(next, Some(("b".into(), Step::Bounds)));
    }

    #[test]
    fn a_restart_goes_on_from_the_saved_progress() {
        let saved = vec![
            (
                "box".to_string(),
                "a".to_string(),
                Progress {
                    epoch: "e1".into(),
                    seq: 40,
                    until: 90,
                    done: false,
                },
            ),
            (
                "box".to_string(),
                "b".to_string(),
                Progress {
                    epoch: "e1".into(),
                    seq: 9,
                    until: 9,
                    done: true,
                },
            ),
        ];
        let mut backfill = Backfill::new(saved, 50, PAUSE);
        assert_eq!(backfill.left(), 1);
        let now = Instant::now();
        assert_eq!(
            backfill.due("box", ["a", "b"], now),
            Some((
                "a".into(),
                Step::After {
                    epoch: "e1".into(),
                    seq: 40
                }
            ))
        );
        // A timeline that started again is read from its beginning.
        let step = Step::After {
            epoch: "e1".into(),
            seq: 40,
        };
        let page = json!({ "epoch": "e2", "reset": true, "entries": [],
                           "window": { "minSeq": 1, "maxSeq": 90 } });
        let Landed::Begin(progress) = backfill.landed(&key("a"), &step, Ok(page)) else {
            panic!("its beginning");
        };
        assert_eq!(
            progress,
            Progress {
                epoch: "e2".into(),
                seq: 0,
                until: 90,
                done: false
            }
        );
        // An empty one has nothing to read.
        let page = json!({ "epoch": "e2", "reset": true, "entries": [] });
        let Landed::Begin(progress) = backfill.landed(&key("a"), &step, Ok(page)) else {
            panic!("its beginning");
        };
        assert!(progress.done);
        backfill.saved(&key("a"), Some(progress), now);
        assert_eq!(
            backfill.due("box", ["a", "b"], now + PAUSE),
            None,
            "both done"
        );
        // A failure waits longer, and the agent keeps its turn.
        let mut backfill = Backfill::new(Vec::new(), 50, PAUSE);
        backfill.due("box", ["c"], now);
        backfill.failed(&key("c"), now);
        assert_eq!(backfill.due("box", ["c"], now + PAUSE), None);
        assert!(backfill.due("box", ["c"], now + PAUSE * 5).is_some());
    }

    #[test]
    fn a_forgotten_agent_never_resurrects_its_progress() {
        let mut backfill = Backfill::new(Vec::new(), 50, PAUSE);
        let now = Instant::now();
        assert_eq!(
            backfill.due("box", ["a"], now),
            Some(("a".into(), Step::Bounds))
        );
        backfill.forget(&key("a"));
        backfill.saved(
            &key("a"),
            Some(Progress {
                epoch: "e1".into(),
                seq: 10,
                until: 20,
                done: false,
            }),
            now,
        );
        assert_eq!(backfill.left(), 0);
        assert_eq!(backfill.due("box", ["a"], now + PAUSE), None);
    }

    #[test]
    fn a_failing_agent_backs_off_and_does_not_starve_other_agents() {
        let mut backfill = Backfill::new(Vec::new(), 50, PAUSE);
        let t0 = Instant::now();
        let agents = ["a", "b"];
        assert_eq!(
            backfill.due("box", agents, t0),
            Some(("a".into(), Step::Bounds))
        );
        backfill.failed(&key("a"), t0);

        // After a single pause, healthy agent b runs ahead of backed-off a.
        assert_eq!(
            backfill.due("box", agents, t0 + PAUSE),
            Some(("b".into(), Step::Bounds))
        );
        backfill.saved(
            &key("b"),
            Some(Progress {
                epoch: "e1".into(),
                seq: 1,
                until: 1,
                done: true,
            }),
            t0 + PAUSE,
        );

        // Agent a is retried once its 5x backoff expires, and doubles on a second failure.
        assert_eq!(backfill.due("box", agents, t0 + PAUSE * 4), None);
        let t1 = t0 + PAUSE * 5;
        assert_eq!(
            backfill.due("box", agents, t1),
            Some(("a".into(), Step::Bounds))
        );
        backfill.failed(&key("a"), t1);
        assert_eq!(backfill.due("box", agents, t1 + PAUSE * 5), None);
        assert_eq!(
            backfill.due("box", agents, t1 + PAUSE * 10),
            Some(("a".into(), Step::Bounds))
        );
    }

    #[test]
    fn backfill_waits_for_live_cursor_and_fills_reopened_gaps() {
        let mut backfill = Backfill::new(Vec::new(), 50, PAUSE);
        backfill.require_live();
        let t0 = Instant::now();
        // Does not start before the live sink establishes its starting cursor.
        assert_eq!(backfill.due("box", ["a"], t0), None);

        // Live sink started at seq 10 (even if bounds maxSeq was earlier).
        backfill.live_started(
            &key("a"),
            Cursor {
                epoch: "e1".into(),
                seq: 10,
            },
        );
        assert_eq!(
            backfill.due("box", ["a"], t0),
            Some(("a".into(), Step::Bounds))
        );
        let bounds = json!({ "epoch": "e1", "window": { "minSeq": 1, "maxSeq": 8 } });
        let Landed::Begin(progress) = backfill.landed(&key("a"), &Step::Bounds, Ok(bounds)) else {
            panic!("bounds");
        };
        assert_eq!(
            (progress.seq, progress.until, progress.done),
            (0, 10, false)
        );
        backfill.saved(
            &key("a"),
            Some(Progress {
                epoch: "e1".into(),
                seq: 10,
                until: 10,
                done: true,
            }),
            t0,
        );

        // After reopening (backup restore), a new live cursor at seq 25 extends `until`.
        backfill.reopen_all();
        backfill.live_started(
            &key("a"),
            Cursor {
                epoch: "e1".into(),
                seq: 25,
            },
        );
        assert_eq!(
            backfill.due("box", ["a"], t0 + PAUSE),
            Some((
                "a".into(),
                Step::After {
                    epoch: "e1".into(),
                    seq: 10
                }
            ))
        );
    }

    #[test]
    fn a_window_gap_in_the_same_epoch_skips_to_min_seq_instead_of_stopping() {
        let mut backfill = Backfill::new(
            vec![(
                "box".into(),
                "a".into(),
                Progress {
                    epoch: "e1".into(),
                    seq: 0,
                    until: 50,
                    done: false,
                },
            )],
            50,
            PAUSE,
        );
        let step = Step::After {
            epoch: "e1".into(),
            seq: 0,
        };
        let trimmed = json!({
            "epoch": "e1",
            "reset": true,
            "window": { "minSeq": 20, "maxSeq": 55 },
            "entries": []
        });
        let Landed::Page {
            entries, progress, ..
        } = backfill.landed(&key("a"), &step, Ok(trimmed))
        else {
            panic!("a page");
        };
        assert!(entries.is_empty());
        assert_eq!(
            (progress.seq, progress.until, progress.done),
            (19, 50, false)
        );
        backfill.saved(&key("a"), Some(progress), Instant::now());
        assert_eq!(backfill.left(), 1);
    }
}
