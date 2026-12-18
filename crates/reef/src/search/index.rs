//! Find's built-in index: SQLite FTS5 in Reef's data dir, fed by the
//! recorder as one more sink, so it gets the same scrubbed `fleet-event/1`
//! records any sink does, resumes from its own cursors, and is told
//! `forget`. It needs no other service, so Find works on any Reef.
//!
//! - Records are rows of `records`; `records_fts` indexes their `body`
//!   (external content, `porter unicode61 tokenchars '_'`, so `run_tests`
//!   stays one word).
//! - A record still growing (`partial`) waits in `pending` until its id has
//!   been quiet for [`QUIET_MS`] or its final version comes. Kept on disk,
//!   so a reply cut off by a crash, which never gets a final version, is
//!   still indexed after the restart.
//! - It stays within `max_days` and `max_bytes`, dropping the oldest rows a
//!   batch at a time. Size is the pages in use, not the file's size: SQLite
//!   reuses freed pages rather than shrink the file, so a file-size check
//!   would go on dropping rows for ever once the cap was reached. See
//!   [`Index::evict`] for how it gets there without dropping too much.
//! - One connection writes; searches read on connections of their own (the
//!   database is written ahead, so readers do not wait on the writer), and
//!   a search whose client has gone is interrupted ([`Cancel`]).
//! - On Unix the files are the owner's alone: they hold the fleet's words.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::config::IndexConfig;
use super::gone::Gone;
use super::query::{self, Request};
use crate::record::sink::{Batch, Outcome};

/// How long a growing record's id must be quiet before it is indexed as it is.
pub const QUIET_MS: i64 = 30_000;
/// The most rows dropped in one round when the index is over its size.
const EVICT_MAX: i64 = 2_000;
/// Rows dropped at once for age, and the most batches of them in a round.
const EVICT_AGE: i64 = 500;
const AGE_BATCHES: usize = 20;
/// Pages a round of settling merges, after rows were dropped for size.
const MERGE_PAGES: i64 = 4_000;
/// Rounds of settling at most before the size is looked at again.
const SETTLE_ROUNDS: u32 = 200;
/// Quiet growing records indexed per transaction.
const SETTLE_BATCH: i64 = 200;
/// Connections kept for searches.
const READERS: usize = 4;
const DAY_MS: i64 = 86_400_000;

/// Where dropping rows for size has got to ([`Index::evict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evicting {
    /// Within its size, or not looked at since the last round settled.
    Idle,
    /// Dropping the oldest rows, a batch a round, down to this many.
    Dropping { target: i64 },
    /// Merging the full-text index, so the dropped rows' words free their
    /// pages, before the size is measured again.
    Settling { rounds: u32 },
}

/// A search's way to be stopped: set when its client has gone, and it
/// interrupts the query running, if one is.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    running: Mutex<Option<rusqlite::InterruptHandle>>,
}

