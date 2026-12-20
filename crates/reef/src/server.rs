//! The listener. One port serves Skiff at `/` and the protocol's
//! WebSocket at `/ws`. A phone must say hello with a device token before
//! anything else, unless Reef is open; Reef only hears from phones
//! that said hello.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use burrow_tls::Conn;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};

use crate::config::Device;
use crate::proto::{self, ClientMsg, Limits, code};
use crate::reef::FromServer;

/// Skiff, the page phones load: one file, no build step.
const PAGE: &str = include_str!("web/index.html");
/// Set to a file to serve the page from it, read afresh on every request, so
/// a page change shows on refresh without a rebuild.
const PAGE_ENV: &str = "REEF_PAGE";

/// Requests bigger than this are not a phone's.
const MAX_HEAD: usize = 16 * 1024;
/// Most bytes of a JSON body for `/api/search`, `/api/ask`, `/api/hosts`,
/// `/api/labels`, `/api/settings`, and Burrow's `op::FIND`.
pub(crate) const MAX_BODY: usize = 64 * 1024;
/// Frames from a phone are small; anything bigger is refused.
const MAX_FRAME: usize = 64 * 1024;
/// Except a message with images, which the phone shrinks first; only once
/// it has said hello.
const MAX_IMAGE_FRAME: usize = 12 * 1024 * 1024;
/// What a WebSocket may send before its hello is accepted. tungstenite
/// cannot lower its frame limit for the start of a socket, so the socket
/// itself stops reading past this, and a stranger's huge first frame is
/// dropped long before it is buffered.
const BEFORE_HELLO: usize = MAX_FRAME;
const EXTENSIONS: &str = "/api/extensions/";
const AGENTS: &str = "/api/agents/";
/// What a desktop may send through to a daemon, as a daemon client may:
/// paseo-client's own limits.
const RELAY_MESSAGE: usize = 64 * 1024 * 1024;
const RELAY_FRAME: usize = 16 * 1024 * 1024;
/// Connections not yet signed in, at once; more are turned away.
const MAX_STRANGERS: usize = 16;
/// How long [`respond`] waits without write progress for a client to accept an
/// answer before dropping the socket, so an unauthenticated client cannot hold
/// a stranger slot while a slow steady reader still receives the whole response.
const RESPOND_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Who may use Reef, and by which names it may be reached.
#[derive(Debug, Clone)]
pub(crate) struct Gate {
    pub devices: Vec<Device>,
    pub open: bool,
    pub host_names: Vec<String>,
    pub require_tls: bool,
}

/// What the listener has of its own, beside Reef's state: how it takes TLS,
/// Find, and the services reached through Reef.
pub(crate) struct Services {
    pub tls: burrow_tls::Server,
    pub search: Arc<crate::search::Search>,
    pub proxy: Arc<crate::proxy::Proxy>,
}

/// What signed-in requests to Find and the proxy may hold at once, across
/// every client: so many requests, and so many bytes of request bodies.
/// Each request has limits of its own; these bound them all together, so
/// many slow ones cannot run Reef out of memory. Past them, a `503`.
pub(crate) struct Admission {
    requests: Arc<tokio::sync::Semaphore>,
    bytes: Arc<tokio::sync::Semaphore>,
}

impl Admission {
    pub fn new(requests: usize, bytes: usize) -> Self {
        Self {
            requests: Arc::new(tokio::sync::Semaphore::new(requests)),
            bytes: Arc::new(tokio::sync::Semaphore::new(bytes)),
        }
    }

    /// A place for one more request, held until it ends.
    pub fn enter(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.requests.clone().try_acquire_owned().ok()
    }

    /// Room for a body of `bytes`, held while it is.
    pub fn hold(&self, bytes: usize) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.bytes.try_acquire_many(u32::try_from(bytes).ok()?).ok()
    }

    /// Room for a body of `bytes`, held across tasks until dropped.
    pub fn hold_owned(&self, bytes: usize) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.bytes
            .clone()
            .try_acquire_many_owned(u32::try_from(bytes).ok()?)
            .ok()
    }
}

impl Default for Admission {
    /// 64 requests, and 64 MiB of bodies.
    fn default() -> Self {
        Self::new(64, 64 * 1024 * 1024)
    }
}

/// A connection that has not signed in yet. It counts against
/// [`MAX_STRANGERS`] until it says hello, or goes.
struct Stranger(Option<Arc<AtomicUsize>>);

