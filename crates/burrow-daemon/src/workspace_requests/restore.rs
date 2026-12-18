//! Unarchiving a workspace (Paseo's `workspace-recovery-service.ts`): what it
//! takes (`workspace.recovery.inspect`), and doing it (`.restore`). A worktree
//! that archiving removed is made again where it was, on its branch; what was
//! never committed in it is gone.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use burrow_protocol::envelope::session;
use serde_json::{Value, json};
use tracing::warn;

use super::{WorkspaceIdRequest, blocking, is_dir};
use crate::daemon::Daemon;
use crate::git::{self, GitFacts};
use crate::store::WorkspaceRecord;
use crate::worktrees;

/// Why a workspace cannot be unarchived: Paseo's code for it, and its words.
type Unavailable = (&'static str, &'static str);

/// An archived workspace that can come back.
struct Plan {
    workspace: WorkspaceRecord,
    /// The repository to make its worktree from again, when the folder is
    /// gone.
    recreate_from: Option<PathBuf>,
}

async fn plan(daemon: &Arc<Daemon>, workspace_id: &str) -> Result<Plan, Unavailable> {
    let (workspace, project_root) = daemon.read(|store| {
        let Some(workspace) = store.archived_workspaces.get(workspace_id) else {
            return Err(match store.workspaces.get(workspace_id) {
                Some(_) => (
                    "workspace_not_archived",
                    "This workspace is not archived, but it is unavailable from the host.",
                ),
                None => (
                    "workspace_not_found",
                    "This workspace is no longer known to the host.",
                ),
            });
        };
        let project = (store.projects.get(&workspace.project_id)).ok_or((
            "project_not_found",
            "The project for this archived workspace no longer exists.",
        ))?;
        Ok((workspace.clone(), project.root_path.clone()))
    })?;
    blocking(move || {
        let mut recreate_from = None;
        if !is_dir(&workspace.cwd) {
            // A worktree someone made by hand is theirs to make again.
            let git = (workspace.git.as_ref())
                .filter(|git| git.paseo_owned)
                .ok_or((
                    "workspace_directory_missing",
                    "The archived workspace directory no longer exists and cannot be recreated.",
                ))?;
            let repo = git.main_repo_root.clone().unwrap_or(project_root);
            if !is_dir(&repo) {
                return Err((
                    "project_directory_missing",
                    "The source repository needed to unarchive this workspace no longer exists.",
                ));
            }
            recreate_from = Some(PathBuf::from(repo));
        }
        Ok(Plan {
            workspace,
            recreate_from,
        })
    })
    .await
}

/// `workspace.recovery.inspect.request`.
pub(super) async fn inspect(daemon: &Arc<Daemon>, request: WorkspaceIdRequest) -> Vec<Value> {
    let id = &request.workspace_id;
    let state = match plan(daemon, id).await {
        Ok(Plan {
            workspace,
            recreate_from,
        }) => json!({
            "kind": "recoverable", "workspaceId": id, "workspaceName": workspace.name(),
            "action": if recreate_from.is_some() { "restore" } else { "unarchive" },
            "branch": workspace.branch(),
        }),
        Err((reason, message)) => json!({
            "kind": "unavailable", "workspaceId": id, "reason": reason, "message": message,
        }),
    };
    vec![session(
        "workspace.recovery.inspect.response",
        json!({"requestId": request.request_id, "state": state}),
    )]
}

/// `workspace.recovery.restore.request`.
pub(super) async fn restore_request(
    daemon: &Arc<Daemon>,
    request: WorkspaceIdRequest,
) -> Vec<Value> {
    let id = &request.workspace_id;
    let error = restore(daemon, id).await.err();
    if let Some(error) = &error {
        warn!(workspace_id = id, %error, "a workspace was not unarchived");
    }
    vec![session(
        "workspace.recovery.restore.response",
        json!({"requestId": request.request_id, "workspaceId": id,
               "accepted": error.is_none(), "error": error}),
    )]
}

/// Brings a workspace back, with the agents archived along with it.
async fn restore(daemon: &Arc<Daemon>, workspace_id: &str) -> Result<(), String> {
    // Its archive may still be running a teardown, about to delete the
    // folder that would look ready to use.
    let lock = daemon.checkout_lock_of(workspace_id);
    // For tests: about to wait for it.
    daemon.pause("restore-asked");
    let _held = lock.lock().await;
    let Plan {
        workspace,
        recreate_from,
    } = plan(daemon, workspace_id)
        .await
        .map_err(|(_, message)| message.to_string())?;
    let base_root = daemon.config.worktrees_root();
    if let Some(repo) = recreate_from.clone() {
        let (workspace, base_root) = (workspace.clone(), base_root.clone());
        blocking(move || recreate(&workspace, &repo, &base_root)).await?;
    }
    let was = workspace.clone();
    let facts = blocking(move || checkout(&was)).await;
    let restored = daemon.apply(
        |store| match store.unarchive_workspace(workspace_id, facts) {
            Ok(events) => (Ok(()), events),
            Err(error) => (Err(error), Vec::new()),
        },
    );
    if let Err(error) = restored {
        let Some((repo, git)) = recreate_from.zip(workspace.git) else {
            return Err(error);
        };
        return Err(blocking(move || {
            worktrees::undo(error, &repo, Path::new(&git.worktree_root), &base_root)
        })
        .await);
    }
    let saving = daemon.clone();
    (blocking(move || saving.flush()).await)
        .map_err(|error| format!("Workspace unarchived but not saved: {error}"))?;
    blocking(move || {
        worktrees::release_commit(Path::new(&workspace.cwd), &workspace.workspace_id);
    })
    .await;
    Ok(())
}

/// The checkout in an archived workspace's folder. It is Burrow's, to delete
/// when the workspace is archived again, only if it is the worktree Burrow
/// made: someone may have put another there since.
fn checkout(workspace: &WorkspaceRecord) -> Option<GitFacts> {
    let now = git::probe(Path::new(&workspace.cwd))?;
    let paseo_owned = (workspace.git.as_ref()).is_some_and(|was| {
        was.paseo_owned
            && git::same_path(&was.worktree_root, &now.worktree_root)
            && worktrees::is_burrows(Path::new(&now.worktree_root), was.main_repo_root.as_deref())
    });
    Some(GitFacts { paseo_owned, ..now })
}

/// Makes an archived workspace's worktree again, or leaves nothing behind.
fn recreate(workspace: &WorkspaceRecord, repo: &Path, base_root: &Path) -> Result<(), String> {
    let git = workspace.git.as_ref().ok_or("It was not a worktree")?;
    let tree = Path::new(&git.worktree_root);
    let branch = git.branch.as_ref().map(|b| format!("refs/heads/{b}"));
    let head = workspace.head.as_ref().or(branch.as_ref());
    worktrees::restore(
        repo,
        tree,
        head.map(String::as_str),
        workspace.base_branch.as_deref(),
        base_root,
    )
    .map_err(|error| error.message)?;
    if is_dir(&workspace.cwd) {
        return Ok(());
    }
    let error = format!(
        "Selected project directory is missing from the recreated worktree: {}",
        workspace.cwd
    );
    Err(worktrees::undo(error, repo, tree, base_root))
}
