//! Adding projects and making workspaces, git worktrees included, through
//! `paseo-client`, on real scratch git repositories: the shapes Paseo 0.12
//! answers with, where the worktrees land, their setup scripts, the starting
//! branches and the folder search, archiving, and a restart. Agents are the
//! echo provider's; nothing reaches a network or a model.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::git::canonical;
use burrow_daemon::{Config, Daemon, Running, start};
use burrow_provider::echo::EchoProvider;
use paseo_client::{Client, ConnState, Event};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(20);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "burrow-workspaces-{name}-{}",
        burrow_daemon::ids::agent_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    canonical(&dir)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Runs git for a fixture, away from the user's own git configuration.
fn git(dir: &Path, args: &[&str]) -> String {
    let empty = std::env::temp_dir().join("burrow-workspaces-gitconfig");
    if !empty.exists() {
        std::fs::write(&empty, "").unwrap();
    }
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
        .env("GIT_CONFIG_GLOBAL", &empty)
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

/// A repository on `main` with one commit, a `feature` branch, and a
/// `paseo.json` whose setup prints the worktree's branch.
fn repository(name: &str) -> PathBuf {
    let repo = scratch(name);
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    std::fs::create_dir_all(repo.join("app")).unwrap();
    std::fs::write(repo.join("app").join("main.txt"), "app\n").unwrap();
    std::fs::write(
        repo.join("paseo.json"),
        r#"{"worktree": {"setup": ["git branch --show-current"]}}"#,
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    git(&repo, &["branch", "feature"]);
    repo
}

struct Harness {
    running: Running,
    daemon: Arc<Daemon>,
    client: Client,
    /// What the daemon pushed, taken off the client's queue as it comes: a
    /// client whose queue is full stops reading replies too, and a test that
    /// makes many worktrees between its waits would fill it.
    pushed: Mutex<mpsc::UnboundedReceiver<Value>>,
}

async fn harness(home: &Path, server_id: &str) -> Harness {
    let mut config = Config::ephemeral();
    config.home = Some(home.to_path_buf());
    config.server_id = server_id.into();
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
                for feature in [
                    "projectAdd",
                    "stableProjectIdentity",
                    "projectCreateDirectory",
                    "workspaceMultiplicity",
                    "projectSuggestions",
                ] {
                    assert!(info.has(feature), "{feature}");
                }
                return;
            }
        }
    })
    .await
    .expect("connected");
    let (tx, pushed) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            if let Event::Message(message) = event
                && tx.send(message).is_err()
            {
                break;
            }
        }
    });
    let harness = Harness {
        running,
        daemon,
        client,
        pushed: Mutex::new(pushed),
    };
    harness
        .request(json!({"type": "session.events.set_subscription.request",
            "events": ["project.update", "workspace_setup_progress"]}))
        .await;
    harness
        .request(
            json!({"type": "fetch_workspaces_request", "includeBackground": true,
            "subscribe": {}}),
        )
        .await;
    harness
}

impl Harness {
    async fn request(&self, message: Value) -> Value {
        self.client.request(message).await.expect("request")
    }

