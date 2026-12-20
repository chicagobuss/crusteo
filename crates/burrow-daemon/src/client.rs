//! The client behind Burrow's own commands (`burrow status`, `burrow ls`, …):
//! one WebSocket connection to a running Burrow (or any daemon that speaks
//! Paseo's protocol), said hello to as Paseo's CLI does, with each request
//! answered by its id.

use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_client::{Transport, ssh, tls};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

/// How long connecting, the hello and an ordinary request may each take.
pub const WAIT: Duration = Duration::from_secs(10);

/// How long connecting through SSH may take: ssh may make two hops and a
/// key exchange first.
const SSH_WAIT: Duration = Duration::from_secs(30);

/// Paseo's port, used when an address names none.
pub const DEFAULT_PORT: u16 = 6767;

type Ws = WebSocketStream<Box<dyn Transport>>;

/// A connection a hello has been answered on.
pub struct Client {
    ws: Ws,
    /// Where it is connected, as messages name it.
    url: String,
    /// The daemon's `server_info` payload.
    pub info: Value,
}

/// `host`, `host:port`, `ws://host:port/ws`, `tcp://host:port?…`: the
/// `host:port` to dial. An `ssh://` or `wss://` address is kept as it is.
pub fn endpoint(address: &str) -> String {
    let address = address.trim();
    if address.starts_with("ssh://") || tls::Target::parse(address).is_some() {
        return address.to_string();
    }
    let address = match address.strip_prefix("tcp://") {
        Some(rest) => rest.split('?').next().unwrap_or_default(),
        None => address,
    };
    let bare = address
        .trim_start_matches("ws://")
        .trim_end_matches('/')
        .trim_end_matches("/ws");
    let has_port = match bare.rsplit_once(':') {
        // `[v6]` alone has colons but no port; `[v6]:port` and `host:port` do.
        Some((head, port)) => {
            port.parse::<u16>().is_ok() && (!head.contains(':') || head.ends_with(']'))
        }
        None => false,
    };
    if has_port {
        bare.to_string()
    } else {
        format!("{bare}:{DEFAULT_PORT}")
    }
}

/// What a hello proves itself with to a daemon that has a password, as
/// Paseo's CLI sends it (`resolveDaemonCredential`).
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// The daemon's password.
    Password(String),
    /// The local credential of the daemon running on this host.
    Local(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Credential::Password(_) => "Password(..)",
            Credential::Local(_) => "Local(..)",
        })
    }
}

impl Credential {
    fn hello_auth(&self) -> Value {
        match self {
            Credential::Password(password) => json!({"kind": "password", "password": password}),
            Credential::Local(token) => json!({"kind": "localCredential", "token": token}),
        }
    }
}

/// Whether `address` asks for TLS as Paseo's CLI does (`tcp://…?ssl=true|1`).
/// Burrow's takes `wss://` instead, and refuses this one rather than strip
/// the TLS and send credentials in the clear.
pub fn requests_paseo_tls(address: &str) -> bool {
    let Some(query) = address
        .trim()
        .strip_prefix("tcp://")
        .and_then(|rest| rest.split_once('?'))
        .map(|(_, q)| q)
    else {
        return false;
    };
    query.split('&').any(|pair| {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        key.eq_ignore_ascii_case("ssl") && (value.eq_ignore_ascii_case("true") || value == "1")
    })
}

/// Why [`requests_paseo_tls`] addresses are refused.
pub const PASEO_TLS: &str = "`ssl=true` addresses are not supported: use \
     wss://host:port?pin=sha256-… (`burrow pin` on that host prints the pin)";

/// Replaces any `password=` query parameter value in `host` with `REDACTED`
/// so CLI errors and hints never print a daemon password.
pub fn redact_host_uri(host: &str) -> String {
    let Some((base, query)) = host.split_once('?') else {
        return host.to_string();
    };
    let redacted: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if key.eq_ignore_ascii_case("password") => {
                format!("{key}=REDACTED")
            }
            _ => pair.to_string(),
        })
        .collect();
    format!("{base}?{}", redacted.join("&"))
}

/// Whether `home` is safe to trust a discovery lock from on Unix: owned by
/// this user and not writable by others (unless sticky).
#[cfg(unix)]
fn trusted_state_dir(home: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::metadata(home) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let mode = meta.permissions().mode();
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        return false;
    }
    if let Ok(self_meta) = std::fs::metadata("/proc/self")
        && meta.uid() != self_meta.uid()
    {
        return false;
    }
    true
}

#[cfg(not(unix))]
fn trusted_state_dir(_home: &Path) -> bool {
    true
}