impl Stranger {
    fn welcome(&mut self) {
        if let Some(count) = self.0.take() {
            count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        self.welcome();
    }
}

pub(crate) async fn serve(
    listener: TcpListener,
    gate: Arc<Gate>,
    limits: Limits,
    reef: mpsc::UnboundedSender<FromServer>,
    services: Arc<Services>,
) {
    let next = Arc::new(AtomicU64::new(1));
    let strangers = Arc::new(AtomicUsize::new(0));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        if strangers.fetch_add(1, Ordering::SeqCst) >= MAX_STRANGERS {
            // Too many sockets that have not signed in: this one goes.
            strangers.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            continue;
        }
        let stranger = Stranger(Some(strangers.clone()));
        let gate = gate.clone();
        let limits = limits.clone();
        let reef = reef.clone();
        let services = services.clone();
        let conn = next.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            handle(stream, conn, stranger, gate, limits, reef, services).await;
        });
    }
}

/// The request line and the headers this server looks at.
struct Head {
    method: String,
    path: String,
    upgrade: bool,
    host: Option<String>,
    origin: Option<String>,
    content_length: Option<usize>,
    authorization: Option<String>,
}

fn parse_head(bytes: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let method = request.next()?.to_string();
    let path = request.next()?.to_string();
    let mut head = Head {
        method,
        path,
        upgrade: false,
        host: None,
        origin: None,
        content_length: None,
        authorization: None,
    };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "upgrade" => head.upgrade = value.eq_ignore_ascii_case("websocket"),
            "host" => head.host = Some(value.to_string()),
            "origin" => head.origin = Some(value.to_string()),
            "content-length" => head.content_length = value.parse().ok(),
            "authorization" => head.authorization = Some(value.to_string()),
            _ => {}
        }
    }
    Some(head)
}

/// The token in an `Authorization: Bearer <token>` header (the scheme in any
/// case), without it.
fn bearer(head: &Head) -> Option<&str> {
    let value = head.authorization.as_deref()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Whether a request may use what Reef serves over HTTP: Reef is open, or
/// the request carries a device token. Its place is the `Authorization`
/// header, which a log of requests does not keep; only an image (`/image/`)
/// may carry it as `?t=`, since an `<img>` cannot send a header.
fn allowed(gate: &Gate, head: &Head) -> bool {
    gate.open
        || bearer(head).is_some_and(|token| known(&gate.devices, token))
        || (head.path.starts_with("/image/")
            && query(&head.path, "t").is_some_and(|token| known(&gate.devices, &token)))
}

/// The name in a Host header, without its port or IPv6 brackets.
fn host_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default();
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    }
}

/// Whether a request names Reef by an address it answers to: an IP
/// address, localhost, or a name given with `--host-name`. A page that
/// rebinds its own DNS name to Reef's address sends its own name, and
/// is refused.
fn host_allowed(host: Option<&str>, names: &[String]) -> bool {
    let Some(host) = host else {
        return false;
    };
    let name = host_name(host).to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<std::net::IpAddr>().is_ok()
        || names
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&name))
}

/// A browser page on another site may open a WebSocket to Reef; only
/// Reef's own page, or a client with no Origin, may.
fn origin_allowed(head: &Head) -> bool {
    let Some(origin) = head.origin.as_deref() else {
        return true;
    };
    let origin_host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    head.host.as_deref() == Some(origin_host)
}

