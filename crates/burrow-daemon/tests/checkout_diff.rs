//! Working-tree diffs through `paseo-client`, on scratch repositories.
//!
//! Mirrors Paseo 0.18.1:
//! - `packages/server/src/utils/checkout-git.test.ts`: "returns untracked files
//!   in an uncommitted diff before the first commit" (the unit test in
//!   `checkout_diff`), "includes both paths for a staged rename in structured
//!   diffs", "compares all changes as one net patch including untracked
//!   files", "does not include dirty working tree changes in base mode",
//!   "shows committed branch changes without dirty working tree changes in
//!   base mode".
//! - `packages/server/src/server/daemon-e2e/checkout-diff-subscription.e2e.test.ts`:
//!   "pushes file-level checkout diff updates with deterministic path order".
//! - `packages/server/src/server/daemon-e2e/checkout-diff-content.e2e.test.ts`:
//!   "All changes subscriptions refresh on file edits and commits".
//! - `packages/server/src/server/session/checkout/checkout-session.test.ts`:
//!   "opens a subscription, streams updates tagged with the id, and tears
//!   down on unsubscribe".

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use burrow_daemon::git::canonical;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_provider::echo::EchoProvider;
use paseo_client::{Client, ConnState, Error, Event, EventReceiver};
use serde_json::{Value, json};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(20);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "burrow-checkout-diff-{name}-{}",
        burrow_daemon::ids::agent_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    canonical(&dir)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn empty_gitconfig() -> &'static Path {
    static EMPTY: OnceLock<PathBuf> = OnceLock::new();
    EMPTY.get_or_init(|| {
        let path = std::env::temp_dir().join(format!(
            "burrow-checkout-diff-gitconfig-{}",
            std::process::id()
        ));
        std::fs::write(&path, "").unwrap();
        path
    })
}

/// Runs git for a fixture, away from the user's own git configuration.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Burrow Test",
            "-c",
            "user.email=burrow@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init(name: &str) -> PathBuf {
    let repo = scratch(name);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["config", "diff.renames", "true"]);
    repo
}

fn write(repo: &Path, name: &str, body: &str) {
    std::fs::write(repo.join(name), body).unwrap();
}

fn commit(repo: &Path, message: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", message]);
}

struct Side {
    running: Running,
    daemon: Arc<Daemon>,
    client: Client,
    events: EventReceiver,
}

impl Side {
    async fn connect() -> Self {
        let mut config = Config::ephemeral();
        config.home = Some(scratch("home"));
        let daemon = Daemon::open(config).unwrap();
        daemon.agents.register(Arc::new(EchoProvider::default()));
        let running = start(daemon.clone()).await.unwrap();
        let client = Client::connect(paseo_client::Config::new(
            running.local_addr.to_string(),
            paseo_client::generate_client_id(),
        ));
        let events = client.events();
        timeout(WAIT, async {
            loop {
                if let Event::State(ConnState::Connected(info)) = events.recv().await.unwrap() {
                    assert!(info.has("checkoutDiffAll"), "{info:?}");
                    return;
                }
            }
        })
        .await
        .expect("connected");
        Self {
            running,
            daemon,
            client,
            events,
        }
    }

    async fn request(&self, message: Value) -> Value {
        self.client.request(message).await.expect("request")
    }

    async fn subscribe(&self, cwd: &Path, mode: &str, base: Option<&str>) -> Value {
        let mut compare = json!({"mode": mode});
        if let Some(base) = base {
            compare["baseRef"] = base.into();
        }
        self.request(json!({
            "type": "subscribe_checkout_diff_request",
            "cwd": text(cwd),
            "compare": compare,
        }))
        .await
    }

    async fn until_update(&self, id: &str) -> Value {
        let id = id.to_string();
        timeout(WAIT, async {
            loop {
                if let Event::Message(message) = self.events.recv().await.unwrap()
                    && message["type"] == "checkout_diff_update"
                    && message["payload"]["subscriptionId"] == id
                {
                    return message;
                }
            }
        })
        .await
        .expect("checkout_diff_update")
    }
}

fn file<'a>(files: &'a Value, path: &str) -> &'a Value {
    files
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == path)
        .unwrap_or_else(|| panic!("no {path} in {files}"))
}

