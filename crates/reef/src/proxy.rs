//! `/api/proxy/<name>/<path>`: services named in Reef's `proxy.json`,
//! reached through Reef, so a client needs only Reef's one address and its
//! device token rather than each service's address on each machine. A
//! roaming laptop that can reach Reef reaches them all.
//!
//! The client signs in to Reef with its `Authorization: Bearer` token, as
//! for `/api/*`; that token is Reef's and never goes on. A target may have a
//! credential of its own in the config (`headers`, or a token from
//! `token_env`), which Reef adds and never logs.
//!
//! It is meant for a client's API calls, not for pages to browse, and a
//! target is not trusted with Reef's site: only GET, HEAD, POST, PUT, PATCH
//! and DELETE go; the path is checked and sent in one spelling; only the
//! client's headers about what it asks go on, never ones that route it; and
//! of the answer's headers only those about its body come back, with Reef's
//! own: no caching but the client's, and a `sandbox` policy, so a page from
//! a target cannot run as Reef's own and read what Skiff keeps. A head with
//! a bare line break in it, either way, is refused.
//!
//! Like the daemon pass-through ([`crate::relay`]), nothing waits on a peer
//! for ever, and a client that hangs up drops the request to the target.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::search::http::{self, Headers, Url};

/// Where the proxy is, before the target's name.
pub const PREFIX: &str = "/api/proxy/";
pub const FILE: &str = "proxy.json";

/// The most a request's body may be.
const BODY_MAX: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub targets: BTreeMap<String, Target>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// The base address a request's path is joined on.
    pub url: String,
    /// Headers sent with each request, such as the service's key. Never
    /// logged.
    #[serde(default)]
    pub headers: Headers,
    /// The environment variable holding a token sent as `Authorization:
    /// Bearer`, in place of the client's own, which is Reef's.
    #[serde(default)]
    pub token_env: Option<String>,
    /// How long the target has to start its answer, and between the parts
    /// of one that streams.
    #[serde(default = "thirty_seconds")]
    pub timeout_ms: u64,
}

fn thirty_seconds() -> u64 {
    30_000
}

impl Config {
    /// The config at `path`; none when the file is missing.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let config: Self =
            serde_json::from_slice(json).map_err(|err| format!("{}: {err}", path.display()))?;
        config
            .check()
            .map_err(|err| format!("{}: {err}", path.display()))?;
        Ok(Some(config))
    }

    pub fn check(&self) -> Result<(), String> {
        for (name, target) in &self.targets {
            crate::search::config::check_name(name).map_err(|err| format!("target {err}"))?;
            Url::parse(&target.url).map_err(|err| format!("target {name:?}: url {err}"))?;
            if target.token_env.as_deref().is_some_and(str::is_empty) {
                return Err(format!("target {name:?}: an empty token_env"));
            }
        }
        Ok(())
    }
}

struct Ready {
    url: Url,
    headers: Vec<(String, String)>,
    wait: Duration,
}

/// The targets, ready to be passed to.
pub struct Proxy {
    targets: BTreeMap<String, Ready>,
}

impl Proxy {
    pub fn new(config: Option<Config>) -> Self {
        let targets = (config.unwrap_or_default().targets.into_iter())
            .filter_map(|(name, target)| {
                let url = Url::parse(&target.url).ok()?;
                let mut headers: Vec<(String, String)> = target.headers.0.into_iter().collect();
                if let Some(variable) = &target.token_env {
                    match std::env::var(variable) {
                        Ok(token) if !token.trim().is_empty() => headers
                            .push(("Authorization".into(), format!("Bearer {}", token.trim()))),
                        _ => eprintln!(
                            "reef: proxy target {name}: the environment variable {variable} \
                             is not set; passing to it without a token"
                        ),
                    }
                }
                let wait = Duration::from_millis(target.timeout_ms);
                Some((name, Ready { url, headers, wait }))
            })
            .collect();
        Self { targets }
    }

    /// The targets' names, for `/api/settings`.
    pub fn names(&self) -> Vec<&String> {
        self.targets.keys().collect()
    }
}

