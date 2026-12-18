//! Durable state under Burrow's home directory (never `~/.paseo`).
//!
//! ```text
//! <home>/server-id                 daemon identity
//! <home>/projects.json             project records
//! <home>/workspaces.json           workspace records, with their label assignments
//! <home>/workspace-labels.json     the label catalog, `[{name, color}]` as in Paseo
//! <home>/agents/<agentId>.json     one agent record each (active and archived)
//! <home>/timelines/<agentId>.jsonl a header line with the epoch, then one row per line
//! <home>/queues/<agentId>.json     the messages waiting in an agent's inbox, in order
//! ```
//!
//! An agent's queue file exists while something waits for it (Paseo
//! 0.19.1's `PersistedQueuedMessage`, `agent-messages/store.ts:10-28`, in a
//! file per agent rather than SQLite): written whenever its inbox changes,
//! removed when it empties, read at start. A message is saved before its
//! sender is answered ([`Persist::queue_saved`]).
//!
//! The store sends operations while it holds its lock, so they reach the
//! writer thread in the order the changes happened; the thread does the I/O
//! off the lock. JSON records are written to a temporary file and renamed;
//! a record that fails to save is kept and tried again on every flush, and
//! a flush reports what is still not on disk. Closing the [`Writer`] stops
//! the thread, so a daemon that has closed saves nothing more: a task it
//! left running cannot overwrite what the next daemon on the home saves.
//! Timelines are append-only: rows are immutable once they have a seq, so a
//! restart keeps every epoch and seq and clients' cursors stay valid. What
//! follows a timeline's last whole row (a line torn by a crash mid-write) is
//! cut off when it is loaded, and kept beside it; a timeline that cannot be
//! read at all is kept aside, never written over.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use burrow_protocol::directory::AgentSnapshot;
use burrow_protocol::labels::LabelDefinition;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, warn};

use crate::store::{ProjectRecord, WorkspaceRecord};
use crate::timeline::Row;

const TIMELINE_FORMAT: u32 = 1;
/// Paseo's name for the label catalog (it keeps it under `projects/`).
const LABELS_FILE: &str = "workspace-labels.json";
/// Open timeline files kept for appending.
const OPEN_TIMELINES: usize = 64;
/// How long a save waits out a file Windows will not let it replace.
const SAVE_PATIENCE: Duration = Duration::from_secs(2);

/// One agent's record: its snapshot, which carries the provider's resume
/// handle in `persistence`, plus what Burrow needs to restart it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRecord {
    #[serde(flatten)]
    pub snapshot: AgentSnapshot,
    /// The status before the daemon stopped; the snapshot shows `closed`
    /// until the agent is loaded again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<burrow_protocol::directory::AgentStatus>,
    /// Provider settings the agent was created with (system prompt and the like).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_config: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TimelineHeader {
    format: u32,
    epoch: String,
}

const QUEUE_FORMAT: u32 = 1;

/// One message waiting in an agent's inbox, as saved: Paseo 0.19.1's
/// `PersistedQueuedMessage` (`agent-messages/store.ts:10-28`), with
/// Burrow's sender in place of Paseo's `source`. The order of a queue file's
/// messages is the inbox's order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    pub id: String,
    /// Admission order within the agent's inbox.
    pub seq: u64,
    pub enqueued_at: String,
    /// As sent; the provider's text is made from it again at load.
    pub text: String,
    /// The message's images, as kept in `<home>/attachments`:
    /// `[{path, mimeType}]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Value>,
    pub sender: SavedSender,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<String>,
    /// The provider the agent moves to before this message runs (Paseo's
    /// `providerSwitch`, `QueuedProviderSwitchSchema`); null for one that
    /// does not switch.
    #[serde(default)]
    pub provider_switch: Option<Value>,
    pub unarchive: bool,
    /// A person's command, which travels alone.
    #[serde(default)]
    pub alone: bool,
    #[serde(default)]
    pub urgency: Option<SavedUrgency>,
    #[serde(default)]
    pub held: bool,
    /// Released by a person's Send now.
    #[serde(default)]
    pub promoted: bool,
    pub state: SavedState,
    /// What its send carried (Burrow's fingerprint, in hex), so a retry
    /// of the send after a restart is still the same send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The agent's last timeline row when a Stop handed it back after an
    /// attempt that wrote its row: a row of it up to there is that
    /// attempt's, and says nothing of the next (Codex's M6b review 3,
    /// Gemini's 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempted_upto: Option<u64>,
}

/// Who sent a saved message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SavedSender {
    Person,
    #[serde(rename_all = "camelCase")]
    Agent {
        agent_id: String,
        /// The host it is on, when not this one (`sourceAgentServerId`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    Outside {
        name: String,
    },
    #[serde(rename_all = "camelCase")]
    Notice {
        agent_id: String,
        event: String,
        /// The host the agent it is about is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
        /// The title the agent it is about went by.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedUrgency {
    Steer,
    Interrupt,
}

/// Paseo's `QueuedMessageState` (`store.ts:7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedState {
    /// Waiting.
    Queued,
    /// In a batch the provider may have received: after a crash, its
    /// timeline row says whether it did.
    Dispatching,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueFile {
    format: u32,
    agent_id: String,
    messages: Vec<QueuedMessage>,
}

enum Op {
    Projects(Vec<ProjectRecord>),
    Workspaces(Vec<WorkspaceRecord>),
    Labels(Vec<LabelDefinition>),
    Agent(Box<AgentRecord>),
    Rows {
        agent_id: String,
        rows: Vec<Row>,
    },
    NewTimeline {
        agent_id: String,
        epoch: String,
    },
    DeleteAgent(String),
    /// An agent's queue as it stands now; none waiting removes the file.
    Queue {
        agent_id: String,
        messages: Vec<QueuedMessage>,
    },
    /// Answers whether the agent's queue, as last sent, is on disk.
    QueueSaved(String, mpsc::Sender<Result<(), String>>),
    /// Finishes everything sent before it, tries failed saves again, and
    /// answers with what is still not saved.
    Flush(mpsc::Sender<Result<(), String>>),
    /// A flush that waits out locked files, after which the writer stops.
    Stop(mpsc::Sender<Result<(), String>>),
}