impl Cancel {
    pub fn cancel(&self) {
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(handle) = running.as_ref() {
            handle.interrupt();
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Which way the index reads a query; see [`query`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Search,
    Question,
}

/// A record as the index holds it, for the contract check's oracle.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub id: String,
    pub host: String,
    pub agent: String,
    pub kind: String,
    pub at_ms: i64,
    pub body: String,
}

pub struct Index {
    /// The one connection that writes.
    writer: Mutex<Connection>,
    /// Connections for searches, made as needed and kept; none for an index
    /// in memory, whose searches use the writer's.
    readers: Mutex<Vec<Connection>>,
    path: Option<PathBuf>,
    config: IndexConfig,
    gone: Arc<Gone>,
    evicting: Mutex<Evicting>,
    /// This database's own id, made with it, and how many of the recorder's
    /// batches it has taken: the recorder's saved cursors for the index are
    /// thrown away when they were saved for another database, or for this one
    /// further along (it was restored from an older copy), so it fills again.
    instance: String,
    batches: AtomicU64,
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Index").finish_non_exhaustive()
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS records (
    n INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    host TEXT NOT NULL,
    agent TEXT NOT NULL,
    title TEXT,
    workspace_id TEXT,
    workspace TEXT,
    labels TEXT NOT NULL,
    turn TEXT,
    kind TEXT NOT NULL,
    at TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS records_at ON records (at_ms, n);
CREATE INDEX IF NOT EXISTS records_agent ON records (host, agent);
CREATE VIRTUAL TABLE IF NOT EXISTS records_fts USING fts5 (
    body, content = 'records', content_rowid = 'n',
    tokenize = "porter unicode61 tokenchars '_'", prefix = '2 3'
);
CREATE TRIGGER IF NOT EXISTS records_added AFTER INSERT ON records BEGIN
    INSERT INTO records_fts (rowid, body) VALUES (new.n, new.body);
END;
CREATE TRIGGER IF NOT EXISTS records_dropped AFTER DELETE ON records BEGIN
    INSERT INTO records_fts (records_fts, rowid, body) VALUES ('delete', old.n, old.body);
END;
CREATE TABLE IF NOT EXISTS pending (
    id TEXT PRIMARY KEY,
    host TEXT NOT NULL,
    agent TEXT NOT NULL,
    record TEXT NOT NULL,
    seen_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS backfill (
    host TEXT NOT NULL,
    agent TEXT NOT NULL,
    epoch TEXT NOT NULL,
    seq INTEGER NOT NULL,
    until INTEGER NOT NULL,
    done INTEGER NOT NULL,
    PRIMARY KEY (host, agent)
);
"#;

/// How far the backfill has read an agent's history ([`super::backfill`]):
/// through `seq` of `epoch`, up to `until`, where live recording began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub epoch: String,
    pub seq: u64,
    pub until: u64,
    pub done: bool,
}

impl Index {
    /// The index at `path`, made if new; in memory with none.
    pub fn open(path: Option<&Path>, config: IndexConfig, gone: Arc<Gone>) -> Result<Self, String> {
        let db = match path {
            Some(path) => {
                private_file(path)?;
                Connection::open(path)
            }
            None => Connection::open_in_memory(),
        };
        let at = path.map_or("the index in memory".into(), |p| p.display().to_string());
        let db = db.map_err(|err| format!("{at}: {err}"))?;
        // Written ahead and synced at each commit: a batch the recorder is
        // told was taken is on disk, as for its other sinks.
        db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA busy_timeout = 5000;",
        )
        .and_then(|()| db.execute_batch(SCHEMA))
        .map_err(|err| format!("{at}: {err}"))?;
        let meta = |key: &str| -> Option<String> {
            db.query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
        };
        let instance = match meta("instance") {
            Some(instance) => instance,
            None => {
                let instance = crate::config::new_token()?;
                db.execute(
                    "INSERT INTO meta (key, value) VALUES ('instance', ?1)",
                    params![instance],
                )
                .map_err(|err| format!("{at}: {err}"))?;
                instance
            }
        };
        let batches = meta("batches").and_then(|n| n.parse().ok()).unwrap_or(0);
        Ok(Self {
            writer: Mutex::new(db),
            readers: Mutex::new(Vec::new()),
            path: path.map(Path::to_path_buf),
            config,
            gone,
            evicting: Mutex::new(Evicting::Idle),
            instance,
            batches: AtomicU64::new(batches),
        })
    }

    /// This database's own id.
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// How many of the recorder's batches it has taken, ever.
    pub fn batches(&self) -> u64 {
        self.batches.load(Ordering::SeqCst)
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A panic while holding it leaves nothing half-written: SQLite
        // rolls back a transaction that was not committed.
        self.writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A connection to read with, given back when done: one of the kept
    /// ones, or a new one; the writer's for an index in memory.
    fn read<T>(
        &self,
        cancel: &Cancel,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        if cancel.cancelled() {
            return Err("cancelled".into());
        }
        let Some(path) = &self.path else {
            let db = self.db();
            return run_cancellable(&db, cancel, f);
        };
        let kept = self.readers.lock().unwrap_or_else(|p| p.into_inner()).pop();
        let db = match kept {
            Some(db) => db,
            None => {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let db = Connection::open_with_flags(path, flags).map_err(|err| err.to_string())?;
                db.busy_timeout(Duration::from_secs(5))
                    .map_err(|err| err.to_string())?;
                db
            }
        };
        let result = run_cancellable(&db, cancel, f);
        let mut readers = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        if readers.len() < READERS {
            readers.push(db);
        }
        result
    }

    /// Whether `host`/`agent` has been marked deleted.
    pub fn is_gone(&self, host: &str, agent: &str) -> bool {
        self.gone.contains(host, agent)
    }

    /// A batch of records from the recorder. Growing ones wait; a `forget`
    /// drops everything the index holds for its agent.
    pub fn take(&self, records: &[Value], now_ms: i64) -> Result<(), String> {
        let mut db = self.db();
        let tx = db.transaction().map_err(|err| err.to_string())?;
        let mut forgotten = Vec::new();
        let mut forgotten_in_batch = std::collections::HashSet::new();
        for record in records {
            let (Some(id), Some(host), Some(agent)) = (
                record["id"].as_str(),
                record["host"].as_str(),
                record["agent"]["id"].as_str(),
            ) else {
                continue;
            };
            let kind = record["kind"].as_str().unwrap_or_default();
            if kind == "forget" {
                tx.execute(
                    "DELETE FROM records WHERE host = ?1 AND agent = ?2",
                    params![host, agent],
                )
                .and_then(|_| {
                    tx.execute(
                        "DELETE FROM pending WHERE host = ?1 AND agent = ?2",
                        params![host, agent],
                    )
                })
                .and_then(|_| {
                    tx.execute(
                        "DELETE FROM backfill WHERE host = ?1 AND agent = ?2",
                        params![host, agent],
                    )
                })
                .map_err(|err| err.to_string())?;
                self.gone.remember(host, agent);
                let key = (host.to_string(), agent.to_string());
                forgotten_in_batch.insert(key.clone());
                forgotten.push(key);
                continue;
            }
            if forgotten_in_batch.contains(&(host.to_string(), agent.to_string()))
                || self.gone.contains(host, agent)
                || !self.config.kinds.iter().any(|k| k == kind)
            {
                continue;
            }
            if record["partial"] == true {
                // Only what the index keeps of it, its words cut as they
                // will be, not the whole record.
                let kept = slim(record, self.config.max_body);
                tx.execute(
                    "INSERT OR REPLACE INTO pending (id, host, agent, record, seen_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, host, agent, kept.to_string(), now_ms],
                )
                .map_err(|err| err.to_string())?;
            } else {
                tx.execute("DELETE FROM pending WHERE id = ?1", params![id])
                    .map_err(|err| err.to_string())?;
                self.put(&tx, record, now_ms)?;
            }
        }
        let batches = self.batches() + 1;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('batches', ?1)",
            params![batches.to_string()],
        )
        .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())?;
        self.batches.store(batches, Ordering::SeqCst);
        drop(db);
        // Already held in memory; flush to disk and log if disk fails so
        // the recorder retries without repeating this committed SQLite batch.
        for (host, agent) in forgotten {
            if let Err(err) = self.gone.insert(&host, &agent) {
                eprintln!("reef: keeping {host}/{agent} as deleted for Find: {err}");
            }
        }
        Ok(())
    }

    /// Where the backfill got to on each agent it has begun, as saved.
    pub fn backfill_progress(&self) -> Result<Vec<(String, String, Progress)>, String> {
        let db = self.db();
        let mut statement = db
            .prepare("SELECT host, agent, epoch, seq, until, done FROM backfill")
            .map_err(|err| err.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    Progress {
                        epoch: row.get(2)?,
                        seq: row.get::<_, i64>(3)? as u64,
                        until: row.get::<_, i64>(4)? as u64,
                        done: row.get::<_, i64>(5)? != 0,
                    },
                ))
            })
            .map_err(|err| err.to_string())?;
        rows.collect::<Result<_, _>>()
            .map_err(|err| err.to_string())
    }

    /// Whether the database already has any backfill progress rows.
    pub fn has_backfill(&self) -> bool {
        self.db()
            .query_row("SELECT 1 FROM backfill LIMIT 1", [], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Reopens completed backfill rows after a cursor mismatch so entries
    /// between an older restored database and the new live tail are filled.
    pub fn reopen_backfill(&self) -> Result<(), String> {
        self.db()
            .execute("UPDATE backfill SET done = 0, until = 0", [])
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    /// A page of an agent's history from the backfill, and how far it has
    /// now read, in one transaction: a restart goes on from there. Records
    /// past `max_days` are left out, as they would be dropped at once.
    pub fn take_history(
        &self,
        host: &str,
        agent: &str,
        records: &[Value],
        progress: &Progress,
        now_ms: i64,
    ) -> Result<(), String> {
        let oldest = now_ms - i64::from(self.config.max_days) * DAY_MS;
        let mut db = self.db();
        // Checked while holding `self.writer` so a concurrent `forget` cannot
        // delete the agent between the check and writing its history back.
        if self.gone.contains(host, agent) {
            return Ok(());
        }
        let tx = db.transaction().map_err(|err| err.to_string())?;
        for record in records {
            let kind = record["kind"].as_str().unwrap_or_default();
            let at = (record["time"].as_str()).and_then(fleet::clock::parse_iso);
            if !self.config.kinds.iter().any(|k| k == kind) || at.is_some_and(|at| at < oldest) {
                continue;
            }
            // History is final; a live version of the same entry is no newer.
            self.put(&tx, record, now_ms)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO backfill (host, agent, epoch, seq, until, done)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                host,
                agent,
                progress.epoch,
                progress.seq as i64,
                progress.until as i64,
                progress.done as i64
            ],
        )
        .map_err(|err| err.to_string())?;
        tx.commit().map_err(|err| err.to_string())
    }

    /// Writes one record, over any earlier version of it.
    fn put(&self, tx: &Connection, record: &Value, now_ms: i64) -> Result<(), String> {
        let id = record["id"].as_str().unwrap_or_default();
        // Not INSERT OR REPLACE: a replace deletes the old row without its
        // trigger, and its words would stay in the index.
        tx.execute("DELETE FROM records WHERE id = ?1", params![id])
            .map_err(|err| err.to_string())?;
        let body = cut(
            record["body"].as_str().unwrap_or_default(),
            self.config.max_body,
        );
        if body.trim().is_empty() {
            return Ok(());
        }
        let at = record["time"].as_str().unwrap_or_default();
        let at_ms = fleet::clock::parse_iso(at).unwrap_or(now_ms);
        let at = if at.is_empty() {
            fleet::clock::iso_from_millis(now_ms)
        } else {
            at.to_string()
        };
        let labels: String = (record["workspace"]["labels"]
            .as_array()
            .into_iter()
            .flatten())
        .filter_map(Value::as_str)
        .fold("\n".into(), |all, label| format!("{all}{label}\n"));
        tx.execute(
            "INSERT INTO records (id, host, agent, title, workspace_id, workspace, labels, turn,
                                  kind, at, at_ms, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                record["host"].as_str(),
                record["agent"]["id"].as_str(),
                record["agent"]["title"].as_str(),
                record["workspace"]["id"].as_str(),
                record["workspace"]["title"].as_str(),
                labels,
                record["turn"].as_str(),
                record["kind"].as_str(),
                at,
                at_ms,
                body,
            ],
        )
        .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// Indexes the growing records whose ids have been quiet long enough;
    /// how many.
    pub fn settle(&self, now_ms: i64) -> Result<usize, String> {
        let mut settled = 0;
        // A batch at a time, each its own transaction, so a crowd of
        // replies going quiet together is never all held at once.
        loop {
            let mut db = self.db();
            let tx = db.transaction().map_err(|err| err.to_string())?;
            let quiet: Vec<(String, String)> = {
                let mut statement = tx
                    .prepare("SELECT id, record FROM pending WHERE seen_ms <= ?1 LIMIT ?2")
                    .map_err(|err| err.to_string())?;
                let rows = statement
                    .query_map(params![now_ms - QUIET_MS, SETTLE_BATCH], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(|err| err.to_string())?;
                rows.collect::<Result<_, _>>()
                    .map_err(|err| err.to_string())?
            };
            for (id, record) in &quiet {
                tx.execute("DELETE FROM pending WHERE id = ?1", params![id])
                    .map_err(|err| err.to_string())?;
                if let Ok(record) = serde_json::from_str::<Value>(record) {
                    if let (Some(host), Some(agent)) =
                        (record["host"].as_str(), record["agent"]["id"].as_str())
                        && self.gone.contains(host, agent)
                    {
                        continue;
                    }
                    self.put(&tx, &record, now_ms)?;
                }
            }
            tx.commit().map_err(|err| err.to_string())?;
            settled += quiet.len();
            if (quiet.len() as i64) < SETTLE_BATCH {
                return Ok(settled);
            }
        }
    }

    /// The bytes in use: pages that hold something, at the page size.
    pub fn used_bytes(&self) -> u64 {
        used(&self.db()).unwrap_or(0)
    }

    /// One round of keeping the index within bounds; how many rows it
    /// dropped, and whether another round is due soon (it is not done).
    ///
    /// Age: the rows past `max_days` go, a batch at a time, the writer free
    /// between batches.
    ///
    /// Size: a deleted row's words stay in the full-text index, marked
    /// deleted, until its segments are merged, and the marks take pages of
    /// their own; so the pages in use go down only some while after rows
    /// go. Dropping rows until the pages come under the cap would drop far
    /// too many, and could empty the index. Instead, over the cap, it works
    /// out how many rows should be left (the rows there are, in proportion,
    /// a tenth under the cap, and never fewer than half of them), drops the
    /// oldest down to that a batch a round, then merges the full-text index
    /// a little a round until merging frees nothing more, and only then
    /// measures again. Measured over the cap still, it goes round again.
    pub fn evict(&self, now_ms: i64) -> Result<(usize, bool), String> {
        let mut dropped = 0;
        let cutoff = now_ms - i64::from(self.config.max_days) * DAY_MS;
        let mut busy = false;
        for batch in 0..AGE_BATCHES {
            let n = drop_oldest(&mut self.db(), Some(cutoff), EVICT_AGE)?;
            dropped += n;
            if n < EVICT_AGE as usize {
                break;
            }
            busy = batch + 1 == AGE_BATCHES;
        }
        let mut evicting = self.evicting.lock().unwrap_or_else(|p| p.into_inner());
        let mut db = self.db();
        let rows = |db: &Connection| -> Result<i64, String> {
            db.query_row("SELECT count(*) FROM records", [], |row| row.get(0))
                .map_err(|err| err.to_string())
        };
        if *evicting == Evicting::Idle {
            let used = used(&db).map_err(|err| err.to_string())?;
            if used <= self.config.max_bytes {
                return Ok((dropped, busy));
            }
            let rows = rows(&db)?;
            let fits = rows as f64 * (self.config.max_bytes as f64 * 0.9) / used as f64;
            let target = (fits as i64).max(rows / 2).max(1);
            *evicting = Evicting::Dropping { target };
        }
        match *evicting {
            Evicting::Idle => {}
            Evicting::Dropping { target } => {
                let over = rows(&db)? - target;
                if over > 0 {
                    let n = over.min(EVICT_MAX);
                    dropped += drop_oldest(&mut db, None, n)?;
                }
                if over <= EVICT_MAX {
                    *evicting = Evicting::Settling { rounds: 0 };
                }
            }
            Evicting::Settling { rounds } => {
                let before: i64 = db
                    .query_row("SELECT total_changes()", [], |row| row.get(0))
                    .map_err(|err| err.to_string())?;
                // A negative amount merges whatever the segments' levels,
                // so the dropped rows' marks meet the words they mark and
                // both go: an optimize, a little a round.
                db.execute(
                    "INSERT INTO records_fts (records_fts, rank) VALUES ('merge', ?1)",
                    params![-MERGE_PAGES],
                )
                .map_err(|err| err.to_string())?;
                let after: i64 = db
                    .query_row("SELECT total_changes()", [], |row| row.get(0))
                    .map_err(|err| err.to_string())?;
                // Merging that did nothing has nothing more to free.
                *evicting = if after - before <= 1 || rounds >= SETTLE_ROUNDS {
                    Evicting::Idle
                } else {
                    Evicting::Settling { rounds: rounds + 1 }
                };
            }
        }
        Ok((dropped, busy || *evicting != Evicting::Idle))
    }

    /// Where the index's coverage begins, when rows were dropped to keep it
    /// within bounds: milliseconds since the epoch.
    pub fn covers_from(&self) -> Option<i64> {
        let value: Option<String> = self
            .read(&Cancel::default(), |db| {
                db.query_row(
                    "SELECT value FROM meta WHERE key = 'evicted_through'",
                    [],
                    |row| row.get(0),
                )
                .optional()
            })
            .ok()
            .flatten();
        value
            .and_then(|value| value.parse::<i64>().ok())
            .map(|ms| ms + 1)
    }

    /// One record, by id: for the contract check's oracle.
    pub fn record(&self, id: &str) -> Option<Stored> {
        self.read(&Cancel::default(), |db| {
            db.query_row(
                "SELECT id, host, agent, kind, at_ms, body FROM records WHERE id = ?1",
                params![id],
                stored,
            )
            .optional()
        })
        .ok()
        .flatten()
    }

    /// An agent's records: for the contract check's oracle, to find a hit
    /// that names no record.
    pub fn records_of(&self, host: &str, agent: &str) -> Vec<Stored> {
        self.read(&Cancel::default(), |db| {
            let mut statement = db.prepare(
                "SELECT id, host, agent, kind, at_ms, body FROM records
                 WHERE host = ?1 AND agent = ?2",
            )?;
            let rows = statement.query_map(params![host, agent], stored)?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    /// The agent whose id is `key`, or the only one whose id starts with it,
    /// by its last title.
    pub fn agent(&self, key: &str) -> Option<Recorded> {
        if key.len() < fleet::ID_START {
            return None;
        }
        self.read(&Cancel::default(), |db| {
            // Two, to tell one from several.
            let mut statement = db.prepare(
                "SELECT DISTINCT agent FROM records INDEXED BY records_agent
                 WHERE agent >= ?1 AND agent < ?2 LIMIT 2",
            )?;
            let ids: Vec<String> = (statement
                .query_map(params![key, format!("{key}{}", char::MAX)], |row| {
                    row.get(0)
                })?)
            .collect::<Result<_, _>>()?;
            let id = match ids.as_slice() {
                [id] => id,
                _ => return Ok(None),
            };
            // Asked by each host: the index on agents begins with it.
            db.query_row(
                "SELECT r.host, r.agent, r.title FROM records r
                 WHERE r.host IN (SELECT DISTINCT host FROM records)
                   AND r.agent = ?1 AND r.title IS NOT NULL
                 ORDER BY r.n DESC LIMIT 1",
                params![id],
                |row| {
                    Ok(Recorded {
                        host: row.get(0)?,
                        id: row.get(1)?,
                        title: row.get(2)?,
                    })
                },
            )
            .optional()
        })
        .ok()
        .flatten()
        .filter(|found| !self.gone.contains(&found.host, &found.id))
    }

    /// Some records, newest first: for the contract check to search for.
    pub fn sample(&self, n: usize) -> Vec<Stored> {
        self.read(&Cancel::default(), |db| {
            let mut statement = db.prepare(
                "SELECT id, host, agent, kind, at_ms, body FROM records
                 ORDER BY at_ms DESC, n DESC LIMIT ?1",
            )?;
            let rows = statement.query_map(params![n as i64], stored)?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    /// Answers a request: in search mode newest first, a page at a time; in
    /// question mode best first, one page. Its cursor, if any, is the
    /// index's own, as [`Self::search`] gave it, without the issuer Reef
    /// puts in front.
    pub fn search(&self, request: &Request, mode: Mode) -> Result<Value, String> {
        self.search_cancellable(request, mode, &Cancel::default())
    }

    /// [`Self::search`], stopped when `cancel` is.
    pub fn search_cancellable(
        &self,
        request: &Request,
        mode: Mode,
        cancel: &Cancel,
    ) -> Result<Value, String> {
        let note = self.covers_from().map(|from| {
            let day = fleet::clock::iso_from_millis(from);
            format!(
                "The built-in index covers only from {} on",
                day.get(..10).unwrap_or(&day)
            )
        });
        let expression = match mode {
            Mode::Search => query::strict(&request.q),
            Mode::Question => query::question(&request.q),
        };
        let Some(expression) = expression else {
            return Ok(json!({ "hits": [], "next_cursor": null, "note": note }));
        };
        let mut sql = String::from(
            "SELECT r.n, r.id, r.host, r.agent, r.title, r.workspace, r.turn, r.kind, r.at,
                    r.at_ms, r.body
             FROM records_fts JOIN records r ON r.n = records_fts.rowid
             WHERE records_fts MATCH ?",
        );
        let mut values: Vec<rusqlite::types::Value> = vec![expression.into()];
        let filters = &request.filters;
        for (column, value) in [
            ("r.host = ?", &filters.host),
            ("r.kind = ?", &filters.kind),
            ("instr(r.labels, ?) > 0", &filters.label),
        ] {
            if let Some(value) = value {
                sql.push_str(&format!(" AND {column}"));
                values.push(if column.starts_with("instr") {
                    format!("\n{value}\n").into()
                } else {
                    value.clone().into()
                });
            }
        }
        if let Some(workspace) = &filters.workspace {
            sql.push_str(" AND (r.workspace_id = ? OR r.workspace = ? COLLATE NOCASE)");
            values.push(workspace.clone().into());
            values.push(workspace.clone().into());
        }
        if let Some(since) = filters.since {
            sql.push_str(" AND r.at_ms >= ?");
            values.push(since.into());
        }
        if let Some(until) = filters.until {
            sql.push_str(" AND r.at_ms <= ?");
            values.push(until.into());
        }
        match mode {
            Mode::Search => {
                if let Some(raw) = request.cursor.as_deref() {
                    let Some((at, n)) = parse_cursor(raw) else {
                        return Err("invalid cursor".into());
                    };
                    sql.push_str(" AND (r.at_ms < ? OR (r.at_ms = ? AND r.n < ?))");
                    values.extend([at.into(), at.into(), n.into()]);
                }
                sql.push_str(" ORDER BY r.at_ms DESC, r.n DESC LIMIT ?");
            }
            Mode::Question => sql.push_str(" ORDER BY bm25(records_fts) LIMIT ?"),
        }
        values.push((request.limit as i64 + 1).into());

        // The rows read, the connection given back, then the snippets made.
        let mut rows: Vec<Row> = self.read(cancel, |db| {
            let mut statement = db.prepare(&sql)?;
            if cancel.cancelled() {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                    None,
                ));
            }
            let rows = statement.query_map(params_from_iter(values), |row| {
                Ok(Row {
                    n: row.get(0)?,
                    id: row.get(1)?,
                    host: row.get(2)?,
                    agent: row.get(3)?,
                    title: row.get(4)?,
                    workspace: row.get(5)?,
                    turn: row.get(6)?,
                    kind: row.get(7)?,
                    at: row.get(8)?,
                    at_ms: row.get(9)?,
                    body: row.get(10)?,
                })
            })?;
            rows.collect()
        })?;
        let more = rows.len() > request.limit;
        rows.truncate(request.limit);
        let next_cursor = match (mode, more, rows.last()) {
            (Mode::Search, true, Some(last)) => json!(format!("{}:{}", last.at_ms, last.n)),
            _ => Value::Null,
        };
        let snippet_words = query::snippet_words(&request.q);
        let mut hits = Vec::with_capacity(rows.len());
        for row in &rows {
            if cancel.cancelled() {
                return Err("cancelled".into());
            }
            let mut hit = json!({
                "record_id": row.id, "host": row.host, "agent_id": row.agent,
                "kind": row.kind, "at": row.at,
                "snippet": query::snippet_for(&row.body, &snippet_words),
            });
            for (field, value) in [
                ("turn_id", &row.turn),
                ("title", &row.title),
                ("workspace", &row.workspace),
            ] {
                if let Some(value) = value {
                    hit[field] = json!(value);
                }
            }
            hits.push(hit);
        }
        Ok(json!({ "hits": hits, "next_cursor": next_cursor, "note": note }))
    }
}

struct Row {
    n: i64,
    id: String,
    host: String,
    agent: String,
    title: Option<String>,
    workspace: Option<String>,
    turn: Option<String>,
    kind: String,
    at: String,
    at_ms: i64,
    body: String,
}

fn stored(row: &rusqlite::Row) -> rusqlite::Result<Stored> {
    Ok(Stored {
        id: row.get(0)?,
        host: row.get(1)?,
        agent: row.get(2)?,
        kind: row.get(3)?,
        at_ms: row.get(4)?,
        body: row.get(5)?,
    })
}

/// A search cursor: the last hit's time and row, `<at_ms>:<n>`.
pub fn parse_cursor(cursor: &str) -> Option<(i64, i64)> {
    let (at, n) = cursor.split_once(':')?;
    Some((at.parse().ok()?, n.parse().ok()?))
}

/// Runs `f` on `db`, interrupted if `cancel` is while it runs.
fn run_cancellable<T>(
    db: &Connection,
    cancel: &Cancel,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T, String> {
    {
        let mut running = cancel.running.lock().unwrap_or_else(|p| p.into_inner());
        if cancel.cancelled() {
            return Err("cancelled".into());
        }
        *running = Some(db.get_interrupt_handle());
    }
    struct Clear<'a>(&'a Cancel);
    impl Drop for Clear<'_> {
        fn drop(&mut self) {
            *self.0.running.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
    let _clear = Clear(cancel);
    f(db).map_err(|err| err.to_string())
}

/// What the index keeps of a growing record while it waits: who, where,
/// when, and its words cut to `max_body`; not the record's other fields.
fn slim(record: &Value, max_body: usize) -> Value {
    json!({
        "id": record["id"], "host": record["host"],
        "agent": { "id": record["agent"]["id"], "title": record["agent"]["title"] },
        "workspace": { "id": record["workspace"]["id"], "title": record["workspace"]["title"],
                       "labels": record["workspace"]["labels"] },
        "turn": record["turn"], "kind": record["kind"], "time": record["time"],
        "body": cut(record["body"].as_str().unwrap_or_default(), max_body),
    })
}

/// Makes the index's folder and file the owner's alone, on Unix, before
/// SQLite opens it: SQLite makes its other files with the same mode.
fn private_file(path: &Path) -> Result<(), String> {
    let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(());
    };
    std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let private = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .map_err(|err| format!("{}: {err}", path.display()))
        };
        private(dir, 0o700)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        private(path, 0o600)?;
        for suffix in ["-wal", "-shm"] {
            let mut other = path.as_os_str().to_owned();
            other.push(suffix);
            let other = PathBuf::from(other);
            if other.exists() {
                private(&other, 0o600)?;
            }
        }
    }
    Ok(())
}

fn used(db: &Connection) -> rusqlite::Result<u64> {
    let pages: i64 = db.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let free: i64 = db.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let size: i64 = db.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    Ok(((pages - free).max(0) * size) as u64)
}

/// Drops up to `n` of the oldest rows, only those before `before` if given,
/// and notes how far the index's coverage was cut. How many it dropped.
fn drop_oldest(db: &mut Connection, before: Option<i64>, n: i64) -> Result<usize, String> {
    let tx = db.transaction().map_err(|err| err.to_string())?;
    let newest: Option<i64> = tx
        .query_row(
            "SELECT max(at_ms) FROM (SELECT at_ms FROM records WHERE at_ms < ?1
             ORDER BY at_ms, n LIMIT ?2)",
            params![before.unwrap_or(i64::MAX), n],
            |row| row.get(0),
        )
        .map_err(|err| err.to_string())?;
    let Some(newest) = newest else {
        return Ok(0);
    };
    let dropped = tx
        .execute(
            "DELETE FROM records WHERE n IN (SELECT n FROM records WHERE at_ms < ?1
             ORDER BY at_ms, n LIMIT ?2)",
            params![before.unwrap_or(i64::MAX), n],
        )
        .map_err(|err| err.to_string())?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('evicted_through', ?1)
         ON CONFLICT (key) DO UPDATE SET value = max(CAST(value AS INTEGER), ?1)",
        params![newest],
    )
    .map_err(|err| err.to_string())?;
    tx.commit().map_err(|err| err.to_string())?;
    Ok(dropped)
}

/// `text` cut to at most `max` bytes, at a character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The recorder's sink for the index: takes each batch, and says so once
/// it is committed; a batch it could not write is sent again a little later.
pub async fn sink(
    index: Arc<Index>,
    mut rx: mpsc::Receiver<Batch>,
    report: impl Fn(u64, Outcome) + Send + 'static,
) {
    while let Some(batch) = rx.recv().await {
        let index = index.clone();
        let id = batch.id;
        let taken = tokio::task::spawn_blocking(move || {
            index.take(&batch.records, fleet::clock::now_millis())
        })
        .await
        .unwrap_or_else(|err| Err(err.to_string()));
        report(
            id,
            match taken {
                Ok(()) => Outcome::Done,
                Err(err) => Outcome::Retry(Duration::from_secs(5), format!("the index: {err}")),
            },
        );
    }
}

/// The index as the recorder's config holds it: compared by which index,
/// so a sink fed the same one is not started again.
#[derive(Clone)]
pub struct IndexSink(pub Arc<Index>);

impl std::fmt::Debug for IndexSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IndexSink")
    }
}