/// The target's name and the path to ask it for, from a request's path;
/// None when it names no target, or the path would leave the target's
/// base. The path is read once, decoded segment by segment, checked, and
/// written out again in one spelling: that is what is sent, never the
/// spelling that came, so a target that decodes differently cannot be led
/// out of its base. The query goes as it came, once checked to be visible
/// ASCII.
pub(crate) fn split(path: &str) -> Option<(String, String)> {
    if !path.bytes().all(|b| (0x21..=0x7e).contains(&b)) || path.contains('#') {
        return None;
    }
    let rest = path.strip_prefix(PREFIX)?;
    let (route, query) = match rest.split_once('?') {
        Some((route, query)) => (route, Some(query)),
        None => (rest, None),
    };
    let mut segments = route.split('/');
    let name = segments.next()?;
    crate::search::config::check_name(name).ok()?;
    let rest_segments: Vec<&str> = segments.collect();
    let mut target = String::new();
    for (idx, raw) in rest_segments.iter().enumerate() {
        if raw.is_empty() && idx + 1 < rest_segments.len() {
            return None;
        }
        let segment = crate::server::percent_decode(raw)?;
        let climbs = segment == "." || segment == "..";
        if climbs || segment.contains(['/', '\\']) || segment.chars().any(char::is_control) {
            return None;
        }
        target.push('/');
        target.push_str(&encode_segment(&segment));
    }
    if target.is_empty() {
        target.push('/');
    }
    if target.starts_with("//") {
        return None;
    }
    if let Some(query) = query {
        target.push('?');
        target.push_str(query);
    }
    Some((name.to_string(), target))
}

/// A path segment, percent-encoded but for what a segment may hold as it is.
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The methods passed on. Not TRACE, which would echo a target's own
/// credential back, nor CONNECT or OPTIONS.
const METHODS: &[&str] = &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];

/// The client's headers passed on: what a request is and wants, and an
/// application's own `X-` headers but for those proxies and gateways route
/// or trust by. Reef's token, cookies, and the hop's own headers stay here.
const PASSED: &[&str] = &[
    "accept",
    "accept-language",
    "content-type",
    "content-language",
    "range",
    "if-match",
    "if-none-match",
    "if-modified-since",
    "if-unmodified-since",
    "user-agent",
];

