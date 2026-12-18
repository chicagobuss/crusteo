//! Working-tree diffs: `subscribe_checkout_diff_request`, the
//! `checkout_diff_update`s that follow, and `unsubscribe_checkout_diff_request`.
//!
//! Paseo's app asks this for Changes and for review (`packages/app/src/git/use-diff-query.ts`,
//! `use-working-diff.ts`). The snapshot is the JSON Paseo 0.18.1's
//! `CheckoutDiffManager` builds out of `git diff` (`packages/server/src/server/diff/git.ts`
//! and `materializeDiffFile`): one file per path, hunks with a header line and
//! the `+`/`-`/` ` prefix stripped, `status` of `ok`, `binary` or `too_large`.
//! Syntax-highlight `tokens` are left off. Paseo fills them from its
//! highlighter; the field is optional and the app draws the line without them.
//!
//! Three comparisons, from `compare.mode`:
//! - `uncommitted` (Changes): the worktree, index included, against `HEAD`,
//!   plus untracked files. An unborn `HEAD` is the empty tree.
//! - `base`: commits on `HEAD` since the merge base with `compare.baseRef`,
//!   and not the worktree.
//! - `all` (review's All changes, feature `checkoutDiffAll`): that same merge
//!   base against the worktree, untracked files included. One net patch, so a
//!   line committed and then edited again shows the worktree against the base.
//!
//! Paseo hears about edits from a filesystem watcher and waits 1s
//! (`WORKSPACE_GIT_WATCH_DEBOUNCE_MS`) before reading again. Burrow has no
//! watcher, so a live subscription reads again every second and sends an
//! update only when the snapshot changed. The subscription belongs to the
//! socket: `unsubscribe_checkout_diff_request` and `subscription.release.request`
//! both end it, and so does the socket closing.
//!
//! A file deleted from the index but still on disk can show as a deletion and
//! an untracked add. Paseo hides that pair by copying the index and putting
//! the base blob back (`prepareAllChangesIndex`). That private index is not
//! built here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_protocol::codes::rpc;
use burrow_protocol::envelope::{rpc_error, session};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::agent_requests::{ClientShape, Late};
use crate::connection::Frames;
use crate::daemon::Daemon;
use crate::ids;
use crate::{git, worktrees};

/// How often a live subscription reads again. Paseo's worktree watcher
/// debounce (`WORKSPACE_GIT_WATCH_DEBOUNCE_MS`).
const REFRESH_EVERY: Duration = Duration::from_secs(1);

const READ_ONLY: &[(&str, &str)] = &[("GIT_OPTIONAL_LOCKS", "0")];

/// `git hash-object -t tree /dev/null`. Paseo diffs an unborn `HEAD` against it.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Paseo's `GIT_PATCH_FORMAT_ARGS`, plus `--no-textconv`, so a patch parses
/// the same way whatever the host's git config says.
const FORMAT: &[&str] = &[
    "--no-ext-diff",
    "--no-color",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--no-textconv",
];

/// Paseo's `PER_FILE_DIFF_MAX_BYTES`.
const PER_FILE_MAX: usize = 1024 * 1024;
/// Paseo's `TOTAL_DIFF_MAX_BYTES`: patch text past this is `too_large` per file.
const TOTAL_DIFF_MAX: usize = 2 * 1024 * 1024;
/// Paseo's `TRACKED_DIFF_NUMSTAT_MAX_BYTES`.
const LIST_MAX: usize = 2 * 1024 * 1024;
/// Past this many files, text bodies are omitted (`diff/index.ts`).
const MAX_FILES: usize = 10_000;
const SNIFF_BYTES: usize = 16 * 1024;

/// Paseo's `CHECKOUT_DIFF_MAX_STRUCTURED_BYTES`: the relay's 32 MiB frame,
/// inverted through base64, minus 1 MiB of envelope. Encryption overhead is
/// a few dozen bytes, so the bound is that base64 capacity minus the headroom.
const STRUCTURED_MAX: usize = (32 * 1024 * 1024 / 4) * 3 - 1024 * 1024;

const NOT_GIT: &str = "Not a git repository";
const TOO_LARGE: &str = "Diff too large to display";
const LIST_TOO_LARGE: &str = "Diff entry list exceeded the git output budget";

/// The requests [`handle`] answers.
pub const KINDS: &[&str] = &[
    "subscribe_checkout_diff_request",
    "unsubscribe_checkout_diff_request",
];

