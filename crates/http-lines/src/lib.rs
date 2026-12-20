//! A small HTTP/1.1 client, for Reef's search backends and proxy targets and
//! for everything the desktop asks of Reef. Not a blocking client, for two
//! reasons: a request that is dropped closes its connection at once, so a
//! client that moves on stops the work it asked for (and Reef, in turn, the
//! backend's); and a body can be read as it comes, line by line, which
//! streamed answers need.
//!
//! One request per connection (`Connection: close`), over `http://` or
//! `https://`, with the body sized up front. Answers may be sized, chunked
//! or end when the connection does.
//!
//! [`request`] runs on the caller's tokio runtime. [`lines`] runs on this
//! crate's own, for a caller with none, such as a GPUI app; and
//! [`Service::call`] there too, waiting on the caller's thread.

mod lines;

mod service;

pub use lines::{Call, Lines, lines};
pub use service::Service;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use burrow_tls::{Conn, Pin};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;

/// The most an answer's head may be.
const MAX_HEAD: usize = 64 * 1024;

/// The most a body may be to be copied in after the head.
const SMALL_BODY: usize = 16 * 1024;

/// How long connecting and writing may take, apart from the answer's own
/// deadline. An unreachable host fails here rather than waiting out the
/// answer. Ten seconds, not five: a dropped first DNS query alone takes
/// glibc's five seconds, and the retry still has to finish.
const SEND_LIMIT: Duration = Duration::from_secs(10);

/// Headers a config adds to each request, such as a service's key. Never
/// printed: a config's `Debug` shows only their names.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Headers(pub BTreeMap<String, String>);

impl std::fmt::Debug for Headers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&String> = self.0.keys().collect();
        write!(f, "Headers({names:?}, values hidden)")
    }
}

/// A service's base address: where its paths are joined on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// The base path, without a slash at the end: empty for the root.
    pub path: String,
    /// The certificate the service must hold, for one that made its own.
    pub pin: Option<Pin>,
    strict: bool,
}

impl Url {
    /// `http://host[:port][/path]` or `https://…`, which may end in
    /// `?pin=sha256-…` ([`burrow_tls`]). No user name or password
    /// in it: a credential belongs in the config's headers, which are never
    /// logged, and not in an address, which is.
    pub fn parse(text: &str) -> Result<Self, String> {
        // Said without what may be a credential in it: a user or password,
        // or a query.
        let bad = |why: &str| format!("{:?} {why}", shown(text));
        let (tls, rest) = if let Some(rest) = text.strip_prefix("http://") {
            (false, rest)
        } else if let Some(rest) = text.strip_prefix("https://") {
            (true, rest)
        } else {
            return Err(bad("is not an http:// or https:// address"));
        };
        if text.contains(char::is_whitespace) {
            return Err(bad("has a space in it"));
        }
        let (rest, pin) = match rest.split_once("?pin=") {
            Some(_) if !tls => {
                return Err(bad("has a pin, which only an https:// address can"));
            }
            Some((rest, pin)) => (rest, Some(pin.parse::<Pin>().map_err(|err| bad(&err))?)),
            None => (rest, None),
        };
        if rest.contains(['?', '#']) {
            return Err(bad("has a query or fragment; give only a base address"));
        }
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err(bad(
                "has a user or password in it; put a credential in the headers",
            ));
        }
        let default = if tls { 443 } else { 80 };
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (host, after) = inner
                .split_once(']')
                .filter(|(host, _)| host.parse::<std::net::Ipv6Addr>().is_ok())
                .ok_or_else(|| bad("is not an address"))?;
            let port = match after.strip_prefix(':') {
                Some(port) => port.parse().map_err(|_| bad("has a bad port"))?,
                None if after.is_empty() => default,
                None => return Err(bad("is not an address")),
            };
            (host.to_string(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (
                    host.to_string(),
                    port.parse().map_err(|_| bad("has a bad port"))?,
                ),
                None => (authority.to_string(), default),
            }
        };
        if host.is_empty() {
            return Err(bad("has no host"));
        }
        if port == 0 || (host.contains(':') && !authority.starts_with('[')) {
            return Err(bad("is not an address"));
        }
        Ok(Self {
            tls,
            host,
            port,
            path: path.trim_end_matches('/').to_string(),
            strict: pin.is_some(),
            pin,
        })
    }

    /// This address with TLS only as [`burrow_tls`] makes it, as the
    /// WebSockets to the same service are: else a server that can never take
    /// those would be given the token first, over weaker encryption.
    pub fn strict(self) -> Self {
        Self {
            strict: true,
            ..self
        }
    }

    /// The Host header's value.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default = if self.tls { 443 } else { 80 };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// The request target for `rest` (which starts with a slash) under the
    /// base path.
    pub fn target(&self, rest: &str) -> String {
        format!("{}{rest}", self.path)
    }
}