async fn handle(
    stream: TcpStream,
    conn: u64,
    stranger: Stranger,
    gate: Arc<Gate>,
    limits: Limits,
    reef: mpsc::UnboundedSender<FromServer>,
    services: Arc<Services>,
) {
    // One wait for the handshake and the head, as a stranger's place is held
    // through both.
    let by = tokio::time::Instant::now() + limits.hello_timeout;
    let Ok(Ok(mut stream)) = timeout_at(by, services.tls.accept(stream)).await else {
        return;
    };
    // Read the request head; the WebSocket handshake reads it again from
    // what was buffered here.
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let read_head = async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                return Some(end + 4);
            }
            if buffer.len() > MAX_HEAD {
                return None;
            }
        }
    };
    let Ok(Some(end)) = timeout_at(by, read_head).await else {
        return;
    };
    let Some(head) = parse_head(&buffer[..end]) else {
        return;
    };
    let path = head.path.split('?').next().unwrap_or("/");
    if !host_allowed(head.host.as_deref(), &gate.host_names) {
        let _ = respond(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            "Host not allowed: start Reef with --host-name <the name you use>",
        )
        .await;
        return;
    }
    if gate.require_tls && !stream.is_private() {
        let _ = respond(
            &mut stream,
            "426 Upgrade Required",
            "text/plain",
            "This Reef takes encrypted connections only: use its https:// address",
        )
        .await;
        return;
    }
    // A desktop in reef mode, to one host's daemon through Reef.
    if head.upgrade && path.starts_with(crate::relay::PREFIX) {
        let mut stranger = stranger;
        let refused = if !allowed(&gate, &head) {
            Some(("401 Unauthorized", "Unauthorized"))
        } else if !origin_allowed(&head) {
            Some(("403 Forbidden", "Origin not allowed"))
        } else {
            None
        };
        if let Some((status, why)) = refused {
            let _ = respond(&mut stream, status, "text/plain", why).await;
            return;
        }
        let daemon = match crate::relay::host_in(path) {
            Some(id) => {
                let (reply, answer) = tokio::sync::oneshot::channel();
                if reef.send(FromServer::Daemon { id, reply }).is_err() {
                    return;
                }
                answer.await.ok().flatten()
            }
            None => None,
        };
        let Some(daemon) = daemon else {
            let _ = respond(&mut stream, "404 Not Found", "text/plain", "No such host").await;
            return;
        };
        // Signed in by its token: big frames, as the daemon's own are.
        let stream = Prefixed {
            prefix: buffer,
            at: 0,
            inner: stream,
            read: 0,
            signed_in: Arc::new(AtomicBool::new(true)),
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(RELAY_MESSAGE))
            .max_frame_size(Some(RELAY_FRAME));
        let Ok(socket) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await
        else {
            return;
        };
        stranger.welcome();
        crate::relay::pass(socket, daemon).await;
        return;
    }
    // Find, and services reached through Reef. An ask, or an answer that
    // streams, can take a while: once signed in, it holds no stranger's place.
    let find = match (head.method.as_str(), path) {
        ("POST", "/api/search") => Some(crate::search::Verb::Search),
        ("POST", "/api/ask") => Some(crate::search::Verb::Ask),
        _ => None,
    };
    let proxied = !head.upgrade && path.starts_with(crate::proxy::PREFIX);
    if find.is_some() || proxied {
        let mut stranger = stranger;
        // An ask can cost, and a proxied call can change things: a page on
        // another site may not make them, as for edits.
        let refused = if !allowed(&gate, &head) {
            Some(("401 Unauthorized", "Unauthorized"))
        } else if !origin_allowed(&head) {
            Some(("403 Forbidden", "Origin not allowed"))
        } else {
            None
        };
        if let Some((status, why)) = refused {
            let _ = respond(&mut stream, status, "text/plain", why).await;
            return;
        }
        // Out of the strangers' count, into the signed-in requests' own.
        let admission = services.search.admission();
        let Some(_place) = admission.enter() else {
            let busy = "Reef is busy; try again";
            let _ = respond(&mut stream, "503 Service Unavailable", "text/plain", busy).await;
            return;
        };
        stranger.welcome();
        let _ = match find {
            Some(verb) => {
                let Some(length) = head.content_length else {
                    let _ = respond(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain",
                        "A body needs a Content-Length",
                    )
                    .await;
                    return;
                };
                if length > MAX_BODY {
                    let _ = respond(
                        &mut stream,
                        "413 Content Too Large",
                        "text/plain",
                        "The body is too big",
                    )
                    .await;
                    return;
                }
                let Some(_held) = admission.hold(length) else {
                    let busy = "Reef is busy; try again";
                    let _ =
                        respond(&mut stream, "503 Service Unavailable", "text/plain", busy).await;
                    return;
                };
                match read_body(&mut stream, &buffer[end..], Some(length), &limits).await {
                    Ok(body) => {
                        let body = body.unwrap_or_default();
                        services.search.serve(verb, &body, &mut stream).await
                    }
                    Err(problem) => respond_body_error(&mut stream, problem, &limits).await,
                }
            }
            None => {
                let (head, rest) = buffer.split_at(end);
                let (proxy, wait) = (&services.proxy, limits.hello_timeout);
                crate::proxy::pass(&mut stream, head, rest, proxy, wait, admission).await
            }
        };
        return;
    }
    if head.upgrade && path == "/ws" {
        if !origin_allowed(&head) {
            let _ = respond(
                &mut stream,
                "403 Forbidden",
                "text/plain",
                "Origin not allowed",
            )
            .await;
            return;
        }
        let signed_in = Arc::new(AtomicBool::new(false));
        let stream = Prefixed {
            prefix: buffer,
            at: 0,
            inner: stream,
            read: 0,
            signed_in: signed_in.clone(),
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_IMAGE_FRAME))
            .max_frame_size(Some(MAX_IMAGE_FRAME));
        let Ok(socket) = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await
        else {
            return;
        };
        session(socket, conn, stranger, signed_in, gate, limits, reef).await;
        return;
    }
    let mut stranger = stranger;
    let _ = match (head.method.as_str(), path) {
        ("GET", "/" | "/index.html") => {
            let page =
                std::env::var_os(PAGE_ENV).and_then(|path| std::fs::read_to_string(path).ok());
            let page = page.as_deref().unwrap_or(PAGE);
            respond(&mut stream, "200 OK", "text/html; charset=utf-8", page).await
        }
        ("GET", "/healthz") => respond(&mut stream, "200 OK", "text/plain", "ok").await,
        ("GET" | "POST", "/api/labels") => {
            // An edit from a page on another site, which a browser would send
            // with its Origin, is refused.
            let edit = head.method == "POST";
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else if edit && !origin_allowed(&head) {
                respond(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    "Origin not allowed",
                )
                .await
            } else {
                stranger.welcome();
                let body = if edit {
                    read_body(&mut stream, &buffer[end..], head.content_length, &limits).await
                } else {
                    Ok(None)
                };
                match body {
                    Ok(edit) => labels(&mut stream, edit, &reef).await,
                    Err(problem) => respond_body_error(&mut stream, problem, &limits).await,
                }
            }
        }
        ("GET" | "POST", "/api/settings") => {
            // Reef's own settings, for a desktop in reef mode; an edit from
            // a page on another site is refused, as for labels.
            let edit = head.method == "POST";
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else if edit && !origin_allowed(&head) {
                respond(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    "Origin not allowed",
                )
                .await
            } else {
                stranger.welcome();
                let body = if edit {
                    read_body(&mut stream, &buffer[end..], head.content_length, &limits).await
                } else {
                    Ok(None)
                };
                match body {
                    Ok(edit) => settings(&mut stream, edit, &reef, &services).await,
                    Err(problem) => respond_body_error(&mut stream, problem, &limits).await,
                }
            }
        }
        ("GET" | "POST", p) if p.starts_with(EXTENSIONS) => {
            let edit = head.method == "POST";
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else if edit && !origin_allowed(&head) {
                respond(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    "Origin not allowed",
                )
                .await
            } else {
                stranger.welcome();
                let body = if edit {
                    read_body(&mut stream, &buffer[end..], head.content_length, &limits).await
                } else {
                    Ok(None)
                };
                match body {
                    Ok(edit) => extension(&mut stream, &p[EXTENSIONS.len()..], edit, &reef).await,
                    Err(problem) => respond_body_error(&mut stream, problem, &limits).await,
                }
            }
        }
        ("GET" | "POST", "/api/hosts") => {
            let edit = head.method == "POST";
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else if edit && !origin_allowed(&head) {
                respond(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    "Origin not allowed",
                )
                .await
            } else {
                stranger.welcome();
                let body = if edit {
                    read_body(&mut stream, &buffer[end..], head.content_length, &limits).await
                } else {
                    Ok(None)
                };
                match body {
                    Ok(edit) => hosts(&mut stream, edit, &reef).await,
                    Err(problem) => respond_body_error(&mut stream, problem, &limits).await,
                }
            }
        }
        ("GET", p) if p.starts_with(AGENTS) => {
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else {
                stranger.welcome();
                let key = p[AGENTS.len()..].to_string();
                match services.search.recorded_for_device(key).await {
                    Some(found) => {
                        let found = serde_json::json!({
                            "host": found.host, "id": found.id, "title": found.title,
                        });
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &found.to_string(),
                        )
                        .await
                    }
                    None => respond(&mut stream, "404 Not Found", "text/plain", "Not found").await,
                }
            }
        }
        ("GET", p) if p.starts_with("/image/") => {
            if !allowed(&gate, &head) {
                respond(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain",
                    "Unauthorized",
                )
                .await
            } else {
                stranger.welcome();
                image(&mut stream, &p["/image/".len()..], &reef).await
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", "Not found").await,
    };
}