fn stopped() -> io::Error {
    io::Error::other("the persistence writer has stopped")
}

/// Sends `op` built around a reply channel and waits for the answer.
fn ask(
    tx: &mpsc::Sender<Op>,
    op: impl FnOnce(mpsc::Sender<Result<(), String>>) -> Op,
) -> io::Result<()> {
    let (reply, answer) = mpsc::channel();
    tx.send(op(reply)).map_err(|_| stopped())?;
    answer
        .recv()
        .map_err(|_| stopped())?
        .map_err(io::Error::other)
}

/// The handle the store holds. Cloning shares the writer.
#[derive(Clone)]
pub struct Persist {
    home: PathBuf,
    tx: mpsc::Sender<Op>,
}

impl std::fmt::Debug for Persist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Persist").field("home", &self.home).finish()
    }
}

/// Owns the writer thread; closing or dropping it saves what was sent and
/// stops the thread. Changes sent after that are not saved.
pub struct Writer {
    handle: Option<JoinHandle<()>>,
    tx: mpsc::Sender<Op>,
}

impl Writer {
    /// Saves everything sent so far, then stops the writer. The error says
    /// what could not be saved.
    pub fn close(mut self) -> io::Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> io::Result<()> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        let outcome = ask(&self.tx, Op::Stop);
        let _ = handle.join();
        outcome
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Err(err) = self.stop() {
            error!(%err, "state was not saved");
        }
    }
}

/// What was on disk at startup.
#[derive(Debug, Default)]
pub struct Loaded {
    pub projects: Vec<ProjectRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
    pub labels: Vec<LabelDefinition>,
    pub agents: Vec<AgentRecord>,
    /// Each agent's saved queue, by agent id.
    pub queues: Vec<(String, Vec<QueuedMessage>)>,
}

impl Persist {
    pub fn open(home: &Path) -> io::Result<(Persist, Writer, Loaded)> {
        for folder in ["agents", "timelines", "queues"] {
            burrow_provider::owner_only::folder(&home.join(folder))?;
        }
        let loaded = load(home)?;
        let (tx, rx) = mpsc::channel();
        let persist = Persist {
            home: home.to_path_buf(),
            tx,
        };
        let root = home.to_path_buf();
        let handle = std::thread::Builder::new()
            .name("burrow-persist".into())
            .spawn(move || run(root, rx))?;
        Ok((
            persist.clone(),
            Writer {
                handle: Some(handle),
                tx: persist.tx,
            },
            loaded,
        ))
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn send(&self, op: Op) {
        if self.tx.send(op).is_err() {
            warn!("the persistence writer has stopped; a change was not saved");
        }
    }

    pub fn projects(&self, projects: Vec<ProjectRecord>) {
        self.send(Op::Projects(projects));
    }

    pub fn workspaces(&self, workspaces: Vec<WorkspaceRecord>) {
        self.send(Op::Workspaces(workspaces));
    }

    pub fn labels(&self, labels: Vec<LabelDefinition>) {
        self.send(Op::Labels(labels));
    }

    pub fn agent(&self, record: AgentRecord) {
        self.send(Op::Agent(Box::new(record)));
    }

    /// Starts a timeline file with a new epoch. One already there with
    /// anything in it is kept aside.
    pub fn new_timeline(&self, agent_id: &str, epoch: &str) {
        self.send(Op::NewTimeline {
            agent_id: agent_id.into(),
            epoch: epoch.into(),
        });
    }

    pub fn rows(&self, agent_id: &str, rows: Vec<Row>) {
        self.send(Op::Rows {
            agent_id: agent_id.into(),
            rows,
        });
    }

    /// Removes an agent's record, timeline and queue for good.
    pub fn delete_agent(&self, agent_id: &str) {
        self.send(Op::DeleteAgent(agent_id.into()));
    }

    /// Saves an agent's queue as it stands now, in the order of the changes
    /// sent; an empty one removes the file.
    pub fn queue(&self, agent_id: &str, messages: Vec<QueuedMessage>) {
        self.send(Op::Queue {
            agent_id: agent_id.into(),
            messages,
        });
    }

    /// Waits until the agent's queue, as last sent, is on disk: a failed
    /// save of it is tried once more. Blocks; the error says it is not.
    pub fn queue_saved(&self, agent_id: &str) -> io::Result<()> {
        ask(&self.tx, |reply| Op::QueueSaved(agent_id.into(), reply))
    }

    /// Waits until everything sent so far is written. The error says what
    /// is not on disk (saves that failed, now and before), or that the
    /// writer has stopped.
    pub fn flush(&self) -> io::Result<()> {
        ask(&self.tx, Op::Flush)
    }

    /// Reads an agent's timeline: its epoch and rows. `None` if there is none.
    pub fn load_timeline(&self, agent_id: &str) -> io::Result<Option<(String, Vec<Row>)>> {
        // Only for the order: what failed to save was logged when it did.
        let _ = self.flush();
        let path = timeline_path(&self.home, agent_id);
        let Some(read) = read_timeline(&path)? else {
            return Ok(None);
        };
        let mut epoch = read.epoch;
        if !read.rest.is_empty() {
            // Rows appended behind it would be dropped at every later load.
            // The epoch is new because the next rows take the numbers of
            // those cut off: a reader that had got past them (Reef, an app's
            // saved history) would skip the new ones.
            let aside = aside_path(&path, "damaged");
            let fresh = crate::ids::generation();
            let cut =
                fs::write(&aside, &read.rest).and_then(|()| start_epoch(&path, &fresh, &read.kept));
            match cut {
                Ok(()) => {
                    warn!(
                        path = %path.display(), aside = %aside.display(),
                        "cut off the damaged rest of a timeline and kept it aside"
                    );
                    epoch = fresh;
                }
                Err(err) => warn!(
                    path = %path.display(), %err,
                    "the damaged rest of a timeline could not be cut off"
                ),
            }
        }
        Ok(Some((epoch, read.rows)))
    }
}

/// Where a timeline file, or a part of one, that Burrow could not read is
/// kept: beside it, named for `why` and the time.
fn aside_path(path: &Path, why: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis());
    path.with_extension(format!("jsonl.{why}-{stamp}"))
}

