//! The listener: HTTP upgrade checks, then one task per socket.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tracing::{debug, info, warn};

use crate::daemon::{Config, Daemon};

/// A running daemon. Dropping it does not stop it; call [`Running::shutdown`].
pub struct Running {
    pub daemon: Arc<Daemon>,
    pub local_addr: SocketAddr,
    /// What a `wss://` client knows this daemon by.
    pub pin: burrow_tls::Pin,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl Running {
    /// `ws://<addr>/ws`.
    pub fn url(&self) -> String {
        format!("ws://{}/ws", self.local_addr)
    }

    /// `wss://<addr>?pin=…`, as a client takes it.
    pub fn tls_endpoint(&self) -> String {
        format!("wss://{}?pin={}", self.local_addr, self.pin)
    }

    /// Closes every socket with 1001 and stops accepting.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

/// Binds `config.listen` and starts serving, and each of
/// `config.also_listen` once it can be bound. `config.listen` is listening
/// when this returns: connects queue in the backlog until the accept loop
/// runs.
pub async fn start(daemon: Arc<Daemon>) -> std::io::Result<Running> {
    let identity = burrow_tls::Identity::kept_in(daemon.config.home.as_deref())?;
    let pin = identity.pin();
    let tls = Arc::new(burrow_tls::Server::new(identity)?);
    let listener = TcpListener::bind(daemon.config.listen).await?;
    let local_addr = listener.local_addr()?;
    // Only advertise the socket we actually bound, never an unbound secondary
    // listener that another process might already occupy.
    let _ = (daemon.local_endpoint).set(crate::daemon::local_endpoint(local_addr, &[]));
    let (shutdown, shutdown_rx) = watch::channel(false);
    info!(%local_addr, server_id = %daemon.config.server_id, "listening on ws://{local_addr}/ws");
    info!("and on wss://{local_addr}?pin={pin}");
    let mut tasks = vec![tokio::spawn(accept_loop(
        daemon.clone(),
        tls.clone(),
        listener,
        local_addr,
        shutdown_rx.clone(),
    ))];
    for &addr in &daemon.config.also_listen {
        tasks.push(tokio::spawn(listen_when_possible(
            daemon.clone(),
            tls.clone(),
            addr,
            local_addr,
            shutdown_rx.clone(),
        )));
    }
    tasks.push(tokio::spawn(crate::agents::release_idle_loop(
        daemon.clone(),
        shutdown_rx.clone(),
    )));
    tasks.push(tokio::spawn(crate::schedules::run_loop(
        daemon.clone(),
        shutdown_rx.clone(),
    )));
    // Agents started from now on get the tools; one that cannot listen
    // only means agents go without them.
    match crate::mcp::serve(daemon.clone(), shutdown_rx.clone()).await {
        Ok(task) => tasks.push(task),
        Err(err) => tracing::warn!(%err, "agent tools (MCP) not served"),
    }
    crate::agents::waiting::run(&daemon);
    crate::mcp::finish::resume(&daemon);
    // The queues restored at open start moving, with the tools served.
    crate::agents::resume_queues(&daemon);
    Ok(Running {
        daemon,
        local_addr,
        pin,
        shutdown,
        tasks,
    })
}

/// Binds `addr`, trying again every `listen_retry` until it can, then
/// serves it. A failure is logged when it starts or changes, not on every
/// try.
async fn listen_when_possible(
    daemon: Arc<Daemon>,
    tls: Arc<burrow_tls::Server>,
    addr: SocketAddr,
    primary_addr: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) {
    let retry = daemon.config.timing.listen_retry;
    let mut failing = None;
    let listener = loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => break listener,
            Err(err) => {
                if failing != Some(err.kind()) {
                    warn!(%addr, %err, "cannot listen here yet; trying again every {retry:?}");
                    failing = Some(err.kind());
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(retry) => {}
            _ = shutdown.changed() => return,
        }
    };
    info!(%addr, "listening on ws://{addr}/ws");
    accept_loop(daemon, tls, listener, primary_addr, shutdown).await;
}

async fn accept_loop(
    daemon: Arc<Daemon>,
    tls: Arc<burrow_tls::Server>,
    listener: TcpListener,
    primary_addr: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    connections.spawn(upgrade(
                        daemon.clone(),
                        tls.clone(),
                        stream,
                        peer,
                        primary_addr,
                        shutdown.clone(),
                    ));
                }
                Err(err) => warn!(%err, "accept failed"),
            },
            _ = shutdown.changed() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    // Sockets saw the same signal and are closing with 1001.
    while connections.join_next().await.is_some() {}
}

