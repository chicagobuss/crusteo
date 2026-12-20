//! The socket loop: dial, hello, route frames, heartbeat, reconnect.
//!
//! The same loop keeps a [`LinkHealth`] snapshot. Round trip is the
//! app-level heartbeat this loop already sends, `{"type":"ping"}`, until
//! Burrow's bare `{"type":"pong"}`. Nothing else is sent. While other
//! frames are flowing the link is already known to be up, so a ping that
//! is still unanswered is left in flight rather than followed by another;
//! if it outlives the heartbeat limit it is dropped as a sample and the
//! next tick sends a fresh one. A miss is only a heartbeat that timed the
//! connection out.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;

use burrow_protocol::envelope::{self, RpcFailure};

use crate::proto::ServerInfo;
use crate::{Command, Config, Error, Event};

#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    Connecting {
        attempt: u32,
    },
    Connected(ServerInfo),
    /// `auth` is set when the daemon refused the hello, or the handshake was
    /// answered 401 (a Reef refusing the token); the loop then stops
    /// retrying until told to reconnect.
    Disconnected {
        reason: String,
        auth: bool,
    },
}

// Explicitly retain tungstenite 0.28's existing transport limits. Oversized
// events can monopolize the queue budget, but incoming frames still have a
// stated bound, including the one being decoded outside that budget.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// As long as Paseo's desktop app gives an SSH connection to set up.
const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one write to the socket may stay pending before the connection is
/// given up as lost: [`Config::new`]'s default for [`Config::write_timeout`].
/// It is the heartbeat's own limit, and not a few seconds: while a write is
/// pending the loop reads nothing, a pong included, so a connection that
/// cannot write for this long is one the heartbeat would drop as well. A
/// shorter bound would cut a healthy slow link in the middle of a request
/// that carries a prompt with several MB of images.
pub(crate) const WRITE_TIMEOUT: Duration = HEARTBEAT_TIMEOUT;
const BACKOFF_BASE_MS: u64 = 1500;
const BACKOFF_MAX_MS: u64 = 30_000;

/// Heartbeat and reconnect pauses. [`crate::Config::new`] uses [`Default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How often a heartbeat ping is sent while none is in flight.
    pub heartbeat_every: Duration,
    /// How long a ping, or a quiet link, may go unanswered.
    pub heartbeat_timeout: Duration,
    /// The first wait after a connection is lost. Each further try doubles
    /// it, up to [`Self::backoff_max`].
    pub backoff_base: Duration,
    /// The longest wait between tries.
    pub backoff_max: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat_every: HEARTBEAT_EVERY,
            heartbeat_timeout: HEARTBEAT_TIMEOUT,
            backoff_base: Duration::from_millis(BACKOFF_BASE_MS),
            backoff_max: Duration::from_millis(BACKOFF_MAX_MS),
        }
    }
}

/// Whether the link is up, being dialled, or down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkState {
    Connected,
    Connecting,
    Lost,
}

/// One host's link, as the connection loop last measured it.
///
/// Drops and misses are counts over a window. The timestamps sit in a
/// fixed ring ([`DROP_RING`], [`MISS_RING`]), so a link that falls over
/// faster than that is counted at the cap rather than stored without bound.
/// Round trip is the last heartbeat and the median of the last [`RTT_RING`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkHealth {
    pub state: LinkState,
    #[serde(default)]
    pub connected_since: Option<i64>,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub rtt_median_ms: Option<u32>,
    #[serde(default)]
    pub drops_last_hour: u32,
    #[serde(default)]
    pub drops_24h: u32,
    #[serde(default)]
    pub misses_last_hour: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_error_at: Option<i64>,
}

impl LinkHealth {
    /// One line for a hosts list, `link up 3h · 12 ms · 0 drops/h`, and
    /// whether it should be drawn in the warning colour: the link is lost,
    /// a drop landed in the last hour, or the median round trip is over 200 ms.
    /// `now_ms` is unix milliseconds, the same clock as [`Self::connected_since`].
    pub fn summary(&self, now_ms: i64) -> (String, bool) {
        let mut parts = Vec::new();
        match self.state {
            LinkState::Connected => {
                let mut up = String::from("up");
                if let Some(age) = self.connected_since.and_then(|since| age_of(since, now_ms)) {
                    up.push(' ');
                    up.push_str(&age);
                }
                parts.push(up);
                if let Some(ms) = self.rtt_median_ms.or(self.rtt_ms) {
                    parts.push(format!("{ms} ms"));
                }
            }
            LinkState::Connecting => parts.push("connecting".into()),
            LinkState::Lost => parts.push("lost".into()),
        }
        parts.push(format!("{} drops/h", self.drops_last_hour));
        let warn = self.state == LinkState::Lost
            || self.drops_last_hour > 0
            || self.rtt_median_ms.is_some_and(|ms| ms > RTT_WARN_MS);
        (format!("link {}", parts.join(" \u{b7} ")), warn)
    }
}

/// Median round trip at or above this, in milliseconds, is a slow link.
const RTT_WARN_MS: u32 = 200;
const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Connections lost, kept long enough to cover a day of a link that drops
/// every few minutes. Older than the ring is forgotten.
const DROP_RING: usize = 128;
const MISS_RING: usize = 64;
const RTT_RING: usize = 20;

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn age_of(since: i64, now: i64) -> Option<String> {
    let secs = now.saturating_sub(since) / 1000;
    if since > now {
        return None;
    }
    Some(match secs {
        s if s < 45 => "now".into(),
        s if s < 3600 => format!("{}m", (s / 60).max(1)),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    })
}

fn push_capped(ring: &mut VecDeque<i64>, cap: usize, at: i64) {
    if ring.len() == cap {
        ring.pop_front();
    }
    ring.push_back(at);
}

fn count_since(ring: &VecDeque<i64>, earliest: i64) -> u32 {
    let n = ring.iter().filter(|at| **at >= earliest).count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn median(samples: &VecDeque<u32>) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        let sum = u64::from(sorted[mid - 1]) + u64::from(sorted[mid]);
        u32::try_from(sum / 2).ok()
    }
}