async fn write_all_idle(
    stream: &mut Conn,
    mut data: &[u8],
    wait: std::time::Duration,
) -> std::io::Result<()> {
    while !data.is_empty() {
        let written = match timeout(wait, stream.write(data)).await {
            Ok(Ok(0)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(Ok(n)) => n,
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the client stopped reading",
                ));
            }
        };
        data = &data[written..];
    }
    Ok(())
}

async fn respond_with_wait(
    stream: &mut Conn,
    status: &str,
    content_type: &str,
    body: &str,
    wait: std::time::Duration,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_all_idle(stream, head.as_bytes(), wait).await?;
    write_all_idle(stream, body.as_bytes(), wait).await?;
    match timeout(wait, stream.shutdown()).await {
        Ok(done) => done,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the client stopped reading",
        )),
    }
}

pub(crate) async fn respond(
    stream: &mut Conn,
    status: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    respond_with_wait(stream, status, content_type, body, RESPOND_WAIT).await
}

/// One value from a path's query string, percent-decoded: the page encodes
/// what it sends, and a token may hold `+`, `/` or `=`.
fn query(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?
        .1
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| percent_decode(v))
}

/// `%XX` escapes to their bytes; None when they do not make UTF-8. A `+`
/// stays a `+`: the page encodes with `encodeURIComponent`.
pub(crate) fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn known(devices: &[Device], token: &str) -> bool {
    !token.is_empty() && devices.iter().any(|d| same(&d.token, token))
}