struct Live {
    alive: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

/// The diff subscriptions of every socket.
#[derive(Default)]
pub struct Diffs {
    by_connection: Mutex<HashMap<u64, HashMap<String, Live>>>,
}

impl Diffs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, HashMap<String, Live>>> {
        self.by_connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many subscriptions are open. A connection that has closed has none.
    pub fn live(&self) -> usize {
        self.lock().values().map(HashMap::len).sum()
    }

    fn insert(&self, connection: u64, id: String, live: Live) {
        self.lock().entry(connection).or_default().insert(id, live);
    }

    /// `unsubscribe_checkout_diff_request` and `subscription.release.request`.
    /// An id this socket does not hold is ignored, as Paseo ignores one.
    pub fn release(&self, connection: u64, id: &str) {
        let live = self
            .lock()
            .get_mut(&connection)
            .and_then(|subs| subs.remove(id));
        stop(live);
    }

    /// The socket closed.
    pub fn gone(&self, connection: u64) {
        let taken = self.lock().remove(&connection);
        if let Some(subs) = taken {
            for (_, live) in subs {
                stop(Some(live));
            }
        }
    }

    /// The daemon is stopping.
    pub fn shutdown(&self) {
        let taken = std::mem::take(&mut *self.lock());
        for (_, subs) in taken {
            for (_, live) in subs {
                stop(Some(live));
            }
        }
    }
}

fn stop(live: Option<Live>) {
    if let Some(live) = live {
        live.alive.store(false, Ordering::Relaxed);
        live.task.abort();
    }
}

/// `None` when the message is not one of these requests, or it does not parse.
pub fn handle(
    daemon: &Arc<Daemon>,
    subs: &crate::subscriptions::Subscriptions,
    shape: ClientShape,
    late: &Late,
    kind: &str,
    message: &Value,
) -> Option<Vec<Value>> {
    match kind {
        "unsubscribe_checkout_diff_request" => {
            let id = message["subscriptionId"].as_str()?;
            daemon.diffs.release(subs.connection(), id);
            Some(Vec::new())
        }
        "subscribe_checkout_diff_request" => subscribe(daemon, subs, shape, late, message),
        _ => None,
    }
}

fn subscribe(
    daemon: &Arc<Daemon>,
    subs: &crate::subscriptions::Subscriptions,
    shape: ClientShape,
    late: &Late,
    message: &Value,
) -> Option<Vec<Value>> {
    let request_id = message["requestId"].as_str()?.to_string();
    // A modern client names no id. Paseo refuses one (`owned-subscriptions`).
    if message.get("subscriptionId").is_some() {
        if shape.owned_subscriptions {
            return Some(vec![rpc_error(
                &request_id,
                Some("subscribe_checkout_diff_request"),
                "Request failed: Subscription IDs are assigned by the host",
                rpc::HANDLER_ERROR,
            )]);
        }
        let id = message["subscriptionId"].as_str()?;
        return Some(open(
            daemon,
            subs,
            late,
            &request_id,
            message,
            Some(id.trim()),
        ));
    }
    Some(open(daemon, subs, late, &request_id, message, None))
}

fn open(
    daemon: &Arc<Daemon>,
    subs: &crate::subscriptions::Subscriptions,
    late: &Late,
    request_id: &str,
    message: &Value,
    requested_id: Option<&str>,
) -> Vec<Value> {
    let Some(cwd) = message["cwd"].as_str() else {
        return vec![rpc_error(
            request_id,
            Some("subscribe_checkout_diff_request"),
            "Invalid message: missing cwd",
            rpc::INVALID_MESSAGE,
        )];
    };
    let Some(compare) = Compare::parse(&message["compare"]) else {
        return vec![rpc_error(
            request_id,
            Some("subscribe_checkout_diff_request"),
            "Invalid message: missing compare",
            rpc::INVALID_MESSAGE,
        )];
    };
    let cwd = git::expand_tilde(cwd);
    let connection = subs.connection();
    let id = match requested_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => ids::subscription_id(),
    };
    // A legacy client reusing an id replaces the subscription that held it.
    daemon.diffs.release(connection, &id);
    let alive = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&alive);
    let frames = subs.frames.clone();
    let late = late.clone();
    let request_id = request_id.to_string();
    let subscription = id.clone();
    let task = tokio::spawn(async move {
        follow(flag, frames, late, subscription, request_id, cwd, compare).await;
    });
    daemon.diffs.insert(connection, id, Live { alive, task });
    Vec::new()
}