/// What `burrow` gives the daemon at `endpoint`, as Paseo's CLI chooses
/// (`cli/src/utils/client.ts` `resolveDaemonCredential`): a password in the
/// address (`tcp://host:port?password=…`), else `password` (from
/// `PASEO_PASSWORD`, trimmed), else the local credential of a daemon on this
/// host listening there: each of `homes` is a state directory and its lock
/// file, whose `local-credential` is read when the lock's address is
/// `endpoint`'s.
pub fn credential_for(
    address: Option<&str>,
    password: Option<String>,
    endpoint: &str,
    homes: &[(&Path, &str)],
) -> Option<Credential> {
    if let Some(password) = address.and_then(address_password) {
        return Some(Credential::Password(password));
    }
    if let Some(password) = password
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
    {
        return Some(Credential::Password(password));
    }
    homes.iter().find_map(|(home, lock)| {
        if !trusted_state_dir(home) {
            return None;
        }
        let listen = crate::paseo_lock::running_listen_in(home, lock)?;
        crate::auth::same_listen(&listen, endpoint)
            .then(|| crate::auth::read_credential(&home.join(crate::auth::CREDENTIAL_FILE)))
            .flatten()
            .map(Credential::Local)
    })
}

/// The `password` of a `tcp://host:port?password=…` address.
fn address_password(address: &str) -> Option<String> {
    let query = address.trim().strip_prefix("tcp://")?.split_once('?')?.1;
    let value = (query.split('&')).find_map(|pair| pair.strip_prefix("password="))?;
    let value = percent_decoded(value);
    (!value.is_empty()).then_some(value)
}

/// `%XX` escapes and `+` decoded, as a URL's query value is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes.get(at + 1..at + 3))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], escaped) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                at += 1;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Client {
    /// Connects to `endpoint` (`host:port`, `wss://…`, or `ssh://…` through ssh) and
    /// waits for the hello's answer.
    pub async fn connect(endpoint: &str) -> Result<Client, String> {
        Self::connect_with(endpoint, None).await
    }

    /// [`Client::connect`], with the hello giving `credential`.
    pub async fn connect_with(
        endpoint: &str,
        credential: Option<&Credential>,
    ) -> Result<Client, String> {
        if requests_paseo_tls(endpoint) {
            return Err(PASEO_TLS.into());
        }
        let (mut ws, url) = if let Some(target) = tls::Target::parse(endpoint) {
            let target = target.map_err(|err| format!("{}: {err}", redact_host_uri(endpoint)))?;
            (over_tls(&target).await?, target.url().to_string())
        } else {
            match ssh::Target::parse(endpoint) {
                Some(target) => {
                    let target =
                        target.map_err(|err| format!("{}: {err}", redact_host_uri(endpoint)))?;
                    (through_ssh(endpoint, &target).await?, endpoint.to_string())
                }
                None => {
                    let url = format!("ws://{endpoint}/ws");
                    (direct(endpoint, &url).await?, url)
                }
            }
        };
        let mut hello = json!({
            "type": "hello", "clientId": format!("cid_burrow_cli_{}", std::process::id()),
            "clientType": "cli", "protocolVersion": 1,
            "appVersion": concat!("burrow-cli-", env!("CARGO_PKG_VERSION")),
            // As Paseo's CLI since 0.17.2: it knows the active-turn
            // behaviours, and reads a send's receipt; and as its client
            // since 0.18, it reads provider switches in a timeline; and it
            // is told why a hello is refused.
            "capabilities": {
                burrow_protocol::hello::capability::AGENT_ACTIVE_TURN_BEHAVIORS: true,
                burrow_protocol::hello::capability::TIMELINE_PROVIDER_SWITCHES: true,
                burrow_protocol::hello::capability::HELLO_REJECTION: true,
            },
        });
        if let Some(credential) = credential {
            hello["auth"] = credential.hello_auth();
        }
        if let Err(err) = ws.send(Message::text(hello.to_string())).await {
            return Err(dropped(&url, &err.to_string()));
        }
        let mut client = Client {
            ws,
            url,
            info: Value::Null,
        };
        let info = client
            .next_message(Some(WAIT), |message| {
                message["payload"]["status"] == "server_info"
            })
            .await?;
        client.info = info["payload"].clone();
        Ok(client)
    }

    /// Where it is connected: `ws://host:port/ws`, its `wss://` like, or the
    /// `ssh://` address.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Sends `message` (a session message, without its `requestId`) and
    /// returns the payload of the reply that carries its id. An `rpc_error`
    /// reply is an error with its message. `within` bounds the wait; `None`
    /// waits as long as the reply takes (`wait_for_finish_request`).
    pub async fn request(
        &mut self,
        mut message: Value,
        within: Option<Duration>,
    ) -> Result<Value, String> {
        // Not counted from 1: every run would send the same ids, and Paseo
        // keys a create on its id (see paseo_client::new_request_id).
        let id = format!("burrow-cli-{}", uuid::Uuid::new_v4().simple());
        message["requestId"] = id.clone().into();
        let kind = message["type"].as_str().unwrap_or("request").to_string();
        let frame = json!({"type": "session", "message": message});
        if let Err(err) = self.ws.send(Message::text(frame.to_string())).await {
            return Err(dropped(&self.url, &err.to_string()));
        }
        let reply = self
            .next_message(within, |message| {
                message["payload"]["requestId"] == id.as_str()
            })
            .await
            .map_err(|err| format!("{kind}: {err}"))?;
        if reply["type"] == "rpc_error" {
            let what = reply["payload"]["message"]
                .as_str()
                .or_else(|| reply["payload"]["error"].as_str())
                .unwrap_or("the request failed");
            return Err(what.to_string());
        }
        Ok(reply["payload"].clone())
    }

    /// Closes the connection.
    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }

    /// The next session message `wanted` accepts, skipping everything else
    /// the daemon pushes.
    async fn next_message(
        &mut self,
        within: Option<Duration>,
        wanted: impl Fn(&Value) -> bool,
    ) -> Result<Value, String> {
        loop {
            let next = self.ws.next();
            let frame = match within {
                Some(limit) => match timeout(limit, next).await {
                    Ok(frame) => frame,
                    Err(_) => {
                        return Err(format!(
                            "{} took the connection but did not reply in time",
                            self.url
                        ));
                    }
                },
                None => next.await,
            };
            let text = match frame {
                None => return Err(dropped(&self.url, "closed")),
                Some(Err(err)) => return Err(dropped(&self.url, &err.to_string())),
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(close))) => {
                    if let Some(close) = &close
                        && u16::from(close.code)
                            == burrow_protocol::codes::close::PASSWORD_REQUIRED.0
                    {
                        return Err(refused(&self.url, &close.reason));
                    }
                    let why = close.map_or("closed".into(), |c| {
                        format!("closed: {} {}", c.code, c.reason)
                    });
                    return Err(dropped(&self.url, &why));
                }
                Some(Ok(_)) => continue,
            };
            let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            if value["type"] == "hello.rejected" {
                let reason = match value["reason"].as_str() {
                    Some("password_required") => "Password required",
                    Some("incorrect_password") => "Incorrect password",
                    _ => value["reason"].as_str().unwrap_or("rejected"),
                };
                return Err(refused(&self.url, reason));
            }
            if wanted(&value["message"]) {
                return Ok(value["message"].clone());
            }
        }
    }
}