/// An address as it may be logged: any user or password in it, and any
/// query or fragment, left out.
pub fn shown(text: &str) -> String {
    let (scheme, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), text),
    };
    let cut = rest.find(['?', '#']);
    let (rest, tail) = match cut {
        Some(at) => (&rest[..at], "?…"),
        None => (rest, ""),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("…@{host}"),
        None => authority.to_string(),
    };
    format!("{scheme}{authority}{path}{tail}")
}

/// `text` as one part of a target, percent-encoded.
pub fn encode(text: &str) -> String {
    (text.bytes())
        .map(
            |b| match b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                true => (b as char).to_string(),
                false => format!("%{b:02X}"),
            },
        )
        .collect()
}

/// `pairs` as a target's query, with its `?`.
pub fn query(pairs: &[(&str, &str)]) -> String {
    let pairs: Vec<String> = (pairs.iter())
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect();
    format!("?{}", pairs.join("&"))
}

/// A token, as HTTP has them for methods and header names.
pub fn token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// A header's value: no line breaks, NULs or other controls but a tab.
pub fn field_value(text: &str) -> bool {
    text.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

/// A request target: visible ASCII only, so nothing in it can end the
/// request line early.
fn request_target(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// The web's usual roots, as ureq has them for the recorder's `http` sinks.
fn tls() -> TlsConnector {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports the default versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    });
    TlsConnector::from(config.clone())
}

async fn connect(url: &Url) -> io::Result<Conn> {
    // Bounded with the write by [`send`], not left open on its own.
    let stream = TcpStream::connect((url.host.as_str(), url.port)).await?;
    let _ = stream.set_nodelay(true);
    if !url.tls {
        return Ok(Conn::Plain(stream));
    }
    if url.strict {
        return burrow_tls::connect(&url.host, url.pin, stream).await;
    }
    let name = rustls::pki_types::ServerName::try_from(url.host.clone())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let stream = tls().connect(name, stream).await?;
    Ok(Conn::Tls(Box::new(stream.into())))
}

/// How an answer's body ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Framing {
    /// This many bytes still to come.
    Length(u64),
    /// Chunked: this many bytes left in the current chunk, none before the
    /// first; `done` once the last chunk was read.
    Chunked { left: u64, done: bool },
    /// Until the connection closes.
    Close,
}

/// An answer: its status and headers, and its body to read as it comes.
pub struct Response {
    pub status: u16,
    /// The words after the status code, such as `Not Found`.
    pub reason: String,
    /// As they came, names in lower case.
    pub headers: Vec<(String, String)>,
    conn: Conn,
    /// Read from the connection and not yet used.
    buf: Vec<u8>,
    framing: Framing,
    /// Body bytes taken out by [`Self::line`] and not yet a whole line.
    pending: Vec<u8>,
    /// How much of `pending` is known to hold no line break, so a long line
    /// arriving in small parts is looked through once.
    scanned: usize,
}

/// Sends one request and reads the answer's head. `extra` headers go after
/// Reef's own (Host, Connection, Content-Length).
pub async fn request(
    url: &Url,
    method: &str,
    target: &str,
    extra: &[(String, String)],
    body: &[u8],
) -> io::Result<Response> {
    let sent = send(url, method, target, extra, body).await?;
    response(method, sent).await
}

/// Connects and writes the request, and stops before reading the answer.
/// Connecting, the name lookup, TLS and the write share one short deadline,
/// so an unreachable host fails in seconds. The answer's deadline starts
/// after this and is not spent on connecting.
pub(crate) async fn send(
    url: &Url,
    method: &str,
    target: &str,
    extra: &[(String, String)],
    body: &[u8],
) -> io::Result<Response> {
    // Nothing that could end a line, or the head, early: what is sent is
    // what was checked.
    let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_string()));
    if !token(method) {
        return refuse("a method that is not a token");
    }
    if !request_target(target) {
        return refuse("a request target with a space or control in it");
    }
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        url.authority(),
        body.len()
    );
    for (name, value) in extra {
        if !token(name) || !field_value(value) {
            return refuse("a header with a line break or control in it");
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    // A small body goes with the head. A server may refuse a request by its
    // head alone and close; a body still on its way then resets the
    // connection, and the refusal can be lost with it.
    let mut first = head.into_bytes();
    let rest = match body.len() <= SMALL_BODY {
        true => {
            first.extend_from_slice(body);
            &[][..]
        }
        false => body,
    };
    let sent = tokio::time::timeout(SEND_LIMIT, async {
        let mut conn = connect(url).await?;
        conn.write_all(&first).await?;
        conn.write_all(rest).await?;
        conn.flush().await?;
        Ok(Response {
            status: 0,
            reason: String::new(),
            headers: Vec::new(),
            conn,
            buf: Vec::new(),
            framing: Framing::Close,
            pending: Vec::new(),
            scanned: 0,
        })
    })
    .await;
    match sent {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "could not send in time",
        )),
    }
}

