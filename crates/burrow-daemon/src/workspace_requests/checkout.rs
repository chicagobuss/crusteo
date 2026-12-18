//! `checkout_status_request`: a directory's git state, as Paseo's
//! `CheckoutSession.handleStatusRequest` reports it (`getCheckoutStatus`).
//!
//! Paseo's app asks this of every host, whatever its features say. Its
//! sidebar reads it before archiving a worktree workspace (dirty files,
//! commits not on the upstream), and refuses the archive when the answer is
//! an error. The answer here is the status alone: no diffs, no forge links,
//! and no `checkout_status_update` while it changes.

use std::path::Path;

use burrow_protocol::envelope::session;
use serde::Deserialize;
use serde_json::{Value, json};

use super::blocking;
use crate::{git, worktrees};

/// Git may not take locks for a read, as Paseo's `READ_ONLY_GIT_ENV`.
const READ_ONLY: &[(&str, &str)] = &[("GIT_OPTIONAL_LOCKS", "0")];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CheckoutStatus {
    request_id: String,
    cwd: String,
}

pub(super) async fn checkout_status(request: CheckoutStatus) -> Vec<Value> {
    let dir = git::expand_tilde(&request.cwd);
    let mut payload = blocking(move || status(Path::new(&dir))).await;
    // The directory as asked, not as expanded.
    payload["cwd"] = request.cwd.into();
    payload["requestId"] = request.request_id.into();
    vec![session("checkout_status_response", payload)]
}

/// Not a git checkout (or git is missing, or the directory is gone): no
/// error, as Paseo answers it.
fn not_git(error: Value) -> Value {
    json!({
        "isGit": false, "isPaseoOwnedWorktree": false,
        "repoRoot": null, "currentBranch": null, "isDirty": null, "baseRef": null,
        "aheadBehind": null, "aheadOfOrigin": null, "behindOfOrigin": null,
        "hasRemote": false, "remoteUrl": null, "error": error,
    })
}

/// A git command failed: Paseo's catch, an error the sidebar will not archive
/// past, rather than a checkout that looks clean.
fn failed(message: String) -> Value {
    not_git(json!({"code": "UNKNOWN", "message": message}))
}

fn status(dir: &Path) -> Value {
    let Some(facts) = git::probe(dir) else {
        let mut payload = not_git(Value::Null);
        payload["upstreamState"] = "none".into();
        payload["firstPushRemote"] = Value::Null;
        return payload;
    };
    let read = |args: &[&str]| git::run(dir, args, READ_ONLY, git::DEFAULT_TIMEOUT);
    // Untracked files count even when git is set not to show them: an archive
    // the user confirms deletes them.
    let dirty = match read(&["status", "--porcelain", "--untracked-files=normal"]) {
        Ok(output) if output.ok() => !output.stdout.trim().is_empty(),
        Ok(output) => return failed(output.stderr.trim().to_string()),
        Err(error) => return failed(error),
    };
    let branch = facts.branch.as_deref();
    let config = |key: &str| git::read(dir, &["config", "--get", key]);
    let upstream = branch.map_or(Upstream::None, |branch| upstream(dir, branch));
    let first_push_remote = branch.and_then(|branch| {
        let remote = config(&format!("branch.{branch}.pushRemote"))
            .or_else(|| config("remote.pushDefault"))
            .or_else(|| config(&format!("branch.{branch}.remote")))
            .unwrap_or_else(|| "origin".into());
        (remote == "origin" && facts.remote_url.is_some()).then_some(remote)
    });
    // A worktree Burrow (or Paseo) cut keeps the ref it was cut from.
    let base_ref_exact = worktrees::read_metadata(Path::new(&facts.worktree_root))
        .and_then(|metadata| {
            metadata["baseRef"]
                .as_str()
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|base| !base.is_empty());
    let ahead_behind = match (&base_ref_exact, branch) {
        (Some(base), Some(branch)) => ahead_behind(dir, base, branch),
        _ => None,
    };
    let (upstream_ref, ahead, behind, state) = match &upstream {
        Upstream::Tracked {
            reference,
            ahead,
            behind,
        } => (json!(reference), json!(ahead), json!(behind), "tracked"),
        other => (Value::Null, Value::Null, Value::Null, other.state()),
    };
    // An ordinary checkout has no stored base. Paseo still names one (the
    // default branch) so review's All changes has a ref to send back.
    let display_base = base_ref_exact
        .as_deref()
        .map(branch_name_from_ref)
        .or_else(|| worktrees::default_branch(dir));
    let owned = base_ref_exact.is_some();
    let main_repo_root = match (&facts.main_repo_root, owned) {
        (Some(main), _) => json!(main),
        (None, true) => json!(facts.worktree_root),
        (None, false) => Value::Null,
    };
    json!({
        "isGit": true,
        "isPaseoOwnedWorktree": owned,
        "repoRoot": facts.worktree_root,
        "mainRepoRoot": main_repo_root,
        "currentBranch": branch,
        "isDirty": dirty,
        "baseRef": display_base,
        "baseRefExact": base_ref_exact,
        "aheadBehind": ahead_behind,
        "upstreamRef": upstream_ref,
        "aheadOfOrigin": ahead,
        "behindOfOrigin": behind,
        "upstreamState": state,
        "hasRemote": facts.remote_url.is_some(),
        "remoteUrl": facts.remote_url,
        "firstPushRemote": first_push_remote,
        "error": null,
    })
}

/// How a branch relates to its upstream, Paseo's `resolveUpstreamStatus`.
#[derive(Debug, PartialEq, Eq)]
enum Upstream {
    Tracked {
        reference: String,
        ahead: u64,
        behind: u64,
    },
    /// Never pushed: Push does a first push.
    None,
    /// Its remote-tracking ref is gone, as after the remote branch was deleted.
    Gone,
    Unknown,
}

impl Upstream {
    fn state(&self) -> &'static str {
        match self {
            Upstream::Tracked { .. } => "tracked",
            Upstream::None => "none",
            Upstream::Gone => "gone",
            Upstream::Unknown => "unknown",
        }
    }
}