impl PartialEq for IndexSink {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// An agent as its records last had it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub host: String,
    pub id: String,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_780_000_000_000;

    fn index(config: IndexConfig) -> Index {
        Index::open(None, config, Arc::new(Gone::default())).unwrap()
    }

    fn record(id: &str, agent: &str, kind: &str, at_ms: i64, body: &str, partial: bool) -> Value {
        json!({
            "v": "fleet-event/1", "id": format!("box/{agent}/e1/{id}"), "host": "box",
            "agent": { "id": agent, "title": "Fix the build" },
            "workspace": { "id": "wks_1", "title": "shop-checkout", "labels": ["billing"] },
            "turn": "t1", "kind": kind, "partial": partial,
            "time": fleet::clock::iso_from_millis(at_ms), "body": body,
        })
    }

    #[test]
    fn an_agent_is_named_from_its_records_by_the_start_of_its_id() {
        let index = index(IndexConfig::default());
        for (id, agent, title) in [
            ("1", "1744e4f4-2f61", "bench"),
            ("2", "1744e4f4-2f61", "bench two"),
            ("3", "2360e770-0000", "one"),
            ("4", "2360e770-ffff", "other"),
        ] {
            let mut record = record(id, agent, "reply", T0, "done", false);
            record["agent"]["title"] = json!(title);
            index.take(&[record], T0).unwrap();
        }
        let title = |key: &str| index.agent(key).map(|found| found.title);
        assert_eq!(title("1744e4f4").as_deref(), Some("bench two"), "its last");
        assert_eq!(title("2360e770"), None, "which of the two is not said");
        assert_eq!(title("2360e770-ffff").as_deref(), Some("other"));
        assert_eq!(title("1744"), None);
        index.gone.remember("box", "1744e4f4-2f61");
        assert_eq!(title("1744e4f4"), None, "a deleted agent is forgotten");
    }

