//! Archiving a workspace: its agents, then the workspace, then the worktree
//! Burrow made for it once nothing else uses it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use burrow_protocol::envelope::session;
use serde_json::{Value, json};
use tracing::warn;

use super::{ArchiveWorkspace, blocking};
use crate::agents;
use crate::daemon::Daemon;
use crate::git::{self, GitFacts};
use crate::setup;
use crate::store::WorkspaceRecord;
use crate::worktrees;

/// `archive_workspace_request`.
pub(super) async fn archive_workspace_request(
    daemon: &Arc<Daemon>,
    request: ArchiveWorkspace,
) -> Vec<Value> {
    let mut payload = match archive_workspace(daemon, &request.workspace_id, request.force).await {
        Ok(archived) => {
            let mut payload = archived.folder.reply();
            payload["archivedAt"] = archived.at.into();
            payload["error"] = Value::Null;
            payload
        }
        Err(error) => json!({"archivedAt": null, "error": error}),
    };
    payload["requestId"] = request.request_id.into();
    payload["workspaceId"] = request.workspace_id.into();
    vec![session("archive_workspace_response", payload)]
}

pub(crate) struct Archived {
    /// `archivedAt`.
    pub at: String,
    pub folder: Folder,
}

/// What became of an archived workspace's folder.
pub(crate) enum Folder {
    /// Not Burrow's to remove, or in use by another workspace.
    Untouched,
    Removed,
    LeftBehind {
        path: String,
        reason: String,
    },
}

impl Folder {
    /// As Paseo's replies and tools tell it.
    pub fn reply(&self) -> Value {
        match self {
            Self::Untouched => json!({"removedDirectory": false}),
            Self::Removed => json!({"removedDirectory": true}),
            Self::LeftBehind { path, reason } => json!({"removedDirectory": false,
                "directoryLeftBehind": {"path": path, "reason": reason}}),
        }
    }
}

/// `archiveByScope` for one workspace: its agents are archived, then the
/// workspace, and a worktree Burrow made is removed from disk once no
/// other workspace uses it (after `paseo.json`'s `worktree.teardown`). One
/// with uncommitted changes is left as it is, unless `force`, and so is one
/// whose teardown or removal fails; the workspace stays archived.
pub(crate) async fn archive_workspace(
    daemon: &Arc<Daemon>,
    workspace_id: &str,
    force: bool,
) -> Result<Archived, String> {
    let lock = daemon.checkout_lock_of(workspace_id);
    let _held = lock.lock().await;
    let found = daemon.read(|store| {
        store
            .workspaces
            .get(workspace_id)
            .cloned()
            .map(Ok)
            .or_else(|| {
                store
                    .archived_workspaces
                    .get(workspace_id)
                    .cloned()
                    .map(Err)
            })
    });
    let workspace = match found {
        Some(Ok(workspace)) => workspace,
        Some(Err(archived)) => {
            return Ok(Archived {
                at: archived.archived_at.unwrap_or_else(crate::clock::now_iso),
                folder: Folder::Untouched,
            });
        }
        None => return Err(format!("Workspace not found: {workspace_id}")),
    };
    let agent_ids: Vec<String> = daemon.read(|store| {
        (store.agents.iter())
            .filter(|(a, _)| a.workspace_id.as_deref() == Some(workspace_id))
            .map(|(a, _)| a.id.clone())
            .collect()
    });
    let mut along = Vec::new();
    for agent_id in agent_ids {
        match agents::archive(daemon, &agent_id).await {
            Ok(_) => along.push(agent_id),
            Err(error) => {
                warn!(agent_id, %error, "an agent was not archived with its workspace");
            }
        }
    }
    let archived_at = crate::clock::now_iso();
    // Its terminals go with it, as in Paseo.
    daemon.terminals.kill_workspace(workspace_id);
    let kept = match workspace.git.clone().filter(|git| git.paseo_owned) {
        Some(git) => {
            let id = workspace_id.to_string();
            blocking(move || worktrees::keep_head(&git, &id)).await
        }
        None => Ok(None),
    };
    daemon.apply(|store| {
        if let Some(workspace) = store.workspaces.get_mut(workspace_id) {
            if let (Some(git), Ok(Some(head))) = (&mut workspace.git, &kept) {
                git.branch = head.strip_prefix("refs/heads/").map(str::to_string);
                workspace.head = Some(head.clone());
            }
            workspace.archived_agents = Some(along);
        }
        ((), store.archive_workspace(workspace_id, &archived_at))
    });
    // On disk before the reply, and before its worktree goes: a restart
    // must not bring back a workspace whose folder is gone.
    let saving = daemon.clone();
    if let Err(error) = blocking(move || saving.flush()).await {
        warn!(workspace_id, %error, "an archived workspace was not saved");
        return Err(format!("Workspace archived but not saved: {error}"));
    }
    // For tests: archived, and its folder still there.
    daemon.pause("worktree-kept");
    let removed = match kept {
        Ok(head) => remove_worktree_if_unused(daemon, &workspace, head, force).await,
        Err(error) => Err(error),
    };
    let folder = removed.unwrap_or_else(|reason| {
        warn!(workspace_id, %reason, "the worktree was left on disk");
        Folder::LeftBehind {
            path: (workspace.git.as_ref()).map_or_else(String::new, |g| g.worktree_root.clone()),
            reason,
        }
    });
    Ok(Archived {
        at: archived_at,
        folder,
    })
}