/// The WebSocket to `endpoint` (`host:port`) over TCP.
async fn direct(endpoint: &str, url: &str) -> Result<Ws, String> {
    let dial = async {
        let stream = TcpStream::connect(endpoint).await?;
        let stream: Box<dyn Transport> = Box::new(stream);
        tokio_tungstenite::client_async(url, stream)
            .await
            .map_err(std::io::Error::other)
    };
    answered(url, dial).await
}

/// The WebSocket `dial` opens to `url`, within [`WAIT`] in all.
async fn answered<R>(
    url: &str,
    dial: impl Future<Output = std::io::Result<(Ws, R)>>,
) -> Result<Ws, String> {
    match timeout(WAIT, dial).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(err)) => Err(format!("nothing answers at {url}: {err}")),
        Err(_) => Err(format!("{url} did not answer within {}s", WAIT.as_secs())),
    }
}

async fn over_tls(target: &tls::Target) -> Result<Ws, String> {
    let url = target.url();
    let dial = async {
        let stream: Box<dyn Transport> = Box::new(target.open().await?);
        tokio_tungstenite::client_async(url, stream)
            .await
            .map_err(std::io::Error::other)
    };
    answered(url, dial).await
}

/// The WebSocket to the daemon on `target`'s loopback, through ssh; what
/// ssh said when it fails.
async fn through_ssh(endpoint: &str, target: &ssh::Target) -> Result<Ws, String> {
    let (stream, watch) = ssh::open(target, None).map_err(|err| format!("{endpoint}: {err}"))?;
    let stream: Box<dyn Transport> = Box::new(stream);
    let handshake = tokio_tungstenite::client_async(target.url(), stream);
    let failed = match timeout(SSH_WAIT, handshake).await {
        Ok(Ok((ws, _))) => return Ok(ws),
        Ok(Err(err)) => err.to_string(),
        Err(_) => format!("no answer within {}s", SSH_WAIT.as_secs()),
    };
    let why = watch.failure().await.unwrap_or(failed);
    Err(format!("nothing answers at {endpoint}: {why}"))
}