fn line(file: &Value, hunk: usize, index: usize) -> (String, String) {
    let line = &file["hunks"][hunk]["lines"][index];
    (
        line["type"].as_str().unwrap().to_string(),
        line["content"].as_str().unwrap().to_string(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_tree_and_a_mixed_one_match_paseos_file_shapes() {
    let side = Side::connect().await;
    let clean = init("clean");
    write(&clean, "readme.txt", "alpha\n");
    commit(&clean, "first");

    let empty = side.subscribe(&clean, "uncommitted", None).await;
    assert!(empty["error"].is_null(), "{empty}");
    assert_eq!(empty["files"], json!([]));
    assert!(empty["subscriptionId"].is_string());
    assert_eq!(empty["cwd"], text(&clean));
    assert!(empty.get("diffTooLarge").is_none(), "{empty}");
    side.client.send(json!({
        "type": "unsubscribe_checkout_diff_request",
        "subscriptionId": empty["subscriptionId"],
    }));

    let repo = init("mixed");
    write(&repo, "readme.txt", "alpha\nbeta\n");
    write(&repo, "gone.txt", "gone\n");
    write(&repo, "original.txt", "same\n");
    commit(&repo, "first");
    write(&repo, "readme.txt", "alpha\nchanged\n");
    std::fs::remove_file(repo.join("gone.txt")).unwrap();
    git(&repo, &["mv", "original.txt", "renamed.txt"]);
    write(&repo, "greeting.txt", "hello\n");
    std::fs::write(repo.join("picture.bin"), b"pic\0bin").unwrap();

    let diff = side.subscribe(&repo, "uncommitted", None).await;
    assert!(diff["error"].is_null(), "{diff}");
    let paths: Vec<&str> = diff["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "gone.txt",
            "greeting.txt",
            "picture.bin",
            "readme.txt",
            "renamed.txt"
        ]
    );

    let gone = file(&diff["files"], "gone.txt");
    assert_eq!(gone["isDeleted"], true);
    assert_eq!(gone["isNew"], false);
    assert_eq!(gone["additions"], 0);
    assert_eq!(gone["deletions"], 1);
    assert_eq!(gone["status"], "ok");
    assert!(gone.get("oldPath").is_none());
    assert_eq!(gone["hunks"][0]["oldStart"], 1);
    assert_eq!(gone["hunks"][0]["newCount"], 0);
    assert_eq!(line(gone, 0, 0), ("header".into(), "@@ -1 +0,0 @@".into()));
    assert_eq!(line(gone, 0, 1), ("remove".into(), "gone".into()));

    let greeting = file(&diff["files"], "greeting.txt");
    assert_eq!(greeting["isNew"], true);
    assert_eq!(greeting["additions"], 1);
    assert_eq!(greeting["deletions"], 0);
    assert_eq!(greeting["status"], "ok");
    assert_eq!(greeting["hunks"][0]["oldStart"], 0);
    assert_eq!(greeting["hunks"][0]["newStart"], 1);
    assert_eq!(
        line(greeting, 0, 0),
        ("header".into(), "@@ -0,0 +1 @@".into())
    );
    assert_eq!(line(greeting, 0, 1), ("add".into(), "hello".into()));
    assert!(greeting.get("tokens").is_none());

    let picture = file(&diff["files"], "picture.bin");
    assert_eq!(picture["status"], "binary");
    assert_eq!(picture["isNew"], true);
    assert_eq!(picture["additions"], 0);
    assert_eq!(picture["hunks"], json!([]));

    let readme = file(&diff["files"], "readme.txt");
    assert_eq!(readme["isNew"], false);
    assert_eq!(readme["isDeleted"], false);
    assert_eq!(readme["additions"], 1);
    assert_eq!(readme["deletions"], 1);
    assert_eq!(readme["status"], "ok");
    assert_eq!(
        line(readme, 0, 0),
        ("header".into(), "@@ -1,2 +1,2 @@".into())
    );
    assert_eq!(line(readme, 0, 1), ("context".into(), "alpha".into()));
    assert_eq!(line(readme, 0, 2), ("remove".into(), "beta".into()));
    assert_eq!(line(readme, 0, 3), ("add".into(), "changed".into()));

    let renamed = file(&diff["files"], "renamed.txt");
    assert_eq!(renamed["oldPath"], "original.txt");
    assert_eq!(renamed["isNew"], false);
    assert_eq!(renamed["isDeleted"], false);
    assert_eq!(renamed["additions"], 0);
    assert_eq!(renamed["deletions"], 0);
    assert_eq!(renamed["hunks"], json!([]));
    assert_eq!(renamed["status"], "ok");

    drop(side.running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_arrives_and_unsubscribe_and_close_stop_the_updates() {
    let side = Side::connect().await;
    let repo = init("live");
    write(&repo, "notes.txt", "one\n");
    commit(&repo, "first");

    let first = side.subscribe(&repo, "uncommitted", None).await;
    assert_eq!(first["files"], json!([]), "{first}");
    let id = first["subscriptionId"].as_str().unwrap().to_string();

    write(&repo, "notes.txt", "two\n");
    let update = side.until_update(&id).await;
    assert!(update["payload"].get("requestId").is_none(), "{update}");
    assert_eq!(update["payload"]["subscriptionId"], id);
    assert_eq!(
        line(file(&update["payload"]["files"], "notes.txt"), 0, 2).1,
        "two"
    );

    side.client.send(json!({
        "type": "unsubscribe_checkout_diff_request",
        "subscriptionId": id,
    }));
    timeout(WAIT, async {
        loop {
            if side.daemon.diffs.live() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("unsubscribe ends the subscription");

    write(&repo, "notes.txt", "should-not-appear-after-unsubscribe\n");
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    while let Some(left) = deadline.checked_duration_since(tokio::time::Instant::now()) {
        match timeout(left, side.events.recv()).await {
            Ok(Ok(Event::Message(message))) => {
                assert!(
                    !message
                        .to_string()
                        .contains("should-not-appear-after-unsubscribe"),
                    "{message}"
                );
            }
            _ => break,
        }
    }

    let again = side.subscribe(&repo, "uncommitted", None).await;
    assert_eq!(again["files"][0]["path"], "notes.txt");
    drop(side.client);
    drop(side.events);
    timeout(WAIT, async {
        loop {
            if side.daemon.diffs.live() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("closing the socket ends the subscription");
    drop(side.running);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_changes_base_and_uncommitted_are_different_diffs() {
    let side = Side::connect().await;
    let repo = init("modes");
    write(&repo, "file.txt", "hello\n");
    commit(&repo, "first");
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    write(&repo, "file.txt", "committed\n");
    commit(&repo, "second");
    write(&repo, "file.txt", "working\n");
    write(&repo, "extra.txt", "untracked\n");

    let status = side
        .request(json!({"type": "checkout_status_request", "cwd": text(&repo)}))
        .await;
    assert_eq!(status["baseRef"], "main", "{status}");
    assert!(status["baseRefExact"].is_null(), "{status}");

    let pending = side.subscribe(&repo, "uncommitted", None).await;
    assert!(pending["error"].is_null(), "{pending}");
    assert_eq!(
        line(file(&pending["files"], "file.txt"), 0, 1).1,
        "committed"
    );
    assert_eq!(line(file(&pending["files"], "file.txt"), 0, 2).1, "working");
    assert_eq!(file(&pending["files"], "extra.txt")["isNew"], true);

    let all = side.subscribe(&repo, "all", Some("main")).await;
    assert!(all["error"].is_null(), "{all}");
    let net = file(&all["files"], "file.txt");
    assert_eq!(line(net, 0, 1).1, "hello");
    assert_eq!(line(net, 0, 2).1, "working");
    assert!(!net.to_string().contains("committed"), "{net}");
    assert_eq!(file(&all["files"], "extra.txt")["isNew"], true);

    let base = side.subscribe(&repo, "base", Some("main")).await;
    assert!(base["error"].is_null(), "{base}");
    assert_eq!(base["files"].as_array().unwrap().len(), 1);
    let committed = file(&base["files"], "file.txt");
    assert_eq!(line(committed, 0, 1).1, "hello");
    assert_eq!(line(committed, 0, 2).1, "committed");
    assert!(!committed.to_string().contains("working"));
    assert!(file_missing(&base["files"], "extra.txt"));

    let missing = side.subscribe(&repo, "all", Some("no-such-branch")).await;
    assert_eq!(missing["files"], json!([]));
    assert_eq!(missing["error"]["code"], "UNKNOWN");
    assert_eq!(
        missing["error"]["message"],
        "Base ref not found: no-such-branch"
    );
    drop(side.running);
}

fn file_missing(files: &Value, path: &str) -> bool {
    files
        .as_array()
        .unwrap()
        .iter()
        .all(|file| file["path"] != path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_directory_errors_and_a_client_chosen_id_is_refused() {
    let side = Side::connect().await;
    let plain = scratch("plain");
    let payload = side.subscribe(&plain, "uncommitted", None).await;
    assert_eq!(payload["files"], json!([]));
    assert_eq!(payload["error"]["code"], "UNKNOWN");
    assert_eq!(payload["error"]["message"], "Not a git repository");
    assert_eq!(payload["cwd"], text(&plain));

    let repo = init("owned");
    let error = side
        .client
        .request(json!({
            "type": "subscribe_checkout_diff_request",
            "cwd": text(&repo),
            "compare": {"mode": "uncommitted"},
            "subscriptionId": "sub_from_the_client",
        }))
        .await
        .unwrap_err();
    match error {
        Error::Rpc { code, message } => {
            assert_eq!(code.as_deref(), Some("handler_error"));
            assert_eq!(
                message,
                "Request failed: Subscription IDs are assigned by the host"
            );
        }
        other => panic!("{other}"),
    }
    drop(side.running);
}
