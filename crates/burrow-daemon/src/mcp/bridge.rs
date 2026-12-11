//! `burrow mcp-bridge`: the agent tools on stdio, for agents that take only
//! stdio MCP servers (every ACP agent must). Each JSON-RPC line read is
//! posted to Burrow's loopback server with the agent's token, and the
//! answer written back as a line. Requests run side by side, so a long
//! tool call holds up no other; a notification gets no answer.
//!
//! Without a server (no `BURROW_MCP_URL`) it is an MCP server with no
//! tools, so an agent that loads it from a config of its own, as
//! Antigravity does, runs as before outside Burrow. The server is never
//! looked for: a bridge started by hand is given its address.
//!
//! The token is the agent's (`BURROW_MCP_TOKEN`). A bridge given an address
//! and no token sends the one Burrow keeps in `<home>/mcp-token`
//! ([`super::TOKEN_FILE`]), that of a client that is not an agent, which
//! Burrow no longer serves without one.

use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// Large Find answers can reach 8 MiB and appear twice in an MCP tool result.
const RESPONSE_MAX: u64 = 32 * 1024 * 1024;

/// Burrow's server and the token to send it.
#[derive(Debug, Clone)]
pub struct Server {
    pub url: String,
    /// Empty: none to send, and Burrow says what it wants instead.
    pub token: String,
}

impl Server {
    /// The server the bridge is asked to forward to: `url`, with `token` if
    /// there is one, else the one in `home`'s [`super::TOKEN_FILE`], else
    /// none. `None` without a `url`: that is the server with no tools.
    pub fn resolve(
        url: Option<String>,
        token: Option<String>,
        home: Option<&Path>,
    ) -> Option<Self> {
        let url = url.filter(|url| !url.trim().is_empty())?;
        let token = (token.filter(|token| !token.trim().is_empty()))
            .or_else(|| read_token(home?))
            .unwrap_or_default();
        Some(Self { url, token })
    }
}

/// The token in `home`'s token file, if there is one.
fn read_token(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join(super::TOKEN_FILE)).ok()?;
    let token = text.trim();
    (!token.is_empty()).then(|| token.to_string())
}

#[derive(Debug, Clone, Copy)]
struct SseBackoff {
    reconnect: Duration,
    min: Duration,
    max: Duration,
}

impl Default for SseBackoff {
    fn default() -> Self {
        Self {
            reconnect: Duration::from_millis(250),
            min: Duration::from_secs(1),
            max: Duration::from_secs(60),
        }
    }
}

fn next_backoff(current: Option<Duration>, min: Duration, max: Duration) -> Duration {
    match current {
        None => min,
        Some(prev) => prev.saturating_mul(2).min(max),
    }
}

struct Stop {
    flag: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    fn new() -> Self {
        Self {
            flag: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        *self.flag.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn stop(&self) {
        let mut stopped = self.flag.lock().unwrap_or_else(|p| p.into_inner());
        *stopped = true;
        self.wake.notify_all();
    }

    fn sleep(&self, duration: Duration) {
        let stopped = self.flag.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self
            .wake
            .wait_timeout_while(stopped, duration, |stopped| !*stopped);
    }
}

fn is_initialize(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .is_some_and(|message| {
            message["method"] == "initialize" && message.get("id").is_some_and(|id| !id.is_null())
        })
}

fn init_succeeded(replies: &[String]) -> bool {
    replies.iter().any(|reply| {
        serde_json::from_str::<Value>(reply)
            .ok()
            .is_some_and(|message| {
                message.get("result").is_some() && message.get("error").is_none()
            })
    })
}

fn spawn_sse<W: Write + Send + 'static>(
    server: Server,
    out: Arc<Mutex<W>>,
    stop: Arc<Stop>,
    backoff: SseBackoff,
) {
    std::thread::spawn(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(None)
            .http_status_as_error(false)
            .build()
            .into();
        let mut delay: Option<Duration> = None;
        while !stop.is_stopped() {
            let mut request = agent.get(&server.url).header("Accept", "text/event-stream");
            if !server.token.is_empty() {
                request = request.header("Authorization", &format!("Bearer {}", server.token));
            }
            match request.call() {
                Ok(response) if response.status().as_u16() == 200 => {
                    delay = None;
                    let reader = std::io::BufReader::new(response.into_body().into_reader());
                    for line in reader.lines() {
                        if stop.is_stopped() {
                            return;
                        }
                        let Ok(line) = line else {
                            break;
                        };
                        if let Some(data) = line.strip_prefix("data:") {
                            let data = data.trim();
                            if !data.is_empty() {
                                let mut out = out.lock().unwrap_or_else(|p| p.into_inner());
                                let _ = writeln!(out, "{data}");
                                let _ = out.flush();
                            }
                        }
                    }
                    stop.sleep(backoff.reconnect);
                }
                Ok(response) if response.status().as_u16() == 405 => {
                    eprintln!(
                        "burrow mcp-bridge: {} returned 405; this daemon has no event stream, stopping SSE notifications",
                        server.url
                    );
                    return;
                }
                Ok(_) | Err(_) => {
                    let wait = next_backoff(delay, backoff.min, backoff.max);
                    delay = Some(wait);
                    stop.sleep(wait);
                }
            }
        }
    });
}