    fn ask(q: &str) -> Request {
        Request::parse(&json!({ "q": q })).unwrap()
    }

    fn ids(answer: &Value) -> Vec<String> {
        (answer["hits"].as_array().unwrap().iter())
            .map(|hit| hit["record_id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn search_mode_wants_every_word_and_takes_the_last_as_a_prefix() {
        let index = index(IndexConfig::default());
        index
            .take(
                &[
                    record(
                        "1",
                        "a1",
                        "tool_call",
                        T0,
                        "Bash\ncargo test run_tests",
                        false,
                    ),
                    record(
                        "2",
                        "a1",
                        "reply",
                        T0 + 1,
                        "The permission was denied twice.",
                        false,
                    ),
                    record(
                        "3",
                        "a2",
                        "prompt",
                        T0 + 2,
                        "Check the permissions file",
                        false,
                    ),
                ],
                T0,
            )
            .unwrap();
        // Newest first; `permission` and `permissions` are one word to porter.
        assert_eq!(
            ids(&index.search(&ask("permission"), Mode::Search).unwrap()).len(),
            2
        );
        assert_eq!(
            ids(&index.search(&ask("permission den"), Mode::Search).unwrap()),
            ["box/a1/e1/2"]
        );
        // Underscored names stay whole.
        assert_eq!(
            ids(&index.search(&ask("run_tests"), Mode::Search).unwrap()),
            ["box/a1/e1/1"]
        );
        assert!(ids(&index.search(&ask("run "), Mode::Search).unwrap()).is_empty());
        // A word half typed past its stem still finds it.
        for typed in ["den", "deni", "denie", "denied"] {
            let q = format!("permission {typed}");
            assert_eq!(
                ids(&index.search(&ask(&q), Mode::Search).unwrap()),
                ["box/a1/e1/2"],
                "{q}"
            );
        }
        let hit = &index.search(&ask("cargo"), Mode::Search).unwrap()["hits"][0];
        assert_eq!(hit["host"], "box");
        assert_eq!(hit["agent_id"], "a1");
        assert_eq!(hit["turn_id"], "t1");
        assert_eq!(hit["kind"], "tool_call");
        assert_eq!(hit["title"], "Fix the build");
        assert_eq!(hit["workspace"], "shop-checkout");
        assert_eq!(hit["snippet"], "Bash\ncargo test run_tests");
        // Thoughts and turn summaries are not indexed by default.
        index
            .take(
                &[record("4", "a1", "thought", T0, "secret plan", false)],
                T0,
            )
            .unwrap();
        assert!(ids(&index.search(&ask("plan"), Mode::Search).unwrap()).is_empty());
    }

    #[test]
    fn question_mode_finds_any_word_and_filters_are_obeyed() {
        let index = index(IndexConfig::default());
        index
            .take(
                &[
                    record(
                        "1",
                        "a1",
                        "reply",
                        T0,
                        "drafted the release checklist",
                        false,
                    ),
                    record(
                        "2",
                        "a2",
                        "prompt",
                        T0 + 5_000,
                        "is the checklist done",
                        false,
                    ),
                ],
                T0,
            )
            .unwrap();
        let question = ask("What's the latest on the release checklist?");
        assert!(ids(&index.search(&question, Mode::Search).unwrap()).is_empty());
        let found = ids(&index.search(&question, Mode::Question).unwrap());
        assert_eq!(found[0], "box/a1/e1/1", "the one with both words first");
        assert_eq!(found.len(), 2);

        let filtered = |filters: Value| {
            let request = Request::parse(&json!({ "q": "checklist", "filters": filters })).unwrap();
            ids(&index.search(&request, Mode::Search).unwrap())
        };
        assert_eq!(filtered(json!({ "kind": "prompt" })), ["box/a2/e1/2"]);
        assert_eq!(filtered(json!({ "host": "elsewhere" })).len(), 0);
        assert_eq!(filtered(json!({ "label": "billing" })).len(), 2);
        assert_eq!(filtered(json!({ "label": "bill" })).len(), 0);
        assert_eq!(filtered(json!({ "workspace": "Shop-Checkout" })).len(), 2);
        assert_eq!(filtered(json!({ "workspace": "wks_1" })).len(), 2);
        let after = fleet::clock::iso_from_millis(T0 + 1_000);
        assert_eq!(filtered(json!({ "since": after })), ["box/a2/e1/2"]);
        assert_eq!(filtered(json!({ "until": after })), ["box/a1/e1/1"]);
    }

    #[test]
    fn pages_follow_the_cursor_without_repeats() {
        let index = index(IndexConfig::default());
        let records: Vec<Value> = (0..7)
            // Two at each time, so the cursor needs the row to break ties.
            .map(|i| {
                record(
                    &i.to_string(),
                    "a1",
                    "reply",
                    T0 + i / 2,
                    "same words",
                    false,
                )
            })
            .collect();
        index.take(&records, T0).unwrap();
        let mut seen = Vec::new();
        let mut cursor = Value::Null;
        for _ in 0..10 {
            let request =
                Request::parse(&json!({ "q": "words", "limit": 3, "cursor": cursor })).unwrap();
            let page = index.search(&request, Mode::Search).unwrap();
            seen.extend(ids(&page));
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!((seen.len(), unique.len()), (7, 7));
    }

    #[test]
    fn a_growing_record_waits_until_it_is_quiet_or_final() {
        let index = index(IndexConfig::default());
        index
            .take(&[record("1", "a1", "reply", T0, "streaming so", true)], T0)
            .unwrap();
        index
            .take(
                &[record("1", "a1", "reply", T0, "streaming so far", true)],
                T0 + 10_000,
            )
            .unwrap();
        assert!(ids(&index.search(&ask("streaming"), Mode::Search).unwrap()).is_empty());
        // Not quiet long enough since its last version.
        assert_eq!(index.settle(T0 + 35_000).unwrap(), 0);
        assert_eq!(index.settle(T0 + 40_000).unwrap(), 1);
        let hits = index.search(&ask("streaming"), Mode::Search).unwrap();
        assert_eq!(hits["hits"][0]["snippet"], "streaming so far");

        // A final version is indexed at once, over what was pending.
        index
            .take(&[record("2", "a1", "reply", T0, "half a", true)], T0)
            .unwrap();
        index
            .take(
                &[record("2", "a1", "reply", T0, "half a reply, whole", false)],
                T0 + 1,
            )
            .unwrap();
        assert_eq!(
            ids(&index.search(&ask("whole"), Mode::Search).unwrap()),
            ["box/a1/e1/2"]
        );
        assert_eq!(
            index.settle(T0 + 100_000).unwrap(),
            0,
            "nothing left waiting"
        );
        // A later final version replaces the row and its words.
        index
            .take(
                &[record("2", "a1", "reply", T0, "rewritten", false)],
                T0 + 2,
            )
            .unwrap();
        assert!(ids(&index.search(&ask("whole"), Mode::Search).unwrap()).is_empty());
    }

    #[test]
    fn forget_drops_an_agent_and_its_late_records() {
        let gone = Arc::new(Gone::default());
        let index = Index::open(None, IndexConfig::default(), gone.clone()).unwrap();
        index
            .take(
                &[
                    record("1", "a1", "reply", T0, "deploy notes", false),
                    record("2", "a1", "reply", T0, "deploy pending", true),
                    record("3", "a2", "reply", T0, "deploy too", false),
                ],
                T0,
            )
            .unwrap();
        let forget = json!({ "v": "fleet-event/1", "id": "box/a1/forget", "kind": "forget",
            "host": "box", "agent": { "id": "a1" }, "body": "" });
        index.take(&[forget], T0).unwrap();
        assert!(gone.contains("box", "a1"));
        assert_eq!(
            index.settle(T0 + QUIET_MS).unwrap(),
            0,
            "its pending went too"
        );
        index
            .take(&[record("4", "a1", "reply", T0, "deploy again", false)], T0)
            .unwrap();
        assert_eq!(
            ids(&index.search(&ask("deploy"), Mode::Search).unwrap()),
            ["box/a2/e1/3"]
        );
    }

    #[test]
    fn a_long_body_is_cut() {
        let index = index(IndexConfig {
            max_body: 1024,
            ..IndexConfig::default()
        });
        let body = format!("{} needle", "é".repeat(1000));
        index
            .take(&[record("1", "a1", "reply", T0, &body, false)], T0)
            .unwrap();
        assert!(ids(&index.search(&ask("needle"), Mode::Search).unwrap()).is_empty());
        assert!(index.record("box/a1/e1/1").unwrap().body.len() <= 1024);
    }

    #[test]
    fn old_rows_go_and_the_note_says_what_is_covered() {
        let index = index(IndexConfig {
            max_days: 10,
            ..IndexConfig::default()
        });
        let now = T0 + 30 * DAY_MS;
        index
            .take(
                &[
                    record("1", "a1", "reply", T0, "ancient words", false),
                    record("2", "a1", "reply", now - 2 * DAY_MS, "recent words", false),
                ],
                now,
            )
            .unwrap();
        assert!(index.search(&ask("words"), Mode::Search).unwrap()["note"].is_null());
        assert_eq!(index.evict(now).unwrap().0, 1);
        let answer = index.search(&ask("words"), Mode::Search).unwrap();
        assert_eq!(ids(&answer), ["box/a1/e1/2"]);
        let note = answer["note"].as_str().unwrap();
        let day = fleet::clock::iso_from_millis(T0 + 1);
        assert!(note.contains(&day[..10]), "{note}");
    }

    #[test]
    fn the_index_stays_within_its_size_by_pages_in_use() {
        let dir = std::env::temp_dir().join(format!(
            "reef-index-size-{}",
            crate::config::new_token().unwrap()
        ));
        let path = dir.join("index.sqlite3");
        let cap = 512 * 1024;
        let index = Index::open(
            Some(&path),
            IndexConfig {
                max_bytes: cap,
                ..IndexConfig::default()
            },
            Arc::new(Gone::default()),
        )
        .unwrap();
        let words = |i: usize| -> String {
            (0..60)
                .map(|w| format!("word{}x{} ", i % 97, w + i))
                .collect()
        };
        for batch in 0..20 {
            let records: Vec<Value> = (0..100)
                .map(|i| {
                    let n = batch * 100 + i;
                    record(
                        &n.to_string(),
                        "a1",
                        "reply",
                        T0 + n as i64,
                        &words(n),
                        false,
                    )
                })
                .collect();
            index.take(&records, T0).unwrap();
        }
        assert!(index.used_bytes() > cap, "the test fills it past its cap");
        let mut rounds = 0;
        let mut rows = index.sample(10_000).len();
        loop {
            rounds += 1;
            assert!(rounds < 200, "it converges");
            let (_, busy) = index.evict(T0).unwrap();
            let now = index.sample(10_000).len();
            // Never more than half in one go, never all.
            assert!(now >= rows / 2 && now > 0, "{rows} to {now}");
            rows = now;
            if !busy && index.used_bytes() <= cap {
                break;
            }
            // More arrive while it works, and it keeps up.
            if rounds % 5 == 0 {
                let n = 5000 + rounds;
                let more = record(
                    &n.to_string(),
                    "a1",
                    "reply",
                    T0 + n as i64,
                    &words(n),
                    false,
                );
                index.take(&[more], T0).unwrap();
            }
        }
        // The newest are kept, and the file, which does not shrink, is not
        // what counts.
        assert!(index.record("box/a1/e1/1999").is_some());
        assert!(index.record("box/a1/e1/0").is_none());
        assert!(std::fs::metadata(&path).unwrap().len() > cap);
        let kept = index.sample(10_000).len();
        assert!(kept > 50, "only about as much as needed went: {kept} left");
        // Within bounds, another round drops nothing.
        assert_eq!(index.evict(T0).unwrap(), (0, false));
        assert!(index.covers_from().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600, "the index is the owner's alone");
            assert_eq!(mode(&dir), 0o700);
        }
        drop(index);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_little_over_the_cap_drops_a_little() {
        let index = index(IndexConfig::default());
        let records: Vec<Value> = (0..75)
            .map(|n| {
                record(
                    &n.to_string(),
                    "a1",
                    "reply",
                    T0 + n,
                    "a few words each",
                    false,
                )
            })
            .collect();
        index.take(&records, T0).unwrap();
        // The cap, one page under what is used now.
        let cap = index.used_bytes() - 4096;
        let index = Index {
            config: IndexConfig {
                max_bytes: cap,
                ..IndexConfig::default()
            },
            ..index
        };
        for _ in 0..50 {
            if !index.evict(T0).unwrap().1 {
                break;
            }
        }
        let left = index.sample(1000).len();
        assert!((37..75).contains(&left), "{left} left of 75");
    }

    #[test]
    fn a_growing_record_waits_with_only_what_is_kept_of_it() {
        let index = index(IndexConfig {
            max_body: 1024,
            ..IndexConfig::default()
        });
        let mut big = record("1", "a1", "reply", T0, &"x".repeat(100_000), true);
        big["text"] = json!("y".repeat(100_000));
        big["tool"] = json!({ "input": "z".repeat(100_000) });
        index.take(&[big], T0).unwrap();
        let waiting: String = index
            .db()
            .query_row("SELECT record FROM pending", [], |row| row.get(0))
            .unwrap();
        assert!(waiting.len() < 2048, "{} bytes waiting", waiting.len());
    }

    #[test]
    fn a_search_cancelled_stops() {
        let index = index(IndexConfig::default());
        index
            .take(&[record("1", "a1", "reply", T0, "some words", false)], T0)
            .unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(
            index
                .search_cancellable(&ask("words"), Mode::Search, &cancel)
                .is_err()
        );
        let fresh = Cancel::default();
        assert!(
            index
                .search_cancellable(&ask("words"), Mode::Search, &fresh)
                .is_ok()
        );
    }

    #[test]
    fn a_forget_in_the_same_batch_drops_following_records() {
        let gone = Arc::new(Gone::default());
        let index = Index::open(None, IndexConfig::default(), gone.clone()).unwrap();
        let forget = json!({ "v": "fleet-event/1", "id": "box/a1/forget", "kind": "forget",
            "host": "box", "agent": { "id": "a1" }, "body": "" });
        index
            .take(
                &[
                    forget,
                    record("1", "a1", "reply", T0, "should not stick", false),
                ],
                T0,
            )
            .unwrap();
        assert!(gone.contains("box", "a1"));
        assert!(index.records_of("box", "a1").is_empty());
    }

    #[test]
    fn take_history_and_forget_race_never_resurrects_records() {
        for _ in 0..20 {
            let gone = Arc::new(Gone::default());
            let index = Arc::new(Index::open(None, IndexConfig::default(), gone).unwrap());
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let progress = Progress {
                epoch: "e1".into(),
                seq: 1,
                until: 5,
                done: false,
            };
            let t1 = std::thread::spawn({
                let (index, barrier, progress) = (index.clone(), barrier.clone(), progress.clone());
                move || {
                    barrier.wait();
                    index
                        .take_history(
                            "box",
                            "a1",
                            &[record("1", "a1", "reply", T0, "stale history", false)],
                            &progress,
                            T0,
                        )
                        .unwrap();
                }
            });
            let t2 = std::thread::spawn({
                let (index, barrier) = (index.clone(), barrier.clone());
                move || {
                    barrier.wait();
                    let forget = json!({ "v": "fleet-event/1", "id": "box/a1/forget",
                        "kind": "forget", "host": "box", "agent": { "id": "a1" }, "body": "" });
                    index.take(&[forget], T0).unwrap();
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert!(index.records_of("box", "a1").is_empty());
            assert!(index.backfill_progress().unwrap().is_empty());
        }
    }

    #[test]
    fn settle_skips_records_of_a_forgotten_agent() {
        let gone = Arc::new(Gone::default());
        let index = Index::open(None, IndexConfig::default(), gone.clone()).unwrap();
        index
            .take(&[record("1", "a1", "reply", T0, "pending text", true)], T0)
            .unwrap();
        gone.remember("box", "a1");
        index.settle(T0 + QUIET_MS).unwrap();
        assert!(index.records_of("box", "a1").is_empty());
    }

    #[test]
    fn an_invalid_cursor_is_rejected() {
        let index = index(IndexConfig::default());
        index
            .take(&[record("1", "a1", "reply", T0, "some words", false)], T0)
            .unwrap();
        let req = Request::parse(&json!({ "q": "words", "cursor": "garbage" })).unwrap();
        assert!(index.search(&req, Mode::Search).is_err());
    }

    #[test]
    fn a_pre_step_cancellation_never_runs_the_query() {
        let db = Connection::open_in_memory().unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        let mut ran = false;
        let result = run_cancellable(&db, &cancel, |_| {
            ran = true;
            Ok(())
        });
        assert_eq!(result.unwrap_err(), "cancelled");
        assert!(!ran);
    }
}