/// Writes a timeline file again under `epoch`, with `rows` as they were.
fn start_epoch(path: &Path, epoch: &str, rows: &[u8]) -> io::Result<()> {
    let mut file = serde_json::to_vec(&TimelineHeader {
        format: TIMELINE_FORMAT,
        epoch: epoch.to_string(),
    })?;
    file.push(b'\n');
    file.extend_from_slice(rows);
    write_atomic(path, &file, SAVE_PATIENCE)
}

/// Through a handle of its own: one opened to append may not change a
/// file's length on Windows.
fn truncate(path: &Path, len: u64) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(len)?;
    file.sync_data()
}

fn timeline_path(home: &Path, agent_id: &str) -> PathBuf {
    home.join("timelines")
        .join(format!("{}.jsonl", file_safe(agent_id)))
}

fn agent_path(home: &Path, agent_id: &str) -> PathBuf {
    home.join("agents")
        .join(format!("{}.json", file_safe(agent_id)))
}

fn queue_path(home: &Path, agent_id: &str) -> PathBuf {
    home.join("queues")
        .join(format!("{}.json", file_safe(agent_id)))
}

/// For tests: the ids of the agent's queue as its file has it now.
#[cfg(test)]
pub(crate) fn saved_queue_ids(home: &Path, agent_id: &str) -> Vec<String> {
    let file: Option<QueueFile> = read_json(&queue_path(home, agent_id)).unwrap_or(None);
    (file.into_iter().flat_map(|f| f.messages))
        .map(|m| m.id)
        .collect()
}

/// Ids are UUIDs, but never let one name a path outside its directory.
fn file_safe(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_atomic(path: &Path, bytes: &[u8], patience: Duration) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let attempt = || {
        {
            let mut file = File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_data()?;
        }
        fs::rename(&temp, path)?;
        // The rename itself survives a power loss once its directory is
        // synced (Codex's M6c review 26).
        sync_dir(path)
    };
    let mut waited = Duration::ZERO;
    let mut pause = Duration::from_millis(10);
    loop {
        match attempt() {
            Err(err) if locked(&err) && waited < patience => {
                std::thread::sleep(pause);
                waited += pause;
                pause = (pause * 2).min(Duration::from_millis(200));
            }
            outcome => return outcome,
        }
    }
}

/// Syncs the directory `path` is in, so a file renamed into it stays after
/// a power loss. Windows has no such call; its renames are journaled.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        File::open(dir)?.sync_all()?;
    }
    let _ = path;
    Ok(())
}

/// Windows will not replace a file another process holds open without
/// `FILE_SHARE_DELETE`, as a virus scanner or indexer looking at what was
/// just written does; that passes.
fn locked(err: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// A file that is already gone is removed.
fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Records whose last save failed, by file: tried again on every flush,
/// until a save of the same file succeeds or the record is deleted.
type Unsaved = BTreeMap<PathBuf, Vec<u8>>;

fn write_json<T: Serialize>(unsaved: &mut Unsaved, path: PathBuf, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    unsaved.remove(&path);
    write_atomic(&path, &bytes, SAVE_PATIENCE).inspect_err(|_| {
        unsaved.insert(path, bytes);
    })
}

/// Files whose removal failed (an emptied queue's): tried again on every
/// flush and every ask for the queue, until the file is gone or written
/// again.
type Unremoved = std::collections::BTreeSet<PathBuf>;

/// Timeline rows whose append failed, by agent, with the length the file
/// had before it (none when the file could not be opened): tried again
/// with the agent's next rows and on every flush.
type Unappended = HashMap<String, (Option<u64>, Vec<u8>)>;

/// What the writer has not got to disk yet.
struct Pending<'a> {
    home: &'a Path,
    open: &'a mut HashMap<String, File>,
    unsaved: &'a mut Unsaved,
    unremoved: &'a mut Unremoved,
    unappended: &'a mut Unappended,
}

/// A flush: buffered rows go out, failed saves, appends and removals are
/// tried again (waiting `patience` for a locked file), and what is still not
/// saved is reported.
fn settle(
    pending: &mut Pending<'_>,
    failures: &mut Vec<String>,
    patience: Duration,
) -> Result<(), String> {
    let Pending {
        home,
        open,
        unsaved,
        unremoved,
        unappended,
    } = pending;
    for file in open.values_mut() {
        if let Err(err) = file.flush() {
            failures.push(format!("a timeline: {err}"));
        }
    }
    let mut problems = std::mem::take(failures);
    let agents: Vec<String> = unappended.keys().cloned().collect();
    for agent_id in agents {
        if let Err(err) = append(home, open, unappended, &agent_id, Vec::new()) {
            let path = timeline_path(home, &agent_id);
            problems.push(format!("{}: {err}", path.display()));
        }
    }
    unsaved.retain(|path, bytes| match write_atomic(path, bytes, patience) {
        Ok(()) => false,
        Err(err) => {
            problems.push(format!("{}: {err}", path.display()));
            true
        }
    });
    unremoved.retain(|path| match remove_file(path) {
        Ok(()) => false,
        Err(err) => {
            problems.push(format!("{}: {err}", path.display()));
            true
        }
    });
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("not saved: {}", problems.join("; ")))
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The label catalog. A colour this Burrow does not know, written by hand
/// or by a later version, reads as violet, as in Paseo 0.21.6, rather than
/// keeping the daemon from starting.
fn read_labels(path: &Path) -> io::Result<Vec<LabelDefinition>> {
    let Some(mut list) = read_json::<Vec<Value>>(path)? else {
        return Ok(Vec::new());
    };
    for label in list.iter_mut().filter_map(Value::as_object_mut) {
        let known = (label.get("color").and_then(Value::as_str))
            .is_some_and(|color| burrow_protocol::labels::COLORS.contains(&color));
        if !known {
            label.insert("color".into(), "violet".into());
        }
    }
    serde_json::from_value(Value::Array(list))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Reads what is saved in `home` without creating or changing anything. A
/// home that does not exist yet reads as empty.
pub fn read(home: &Path) -> io::Result<Loaded> {
    load(home)
}

fn load(home: &Path) -> io::Result<Loaded> {
    let projects = read_json(&home.join("projects.json"))?.unwrap_or_default();
    let workspaces = read_json(&home.join("workspaces.json"))?.unwrap_or_default();
    let labels = read_labels(&home.join(LABELS_FILE))?;
    let queues = load_queues(home)?;
    let mut agents = Vec::new();
    let entries = match fs::read_dir(home.join("agents")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded {
                projects,
                workspaces,
                labels,
                agents,
                queues,
            });
        }
        Err(err) => return Err(err),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_json::<AgentRecord>(&path) {
            Ok(Some(mut record)) => {
                fill_last_activity(home, &mut record.snapshot);
                agents.push(record);
            }
            Ok(None) => {}
            Err(err) => warn!(path = %path.display(), %err, "skipping an unreadable agent record"),
        }
    }
    agents.sort_by(|a, b| a.snapshot.created_at.cmp(&b.snapshot.created_at));
    Ok(Loaded {
        projects,
        workspaces,
        labels,
        agents,
        queues,
    })
}