async fn follow(
    alive: Arc<AtomicBool>,
    frames: Option<Frames>,
    late: Late,
    id: String,
    request_id: String,
    cwd: String,
    compare: Compare,
) {
    let mut previous: Option<String> = None;
    loop {
        if !alive.load(Ordering::Relaxed) {
            return;
        }
        let (dir, spec) = (cwd.clone(), compare.clone());
        let computed = tokio::task::spawn_blocking(move || compute(Path::new(&dir), &spec)).await;
        if !alive.load(Ordering::Relaxed) {
            return;
        }
        let Ok(snapshot) = computed else {
            return;
        };
        let watch = snapshot.watch;
        let body = snapshot.fingerprint();
        if previous.as_ref() != Some(&body) {
            let first = previous.is_none();
            previous = Some(body);
            let kind = if first {
                "subscribe_checkout_diff_response"
            } else {
                "checkout_diff_update"
            };
            let request = first.then_some(request_id.as_str());
            let frame = session(kind, snapshot.payload(&id, &cwd, request));
            if !alive.load(Ordering::Relaxed) {
                return;
            }
            if let Some(frames) = &frames {
                frames.text(&frame);
            } else {
                let _ = late.send(frame);
            }
        }
        if !watch || !alive.load(Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(REFRESH_EVERY).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Uncommitted,
    Base,
    All,
}

#[derive(Clone)]
struct Compare {
    mode: Mode,
    base_ref: Option<String>,
    ignore_whitespace: bool,
}

impl Compare {
    fn parse(value: &Value) -> Option<Self> {
        let mode = match value["mode"].as_str()? {
            "uncommitted" => Mode::Uncommitted,
            "base" => Mode::Base,
            "all" => Mode::All,
            _ => return None,
        };
        let base_ref = value["baseRef"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        Some(Self {
            mode,
            base_ref,
            ignore_whitespace: value["ignoreWhitespace"] == true,
        })
    }
}

struct Failure {
    message: String,
}

struct Snapshot {
    files: Vec<Value>,
    error: Option<Failure>,
    diff_too_large: bool,
    /// Keep reading. A hard failure (not a repository, no base, a bad ref)
    /// answers once; Paseo's subscribe returns without a watcher then.
    watch: bool,
}

impl Snapshot {
    fn payload(&self, id: &str, cwd: &str, request_id: Option<&str>) -> Value {
        let error = match &self.error {
            Some(failure) => json!({"code": "UNKNOWN", "message": failure.message}),
            None => Value::Null,
        };
        let mut payload = json!({
            "subscriptionId": id,
            "cwd": cwd,
            "files": self.files,
            "error": error,
        });
        if self.diff_too_large {
            payload["diffTooLarge"] = true.into();
        }
        if let Some(request_id) = request_id {
            payload["requestId"] = request_id.into();
        }
        payload
    }

    fn fingerprint(&self) -> String {
        self.payload("", "", None).to_string()
    }

    fn ready(files: Vec<Value>) -> Self {
        if exceeds_structured(&files, STRUCTURED_MAX) {
            return Self::too_large();
        }
        Self {
            files,
            error: None,
            diff_too_large: false,
            watch: true,
        }
    }

    fn too_large() -> Self {
        Self {
            files: Vec::new(),
            error: Some(Failure {
                message: TOO_LARGE.into(),
            }),
            diff_too_large: true,
            watch: true,
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            files: Vec::new(),
            error: Some(Failure {
                message: message.into(),
            }),
            diff_too_large: false,
            watch: false,
        }
    }

    /// A read failed after the repository was found. Keep watching so the
    /// next pass can recover; the first hard failures do not.
    fn trouble(message: impl Into<String>) -> Self {
        Self {
            files: Vec::new(),
            error: Some(Failure {
                message: message.into(),
            }),
            diff_too_large: false,
            watch: true,
        }
    }

    /// No base branch to compare with: an empty diff, and no further reads.
    fn no_base() -> Self {
        Self {
            files: Vec::new(),
            error: None,
            diff_too_large: false,
            watch: false,
        }
    }
}

fn exceeds_structured(files: &[Value], limit: usize) -> bool {
    let mut bytes = 2; // `[]`
    for (index, file) in files.iter().enumerate() {
        let text = serde_json::to_string(file).unwrap_or_default();
        bytes += text.len() + usize::from(index > 0);
        if bytes > limit {
            return true;
        }
    }
    false
}

/// What the two sides of the diff are.
struct Ends {
    base: String,
    /// Set for `base` mode (`HEAD`). Absent means the worktree, index included.
    head: Option<String>,
    untracked: bool,
}

fn compute(cwd: &Path, compare: &Compare) -> Snapshot {
    if !cwd.is_dir() {
        return Snapshot::failed(NOT_GIT);
    }
    // Paths in the snapshot are relative to the worktree root. The payload's
    // `cwd` stays the path the client asked about.
    let root = match git::run(
        cwd,
        &["rev-parse", "--show-toplevel"],
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
    ) {
        Ok(output) if output.ok() && !output.stdout.trim().is_empty() => {
            PathBuf::from(output.stdout.trim())
        }
        Ok(output) if output.ok() => return Snapshot::failed("Git returned no working tree root"),
        Ok(_) => return Snapshot::failed(NOT_GIT),
        Err(error) => return Snapshot::failed(error),
    };
    let ends = match ends(&root, compare) {
        Ok(Some(ends)) => ends,
        Ok(None) => return Snapshot::no_base(),
        Err(message) => return Snapshot::failed(message),
    };
    match files(&root, &ends, compare.ignore_whitespace) {
        Ok(files) => Snapshot::ready(files),
        Err(message) => Snapshot::trouble(message),
    }
}

fn ends(cwd: &Path, compare: &Compare) -> Result<Option<Ends>, String> {
    if compare.mode == Mode::Uncommitted {
        let base = head_sha(cwd).unwrap_or_else(|| EMPTY_TREE.to_string());
        return Ok(Some(Ends {
            base,
            head: None,
            untracked: true,
        }));
    }
    let Some(base_name) = comparison_base(cwd, compare.base_ref.as_deref())? else {
        return Ok(None);
    };
    let Some(head) = head_sha(cwd) else {
        // Nothing committed. Base mode has no commits; All changes is the
        // worktree against the empty tree.
        return if compare.mode == Mode::Base {
            Ok(None)
        } else {
            Ok(Some(Ends {
                base: EMPTY_TREE.into(),
                head: None,
                untracked: true,
            }))
        };
    };
    let merged = merge_base(cwd, &base_name, "HEAD");
    Ok(Some(Ends {
        base: merged.unwrap_or(base_name),
        head: (compare.mode == Mode::Base).then_some(head),
        untracked: compare.mode == Mode::All,
    }))
}

fn head_sha(cwd: &Path) -> Option<String> {
    let output = git::run(
        cwd,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
    )
    .ok()?;
    output
        .ok()
        .then(|| output.stdout.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

fn merge_base(cwd: &Path, base: &str, head: &str) -> Option<String> {
    let output = git::run(
        cwd,
        &["merge-base", base, head],
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
    )
    .ok()?;
    if !output.ok() {
        return None;
    }
    let sha = output.stdout.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

/// The ref `base` and `all` compare against. `Ok(None)` when the repository
/// has no default branch and the client named none: Paseo then sends an empty
/// diff and does not watch.
fn comparison_base(cwd: &Path, requested: Option<&str>) -> Result<Option<String>, String> {
    let stored = stored_base(cwd);
    if let (Some(stored), Some(requested)) = (&stored, requested)
        && stored != requested
        && branch_name(stored) != requested
    {
        return Err(format!(
            "Base ref mismatch: stored {stored}, requested {requested}"
        ));
    }
    let name = stored
        .or_else(|| requested.map(str::to_string))
        .or_else(|| worktrees::default_branch(cwd));
    name.map(|name| best_ref(cwd, &name)).transpose()
}

fn stored_base(cwd: &Path) -> Option<String> {
    let root = git::read(cwd, &["rev-parse", "--show-toplevel"])?;
    let metadata = worktrees::read_metadata(Path::new(&git::native(&root)))?;
    metadata["baseRef"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Paseo's `branchNameFromRef`.
fn branch_name(reference: &str) -> String {
    let reference = reference.trim();
    if let Some(name) = reference.strip_prefix("refs/heads/") {
        return name.to_string();
    }
    if let Some(rest) = reference.strip_prefix("refs/remotes/") {
        return rest
            .split_once('/')
            .map_or(rest, |(_, name)| name)
            .to_string();
    }
    reference
        .strip_prefix("origin/")
        .unwrap_or(reference)
        .to_string()
}

/// Paseo's `resolveBestComparisonBaseRef`: a qualified ref is itself, a bare
/// name prefers `origin/<name>` when that remote-tracking ref exists.
fn best_ref(cwd: &Path, base: &str) -> Result<String, String> {
    // git would take it for an option.
    if base.trim().starts_with('-') {
        return Err(format!("Base ref not found: {base}"));
    }
    if base.starts_with("refs/heads/") || base.starts_with("refs/remotes/") {
        if git::succeeds(cwd, &["show-ref", "--verify", "--quiet", base]) {
            return Ok(base.to_string());
        }
        return Err(format!("Base ref not found: {base}"));
    }
    let local = branch_name(base);
    let origin = format!("refs/remotes/origin/{local}");
    if git::succeeds(cwd, &["show-ref", "--verify", "--quiet", &origin]) {
        return Ok(format!("origin/{local}"));
    }
    let heads = format!("refs/heads/{local}");
    if git::succeeds(cwd, &["show-ref", "--verify", "--quiet", &heads]) {
        return Ok(local);
    }
    let spec = format!("{base}^{{commit}}");
    if git::succeeds(cwd, &["rev-parse", "--verify", "--end-of-options", &spec]) {
        if let Some(full) = git::read(cwd, &["rev-parse", "--symbolic-full-name", base])
            && !full.is_empty()
        {
            return Ok(full);
        }
        return Ok(base.to_string());
    }
    Err(format!("Base ref not found: {base}"))
}

struct Draft {
    path: String,
    old_path: Option<String>,
    is_new: bool,
    is_deleted: bool,
    additions: u64,
    deletions: u64,
    binary: bool,
    untracked: bool,
    /// The file itself is over the per-file cap, so there is no patch to read.
    oversized: bool,
}

fn files(cwd: &Path, ends: &Ends, ignore_whitespace: bool) -> Result<Vec<Value>, String> {
    let mut drafts = tracked(cwd, ends, ignore_whitespace)?;
    if ends.untracked {
        let seen: std::collections::HashSet<String> =
            drafts.iter().map(|draft| draft.path.clone()).collect();
        for draft in untracked(cwd)? {
            if !seen.contains(&draft.path) {
                drafts.push(draft);
            }
        }
    }
    drafts.sort_by(|left, right| left.path.cmp(&right.path));
    let too_many = drafts.len() > MAX_FILES;
    let mut total = 0usize;
    let mut out = Vec::with_capacity(drafts.len());
    for draft in drafts {
        if draft.binary {
            out.push(file_json(&draft, "binary", Vec::new()));
            continue;
        }
        if too_many || draft.oversized {
            out.push(file_json(&draft, "too_large", Vec::new()));
            continue;
        }
        let patch = if draft.untracked {
            untracked_patch(cwd, &draft.path)?
        } else {
            tracked_patch(cwd, ends, ignore_whitespace, &draft)?
        };
        if patch.truncated || total.saturating_add(patch.text.len()) > TOTAL_DIFF_MAX {
            out.push(file_json(&draft, "too_large", Vec::new()));
            continue;
        }
        total += patch.text.len();
        out.push(file_json(
            &draft,
            "ok",
            hunks_json(&parse_hunks(&patch.text)),
        ));
    }
    Ok(out)
}

fn tracked(cwd: &Path, ends: &Ends, ignore_whitespace: bool) -> Result<Vec<Draft>, String> {
    let raw = list_diff(cwd, &raw_args(ends))?;
    let stats = parse_numstat(&list_diff(cwd, &numstat_args(ends, ignore_whitespace))?);
    let mut drafts = Vec::new();
    for file in parse_raw(&raw)? {
        let Some(stat) = stats.get(&file.path) else {
            if ignore_whitespace {
                continue;
            }
            return Err(format!("Missing diff statistics for {}", file.path));
        };
        let code = file.code;
        drafts.push(Draft {
            path: file.path,
            old_path: file.old_path,
            is_new: code == 'A',
            is_deleted: code == 'D',
            additions: stat.additions,
            deletions: stat.deletions,
            binary: stat.binary,
            untracked: false,
            oversized: false,
        });
    }
    Ok(drafts)
}

fn untracked(cwd: &Path) -> Result<Vec<Draft>, String> {
    let listed = git_stdout(
        cwd,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        LIST_MAX,
        false,
    )?;
    let mut drafts = Vec::new();
    for path in listed.split('\0').filter(|path| !path.is_empty()) {
        let absolute = cwd.join(path);
        let Ok(meta) = std::fs::symlink_metadata(&absolute) else {
            continue;
        };
        if !meta.file_type().is_file() && !meta.file_type().is_symlink() {
            continue;
        }
        let kind = meta.file_type();
        let (binary, additions, oversized) = if kind.is_symlink() {
            let text = std::fs::read_link(&absolute)
                .map(|target| target.to_string_lossy().into_owned())
                .unwrap_or_default();
            (false, line_count(text.as_bytes()), false)
        } else if meta.len() > PER_FILE_MAX as u64 {
            (false, 0, true)
        } else {
            let bytes = std::fs::read(&absolute).unwrap_or_default();
            let binary = likely_binary(&bytes[..bytes.len().min(SNIFF_BYTES)]);
            let additions = if binary { 0 } else { line_count(&bytes) };
            (binary, additions, false)
        };
        drafts.push(Draft {
            path: path.to_string(),
            old_path: None,
            is_new: true,
            is_deleted: false,
            additions,
            deletions: 0,
            binary,
            untracked: true,
            oversized,
        });
    }
    Ok(drafts)
}

struct Patch {
    text: String,
    truncated: bool,
}

fn tracked_patch(
    cwd: &Path,
    ends: &Ends,
    ignore_whitespace: bool,
    draft: &Draft,
) -> Result<Patch, String> {
    let mut args = tracked_args(ends, ignore_whitespace);
    args.push("--".into());
    if let Some(old) = &draft.old_path {
        args.push(old.clone());
    }
    args.push(draft.path.clone());
    read_patch(cwd, &args)
}

fn untracked_patch(cwd: &Path, path: &str) -> Result<Patch, String> {
    let absolute = cwd.join(path);
    if std::fs::symlink_metadata(&absolute)
        .is_ok_and(|meta| meta.is_file() && meta.len() > PER_FILE_MAX as u64)
    {
        return Ok(Patch {
            text: String::new(),
            truncated: true,
        });
    }
    let mut args = vec!["diff".into(), "--no-index".into()];
    args.extend(FORMAT.iter().map(|arg| (*arg).to_string()));
    args.push("--".into());
    args.push("/dev/null".into());
    args.push(path.to_string());
    read_patch(cwd, &args)
}

fn read_patch(cwd: &Path, args: &[String]) -> Result<Patch, String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = git::run_limited(
        cwd,
        &refs,
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
        Some(PER_FILE_MAX),
    )?;
    if output.truncated || output.stdout.len() > PER_FILE_MAX {
        return Ok(Patch {
            text: String::new(),
            truncated: true,
        });
    }
    match output.code {
        Some(0) | Some(1) => Ok(Patch {
            text: output.stdout,
            truncated: false,
        }),
        _ => Err(command_error(&output)),
    }
}

fn raw_args(ends: &Ends) -> Vec<String> {
    let mut args = tracked_args(ends, false);
    args.extend(["--raw".into(), "--no-abbrev".into(), "-z".into()]);
    args
}

fn numstat_args(ends: &Ends, ignore_whitespace: bool) -> Vec<String> {
    let mut args = tracked_args(ends, ignore_whitespace);
    args.extend(["--numstat".into(), "-z".into()]);
    args
}

fn tracked_args(ends: &Ends, ignore_whitespace: bool) -> Vec<String> {
    let mut args = vec!["diff".to_string()];
    args.extend(FORMAT.iter().map(|arg| (*arg).to_string()));
    args.push("-M".into());
    args.push(ends.base.clone());
    if let Some(head) = &ends.head {
        args.push(head.clone());
    }
    if ignore_whitespace {
        args.push("-w".into());
    }
    args
}

fn list_diff(cwd: &Path, args: &[String]) -> Result<String, String> {
    let text = git_stdout_owned(cwd, args, LIST_MAX, true)?;
    Ok(text)
}

fn git_stdout(cwd: &Path, args: &[&str], max: usize, diff: bool) -> Result<String, String> {
    let output = git::run_limited(cwd, args, READ_ONLY, git::DEFAULT_TIMEOUT, Some(max))?;
    finish_stdout(output, diff)
}

fn git_stdout_owned(cwd: &Path, args: &[String], max: usize, diff: bool) -> Result<String, String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    git_stdout(cwd, &refs, max, diff)
}

fn finish_stdout(output: git::Output, diff: bool) -> Result<String, String> {
    if output.truncated {
        return Err(LIST_TOO_LARGE.into());
    }
    match output.code {
        Some(0) => Ok(output.stdout),
        Some(1) if diff => Ok(output.stdout),
        _ => Err(command_error(&output)),
    }
}

fn command_error(output: &git::Output) -> String {
    let stderr = output.stderr.trim();
    if stderr.is_empty() {
        "git diff failed".into()
    } else {
        stderr.to_string()
    }
}

struct Stat {
    additions: u64,
    deletions: u64,
    binary: bool,
}

/// Paseo's `parseStats`. A rename's numstat is `added\tdeleted\t\0old\0new\0`;
/// the path kept is the new one.
fn parse_numstat(text: &str) -> HashMap<String, Stat> {
    let fields: Vec<&str> = text.split('\0').collect();
    let mut stats = HashMap::new();
    let mut index = 0;
    while index + 1 < fields.len() {
        let line = fields[index];
        let Some((tab, _)) = line.match_indices('\t').next() else {
            index += 1;
            continue;
        };
        let Some((second, _)) = line.match_indices('\t').nth(1) else {
            index += 1;
            continue;
        };
        let add = &line[..tab];
        let del = &line[tab + 1..second];
        let mut path = &line[second + 1..];
        if path.is_empty() {
            index += 2;
            if index < fields.len() {
                path = fields[index];
            }
        }
        stats.insert(
            path.to_string(),
            Stat {
                additions: add.parse().unwrap_or(0),
                deletions: del.parse().unwrap_or(0),
                binary: add == "-",
            },
        );
        index += 1;
    }
    stats
}

struct RawFile {
    path: String,
    old_path: Option<String>,
    code: char,
}

fn parse_raw(text: &str) -> Result<Vec<RawFile>, String> {
    let fields: Vec<&str> = text.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let header = fields[index];
        if header.is_empty() {
            break;
        }
        let code = header
            .split(' ')
            .nth(4)
            .and_then(|part| part.chars().next())
            .ok_or_else(|| format!("Bad diff record: {header}"))?;
        index += 1;
        if index >= fields.len() {
            break;
        }
        let first = fields[index].to_string();
        let (path, old_path) = if code == 'R' || code == 'C' {
            index += 1;
            if index >= fields.len() {
                break;
            }
            (fields[index].to_string(), Some(first))
        } else {
            (first, None)
        };
        files.push(RawFile {
            path,
            old_path,
            code,
        });
        index += 1;
    }
    Ok(files)
}

struct Hunk {
    old_start: u64,
    old_count: u64,
    new_start: u64,
    new_count: u64,
    lines: Vec<(&'static str, String)>,
}

/// Paseo's `parseSectionBody`: counts come from numstat, not from here. The
/// header line is the `@@ … @@` span, without a trailing function name.
fn parse_hunks(text: &str) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let mut current: Option<Hunk> = None;
    for line in text.split('\n') {
        if let Some(hunk) = parse_hunk_header(line) {
            if let Some(done) = current.take() {
                hunks.push(done);
            }
            current = Some(hunk);
            continue;
        }
        let Some(hunk) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix('+') {
            hunk.lines.push(("add", rest.to_string()));
        } else if let Some(rest) = line.strip_prefix('-') {
            hunk.lines.push(("remove", rest.to_string()));
        } else if let Some(rest) = line.strip_prefix(' ') {
            hunk.lines.push(("context", rest.to_string()));
        } else if !line.is_empty() && !line.starts_with('\\') {
            hunk.lines.push(("context", line.to_string()));
        }
    }
    if let Some(done) = current {
        hunks.push(done);
    }
    hunks
}

fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let (old_start, old_count) = split_count(old)?;
    let (new_start, new_count) = split_count(new)?;
    Some(Hunk {
        old_start,
        old_count,
        new_start,
        new_count,
        lines: vec![("header", format!("@@ -{old} +{new} @@"))],
    })
}

fn split_count(text: &str) -> Option<(u64, u64)> {
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

fn line_count(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn likely_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut suspicious = 0usize;
    for &byte in bytes {
        if byte == 0 {
            return true;
        }
        if byte < 7 || (byte > 14 && byte < 32) || byte == 127 {
            suspicious += 1;
        }
    }
    suspicious * 10 > bytes.len() * 3
}

fn file_json(draft: &Draft, status: &str, hunks: Vec<Value>) -> Value {
    let mut file = serde_json::Map::new();
    file.insert("path".into(), draft.path.clone().into());
    if let Some(old) = &draft.old_path {
        file.insert("oldPath".into(), old.clone().into());
    }
    file.insert("isNew".into(), draft.is_new.into());
    file.insert("isDeleted".into(), draft.is_deleted.into());
    file.insert("additions".into(), draft.additions.into());
    file.insert("deletions".into(), draft.deletions.into());
    file.insert("hunks".into(), Value::Array(hunks));
    file.insert("status".into(), status.into());
    Value::Object(file)
}

fn hunks_json(hunks: &[Hunk]) -> Vec<Value> {
    hunks
        .iter()
        .map(|hunk| {
            json!({
                "oldStart": hunk.old_start,
                "oldCount": hunk.old_count,
                "newStart": hunk.new_start,
                "newCount": hunk.new_count,
                "lines": hunk.lines.iter().map(|(kind, content)| json!({
                    "type": kind,
                    "content": content,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_keeps_the_new_path_of_a_rename() {
        let stats = parse_numstat("0\t0\t\0original.txt\0renamed.txt\0");
        let stat = stats.get("renamed.txt").expect("new path");
        assert_eq!(stat.additions, 0);
        assert_eq!(stat.deletions, 0);
        assert!(!stat.binary);
        assert!(!stats.contains_key("original.txt"));
        let edited = parse_numstat("1\t2\tedited.txt\0");
        assert_eq!(edited["edited.txt"].additions, 1);
        assert_eq!(edited["edited.txt"].deletions, 2);
        assert!(parse_numstat("-\t-\tpicture.bin\0")["picture.bin"].binary);
    }

    #[test]
    fn raw_records_a_rename_as_two_paths() {
        let text = ":100644 100644 aaa bbb R100\0original.txt\0renamed.txt\0";
        let files = parse_raw(text).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "renamed.txt");
        assert_eq!(files[0].old_path.as_deref(), Some("original.txt"));
        assert_eq!(files[0].code, 'R');
    }

    #[test]
    fn a_new_file_hunk_matches_paseos_parser() {
        let patch = "\
diff --git a/greeting.txt b/greeting.txt
new file mode 100644
index 0000000..ce01362
--- /dev/null
+++ b/greeting.txt
@@ -0,0 +1 @@
+hello
";
        let hunks = parse_hunks(patch);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_start, 0);
        assert_eq!(hunks[0].old_count, 0);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].new_count, 1);
        assert_eq!(hunks[0].lines[0], ("header", "@@ -0,0 +1 @@".into()));
        assert_eq!(hunks[0].lines[1], ("add", "hello".into()));
    }

    #[test]
    fn a_snapshot_over_the_frame_budget_is_too_large() {
        let fat = "x".repeat(64);
        let files = vec![json!({"path": fat, "hunks": []}); 3];
        assert!(exceeds_structured(&files, 100));
        assert!(!exceeds_structured(&files, STRUCTURED_MAX));
    }

    #[test]
    fn a_directory_that_is_not_a_repository_is_an_error() {
        let dir = std::env::temp_dir().join(format!("burrow-diff-plain-{}", ids::agent_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let snapshot = compute(
            &dir,
            &Compare {
                mode: Mode::Uncommitted,
                base_ref: None,
                ignore_whitespace: false,
            },
        );
        assert!(!snapshot.watch);
        assert!(snapshot.files.is_empty());
        assert_eq!(snapshot.error.unwrap().message, NOT_GIT);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unborn_repository_lists_an_untracked_file() {
        // Mirrors checkout-git.test.ts "returns untracked files in an uncommitted
        // diff before the first commit".
        let dir = std::env::temp_dir().join(format!("burrow-diff-unborn-{}", ids::agent_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q", "-b", "main"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(dir.join("greeting.txt"), "hello\n").unwrap();
        let snapshot = compute(
            &dir,
            &Compare {
                mode: Mode::Uncommitted,
                base_ref: None,
                ignore_whitespace: false,
            },
        );
        assert!(
            snapshot.error.is_none(),
            "{:?}",
            snapshot.error.map(|e| e.message)
        );
        assert_eq!(snapshot.files.len(), 1);
        let file = &snapshot.files[0];
        assert_eq!(file["path"], "greeting.txt");
        assert_eq!(file["isNew"], true);
        assert_eq!(file["isDeleted"], false);
        assert_eq!(file["additions"], 1);
        assert_eq!(file["deletions"], 0);
        assert_eq!(file["status"], "ok");
        assert_eq!(file["hunks"][0]["oldStart"], 0);
        assert_eq!(file["hunks"][0]["lines"][1]["content"], "hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
