//! Secrets kept in files: read only when nobody but the file's owner can
//! read them, as ssh treats a private key, and written so.
//!
//! On Unix that is the file's mode. On Windows it is not checked: a file in
//! the user's profile inherits an ACL that allows only the user, SYSTEM and
//! Administrators, and Burrow trusts that (a known issue of the install
//! guide).

use std::io::{Read as _, Write as _};
use std::path::Path;

/// The text of `path`. `None` when there is no file. Refused when others
/// than its owner can read it: `chmod 600` it.
pub fn read(path: &Path) -> Result<Option<String>, String> {
    let failed = |err: std::io::Error| format!("{}: {err}", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} must not be a symlink", path.display()));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(failed(err)),
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(parent_meta) = std::fs::metadata(parent)
        {
            let pmode = parent_meta.permissions().mode();
            if pmode & 0o022 != 0 && pmode & 0o1000 == 0 {
                return Err(format!(
                    "{} is in a directory writable by others; run chmod 700 on {}",
                    path.display(),
                    parent.display()
                ));
            }
        }
    }
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(failed(err)),
    };
    // The file opened, not whatever is at the path by now.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata().map_err(failed)?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        if let Some(uid) = current_uid()
            && meta.uid() != uid
        {
            return Err(format!("{} is not owned by this user", path.display()));
        }
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} can be read by others than its owner; run chmod 600 on it",
                path.display()
            ));
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(failed)?;
    Ok(Some(text))
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    let out = std::process::Command::new("id").arg("-u").output().ok()?;
    if !out.status.success() {
        return None;
    }
    std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()
}

/// Writes `text` to a new file at `path` that only its owner can read
/// (mode 600 on Unix). Fails when something is at `path` already.
pub fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Makes the folder `path`, or makes one that is there, its owner's alone
/// (mode 700 on Unix): for what agents and people wrote, whatever wrote it.
pub fn folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// `name` in the system's temporary folder, its owner's alone, and no other
/// user's: that folder is shared on Unix.
pub fn temp_folder(name: &str) -> std::io::Result<std::path::PathBuf> {
    #[cfg(unix)]
    let name = &format!("{name}-{}", current_uid().unwrap_or_default());
    let path = std::env::temp_dir().join(name);
    folder(&path)?;
    Ok(path)
}

/// Whether two environment variable names are one variable: the same, and
/// on Windows, where names are not case-sensitive, the same in any case.
pub fn same_env_key(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_written_for_its_owner_and_read_back() {
        let dir = std::env::temp_dir().join(format!("burrow-owner-only-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = dir.join("secret");
        let _ = std::fs::remove_file(&file);
        assert_eq!(read(&file), Ok(None), "no file yet");
        write_new(&file, "s3cret\n").unwrap();
        assert_eq!(read(&file), Ok(Some("s3cret\n".into())));
        assert!(write_new(&file, "again").is_err(), "never over another");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert!(read(&file).unwrap_err().contains("chmod 600"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_others_could_read_is_closed_to_them() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = std::env::temp_dir().join(format!("burrow-folder-{}", std::process::id()));
        folder(&dir.join("new")).unwrap();
        assert_eq!(mode(&dir.join("new")), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        folder(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn env_keys_compare_as_the_platform_does() {
        assert!(same_env_key("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"));
        assert_eq!(
            same_env_key("anthropic_api_key", "ANTHROPIC_API_KEY"),
            cfg!(windows)
        );
    }
}