/// Total deadline for reading a request body of `length` bytes: at least
/// `base`, plus 1 s per 64 KiB so steady large uploads succeed while trickling
/// clients remain bounded.
pub(crate) fn body_deadline(base: std::time::Duration, length: usize) -> tokio::time::Instant {
    let extra = std::time::Duration::from_secs((length / (64 * 1024)) as u64);
    tokio::time::Instant::now() + base + extra
}

/// A request body of `length` bytes as JSON, from what was read with the
/// head (`read`) and the rest of the stream, bounded by an idle read timeout
/// and a total deadline scaled by `length`.
async fn read_body(
    stream: &mut Conn,
    read: &[u8],
    length: Option<usize>,
    limits: &Limits,
) -> Result<Option<Value>, &'static str> {
    let length = length.ok_or("A body needs a Content-Length")?;
    if length > MAX_BODY {
        return Err("The body is too big");
    }
    let deadline = body_deadline(limits.hello_timeout, length);
    let mut body = read.to_vec();
    let mut chunk = [0u8; 4096];
    while body.len() < length {
        let step = (tokio::time::Instant::now() + limits.hello_timeout).min(deadline);
        let n = match tokio::time::timeout_at(step, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => n,
            Ok(_) => return Err("The body ended early"),
            Err(_) => return Err("The body timed out"),
        };
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| "The body is not JSON")
}

async fn respond_body_error(
    stream: &mut Conn,
    problem: &'static str,
    limits: &Limits,
) -> std::io::Result<()> {
    let status = match problem {
        "The body is too big" => "413 Content Too Large",
        "The body timed out" => "408 Request Timeout",
        _ => "400 Bad Request",
    };
    match timeout(
        limits.hello_timeout,
        respond(stream, status, "text/plain", problem),
    )
    .await
    {
        Ok(done) => done,
        Err(_) => Ok(()),
    }
}

/// `/api/labels`: the catalog, after `edit` if one came, as JSON.
async fn labels(
    stream: &mut Conn,
    edit: Option<Value>,
    reef: &mpsc::UnboundedSender<FromServer>,
) -> std::io::Result<()> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    if reef.send(FromServer::Labels { edit, reply }).is_err() {
        return respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await;
    }
    match answer.await {
        Ok(answer) => respond(stream, "200 OK", "application/json", &answer.to_string()).await,
        Err(_) => respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await,
    }
}

/// `/api/settings`: Reef's settings, after an edit if one came, as JSON;
/// with what Find offers (whether there is Ask, and which backends) and the
/// proxy's targets, which are Reef's config and not edited here.
async fn settings(
    stream: &mut Conn,
    edit: Option<Value>,
    reef: &mpsc::UnboundedSender<FromServer>,
    services: &Services,
) -> std::io::Result<()> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    if reef.send(FromServer::Settings { edit, reply }).is_err() {
        return respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await;
    }
    match answer.await {
        Ok(mut answer) => {
            answer["search"] = services.search.advertise();
            answer["proxy"] = serde_json::json!(services.proxy.names());
            respond(stream, "200 OK", "application/json", &answer.to_string()).await
        }
        Err(_) => respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await,
    }
}

/// `/api/extensions/<name>`: what the extension answers, after `edit` if
/// one came.
async fn extension(
    stream: &mut Conn,
    name: &str,
    edit: Option<Value>,
    reef: &mpsc::UnboundedSender<FromServer>,
) -> std::io::Result<()> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    let name = name.to_string();
    let asked = reef.send(FromServer::Extension { name, edit, reply });
    match (asked, answer.await) {
        (Ok(()), Ok(Some(Ok(answer)))) => {
            respond(stream, "200 OK", "application/json", &answer.to_string()).await
        }
        (Ok(()), Ok(Some(Err(problem)))) => {
            respond(stream, "400 Bad Request", "text/plain", &problem).await
        }
        (Ok(()), Ok(None)) => respond(stream, "404 Not Found", "text/plain", "Not found").await,
        _ => respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await,
    }
}

