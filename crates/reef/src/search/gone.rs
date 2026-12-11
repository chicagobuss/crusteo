//! Agents deleted on their hosts, which Find never shows again, whatever a
//! backend sends back: one that has not honoured `forget` yet still has
//! them. The recorder says when it finds one deleted (the same check that
//! sends sinks `forget`), and the list is kept in the data dir, so it holds
//! across restarts.
//!
//! An agent counts as deleted here only once that is on disk: one that
//! could not be saved is not taken as deleted, and the recorder asks again,
//! rather than one that seemed forgotten coming back after a restart. Saving
//! syncs to disk, so callers do it off Reef's own task.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};

/// The file, in the data dir's `search` folder.
pub const FILE: &str = "forgotten.json";

type Key = (String, String);

#[derive(Debug, Default)]
pub struct Gone {
    path: Option<PathBuf>,
    agents: RwLock<BTreeSet<Key>>,
    /// Memory has deletions not yet synced to `path`.
    dirty: AtomicBool,
    /// `path` existed at startup but could not be read or parsed.
    unreadable: Option<String>,
    /// Held while the file is written, so two deletions do not race.
    writing: Mutex<()>,
}

impl Gone {
    /// The list kept at `path`, or one kept in memory. A file that does not
    /// read is left intact and noted, rather than replaced with an empty list,
    /// so external backends stay off until it is recovered.
    pub fn load(path: Option<PathBuf>) -> Self {
        let (agents, unreadable) = match path.as_deref() {
            None => (BTreeSet::new(), None),
            Some(path) => match std::fs::read(path) {
                Ok(bytes) => {
                    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                    match serde_json::from_slice::<BTreeSet<Key>>(json) {
                        Ok(agents) => (agents, None),
                        Err(err) => {
                            eprintln!(
                                "reef: {}: {err}; Find's external backends stay off until the \
                                 deleted-agents list is recovered",
                                path.display()
                            );
                            (BTreeSet::new(), Some(format!("{}: {err}", path.display())))
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (BTreeSet::new(), None),
                Err(err) => {
                    eprintln!(
                        "reef: {}: {err}; Find's external backends stay off until the \
                         deleted-agents list is recovered",
                        path.display()
                    );
                    (BTreeSet::new(), Some(format!("{}: {err}", path.display())))
                }
            },
        };
        Self {
            path,
            agents: RwLock::new(agents),
            dirty: AtomicBool::new(false),
            unreadable,
            writing: Mutex::new(()),
        }
    }

    pub fn unreadable(&self) -> Option<&str> {
        self.unreadable.as_deref()
    }

    pub fn dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    /// Marks an agent deleted in memory at once without touching disk.
    pub fn remember(&self, host: &str, agent: &str) {
        let key = (host.to_string(), agent.to_string());
        let mut agents = self.agents.write().unwrap_or_else(|p| p.into_inner());
        if agents.insert(key) && self.path.is_some() {
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    /// An agent deleted on its host: kept in memory at once, then saved to
    /// disk so a write failure still excludes it from search while retried.
    pub fn insert(&self, host: &str, agent: &str) -> Result<(), String> {
        let key = (host.to_string(), agent.to_string());
        if self.contains(host, agent) && !self.dirty() {
            return Ok(());
        }
        let _writing = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        let next = {
            let mut agents = self.agents.write().unwrap_or_else(|p| p.into_inner());
            if agents.insert(key) && self.path.is_some() {
                self.dirty.store(true, Ordering::SeqCst);
            }
            agents.clone()
        };
        if let Some(why) = &self.unreadable {
            return Err(format!(
                "Find's list of deleted agents could not be read at startup ({why})"
            ));
        }
        if self.dirty()
            && let Some(path) = &self.path
        {
            write_private(path, &next)?;
            if self.agents.read().unwrap_or_else(|p| p.into_inner()).len() == next.len() {
                self.dirty.store(false, Ordering::SeqCst);
            }
        }
        Ok(())
    }

    /// Writes any deletions held only in memory to disk.
    pub fn flush(&self) -> Result<(), String> {
        if !self.dirty() {
            return Ok(());
        }
        let _writing = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        if !self.dirty() {
            return Ok(());
        }
        if let Some(why) = &self.unreadable {
            return Err(format!(
                "Find's list of deleted agents could not be read at startup ({why})"
            ));
        }
        let next = self
            .agents
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(path) = &self.path {
            write_private(path, &next)?;
        }
        if self.agents.read().unwrap_or_else(|p| p.into_inner()).len() == next.len() {
            self.dirty.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn contains(&self, host: &str, agent: &str) -> bool {
        let agents = self.agents.read().unwrap_or_else(|p| p.into_inner());
        agents.contains(&(host.to_string(), agent.to_string()))
    }

    /// Drops from an answer the hits and agents of deleted agents, and
    /// those that do not say whose they are. Withholds an `answer` prose
    /// reply when any cited hit or agent was deleted. Returns whether
    /// anything was removed or withheld.
    pub fn filter(&self, answer: &mut serde_json::Value) -> bool {
        let agents = self.agents.read().unwrap_or_else(|p| p.into_inner());
        let mut removed = false;
        let mut cited_deleted = false;
        for list in ["hits", "agents"] {
            if let Some(items) = answer.get_mut(list).and_then(|v| v.as_array_mut()) {
                items.retain(
                    |item| match (item["host"].as_str(), item["agent_id"].as_str()) {
                        (Some(host), Some(agent)) => {
                            let deleted = agents.contains(&(host.to_string(), agent.to_string()));
                            if deleted {
                                cited_deleted = true;
                                removed = true;
                            }
                            !deleted
                        }
                        _ => {
                            removed = true;
                            false
                        }
                    },
                );
            }
        }
        if cited_deleted
            && let Some(fields) = answer.as_object_mut()
            && fields.get("answer").is_some_and(|v| !v.is_null())
        {
            fields.remove("answer");
            const WITHHELD: &str = "The answer cited a deleted agent and was withheld";
            let note = match fields.get("note").and_then(|v| v.as_str()) {
                Some(own) if !own.is_empty() && !own.contains(WITHHELD) => {
                    format!("{own}; {WITHHELD}")
                }
                Some(own) if !own.is_empty() => own.to_string(),
                _ => WITHHELD.to_string(),
            };
            fields.insert("note".into(), serde_json::Value::String(note));
            removed = true;
        }
        removed
    }
}

/// Writes the list, synced, as the owner's alone on Unix: whose agents
/// were deleted is the fleet's own business.
fn write_private(path: &Path, agents: &BTreeSet<Key>) -> Result<(), String> {
    use std::io::Write;
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(agents).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    written.map_err(|err| format!("{}: {err}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|err| format!("{}: {err}", path.display()))?;
    #[cfg(unix)]
    if let Some(dir) = dir {
        let synced = std::fs::File::open(dir).and_then(|dir| dir.sync_all());
        synced.map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!("reef-gone-{}", crate::config::new_token().unwrap()))
    }

    #[test]
    fn a_deleted_agent_stays_gone_across_a_restart() {
        let dir = dir();
        let path = dir.join(FILE);
        let gone = Gone::load(Some(path.clone()));
        gone.insert("box", "agt_1").unwrap();
        assert!(gone.contains("box", "agt_1"));
        assert!(!gone.contains("box", "agt_2"));
        let again = Gone::load(Some(path.clone()));
        assert!(again.contains("box", "agt_1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut answer = json!({
            "hits": [ { "host": "box", "agent_id": "agt_1" }, { "host": "box", "agent_id": "agt_2" },
                      { "snippet": "whose?" } ],
            "agents": [ { "host": "box", "agent_id": "agt_1", "reason": "x" } ],
            "answer": "withheld",
        });
        assert!(again.filter(&mut answer));
        assert_eq!(
            answer["hits"],
            json!([{ "host": "box", "agent_id": "agt_2" }])
        );
        assert_eq!(answer["agents"], json!([]));
        assert!(answer["answer"].is_null(), "{answer}");
        assert!(
            answer["note"]
                .as_str()
                .is_some_and(|n| n.contains("withheld")),
            "{answer}"
        );

        let mut clean = json!({
            "hits": [ { "host": "box", "agent_id": "agt_2" } ],
            "agents": [ { "host": "box", "agent_id": "agt_2", "reason": "y" } ],
            "answer": "kept",
        });
        assert!(!again.filter(&mut clean));
        assert_eq!(clean["answer"], "kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_failure_still_excludes_the_agent_and_retries() {
        let dir = dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let gone = Gone::load(Some(path.clone()));
        // Blocking the temp file makes saving fail without leaving a corrupt main file.
        let tmp = path.with_extension("json.tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(gone.insert("box", "agt_1").is_err());
        assert!(gone.contains("box", "agt_1"));
        assert!(gone.dirty());

        std::fs::remove_dir(&tmp).unwrap();
        gone.flush().unwrap();
        assert!(!gone.dirty());
        let again = Gone::load(Some(path));
        assert!(again.contains("box", "agt_1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_file_stays_intact_and_refuses_overwrite() {
        let dir = dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        std::fs::write(&path, "{not valid json").unwrap();
        let gone = Gone::load(Some(path.clone()));
        assert!(gone.unreadable().is_some());
        assert!(gone.insert("box", "agt_1").is_err());
        assert!(gone.contains("box", "agt_1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not valid json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