struct Tracker {
    state: LinkState,
    connected_since: Option<i64>,
    last_error: Option<String>,
    last_error_at: Option<i64>,
    drops: VecDeque<i64>,
    misses: VecDeque<i64>,
    rtt_last: Option<u32>,
    rtt_samples: VecDeque<u32>,
}

impl Tracker {
    fn snapshot_at(&self, now: i64) -> LinkHealth {
        LinkHealth {
            state: self.state,
            connected_since: self.connected_since,
            rtt_ms: self.rtt_last,
            rtt_median_ms: median(&self.rtt_samples),
            drops_last_hour: count_since(&self.drops, now.saturating_sub(HOUR_MS)),
            drops_24h: count_since(&self.drops, now.saturating_sub(DAY_MS)),
            misses_last_hour: count_since(&self.misses, now.saturating_sub(HOUR_MS)),
            last_error: self.last_error.clone(),
            last_error_at: self.last_error_at,
        }
    }

    fn clear_rtt(&mut self) {
        self.rtt_last = None;
        self.rtt_samples.clear();
    }

    fn note_connecting(&mut self) {
        self.state = LinkState::Connecting;
        self.connected_since = None;
        self.clear_rtt();
    }

    fn note_connected(&mut self, at: i64) {
        self.state = LinkState::Connected;
        self.connected_since = Some(at);
    }

    /// A session ended. One that had reached connected counts as a drop.
    fn note_lost(&mut self, reason: String, at: i64) {
        if self.state == LinkState::Connected {
            push_capped(&mut self.drops, DROP_RING, at);
        }
        self.state = LinkState::Lost;
        self.connected_since = None;
        self.clear_rtt();
        self.last_error = Some(reason);
        self.last_error_at = Some(at);
    }

    fn note_miss(&mut self, at: i64) {
        push_capped(&mut self.misses, MISS_RING, at);
    }

    fn note_rtt(&mut self, elapsed: Duration) {
        let ms = u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX);
        self.rtt_last = Some(ms);
        if self.rtt_samples.len() == RTT_RING {
            self.rtt_samples.pop_front();
        }
        self.rtt_samples.push_back(ms);
    }
}

impl Default for Tracker {
    fn default() -> Self {
        Self {
            state: LinkState::Connecting,
            connected_since: None,
            last_error: None,
            last_error_at: None,
            drops: VecDeque::new(),
            misses: VecDeque::new(),
            rtt_last: None,
            rtt_samples: VecDeque::new(),
        }
    }
}

/// Shared with the [`crate::Client`] handle. The loop writes it; readers
/// take a snapshot and let go, so it is never held across an await.
pub(crate) struct Health {
    inner: Mutex<Tracker>,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Tracker::default()),
        }
    }
}

impl Health {
    fn lock(&self) -> std::sync::MutexGuard<'_, Tracker> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn snapshot(&self) -> LinkHealth {
        self.lock().snapshot_at(unix_ms())
    }

    fn note_connecting(&self) {
        self.lock().note_connecting();
    }

    fn note_connected(&self) {
        self.lock().note_connected(unix_ms());
    }

    fn note_lost(&self, reason: String) {
        self.lock().note_lost(reason, unix_ms());
    }

    fn note_miss(&self) {
        self.lock().note_miss(unix_ms());
    }

    fn note_rtt(&self, elapsed: Duration) {
        self.lock().note_rtt(elapsed);
    }
}

/// How long one address gets before the next is tried alongside it.
const DIAL_STAGGER: Duration = Duration::from_millis(250);

/// Host and port of a plain `ws://` URL; None for anything else.
fn authority(url: &str) -> Option<(&str, u16)> {
    let rest = url.strip_prefix("ws://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port.parse().ok()?),
        _ => (authority, 80),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then_some((host, port))
}

/// Connects to `host:port`, racing its addresses the way browsers and Node
/// do ("happy eyeballs"): each address gets [`DIAL_STAGGER`] before the next
/// starts alongside it, a failure starts the next at once, and the first to
/// connect wins. Trying addresses one by one stalls on an address that drops
/// packets instead of refusing: Windows resolves `localhost` to `::1` first,
/// and a WSL daemon forwarded to `127.0.0.1` never answers there.
pub(crate) async fn dial(host: &str, port: u16) -> std::io::Result<tokio::net::TcpStream> {
    let mut addresses: std::collections::VecDeque<std::net::SocketAddr> =
        tokio::net::lookup_host((host, port)).await?.collect();
    let mut attempts = tokio::task::JoinSet::new();
    let mut last_error = None;
    loop {
        if let Some(address) = addresses.pop_front() {
            attempts.spawn(tokio::net::TcpStream::connect(address));
        }
        if attempts.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses")
            }));
        }
        tokio::select! {
            Some(attempt) = attempts.join_next() => match attempt {
                Ok(Ok(stream)) => {
                    attempts.abort_all();
                    return Ok(stream);
                }
                Ok(Err(error)) => last_error = Some(error),
                Err(_) => {}
            },
            _ = tokio::time::sleep(DIAL_STAGGER), if !addresses.is_empty() => {}
        }
    }
}

/// A request waiting for its reply. One with `until` collects the messages
/// carrying its id until one of that type ends it.
struct Waiting {
    reply: oneshot::Sender<Result<Value, Error>>,
    until: Option<String>,
    updates: Vec<Value>,
}

type Pending = HashMap<String, Waiting>;

enum Ended {
    Closed,
    Lost(String),
    Refused(String),
    Redial,
}

/// Why a socket did not open. `Refused` is what asking again will not
/// change; `Lost` is tried again after the backoff.
#[derive(Debug, PartialEq)]
enum Failed {
    Lost(String),
    Refused(String),
}

impl From<String> for Failed {
    fn from(reason: String) -> Self {
        Failed::Lost(reason)
    }
}

impl From<Failed> for Ended {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Lost(reason) => Ended::Lost(reason),
            Failed::Refused(reason) => Ended::Refused(reason),
        }
    }
}