/// Runs `paseo.json`'s teardown commands, if the worktree is there.
fn tear_down(cwd: &Path, git: &GitFacts, force: bool) -> Result<(), String> {
    let worktree = Path::new(&git.worktree_root);
    if !worktree.exists() {
        return Ok(());
    }
    let commands = setup::teardown_commands(cwd)?;
    if commands.is_empty() {
        return Ok(());
    }
    let repo = git.main_repo_root.as_deref().unwrap_or_default();
    // A teardown may clean the folder out, and then nothing would look
    // uncommitted.
    if !force {
        worktrees::assert_disposable(worktree)?;
    }
    let branch = git.branch.as_deref().unwrap_or_default();
    let env = setup::runtime_env(worktree, branch, repo)?;
    // Paseo's client waits for this answer with no time limit since 0.17, so
    // teardown has one; a teardown that runs out of time fails, and the
    // worktree is left on disk.
    let timeout = setup::teardown_timeout(cwd);
    (setup::run_teardown(&commands, cwd, &env, timeout)).map_err(|(error, _)| error)?;
    Ok(())
}

/// `head`: what the worktree had checked out when its workspace was archived.
async fn remove_worktree_if_unused(
    daemon: &Arc<Daemon>,
    workspace: &WorkspaceRecord,
    head: Option<String>,
    force: bool,
) -> Result<Folder, String> {
    let Some(git) = workspace.git.clone().filter(|g| g.paseo_owned) else {
        return Ok(Folder::Untouched);
    };
    let (asked, root) = (daemon.clone(), PathBuf::from(&git.worktree_root));
    let in_use = move || {
        asked.read(|store| {
            (store.workspaces.iter())
                .any(|(w, _)| git::relative_inside(&root, Path::new(&w.cwd)).is_some())
        })
    };
    if in_use() {
        return Ok(Folder::Untouched);
    }
    let base = daemon.config.worktrees_root();
    let (cwd, id) = (workspace.cwd.clone(), workspace.workspace_id.clone());
    blocking(move || {
        tear_down(Path::new(&cwd), &git, force)?;
        // A teardown can take a minute, and commit; and people work in the
        // folder meanwhile.
        if worktrees::keep_head(&git, &id)? != head {
            return Err("what it has checked out changed while it was torn down".into());
        }
        if in_use() {
            return Ok(Folder::Untouched);
        }
        let repo = git.main_repo_root.as_deref().map(Path::new);
        let delete = if force {
            worktrees::delete
        } else {
            worktrees::delete_clean
        };
        delete(repo, Path::new(&git.worktree_root), &base).map(|()| Folder::Removed)
    })
    .await
}