    /// Pushed messages up to and including the first that matches.
    async fn until(&self, what: &str, matches: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        let mut pushed = self.pushed.lock().await;
        timeout(WAIT, async {
            loop {
                let message = pushed.recv().await.expect("the client is open");
                let hit = matches(&message);
                seen.push(message);
                if hit {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {what} within {WAIT:?}; saw {seen:#?}"));
        seen
    }

    async fn add_project(&self, cwd: &Path) -> Value {
        let reply = self
            .request(json!({"type": "project.add.request", "cwd": text(cwd)}))
            .await;
        assert!(reply["error"].is_null(), "{reply}");
        reply["project"].clone()
    }

    async fn create(&self, message: Value) -> Value {
        let mut message = message;
        message["type"] = "workspace.create.request".into();
        self.request(message).await
    }

    async fn stop(self) {
        drop(self.client);
        self.running.shutdown().await;
        self.daemon.close().unwrap();
    }
}

fn worktrees_root(home: &Path) -> PathBuf {
    canonical(&home.join("worktrees"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_are_added_with_paseos_keys() {
    let home = scratch("home");
    let server_id = burrow_daemon::ids::server_id();
    let h = harness(&home, &server_id).await;
    let repo = repository("repo");
    let plain = scratch("plain");

    let project = h.add_project(&repo).await;
    assert_eq!(project["projectKind"], "git");
    assert_eq!(project["projectRootPath"], text(&repo));
    assert_eq!(
        project["projectDisplayName"],
        repo.file_name().unwrap().to_str().unwrap()
    );
    // No remote: the key is the folder on this host.
    assert_eq!(
        project["projectKey"],
        format!("host:{server_id}:{}", text(&repo))
    );
    assert!(project["projectId"].as_str().unwrap().starts_with("prj_"));
    let pushed = h
        .until("project.update", |m| {
            m["type"] == "project.update"
                && m["payload"]["project"]["projectId"] == project["projectId"]
        })
        .await;
    assert_eq!(pushed.last().unwrap()["payload"]["kind"], "upsert");

    let other = h.add_project(&plain).await;
    assert_eq!(other["projectKind"], "non_git");
    // Adding it again answers the same project.
    let again = h.add_project(&repo).await;
    assert_eq!(again["projectId"], project["projectId"]);

    // A remote makes the key the remote's, as on every other host.
    git(
        &repo,
        &["remote", "add", "origin", "git@github.com:Example/Shop.git"],
    );
    let keyed = h.add_project(&repo).await;
    assert_eq!(keyed["projectId"], project["projectId"]);
    assert_eq!(keyed["projectKey"], "remote:github.com/example/shop");

    let missing = h
        .request(json!({"type": "project.add.request", "cwd": text(&plain.join("gone"))}))
        .await;
    assert!(missing["project"].is_null());
    assert_eq!(missing["errorCode"], "directory_not_found");
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .starts_with("Directory not found: ")
    );

    // Projects without a workspace are listed, and are the empty ones.
    let listed = h.request(json!({"type": "project.list.request"})).await;
    assert_eq!(listed["projects"].as_array().unwrap().len(), 2);
    let workspaces = h.request(json!({"type": "fetch_workspaces_request"})).await;
    assert_eq!(workspaces["emptyProjects"].as_array().unwrap().len(), 2);

    // A new folder, made and registered.
    let made = h
        .request(json!({"type": "project.create_directory.request",
            "parentPath": text(&plain), "name": "fresh"}))
        .await;
    assert!(made["error"].is_null(), "{made}");
    assert_eq!(made["directoryPath"], text(&plain.join("fresh")));
    assert_eq!(made["project"]["projectKind"], "non_git");
    let taken = h
        .request(json!({"type": "project.create_directory.request",
            "parentPath": text(&plain), "name": "fresh"}))
        .await;
    assert_eq!(taken["errorCode"], "directory_exists");
    let bad = h
        .request(json!({"type": "project.create_directory.request",
            "parentPath": text(&plain), "name": "a/b"}))
        .await;
    assert_eq!(bad["errorCode"], "invalid_name");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Paseo's CLI finds the workspace of `paseo run --workspace <id>`, and of
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_renamed_and_goes_back_to_its_own_name() {
    let home = scratch("home");
    let folder = scratch("renamed");
    let h = harness(&home, "srv_rename").await;
    let made = h
        .create(json!({"source": {"kind": "directory", "path": text(&folder)}}))
        .await;
    let id = made["workspace"]["id"].as_str().unwrap().to_string();
    let derived = made["workspace"]["name"].clone();
    let rename = |title: Value| {
        h.request(
            json!({"type": "workspace.title.set.request", "workspaceId": id,
                         "title": title}),
        )
    };

    let renamed = rename(json!("  Payments work  ")).await;
    assert_eq!(renamed["accepted"], true, "{renamed}");
    assert_eq!(renamed["title"], "Payments work");
    assert!(renamed["error"].is_null());
    h.until("the new name", |m| {
        m["type"] == "workspace_update"
            && m["payload"]["workspace"]["id"] == id.as_str()
            && m["payload"]["workspace"]["name"] == "Payments work"
    })
    .await;

    let cleared = rename(json!("   ")).await;
    assert_eq!(cleared["accepted"], true, "{cleared}");
    assert!(cleared["title"].is_null());
    h.until("its own name", |m| {
        m["type"] == "workspace_update"
            && m["payload"]["workspace"]["id"] == id.as_str()
            && m["payload"]["workspace"]["name"] == derived
    })
    .await;

    rename(json!("Kept")).await;
    let missing = h
        .request(json!({"type": "workspace.title.set.request",
                        "workspaceId": "wks_0000000000000000", "title": "X"}))
        .await;
    assert_eq!(missing["accepted"], false);
    assert_eq!(missing["error"], "Workspace not found");
    h.stop().await;
    let saved = std::fs::read_to_string(home.join("workspaces.json")).unwrap();
    let _ = std::fs::remove_dir_all(&home);
    assert!(saved.contains("\"title\": \"Kept\""), "{saved}");
}

/// `PASEO_WORKSPACE_ID` in a terminal, by asking for workspaces matching the
/// id and taking the one that has it (`cli/src/commands/agent/run.ts`
/// `resolveExistingRunWorkspace`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_found_by_its_id_as_paseos_cli_asks() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let folder = scratch("plain");
    let source = json!({"kind": "directory", "path": text(&folder)});
    let plain = h.create(json!({"source": source, "title": "Plain"})).await;
    let hidden = h
        .create(json!({"source": source, "title": "Hidden", "background": true}))
        .await;
    let ids = |reply: &Value| -> Vec<String> {
        (reply["entries"].as_array().unwrap().iter())
            .map(|entry| entry["id"].as_str().unwrap().to_string())
            .collect()
    };
    let find = |query: &Value| {
        json!({"type": "fetch_workspaces_request", "filter": {"query": query},
               "page": {"limit": 200}})
    };
    for made in [&plain, &hidden] {
        assert!(made["error"].is_null(), "{made}");
        let id = &made["workspace"]["id"];
        assert_eq!(ids(&h.request(find(id)).await), [id.as_str().unwrap()]);
    }
    // By its folder too; a background workspace only by its id.
    let by_folder = h.request(find(&json!(text(&folder)))).await;
    assert_eq!(
        ids(&by_folder),
        [plain["workspace"]["id"].as_str().unwrap()]
    );
    assert!(ids(&h.request(find(&json!("no such"))).await).is_empty());
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// `checkout_status_request`, which Paseo's sidebar reads before archiving a
/// worktree workspace and refuses to archive past when it fails: a worktree
/// Burrow cut, with a commit not pushed anywhere and a file git does not
/// track, and a folder that is not a checkout at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_status_of_a_dirty_unpushed_worktree() {
    let home = scratch("checkout-status-home");
    let repo = repository("checkout-status");
    let h = harness(&home, "srv_checkout_status").await;
    let made = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo),
                                  "branchName": "topic/status"}}))
        .await;
    assert!(made["error"].is_null(), "{made}");
    let tree = PathBuf::from(made["workspace"]["workspaceDirectory"].as_str().unwrap());
    git(
        &tree,
        &["commit", "-q", "--allow-empty", "-m", "not pushed"],
    );
    std::fs::write(tree.join("untracked.txt"), "new").unwrap();

    let status = h
        .request(json!({"type": "checkout_status_request", "cwd": text(&tree)}))
        .await;
    assert_eq!(status["cwd"], text(&tree).as_str(), "{status}");
    assert_eq!(status["isGit"], true, "{status}");
    assert!(status["error"].is_null(), "{status}");
    assert_eq!(status["currentBranch"], "topic/status", "{status}");
    assert_eq!(
        status["isDirty"], true,
        "an untracked file counts: {status}"
    );
    assert_eq!(status["upstreamState"], "none", "never pushed: {status}");
    assert!(status["aheadOfOrigin"].is_null(), "{status}");
    assert!(status["upstreamRef"].is_null(), "{status}");
    assert_eq!(status["isPaseoOwnedWorktree"], true, "{status}");
    assert_eq!(status["baseRef"], "main", "{status}");
    assert_eq!(
        status["aheadBehind"],
        json!({"ahead": 1, "behind": 0}),
        "{status}"
    );
    assert!(status["mainRepoRoot"].is_string(), "{status}");

    let plain = scratch("checkout-status-plain");
    std::fs::create_dir_all(&plain).unwrap();
    let not_git = h
        .request(json!({"type": "checkout_status_request", "cwd": text(&plain)}))
        .await;
    assert_eq!(not_git["isGit"], false, "{not_git}");
    assert!(not_git["error"].is_null(), "{not_git}");
    assert!(not_git["isDirty"].is_null(), "{not_git}");
    assert_eq!(not_git["hasRemote"], false, "{not_git}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_are_made_for_folders_and_for_new_worktrees() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let repo = repository("repo");
    let project = h.add_project(&repo).await;
    let project_id = project["projectId"].as_str().unwrap();

    // A folder: never reused, named after its branch.
    let folder = h
        .create(json!({"idempotencyKey": "k-folder",
            "source": {"kind": "directory", "path": text(&repo), "projectId": project_id}}))
        .await;
    assert!(folder["error"].is_null(), "{folder}");
    assert_eq!(folder["setupTerminalId"], Value::Null);
    let workspace = &folder["workspace"];
    assert_eq!(workspace["workspaceKind"], "local_checkout");
    assert_eq!(workspace["name"], "main");
    assert_eq!(workspace["projectId"], project_id);
    assert!(workspace.get("worktreeSlug").is_none());
    let creation = &folder["creation"];
    assert_eq!(creation["phase"], "completed");
    assert_eq!(creation["revision"], 2);
    assert_eq!(creation["idempotencyKey"], "k-folder");
    assert_eq!(creation["agentId"], Value::Null);
    let twice = h
        .create(json!({"source": {"kind": "directory", "path": text(&repo)}}))
        .await;
    assert_ne!(twice["workspace"]["id"], workspace["id"]);
    assert_eq!(twice["workspace"]["projectId"], project_id);

    // A retry with the same key gets the same workspace; a different
    // request under that key is refused.
    let retried = h
        .create(json!({"idempotencyKey": "k-folder",
            "source": {"kind": "directory", "path": text(&repo), "projectId": project_id}}))
        .await;
    assert_eq!(retried["workspace"]["id"], workspace["id"]);
    let clashing = h
        .create(json!({"idempotencyKey": "k-folder", "title": "Other",
            "source": {"kind": "directory", "path": text(&repo)}}))
        .await;
    assert_eq!(clashing["error"], "workspace_request_key_conflict");

    // A worktree checking out an existing branch, from the project.
    let checkout = h
        .create(json!({"title": "Feature work",
            "source": {"kind": "worktree", "projectId": project_id, "action": "checkout",
                       "refName": "feature"}}))
        .await;
    assert!(checkout["error"].is_null(), "{checkout}");
    let ws = &checkout["workspace"];
    assert_eq!(ws["workspaceKind"], "worktree");
    assert_eq!(ws["projectId"], project_id);
    assert_eq!(ws["name"], "Feature work");
    assert_eq!(ws["title"], "Feature work");
    assert_eq!(ws["worktreeSlug"], "feature");
    assert_eq!(ws["gitRuntime"]["currentBranch"], "feature");
    assert_eq!(ws["gitRuntime"]["isPaseoOwnedWorktree"], true);
    let path = PathBuf::from(ws["workspaceDirectory"].as_str().unwrap());
    // `<home>/worktrees/<project hash>/<slug>`, git's own worktree.
    let folder_of = path.parent().unwrap();
    assert_eq!(folder_of.parent().unwrap(), worktrees_root(&home));
    let hash = folder_of.file_name().unwrap().to_str().unwrap();
    assert_eq!(hash.len(), 8);
    assert_eq!(git(&path, &["branch", "--show-current"]), "feature");
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("feature"));
    assert!(path.join(".git").is_file());
    let metadata = std::fs::read_to_string(
        PathBuf::from(git(&path, &["rev-parse", "--absolute-git-dir"]))
            .join("paseo")
            .join("worktree.json"),
    )
    .unwrap();
    assert!(metadata.contains("\"baseRefName\": \"main\""), "{metadata}");

    // Branching off a starting ref, with a branch name.
    let branched = h
        .create(
            json!({"source": {"kind": "worktree", "cwd": text(&repo), "refName": "feature",
                                  "branchName": "topic/login"}}),
        )
        .await;
    assert!(branched["error"].is_null(), "{branched}");
    let topic = PathBuf::from(
        branched["workspace"]["workspaceDirectory"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(git(&topic, &["branch", "--show-current"]), "topic/login");
    assert_eq!(branched["workspace"]["worktreeSlug"], "topic-login");
    assert_eq!(branched["workspace"]["name"], "topic/login");
    assert_eq!(
        git(&topic, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "feature"])
    );
    // A branch name that is taken: as in Paseo, a new branch named after the
    // slug, off the taken one, in a folder of its own.
    let again = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "branchName": "topic/login"}}))
        .await;
    assert!(again["error"].is_null(), "{again}");
    let second = PathBuf::from(again["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(&second, &["branch", "--show-current"]), "topic-login");
    assert_eq!(again["workspace"]["worktreeSlug"], "topic-login-1");
    assert_eq!(
        git(&second, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "topic/login"])
    );

    // Nothing named: a random two-word branch off the default branch.
    let unnamed = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo)}}))
        .await;
    assert!(unnamed["error"].is_null(), "{unnamed}");
    let slug = unnamed["workspace"]["worktreeSlug"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(slug.split('-').count(), 2, "{slug}");
    let unnamed_path = PathBuf::from(unnamed["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(git(&unnamed_path, &["branch", "--show-current"]), slug);

    // A folder inside the checkout maps to the same folder in the worktree.
    let nested = h
        .create(
            json!({"source": {"kind": "worktree", "cwd": text(&repo.join("app")),
                                  "branchName": "nested"}}),
        )
        .await;
    assert!(nested["error"].is_null(), "{nested}");
    let nested_dir = PathBuf::from(nested["workspace"]["workspaceDirectory"].as_str().unwrap());
    assert_eq!(nested_dir.file_name().unwrap(), "app");
    assert!(nested_dir.join("main.txt").is_file());

    // The setup script ran in the new worktree and was reported.
    let progress = h
        .until("workspace setup", |m| {
            m["type"] == "workspace_setup_progress"
                && m["payload"]["workspaceId"] == branched["workspace"]["id"]
                && m["payload"]["status"] == "completed"
        })
        .await;
    let ran = &progress.last().unwrap()["payload"]["detail"];
    assert_eq!(
        ran["commands"][0]["log"].as_str().unwrap().trim(),
        "topic/login"
    );
    assert_eq!(ran["commands"][0]["cwd"], text(&topic));
    let status = h
        .request(json!({"type": "workspace_setup_status_request",
            "workspaceId": branched["workspace"]["id"]}))
        .await;
    let snapshot = &status["snapshot"];
    assert_eq!(snapshot["status"], "completed");
    assert_eq!(snapshot["detail"]["type"], "worktree_setup");
    assert_eq!(snapshot["detail"]["branchName"], "topic/login");
    assert_eq!(snapshot["detail"]["commands"][0]["status"], "completed");
    assert!(
        snapshot["detail"]["log"]
            .as_str()
            .unwrap()
            .starts_with("==> [1/1] Running: git branch --show-current")
    );
    // Paseo 0.13's setup panel subscribes instead, and reads the status
    // off the workspace to know there is a setup to show.
    let watched = h
        .request(json!({"type": "workspace.setup.subscribe.request",
            "workspaceId": branched["workspace"]["id"]}))
        .await;
    assert!(watched["subscriptionId"].is_string(), "{watched}");
    assert_eq!(watched["snapshot"]["status"], "completed");
    let listed = h.request(json!({"type": "fetch_workspaces_request"})).await;
    let entry = |id: &Value| {
        (listed["entries"].as_array().unwrap().iter())
            .find(|w| w["id"] == *id)
            .cloned()
            .unwrap()
    };
    let with_setup = entry(&branched["workspace"]["id"]);
    assert_eq!(with_setup["setupStatus"], "completed", "{with_setup}");
    // Paseo 0.13's sort times: made now, and no prompt yet.
    assert!(with_setup["createdAt"].is_string(), "{with_setup}");
    assert!(with_setup["lastUserMessageAt"].is_null());

    // Burrow's worktrees of this repository.
    let listed = h
        .request(json!({"type": "paseo_worktree_list_request", "cwd": text(&repo)}))
        .await;
    assert!(listed["error"].is_null(), "{listed}");
    let mut branches: Vec<String> = (listed["worktrees"].as_array().unwrap().iter())
        .map(|w| w["branchName"].as_str().unwrap().to_string())
        .collect();
    branches.sort();
    let mut expected = vec![
        "feature".to_string(),
        "nested".into(),
        "topic/login".into(),
        "topic-login".into(),
        slug.clone(),
    ];
    expected.sort();
    assert_eq!(branches, expected);
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_workspace_starts_its_first_agent() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let repo = repository("repo");
    let project = h.add_project(&repo).await;

    // As crusteo's new-workspace form sends it.
    let reply = h
        .create(json!({"idempotencyKey": "k-agent", "subscribe": true,
            "source": {"kind": "worktree", "cwd": text(&repo), "projectId": project["projectId"]},
            "firstAgentContext": {"prompt": "Fix the login page"},
            "agent": {"config": {"provider": "echo", "cwd": text(&repo.join("app"))},
                      "initialPrompt": "Fix the login page", "clientMessageId": "m-1",
                      "labels": {}}}))
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    let workspace = &reply["workspace"];
    let agent = &reply["agent"];
    assert_eq!(agent["workspaceId"], workspace["id"]);
    // The prompt names the workspace; the agent, asked for in a folder of
    // the source, works in the workspace's directory, as in Paseo.
    assert_eq!(workspace["title"], "Fix the login page");
    let dir = PathBuf::from(workspace["workspaceDirectory"].as_str().unwrap());
    assert_eq!(agent["cwd"], text(&dir));
    assert_eq!(
        git(&dir, &["branch", "--show-current"]),
        workspace["worktreeSlug"]
    );
    let creation = &reply["creation"];
    assert_eq!(creation["phase"], "completed");
    assert_eq!(creation["revision"], 4);
    assert_eq!(creation["agentId"], agent["id"]);
    assert_eq!(creation["workspaceId"], workspace["id"]);
    // Each phase was pushed while it happened.
    let updates: Vec<Value> = (h
        .until("the completed creation", |m| {
            m["type"] == "workspace.create.update" && m["payload"]["phase"] == "completed"
        })
        .await
        .into_iter())
    .filter(|m| m["type"] == "workspace.create.update")
    .collect();
    let phases: Vec<&str> = updates
        .iter()
        .map(|u| u["payload"]["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        phases,
        [
            "accepted",
            "workspace_ready",
            "agent_ready",
            "prompt_started",
            "completed"
        ]
    );

    // An agent in a directory outside the source is refused, and the
    // workspace stays.
    let outside = scratch("outside");
    let refused = h
        .create(json!({"source": {"kind": "directory", "path": text(&repo)},
            "agent": {"config": {"provider": "echo", "cwd": text(&outside)}, "labels": {}}}))
        .await;
    assert_eq!(
        refused["error"],
        "Agent directory must be inside the workspace source"
    );
    assert_eq!(refused["creation"]["failedStage"], "agent");
    assert!(refused["workspace"]["id"].is_string());
    let background = h
        .create(json!({"source": {"kind": "directory", "path": text(&repo)},
            "agent": {"config": {"provider": "echo", "cwd": text(&repo)}, "labels": {},
                      "background": true}}))
        .await;
    assert_eq!(
        background["error"],
        "Configure background on the workspace, not its initial agent."
    );
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_made_with_git_options_get_worktrees() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let repo = repository("repo");
    h.add_project(&repo).await;

    let reply = h
        .request(json!({"type": "agent.create.request", "labels": {},
            "config": {"provider": "echo", "cwd": text(&repo)},
            "git": {"createWorktree": true, "createNewBranch": true,
                    "newBranchName": "Agent Branch", "baseBranch": "feature"}}))
        .await;
    assert!(reply["error"].is_null(), "{reply}");
    let agent = &reply["agent"];
    let cwd = PathBuf::from(agent["cwd"].as_str().unwrap());
    assert_eq!(git(&cwd, &["branch", "--show-current"]), "agent-branch");
    assert_eq!(
        git(&cwd, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "feature"])
    );
    let workspaces = h
        .request(json!({"type": "fetch_workspaces_request", "includeBackground": true}))
        .await;
    let workspace = (workspaces["entries"].as_array().unwrap().iter())
        .find(|w| w["id"] == agent["workspaceId"])
        .expect("its workspace")
        .clone();
    assert_eq!(workspace["workspaceKind"], "worktree");
    assert_eq!(workspace["worktreeSlug"], "agent-branch");

    // Its setup lands on its timeline.
    let id = agent["id"].as_str().unwrap();
    let mut setup = Value::Null;
    for _ in 0..200 {
        let tail = h
            .request(
                json!({"type": "fetch_agent_timeline_request", "agentId": id,
                "direction": "tail", "limit": 40}),
            )
            .await;
        if let Some(entry) = (tail["entries"].as_array().unwrap().iter())
            .find(|e| e["item"]["name"] == "paseo_worktree_setup")
        {
            setup = entry["item"].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(setup["status"], "completed", "{setup}");
    assert_eq!(setup["detail"]["branchName"], "agent-branch");

    // The newer target form, checking out a branch.
    git(&repo, &["branch", "release"]);
    let target = h
        .request(json!({"type": "agent.create.request", "labels": {},
            "config": {"provider": "echo", "cwd": text(&repo)},
            "worktree": {"mode": "checkout-branch", "branch": "release"}}))
        .await;
    assert!(target["error"].is_null(), "{target}");
    let cwd = PathBuf::from(target["agent"]["cwd"].as_str().unwrap());
    assert_eq!(git(&cwd, &["branch", "--show-current"]), "release");

    // A branch made in place, without a worktree.
    let plain = repository("inplace");
    let in_place = h
        .request(json!({"type": "agent.create.request", "labels": {},
            "config": {"provider": "echo", "cwd": text(&plain)},
            "git": {"createNewBranch": true, "newBranchName": "quick-fix"}}))
        .await;
    assert!(in_place["error"].is_null(), "{in_place}");
    assert_eq!(git(&plain, &["branch", "--show-current"]), "quick-fix");

    let both = h
        .request(json!({"type": "agent.create.request", "labels": {},
            "config": {"provider": "echo", "cwd": text(&repo)},
            "git": {"createWorktree": true},
            "worktree": {"mode": "checkout-branch", "branch": "release"}}))
        .await;
    assert_eq!(
        both["error"],
        "create_agent_request worktree cannot be combined with git options"
    );
    let pr = h
        .request(json!({"type": "agent.create.request", "labels": {},
            "config": {"provider": "echo", "cwd": text(&repo)},
            "worktree": {"mode": "checkout-pr", "prNumber": 7}}))
        .await;
    assert!(
        pr["error"].as_str().unwrap().contains("change request"),
        "{pr}"
    );
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_carry_paseos_messages() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let repo = repository("repo");
    let plain = scratch("plain");

    let not_git = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&plain)}}))
        .await;
    assert_eq!(
        not_git["error"],
        "Create worktree requires a git repository"
    );
    assert!(not_git["workspace"].is_null());
    assert_eq!(not_git["creation"]["phase"], "failed");
    assert_eq!(not_git["creation"]["failedStage"], "workspace");

    let missing = h
        .create(json!({"source": {"kind": "directory", "path": text(&plain.join("gone"))}}))
        .await;
    assert_eq!(missing["errorCode"], "directory_not_found");
    assert_eq!(missing["creation"]["outcomeUnknown"], false);

    let sourceless = h.create(json!({"source": {"kind": "worktree"}})).await;
    assert_eq!(sourceless["errorCode"], "source_required");
    assert_eq!(
        sourceless["error"],
        "cwd or projectId is required for a worktree-backed workspace"
    );

    let no_target = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "action": "checkout"}}))
        .await;
    assert_eq!(
        no_target["error"],
        "action \"checkout\" requires refName or checkoutSource"
    );

    let unknown = h
        .create(
            json!({"source": {"kind": "worktree", "cwd": text(&repo), "action": "checkout",
                                  "refName": "nope"}}),
        )
        .await;
    assert_eq!(unknown["error"], "Unknown branch: nope");

    let bad_base = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "refName": "nope"}}))
        .await;
    assert_eq!(bad_base["error"], "Base branch not found: nope");

    let project = h
        .create(json!({"source": {"kind": "worktree", "projectId": "prj_0000000000000000"}}))
        .await;
    assert_eq!(project["error"], "Project not found: prj_0000000000000000");

    let internal = h
        .create(json!({"internal": true, "source": {"kind": "directory", "path": text(&repo)}}))
        .await;
    assert_eq!(
        internal["error"],
        "Public internal workspaces were removed; use background workspace creation."
    );

    let bad_slug = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "worktreeSlug": "--"}}))
        .await;
    assert_eq!(
        bad_slug["error"],
        "Invalid worktree name: Branch name cannot be empty"
    );

    // Nothing was left behind by the refusals.
    let listed = h
        .request(json!({"type": "paseo_worktree_list_request", "cwd": text(&repo)}))
        .await;
    assert!(
        listed["worktrees"].as_array().unwrap().is_empty(),
        "{listed}"
    );
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forms_read_branches_and_folders() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    let repo = repository("repo");
    git(&repo, &["branch", "fix/login"]);

    let branches = h
        .request(json!({"type": "branch_suggestions_request", "cwd": text(&repo)}))
        .await;
    assert!(branches["error"].is_null(), "{branches}");
    let mut names: Vec<&str> = (branches["branches"].as_array().unwrap().iter())
        .map(|b| b.as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["feature", "fix/login", "main"]);
    let detail = &branches["branchDetails"][0];
    assert_eq!(detail["hasLocal"], true);
    assert_eq!(detail["hasRemote"], false);
    assert!(detail["committerDate"].as_i64().unwrap() > 0);
    let filtered = h
        .request(
            json!({"type": "branch_suggestions_request", "cwd": text(&repo),
            "query": "log"}),
        )
        .await;
    assert_eq!(filtered["branches"], json!(["fix/login"]));
    let not_git = h
        .request(json!({"type": "branch_suggestions_request", "cwd": text(&home)}))
        .await;
    assert!(
        not_git["error"]
            .as_str()
            .unwrap()
            .starts_with("Not a git repository")
    );

    let valid = h
        .request(
            json!({"type": "validate_branch_request", "cwd": text(&repo),
            "branchName": "feature"}),
        )
        .await;
    assert_eq!(
        (
            valid["exists"].clone(),
            valid["resolvedRef"].clone(),
            valid["isRemote"].clone()
        ),
        (json!(true), json!("feature"), json!(false))
    );
    let absent = h
        .request(
            json!({"type": "validate_branch_request", "cwd": text(&repo),
            "branchName": "nope"}),
        )
        .await;
    assert_eq!(absent["exists"], false);
    let unsafe_ref = h
        .request(
            json!({"type": "validate_branch_request", "cwd": text(&repo),
            "branchName": "a..b"}),
        )
        .await;
    assert_eq!(unsafe_ref["error"], "Invalid branch: a..b");

    // The folder search inside a workspace: relative, with ignored folders
    // left out.
    std::fs::create_dir_all(repo.join("app").join("screens")).unwrap();
    std::fs::create_dir_all(repo.join("generated").join("screens")).unwrap();
    std::fs::write(repo.join("generated").join("screens").join("a.txt"), "x").unwrap();
    std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
    let found = h
        .request(
            json!({"type": "directory_suggestions_request", "cwd": text(&repo),
            "query": "screens"}),
        )
        .await;
    assert!(found["error"].is_null(), "{found}");
    assert_eq!(found["directories"], json!(["app/screens"]));
    assert_eq!(
        found["entries"],
        json!([{"path": "app/screens", "kind": "directory"}])
    );
    let top = h
        .request(
            json!({"type": "directory_suggestions_request", "cwd": text(&repo),
            "query": "", "includeFiles": true}),
        )
        .await;
    let paths: Vec<&str> = (top["entries"].as_array().unwrap().iter())
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"app") && paths.contains(&"README.md"),
        "{paths:?}"
    );
    assert!(!paths.contains(&".gitignore"));
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspaces_survive_a_restart_and_archive_their_worktrees() {
    let home = scratch("home");
    let server_id = burrow_daemon::ids::server_id();
    let h = harness(&home, &server_id).await;
    let repo = repository("repo");
    let project = h.add_project(&repo).await;
    let made = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "branchName": "keep"}}))
        .await;
    assert!(made["error"].is_null(), "{made}");
    let gone = h
        .create(json!({"source": {"kind": "worktree", "cwd": text(&repo), "branchName": "drop"}}))
        .await;
    let gone_id = gone["workspace"]["id"].as_str().unwrap().to_string();
    let gone_dir = PathBuf::from(gone["workspace"]["workspaceDirectory"].as_str().unwrap());
    let agent = h
        .request(
            json!({"type": "agent.create.request", "labels": {}, "workspaceId": gone_id,
            "config": {"provider": "echo", "cwd": text(&gone_dir)}}),
        )
        .await;
    assert!(agent["error"].is_null(), "{agent}");
    let first = h.daemon.clone();
    h.stop().await;

    let h = harness(&home, &server_id).await;
    let listed = h
        .request(json!({"type": "fetch_workspaces_request", "includeBackground": true}))
        .await;
    let kept = (listed["entries"].as_array().unwrap().iter())
        .find(|w| w["id"] == made["workspace"]["id"])
        .expect("the worktree workspace is back")
        .clone();
    assert_eq!(kept["workspaceKind"], "worktree");
    assert_eq!(kept["worktreeSlug"], "keep");
    assert_eq!(kept["gitRuntime"]["isPaseoOwnedWorktree"], true);
    assert_eq!(kept["projectId"], project["projectId"]);
    let saved = std::fs::read_to_string(home.join("workspaces.json")).unwrap();
    assert!(
        saved.contains("\"baseBranch\": \"refs/heads/main\""),
        "{saved}"
    );
    let projects = h.request(json!({"type": "project.list.request"})).await;
    assert_eq!(projects["projects"][0]["projectKey"], project["projectKey"]);

    // Archiving takes it out of the directory, archives its agent and
    // removes its worktree; the branch stays.
    let archived = h
        .request(json!({"type": "archive_workspace_request", "workspaceId": gone_id}))
        .await;
    assert!(archived["error"].is_null(), "{archived}");
    assert!(archived["archivedAt"].is_string());
    h.until("the removal", |m| {
        m["type"] == "workspace_update"
            && m["payload"]["kind"] == "remove"
            && m["payload"]["id"] == gone_id.as_str()
    })
    .await;
    assert!(!gone_dir.exists());
    assert!(git(&repo, &["branch", "--list", "drop"]).contains("drop"));
    let fetched = h
        .request(json!({"type": "fetch_agent_request", "agentId": agent["agent"]["id"]}))
        .await;
    assert!(fetched["agent"]["archivedAt"].is_string(), "{fetched}");
    let again = h
        .request(json!({"type": "archive_workspace_request", "workspaceId": gone_id}))
        .await;
    assert_eq!(again["archivedAt"], archived["archivedAt"]);
    let unknown = h
        .request(
            json!({"type": "archive_workspace_request", "workspaceId": "wks_0000000000000000"}),
        )
        .await;
    assert_eq!(
        unknown["error"],
        "Workspace not found: wks_0000000000000000"
    );
    // The archive is on disk once the reply says so.
    let saved_archive = || {
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("workspaces.json")).unwrap())
                .unwrap();
        (saved.as_array().unwrap().iter())
            .find(|w| w["workspaceId"] == gone_id.as_str())
            .map(|w| w["archivedAt"].clone())
    };
    assert_eq!(saved_archive(), Some(archived["archivedAt"].clone()));
    // The first daemon closed, but a task it started (a worktree's setup
    // reporting late) can still change its store, which still lists the
    // workspace. None of that may be saved over the archive.
    first.apply(|store| {
        let mut record = store.workspaces.get(&gone_id).unwrap().clone();
        record.setup_status = Some("completed".into());
        ((), store.upsert_workspace(record))
    });
    assert!(first.flush().is_err(), "a closed daemon saves nothing");
    drop(first);
    h.stop().await;
    assert_eq!(saved_archive(), Some(archived["archivedAt"].clone()));

    // Archived stays archived.
    let h = harness(&home, &server_id).await;
    let listed = h
        .request(json!({"type": "fetch_workspaces_request", "includeBackground": true}))
        .await;
    assert!(!(listed["entries"].as_array().unwrap().iter()).any(|w| w["id"] == gone_id.as_str()));
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