/// Reads the answer's head from a request [`send`] wrote.
pub(crate) async fn response(method: &str, mut response: Response) -> io::Result<Response> {
    // A `100 Continue`, or any other answer before the real one, is passed.
    loop {
        response.read_head().await?;
        if !(100..200).contains(&response.status) {
            break;
        }
    }
    let length = response.header("content-length").map(str::trim);
    let chunked = (response.header("transfer-encoding"))
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    response.framing =
        if method.eq_ignore_ascii_case("HEAD") || matches!(response.status, 204 | 304) {
            Framing::Length(0)
        } else if chunked {
            Framing::Chunked {
                left: 0,
                done: false,
            }
        } else if let Some(length) = length {
            Framing::Length(
                length
                    .parse()
                    .map_err(|_| invalid("a bad Content-Length"))?,
            )
        } else {
            Framing::Close
        };
    Ok(response)
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

impl Response {
    /// A header's value, by name in any case; the first when it came twice.
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        (self.headers.iter())
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Whether the body ends at a length given up front, rather than at a
    /// last chunk or when the connection closes.
    pub fn sized(&self) -> bool {
        matches!(self.framing, Framing::Length(_))
    }

    /// More bytes from the connection; false at its end.
    async fn fill(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; 16 * 1024];
        let n = self.conn.read(&mut chunk).await?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    }

    /// One line of the head or of chunked framing, without its CRLF.
    async fn raw_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(at) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line: Vec<u8> = self.buf.drain(..at + 2).take(at).collect();
                // A bare CR or LF, or a NUL, is refused, not passed on: a
                // peer that took it for a line break would read other
                // headers than were checked.
                if line.iter().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
                    return Err(invalid("a head with a bare line break or NUL in it"));
                }
                return String::from_utf8(line).map_err(|_| invalid("a head that is not text"));
            }
            if self.buf.len() > MAX_HEAD {
                return Err(invalid("a head too long"));
            }
            if !self.fill().await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the connection closed early",
                ));
            }
        }
    }

    async fn read_head(&mut self) -> io::Result<()> {
        let status = self.raw_line().await?;
        let mut parts = status.splitn(3, ' ');
        let version = parts.next().unwrap_or_default();
        if !version.starts_with("HTTP/1.") {
            return Err(invalid("not an HTTP/1.1 answer"));
        }
        self.status =
            (parts.next().unwrap_or_default().parse()).map_err(|_| invalid("a bad status line"))?;
        self.reason = parts.next().unwrap_or_default().to_string();
        if !field_value(&self.reason) {
            return Err(invalid("a status line with a control in it"));
        }
        self.headers.clear();
        let mut size = 0;
        loop {
            let line = self.raw_line().await?;
            if line.is_empty() {
                return Ok(());
            }
            size += line.len();
            if size > MAX_HEAD {
                return Err(invalid("a head too long"));
            }
            // A name, a colon, a value: anything else (a folded line, a name
            // with a space in it) is not an answer to read.
            let Some((name, value)) = line.split_once(':') else {
                return Err(invalid("a header line with no name"));
            };
            if !token(name) || !field_value(value) {
                return Err(invalid("a header with a bad name or value"));
            }
            self.headers
                .push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    /// The next part of the body as it comes, none at its end.
    pub async fn chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            match self.framing {
                Framing::Length(0) => return Ok(None),
                Framing::Length(left) => {
                    if self.buf.is_empty() && !self.fill().await? {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the body ended early",
                        ));
                    }
                    let n = (self.buf.len() as u64).min(left) as usize;
                    self.framing = Framing::Length(left - n as u64);
                    return Ok(Some(self.buf.drain(..n).collect()));
                }
                Framing::Close => {
                    if self.buf.is_empty() && !self.fill().await? {
                        return Ok(None);
                    }
                    return Ok(Some(std::mem::take(&mut self.buf)));
                }
                Framing::Chunked { done: true, .. } => return Ok(None),
                Framing::Chunked { left: 0, .. } => {
                    let line = self.raw_line().await?;
                    let size = line.split(';').next().unwrap_or_default().trim();
                    let size =
                        u64::from_str_radix(size, 16).map_err(|_| invalid("a bad chunk size"))?;
                    if size == 0 {
                        // Trailers, if any, up to the blank line.
                        while !self.raw_line().await?.is_empty() {}
                        self.framing = Framing::Chunked {
                            left: 0,
                            done: true,
                        };
                    } else {
                        self.framing = Framing::Chunked {
                            left: size,
                            done: false,
                        };
                    }
                }
                Framing::Chunked { left, .. } => {
                    if self.buf.is_empty() && !self.fill().await? {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the body ended early",
                        ));
                    }
                    let n = (self.buf.len() as u64).min(left) as usize;
                    let data: Vec<u8> = self.buf.drain(..n).collect();
                    let left = left - n as u64;
                    if left == 0 {
                        // Each chunk ends with a CRLF of its own.
                        let end = self.raw_line().await?;
                        if !end.is_empty() {
                            return Err(invalid("a chunk longer than it said"));
                        }
                    }
                    self.framing = Framing::Chunked { left, done: false };
                    return Ok(Some(data));
                }
            }
        }
    }

    /// The next line of the body, without its line break; the last may have
    /// none. None at the end. A line longer than `max` is an error.
    pub async fn line(&mut self, max: usize) -> io::Result<Option<Vec<u8>>> {
        loop {
            let found = self.pending[self.scanned..]
                .iter()
                .position(|b| *b == b'\n');
            if let Some(at) = found.map(|at| self.scanned + at) {
                let mut line: Vec<u8> = self.pending.drain(..=at).collect();
                self.scanned = 0;
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > max {
                    return Err(invalid("a line too long"));
                }
                return Ok(Some(line));
            }
            self.scanned = self.pending.len();
            if self.pending.len() > max {
                return Err(invalid("a line too long"));
            }
            match self.chunk().await? {
                Some(data) => self.pending.extend_from_slice(&data),
                None if self.pending.is_empty() => return Ok(None),
                None => {
                    self.scanned = 0;
                    return Ok(Some(std::mem::take(&mut self.pending)));
                }
            }
        }
    }

    /// The whole body, up to `max` bytes.
    pub async fn all(&mut self, max: usize) -> io::Result<Vec<u8>> {
        let mut body = std::mem::take(&mut self.pending);
        while let Some(data) = self.chunk().await? {
            body.extend_from_slice(&data);
            if body.len() > max {
                return Err(invalid("an answer too big"));
            }
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn addresses_parse_and_credentials_in_them_are_refused() {
        let url = Url::parse("http://127.0.0.1:8791/reef/").unwrap();
        assert_eq!(
            (url.tls, url.host.as_str(), url.port, url.path.as_str()),
            (false, "127.0.0.1", 8791, "/reef")
        );
        assert_eq!(url.target("/search"), "/reef/search");
        assert_eq!(url.authority(), "127.0.0.1:8791");
        let url = Url::parse("https://search.example").unwrap();
        assert_eq!((url.port, url.path.as_str()), (443, ""));
        assert_eq!(url.authority(), "search.example");
        assert_eq!(url.target("/ask"), "/ask");
        let pin = format!("sha256-{}", "ab".repeat(32));
        for slash in ["", "/"] {
            let url = Url::parse(&format!("https://box:6798{slash}?pin={pin}")).unwrap();
            assert_eq!((url.port, url.path.as_str()), (6798, ""));
            assert_eq!(url.pin.unwrap().to_string(), pin);
        }
        for wrong in [
            format!("http://box?pin={pin}"),
            format!("https://box?pin={pin}&a=b"),
            "https://box?pin=sha256-12".into(),
            "https://box?Pin=x".into(),
            "http://box:0".into(),
            "http://2001:db8::1".into(),
            "http://[box]:80".into(),
        ] {
            assert!(Url::parse(&wrong).is_err(), "{wrong}");
        }
        let url = Url::parse("http://[::1]:9000").unwrap();
        assert_eq!((url.host.as_str(), url.port), ("::1", 9000));
        assert_eq!(url.authority(), "[::1]:9000");
        for bad in [
            "ftp://x",
            "search.example",
            "http://user:pw@search.example",
            "http://search.example:port",
            "http://",
            "http://a b",
            "http://search.example/?q=1",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn header_values_are_never_printed() {
        let headers = Headers([("X-Key".to_string(), "s3cret".to_string())].into());
        let shown = format!("{headers:?}");
        assert!(
            shown.contains("X-Key") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    /// A server that answers the first request with `answer` as it is.
    async fn answering(answer: &'static [u8]) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            // Closing with the body unread resets the connection on Windows,
            // and the client can see the reset before the answer.
            let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let length = (head.lines())
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |n| n.trim().parse().unwrap());
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).await.unwrap();
            stream.write_all(answer).await.unwrap();
        });
        Url::parse(&format!("http://127.0.0.1:{port}")).unwrap()
    }

    #[tokio::test]
    async fn chunked_sized_and_closing_bodies_read_line_by_line() {
        let chunked = answering(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\
              Content-Type: application/x-ndjson\r\n\r\n\
              4\r\n{\"a\"\r\n6\r\n:1}\n{\"\r\n6\r\nb\":2}\n\r\n0\r\n\r\n",
        )
        .await;
        let mut response = request(&chunked, "POST", "/search", &[], b"{}")
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            response.header("Content-Type"),
            Some("application/x-ndjson")
        );
        assert_eq!(response.line(100).await.unwrap().unwrap(), br#"{"a":1}"#);
        assert_eq!(response.line(100).await.unwrap().unwrap(), br#"{"b":2}"#);
        assert_eq!(response.line(100).await.unwrap(), None);

        let sized =
            answering(b"HTTP/1.1 404 Not Found\r\nContent-Length: 5\r\n\r\nnope!extra").await;
        let mut response = request(&sized, "GET", "/", &[], b"").await.unwrap();
        assert_eq!(
            (response.status, response.reason.as_str()),
            (404, "Not Found")
        );
        assert_eq!(response.all(100).await.unwrap(), b"nope!");

        let closing = answering(b"HTTP/1.1 200 OK\r\n\r\none\ntwo").await;
        let mut response = request(&closing, "GET", "/", &[], b"").await.unwrap();
        assert!(!response.sized());
        assert_eq!(response.line(100).await.unwrap().unwrap(), b"one");
        assert_eq!(response.line(100).await.unwrap().unwrap(), b"two");
        assert_eq!(response.line(100).await.unwrap(), None);

        let long = answering(b"HTTP/1.1 200 OK\r\n\r\n0123456789").await;
        let mut response = request(&long, "GET", "/", &[], b"").await.unwrap();
        assert!(response.line(4).await.is_err());
    }

    #[test]
    fn an_address_is_logged_without_its_credentials() {
        assert_eq!(
            shown("https://user:pw@search.example:8443/reef?key=s3cret#x"),
            "https://…@search.example:8443/reef?…"
        );
        assert_eq!(shown("http://127.0.0.1:8791/a"), "http://127.0.0.1:8791/a");
        let refused = Url::parse("http://user:s3cret@search.example").unwrap_err();
        assert!(!refused.contains("s3cret"), "{refused}");
        let refused = Url::parse("http://search.example/?token=s3cret").unwrap_err();
        assert!(!refused.contains("s3cret"), "{refused}");
    }

    #[tokio::test]
    async fn nothing_that_could_split_a_line_goes_out_or_comes_in() {
        let url = Url::parse("http://127.0.0.1:9").unwrap();
        for (method, target, header) in [
            ("GET\r\nX: y", "/", ("A", "b")),
            ("GET", "/a\nHost:evil", ("A", "b")),
            ("GET", "/a b", ("A", "b")),
            ("GET", "/", ("A\r\nB", "b")),
            ("GET", "/", ("A", "b\nSet-Cookie: x")),
            ("GET", "/", ("A", "b\0")),
        ] {
            let header = (header.0.to_string(), header.1.to_string());
            let sent = request(&url, method, target, &[header], b"").await;
            let err = sent.err().expect("refused before connecting");
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "{method:?} {target:?}"
            );
        }
        for answer in [
            &b"HTTP/1.1 200 OK\r\nX-A: b\nSet-Cookie: sid=1\r\n\r\n"[..],
            b"HTTP/1.1 200 O\nK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-A: b\rc\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-A: b\0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\n folded\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nBad Name: x\r\n\r\n",
        ] {
            let url = answering(answer).await;
            let read = request(&url, "GET", "/", &[], b"").await;
            assert!(read.is_err(), "{:?}", String::from_utf8_lossy(answer));
        }
    }
}