fn upstream(dir: &Path, branch: &str) -> Upstream {
    let format = "--format=%(upstream)%00%(upstream:track,nobracket)";
    let reference = format!("refs/heads/{branch}");
    let output = match git::run(
        dir,
        &["for-each-ref", format, &reference],
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
    ) {
        Ok(output) if output.ok() => output.stdout,
        _ => return Upstream::Unknown,
    };
    let configured_remote = || {
        git::read(
            dir,
            &["config", "--get", &format!("branch.{branch}.remote")],
        )
    };
    parse_upstream(&output, configured_remote)
}

fn parse_upstream(line: &str, configured_remote: impl FnOnce() -> Option<String>) -> Upstream {
    let line = line.trim_end_matches(['\n', '\r']);
    let (reference, track) = line.split_once('\0').unwrap_or((line, ""));
    let (reference, track) = (reference.trim(), track.trim());
    if reference.is_empty() {
        return if configured_remote().is_some() {
            Upstream::Unknown
        } else {
            Upstream::None
        };
    }
    if track == "gone" {
        return Upstream::Gone;
    }
    let count = |word: &str| {
        track
            .split(',')
            .filter_map(|part| part.trim().strip_prefix(word))
            .find_map(|n| n.trim().parse().ok())
            .unwrap_or(0)
    };
    Upstream::Tracked {
        reference: reference.to_string(),
        ahead: count("ahead "),
        behind: count("behind "),
    }
}

/// Commits on `branch` and not on `base`, and the other way round; `None`
/// when git cannot compare them.
fn ahead_behind(dir: &Path, base: &str, branch: &str) -> Option<Value> {
    let range = format!("{base}...{branch}");
    let output = git::run(
        dir,
        &["rev-list", "--left-right", "--count", &range],
        READ_ONLY,
        git::DEFAULT_TIMEOUT,
    )
    .ok()
    .filter(git::Output::ok)?;
    let mut counts = output.stdout.split_whitespace().map(str::parse::<u64>);
    let behind = counts.next()?.ok()?;
    let ahead = counts.next()?.ok()?;
    Some(json!({"ahead": ahead, "behind": behind}))
}

/// The name clients label a base ref with, Paseo's `branchNameFromRef`.
fn branch_name_from_ref(reference: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_reads_as_paseo_reads_it() {
        let none = || None;
        let set = || Some("origin".to_string());
        assert_eq!(parse_upstream("\0\n", none), Upstream::None);
        assert_eq!(parse_upstream("\0", set), Upstream::Unknown);
        assert_eq!(
            parse_upstream("refs/remotes/origin/x\0gone\n", none),
            Upstream::Gone
        );
        assert_eq!(
            parse_upstream("refs/remotes/origin/x\0ahead 2, behind 3\n", none),
            Upstream::Tracked {
                reference: "refs/remotes/origin/x".into(),
                ahead: 2,
                behind: 3
            }
        );
        assert_eq!(
            parse_upstream("refs/remotes/origin/x\0\n", none),
            Upstream::Tracked {
                reference: "refs/remotes/origin/x".into(),
                ahead: 0,
                behind: 0
            }
        );
    }

    #[test]
    fn base_refs_show_by_branch_name() {
        assert_eq!(branch_name_from_ref("refs/heads/main"), "main");
        assert_eq!(branch_name_from_ref("refs/remotes/origin/main"), "main");
        assert_eq!(
            branch_name_from_ref("refs/remotes/fork/feature/x"),
            "feature/x"
        );
        assert_eq!(branch_name_from_ref("origin/main"), "main");
        assert_eq!(branch_name_from_ref("feature/x"), "feature/x");
    }
}
