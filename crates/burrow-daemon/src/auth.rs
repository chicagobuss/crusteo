//! The daemon password, as Paseo 0.19.1 has it (`daemon.auth.password`;
//! `server/src/server/auth.ts`, `session-admission-auth.ts`,
//! `local-credential.ts`). It is opt-in: with none, every client is let in,
//! as before. With one, a client is let in when
//! - its hello carries it, `auth: {kind: "password", password}`;
//! - its hello carries this run's local credential,
//!   `auth: {kind: "localCredential", token}`, which Burrow writes where only
//!   its owner can read it ([`CredentialFile`]), so commands on this host need
//!   no password: Paseo's CLI reads it from Paseo's home when Burrow holds
//!   Paseo's lock, `burrow` from Burrow's home;
//! - or its upgrade carries the password as a bearer token
//!   (`Authorization: Bearer <password>`, or the `paseo.bearer.<password>`
//!   subprotocol; Paseo's `COMPAT(headerAuth)`), in which case its hello is
//!   not asked for one.
//!
//! Paseo keeps a bcrypt hash; Burrow keeps the password's SHA-256 and
//! compares in constant time. Paseo's own hash in its `config.json` is not
//! read: there is no bcrypt here, so a password set with `paseo daemon
//! set-password` is given to Burrow again (`PASEO_PASSWORD` or
//! `--password-file`).

use std::path::{Path, PathBuf};

use base64::Engine as _;
use burrow_protocol::envelope::RejectReason;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The local credential's file, in Paseo's home and in Burrow's.
pub const CREDENTIAL_FILE: &str = "local-credential";

/// A daemon password. Only its digest is kept.
#[derive(Clone, PartialEq, Eq)]
pub struct Password {
    digest: [u8; 32],
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(..)")
    }
}

impl Password {
    /// `plain`, trimmed as Paseo trims `PASEO_PASSWORD` (`config.ts`
    /// `resolveAuthConfig`); none when that leaves nothing.
    pub fn new(plain: &str) -> Option<Self> {
        let plain = plain.trim();
        (!plain.is_empty()).then(|| Self {
            digest: digest(plain),
        })
    }

    /// Whether `candidate`, as a client sent it, is this password.
    pub fn matches(&self, candidate: &str) -> bool {
        same(&digest(candidate), &self.digest)
    }
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// Equal bytes, compared without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

/// A fresh local credential: 32 random bytes, base64url without padding, as
/// Paseo's `writeLocalCredential` (43 characters, which Paseo's CLI checks).
pub fn new_credential() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Whether a hello's `auth`, when it has one, has the shape Paseo's hello
/// schema allows; a hello whose `auth` does not is not a hello there.
pub fn auth_well_formed(auth: Option<&Value>) -> bool {
    let Some(auth) = auth else {
        return true;
    };
    match auth["kind"].as_str() {
        Some("password") => auth["password"].is_string(),
        Some("localCredential") => auth["token"].is_string(),
        _ => false,
    }
}

/// `resolveSessionAdmission`: whether a hello with `auth` is let in by a
/// daemon with `password` whose local credential is `local`.
pub fn admit(
    password: Option<&Password>,
    local: &str,
    auth: Option<&Value>,
) -> Result<(), RejectReason> {
    let Some(password) = password else {
        return Ok(());
    };
    let Some(auth) = auth else {
        return Err(RejectReason::PasswordRequired);
    };
    let admitted = if auth["kind"] == "localCredential" {
        let token = auth["token"].as_str().unwrap_or_default();
        !local.is_empty() && same(&digest(token), &digest(local))
    } else {
        password.matches(auth["password"].as_str().unwrap_or_default())
    };
    if admitted {
        Ok(())
    } else {
        Err(RejectReason::IncorrectPassword)
    }
}

/// The bearer token an upgrade carries: `Authorization: Bearer <token>`,
/// else a `paseo.bearer.<token>` subprotocol (`extractHttpBearerToken`,
/// `extractWsBearerToken`).
pub fn header_token(authorization: Option<&str>, protocols: Option<&str>) -> Option<String> {
    let from_header = authorization.and_then(|value| {
        let mut parts = value.split_whitespace();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("Bearer"), Some(token), None) => Some(token.to_string()),
            _ => None,
        }
    });
    from_header.or_else(|| {
        let protocol = bearer_protocol(protocols?)?;
        Some(protocol.splitn(3, '.').nth(2)?.to_string())
    })
}