/// How long an unauthenticated TCP peer has to finish the HTTP upgrade, and
/// TLS before it.
const UPGRADE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[allow(clippy::result_large_err)] // tungstenite's callback error type
async fn upgrade(
    daemon: Arc<Daemon>,
    tls: Arc<burrow_tls::Server>,
    stream: TcpStream,
    peer: SocketAddr,
    primary_addr: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) {
    let config = daemon.config.clone();
    let mut header = HeaderAuth::None;
    let upgrade = async {
        let conn = tls.accept(stream).await?;
        let refused = config.require_tls && !conn.is_private();
        let check = |request: &Request, response: Response| {
            if refused {
                return Err(refuse(
                    StatusCode::UPGRADE_REQUIRED,
                    "This daemon takes wss:// only",
                ));
            }
            let (response, said) = check_upgrade(&config, Some(primary_addr), request, response)?;
            header = said;
            Ok(response)
        };
        tokio_tungstenite::accept_hdr_async(conn, check).await
    };
    let upgraded = tokio::select! {
        res = tokio::time::timeout(
            UPGRADE_TIMEOUT,
            upgrade,
        ) => match res {
            Ok(upgraded) => upgraded,
            Err(_) => {
                debug!(%peer, "upgrade timed out");
                return;
            }
        },
        _ = shutdown.changed() => return,
    };
    match upgraded {
        Ok(socket) => crate::connection::run(daemon, socket, peer, shutdown, header).await,
        Err(err) => debug!(%peer, %err, "upgrade refused"),
    }
}

/// What an upgrade's headers said about the daemon password
/// (`attachAuthenticatedSocket`): nothing, so the hello is asked; the
/// password, so it is not; or a wrong one, closed before any hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HeaderAuth {
    #[default]
    None,
    Admitted,
    Refused,
}

fn refuse(status: StatusCode, body: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(body.to_string()));
    *response.status_mut() = status;
    response
}

/// Paseo's upgrade rules (`websocket-server.ts` `verifyWsUpgrade`,
/// `attachAuthenticatedSocket`, `selectWebSocketProtocol`): path `/ws`; a
/// `Host` that is localhost, a `*.localhost` name, an IP literal or a
/// configured name; an `Origin` that is absent, allowed
/// ([`origin_allowed`]) or the same as the host. The subprotocol answered is
/// the first offered, or with a password the `paseo.bearer.*` one; a bearer
/// token is checked against the password once the socket is open.
#[allow(clippy::result_large_err)] // the error type is tungstenite's
fn check_upgrade(
    config: &Config,
    local: Option<SocketAddr>,
    request: &Request,
    mut response: Response,
) -> Result<(Response, HeaderAuth), ErrorResponse> {
    if request.uri().path() != "/ws" {
        return Err(refuse(StatusCode::BAD_REQUEST, "Not a WebSocket endpoint"));
    }
    let header = |name: &str| (request.headers().get(name)).and_then(|value| value.to_str().ok());
    let host = header("host").unwrap_or_default();
    if !host_allowed(config, host) {
        return Err(refuse(StatusCode::FORBIDDEN, "Host not allowed"));
    }
    if let Some(origin) = request.headers().get("origin") {
        let origin = origin.to_str().unwrap_or_default();
        if !origin_allowed(config, local, origin, host) {
            return Err(refuse(StatusCode::FORBIDDEN, "Origin not allowed"));
        }
    }
    let protocols_joined: Vec<&str> = request
        .headers()
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    let protocols = (!protocols_joined.is_empty()).then(|| protocols_joined.join(", "));
    let protocols = protocols.as_deref();
    let password = config.password.as_ref();
    if let Some(protocol) = crate::auth::chosen_protocol(protocols, password.is_some())
        && let Ok(value) = protocol.parse()
    {
        (response.headers_mut()).insert("sec-websocket-protocol", value);
    }
    let token = crate::auth::header_token(header("authorization"), protocols);
    let said = match (password, token) {
        (_, None) => HeaderAuth::None,
        (None, Some(_)) => HeaderAuth::Admitted,
        (Some(password), Some(token)) if password.matches(&token) => HeaderAuth::Admitted,
        (Some(_), Some(_)) => HeaderAuth::Refused,
    };
    Ok((response, said))
}