/// Every saved queue. A file that cannot be read whole (torn by a crash
/// mid-write, which the rename makes unlikely, or of another format) is
/// passed over with a warning, as a damaged timeline's rest is.
fn load_queues(home: &Path) -> io::Result<Vec<(String, Vec<QueuedMessage>)>> {
    let entries = match fs::read_dir(home.join("queues")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut queues = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_json::<QueueFile>(&path) {
            Ok(Some(file)) if file.format == QUEUE_FORMAT => {
                queues.push((file.agent_id, file.messages));
            }
            Ok(Some(file)) => warn!(
                path = %path.display(), format = file.format,
                "ignoring a queue file of a format this Burrow does not read"
            ),
            Ok(None) => {}
            Err(err) => warn!(path = %path.display(), %err, "ignoring a damaged queue file"),
        }
    }
    queues.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(queues)
}

/// Gives an agent saved before Burrow kept `lastActivityAt` one: the time of
/// its conversation's last row, else its last prompt, else its creation.
/// Never `updatedAt`, which a label or title change moves.
fn fill_last_activity(home: &Path, agent: &mut AgentSnapshot) {
    if agent.last_activity_at.is_some() {
        return;
    }
    agent.last_activity_at = last_row_time(&timeline_path(home, &agent.id))
        .or_else(|| agent.last_user_message_at.clone())
        .or_else(|| Some(agent.created_at.clone()));
}

/// The timestamp of a timeline file's last whole row, read from its end: a
/// window that doubles until it holds one, so a long timeline is not read
/// whole. A torn last line is passed over, as [`read_timeline`] does.
fn last_row_time(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut window: u64 = 64 * 1024;
    loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).ok()?;
        let text = String::from_utf8_lossy(&tail);
        // Past the window's start the first line may be cut: skip it.
        let lines = text.lines().skip(usize::from(start > 0));
        let found = lines
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .find_map(|line| serde_json::from_str::<Row>(line).ok());
        if let Some(row) = found {
            return Some(row.timestamp);
        }
        if start == 0 {
            return None;
        }
        window *= 4;
    }
}

/// A timeline file as read.
struct ReadTimeline {
    epoch: String,
    rows: Vec<Row>,
    /// What the file holds after the last whole row: nothing, unless it is
    /// damaged.
    rest: Vec<u8>,
    /// The rows as the file has them, when there is a `rest` to cut off.
    kept: Vec<u8>,
}

/// Reads a timeline file, changing nothing. `None` if there is none, or it
/// is empty. Lines are read as bytes: a line torn inside a character ends
/// the rows like any other damaged line, and does not fail the read.
fn read_timeline(path: &Path) -> io::Result<Option<ReadTimeline>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let line_end = |from: usize| bytes[from..].iter().position(|byte| *byte == b'\n');
    let header = line_end(0).ok_or_else(|| invalid("the header line is cut short".into()))?;
    let TimelineHeader { format, epoch } =
        serde_json::from_slice(&bytes[..header]).map_err(|err| invalid(err.to_string()))?;
    if format != TIMELINE_FORMAT {
        return Err(invalid(format!(
            "timeline format {format} is not supported"
        )));
    }
    let mut good = header + 1;
    let mut rows: Vec<Row> = Vec::new();
    // A row is written with its line end, so a line without one is torn.
    while let Some(len) = line_end(good) {
        match serde_json::from_slice::<Row>(&bytes[good..good + len]) {
            // Seqs must grow by one; anything else is a torn or foreign line.
            Ok(row) if rows.last().is_none_or(|last| row.seq == last.seq + 1) => rows.push(row),
            _ => break,
        }
        good += len + 1;
    }
    let rest = bytes[good..].to_vec();
    let kept = if rest.is_empty() {
        Vec::new()
    } else {
        bytes[header + 1..good].to_vec()
    };
    Ok(Some(ReadTimeline {
        epoch,
        rows,
        rest,
        kept,
    }))
}