/// A hello refused for its password, said as Paseo's CLI says it
/// (`describeConnectionRemedy`).
fn refused(url: &str, reason: &str) -> String {
    let remedy = if reason == "Password required" {
        "The daemon requires a password. Set PASEO_PASSWORD and retry."
    } else {
        "The daemon rejected the password. Check PASEO_PASSWORD and retry."
    };
    format!("{url} refused the connection ({reason}). {remedy}")
}

fn dropped(url: &str, why: &str) -> String {
    format!(
        "{url} took the connection and then dropped it ({why}). The daemon runs but its \
         sessions fail: its log says why"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_without_a_port_gets_paseos() {
        assert_eq!(endpoint("buildbox"), "buildbox:6767");
        assert_eq!(endpoint("10.0.0.5"), "10.0.0.5:6767");
        assert_eq!(endpoint("10.0.0.5:6797"), "10.0.0.5:6797");
        assert_eq!(endpoint("ws://127.0.0.1:6767/ws"), "127.0.0.1:6767");
        assert_eq!(endpoint("[::1]"), "[::1]:6767");
        assert_eq!(endpoint("[::1]:6797"), "[::1]:6797");
        assert_eq!(endpoint(" ssh://dev@box "), "ssh://dev@box");
        assert_eq!(endpoint(" wss://box:6797 "), "wss://box:6797");
        assert_eq!(endpoint("tcp://10.0.0.5:6767?password=x"), "10.0.0.5:6767");
    }

    #[test]
    fn a_credential_is_the_addresss_password_then_the_environments_then_the_local_one() {
        let pw = |p: &str| Some(Credential::Password(p.into()));
        let address = Some("tcp://10.0.0.5:6767?ssl=false&password=a%20b+c");
        assert_eq!(credential_for(address, None, "x:1", &[]), pw("a b c"));
        assert_eq!(
            credential_for(address, Some("env".into()), "x:1", &[]),
            pw("a b c")
        );
        assert_eq!(
            credential_for(Some("10.0.0.5"), Some("env".into()), "x:1", &[]),
            pw("env")
        );
        assert_eq!(
            credential_for(Some("10.0.0.5"), Some(String::new()), "x:1", &[]),
            None
        );

        // The local credential of the daemon whose lock names the endpoint.
        let home = std::env::temp_dir().join(format!("burrow-cred-{}", uuid::Uuid::new_v4()));
        crate::paseo_lock::private_dir(&home).unwrap();
        let lock = json!({
            "pid": std::process::id(), "startedAt": crate::clock::now_iso(),
            "hostname": "h", "uid": 0, "listen": "127.0.0.1:6797",
        });
        std::fs::write(home.join("burrow.pid"), lock.to_string()).unwrap();
        let token = crate::auth::new_credential();
        std::fs::write(home.join("local-credential"), format!("{token}\n")).unwrap();
        let homes = [(home.as_path(), "burrow.pid")];
        assert_eq!(
            credential_for(None, None, "localhost:6797", &homes),
            Some(Credential::Local(token.clone()))
        );
        assert_eq!(credential_for(None, None, "127.0.0.1:6767", &homes), None);
        assert_eq!(
            credential_for(None, Some("env".into()), "localhost:6797", &homes),
            pw("env")
        );
        // Whitespace-only PASEO_PASSWORD falls back to local credential, and
        // surrounding whitespace is trimmed to match the daemon.
        assert_eq!(
            credential_for(None, Some("  \n".into()), "localhost:6797", &homes),
            Some(Credential::Local(token.clone()))
        );
        assert_eq!(
            credential_for(None, Some(" env\n".into()), "localhost:6797", &homes),
            pw("env")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn tls_requests_are_detected_and_passwords_are_redacted() {
        assert!(requests_paseo_tls(
            "tcp://10.0.0.5:6767?ssl=true&password=pw"
        ));
        assert!(requests_paseo_tls("tcp://10.0.0.5:6767?SSL=1"));
        assert!(!requests_paseo_tls(
            "tcp://10.0.0.5:6767?ssl=false&password=pw"
        ));
        assert!(!requests_paseo_tls("ws://10.0.0.5:6767/ws"));
        assert_eq!(
            redact_host_uri("tcp://10.0.0.5:6767?ssl=false&password=s3cret"),
            "tcp://10.0.0.5:6767?ssl=false&password=REDACTED"
        );
        assert_eq!(
            redact_host_uri("ssh://box?password=s3cret&daemonPort=6767"),
            "ssh://box?password=REDACTED&daemonPort=6767"
        );
        assert_eq!(redact_host_uri("10.0.0.5:6767"), "10.0.0.5:6767");
    }
}