/// `/api/hosts`: the fleet for a desktop in reef mode, after `edit` if one came, as JSON.
async fn hosts(
    stream: &mut Conn,
    edit: Option<Value>,
    reef: &mpsc::UnboundedSender<FromServer>,
) -> std::io::Result<()> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    if reef.send(FromServer::Hosts { edit, reply }).is_err() {
        return respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await;
    }
    match answer.await {
        Ok(hosts) => respond(stream, "200 OK", "application/json", &hosts.to_string()).await,
        Err(_) => respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await,
    }
}

/// Sends one image from a conversation: one sent inline, kept for good
/// since its key is its contents, or one a daemon keeps in a file, read
/// from the daemon.
async fn image(
    stream: &mut Conn,
    key: &str,
    reef: &mpsc::UnboundedSender<FromServer>,
) -> std::io::Result<()> {
    use base64::Engine;
    let Ok(key) = u64::from_str_radix(key, 16) else {
        return respond(stream, "404 Not Found", "text/plain", "Not found").await;
    };
    let (reply, found) = tokio::sync::oneshot::channel();
    if reef.send(FromServer::Image { key, reply }).is_err() {
        return respond(stream, "503 Service Unavailable", "text/plain", "Stopping").await;
    }
    let found = found.await.ok().flatten();
    let decoded = found.as_ref().and_then(|served| {
        base64::engine::general_purpose::STANDARD
            .decode(served.image.data.trim())
            .ok()
            .map(|bytes| (served.image.mime_type.as_str(), bytes))
    });
    let Some((mime, bytes)) = decoded else {
        return respond(stream, "404 Not Found", "text/plain", "Not found").await;
    };
    // Only raster types as themselves: anything else, SVG included, could
    // run script on this origin if opened directly.
    let raster = [
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "image/avif",
        "image/bmp",
    ];
    let mime = if raster.contains(&mime) {
        mime
    } else {
        "application/octet-stream"
    };
    // A file's key names where it is, not what is in it: kept for a day.
    let cache = match found.as_ref().is_some_and(|served| served.by_content) {
        true => "private, max-age=31536000, immutable",
        false => "private, max-age=86400",
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
         Cache-Control: {cache}\r\n\
         X-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; sandbox\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.shutdown().await
}

/// Compares without stopping at the first difference, so timing does not
/// tell how much of a guess was right.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= (*x ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

async fn session<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    conn: u64,
    mut stranger: Stranger,
    signed_in: Arc<AtomicBool>,
    gate: Arc<Gate>,
    limits: Limits,
    reef: mpsc::UnboundedSender<FromServer>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = socket.split();
    let refuse =
        |code: &str, message: &str| Message::text(proto::error(None, code, message).to_string());
    let close = |reason: &str| {
        Message::Close(Some(CloseFrame {
            code: CloseCode::Library(4401),
            reason: reason.to_string().into(),
        }))
    };

    // The first frame says who this is.
    let first = match timeout(limits.hello_timeout, stream.next()).await {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= MAX_FRAME => {
            proto::parse(text.as_str(), &limits)
        }
        _ => return,
    };
    let device = match first {
        Ok(ClientMsg::Hello {
            version,
            token,
            device,
        }) => {
            if version > proto::VERSION {
                let _ = sink
                    .send(refuse(code::VERSION, "this Reef speaks protocol version 0"))
                    .await;
                let _ = sink.send(close("Unsupported version")).await;
                return;
            }
            match gate.devices.iter().find(|d| same(&d.token, &token)) {
                Some(known) if !token.is_empty() => known.name.clone(),
                // An open Reef takes any phone, named as it names itself.
                _ if gate.open => device.unwrap_or_else(|| "phone".into()),
                _ => {
                    let _ = sink
                        .send(refuse(code::UNAUTHORIZED, "unknown device token"))
                        .await;
                    let _ = sink.send(close("Unauthorized")).await;
                    return;
                }
            }
        }
        _ => {
            let _ = sink
                .send(refuse(
                    code::UNAUTHORIZED,
                    "say hello with a device token first",
                ))
                .await;
            let _ = sink.send(close("Hello first")).await;
            return;
        }
    };

    // Signed in: big frames (images) are allowed from here on.
    signed_in.store(true, Ordering::SeqCst);
    stranger.welcome();

    let (out_tx, mut out_rx) = mpsc::channel::<String>(limits.outbox);
    if reef
        .send(FromServer::Connected {
            conn,
            device,
            out: out_tx,
        })
        .is_err()
    {
        return;
    }
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(std::time::Duration::from_secs(30));
        ping.tick().await;
        loop {
            tokio::select! {
                frame = out_rx.recv() => match frame {
                    Some(text) => {
                        if sink.send(Message::text(text)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sink.close().await;
    });
    loop {
        let frame = match timeout(limits.idle_timeout, stream.next()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => break,
        };
        match frame {
            Message::Text(text) => {
                let mut message = proto::parse_or_invalid(text.as_str(), &limits);
                if text.len() > MAX_FRAME && !carries_images(&message) {
                    // With its req, so the phone's waiting button lets go.
                    let req = match &message {
                        ClientMsg::Action { req, .. } | ClientMsg::Invalid { req, .. } => {
                            req.clone()
                        }
                        _ => None,
                    };
                    message = ClientMsg::Invalid {
                        req,
                        problem: "frame too big".into(),
                    };
                }
                let message = Box::new(message);
                if reef.send(FromServer::Message { conn, message }).is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            // Pings and pongs show the phone is there; tungstenite answers
            // pings itself.
            _ => {}
        }
    }
    let _ = reef.send(FromServer::Closed { conn });
    writer.abort();
}

/// Whether a frame is a message with images, the one kind allowed to be big.
fn carries_images(message: &ClientMsg) -> bool {
    matches!(message, ClientMsg::Action { action, body, .. }
        if matches!(action.as_str(), "send" | "steer" | "switch_provider")
            && body["images"].as_array().is_some_and(|images| !images.is_empty()))
}

/// A stream that first yields bytes already read from it, and reads no
/// more than [`BEFORE_HELLO`] from the socket until it is signed in.
struct Prefixed {
    prefix: Vec<u8>,
    at: usize,
    inner: Conn,
    /// Bytes read from the socket so far, while not signed in.
    read: usize,
    signed_in: Arc<AtomicBool>,
}

impl AsyncRead for Prefixed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.at < self.prefix.len() {
            let rest = &self.prefix[self.at..];
            let n = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..n]);
            self.at += n;
            return Poll::Ready(Ok(()));
        }
        let signed_in = self.signed_in.load(Ordering::SeqCst);
        if !signed_in && self.read >= BEFORE_HELLO {
            return Poll::Ready(Err(std::io::Error::other("too much before hello")));
        }
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if !signed_in {
            self.read += buf.filled().len() - before;
        }
        polled
    }
}