/// `X-` request headers that route or vouch for a request: never from a
/// client.
fn routes(lower: &str) -> bool {
    [
        "x-forwarded",
        "x-original",
        "x-rewrite",
        "x-real-ip",
        "x-host",
        "x-http-method",
        "x-client-ip",
        "x-cluster-client-ip",
        "x-true-client-ip",
        "x-proxyuser",
        "x-proxy-",
        "x-remote-",
        "x-auth-",
        "x-authenticated-",
        "x-webauth-",
        "x-envoy-",
        "x-user",
        "x-email",
        "x-groups",
        "x-roles",
        "x-ssl-",
        "x-client-cert",
        "x-amzn-",
        "x-cf-",
        "x-tailscale-",
        "x-scheme",
        "x-url",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn passed(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    PASSED.contains(&lower.as_str()) || (lower.starts_with("x-") && !routes(&lower))
}

/// The target's headers returned: what the body is, plus a fixed set of
/// safe API metadata headers. Nothing that acts on Reef's site in a browser
/// or instructs a frontend reverse proxy (`X-Accel-*`, `X-Sendfile`).
const RETURNED: &[&str] = &[
    "content-type",
    "content-encoding",
    "content-language",
    "content-disposition",
    "content-range",
    "accept-ranges",
    "retry-after",
    "x-total-count",
    "x-request-id",
    "x-correlation-id",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
];

fn returned(name: &str) -> bool {
    RETURNED.contains(&name)
}

/// Passes one request to its target and the answer back. `head` is the
/// request's head as it came, and `rest` what was read after it.
pub(crate) async fn pass(
    stream: &mut TcpStream,
    head: &[u8],
    rest: &[u8],
    proxy: &Proxy,
    read_wait: Duration,
    admission: &crate::server::Admission,
) -> std::io::Result<()> {
    let Some((method, path, headers)) = parse(head) else {
        return answer(stream, "400 Bad Request", "Bad request").await;
    };
    if !METHODS.contains(&method.as_str()) {
        return answer(stream, "405 Method Not Allowed", "Method not allowed").await;
    }
    let Some((name, target_path)) = split(&path) else {
        return answer(stream, "404 Not Found", "No such proxy target").await;
    };
    let Some(target) = proxy.targets.get(&name) else {
        return answer(stream, "404 Not Found", "No such proxy target").await;
    };
    let length = header(&headers, "content-length");
    let chunked = header(&headers, "transfer-encoding").is_some();
    if chunked {
        return answer(
            stream,
            "411 Length Required",
            "Send the body with a Content-Length",
        )
        .await;
    }
    let length = match length.map(|l| l.trim().parse::<usize>()) {
        None => 0,
        Some(Ok(length)) if length <= BODY_MAX => length,
        Some(Ok(_)) => return answer(stream, "413 Content Too Large", "The body is too big").await,
        Some(Err(_)) => return answer(stream, "400 Bad Request", "A bad Content-Length").await,
    };
    // Bodies held at once across every request are bounded too.
    let Some(held) = admission.hold(length) else {
        return answer(stream, "503 Service Unavailable", "Reef is busy; try again").await;
    };
    let mut body = rest.to_vec();
    let deadline = crate::server::body_deadline(read_wait, length);
    let mut chunk = vec![0u8; 16 * 1024];
    while body.len() < length {
        let step = (tokio::time::Instant::now() + read_wait).min(deadline);
        match tokio::time::timeout_at(step, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => body.extend_from_slice(&chunk[..n]),
            Ok(_) => return answer(stream, "400 Bad Request", "The body ended early").await,
            Err(_) => {
                let _ = tokio::time::timeout(
                    read_wait,
                    answer(stream, "408 Request Timeout", "The body timed out"),
                )
                .await;
                return Ok(());
            }
        }
    }
    body.truncate(length);

    let mut sent: Vec<(String, String)> = (headers.into_iter())
        .filter(|(name, _)| {
            passed(name) && !(target.headers.iter()).any(|(own, _)| own.eq_ignore_ascii_case(name))
        })
        .collect();
    sent.extend(target.headers.iter().cloned());

    let (mut client, out) = stream.split();
    let writer = tokio::sync::Mutex::new(ProxyWriter {
        out,
        prefix_sent: false,
        started: false,
    });
    let upstream = async {
        let path = target.url.target(&target_path);
        let response = {
            let request = http::request(&target.url, &method, &path, &sent, &body);
            let response = tokio::time::timeout(target.wait, request).await;
            drop(body);
            drop(held);
            response
        };
        let mut response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => {
                eprintln!("reef: proxy target {name}: {err}");
                return answer_writer(
                    &writer,
                    "502 Bad Gateway",
                    "The target could not be reached",
                )
                .await;
            }
            Err(_) => {
                return answer_writer(
                    &writer,
                    "504 Gateway Timeout",
                    "The target did not answer in time",
                )
                .await;
            }
        };
        let sized = response.sized();
        let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, response.reason);
        for (name, value) in &response.headers {
            if returned(name) || (name == "content-length" && sized) {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
        }
        // A body of no length given up front goes on chunked, so one cut
        // short is seen to be, not taken for a whole one.
        if !sized {
            head.push_str("Transfer-Encoding: chunked\r\n");
        }
        head.push_str(
            "Cache-Control: private, no-store\r\nVary: Authorization\r\n\
             Content-Security-Policy: sandbox\r\nX-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        );
        write_head_within(&writer, &head, target.wait).await?;
        loop {
            match tokio::time::timeout(target.wait, response.chunk()).await {
                Ok(Ok(Some(data))) if sized => {
                    write_body_within(&writer, &data, target.wait).await?
                }
                Ok(Ok(Some(data))) => {
                    let mut framed = format!("{:x}\r\n", data.len()).into_bytes();
                    framed.extend_from_slice(&data);
                    framed.extend_from_slice(b"\r\n");
                    write_body_within(&writer, &framed, target.wait).await?;
                }
                Ok(Ok(None)) => break,
                // Cut short: the connection closes with the body unfinished,
                // which the client sees as an error.
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(std::io::Error::other("the target stopped answering")),
            }
        }
        if !sized {
            write_body_within(&writer, b"0\r\n\r\n", target.wait).await?;
        }
        let mut writer = writer.lock().await;
        writer.out.shutdown().await
    };
    // A client whose connection fails is gone, and the target's request
    // goes with it. One that only closes its sending side may still read,
    // so Reef probes with the HTTP/1.1 prefix; a client that closed altogether
    // resets the socket on it.
    let hung_up = async {
        let mut buffer = [0u8; 512];
        loop {
            match client.read(&mut buffer).await {
                Err(_) => return,
                Ok(0) => break,
                Ok(_) => {}
            }
        }
        {
            let mut writer = writer.lock().await;
            if !writer.started && !writer.prefix_sent {
                let sent = tokio::time::timeout(target.wait, async {
                    writer.out.write_all(b"HTTP/1.1 ").await?;
                    writer.out.flush().await
                })
                .await;
                if !matches!(sent, Ok(Ok(()))) {
                    return;
                }
                writer.prefix_sent = true;
            }
        }
        let mut wait = Duration::from_millis(50);
        loop {
            tokio::time::sleep(wait).await;
            wait = Duration::from_millis(250);
            let stream: &TcpStream = client.as_ref();
            if !matches!(stream.take_error(), Ok(None)) {
                return;
            }
            match client.try_read(&mut buffer) {
                Err(err) if err.kind() != std::io::ErrorKind::WouldBlock => return,
                _ => {}
            }
        }
    };
    tokio::select! {
        done = upstream => done,
        () = hung_up => Ok(()),
    }
}

struct ProxyWriter<'a> {
    out: tokio::net::tcp::WriteHalf<'a>,
    prefix_sent: bool,
    started: bool,
}

async fn write_head_within(
    writer: &tokio::sync::Mutex<ProxyWriter<'_>>,
    head: &str,
    wait: Duration,
) -> std::io::Result<()> {
    let mut writer = writer.lock().await;
    writer.started = true;
    let head = if writer.prefix_sent {
        head.strip_prefix("HTTP/1.1 ").unwrap_or(head)
    } else {
        head
    };
    write_within(&mut writer.out, head.as_bytes(), wait).await
}

async fn write_body_within(
    writer: &tokio::sync::Mutex<ProxyWriter<'_>>,
    data: &[u8],
    wait: Duration,
) -> std::io::Result<()> {
    let mut writer = writer.lock().await;
    write_within(&mut writer.out, data, wait).await
}

async fn answer_writer(
    writer: &tokio::sync::Mutex<ProxyWriter<'_>>,
    status: &str,
    why: &str,
) -> std::io::Result<()> {
    let mut writer = writer.lock().await;
    writer.started = true;
    let prefix = if writer.prefix_sent { "" } else { "HTTP/1.1 " };
    let head = format!(
        "{prefix}{status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        why.len()
    );
    writer.out.write_all(head.as_bytes()).await?;
    writer.out.write_all(why.as_bytes()).await?;
    writer.out.shutdown().await
}

/// Writes all of `data`, or fails if the client takes none of it for `wait`.
async fn write_within<W>(out: &mut W, data: &[u8], wait: Duration) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    match tokio::time::timeout(wait, async {
        out.write_all(data).await?;
        out.flush().await
    })
    .await
    {
        Ok(done) => done,
        Err(_) => Err(std::io::Error::other("the client stopped reading")),
    }
}