impl Harness {
    async fn remove_project(&self, project_id: &str) -> Value {
        self.request(json!({"type": "project.remove.request", "projectId": project_id}))
            .await
    }

    async fn project_ids(&self) -> Vec<String> {
        let listed = self.request(json!({"type": "project.list.request"})).await;
        (listed["projects"].as_array().unwrap().iter())
            .map(|p| p["projectId"].as_str().unwrap().to_string())
            .collect()
    }
}

fn saved_projects(home: &Path) -> String {
    std::fs::read_to_string(home.join("projects.json")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_and_unknown_projects_are_removed() {
    let home = scratch("home");
    let h = harness(&home, &burrow_daemon::ids::server_id()).await;
    assert_eq!(h.daemon.server_info().features["projectRemove"], true);
    let plain = scratch("plain");
    let repo = repository("repo");
    let project = h.add_project(&plain).await;
    let id = project["projectId"].as_str().unwrap();
    let kept = h.add_project(&repo).await;

    let reply = h.remove_project(id).await;
    assert_eq!(
        reply,
        json!({"requestId": reply["requestId"], "projectId": id, "accepted": true,
               "removedWorkspaceIds": [], "error": null})
    );
    // With no workspace of its own, the removal names the project itself,
    // then event subscribers get `project.update`.
    let pushed = h
        .until("project.update remove", |m| {
            m["type"] == "project.update" && m["payload"]["kind"] == "remove"
        })
        .await;
    let removal = (pushed.iter())
        .find(|m| m["type"] == "workspace_update")
        .expect("a workspace_update removal");
    assert_eq!(removal["payload"]["kind"], "remove");
    assert_eq!(removal["payload"]["id"], id);
    assert_eq!(removal["payload"]["removedProjectId"], id);
    assert!(removal["payload"].get("seq").is_none());
    assert_eq!(pushed.last().unwrap()["payload"]["projectId"], id);
    assert!(pushed.last().unwrap()["payload"]["seq"].is_u64());

    assert_eq!(h.project_ids().await, [kept["projectId"].as_str().unwrap()]);
    let workspaces = h.request(json!({"type": "fetch_workspaces_request"})).await;
    assert_eq!(workspaces["emptyProjects"].as_array().unwrap().len(), 1);
    h.daemon.flush().unwrap();
    assert!(!saved_projects(&home).contains(id));
    // The folder is untouched, and adding it again makes a new project.
    assert!(plain.is_dir());
    let again = h.add_project(&plain).await;
    assert_ne!(again["projectId"], project["projectId"]);

    // An unknown id is accepted, with nothing removed, as in Paseo.
    let unknown = h.remove_project("prj_0000000000000000").await;
    assert_eq!(unknown["accepted"], true);
    assert_eq!(unknown["removedWorkspaceIds"], json!([]));
    assert!(unknown["error"].is_null());
    h.until("the unknown id's removal", |m| {
        m["type"] == "workspace_update"
            && m["payload"]["removedProjectId"] == "prj_0000000000000000"
    })
    .await;
    assert_eq!(h.project_ids().await.len(), 2);
    let malformed = h
        .client
        .request(json!({"type": "project.remove.request"}))
        .await;
    assert!(malformed.is_err(), "{malformed:?}");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_project_archives_its_workspaces_and_keeps_the_disk() {
    let home = scratch("home");
    let server_id = burrow_daemon::ids::server_id();
    let h = harness(&home, &server_id).await;
    let repo = repository("repo");
    let project = h.add_project(&repo).await;
    let project_id = project["projectId"].as_str().unwrap().to_string();

    // One worktree workspace archived before (its worktree removed then),
    // one still active with an agent, and the checkout's own workspace.
    let old = h
        .create(
            json!({"source": {"kind": "worktree", "projectId": project_id,
                                  "branchName": "old"}}),
        )
        .await;
    let old_id = old["workspace"]["id"].as_str().unwrap().to_string();
    let archived = h
        .request(json!({"type": "archive_workspace_request", "workspaceId": old_id}))
        .await;
    assert!(archived["error"].is_null(), "{archived}");
    let live = h
        .create(
            json!({"source": {"kind": "worktree", "projectId": project_id,
                                  "branchName": "live"}}),
        )
        .await;
    let live_id = live["workspace"]["id"].as_str().unwrap().to_string();
    let live_dir = PathBuf::from(live["workspace"]["workspaceDirectory"].as_str().unwrap());
    let agent = h
        .request(
            json!({"type": "agent.create.request", "labels": {}, "workspaceId": live_id,
            "config": {"provider": "echo", "cwd": text(&live_dir)}}),
        )
        .await;
    assert!(agent["error"].is_null(), "{agent}");
    let agent_id = agent["agent"]["id"].as_str().unwrap().to_string();
    let local = h
        .create(json!({"source": {"kind": "directory", "path": text(&repo),
                                  "projectId": project_id}}))
        .await;
    let local_id = local["workspace"]["id"].as_str().unwrap().to_string();
    let other = h.add_project(&scratch("other")).await;

    let reply = h.remove_project(&project_id).await;
    assert_eq!(reply["accepted"], true, "{reply}");
    let mut removed: Vec<&str> = (reply["removedWorkspaceIds"].as_array().unwrap().iter())
        .map(|id| id.as_str().unwrap())
        .collect();
    removed.sort();
    let mut expected = vec![live_id.as_str(), local_id.as_str()];
    expected.sort();
    assert_eq!(removed, expected);

    // Each active workspace leaves with the project named, and no
    // `emptyProject`; then the project goes.
    let pushed = h
        .until("project.update remove", |m| {
            m["type"] == "project.update" && m["payload"]["kind"] == "remove"
        })
        .await;
    let removals: Vec<&Value> = (pushed.iter())
        .filter(|m| m["type"] == "workspace_update" && m["payload"]["kind"] == "remove")
        .filter(|m| m["payload"]["id"] != old_id.as_str())
        .collect();
    assert_eq!(removals.len(), 2, "{removals:#?}");
    for removal in &removals {
        assert_eq!(removal["payload"]["removedProjectId"], project_id.as_str());
        assert!(removal["payload"].get("emptyProject").is_none());
    }
    let fetched = h
        .request(json!({"type": "fetch_agent_request", "agentId": agent_id}))
        .await;
    assert!(fetched["agent"]["archivedAt"].is_string(), "{fetched}");

    // Nothing on disk changed: the live worktree and both branches stay.
    assert!(live_dir.is_dir());
    assert_eq!(git(&live_dir, &["branch", "--show-current"]), "live");
    assert!(git(&repo, &["branch", "--list", "old"]).contains("old"));
    assert!(git(&repo, &["worktree", "list"]).contains("live"));
    assert!(repo.join("README.md").is_file());

    let listed = h
        .request(json!({"type": "fetch_workspaces_request", "includeBackground": true}))
        .await;
    assert!(listed["entries"].as_array().unwrap().is_empty(), "{listed}");
    assert_eq!(
        h.project_ids().await,
        [other["projectId"].as_str().unwrap()]
    );
    h.stop().await;

    // After a restart the project stays gone; its workspaces stay archived,
    // still naming it, as in Paseo.
    let h = harness(&home, &server_id).await;
    assert_eq!(
        h.project_ids().await,
        [other["projectId"].as_str().unwrap()]
    );
    let listed = h
        .request(json!({"type": "fetch_workspaces_request", "includeBackground": true}))
        .await;
    assert!(listed["entries"].as_array().unwrap().is_empty(), "{listed}");
    assert!(!saved_projects(&home).contains(&project_id));
    let saved = std::fs::read_to_string(home.join("workspaces.json")).unwrap();
    let records: Vec<Value> = serde_json::from_str(&saved).unwrap();
    for id in [&old_id, &live_id, &local_id] {
        let record = (records.iter())
            .find(|r| r["workspaceId"] == id.as_str())
            .expect("kept");
        assert!(record["archivedAt"].is_string(), "{record}");
        assert_eq!(record["projectId"], project_id.as_str());
    }

    // A project left with only archived workspaces: the removal names the
    // first of them.
    let again = h.add_project(&repo).await;
    let again_id = again["projectId"].as_str().unwrap().to_string();
    let made = h
        .create(json!({"source": {"kind": "directory", "path": text(&repo),
                                  "projectId": again_id}}))
        .await;
    let made_id = made["workspace"]["id"].as_str().unwrap().to_string();
    h.request(json!({"type": "archive_workspace_request", "workspaceId": made_id}))
        .await;
    let reply = h.remove_project(&again_id).await;
    assert_eq!(reply["removedWorkspaceIds"], json!([]));
    let pushed = h
        .until("the archived workspace's removal", |m| {
            m["type"] == "workspace_update" && m["payload"]["removedProjectId"] == again_id.as_str()
        })
        .await;
    assert_eq!(pushed.last().unwrap()["payload"]["id"], made_id.as_str());
    assert_eq!(
        h.project_ids().await,
        [other["projectId"].as_str().unwrap()]
    );
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// A provider whose CLI has run sessions in these folders, at these times
/// (milliseconds ago), and nothing else.
struct Remembers(EchoProvider, Vec<(PathBuf, i64)>);

impl burrow_provider::Provider for Remembers {
    fn info(&self) -> burrow_provider::ProviderInfo {
        let mut info = self.0.info();
        info.id = "remembers".into();
        info
    }

    fn start(
        &self,
        spec: burrow_provider::SessionSpec,
    ) -> Result<burrow_provider::Session, burrow_provider::ProviderError> {
        self.0.start(spec)
    }

    fn recent_sessions(
        &self,
        _limit: usize,
    ) -> Result<Vec<burrow_provider::RecentSession>, String> {
        let now = burrow_daemon::clock::now_ms();
        Ok((self.1.iter().enumerate())
            .map(|(i, (cwd, ago))| burrow_provider::RecentSession {
                id: format!("session-{i}"),
                cwd: text(cwd),
                first_prompt: Some("do the thing".into()),
                last_activity_ms: now - ago,
                ..Default::default()
            })
            .collect())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suggestions_are_the_folders_agents_ran_in_grouped_by_repository() {
    let home = scratch("suggest-home");
    let repo = repository("suggest-repo");
    let worktree = scratch("suggest-wt").join("fix");
    git(
        &repo,
        &["worktree", "add", "-q", &text(&worktree), "feature"],
    );
    let notes = scratch("suggest-notes");
    let added = scratch("suggest-added");
    let day = 24 * 60 * 60 * 1000;
    let h = harness(&home, "srv_suggest").await;
    h.daemon.agents.register(Arc::new(Remembers(
        EchoProvider::default(),
        vec![
            (repo.join("app"), 60_000),
            (worktree.clone(), 30_000),
            (notes.clone(), 90_000),
            (added.clone(), 10_000),
            (home.join("gone"), 5_000),
            (notes.clone(), 40 * day),
        ],
    )));
    h.add_project(&added).await;

    let reply = h
        .request(json!({"type": "project.suggestions.request", "providers": ["remembers"]}))
        .await;
    let roots: Vec<&str> = (reply["suggestions"].as_array().unwrap().iter())
        .map(|s| s["rootPath"].as_str().unwrap())
        .collect();
    // The repository first (its worktree's session is the latest), then the
    // folder; not the added project, the missing folder or the old session.
    assert_eq!(roots, [text(&repo), text(&notes)], "{reply}");
    let first = &reply["suggestions"][0];
    assert_eq!(first["sessionCount"], 2, "{reply}");
    assert_eq!(first["providerIds"], json!(["remembers"]));
    assert_eq!(
        first["displayName"],
        repo.file_name().unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(reply["suggestions"][1]["sessionCount"], 1);
    assert_eq!(reply["providerErrors"], json!([]));

    let limited = h
        .request(
            json!({"type": "project.suggestions.request", "providers": ["remembers"],
                        "limit": 1}),
        )
        .await;
    assert_eq!(limited["suggestions"].as_array().unwrap().len(), 1);
    let refused = h
        .client
        .request(json!({"type": "project.suggestions.request", "since": "last tuesday"}))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("Invalid since"), "{refused}");
    h.stop().await;
    for dir in [home, repo, worktree, notes, added] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

impl Harness {
    async fn agent_in(&self, workspace: &Value, title: &str) -> String {
        let made = self
            .request(
                json!({"type": "agent.create.request", "labels": {}, "workspaceId": workspace["id"],
                "config": {"provider": "echo", "cwd": workspace["workspaceDirectory"],
                           "title": title}}),
            )
            .await;
        assert!(made["error"].is_null(), "{made}");
        made["agent"]["id"].as_str().unwrap().to_string()
    }

    /// Archives a workspace; returns its `archivedAt`.
    async fn archive(&self, workspace: &Value) -> Value {
        let archived = self
            .request(json!({"type": "archive_workspace_request", "workspaceId": workspace["id"]}))
            .await;
        assert!(archived["error"].is_null(), "{archived}");
        archived["archivedAt"].clone()
    }

    async fn inspect(&self, workspace: &Value) -> Value {
        self.request(json!({"type": "workspace.recovery.inspect.request",
                            "workspaceId": workspace["id"]}))
            .await["state"]
            .clone()
    }

    async fn unarchive(&self, workspace: &Value) -> Value {
        self.request(json!({"type": "workspace.recovery.restore.request",
                            "workspaceId": workspace["id"]}))
            .await
    }

    async fn worktree(&self, repo: &Path, branch: &str) -> (Value, PathBuf) {
        let made = self
            .create(
                json!({"source": {"kind": "worktree", "cwd": text(repo), "branchName": branch}}),
            )
            .await;
        assert!(made["error"].is_null(), "{made}");
        let workspace = made["workspace"].clone();
        let tree = PathBuf::from(workspace["workspaceDirectory"].as_str().unwrap());
        (workspace, tree)
    }

    async fn archived_at(&self, agent: &str) -> Value {
        self.request(json!({"type": "fetch_agent_request", "agentId": agent}))
            .await["agent"]["archivedAt"]
            .clone()
    }
}

/// Paseo 0.21's archive, from its list to the workspace back as it was: its
/// worktree on the branch it was on last, and the agents that went with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archived_worktree_comes_back_with_its_branch_and_agents() {
    let home = scratch("home");
    let h = harness(&home, "srv_unarchive").await;
    let repo = repository("unarchive");
    let (workspace, tree) = h.worktree(&repo, "first").await;
    let earlier = h.agent_in(&workspace, "Archived earlier").await;
    h.request(json!({"type": "archive_agent_request", "agentId": earlier}))
        .await;
    let mut others = Vec::new();
    for n in 0..6 {
        others.push(h.agent_in(&workspace, &format!("Helper {n}")).await);
    }
    let along = h.agent_in(&workspace, "Fix the till").await;
    // Not the branch it was made on.
    git(&tree, &["checkout", "-q", "-b", "second"]);
    std::fs::write(tree.join("till.txt"), "fixed\n").unwrap();
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "-q", "-m", "till"]);

    let archive = h
        .request(json!({"type": "workspace.archive.sync.request", "args": {}, "subscribe": {}}))
        .await;
    assert!(archive["error"].is_null(), "{archive}");
    assert_eq!(archive["snapshot"]["items"], json!([]));
    let of_workspace = json!({"type": "agent.archive.sync.request", "subscribe": {},
                              "args": {"workspaceId": workspace["id"]}});
    let agents = h.request(of_workspace.clone()).await;
    assert_eq!(
        agents["snapshot"]["items"][0]["value"]["id"],
        earlier.as_str()
    );

    h.archive(&workspace).await;
    assert!(!tree.exists());
    for agent in others.iter().chain([&along]) {
        assert!(h.archived_at(agent).await.is_string());
    }
    let pushed = h
        .until("the archive to list it", |m| {
            m["type"] == "workspace.archive.update"
        })
        .await;
    let update = &pushed.last().unwrap()["payload"];
    assert_eq!(update["subscriptionId"], archive["subscriptionId"]);
    assert_eq!(update["prevSeq"], archive["sync"]["headSeq"]);
    let row = update["event"]["upserts"][0]["value"].clone();
    assert_eq!(row["workspaceId"], workspace["id"]);
    assert_eq!(row["branch"], "second");
    assert_eq!(row["agents"][0]["title"], "Fix the till");

    h.request(json!({"type": "fetch_agents_request", "subscribe": {}}))
        .await;
    let found = h
        .request(json!({"type": "workspace.archive.list.request", "limit": 10, "query": "till"}))
        .await;
    assert_eq!(found["hasMore"], false, "{found}");
    assert_eq!(found["workspaces"][0]["workspaceId"], workspace["id"]);
    let refused = h
        .client
        .request(json!({"type": "workspace.archive.list.request", "limit": 201}))
        .await;
    assert!(refused.is_err(), "{refused:?}");

    assert_eq!(
        h.inspect(&workspace).await,
        json!({"kind": "recoverable", "workspaceId": workspace["id"],
               "workspaceName": workspace["name"], "action": "restore", "branch": "second"})
    );
    let restored = h.unarchive(&workspace).await;
    assert_eq!(restored["accepted"], true, "{restored}");
    assert!(restored["error"].is_null());
    assert_eq!(git(&tree, &["branch", "--show-current"]), "second");
    assert_eq!(
        git(&tree, &["log", "-1", "--format=%s", "--", "till.txt"]),
        "till"
    );
    assert!(tree.join("till.txt").is_file());
    for agent in others.iter().chain([&along]) {
        assert!(h.archived_at(agent).await.is_null());
    }
    assert!(!h.archived_at(&earlier).await.is_null());
    let pushed = h
        .until("it to leave the archive", |m| {
            m["type"] == "workspace.archive.update"
        })
        .await;
    assert_eq!(
        pushed.last().unwrap()["payload"]["event"]["removals"][0]["id"],
        workspace["id"]
    );
    let agent_back = (pushed.iter())
        .find(|m| m["type"] == "agent_update" && m["payload"]["agent"]["id"] == along.as_str())
        .expect("its agent too");
    let checkout = &agent_back["payload"]["project"]["checkout"];
    assert_eq!(checkout["currentBranch"], "second", "{agent_back}");
    let back = (pushed.iter())
        .find(|m| m["type"] == "workspace_update" && m["payload"]["kind"] == "upsert")
        .expect("the directory has it again");
    let runtime = &back["payload"]["workspace"]["gitRuntime"];
    assert_eq!(runtime["currentBranch"], "second");
    assert_eq!(runtime["isPaseoOwnedWorktree"], true);

    // Once more says so, and changes nothing.
    let again = h.unarchive(&workspace).await;
    assert_eq!(again["accepted"], false);
    assert!(again["error"].as_str().unwrap().contains("not archived"));
    assert_eq!(
        h.inspect(&workspace).await["reason"],
        "workspace_not_archived"
    );
    h.stop().await;

    // It is back after a restart too, still Burrow's to remove.
    let h = harness(&home, "srv_unarchive").await;
    let listed = h.request(json!({"type": "fetch_workspaces_request"})).await;
    assert_eq!(listed["entries"][0]["id"], workspace["id"]);
    h.archive(&workspace).await;
    assert!(!tree.exists());
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// What was checked out may not be a branch, or not be there any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unarchiving_finds_the_commit_or_says_what_is_missing() {
    let home = scratch("home");
    let h = harness(&home, "srv_unarchive_heads").await;
    let repo = repository("unarchive-heads");

    let (detached, tree) = h.worktree(&repo, "loose").await;
    git(&tree, &["checkout", "-q", "--detach"]);
    git(
        &tree,
        &["commit", "-q", "--allow-empty", "-m", "on no branch"],
    );
    let commit = git(&tree, &["rev-parse", "HEAD"]);
    h.archive(&detached).await;
    // Nothing else names the commit, and git cleans up.
    git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&repo, &["gc", "-q", "--prune=now"]);
    assert!(h.inspect(&detached).await["branch"].is_null());
    let restored = h.unarchive(&detached).await;
    assert_eq!(restored["accepted"], true, "{restored}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), commit);
    assert_eq!(git(&tree, &["branch", "--show-current"]), "");
    let kept = git(&repo, &["for-each-ref", "refs/burrow/"]);
    assert_eq!(kept, "", "its worktree names it again");

    // Its branch is in use elsewhere, then gone: refused, and still archived.
    let (taken, tree) = h.worktree(&repo, "wanted").await;
    let agent = h.agent_in(&taken, "Waits").await;
    h.archive(&taken).await;
    git(&repo, &["checkout", "-q", "wanted"]);
    let refused = h.unarchive(&taken).await;
    assert_eq!(refused["error"], "Branch already checked out: wanted");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-D", "wanted"]);
    let refused = h.unarchive(&taken).await;
    assert_eq!(refused["error"], "Unknown branch: wanted");
    assert!(!tree.exists());
    assert_eq!(h.inspect(&taken).await["action"], "restore");
    assert!(!h.archived_at(&agent).await.is_null());

    // A folder that is still there is only unarchived; one that is not
    // Burrow's to make stays gone.
    let folder = scratch("plain");
    let made = h
        .create(json!({"source": {"kind": "directory", "path": text(&folder)}}))
        .await;
    let plain = made["workspace"].clone();
    h.archive(&plain).await;
    assert_eq!(h.inspect(&plain).await["action"], "unarchive");
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(
        h.inspect(&plain).await["reason"],
        "workspace_directory_missing"
    );
    assert_eq!(h.unarchive(&plain).await["accepted"], false);
    std::fs::create_dir_all(&folder).unwrap();
    assert_eq!(h.unarchive(&plain).await["accepted"], true);

    let unknown = json!({"id": "wks_0000000000000000"});
    assert_eq!(h.inspect(&unknown).await["reason"], "workspace_not_found");
    let no_agents = h
        .request(json!({"type": "agent.archive.sync.request",
                        "args": {"workspaceId": "wks_0000000000000000"}}))
        .await;
    assert_eq!(no_agents["error"], "Workspace not found");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Undoing an archive at once: its folder is there until the archive gets to
/// deleting it, so a restore that did not wait would hand back a workspace
/// about to lose its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restore_waits_for_the_archive_to_finish() {
    let home = scratch("home");
    let h = harness(&home, "srv_unarchive_race").await;
    let repo = repository("unarchive-race");
    let (workspace, tree) = h.worktree(&repo, "racing").await;
    let gate = h.daemon.config.barriers.arm("worktree-kept");
    let client = h.client.clone();
    let id = workspace["id"].clone();
    let archiving = tokio::spawn(async move {
        client
            .request(json!({"type": "archive_workspace_request", "workspaceId": id}))
            .await
    });
    gate.reached().await;
    let asked = h.daemon.config.barriers.arm("restore-asked");
    let client = h.client.clone();
    let id = workspace["id"].clone();
    let restoring = tokio::spawn(async move {
        client
            .request(json!({"type": "workspace.recovery.restore.request", "workspaceId": id}))
            .await
    });
    asked.reached().await;
    asked.release();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!restoring.is_finished(), "it did not wait");
    gate.release();
    assert!(archiving.await.unwrap().unwrap()["error"].is_null());
    let restored = restoring.await.unwrap().unwrap();
    assert_eq!(restored["accepted"], true, "{restored}");
    assert_eq!(git(&tree, &["branch", "--show-current"]), "racing");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// How Paseo 0.21's app lists a workspace's archived agents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_lists_one_workspaces_archived_agents() {
    let home = scratch("home");
    let h = harness(&home, "srv_archived_agents").await;
    let repo = repository("archived-agents");
    let (workspace, _) = h.worktree(&repo, "kiosk").await;
    let (other, _) = h.worktree(&repo, "other").await;
    let lead = h.agent_in(&workspace, "Till audit").await;
    let second = h.agent_in(&workspace, "Receipts").await;
    let open = h.agent_in(&workspace, "Till, still open").await;
    let elsewhere = h.agent_in(&other, "Till elsewhere").await;
    let sub = h
        .request(
            json!({"type": "agent.create.request", "labels": {}, "callerAgentId": lead,
            "workspaceId": workspace["id"],
            "config": {"provider": "echo", "cwd": workspace["workspaceDirectory"]}}),
        )
        .await["agent"]["id"]
        .clone();
    for agent in [json!(second), json!(lead), sub, json!(elsewhere)] {
        h.request(json!({"type": "archive_agent_request", "agentId": agent}))
            .await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    let asked = async |more: Value| -> Vec<String> {
        let mut request = json!({"type": "fetch_agent_history_request",
            "filter": {"workspaceId": workspace["id"], "archivedOnly": true,
                       "excludeSubagents": true},
            "sort": [{"key": "archived_at", "direction": "desc"}]});
        (request.as_object_mut().unwrap()).extend(more.as_object().unwrap().clone());
        let page = h.request(request).await;
        (page["entries"].as_array().unwrap().iter())
            .map(|entry| entry["agent"]["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(asked(json!({})).await, [lead.as_str(), second.as_str()]);
    let found = asked(json!({"search": "til"})).await;
    assert_eq!(found, [lead.as_str()], "by title");
    // The branch is the same on every row, so it finds none of them.
    assert!(asked(json!({"search": "kiosk"})).await.is_empty());
    let everywhere = json!({"filter": {"archivedOnly": true, "excludeSubagents": true},
                            "search": "kiosk"});
    assert_eq!(asked(everywhere).await, [lead.as_str(), second.as_str()]);
    let active = asked(json!({"filter": {"includeArchived": false}})).await;
    assert_eq!(active, [open.as_str()]);

    // A background workspace's agents are listed only when asked for.
    let folder = scratch("hidden");
    let made = h
        .create(
            json!({"source": {"kind": "directory", "path": text(&folder)},
                       "background": true}),
        )
        .await;
    let hidden = h.agent_in(&made["workspace"], "Hidden").await;
    let ids = async |filter: Value| -> Vec<String> {
        let page = h
            .request(json!({"type": "fetch_agent_history_request", "filter": filter}))
            .await;
        (page["entries"].as_array().unwrap().iter())
            .map(|entry| entry["agent"]["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!ids(json!({})).await.contains(&hidden));
    assert!(
        ids(json!({"includeBackground": true}))
            .await
            .contains(&hidden)
    );
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Nobody who archives without `force` has said what is in the worktree can
/// go, and git has no other copy of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncommitted_work_is_kept_unless_its_archive_is_forced() {
    let home = scratch("home");
    let h = harness(&home, "srv_uncommitted").await;
    let repo = repository("uncommitted");
    let archive = async |workspace: &Value, force: Value| -> Value {
        let mut request = json!({"type": "archive_workspace_request",
                                 "workspaceId": workspace["id"]});
        if !force.is_null() {
            request["force"] = force;
        }
        let archived = h.request(request).await;
        assert!(archived["error"].is_null(), "{archived}");
        assert!(archived["archivedAt"].is_string(), "{archived}");
        archived
    };

    let (clean, tree) = h.worktree(&repo, "clean").await;
    let archived = archive(&clean, Value::Null).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert!(archived.get("directoryLeftBehind").is_none(), "{archived}");
    assert!(!tree.exists());

    let (edited, tree) = h.worktree(&repo, "edited").await;
    std::fs::write(tree.join("README.md"), "edited\n").unwrap();
    let archived = archive(&edited, json!(false)).await;
    assert_eq!(archived["removedDirectory"], false, "{archived}");
    assert_eq!(
        archived["directoryLeftBehind"],
        json!({"path": text(&tree), "reason": "The worktree has uncommitted changes."})
    );
    let kept = || std::fs::read_to_string(tree.join("README.md")).unwrap();
    assert_eq!(kept(), "edited\n");
    assert_eq!(h.inspect(&edited).await["action"], "unarchive");
    assert_eq!(h.unarchive(&edited).await["accepted"], true);
    assert_eq!(kept(), "edited\n");
    let archived = archive(&edited, json!(true)).await;
    assert_eq!(archived["removedDirectory"], true, "{archived}");
    assert!(!tree.exists());

    // Git itself would take this one for clean.
    git(&repo, &["config", "status.showUntrackedFiles", "no"]);
    let (new, tree) = h.worktree(&repo, "new-file").await;
    std::fs::write(tree.join("only-copy.txt"), "keep me\n").unwrap();
    let archived = archive(&new, Value::Null).await;
    assert_eq!(archived["removedDirectory"], false, "{archived}");
    assert!(tree.join("only-copy.txt").is_file());

    // And this one: what is ignored goes with a worktree.
    let (outer, tree) = h.worktree(&repo, "outer").await;
    let exclude = repo.join(".git").join("info").join("exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, "inner/\n").unwrap();
    let inner = tree.join("inner");
    git(&tree, &["worktree", "add", "-q", "--detach", &text(&inner)]);
    let archived = archive(&outer, Value::Null).await;
    assert_eq!(archived["removedDirectory"], false, "{archived}");
    let reason = archived["directoryLeftBehind"]["reason"].as_str().unwrap();
    assert!(reason.contains("another worktree"), "{reason}");
    assert!(inner.join("README.md").is_file());

    // Nor does it matter whose worktree it is.
    let elsewhere = repository("uncommitted-elsewhere");
    let (outer, tree) = h.worktree(&repo, "outer-of-another").await;
    let inner = tree.join("inner");
    git(
        &elsewhere,
        &["worktree", "add", "-q", "--detach", &text(&inner)],
    );
    archive(&outer, Value::Null).await;
    assert!(inner.join("README.md").is_file());

    // Its repository may be on a disk that is not there just now, or its
    // `.git` damaged.
    let gone = format!("gitdir: {}\n", text(&elsewhere.join("gone")));
    for (branch, dot_git) in [("outer-of-a-lost-one", gone.as_str()), ("damaged", "")] {
        let (outer, tree) = h.worktree(&repo, branch).await;
        let inner = tree.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join(".git"), dot_git).unwrap();
        archive(&outer, Value::Null).await;
        assert!(inner.join(".git").is_file());
    }
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Burrow copies an uncommitted `paseo.json` into the worktrees it makes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_teardown_sees_only_worktrees_that_will_go_and_a_copied_config_keeps_none() {
    let home = scratch("home");
    let h = harness(&home, "srv_teardown_order").await;
    let repo = repository("teardown-order");
    git(
        &repo,
        &["rm", "-q", "--cached", "--ignore-unmatch", "paseo.json"],
    );
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "no config"]);
    let config = |teardown: &str| {
        std::fs::write(
            repo.join("paseo.json"),
            json!({"worktree": {"teardown": [teardown]}}).to_string(),
        )
        .unwrap();
    };
    config("git clean -fdq -e paseo.json");
    let (clean, tree) = h.worktree(&repo, "clean").await;
    assert!(tree.join("paseo.json").is_file());
    h.archive(&clean).await;
    assert!(!tree.exists());

    // What the copy is like now in the checkout it is from does not matter,
    // nor does which folder it is in.
    std::fs::write(repo.join("app").join("paseo.json"), "{}").unwrap();
    let made = h
        .create(
            json!({"source": {"kind": "worktree", "cwd": text(&repo.join("app")),
                                  "branchName": "in-a-folder"}}),
        )
        .await;
    let folder = made["workspace"].clone();
    let app = PathBuf::from(folder["workspaceDirectory"].as_str().unwrap());
    assert!(app.join("paseo.json").is_file(), "{made}");
    std::fs::write(repo.join("app").join("paseo.json"), r#"{"worktree": {}}"#).unwrap();
    h.archive(&folder).await;
    assert!(!app.exists());

    let (draft, tree) = h.worktree(&repo, "draft").await;
    std::fs::write(tree.join("draft.txt"), "keep me\n").unwrap();
    h.archive(&draft).await;
    assert!(tree.join("draft.txt").is_file());
    assert!(tree.join("paseo.json").is_file());

    let (edited, tree) = h.worktree(&repo, "edited").await;
    std::fs::write(tree.join("paseo.json"), "{}").unwrap();
    h.archive(&edited).await;
    assert!(tree.join("paseo.json").is_file());
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Archiving deletes a worktree Burrow made. What sits in its folder later is
/// someone else's, whoever put it there, and a workspace that comes back to
/// it must not make it Burrow's to delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_is_no_longer_burrows_is_never_deleted() {
    let home = scratch("home");
    let h = harness(&home, "srv_not_ours").await;
    let repo = repository("not-ours");
    let (workspace, tree) = h.worktree(&repo, "mine").await;
    h.archive(&workspace).await;
    assert!(!tree.exists());

    // Burrow itself keeps off it: the workspace may come back.
    git(&repo, &["branch", "-m", "mine", "renamed"]);
    let (_, next) = h.worktree(&repo, "mine").await;
    assert_ne!(next, tree);
    assert!(!tree.exists());

    std::fs::create_dir_all(&tree).unwrap();
    git(&tree, &["init", "-q", "-b", "main"]);
    std::fs::write(tree.join("precious.txt"), "keep me\n").unwrap();
    let restored = h.unarchive(&workspace).await;
    assert_eq!(restored["accepted"], true, "{restored}");
    h.archive(&workspace).await;
    assert!(tree.join("precious.txt").is_file());

    // Another worktree of the same repository, put there by hand.
    let (swapped, tree) = h.worktree(&repo, "swapped").await;
    h.archive(&swapped).await;
    git(&repo, &["worktree", "add", "-q", "--detach", &text(&tree)]);
    std::fs::write(tree.join("precious.txt"), "keep me\n").unwrap();
    assert_eq!(h.unarchive(&swapped).await["accepted"], true);
    h.archive(&swapped).await;
    assert!(tree.join("precious.txt").is_file());

    // Or another repository, under a workspace that is open.
    let (open, tree) = h.worktree(&repo, "open").await;
    std::fs::remove_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&tree).unwrap();
    git(&tree, &["init", "-q", "-b", "main"]);
    git(&tree, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    h.archive(&open).await;
    assert!(tree.join(".git").is_dir());

    // A commit made while it is being archived is not lost with it.
    let (late, tree) = h.worktree(&repo, "late").await;
    git(&tree, &["checkout", "-q", "--detach"]);
    let gate = h.daemon.config.barriers.arm("worktree-kept");
    let client = h.client.clone();
    let id = late["id"].clone();
    let archiving = tokio::spawn(async move {
        client
            .request(json!({"type": "archive_workspace_request", "workspaceId": id}))
            .await
    });
    gate.reached().await;
    git(
        &tree,
        &["commit", "-q", "--allow-empty", "-m", "just in time"],
    );
    gate.release();
    assert!(archiving.await.unwrap().unwrap()["error"].is_null());
    assert_eq!(git(&tree, &["log", "-1", "--format=%s"]), "just in time");

    // Nor is a worktree it cannot read: what is in it could not be made
    // again.
    let (broken, tree) = h.worktree(&repo, "broken").await;
    std::fs::remove_file(tree.join(".git")).unwrap();
    h.archive(&broken).await;
    assert!(tree.join("README.md").is_file());
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}

/// A workspace unarchived while its project is being removed brings agents
/// the removal had not seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_project_takes_in_a_workspace_unarchived_meanwhile() {
    let home = scratch("home");
    let h = harness(&home, "srv_remove_race").await;
    let repo = repository("remove-race");
    let project = h.add_project(&repo).await;
    let (open, _) = h.worktree(&repo, "open").await;
    let (back, _) = h.worktree(&repo, "back").await;
    h.agent_in(&open, "Open").await;
    let late = h.agent_in(&back, "Late").await;
    h.archive(&back).await;
    let gate = h.daemon.config.barriers.arm("project-emptied");
    let client = h.client.clone();
    let removing = tokio::spawn(async move {
        client
            .request(json!({"type": "project.remove.request", "projectId": project["projectId"]}))
            .await
    });
    gate.reached().await;
    assert_eq!(h.unarchive(&back).await["accepted"], true);
    assert!(h.archived_at(&late).await.is_null());
    gate.release();
    let removed = removing.await.unwrap().unwrap();
    assert_eq!(removed["removedWorkspaceIds"].as_array().unwrap().len(), 2);
    assert!(h.archived_at(&late).await.is_string(), "it runs on");
    h.stop().await;
    let _ = std::fs::remove_dir_all(&home);
}