/// The first `paseo.bearer.<token>` among the offered subprotocols
/// (`extractWsBearerProtocol`).
pub fn bearer_protocol(protocols: &str) -> Option<&str> {
    protocols.split(',').map(str::trim).find(|protocol| {
        let mut segments = protocol.split('.');
        segments.next() == Some("paseo")
            && segments.next() == Some("bearer")
            && segments.next().is_some()
    })
}

/// The subprotocol the upgrade answers with (`selectWebSocketProtocol`):
/// without a password, the first offered; with one, the bearer protocol,
/// else none.
pub fn chosen_protocol(protocols: Option<&str>, password: bool) -> Option<String> {
    let protocols = protocols?;
    if password {
        return bearer_protocol(protocols).map(str::to_string);
    }
    (protocols.split(',').map(str::trim))
        .find(|protocol| !protocol.is_empty())
        .map(str::to_string)
}

/// The local credential, written in a home for as long as this is kept:
/// dropping it removes the file when it still holds this run's token.
pub struct CredentialFile {
    path: PathBuf,
    token: String,
}

impl std::fmt::Debug for CredentialFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialFile")
            .field("path", &self.path)
            .field("token", &"..")
            .finish()
    }
}

impl CredentialFile {
    /// Writes `token` to `<home>/local-credential`, readable by its owner
    /// only, through a temporary file renamed into place, as Paseo does.
    pub fn write(home: &Path, token: &str) -> std::io::Result<Self> {
        crate::paseo_lock::private_dir(home)?;
        let path = home.join(CREDENTIAL_FILE);
        let temp = home.join(format!(
            "{CREDENTIAL_FILE}.{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        let written = (|| {
            use std::io::Write as _;
            let mut file = crate::paseo_lock::private_file(&temp)?;
            file.write_all(format!("{token}\n").as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, &path)
        })();
        let _ = std::fs::remove_file(&temp);
        written?;
        Ok(Self {
            path,
            token: token.to_string(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CredentialFile {
    fn drop(&mut self) {
        if read_credential(&self.path).as_deref() == Some(self.token.as_str()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The token in a local-credential file, when it holds one in Paseo's
/// form (`readLocalCredential`).
pub fn read_credential(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let token = text.trim();
    let valid = token.len() == 43
        && (token.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| token.to_string())
}

/// Whether two `host:port` addresses name the same daemon on this host,
/// keeping IPv4 and IPv6 loopback sockets distinct.
pub fn same_listen(a: &str, b: &str) -> bool {
    let normal = |address: &str| {
        let address = address.trim();
        let (host, port) = address.rsplit_once(':')?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let host = match host {
            "127.0.0.1" | "0.0.0.0" | "localhost" => "127.0.0.1",
            "::1" | "::" => "::1",
            other => other,
        };
        Some(format!("{}:{port}", host.to_ascii_lowercase()))
    };
    matches!((normal(a), normal(b)), (Some(a), Some(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn without_a_password_everyone_is_let_in() {
        assert_eq!(admit(None, "", None), Ok(()));
        let wrong = json!({"kind": "password", "password": "nope"});
        assert_eq!(admit(None, "", Some(&wrong)), Ok(()));
    }

    #[test]
    fn with_one_the_hello_must_carry_it_or_the_local_credential() {
        let password = Password::new(" hunter2\n").expect("a password");
        let local = new_credential();
        let ok = |auth: Value| admit(Some(&password), &local, Some(&auth));
        assert_eq!(
            admit(Some(&password), &local, None),
            Err(RejectReason::PasswordRequired)
        );
        assert_eq!(
            ok(json!({"kind": "password", "password": "hunter2"})),
            Ok(())
        );
        assert_eq!(
            ok(json!({"kind": "password", "password": "hunter3"})),
            Err(RejectReason::IncorrectPassword)
        );
        // As sent, not trimmed: Paseo compares the hello's password as it is.
        assert_eq!(
            ok(json!({"kind": "password", "password": " hunter2"})),
            Err(RejectReason::IncorrectPassword)
        );
        assert_eq!(
            ok(json!({"kind": "localCredential", "token": local})),
            Ok(())
        );
        assert_eq!(
            ok(json!({"kind": "localCredential", "token": new_credential()})),
            Err(RejectReason::IncorrectPassword)
        );
        // The password is not a local credential.
        assert_eq!(
            ok(json!({"kind": "localCredential", "token": "hunter2"})),
            Err(RejectReason::IncorrectPassword)
        );
    }

    #[test]
    fn an_empty_password_is_none() {
        assert_eq!(Password::new(""), None);
        assert_eq!(Password::new("  \n"), None);
        assert_eq!(format!("{:?}", Password::new("x")), "Some(Password(..))");
    }

    #[test]
    fn a_hello_auth_must_have_paseos_shape() {
        assert!(auth_well_formed(None));
        assert!(auth_well_formed(Some(
            &json!({"kind": "password", "password": "x"})
        )));
        assert!(auth_well_formed(Some(
            &json!({"kind": "localCredential", "token": "x"})
        )));
        assert!(!auth_well_formed(Some(&json!({"kind": "password"}))));
        assert!(!auth_well_formed(Some(
            &json!({"kind": "token", "token": "x"})
        )));
        assert!(!auth_well_formed(Some(&json!("hunter2"))));
    }

    #[test]
    fn bearer_tokens_come_from_the_header_or_the_subprotocol() {
        assert_eq!(
            header_token(Some("Bearer abc"), None).as_deref(),
            Some("abc")
        );
        assert_eq!(header_token(Some("bearer abc"), None), None);
        assert_eq!(header_token(Some("Bearer a b"), None), None);
        assert_eq!(
            header_token(None, Some("other, paseo.bearer.a.b")).as_deref(),
            Some("a.b")
        );
        assert_eq!(header_token(None, Some("paseo.bearer")), None);
        assert_eq!(
            header_token(Some("Bearer one"), Some("paseo.bearer.two")).as_deref(),
            Some("one")
        );
        assert_eq!(header_token(None, None), None);
    }

    #[test]
    fn the_subprotocol_answered_is_paseos() {
        let offered = Some("chat, paseo.bearer.pw");
        assert_eq!(chosen_protocol(offered, false).as_deref(), Some("chat"));
        assert_eq!(
            chosen_protocol(offered, true).as_deref(),
            Some("paseo.bearer.pw")
        );
        assert_eq!(chosen_protocol(Some("chat"), true), None);
        assert_eq!(chosen_protocol(None, false), None);
    }

    #[test]
    fn a_credential_is_43_url_safe_characters() {
        let token = new_credential();
        assert_eq!(token.len(), 43, "{token}");
        assert_ne!(token, new_credential());
    }

    #[test]
    fn the_credential_file_is_the_owners_and_goes_with_the_run() {
        let home = std::env::temp_dir().join(format!("burrow-auth-{}", uuid::Uuid::new_v4()));
        let token = new_credential();
        let file = CredentialFile::write(&home, &token).expect("written");
        assert_eq!(
            read_credential(file.path()).as_deref(),
            Some(token.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let path = file.path().to_path_buf();
        drop(file);
        assert!(!path.exists(), "removed at stop");
        // One another run wrote since is left alone.
        let file = CredentialFile::write(&home, &token).expect("written");
        let later = new_credential();
        std::fs::write(&path, format!("{later}\n")).unwrap();
        drop(file);
        assert_eq!(read_credential(&path).as_deref(), Some(later.as_str()));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn listen_addresses_compare_with_loopback_spelled_any_way() {
        assert!(same_listen("127.0.0.1:6767", "localhost:6767"));
        assert!(!same_listen("[::1]:6767", "127.0.0.1:6767"));
        assert!(same_listen("[::1]:6767", "[::]:6767"));
        assert!(same_listen("0.0.0.0:6767", "localhost:6767"));
        assert!(!same_listen("127.0.0.1:6767", "127.0.0.1:6797"));
        assert!(!same_listen("10.0.0.5:6767", "127.0.0.1:6767"));
        assert!(same_listen("Buildbox:6767", "buildbox:6767"));
    }
}