fn host_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default();
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    }
}

fn host_allowed(config: &Config, host: &str) -> bool {
    let name = host_name(host).to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok()
        || config
            .hostnames
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&name))
}

/// Paseo's fixed app origin (`bootstrap.ts` `fixedAllowedOrigins`): always
/// accepted so Paseo's packaged desktop app can connect.
const FIXED_PASEO_ORIGIN: &str = "paseo://app";

/// Paseo's default configurable origin (`persisted-config.ts`): accepted when
/// `--allow-origin` is not set; setting `--allow-origin` replaces it, as
/// setting `cors.allowedOrigins` in Paseo's config file does.
const DEFAULT_ALLOWED_ORIGIN: &str = "https://app.paseo.sh";

/// `isDaemonOriginAllowed`, with Paseo's allowed set: literal `*` is always
/// refused; those configured (`*` among them allows any non-`*` origin, or
/// `https://app.paseo.sh` by default when none are configured), `paseo://app`,
/// and `http://<address>`, `http://localhost:<port>`, `http://127.0.0.1:<port>`
/// for the primary listen address; else an origin the same as the host
/// (`isWebSocketSameOrigin`).
fn origin_allowed(config: &Config, local: Option<SocketAddr>, origin: &str, host: &str) -> bool {
    if origin.trim() == "*" {
        return false;
    }
    let listening = local.is_some_and(|local| {
        let port = local.port();
        [
            format!("http://{local}"),
            format!("http://localhost:{port}"),
            format!("http://127.0.0.1:{port}"),
        ]
        .contains(&origin.to_string())
    });
    let configured = if config.allowed_origins.is_empty() {
        origin == DEFAULT_ALLOWED_ORIGIN
    } else {
        (config.allowed_origins.iter()).any(|allowed| allowed == "*" || allowed == origin)
    };
    listening || origin == FIXED_PASEO_ORIGIN || configured || same_origin(origin, host)
}

/// `isWebSocketSameOrigin`: `http://<host>` or `https://<host>`, or both
/// loopback (`localhost`, `127.0.0.1`, `::1`) on the same port.
fn same_origin(origin: &str, host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if origin == format!("http://{host}") || origin == format!("https://{host}") {
        return true;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => "80",
        "https" => "443",
        _ => return false,
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let (Some((origin_host, origin_port)), Some((request_host, request_port))) =
        (authority_parts(authority), authority_parts(host))
    else {
        return false;
    };
    origin_port.unwrap_or(default_port) == request_port.unwrap_or(default_port)
        && loopback(&origin_host)
        && loopback(&request_host)
}

/// A `host[:port]`'s host, lowercased and without brackets, and its port.
fn authority_parts(authority: &str) -> Option<(String, Option<&str>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (name, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            port => Some(port.strip_prefix(':').filter(|p| !p.is_empty())?),
        };
        return Some((name.to_ascii_lowercase(), port));
    }
    match authority.split_once(':') {
        // More than one colon: an IPv6 address without brackets, no port.
        Some((_, rest)) if rest.contains(':') => Some((authority.to_ascii_lowercase(), None)),
        Some((name, port)) if !name.is_empty() && !port.is_empty() => {
            Some((name.to_ascii_lowercase(), Some(port)))
        }
        Some(_) => None,
        None => Some((authority.to_ascii_lowercase(), None)),
    }
}