/// Forwards stdin to `server`, or answers it with no tools, until stdin
/// ends.
pub fn run(server: Option<Server>) -> std::io::Result<()> {
    run_io(
        server,
        std::io::stdin().lock(),
        std::io::stdout(),
        SseBackoff::default(),
    )
}

fn run_io<R: BufRead, W: Write + Send + 'static>(
    server: Option<Server>,
    input: R,
    output: W,
    backoff: SseBackoff,
) -> std::io::Result<()> {
    let out = Arc::new(Mutex::new(output));
    let stop = Arc::new(Stop::new());
    let sse_started = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let (server, out, stop, sse_started) = (
            server.clone(),
            out.clone(),
            stop.clone(),
            sse_started.clone(),
        );
        workers.push(std::thread::spawn(move || {
            let is_init = is_initialize(&line);
            let replies: Vec<String> = match &server {
                Some(server) => forward(&server.url, &server.token, &line),
                None => no_tools(&line).into_iter().collect(),
            };
            {
                let mut out = out.lock().unwrap_or_else(|p| p.into_inner());
                for reply in &replies {
                    let _ = writeln!(out, "{reply}");
                }
                let _ = out.flush();
            }
            if let Some(server) = server
                && is_init
                && init_succeeded(&replies)
                && !stop.is_stopped()
                && sse_started
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                spawn_sse(server, out, stop, backoff);
            }
        }));
    }
    stop.stop();
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

/// The lines to write back for one message.
pub fn forward(url: &str, token: &str, line: &str) -> Vec<String> {
    let id = serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|message| message.get("id").cloned());
    let mut request = ureq::post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if !token.is_empty() {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let sent = request.send(line.to_string());
    let body = sent.and_then(|mut response| {
        response
            .body_mut()
            .with_config()
            .limit(RESPONSE_MAX)
            .read_to_string()
    });
    match body {
        Ok(body) => replies(&body),
        // A request is told why it got no answer; a notification has
        // no one to tell.
        Err(error) => id
            .map(|id| {
                let message = format!("Burrow's agent tools are unreachable: {error}");
                json!({"jsonrpc": "2.0", "id": id,
                       "error": {"code": -32603, "message": message}})
                .to_string()
            })
            .into_iter()
            .collect(),
    }
}