impl AsyncWrite for Prefixed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_parse_and_foreign_origins_are_refused() {
        let head = parse_head(
            b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:6798\r\nUpgrade: websocket\r\nOrigin: http://127.0.0.1:6798\r\n\r\n",
        )
        .unwrap();
        assert!(head.upgrade);
        assert_eq!(head.path, "/ws");
        assert!(origin_allowed(&head));
        let foreign = Head {
            origin: Some("https://example.com".into()),
            ..head
        };
        assert!(!origin_allowed(&foreign));
    }

    #[test]
    fn a_device_token_comes_in_the_bearer_header_or_in_the_query() {
        let gate = |open| Gate {
            devices: vec![Device {
                name: "phone".into(),
                token: "tok+/=".into(),
            }],
            open,
            host_names: Vec::new(),
            require_tls: false,
        };
        let head = |path: &str, authorization: Option<&str>| {
            let mut text = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:6798\r\n");
            if let Some(value) = authorization {
                text.push_str(&format!("Authorization: {value}\r\n"));
            }
            parse_head(text.as_bytes()).unwrap()
        };
        assert_eq!(bearer(&head("/api/hosts", Some("Bearer abc"))), Some("abc"));
        // The scheme in any case; nothing else is a bearer token.
        assert_eq!(bearer(&head("/", Some("bearer  abc "))), Some("abc"));
        assert_eq!(bearer(&head("/", Some("BEARER abc"))), Some("abc"));
        for not in [Some("Basic abc"), Some("Bearer"), Some("abc"), None] {
            assert_eq!(bearer(&head("/", not)), None, "{not:?}");
        }

        let closed = gate(false);
        assert!(allowed(&closed, &head("/api/hosts", Some("Bearer tok+/="))));
        // An image may carry it in the query, percent-encoded; the API may not.
        assert!(allowed(&closed, &head("/image/ab?t=tok%2B%2F%3D", None)));
        assert!(!allowed(&closed, &head("/api/hosts?t=tok%2B%2F%3D", None)));
        // Either one right is enough; neither right, or none, is not.
        assert!(allowed(
            &closed,
            &head("/api/hosts?t=wrong", Some("Bearer tok+/="))
        ));
        for (path, authorization) in [
            ("/api/hosts", None),
            ("/api/hosts", Some("Bearer wrong")),
            ("/api/hosts", Some("Bearer ")),
            ("/api/hosts", Some("Basic tok+/=")),
            ("/api/hosts", Some("tok+/=")),
            ("/api/hosts?t=wrong", Some("Bearer also-wrong")),
            ("/api/hosts?t=", None),
        ] {
            assert!(
                !allowed(&closed, &head(path, authorization)),
                "{path} {authorization:?}"
            );
        }
        // Reef run open asks for none.
        assert!(allowed(&gate(true), &head("/api/hosts", None)));
    }

    #[test]
    fn only_addresses_and_given_names_may_be_the_host() {
        let names = vec!["reef.example.ts.net".to_string()];
        for ok in [
            "127.0.0.1:6798",
            "192.0.2.20",
            "[::1]:6798",
            "localhost:6798",
            "phone.localhost",
            "REEF.example.ts.net:443",
        ] {
            assert!(host_allowed(Some(ok), &names), "{ok}");
        }
        for refused in ["evil.example.com", "reef.example.ts.net.evil.test:80", ""] {
            assert!(!host_allowed(Some(refused), &names), "{refused}");
        }
        assert!(!host_allowed(None, &names));
    }

    #[test]
    fn query_values_are_percent_decoded() {
        assert_eq!(
            query("/image/ab?t=a%2Bb%2Fc%3D", "t").as_deref(),
            Some("a+b/c=")
        );
        assert_eq!(
            query("/image/ab?x=1&t=plain", "t").as_deref(),
            Some("plain")
        );
        assert_eq!(query("/image/ab?t=bad%zz", "t"), None);
        assert_eq!(query("/image/ab", "t"), None);
    }

    /// The page is plain script with no test runner, so this only checks
    /// that it is Skiff's and keeps nothing under the old `hub-` keys.
    #[test]
    fn skiff_keeps_its_storage_under_its_own_names() {
        for key in [r#"getItem("skiff-prefs")"#, r#"getItem("skiff-token")"#] {
            assert!(PAGE.contains(key), "{key}");
        }
        assert!(!PAGE.contains("\"hub-prefs\"") && !PAGE.contains("\"hub-token\""));
        assert!(PAGE.contains("<title>Skiff</title>"));
    }

    #[test]
    fn signed_in_requests_and_their_bodies_are_bounded_together() {
        let admission = Admission::new(1, 10);
        let first = admission.enter();
        assert!(first.is_some());
        assert!(admission.enter().is_none(), "one at a time");
        drop(first);
        assert!(admission.enter().is_some(), "free again once it ends");
        let held = admission.hold(8);
        assert!(held.is_some());
        assert!(admission.hold(3).is_none(), "past the bytes");
        drop(held);
        assert!(admission.hold(10).is_some());
        assert!(admission.hold(11).is_none());
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "ab"));
        assert!(!same("", "a"));
    }

    #[tokio::test(flavor = "multi_thread")]
    // Windows loopback buffers even the silent reader's 64 MB, so the write
    // never stalls and there is no timeout to see.
    #[cfg_attr(windows, ignore = "loopback sends do not block on Windows")]
    async fn respond_waits_per_write_not_on_the_whole_body() {
        let listen_sock = tokio::net::TcpSocket::new_v4().unwrap();
        listen_sock.set_send_buffer_size(16 * 1024).unwrap();
        listen_sock.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = listen_sock.listen(16).unwrap();
        let addr = listener.local_addr().unwrap();
        let body = "x".repeat(512 * 1024);
        let wait = std::time::Duration::from_millis(500);

        // Slow steady reader: takes > 800 ms total (> wait), still gets the whole body.
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_recv_buffer_size(16 * 1024).unwrap();
        let (server_res, client_res) = tokio::join!(
            async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = Conn::Plain(stream);
                respond_with_wait(&mut stream, "200 OK", "text/plain", &body, wait).await
            },
            async {
                let mut client = sock.connect(addr).await.unwrap();
                let mut received = Vec::new();
                let mut buf = [0u8; 16 * 1024];
                for _ in 0..20 {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    let n = client.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    received.extend_from_slice(&buf[..n]);
                }
                client.read_to_end(&mut received).await.unwrap();
                received
            }
        );
        server_res.unwrap();
        let text = String::from_utf8(client_res).unwrap();
        let (_, recv_body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(recv_body.len(), body.len());

        // Silent reader: never reads, so respond times out promptly.
        let huge_body = "x".repeat(64 * 1024 * 1024);
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.set_recv_buffer_size(16 * 1024).unwrap();
        let _client = sock.connect(addr).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = Conn::Plain(stream);
        let started = tokio::time::Instant::now();
        let err = respond_with_wait(&mut stream, "200 OK", "text/plain", &huge_body, wait)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_millis(800));
    }
}