pub(crate) async fn run(
    config: Config,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: crate::events::EventSender,
    health: Arc<Health>,
) {
    let mut attempt: u32 = 0;
    loop {
        health.note_connecting();
        if events
            .send(Event::State(ConnState::Connecting { attempt }))
            .await
            .is_err()
        {
            return;
        }
        let ended = session(&config, &mut commands, &events, &mut attempt, &health).await;
        let (reason, auth) = match ended {
            Ended::Closed => return,
            Ended::Redial => {
                attempt = 0;
                continue;
            }
            Ended::Lost(reason) => {
                health.note_lost(reason.clone());
                (reason, false)
            }
            Ended::Refused(reason) => {
                health.note_lost(reason.clone());
                (reason, true)
            }
        };
        if events
            .send(Event::State(ConnState::Disconnected { reason, auth }))
            .await
            .is_err()
        {
            return;
        }
        let delay = if auth {
            None
        } else {
            let base = millis(config.timing.backoff_base);
            let max = millis(config.timing.backoff_max);
            let ms = base.saturating_mul(1u64 << attempt.min(16)).min(max);
            Some(Duration::from_millis(ms))
        };
        attempt = attempt.saturating_add(1);
        if !idle(delay, &mut commands).await {
            return;
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Waits out the backoff while refusing requests. Returns false on close.
async fn idle(delay: Option<Duration>, commands: &mut mpsc::UnboundedReceiver<Command>) -> bool {
    let deadline = delay.map(|delay| Instant::now() + delay);
    loop {
        let next = async {
            match deadline {
                Some(deadline) => timeout(deadline - Instant::now().min(deadline), commands.recv())
                    .await
                    .ok(),
                None => Some(commands.recv().await),
            }
        };
        match next.await {
            None => return true,
            Some(None) | Some(Some(Command::Close)) => return false,
            Some(Some(Command::Reconnect)) => return true,
            Some(Some(Command::Request { reply, .. })) => {
                let _ = reply.send(Err(Error::Disconnected));
            }
            Some(Some(_)) => {}
        }
    }
}

/// What the WebSocket runs over: a TCP connection, or ssh's standard streams.
pub trait Transport: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Transport for T {}

/// A daemon's WebSocket, open and before its hello.
pub type Socket = tokio_tungstenite::WebSocketStream<Box<dyn Transport>>;

/// Opens `config`'s daemon as this client does: dialled directly, or through
/// ssh for an `ssh://` endpoint, with the bearer token in the handshake if
/// there is one. Nothing is sent yet: no hello. The [`crate::ssh::Watch`],
/// for an `ssh://` endpoint, says why ssh failed once it has ended. Reef's
/// pass-through for a desktop opens daemons with this. When ssh fails, the
/// error is what ssh said, as for a client's own connection, and not what
/// the handshake made of ssh's closed streams.
pub async fn open_socket(config: &Config) -> Result<(Socket, Option<crate::ssh::Watch>), String> {
    let mut ssh = None;
    match connect(config, &mut ssh).await {
        Ok(socket) => Ok((socket, ssh)),
        Err(Failed::Lost(reason)) => Err(match ssh {
            Some(ssh) => ssh.failure().await.unwrap_or(reason),
            None => reason,
        }),
        // The daemon answered, over ssh or not: that is the reason.
        Err(Failed::Refused(reason)) => Err(reason),
    }
}

async fn connect(config: &Config, ssh: &mut Option<crate::ssh::Watch>) -> Result<Socket, Failed> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let url = config.url();
    let target = match crate::ssh::Target::parse(&config.endpoint) {
        None => None,
        Some(Ok(target)) => Some(target),
        Some(Err(err)) => return Err(err.into()),
    };
    let tls = crate::tls::Target::parse(&config.endpoint).transpose()?;
    // ssh may make two hops and a key exchange before the daemon answers.
    let within = if target.is_some() {
        SSH_CONNECT_TIMEOUT
    } else {
        CONNECT_TIMEOUT
    };
    let connect = async {
        let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        let mut request = (url.as_str().into_client_request()).map_err(|err| describe(&err))?;
        if let Some(token) = &config.bearer {
            let value = format!("Bearer {token}")
                .parse()
                .map_err(|_| "the token cannot go in a header".to_string())?;
            request.headers_mut().insert("authorization", value);
        }
        let transport: Box<dyn Transport> = if let Some(tls) = &tls {
            Box::new(tls.open().await.map_err(|e| e.to_string())?)
        } else {
            match (&target, authority(&url)) {
                (Some(target), _) => {
                    let (stream, watch) = crate::ssh::open(target, config.ssh_program.as_deref())?;
                    *ssh = Some(watch);
                    Box::new(stream)
                }
                (None, Some((host, port))) => {
                    Box::new(dial(host, port).await.map_err(|e| e.to_string())?)
                }
                (None, None) => {
                    return Err(Failed::Lost(format!(
                        "{url}: only host:port, ws://, wss:// and ssh:// addresses are supported"
                    )));
                }
            }
        };
        tokio_tungstenite::client_async_with_config(request, transport, Some(ws_config))
            .await
            .map(|(socket, _)| socket)
            .map_err(|err| handshake_failed(&err, config.bearer.is_some()))
    };
    match timeout(within, connect).await {
        Ok(result) => result,
        Err(_) => Err(Failed::Lost("connect timed out".into())),
    }
}

/// The `hello.rejected` reason a close for the daemon password stands for
/// (Paseo's `authFailureFromLegacyClose`), so it is told as one: 4401
/// with "Password required" or "Incorrect password".
fn auth_refusal(
    frame: &tokio_tungstenite::tungstenite::protocol::CloseFrame,
) -> Option<&'static str> {
    if u16::from(frame.code) != 4401 {
        return None;
    }
    match frame.reason.as_str() {
        "Password required" => Some("password_required"),
        _ => Some("incorrect_password"),
    }
}

/// What a refused hello's reason says to the reader.
fn refusal(reason: &str) -> String {
    match reason {
        "password_required" => "The daemon wants a password; this host has none saved".into(),
        "incorrect_password" => "The daemon refused this host's password".into(),
        other => other.to_string(),
    }
}

/// How a handshake failed. A 401 is refused: the token is wrong, and asking
/// again will not change that. Anything else is tried again, a 404 too: the
/// far end may know the host soon, as a Reef given it, or one restarting,
/// does. So is a 403: a proxy in front of the far end answers it for a while
/// as it reloads, or limits what it lets through. Reef and a daemon answer
/// 403 for an origin or host name they do not allow, and that is shown too.
fn handshake_failed(err: &tokio_tungstenite::tungstenite::Error, bearer: bool) -> Failed {
    use tokio_tungstenite::tungstenite::Error as WsError;
    let WsError::Http(response) = err else {
        return Failed::Lost(describe(err));
    };
    match response.status().as_u16() {
        401 if bearer => Failed::Refused("Reef refused this desktop's token (HTTP 401)".into()),
        401 => Failed::Refused("It wants a token this connection does not have (HTTP 401)".into()),
        403 => {
            // Reef says why: the origin, or the host name it was asked by.
            let why = (response.body().as_deref())
                .map(|body| String::from_utf8_lossy(body).trim().to_string())
                .filter(|why| !why.is_empty());
            Failed::Lost(match why {
                Some(why) => format!("{}: {why}", describe(err)),
                None => describe(err),
            })
        }
        _ => Failed::Lost(describe(err)),
    }
}

/// How long the daemon has to answer the hello. Through a Reef's
/// pass-through ([`Config::relayed`]) the hello waits on Reef opening the
/// daemon too, which through ssh may take [`SSH_CONNECT_TIMEOUT`].
fn hello_wait(config: &Config) -> Duration {
    if config.relayed {
        SSH_CONNECT_TIMEOUT + CONNECT_TIMEOUT
    } else {
        CONNECT_TIMEOUT
    }
}

async fn session(
    config: &Config,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    events: &crate::events::EventSender,
    attempt: &mut u32,
    health: &Health,
) -> Ended {
    let mut ssh = None;
    let ended = session_over(config, commands, events, attempt, &mut ssh, health).await;
    // A connection through ssh that failed or dropped: what ssh said is
    // the reason worth showing ("Permission denied", "Could not resolve
    // hostname", the daemon's port refused on the far side).
    match (ended, ssh) {
        (Ended::Lost(reason), Some(ssh)) => Ended::Lost(ssh.failure().await.unwrap_or(reason)),
        (ended, _) => ended,
    }
}

async fn session_over(
    config: &Config,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    events: &crate::events::EventSender,
    attempt: &mut u32,
    ssh: &mut Option<crate::ssh::Watch>,
    health: &Health,
) -> Ended {
    let socket = match connect(config, ssh).await {
        Ok(socket) => socket,
        Err(failed) => return failed.into(),
    };
    let (mut sink, mut stream) = socket.split();

    let mut hello = json!({
        "type": "hello",
        "clientId": config.client_id,
        "clientType": "cli",
        "protocolVersion": crate::PROTOCOL_VERSION,
        "appVersion": config.app_version,
        "capabilities": crate::proto::capabilities(),
    });
    if let Some(password) = &config.password {
        hello["auth"] = json!({ "kind": "password", "password": password });
    }
    let write_timeout = config.write_timeout;
    if let Err(err) = send_within(&mut sink, Message::text(hello.to_string()), write_timeout).await
    {
        return Ended::Lost(describe(&err));
    }

    // The daemon answers a hello with a server_info status, or refuses it.
    let deadline = Instant::now() + hello_wait(config);
    let info = loop {
        let frame = match timeout(deadline - Instant::now().min(deadline), stream.next()).await {
            Err(_) => return Ended::Lost("no server_info after hello".into()),
            Ok(None) => return Ended::Lost("closed during hello".into()),
            Ok(Some(Err(err))) => return Ended::Lost(describe(&err)),
            Ok(Some(Ok(frame))) => frame,
        };
        let text = match frame {
            Message::Text(text) => text,
            // Refused for its password with no `hello.rejected` before it,
            // as a daemon does a hello that does not read one, or a wrong
            // bearer token.
            Message::Close(Some(frame)) if auth_refusal(&frame).is_some() => {
                return Ended::Refused(refusal(auth_refusal(&frame).unwrap_or_default()));
            }
            // Closed with a reason: a Reef passing the daemon through says
            // why it could not reach it.
            Message::Close(Some(frame)) if !frame.reason.is_empty() => {
                return Ended::Lost(frame.reason.to_string());
            }
            _ => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        if value["type"] == "hello.rejected" {
            return Ended::Refused(refusal(value["reason"].as_str().unwrap_or("rejected")));
        }
        let message = envelope::unwrap_session(&value);
        if let Some(info) = ServerInfo::from_status(message) {
            break info;
        }
    };

    *attempt = 0;
    health.note_connected();
    if events
        .send(Event::State(ConnState::Connected(info)))
        .await
        .is_err()
    {
        let _ = timeout(CLOSE_TIMEOUT, sink.send(Message::Close(None))).await;
        return Ended::Closed;
    }

    let mut pending: Pending = HashMap::new();
    let heartbeat_every = config.timing.heartbeat_every;
    let heartbeat_timeout = config.timing.heartbeat_timeout;
    let mut heartbeat = tokio::time::interval(heartbeat_every);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;
    // Any inbound frame clears this: traffic means the link is up.
    let mut awaiting_pong: Option<Instant> = None;
    // Set when our heartbeat ping goes out, cleared only by its pong, so
    // the round trip is that pair and not whatever frame arrived first.
    let mut ping_sent: Option<Instant> = None;

    let ended = loop {
        tokio::select! {
            frame = stream.next() => {
                let frame = match frame {
                    None => break Ended::Lost("connection closed".into()),
                    Some(Err(err)) => break Ended::Lost(describe(&err)),
                    Some(Ok(frame)) => frame,
                };
                // Traffic is evidence the link is alive. Clear before awaiting
                // the consumer, so a long UI stall cannot age a prior ping into
                // a false client-side timeout when socket polling resumes.
                awaiting_pong = None;
                match frame {
                    Message::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                        drop(text); // do not retain the wire copy during backpressure
                        let published = match value["type"].as_str() {
                            Some("ping") => {
                                let pong = Message::text(r#"{"type":"pong"}"#);
                                if let Err(err) = send_within(&mut sink, pong, write_timeout).await {
                                    break Ended::Lost(describe(&err));
                                }
                                Ok(())
                            }
                            Some("pong") => {
                                if let Some(sent) = ping_sent.take() {
                                    health.note_rtt(sent.elapsed());
                                }
                                Ok(())
                            }
                            Some("session") => route(value, &mut pending, events).await,
                            _ => Ok(()),
                        };
                        if published.is_err() {
                            break Ended::Closed;
                        }
                    }
                    Message::Binary(bytes) => {
                        if events.send(Event::Binary(bytes.to_vec())).await.is_err() {
                            break Ended::Closed;
                        }
                    }
                    Message::Ping(bytes) => {
                        if let Err(err) = send_within(&mut sink, Message::Pong(bytes), write_timeout).await {
                            break Ended::Lost(describe(&err));
                        }
                    }
                    Message::Close(frame) => {
                        if let Some(reason) = frame.as_ref().and_then(auth_refusal) {
                            break Ended::Refused(refusal(reason));
                        }
                        let reason = frame
                            .map(|f| format!("closed ({}) {}", u16::from(f.code), f.reason))
                            .unwrap_or_else(|| "closed".into());
                        break Ended::Lost(reason);
                    }
                    _ => {}
                }
            }
            command = commands.recv() => {
                match command {
                    None | Some(Command::Close) => {
                        break Ended::Closed;
                    }
                    Some(Command::Reconnect) => break Ended::Redial,
                    Some(Command::Request { reply, deadline, .. }) if Instant::now() >= deadline => {
                        let _ = reply.send(Err(Error::Timeout));
                    }
                    Some(Command::Request { id, message, reply, until, .. }) => {
                        let frame = envelope::request_frame(message);
                        match send_within(&mut sink, Message::text(frame.to_string()), write_timeout).await {
                            Ok(()) => {
                                pending.insert(id, Waiting { reply, until, updates: Vec::new() });
                            }
                            Err(err) => {
                                let _ = reply.send(Err(Error::Disconnected));
                                break Ended::Lost(describe(&err));
                            }
                        }
                    }
                    Some(Command::Cancel(id)) => { pending.remove(&id); }
                    Some(Command::Send(message)) => {
                        let frame = envelope::request_frame(message);
                        if let Err(err) = send_within(&mut sink, Message::text(frame.to_string()), write_timeout).await {
                            break Ended::Lost(describe(&err));
                        }
                    }
                    Some(Command::SendBinary(bytes)) => {
                        if let Err(err) = send_within(&mut sink, Message::binary(bytes), write_timeout).await {
                            break Ended::Lost(describe(&err));
                        }
                    }
                }
            }
            _ = heartbeat.tick() => {
                if let Some(since) = awaiting_pong {
                    if since.elapsed() > heartbeat_timeout {
                        health.note_miss();
                        break Ended::Lost("heartbeat timed out".into());
                    }
                } else {
                    // One ping in flight. A stale one, still unanswered
                    // while other frames kept the link up, is replaced.
                    let stale = ping_sent.is_some_and(|at| at.elapsed() > heartbeat_timeout);
                    if ping_sent.is_none() || stale {
                        let now = Instant::now();
                        ping_sent = Some(now);
                        awaiting_pong = Some(now);
                        let ping = Message::text(r#"{"type":"ping"}"#);
                        if let Err(err) = send_within(&mut sink, ping, write_timeout).await {
                            break Ended::Lost(describe(&err));
                        }
                    } else {
                        // The ping in flight still asks for an answer:
                        // watch for silence from now, as a fresh ping would,
                        // so a link that dies here is noticed no later.
                        awaiting_pong = Some(Instant::now());
                    }
                }
            }
        }
    };

    if matches!(ended, Ended::Closed) {
        let _ = timeout(CLOSE_TIMEOUT, sink.send(Message::Close(None))).await;
    }
    for (_, waiting) in pending.drain() {
        let _ = waiting.reply.send(Err(Error::Disconnected));
    }
    ended
}

/// Sends one frame, or fails once `limit` has passed. On a half-open path (a
/// network that drops packets without resetting the connection) a write can
/// stay pending until TCP gives up, minutes later, and the loop that awaits it
/// reaches neither its heartbeat check nor a reconnect meanwhile. The timeout
/// is an error like any other write error: the caller ends the session as
/// lost, and the connection is dialled again after the backoff.
async fn send_within<S>(
    sink: &mut S,
    frame: Message,
    limit: Duration,
) -> Result<(), tokio_tungstenite::tungstenite::Error>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    match timeout(limit, sink.send(frame)).await {
        Ok(sent) => sent,
        Err(_) => Err(tokio_tungstenite::tungstenite::Error::Io(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"),
        )),
    }
}

/// Hands a reply to its waiting request, or publishes the message as an event.
async fn route(
    value: Value,
    pending: &mut Pending,
    events: &crate::events::EventSender,
) -> Result<(), crate::events::ConsumerGone> {
    let Value::Object(mut envelope) = value else {
        return Ok(());
    };
    let Some(message) = envelope.remove("message") else {
        return Ok(());
    };
    match settle(pending, message) {
        Some(message) => events.send(Event::Message(message)).await,
        None => Ok(()),
    }
}

/// Gives `message` to the request it answers, if one is waiting, and hands
/// it back otherwise. A request with `until` keeps the payloads of messages
/// before the one that ends it, and gets them with it as
/// `{"updates": [...], "final": ...}`.
fn settle(pending: &mut Pending, mut message: Value) -> Option<Value> {
    let Some(id) = envelope::reply_request_id(&message).map(str::to_string) else {
        return Some(message);
    };
    let Some(waiting) = pending.get_mut(&id) else {
        return Some(message);
    };
    let kind = message["type"].as_str().unwrap_or_default().to_string();
    let payload = message
        .get_mut("payload")
        .map(Value::take)
        .unwrap_or(Value::Null);
    if let Some(until) = &waiting.until
        && kind != *until
        && kind != envelope::RPC_ERROR
    {
        waiting.updates.push(payload);
        return None;
    }
    let waiting = pending.remove(&id)?;
    let result = if kind == envelope::RPC_ERROR {
        let RpcFailure { code, message } = RpcFailure::from_payload(&payload);
        Err(Error::Rpc { code, message })
    } else if waiting.until.is_some() {
        Ok(json!({ "updates": waiting.updates, "final": payload }))
    } else {
        Ok(payload)
    };
    let _ = waiting.reply.send(result);
    None
}

fn describe(err: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match err {
        WsError::Io(io) => io.to_string(),
        WsError::Http(response) => format!("HTTP {}", response.status()),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(until: Option<&str>) -> (Waiting, oneshot::Receiver<Result<Value, Error>>) {
        let (reply, rx) = oneshot::channel();
        let until = until.map(str::to_string);
        (
            Waiting {
                reply,
                until,
                updates: Vec::new(),
            },
            rx,
        )
    }

    #[test]
    fn a_plain_request_takes_the_first_reply() {
        let mut pending = Pending::new();
        let (entry, mut rx) = waiting(None);
        pending.insert("r1".into(), entry);
        let reply = json!({"type": "x.response", "payload": {"requestId": "r1", "ok": true}});
        assert!(settle(&mut pending, reply).is_none());
        assert_eq!(rx.try_recv().unwrap().unwrap()["ok"], true);
        let stray = json!({"type": "x.response", "payload": {"requestId": "r1"}});
        assert!(
            settle(&mut pending, stray).is_some(),
            "a late copy is an event"
        );
    }

    #[test]
    fn a_streamed_request_collects_updates_until_its_final_message() {
        let mut pending = Pending::new();
        let (entry, mut rx) = waiting(Some("usage.list_reports.response"));
        pending.insert("r2".into(), entry);
        for n in 1..=2 {
            let update = json!({"type": "usage.list_reports.update", "payload": {"requestId": "r2", "n": n}});
            assert!(settle(&mut pending, update).is_none());
        }
        assert!(
            rx.try_recv().is_err(),
            "not answered before the final message"
        );
        let done = json!({"type": "usage.list_reports.response", "payload": {"requestId": "r2", "error": null}});
        assert!(settle(&mut pending, done).is_none());
        let result = rx.try_recv().unwrap().unwrap();
        assert_eq!(result["updates"].as_array().unwrap().len(), 2);
        assert_eq!(result["updates"][1]["n"], 2);
        assert!(result["final"]["error"].is_null());
        assert!(pending.is_empty());
    }

    #[test]
    fn an_error_ends_a_streamed_request() {
        let mut pending = Pending::new();
        let (entry, mut rx) = waiting(Some("x.response"));
        pending.insert("r3".into(), entry);
        let error = json!({"type": "rpc_error", "payload": {"requestId": "r3", "error": "nope"}});
        assert!(settle(&mut pending, error).is_none());
        assert!(rx.try_recv().unwrap().is_err());
    }

    #[test]
    fn a_close_for_the_password_is_a_refusal() {
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        let close = |code: u16, reason: &str| CloseFrame {
            code: code.into(),
            reason: reason.to_string().into(),
        };
        assert_eq!(
            auth_refusal(&close(4401, "Password required")),
            Some("password_required")
        );
        assert_eq!(
            auth_refusal(&close(4401, "Incorrect password")),
            Some("incorrect_password")
        );
        assert_eq!(auth_refusal(&close(4002, "Invalid hello")), None);
        assert_eq!(auth_refusal(&close(1001, "Server shutting down")), None);
    }

    #[test]
    fn a_refused_token_stops_the_retries_and_what_may_pass_does_not() {
        use tokio_tungstenite::tungstenite::{Error as WsError, http::Response};
        let answered = |status: u16, body: &str| {
            let response = Response::builder()
                .status(status)
                .body(Some(body.as_bytes().to_vec()))
                .unwrap();
            WsError::Http(Box::new(response))
        };
        assert_eq!(
            handshake_failed(&answered(401, "Unauthorized"), true),
            Failed::Refused("Reef refused this desktop's token (HTTP 401)".into())
        );
        assert_eq!(
            handshake_failed(&answered(401, "Unauthorized"), false),
            Failed::Refused("It wants a token this connection does not have (HTTP 401)".into())
        );
        // A 403 may be a proxy in front for a moment: again, and why is shown.
        assert_eq!(
            handshake_failed(&answered(403, "Origin not allowed\n"), true),
            Failed::Lost("HTTP 403 Forbidden: Origin not allowed".into())
        );
        assert_eq!(
            handshake_failed(&answered(403, ""), true),
            Failed::Lost("HTTP 403 Forbidden".into())
        );
        assert_eq!(
            handshake_failed(&answered(403, "Origin not allowed"), false),
            Failed::Lost("HTTP 403 Forbidden: Origin not allowed".into())
        );
        // A host the far end does not know yet, or one in trouble: again.
        for status in [404, 500, 502, 503] {
            let failed = handshake_failed(&answered(status, "No such host"), true);
            assert!(matches!(failed, Failed::Lost(_)), "{status}: {failed:?}");
        }
        let refused = WsError::Io(std::io::ErrorKind::ConnectionRefused.into());
        assert!(matches!(handshake_failed(&refused, true), Failed::Lost(_)));
    }

    /// A write that never completes (a half-open path leaves one pending) is
    /// given up on after the limit, as a timeout; one that completes is left
    /// alone. A client's default bound is the heartbeat's own limit.
    #[test]
    fn a_write_that_never_completes_is_bounded_and_reported_as_a_timeout() {
        type Failure = tokio_tungstenite::tungstenite::Error;
        crate::block_on(async {
            let stuck = futures_util::sink::unfold((), |(), _: Message| async {
                std::future::pending::<Result<(), Failure>>().await
            });
            let mut stuck = Box::pin(stuck);
            // The outer limit makes an unbounded send fail the test, not hang it.
            let err = timeout(
                Duration::from_secs(5),
                send_within(&mut stuck, Message::text("x"), Duration::from_millis(50)),
            )
            .await
            .expect("the send is not bounded")
            .unwrap_err();
            assert!(
                matches!(&err, Failure::Io(io) if io.kind() == std::io::ErrorKind::TimedOut),
                "{err:?}"
            );
            assert_eq!(describe(&err), "write timed out");

            let open =
                futures_util::sink::unfold((), |(), _: Message| async { Ok::<(), Failure>(()) });
            let mut open = Box::pin(open);
            send_within(&mut open, Message::text("x"), Duration::from_secs(5))
                .await
                .unwrap();
        });
        assert_eq!(Config::new("host", "cid").write_timeout, HEARTBEAT_TIMEOUT);
    }

    #[test]
    fn authority_reads_plain_websocket_urls() {
        assert_eq!(
            authority("ws://localhost:6767/ws"),
            Some(("localhost", 6767))
        );
        assert_eq!(authority("ws://10.0.0.1/ws"), Some(("10.0.0.1", 80)));
        assert_eq!(authority("ws://[::1]:6767/ws"), Some(("::1", 6767)));
        assert_eq!(authority("ws://[::1]/ws"), Some(("::1", 80)));
        assert_eq!(authority("wss://example.com/ws"), None);
    }

    /// A daemon listening only on IPv4 is reached through `localhost` even
    /// where `localhost` resolves to `::1` first, and quickly.
    #[test]
    fn localhost_reaches_an_ipv4_only_listener() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accept = tokio::spawn(async move { listener.accept().await });
            let stream = timeout(Duration::from_secs(2), dial("localhost", port))
                .await
                .expect("dial took too long")
                .expect("dial failed");
            assert!(stream.peer_addr().unwrap().is_ipv4());
            accept.await.unwrap().unwrap();
        });
    }

    /// Review #6 (0.2.1): through Reef's pass-through the daemon answers the
    /// hello only once Reef has opened it, which through ssh takes up to
    /// [`SSH_CONNECT_TIMEOUT`], and then the daemon answers. A relayed
    /// connection waits for both; a direct one still gives up after
    /// [`CONNECT_TIMEOUT`].
    #[test]
    fn a_relayed_hello_waits_out_reefs_ssh_connect() {
        let mut config = Config::new("192.0.2.10:6798", "relay-test");
        assert_eq!(hello_wait(&config), CONNECT_TIMEOUT);
        config.relayed = true;
        assert_eq!(hello_wait(&config), SSH_CONNECT_TIMEOUT + CONNECT_TIMEOUT);
        assert!(hello_wait(&config) > SSH_CONNECT_TIMEOUT);
    }

    #[test]
    fn socket_flood_stalls_at_the_queue_limit_and_last_client_drop_unblocks_it() {
        crate::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws.next().await.unwrap().unwrap(); // hello
                ws.send(Message::text(
                    json!({
                        "type": "status",
                        "payload": {"status": "server_info", "serverId": "flood-test"}
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                for n in 0..512 {
                    let push = json!({"type": "session", "message": {
                        "type": "agent_update", "payload": {"n": n, "text": "x".repeat(32 * 1024)}
                    }});
                    if ws.send(Message::text(push.to_string())).await.is_err() {
                        return;
                    }
                }
                // With a bounded consumer, the client must also be able to
                // shut down while the socket task is blocked publishing.
                while ws.next().await.is_some_and(|frame| frame.is_ok()) {}
            });
            let client =
                crate::Client::connect(Config::new(format!("127.0.0.1:{port}"), "flood-test"));
            let events = client.events();
            timeout(Duration::from_secs(2), async {
                while events.len() < crate::events::EVENT_LIMIT {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(events.len(), crate::events::EVENT_LIMIT);
            let mut expected = 0;
            for _ in 0..crate::events::EVENT_LIMIT {
                if let Event::Message(value) = events.recv().await.unwrap() {
                    assert_eq!(value["payload"]["n"], expected);
                    expected += 1;
                }
            }
            assert!(expected > 0);
            drop(client); // receiver is intentionally still alive and may be full
            timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn the_line_names_the_link_and_warns_when_it_is_unhealthy() {
        let since = 1_000_000;
        let now = since + 3 * 3_600_000;
        let up = LinkHealth {
            state: LinkState::Connected,
            connected_since: Some(since),
            rtt_ms: Some(12),
            rtt_median_ms: Some(12),
            drops_last_hour: 0,
            drops_24h: 0,
            misses_last_hour: 0,
            last_error: None,
            last_error_at: None,
        };
        assert_eq!(
            up.summary(now),
            ("link up 3h \u{b7} 12 ms \u{b7} 0 drops/h".into(), false)
        );
        let mut slow = up.clone();
        slow.rtt_ms = Some(201);
        slow.rtt_median_ms = Some(201);
        let (text, warn) = slow.summary(now);
        assert!(warn, "{text}");
        assert!(text.contains("201 ms"), "{text}");
        let mut dropped = up.clone();
        dropped.drops_last_hour = 1;
        assert!(dropped.summary(now).1);
        let lost = LinkHealth {
            state: LinkState::Lost,
            connected_since: None,
            rtt_ms: None,
            rtt_median_ms: None,
            drops_last_hour: 2,
            ..up
        };
        assert_eq!(
            lost.summary(now),
            ("link lost \u{b7} 2 drops/h".into(), true)
        );
    }

    #[test]
    fn the_median_is_the_middle_of_the_last_samples() {
        let mut samples = VecDeque::new();
        for ms in [30, 10, 20] {
            samples.push_back(ms);
        }
        assert_eq!(median(&samples), Some(20));
        samples.push_back(40);
        assert_eq!(median(&samples), Some(25));
    }

    #[test]
    fn old_drops_leave_the_window_and_the_ring_does_not_grow() {
        let mut tracker = Tracker::default();
        let now = 10 * DAY_MS;
        push_capped(&mut tracker.drops, DROP_RING, now - DAY_MS - 1);
        push_capped(&mut tracker.drops, DROP_RING, now - HOUR_MS - 1);
        push_capped(&mut tracker.drops, DROP_RING, now - 1_000);
        let health = tracker.snapshot_at(now);
        assert_eq!(health.drops_24h, 2);
        assert_eq!(health.drops_last_hour, 1);
        tracker.drops.clear();
        for _ in 0..DROP_RING + 10 {
            push_capped(&mut tracker.drops, DROP_RING, now);
        }
        assert_eq!(tracker.drops.len(), DROP_RING);
        assert_eq!(
            tracker.snapshot_at(now).drops_last_hour,
            u32::try_from(DROP_RING).unwrap()
        );
    }

    #[test]
    fn a_loss_before_connect_is_not_a_drop_and_one_after_is() {
        let health = Health::default();
        health.note_connecting();
        health.note_lost("connect timed out".into());
        assert_eq!(health.snapshot().drops_last_hour, 0);
        assert_eq!(health.snapshot().state, LinkState::Lost);
        health.note_connected();
        health.note_miss();
        health.note_lost("heartbeat timed out".into());
        let lost = health.snapshot();
        assert_eq!(lost.drops_last_hour, 1);
        assert_eq!(lost.drops_24h, 1);
        assert_eq!(lost.misses_last_hour, 1);
        assert!(lost.connected_since.is_none());
        assert_eq!(lost.last_error.as_deref(), Some("heartbeat timed out"));
        health.note_connecting();
        health.note_connected();
        let again = health.snapshot();
        assert_eq!(again.state, LinkState::Connected);
        assert!(again.connected_since.is_some());
        assert_ne!(again.connected_since, lost.connected_since);
        assert_eq!(again.drops_last_hour, 1);
        assert!(
            again.rtt_ms.is_none(),
            "a new connection has no round trip yet"
        );
    }

    fn fast() -> Timing {
        Timing {
            heartbeat_every: Duration::from_millis(20),
            heartbeat_timeout: Duration::from_millis(50),
            backoff_base: Duration::from_millis(40),
            backoff_max: Duration::from_millis(80),
        }
    }

    async fn until_link(
        client: &crate::Client,
        what: &str,
        pred: impl Fn(&LinkHealth) -> bool,
    ) -> LinkHealth {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let link = client.link();
            if pred(&link) {
                return link;
            }
            assert!(Instant::now() < deadline, "no {what}: {link:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// One request to drop the socket currently being served. A later
    /// connection is left up: the permit wakes a single waiter.
    struct DropOnce {
        notify: tokio::sync::Notify,
        armed: std::sync::atomic::AtomicBool,
    }

    /// Answers hellos, and pings when `answer_pings` is set. Drops the
    /// socket in hand once [`DropOnce`] is armed, then keeps accepting.
    async fn serve_links(
        listener: tokio::net::TcpListener,
        close: Arc<DropOnce>,
        answer_pings: bool,
    ) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };
            let mut greeted = false;
            loop {
                tokio::select! {
                    _ = close.notify.notified() => {
                        if close.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                    }
                    frame = socket.next() => {
                        let Some(Ok(frame)) = frame else { break };
                        let Message::Text(text) = frame else { continue };
                        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        if value["type"] == "hello" && !greeted {
                            greeted = true;
                            let info = json!({
                                "type": "status",
                                "payload": {
                                    "status": "server_info",
                                    "serverId": "srv_link",
                                    "hostname": "loopback",
                                    "version": "test"
                                }
                            });
                            if socket.send(Message::text(info.to_string())).await.is_err() {
                                break;
                            }
                        } else if value["type"] == "ping" && answer_pings
                            && socket.send(Message::text(r#"{"type":"pong"}"#)).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_dropped_connection_counts_and_the_next_one_starts_its_clock_again() {
        crate::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let close = Arc::new(DropOnce {
                notify: tokio::sync::Notify::new(),
                armed: std::sync::atomic::AtomicBool::new(false),
            });
            let server = tokio::spawn(serve_links(listener, Arc::clone(&close), true));
            let mut config = Config::new(format!("127.0.0.1:{port}"), "cid_link");
            config.timing = fast();
            let client = crate::Client::connect(config);
            let up = until_link(&client, "connected", |link| {
                link.state == LinkState::Connected
            })
            .await;
            let since = up.connected_since.expect("connected_since");
            let measured = until_link(&client, "a pong", |link| link.rtt_ms.is_some()).await;
            assert!(measured.rtt_ms.unwrap() < 1_000, "{measured:?}");
            assert!(measured.rtt_median_ms.is_some(), "{measured:?}");
            assert_eq!(measured.drops_last_hour, 0);
            assert_eq!(measured.misses_last_hour, 0);

            close.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            close.notify.notify_one();
            let dropped = until_link(&client, "a drop", |link| link.drops_last_hour >= 1).await;
            assert_eq!(dropped.drops_24h, dropped.drops_last_hour);
            let again = until_link(&client, "the reconnect", |link| {
                link.state == LinkState::Connected
                    && link.connected_since.is_some_and(|at| at > since)
            })
            .await;
            assert!(again.drops_last_hour >= 1, "{again:?}");
            assert!(again.connected_since.unwrap() > since);

            drop(client);
            server.abort();
        });
    }

    #[test]
    fn a_heartbeat_that_goes_unanswered_counts_as_a_miss() {
        crate::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let close = Arc::new(DropOnce {
                notify: tokio::sync::Notify::new(),
                armed: std::sync::atomic::AtomicBool::new(false),
            });
            let server = tokio::spawn(serve_links(listener, close, false));
            let mut config = Config::new(format!("127.0.0.1:{port}"), "cid_miss");
            config.timing = Timing {
                backoff_base: Duration::from_millis(200),
                ..fast()
            };
            let client = crate::Client::connect(config);
            // The miss and the drop it causes are counted one after the
            // other: wait for both.
            let missed = until_link(&client, "a miss and its drop", |link| {
                link.misses_last_hour >= 1 && link.drops_last_hour >= 1
            })
            .await;
            assert_eq!(
                missed.last_error.as_deref(),
                Some("heartbeat timed out"),
                "{missed:?}"
            );
            assert!(missed.last_error_at.is_some());
            drop(client);
            server.abort();
        });
    }
}