/// The answer of a server with no tools, named as Burrow's is.
fn no_tools(line: &str) -> Option<String> {
    let message: Value = serde_json::from_str(line).ok()?;
    let id = message.get("id")?.clone();
    let mut reply = match message["method"].as_str().unwrap_or_default() {
        "initialize" => json!({"result": {
            "protocolVersion": message["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "agent-mcp", "version": "2.0.0"},
        }}),
        "tools/list" => json!({"result": {"tools": []}}),
        "ping" => json!({"result": {}}),
        method => json!({"error": {"code": -32601,
            "message": format!("{method} is not offered outside Burrow")}}),
    };
    reply["jsonrpc"] = "2.0".into();
    reply["id"] = id;
    Some(reply.to_string())
}

/// The messages in a body: JSON, or the `data:` lines of an event stream.
fn replies(body: &str) -> Vec<String> {
    let body = body.trim();
    if body.is_empty() {
        return Vec::new();
    }
    if body.starts_with('{') || body.starts_with('[') {
        return vec![body.to_string()];
    }
    (body.lines())
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_come_as_json_or_from_an_event_stream() {
        assert_eq!(replies("{\"id\":1}\n"), ["{\"id\":1}"]);
        assert_eq!(
            replies("event: message\ndata: {\"id\":2}\n\n"),
            ["{\"id\":2}"]
        );
        assert!(replies("").is_empty(), "a notification's empty answer");
    }

    #[test]
    fn without_a_server_it_has_no_tools() {
        let answer =
            |line: &str| -> Value { serde_json::from_str(&no_tools(line).unwrap()).unwrap() };
        let init = answer(
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["capabilities"], json!({"tools": {}}));
        let listed = answer(r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#);
        assert_eq!(
            (listed["id"].clone(), listed["result"].clone()),
            (json!("a"), json!({"tools": []}))
        );
        let call = answer(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_agents"}}"#,
        );
        assert_eq!(call["error"]["code"], -32601);
        assert_eq!(
            no_tools(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            None
        );
    }

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("burrow-bridge-{}", crate::ids::agent_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_server_is_the_address_it_is_given_with_the_agents_token_or_the_files() {
        let dir = scratch();
        std::fs::write(dir.join(super::super::TOKEN_FILE), "file-token\n").unwrap();
        let (home, nowhere) = (dir.as_path(), dir.join("nowhere"));
        let url = || Some("http://127.0.0.1:1/mcp".to_string());
        let token = |url: Option<String>, token: Option<&str>, home: Option<&Path>| {
            Server::resolve(url, token.map(str::to_string), home).map(|server| server.token)
        };
        // An address is what makes a server; without one, no tools.
        assert_eq!(token(None, Some("t"), Some(home)), None);
        assert_eq!(token(Some("  ".into()), None, Some(home)), None);
        // An agent's token is its own; a bridge with none sends the file's.
        assert_eq!(
            token(url(), Some("agent"), Some(home)).as_deref(),
            Some("agent")
        );
        assert_eq!(
            token(url(), None, Some(home)).as_deref(),
            Some("file-token")
        );
        assert_eq!(
            token(url(), Some(" "), Some(home)).as_deref(),
            Some("file-token")
        );
        // None to send: Burrow says what it wants.
        assert_eq!(token(url(), None, None).as_deref(), Some(""));
        assert_eq!(token(url(), None, Some(&nowhere)).as_deref(), Some(""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_token_goes_as_a_bearer_and_no_token_sends_no_authorization() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let kept = heads.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                // The whole request, so the answer is not met with a reset.
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                let head = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        let length = (head.lines())
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break head;
                        }
                    }
                    if n == 0 {
                        break String::new();
                    }
                };
                kept.lock().unwrap().push(head);
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        assert_eq!(
            forward(&url, "s3cret", line),
            [r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#]
        );
        assert_eq!(forward(&url, "", line).len(), 1);
        let heads = heads.lock().unwrap();
        assert!(
            heads[0].contains("authorization: bearer s3cret"),
            "{}",
            heads[0]
        );
        assert!(!heads[1].contains("authorization"), "{}", heads[1]);
    }

    #[test]
    fn an_unreachable_server_answers_a_request_and_not_a_notification() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let answer = forward(
            &url,
            "t",
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#,
        );
        let answer: Value = serde_json::from_str(&answer[0]).unwrap();
        assert_eq!(answer["id"], 7);
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unreachable")
        );
        assert!(
            forward(
                &url,
                "t",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
            )
            .is_empty()
        );
    }

    #[test]
    fn a_large_find_answer_over_ten_mib_is_forwarded() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let big_text = "x".repeat(12 * 1024 * 1024);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": { "content": [{ "type": "text", "text": big_text }] }
        })
        .to_string();
        let expected_len = payload.len();
        assert!(expected_len > 10 * 1024 * 1024);
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                request.extend_from_slice(&chunk[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length = (head.lines())
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(answer.as_bytes());
            let _ = stream.write_all(payload.as_bytes());
        });

        let replies = forward(
            &url,
            "t",
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call"}"#,
        );
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].len(), expected_len);
        let parsed: Value = serde_json::from_str(&replies[0]).unwrap();
        assert!(parsed.get("error").is_none(), "{:?}", parsed.get("error"));
        assert_eq!(
            parsed["result"]["content"][0]["text"]
                .as_str()
                .map(str::len),
            Some(12 * 1024 * 1024)
        );
    }

    struct ChannelReader {
        rx: std::sync::mpsc::Receiver<String>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl ChannelReader {
        fn new(rx: std::sync::mpsc::Receiver<String>) -> Self {
            Self {
                rx,
                buf: Vec::new(),
                pos: 0,
            }
        }
    }

    impl std::io::Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(line) => {
                        self.buf = line.into_bytes();
                        if !self.buf.ends_with(b"\n") {
                            self.buf.push(b'\n');
                        }
                        self.pos = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.buf.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct ChannelWriter {
        tx: std::sync::mpsc::Sender<String>,
        buf: Vec<u8>,
    }

    impl ChannelWriter {
        fn new(tx: std::sync::mpsc::Sender<String>) -> Self {
            Self {
                tx,
                buf: Vec::new(),
            }
        }
    }

    impl Write for ChannelWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&self.buf[..pos]).to_string();
                self.buf.drain(..=pos);
                let _ = self.tx.send(line);
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String) {
        use std::io::Read;
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                return (String::new(), String::new());
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&raw[..end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0);
        while raw.len() < end + length {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&raw[end..raw.len().min(end + length)]).to_string();
        (head, body)
    }

    #[test]
    fn sse_backoff_doubles_from_one_second_to_sixty() {
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(60);
        let mut delay = None;
        let mut steps = Vec::new();
        for _ in 0..8 {
            let next = next_backoff(delay, min, max);
            steps.push(next.as_secs());
            delay = Some(next);
        }
        assert_eq!(steps, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn bridge_starts_sse_after_initialize_and_forwards_list_changed() {
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let get_count = Arc::new(AtomicUsize::new(0));
        let init_done = Arc::new(AtomicBool::new(false));
        let (sse_go_tx, sse_go_rx) = std::sync::mpsc::channel::<()>();
        let sse_go_rx = Arc::new(Mutex::new(Some(sse_go_rx)));
        let (get_seen_tx, get_seen_rx) = std::sync::mpsc::channel::<()>();

        let server_thread = std::thread::spawn({
            let get_count = get_count.clone();
            let init_done = init_done.clone();
            move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let (head, body) = read_http_request(&mut stream);
                    if head.is_empty() {
                        continue;
                    }
                    if head.starts_with("POST ") {
                        let req: Value = serde_json::from_str(&body).unwrap();
                        let reply = if req["method"] == "initialize" {
                            init_done.store(true, Ordering::SeqCst);
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": {
                                    "protocolVersion": "2025-06-18",
                                    "capabilities": { "tools": { "listChanged": true } },
                                    "serverInfo": { "name": "agent-mcp", "version": "2.0.0" }
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": { "tools": [] }
                            })
                        }
                        .to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    } else if head.starts_with("GET ") {
                        assert!(
                            init_done.load(Ordering::SeqCst),
                            "SSE GET arrived before initialize completed"
                        );
                        get_count.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n: connected\n\n",
                        );
                        let _ = stream.flush();
                        let _ = get_seen_tx.send(());
                        if let Some(rx) = sse_go_rx.lock().unwrap().take() {
                            let _ = rx.recv();
                            let _ = stream.write_all(
                                b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
                            );
                            let _ = stream.flush();
                        }
                        break;
                    }
                }
            }
        });

        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();
        let server = Some(Server {
            url,
            token: "tok".into(),
        });
        let bridge = std::thread::spawn(move || {
            run_io(
                server,
                std::io::BufReader::new(ChannelReader::new(in_rx)),
                ChannelWriter::new(out_tx),
                SseBackoff::default(),
            )
        });

        // Before initialize, tools/list works and no SSE GET is started.
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.into())
            .unwrap();
        let list_reply: Value =
            serde_json::from_str(&out_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(list_reply["id"], 1);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(get_count.load(Ordering::SeqCst), 0);

        // Once initialize completes, the SSE stream starts and forwards notifications.
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":2,"method":"initialize"}"#.into())
            .unwrap();
        let init_reply: Value =
            serde_json::from_str(&out_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(init_reply["id"], 2);
        get_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(get_count.load(Ordering::SeqCst), 1);

        sse_go_tx.send(()).unwrap();
        let notif: Value =
            serde_json::from_str(&out_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(notif["method"], "notifications/tools/list_changed");

        drop(in_tx);
        bridge.join().unwrap().unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn bridge_stops_sse_after_405_and_backs_off_on_401() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        // 1. A 405 stops the SSE stream after the first attempt.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let get_count = Arc::new(AtomicUsize::new(0));
        let (first_get_tx, first_get_rx) = std::sync::mpsc::channel::<()>();
        let stop_server = Arc::new(AtomicBool::new(false));
        let server_thread = std::thread::spawn({
            let get_count = get_count.clone();
            let stop_server = stop_server.clone();
            move || {
                listener.set_nonblocking(true).unwrap();
                while !stop_server.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let (head, body) = read_http_request(&mut stream);
                    if head.starts_with("POST ") {
                        let req: Value = serde_json::from_str(&body).unwrap();
                        let reply =
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": {}}).to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    } else if head.starts_with("GET ") {
                        get_count.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(
                            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = first_get_tx.send(());
                    }
                }
            }
        });

        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();
        let server = Some(Server {
            url,
            token: "tok".into(),
        });
        let backoff = SseBackoff {
            reconnect: Duration::from_millis(10),
            min: Duration::from_millis(40),
            max: Duration::from_millis(160),
        };
        let bridge = std::thread::spawn(move || {
            run_io(
                server,
                std::io::BufReader::new(ChannelReader::new(in_rx)),
                ChannelWriter::new(out_tx),
                backoff,
            )
        });
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.into())
            .unwrap();
        let _ = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        first_get_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        drop(in_tx);
        bridge.join().unwrap().unwrap();
        stop_server.store(true, Ordering::SeqCst);
        server_thread.join().unwrap();

        // 2. Non-405 failures (401) back off exponentially before recovering on 200.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let get_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let server_thread = std::thread::spawn({
            let get_times = get_times.clone();
            move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let (head, body) = read_http_request(&mut stream);
                    if head.starts_with("POST ") {
                        let req: Value = serde_json::from_str(&body).unwrap();
                        let reply =
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": {}}).to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    } else if head.starts_with("GET ") {
                        let attempt = {
                            let mut times = get_times.lock().unwrap();
                            times.push(Instant::now());
                            times.len()
                        };
                        if attempt <= 2 {
                            let _ = stream.write_all(
                                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
                            );
                            break;
                        }
                    }
                }
            }
        });

        let (in_tx, in_rx) = std::sync::mpsc::channel::<String>();
        let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();
        let server = Some(Server {
            url,
            token: "tok".into(),
        });
        let bridge = std::thread::spawn(move || {
            run_io(
                server,
                std::io::BufReader::new(ChannelReader::new(in_rx)),
                ChannelWriter::new(out_tx),
                backoff,
            )
        });
        in_tx
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.into())
            .unwrap();
        let _ = out_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let notif: Value =
            serde_json::from_str(&out_rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(notif["method"], "notifications/tools/list_changed");
        drop(in_tx);
        bridge.join().unwrap().unwrap();
        server_thread.join().unwrap();

        let times = get_times.lock().unwrap();
        assert_eq!(times.len(), 3);
        let first_gap = times[1] - times[0];
        let second_gap = times[2] - times[1];
        assert!(
            first_gap >= Duration::from_millis(30) && second_gap >= Duration::from_millis(65),
            "expected doubling backoff, got {first_gap:?} then {second_gap:?}"
        );
    }
}
