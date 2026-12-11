//! The state directory (`BURROW_HOME`): the daemon's identity, so a restart
//! keeps its `serverId` and clients keep treating it as the same host, and
//! its records, timelines, prompt images and worktrees.
//!
//! A home given with `--home` or `BURROW_HOME` is used as it is; otherwise
//! it is `~/.burrow`.

use std::path::{Path, PathBuf};

use crate::ids;

/// The default home's folder, in the user's home.
pub const DIR: &str = ".burrow";

/// `$BURROW_HOME`, used as it is; else `~/.burrow`.
pub fn default_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("BURROW_HOME") {
        return Some(PathBuf::from(home));
    }
    let user = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(Path::new(&user).join(DIR))
}

/// The state directory, for a command that only reads a file in it: the
/// same as [`default_home`], which no longer changes anything either.
pub fn existing_home() -> Option<PathBuf> {
    default_home()
}

/// Reads `<home>/server-id`, creating it on first run.
pub fn server_id(home: &Path) -> std::io::Result<String> {
    let path = home.join("server-id");
    match std::fs::read_to_string(&path) {
        Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_string()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let id = ids::server_id();
    write_server_id(home, &id)?;
    Ok(id)
}

/// Writes `<home>/server-id`. Write then rename, so a crash never leaves a
/// half-written identity.
pub fn write_server_id(home: &Path, id: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let temp = home.join("server-id.tmp");
    std::fs::write(&temp, id)?;
    std::fs::rename(&temp, home.join("server-id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_id_is_stable() {
        let dir = std::env::temp_dir().join(format!("burrow-home-{}", ids::agent_id()));
        let first = server_id(&dir).unwrap();
        assert!(first.starts_with("srv_"));
        assert_eq!(server_id(&dir).unwrap(), first);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