fn run(home: PathBuf, rx: mpsc::Receiver<Op>) {
    let mut open: HashMap<String, File> = HashMap::new();
    let mut unsaved = Unsaved::new();
    let mut unremoved = Unremoved::new();
    let mut unappended = Unappended::new();
    // Failures since the last flush that are not tried again.
    let mut failures: Vec<String> = Vec::new();
    for op in rx {
        // A failed record save is kept in `unsaved`, so it is not a failure
        // until a flush cannot save it either.
        let (outcome, retried) = match op {
            Op::Projects(projects) => (
                write_json(&mut unsaved, home.join("projects.json"), &projects),
                true,
            ),
            Op::Workspaces(workspaces) => (
                write_json(&mut unsaved, home.join("workspaces.json"), &workspaces),
                true,
            ),
            Op::Labels(labels) => (
                write_json(&mut unsaved, home.join(LABELS_FILE), &labels),
                true,
            ),
            Op::Agent(record) => (
                write_json(
                    &mut unsaved,
                    agent_path(&home, &record.snapshot.id),
                    &record,
                ),
                true,
            ),
            Op::NewTimeline { agent_id, epoch } => {
                open.remove(&agent_id);
                unappended.remove(&agent_id);
                let path = timeline_path(&home, &agent_id);
                let header = TimelineHeader {
                    format: TIMELINE_FORMAT,
                    epoch,
                };
                // The store starts one over only when it could not read what
                // is there, which may still be a conversation.
                let written = keep_aside(&path)
                    .and_then(|()| serde_json::to_vec(&header).map_err(io::Error::other))
                    .and_then(|mut line| {
                        line.push(b'\n');
                        write_atomic(&path, &line, SAVE_PATIENCE)
                    });
                (written, false)
            }
            Op::Rows { agent_id, rows } => (
                append_rows(&home, &mut open, &mut unappended, &agent_id, &rows),
                true,
            ),
            Op::DeleteAgent(agent_id) => {
                open.remove(&agent_id);
                unappended.remove(&agent_id);
                let path = agent_path(&home, &agent_id);
                let queue = queue_path(&home, &agent_id);
                // A deleted agent's failed save must not bring it back.
                unsaved.remove(&path);
                unsaved.remove(&queue);
                unremoved.remove(&queue);
                let removed = remove_file(&path)
                    .and(remove_file(&timeline_path(&home, &agent_id)))
                    .and(remove_file(&queue));
                (removed, false)
            }
            Op::Queue { agent_id, messages } => {
                let path = queue_path(&home, &agent_id);
                if messages.is_empty() {
                    // A removal that fails is kept, and tried again: the
                    // queue's next `QueueSaved` reports it until it lands, so
                    // a withdrawal is not answered while the file still has
                    // the message (Gemini's M5 review, finding 6).
                    unsaved.remove(&path);
                    // Synced as a write is: a power loss would bring back
                    // prompts whose senders heard they were lost.
                    let removed = remove_file(&path).and_then(|()| sync_dir(&path));
                    if removed.is_err() {
                        unremoved.insert(path);
                    } else {
                        unremoved.remove(&path);
                    }
                    (removed, true)
                } else {
                    unremoved.remove(&path);
                    let file = QueueFile {
                        format: QUEUE_FORMAT,
                        agent_id,
                        messages,
                    };
                    (write_json(&mut unsaved, path, &file), true)
                }
            }
            Op::QueueSaved(agent_id, done) => {
                let path = queue_path(&home, &agent_id);
                let outcome = match unsaved.get(&path) {
                    None if unremoved.contains(&path) => match remove_file(&path) {
                        Ok(()) => {
                            unremoved.remove(&path);
                            Ok(())
                        }
                        Err(err) => Err(format!("{}: {err}", path.display())),
                    },
                    None => Ok(()),
                    Some(bytes) => match write_atomic(&path, bytes, SAVE_PATIENCE) {
                        Ok(()) => {
                            unsaved.remove(&path);
                            Ok(())
                        }
                        Err(err) => Err(format!("{}: {err}", path.display())),
                    },
                };
                let _ = done.send(outcome);
                continue;
            }
            Op::Flush(done) => {
                let mut pending = Pending {
                    home: &home,
                    open: &mut open,
                    unsaved: &mut unsaved,
                    unremoved: &mut unremoved,
                    unappended: &mut unappended,
                };
                let _ = done.send(settle(&mut pending, &mut failures, Duration::ZERO));
                continue;
            }
            Op::Stop(done) => {
                let mut pending = Pending {
                    home: &home,
                    open: &mut open,
                    unsaved: &mut unsaved,
                    unremoved: &mut unremoved,
                    unappended: &mut unappended,
                };
                let _ = done.send(settle(&mut pending, &mut failures, SAVE_PATIENCE));
                break;
            }
        };
        if let Err(err) = outcome {
            if retried {
                warn!(%err, "failed to save state; trying again on the next flush");
            } else {
                warn!(%err, "failed to save state");
                failures.push(err.to_string());
            }
        }
    }
}

/// Moves a timeline file with anything in it out of the way of a new one.
fn keep_aside(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(found) if found.len() > 0 => {
            let aside = aside_path(path, "unreadable");
            fs::rename(path, &aside)?;
            warn!(path = %path.display(), aside = %aside.display(), "kept a timeline aside");
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn append_rows(
    home: &Path,
    open: &mut HashMap<String, File>,
    unappended: &mut Unappended,
    agent_id: &str,
    rows: &[Row],
) -> io::Result<()> {
    let mut buffer = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut buffer, row).map_err(io::Error::other)?;
        buffer.push(b'\n');
    }
    append(home, open, unappended, agent_id, buffer)
}