/// `isLoopbackAlias`: only these spellings, not `*.localhost` or other
/// `127.x` addresses.
fn loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "0:0:0:0:0:0:0:1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_rules() {
        let mut config = Config::ephemeral();
        assert!(host_allowed(&config, "127.0.0.1:6797"));
        assert!(host_allowed(&config, "[::1]:6797"));
        assert!(host_allowed(&config, "localhost:6797"));
        assert!(host_allowed(&config, "app.localhost"));
        assert!(!host_allowed(&config, "example-host:6797"));
        config.hostnames.push("example-host".into());
        assert!(host_allowed(&config, "example-host:6797"));
    }

    #[test]
    fn origin_rules() {
        let mut config = Config::ephemeral();
        let vpn: Option<SocketAddr> = Some("10.0.0.5:6767".parse().unwrap());
        let allowed =
            |config: &Config, origin: &str, host: &str| origin_allowed(config, vpn, origin, host);
        assert!(allowed(&config, "http://127.0.0.1:6797", "127.0.0.1:6797"));
        assert!(!allowed(
            &config,
            "https://elsewhere.example",
            "127.0.0.1:6797"
        ));
        // Paseo's desktop app, over a VPN address, as Paseo's daemon allows.
        assert!(allowed(&config, "paseo://app", "10.0.0.5:6767"));
        assert!(allowed(&config, "https://app.paseo.sh", "10.0.0.5:6767"));
        // The localhost forms of the port it listens on, and its own address.
        assert!(allowed(&config, "http://localhost:6767", "10.0.0.5:6767"));
        assert!(allowed(&config, "http://127.0.0.1:6767", "10.0.0.5:6767"));
        assert!(allowed(
            &config,
            "http://10.0.0.5:6767",
            "example-host:6767"
        ));
        assert!(!allowed(&config, "http://localhost:6768", "10.0.0.5:6767"));
        assert!(!allowed(&config, "paseo://elsewhere", "10.0.0.5:6767"));
        // An Origin of `*` is no origin Paseo allows.
        assert!(!allowed(&config, "*", "10.0.0.5:6767"));
        // Configured ones, and `*` configured, which allows any.
        config.allowed_origins = vec!["https://tools.example".into()];
        assert!(allowed(&config, "https://tools.example", "10.0.0.5:6767"));
        assert!(!allowed(&config, "https://other.example", "10.0.0.5:6767"));
        config.allowed_origins = vec!["*".into()];
        assert!(allowed(&config, "https://other.example", "10.0.0.5:6767"));
    }

    #[test]
    fn same_origin_is_paseos() {
        assert!(same_origin("http://box.example:6767", "box.example:6767"));
        assert!(same_origin("https://box.example:6767", "box.example:6767"));
        assert!(!same_origin("ws://box.example:6767", "box.example:6767"));
        // Loopback spelled two ways, on one port, the default one included.
        assert!(same_origin("http://localhost:6767", "127.0.0.1:6767"));
        assert!(same_origin("http://[::1]:6767", "localhost:6767"));
        assert!(same_origin("http://localhost", "127.0.0.1:80"));
        assert!(!same_origin("http://localhost:6767", "127.0.0.1:6768"));
        assert!(!same_origin("http://app.localhost:6767", "127.0.0.1:6767"));
        assert!(!same_origin("http://127.0.0.2:6767", "127.0.0.1:6767"));
        assert!(!same_origin("http://localhost:6767", ""));
    }
}