/// Headers as they came: names as sent, values trimmed.
type Fields = Vec<(String, String)>;

/// The method, the path and every header of a request's head. None for a
/// head that is not one: a bare CR or LF, a NUL, a method that is not a
/// token, a header with no name or with a control in it.
fn parse(head: &[u8]) -> Option<(String, String, Fields)> {
    if head.contains(&0) {
        return None;
    }
    for (at, byte) in head.iter().enumerate() {
        let lone_lf = *byte == b'\n' && (at == 0 || head[at - 1] != b'\r');
        let lone_cr = *byte == b'\r' && head.get(at + 1) != Some(&b'\n');
        if lone_lf || lone_cr {
            return None;
        }
    }
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let method = request.next()?.to_string();
    let path = request.next()?.to_string();
    if !http::token(&method) {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':')?;
        if !http::token(name) || !http::field_value(value) {
            return None;
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    Some((method, path, headers))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    (headers.iter())
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

async fn answer<W>(out: &mut W, status: &str, why: &str) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        why.len()
    );
    out.write_all(head.as_bytes()).await?;
    out.write_all(why.as_bytes()).await?;
    out.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_and_its_path_are_read_and_climbing_out_is_refused() {
        let split = |path: &str| split(path).map(|(name, rest)| format!("{name} {rest}"));
        assert_eq!(
            split("/api/proxy/notes/subjects?x=1").as_deref(),
            Some("notes /subjects?x=1")
        );
        assert_eq!(split("/api/proxy/notes").as_deref(), Some("notes /"));
        assert_eq!(split("/api/proxy/down/").as_deref(), Some("down /"));
        assert_eq!(split("/api/proxy/notes/a/").as_deref(), Some("notes /a/"));
        assert_eq!(
            split("/api/proxy/notes?x=1").as_deref(),
            Some("notes /?x=1")
        );
        // A dot-dot in the query is only text.
        assert_eq!(
            split("/api/proxy/n/a?p=../b").as_deref(),
            Some("n /a?p=../b")
        );
        // What is sent is the path in one spelling, not the one that came.
        assert_eq!(split("/api/proxy/n/%61%20b").as_deref(), Some("n /a%20b"));
        assert_eq!(split("/api/proxy/n/a@b:c").as_deref(), Some("n /a@b:c"));
        for refused in [
            "/api/proxy/",
            "/api/proxy//x",
            "/api/proxy/notes//evil.com/foo",
            "/api/proxy/notes//",
            "/api/proxy/notes/a//b",
            "/api/proxy/my%20notes/a",
            "/api/proxy/n/../admin",
            "/api/proxy/n/%2e%2e/admin",
            "/api/proxy/n/a/..",
            "/api/proxy/n/.%2E/x",
            "/api/proxy/n/..%5Cx",
            "/api/proxy/n/a%2Fb",
            "/api/proxy/n/a%00",
            "/api/proxy/n/a\nb",
            "/api/proxy/n/a#frag",
            "/api/proxyn/x",
        ] {
            assert_eq!(split(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_head_with_a_bare_line_break_or_a_bad_header_is_refused() {
        let ok = parse(b"GET /api/proxy/n/a HTTP/1.1\r\nHost: x\r\nX-A: b\r\n\r\n").unwrap();
        assert_eq!(
            ok.2,
            [
                ("Host".to_string(), "x".to_string()),
                ("X-A".into(), "b".into())
            ]
        );
        for bad in [
            &b"GET /a HTTP/1.1\r\nX-A: b\nHost: evil\r\n\r\n"[..],
            b"GET /a HTTP/1.1\r\nX-A: b\rc\r\n\r\n",
            b"GET /a HTTP/1.1\r\nX-A: b\0\r\n\r\n",
            b"G\x01T /a HTTP/1.1\r\n\r\n",
            b"GET /a HTTP/1.1\r\nBad Name: x\r\n\r\n",
            b"GET /a HTTP/1.1\r\nnocolon\r\n\r\n",
        ] {
            assert!(parse(bad).is_none(), "{:?}", String::from_utf8_lossy(bad));
        }
        // Only what a request is and wants goes on, not what routes it.
        for (name, goes) in [
            ("Accept", true),
            ("X-Trace", true),
            ("X-Request-Id", true),
            ("X-Forwarded-Host", false),
            ("X-Forwarded-For", false),
            ("X-Real-IP", false),
            ("X-Remote-User", false),
            ("X-Auth-Request-User", false),
            ("X-Tailscale-User", false),
            ("X-Envoy-External-Address", false),
            ("X-Original-URL", false),
            ("Forwarded", false),
            ("Cookie", false),
            ("Authorization", false),
            ("Accept-Encoding", false),
        ] {
            assert_eq!(passed(name), goes, "{name}");
        }
        for (name, back) in [
            ("content-type", true),
            ("x-total-count", true),
            ("x-request-id", true),
            ("x-accel-redirect", false),
            ("x-accel-expires", false),
            ("x-sendfile", false),
            ("x-frame-options", false),
            ("x-powered-by", false),
            ("clear-site-data", false),
            ("set-cookie", false),
            ("strict-transport-security", false),
            ("link", false),
            ("refresh", false),
            ("cache-control", false),
            ("access-control-allow-origin", false),
        ] {
            assert_eq!(returned(name), back, "{name}");
        }
    }

    #[test]
    fn a_target_needs_a_name_and_an_address() {
        let config = |text: &str| -> Result<Config, String> {
            let config: Config = serde_json::from_str(text).map_err(|err| err.to_string())?;
            config.check().map(|()| config)
        };
        let ok = config(
            r#"{ "targets": { "notes": { "url": "http://127.0.0.1:8785/api",
                 "headers": { "X-Key": "k" } } } }"#,
        )
        .unwrap();
        assert_eq!(ok.targets["notes"].timeout_ms, 30_000);
        assert!(
            !format!("{ok:?}").contains("\"k\""),
            "the key is not printed"
        );
        assert!(config(r#"{ "targets": { "a/b": { "url": "http://a.test" } } }"#).is_err());
        assert!(config(r#"{ "targets": { "a": { "url": "a.test" } } }"#).is_err());
        assert!(config(r#"{ "targets": { "a": { "url": "http://a.test", "x": 1 } } }"#).is_err());
    }
}