/// Appends `bytes` to an agent's timeline, after any rows an earlier append
/// could not write. A failure keeps them all for the next try.
fn append(
    home: &Path,
    open: &mut HashMap<String, File>,
    unappended: &mut Unappended,
    agent_id: &str,
    bytes: Vec<u8>,
) -> io::Result<()> {
    let path = timeline_path(home, agent_id);
    let (mut good, bytes) = match unappended.remove(agent_id) {
        Some((good, mut held)) => {
            held.extend(bytes);
            (good, held)
        }
        None => (None, bytes),
    };
    let mut attempt = || {
        if let Some(len) = good {
            // A failed write may have left part of a row: rows written
            // behind it would be dropped at the next load.
            open.remove(agent_id);
            truncate(&path, len)?;
        }
        if !open.contains_key(agent_id) {
            if open.len() >= OPEN_TIMELINES {
                open.clear();
            }
            let file = OpenOptions::new().append(true).open(&path)?;
            open.insert(agent_id.to_string(), file);
        }
        let file = open.get_mut(agent_id).expect("inserted above");
        good = Some(file.metadata()?.len());
        file.write_all(&bytes)
    };
    let written = attempt();
    if written.is_err() {
        open.remove(agent_id);
        unappended.insert(agent_id.to_string(), (good, bytes));
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("burrow-persist-{}", crate::ids::agent_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn row(seq: u64) -> Row {
        Row {
            seq,
            provider: "echo".into(),
            item: json!({"type": "assistant_message", "text": seq.to_string()}),
            turn_id: Some("t1".into()),
            timestamp: "2026-01-01T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn a_timeline_keeps_its_epoch_and_seqs_and_survives_a_torn_line() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.new_timeline("a1", "epoch-1");
        persist.rows("a1", vec![row(1), row(2)]);
        persist.rows("a1", vec![row(3)]);
        persist.flush().unwrap();
        writer.close().unwrap();
        // A crash mid-write leaves half a line.
        let path = timeline_path(&home, "a1");
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"seq\":4,\"prov").unwrap();
        drop(file);

        let read = read_timeline(&path).unwrap().unwrap();
        assert_eq!(read.epoch, "epoch-1");
        assert_eq!(seqs(&read.rows), [1, 2, 3]);
        fs::remove_dir_all(&home).unwrap();
    }

    fn seqs(rows: &[Row]) -> Vec<u64> {
        rows.iter().map(|row| row.seq).collect()
    }

    /// A home with agent `a1`'s timeline of rows 1 to 3, closed.
    fn home_with_a_timeline() -> PathBuf {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.new_timeline("a1", "epoch-1");
        persist.rows("a1", vec![row(1), row(2), row(3)]);
        writer.close().unwrap();
        home
    }

    fn append_raw(home: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .append(true)
            .open(timeline_path(home, "a1"))
            .unwrap();
        file.write_all(bytes).unwrap();
    }

    fn asides(home: &Path, why: &str) -> Vec<PathBuf> {
        let prefix = format!("a1.jsonl.{why}-");
        (fs::read_dir(home.join("timelines")).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().and_then(|name| name.to_str());
                name.is_some_and(|name| name.starts_with(&prefix))
            })
            .collect()
    }

    #[test]
    fn a_line_torn_inside_a_character_does_not_fail_the_read() {
        let home = home_with_a_timeline();
        append_raw(&home, b"{\"seq\":4,\"provider\":\"\xE2\x80");
        let (persist, writer, _) = Persist::open(&home).unwrap();
        let (epoch, rows) = persist.load_timeline("a1").unwrap().unwrap();
        assert_ne!(epoch, "epoch-1", "row 4 will be another row 4");
        assert_eq!(seqs(&rows), [1, 2, 3]);
        let (again, rows) = persist.load_timeline("a1").unwrap().unwrap();
        assert_eq!((again, seqs(&rows)), (epoch, vec![1, 2, 3]));
        writer.close().unwrap();
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_timeline_that_cannot_be_read_is_kept_aside_not_written_over() {
        let home = home_with_a_timeline();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.agent(AgentRecord {
            snapshot: crate::seed::agent("a1", "/tmp/x", None, "Title"),
            last_status: None,
            provider_config: None,
        });
        writer.close().unwrap();
        let path = timeline_path(&home, "a1");
        let saved = fs::read(&path).unwrap();
        let unreadable = [b"{\"format\":99,\"epoch\":\"e\"}\n".as_slice(), &saved].concat();
        fs::write(&path, &unreadable).unwrap();

        let (persist, writer, loaded) = Persist::open(&home).unwrap();
        let mut store = crate::store::Store::open(persist.clone(), loaded);
        let timeline = store.ensure_timeline("a1").unwrap();
        assert!(timeline.rows().is_empty());
        let epoch = timeline.epoch.clone();
        writer.close().unwrap();

        let kept = asides(&home, "unreadable");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(fs::read(&kept[0]).unwrap(), unreadable);
        let read = read_timeline(&path).unwrap().unwrap();
        assert_eq!((read.epoch, read.rows.len()), (epoch, 0));
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn rows_written_after_a_torn_line_are_read_at_the_next_load() {
        let home = home_with_a_timeline();
        let torn = b"{\"seq\":4,\"prov";
        append_raw(&home, torn);
        let (persist, writer, _) = Persist::open(&home).unwrap();
        let (_, rows) = persist.load_timeline("a1").unwrap().unwrap();
        assert_eq!(seqs(&rows), [1, 2, 3]);
        persist.rows("a1", vec![row(4)]);
        writer.close().unwrap();

        let read = read_timeline(&timeline_path(&home, "a1")).unwrap().unwrap();
        assert_eq!(seqs(&read.rows), [1, 2, 3, 4]);
        assert!(read.rest.is_empty());
        let kept = asides(&home, "damaged");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(fs::read(&kept[0]).unwrap(), torn);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn rows_whose_append_failed_are_written_once_it_can_be() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        // No timeline file yet: the append has nothing to open.
        persist.rows("a1", vec![row(1)]);
        assert!(persist.flush().is_err());
        assert!(persist.flush().is_err(), "still not saved");
        fs::write(
            timeline_path(&home, "a1"),
            b"{\"format\":1,\"epoch\":\"epoch-1\"}\n",
        )
        .unwrap();
        persist.rows("a1", vec![row(2)]);
        persist.flush().unwrap();
        writer.close().unwrap();
        let read = read_timeline(&timeline_path(&home, "a1")).unwrap().unwrap();
        assert_eq!(seqs(&read.rows), [1, 2]);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_retried_append_first_cuts_off_what_the_failed_one_left() {
        let home = home_with_a_timeline();
        let path = timeline_path(&home, "a1");
        let good = fs::metadata(&path).unwrap().len();
        append_raw(&home, b"{\"seq\":4,\"prov");
        let line = |seq| {
            let mut line = serde_json::to_vec(&row(seq)).unwrap();
            line.push(b'\n');
            line
        };
        let mut open = HashMap::new();
        let mut unappended = Unappended::from([("a1".to_string(), (Some(good), line(4)))]);
        append(&home, &mut open, &mut unappended, "a1", line(5)).unwrap();
        assert!(unappended.is_empty());
        drop(open);
        let read = read_timeline(&path).unwrap().unwrap();
        assert_eq!(seqs(&read.rows), [1, 2, 3, 4, 5]);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn records_round_trip() {
        let home = scratch();
        let (persist, writer, loaded) = Persist::open(&home).unwrap();
        assert!(loaded.agents.is_empty());
        let snapshot = crate::seed::agent("a1", "/tmp/x", Some("wks_1"), "Title");
        persist.agent(AgentRecord {
            snapshot: snapshot.clone(),
            last_status: None,
            provider_config: Some(json!({"systemPrompt": "be brief"})),
        });
        persist.flush().unwrap();
        writer.close().unwrap();
        let loaded = load(&home).unwrap();
        assert_eq!(loaded.agents.len(), 1);
        assert_eq!(loaded.agents[0].snapshot, snapshot);
        assert_eq!(
            loaded.agents[0].provider_config,
            Some(json!({"systemPrompt": "be brief"}))
        );
        fs::remove_dir_all(&home).unwrap();
    }

    /// An agent saved before `lastActivityAt` takes its conversation's last
    /// row's time at load, not its `updatedAt`; one with no conversation
    /// its last prompt, else its creation; one that has it keeps it.
    #[test]
    fn an_agent_saved_without_an_activity_time_takes_its_last_rows() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        let saved = |id: &str, prompt: Option<&str>, activity: Option<&str>| {
            let mut snapshot = crate::seed::agent(id, "/tmp/x", None, "Title");
            snapshot.created_at = "2026-01-01T00:00:00.000Z".into();
            // A label written later moved this.
            snapshot.updated_at = "2026-03-01T00:00:00.000Z".into();
            snapshot.last_user_message_at = prompt.map(str::to_string);
            snapshot.last_activity_at = activity.map(str::to_string);
            persist.agent(AgentRecord {
                snapshot,
                last_status: None,
                provider_config: None,
            });
        };
        saved("talked", Some("2026-01-02T00:00:00.000Z"), None);
        saved("prompted", Some("2026-01-03T00:00:00.000Z"), None);
        saved("new", None, None);
        saved("kept", None, Some("2026-02-01T00:00:00.000Z"));
        persist.new_timeline("talked", "epoch-1");
        let mut last = row(2);
        last.timestamp = "2026-01-05T00:00:00.000Z".into();
        persist.rows("talked", vec![row(1), last]);
        persist.flush().unwrap();
        writer.close().unwrap();
        // A crash mid-write leaves half a line after the last whole row.
        let mut file = OpenOptions::new()
            .append(true)
            .open(timeline_path(&home, "talked"))
            .unwrap();
        file.write_all(b"{\"seq\":3,\"prov").unwrap();
        drop(file);

        let loaded = load(&home).unwrap();
        let activity = |id: &str| {
            (loaded.agents.iter())
                .find(|record| record.snapshot.id == id)
                .and_then(|record| record.snapshot.last_activity_at.clone())
        };
        assert_eq!(
            activity("talked").as_deref(),
            Some("2026-01-05T00:00:00.000Z")
        );
        assert_eq!(
            activity("prompted").as_deref(),
            Some("2026-01-03T00:00:00.000Z")
        );
        assert_eq!(activity("new").as_deref(), Some("2026-01-01T00:00:00.000Z"));
        assert_eq!(
            activity("kept").as_deref(),
            Some("2026-02-01T00:00:00.000Z")
        );
        fs::remove_dir_all(&home).unwrap();
    }

    /// The last row is found past a window's worth of rows before it.
    #[test]
    fn the_last_row_is_found_in_a_long_timeline() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.new_timeline("long", "epoch-1");
        let big = "x".repeat(300 * 1024);
        let mut rows: Vec<Row> = (1..=3).map(row).collect();
        rows[2].item = json!({"type": "assistant_message", "text": big});
        rows[2].timestamp = "2026-04-04T00:00:00.000Z".into();
        persist.rows("long", rows);
        persist.flush().unwrap();
        writer.close().unwrap();
        assert_eq!(
            last_row_time(&timeline_path(&home, "long")).as_deref(),
            Some("2026-04-04T00:00:00.000Z")
        );
        assert_eq!(last_row_time(&timeline_path(&home, "missing")), None);
        fs::remove_dir_all(&home).unwrap();
    }

    fn queued(id: &str, seq: u64, state: SavedState) -> QueuedMessage {
        QueuedMessage {
            id: id.into(),
            seq,
            enqueued_at: "2026-01-01T00:00:00.000Z".into(),
            text: format!("text of {id}"),
            images: vec![json!({"path": "/x/a.png", "mimeType": "image/png"})],
            sender: SavedSender::Notice {
                agent_id: "child".into(),
                event: "finished".into(),
                server_id: None,
                title: None,
            },
            session_mode: Some("plan".into()),
            provider_switch: None,
            unarchive: false,
            alone: false,
            urgency: Some(SavedUrgency::Steer),
            held: true,
            promoted: false,
            state,
            fingerprint: Some("00000000000000ff".into()),
            attempted_upto: Some(7),
        }
    }

    /// A queue file round-trips in order, with every field; an empty queue
    /// removes it, and so does deleting the agent.
    #[test]
    fn a_queue_round_trips_and_an_empty_one_leaves_no_file() {
        let home = scratch();
        let (persist, writer, loaded) = Persist::open(&home).unwrap();
        assert!(loaded.queues.is_empty());
        let messages = vec![
            queued("m1", 1, SavedState::Dispatching),
            QueuedMessage {
                sender: SavedSender::Person,
                images: Vec::new(),
                urgency: None,
                held: false,
                alone: true,
                ..queued("m2", 2, SavedState::Queued)
            },
        ];
        persist.queue("a1", messages.clone());
        persist.queue("a2", vec![queued("x", 1, SavedState::Queued)]);
        persist.queue_saved("a1").unwrap();
        writer.close().unwrap();
        let text = fs::read_to_string(queue_path(&home, "a1")).unwrap();
        assert!(text.contains("\"kind\": \"notice\""), "{text}");
        assert!(text.contains("\"state\": \"dispatching\""), "{text}");
        assert!(text.contains("\"providerSwitch\": null"), "{text}");
        let loaded = load(&home).unwrap();
        assert_eq!(loaded.queues.len(), 2);
        assert_eq!(loaded.queues[0], ("a1".to_string(), messages));

        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.queue("a1", Vec::new());
        persist.delete_agent("a2");
        persist.flush().unwrap();
        writer.close().unwrap();
        assert!(!queue_path(&home, "a1").exists());
        assert!(!queue_path(&home, "a2").exists());
        assert!(load(&home).unwrap().queues.is_empty());
        fs::remove_dir_all(&home).unwrap();
    }

    /// A queue file that is torn, or not a queue, is passed over with a
    /// warning; the others load.
    #[test]
    fn a_damaged_queue_file_is_ignored() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.queue("good", vec![queued("m1", 1, SavedState::Queued)]);
        persist.flush().unwrap();
        writer.close().unwrap();
        let torn = b"{\"format\":1,\"agentId\":\"torn\",\"mess";
        fs::write(queue_path(&home, "torn"), torn).unwrap();
        fs::write(
            queue_path(&home, "future"),
            b"{\"format\":9,\"agentId\":\"future\",\"messages\":[]}",
        )
        .unwrap();
        let loaded = load(&home).unwrap();
        let ids: Vec<&str> = loaded.queues.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["good"]);
        fs::remove_dir_all(&home).unwrap();
    }

    /// `queue_saved` says when the queue as last sent is not on disk.
    #[test]
    fn a_queue_that_cannot_be_saved_is_reported() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        fs::create_dir(queue_path(&home, "a1")).unwrap();
        persist.queue("a1", vec![queued("m1", 1, SavedState::Queued)]);
        assert!(persist.queue_saved("a1").is_err());
        fs::remove_dir(queue_path(&home, "a1")).unwrap();
        persist.queue_saved("a1").unwrap();
        assert_eq!(load(&home).unwrap().queues.len(), 1);
        writer.close().unwrap();
        fs::remove_dir_all(&home).unwrap();
    }

    /// Gemini's M5 review, finding 6: an emptied queue whose file cannot be
    /// removed is not reported saved, so a withdrawal of its last message
    /// is not answered while the file still has it; the removal is tried
    /// again until it lands.
    #[test]
    fn an_emptied_queue_whose_file_stays_is_reported() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        // A directory with something in it where the file is: not removed.
        fs::create_dir(queue_path(&home, "a1")).unwrap();
        fs::write(queue_path(&home, "a1").join("x"), b"x").unwrap();
        persist.queue("a1", Vec::new());
        assert!(persist.queue_saved("a1").is_err());
        assert!(persist.flush().is_err());
        fs::remove_dir_all(queue_path(&home, "a1")).unwrap();
        persist.queue_saved("a1").unwrap();
        persist.flush().unwrap();
        writer.close().unwrap();
        fs::remove_dir_all(&home).unwrap();
    }

    fn label(name: &str) -> LabelDefinition {
        serde_json::from_value(json!({"name": name, "color": "teal"})).unwrap()
    }

    fn saved_labels(home: &Path) -> Vec<LabelDefinition> {
        load(home).unwrap().labels
    }

    #[test]
    fn a_label_colour_this_version_does_not_know_reads_as_violet() {
        let home = scratch();
        fs::create_dir_all(&home).unwrap();
        let saved = json!([{"name": "infra", "color": "teal"},
                           {"name": "ops", "color": "chartreuse"},
                           {"name": "docs"}]);
        fs::write(home.join(LABELS_FILE), saved.to_string()).unwrap();
        let colours: Vec<(String, String)> = (saved_labels(&home).into_iter())
            .map(|l| (l.name, l.color.as_str().to_string()))
            .collect();
        assert_eq!(
            colours,
            [
                ("infra".to_string(), "teal".to_string()),
                ("ops".to_string(), "violet".to_string()),
                ("docs".to_string(), "violet".to_string()),
            ]
        );
        fs::remove_dir_all(&home).unwrap();
    }

    /// A daemon that closed keeps its store, and tasks it started can still
    /// change it; none of that may reach the disk the next daemon uses.
    #[test]
    fn a_closed_writer_saves_nothing_more() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.labels(vec![label("kept")]);
        writer.close().unwrap();
        assert_eq!(saved_labels(&home), [label("kept")]);

        persist.labels(vec![label("late")]);
        assert!(persist.flush().is_err());
        assert_eq!(saved_labels(&home), [label("kept")]);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_failed_save_is_reported_and_tried_again() {
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        // A directory where the file goes makes every save of it fail.
        let blocker = home.join(LABELS_FILE);
        fs::create_dir(&blocker).unwrap();
        persist.labels(vec![label("first")]);
        persist.labels(vec![label("second")]);
        let err = persist.flush().unwrap_err().to_string();
        assert!(err.contains(LABELS_FILE), "{err}");
        assert!(persist.flush().is_err(), "still not saved");

        fs::remove_dir(&blocker).unwrap();
        persist.flush().unwrap();
        // The latest version is the one saved.
        assert_eq!(saved_labels(&home), [label("second")]);
        writer.close().unwrap();
        fs::remove_dir_all(&home).unwrap();
    }

    /// Windows refuses to replace a file open without `FILE_SHARE_DELETE`;
    /// a save waits for it to be let go.
    #[cfg(windows)]
    #[test]
    fn a_save_waits_out_a_file_held_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = scratch();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        persist.labels(vec![label("first")]);
        persist.flush().unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ only
            .open(home.join(LABELS_FILE))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        persist.labels(vec![label("second")]);
        persist.flush().unwrap();
        release.join().unwrap();
        assert_eq!(saved_labels(&home), [label("second")]);
        writer.close().unwrap();
        fs::remove_dir_all(&home).unwrap();
    }
}
