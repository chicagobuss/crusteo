//! Find through Reef: `/api/search` and `/api/ask` against the built-in
//! index and a small search backend made here ([`Mock`]), the contract check
//! against both, the recorder feeding the index, and the proxy.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reef::fake::{self, FakeDaemon};
use reef::search::contract::{self, Target};
use reef::search::http::{self, Url};
use reef::search::{Gone, Index, IndexConfig, Mode, Request};
use reef::{Device, ReefConfig, ReefHandle};
use serde_json::{Value, json};
use support::{TOKEN, WAIT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};

/// A scratch data dir, removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("reef-search-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("search")).unwrap();
        Self(path)
    }

    fn index_path(&self) -> PathBuf {
        self.0.join("search").join("index.sqlite3")
    }

    /// The index Reef will open here, filled with the test fleet.
    fn filled(&self) -> Arc<Index> {
        let index = open(Some(self.index_path()));
        index.take(&fleet_records(), now()).unwrap();
        index
    }

    /// Agents Reef starts out knowing were deleted.
    fn forgotten(&self, agents: &[(&str, &str)]) {
        let path = self.0.join("search").join("forgotten.json");
        std::fs::write(path, serde_json::to_vec(&agents).unwrap()).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now() -> i64 {
    fleet::clock::now_millis()
}

fn open(path: Option<PathBuf>) -> Arc<Index> {
    Arc::new(
        Index::open(
            path.as_deref(),
            IndexConfig::default(),
            Arc::new(Gone::default()),
        )
        .unwrap(),
    )
}

/// A small fleet's records: two hosts, three agents, a few kinds, over a
/// few days, and one agent that will turn out deleted.
fn fleet_records() -> Vec<Value> {
    let day = 86_400_000;
    let at = |back: i64| fleet::clock::iso_from_millis(now() - back);
    let record = |host: &str, agent: &str, seq: u32, kind: &str, back: i64, body: &str| {
        json!({ "v": "fleet-event/1", "id": format!("{host}/{agent}/e1/{seq}"), "host": host,
            "agent": { "id": agent, "title": format!("Agent {agent}") },
            "workspace": { "id": "wks_shop", "title": "shop-checkout", "labels": ["billing"] },
            "turn": format!("t{}", seq / 3), "kind": kind, "partial": false,
            "time": at(back), "body": body })
    };
    let mut records = vec![
        record(
            "devbox",
            "agt_build",
            1,
            "prompt",
            3 * day,
            "Fix the failing release pipeline",
        ),
        record(
            "devbox",
            "agt_build",
            2,
            "tool_call",
            3 * day - 1000,
            "Bash\ncargo build --release",
        ),
        record(
            "devbox",
            "agt_build",
            3,
            "reply",
            3 * day - 2000,
            "The release pipeline failed: permission denied on the deploy key",
        ),
        record(
            "devbox",
            "agt_docs",
            1,
            "prompt",
            2 * day,
            "Draft the release checklist for the docs site",
        ),
        record(
            "devbox",
            "agt_docs",
            2,
            "reply",
            2 * day - 1000,
            "Drafted the release checklist with eleven steps",
        ),
        record(
            "buildhost",
            "agt_ci",
            1,
            "prompt",
            day,
            "Why does the integration suite hang on checkout",
        ),
        record(
            "buildhost",
            "agt_ci",
            2,
            "tool_call",
            day - 1000,
            "Bash\nrun_tests --suite integration",
        ),
        record(
            "buildhost",
            "agt_ci",
            3,
            "reply",
            day - 2000,
            "The integration suite hangs waiting for the database fixture",
        ),
        record(
            "buildhost",
            "agt_gone",
            1,
            "reply",
            1000,
            "Release pipeline notes from an agent since deleted",
        ),
    ];
    // Enough of one word to page through.
    for seq in 10..22 {
        records.push(record(
            "devbox",
            "agt_docs",
            seq,
            "reply",
            day / 2 + i64::from(seq),
            &format!("Checklist item {seq} for the release, reviewed"),
        ));
    }
    records
}

fn config(search: Value) -> reef::search::Config {
    let config: reef::search::Config = serde_json::from_value(search).unwrap();
    config.check().unwrap();
    config
}

async fn reef(dir: &Dir, search: reef::search::Config) -> ReefHandle {
    reef_with(dir, search, None, Vec::new()).await
}

async fn reef_with(
    dir: &Dir,
    search: reef::search::Config,
    proxy: Option<reef::proxy::Config>,
    hosts: Vec<fleet::HostConfig>,
) -> ReefHandle {
    let device = Device {
        name: "test desktop".into(),
        token: TOKEN.into(),
    };
    let mut config = ReefConfig::new(hosts, "cid_reef_search", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.data_dir = Some(dir.0.clone());
    config.limits.record = Duration::from_millis(30);
    config.search = Some(search);
    config.proxy = proxy;
    reef::start(config).await.unwrap()
}

fn base(handle: &ReefHandle) -> Url {
    Url::parse(&format!("http://{}", handle.addr)).unwrap()
}

async fn connected(handle: &ReefHandle, tls: bool) -> burrow_tls::Conn {
    let stream = TcpStream::connect(handle.addr).await.unwrap();
    match tls {
        true => burrow_tls::connect("127.0.0.1", Some(handle.pin), stream)
            .await
            .unwrap(),
        false => burrow_tls::Conn::Plain(stream),
    }
}

fn signed_in() -> Vec<(String, String)> {
    vec![
        ("Authorization".into(), format!("Bearer {TOKEN}")),
        ("Content-Type".into(), "application/json".into()),
    ]
}

/// One call to Reef: its status and its answers, one or a line each.
async fn call(handle: &ReefHandle, path: &str, body: Value) -> (u16, Vec<Value>) {
    let body = body.to_string();
    let mut response = http::request(&base(handle), "POST", path, &signed_in(), body.as_bytes())
        .await
        .unwrap();
    let streams = response
        .header("content-type")
        .unwrap_or_default()
        .contains("ndjson");
    let mut answers = Vec::new();
    if streams {
        while let Some(line) = response.line(1 << 20).await.unwrap() {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            answers.push(serde_json::from_slice(&line).unwrap());
        }
    } else if response.status == 200 {
        answers.push(serde_json::from_slice(&response.all(1 << 20).await.unwrap()).unwrap());
    }
    (response.status, answers)
}

async fn search(handle: &ReefHandle, body: Value) -> Value {
    let (status, mut answers) = call(handle, "/api/search", body).await;
    assert_eq!(status, 200);
    answers.pop().unwrap()
}

fn agents_of(answer: &Value) -> Vec<String> {
    let mut agents: Vec<String> = (answer["hits"].as_array().unwrap().iter())
        .map(|hit| hit["agent_id"].as_str().unwrap().to_string())
        .collect();
    agents.dedup();
    agents
}

async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(found) = check().await {
            return found;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

// ---- a search backend for the tests ------------------------------------

/// What the mock does with a call.
#[derive(Clone)]
enum Act {
    /// Answers from its index, as a backend should.
    Index,
    /// Answers from its index after this long.
    Slow(Duration),
    Status(u16),
    /// Something that is not an answer.
    Garbage,
    /// Holds the call until [`Mock::release`], or the caller hangs up.
    Hold,
    /// Streams these lines, waiting for a [`Mock::release`] between each.
    Lines(Vec<Value>),
    /// Answers this, whatever was asked.
    Json(Value),
    /// Works this long, one call at a time as a single model does, then
    /// answers from its index; stopping when its caller leaves, if `stops`.
    Work {
        took: Duration,
        stops: bool,
    },
}

#[derive(Default)]
struct Calls {
    /// Path and body of each call.
    seen: Mutex<Vec<(String, Value)>>,
    /// One [`Act::Work`] at a time.
    serial: Mutex<()>,
    holding: AtomicUsize,
    most_holding: AtomicUsize,
    hung_up: AtomicUsize,
}

/// A search backend at `/reef/search` and `/reef/ask`, answering from an
/// index of its own as told.
struct Mock {
    url: String,
    index: Arc<Index>,
    search: Arc<Mutex<Act>>,
    ask: Arc<Mutex<Act>>,
    calls: Arc<Calls>,
    releases: Arc<Semaphore>,
}

impl Mock {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/reef", listener.local_addr().unwrap());
        let index = open(None);
        index.take(&fleet_records(), now()).unwrap();
        let mock = Self {
            url,
            index,
            search: Arc::new(Mutex::new(Act::Index)),
            ask: Arc::new(Mutex::new(Act::Index)),
            calls: Arc::default(),
            releases: Arc::new(Semaphore::new(0)),
        };
        let (index, search, ask, calls, releases) = (
            mock.index.clone(),
            mock.search.clone(),
            mock.ask.clone(),
            mock.calls.clone(),
            mock.releases.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (index, search, ask, calls, releases) = (
                    index.clone(),
                    search.clone(),
                    ask.clone(),
                    calls.clone(),
                    releases.clone(),
                );
                tokio::spawn(async move {
                    serve_mock(stream, index, search, ask, calls, releases).await;
                });
            }
        });
        mock
    }

    async fn set(&self, search: Act, ask: Act) {
        *self.search.lock().await = search;
        *self.ask.lock().await = ask;
    }

    fn release(&self) {
        self.releases.add_permits(1);
    }

    async fn seen(&self) -> Vec<(String, Value)> {
        self.calls.seen.lock().await.clone()
    }
}

async fn serve_mock(
    mut stream: TcpStream,
    index: Arc<Index>,
    search: Arc<Mutex<Act>>,
    ask: Arc<Mutex<Act>>,
    calls: Arc<Calls>,
    releases: Arc<Semaphore>,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
    let length: usize = (head.lines())
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().to_string())
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[end..].to_vec();
    while body.len() < length {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad")
            .await;
        return;
    };
    calls.seen.lock().await.push((path.clone(), body.clone()));
    let asking = path.ends_with("/ask");
    let act = if asking {
        ask.lock().await.clone()
    } else {
        search.lock().await.clone()
    };
    let answer_from_index = || {
        let Ok(request) = Request::parse(&body) else {
            return None;
        };
        let mode = if asking { Mode::Question } else { Mode::Search };
        let mut answer = index.search(&request, mode).ok()?;
        if asking {
            answer["answer"] = json!("From the mock: it is all in the hits.");
            let agents: Vec<Value> = (answer["hits"].as_array().unwrap().iter())
                .map(|hit| json!({ "host": hit["host"], "agent_id": hit["agent_id"], "reason": "said so" }))
                .collect();
            answer["agents"] = json!(agents);
        }
        Some(answer)
    };
    let json_answer = |answer: Value| {
        let body = answer.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    let reply = match act {
        Act::Index => match answer_from_index() {
            Some(answer) => json_answer(answer),
            None => "HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad".into(),
        },
        Act::Slow(wait) => {
            tokio::time::sleep(wait).await;
            json_answer(answer_from_index().unwrap())
        }
        Act::Status(status) => format!("HTTP/1.1 {status} Oops\r\nContent-Length: 4\r\n\r\noops"),
        Act::Json(answer) => json_answer(answer),
        Act::Work { took, stops } => {
            let _one = calls.serial.lock().await;
            let (mut read, _write) = stream.split();
            let mut rest = [0u8; 64];
            let left = async {
                while read.read(&mut rest).await.is_ok_and(|n| n > 0) {}
                if !stops {
                    std::future::pending::<()>().await;
                }
            };
            let finished = tokio::select! {
                () = tokio::time::sleep(took) => true,
                () = left => false,
            };
            if !finished {
                calls.hung_up.fetch_add(1, Ordering::SeqCst);
                return;
            }
            match answer_from_index() {
                Some(answer) => json_answer(answer),
                None => "HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad".into(),
            }
        }
        Act::Garbage => {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5\r\n\r\nhello"
                .into()
        }
        Act::Hold => {
            let holding = calls.holding.fetch_add(1, Ordering::SeqCst) + 1;
            calls.most_holding.fetch_max(holding, Ordering::SeqCst);
            let (mut read, _write) = stream.split();
            let mut byte = [0u8; 1];
            let released = tokio::select! {
                permit = releases.acquire() => { permit.unwrap().forget(); true }
                _ = read.read(&mut byte) => false,
            };
            calls.holding.fetch_sub(1, Ordering::SeqCst);
            if !released {
                calls.hung_up.fetch_add(1, Ordering::SeqCst);
                return;
            }
            json_answer(answer_from_index().unwrap())
        }
        Act::Lines(lines) => {
            // Chunked, a line a chunk, each after a release but the first.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n";
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            for (n, line) in lines.iter().enumerate() {
                if n > 0 {
                    releases.acquire().await.unwrap().forget();
                }
                if line.is_null() {
                    continue;
                }
                let line = format!("{line}\n");
                let chunk = format!("{:x}\r\n{line}\r\n", line.len());
                if stream.write_all(chunk.as_bytes()).await.is_err() {
                    return;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
            return;
        }
    };
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn with_mock(mock: &Mock, extra: Value) -> reef::search::Config {
    let mut backend =
        json!({ "url": mock.url, "ask": true, "timeout_ms": 400, "ask_timeout_ms": 10_000 });
    if let Some(fields) = extra.as_object() {
        for (key, value) in fields {
            backend[key] = value.clone();
        }
    }
    config(json!({ "default": "mock", "backends": { "mock": backend } }))
}

// ---- the contract ---------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_holds_for_the_built_in_index_through_reef() {
    let dir = Dir::new("contract-builtin");
    let oracle = dir.filled();
    let handle = reef(&dir, reef::search::Config::default()).await;
    for url in [format!("http://{}", handle.addr), handle.tls_url()] {
        let target = Target::reef(&url, TOKEN).unwrap();
        let report = contract::check(&target, oracle.as_ref()).await;
        report.assert_ok();
        assert!(report.passed.len() >= 10, "{url}: {:?}", report.passed);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_holds_for_a_backend_and_through_reef_to_it() {
    let mock = Mock::start().await;
    let direct = Target::backend(&mock.url, true).unwrap();
    contract::check(&direct, mock.index.as_ref())
        .await
        .assert_ok();

    let dir = Dir::new("contract-mock");
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;
    let target = Target::reef(&format!("http://{}", handle.addr), TOKEN).unwrap();
    contract::check(&target, mock.index.as_ref())
        .await
        .assert_ok();
    // It went to the backend, not to Reef's own index, which is empty here.
    assert!(
        mock.seen()
            .await
            .iter()
            .any(|(path, _)| path == "/reef/search")
    );
    assert!(
        mock.seen()
            .await
            .iter()
            .any(|(path, _)| path == "/reef/ask")
    );
}

/// The contract check against a search backend of your own. Set
/// `REEF_CONTRACT_URL` to its base address, `REEF_CONTRACT_INDEX` to a copy
/// of a Reef's `search/index.sqlite3` that saw the same records (the
/// oracle), and `REEF_CONTRACT_ASK=1` if it answers questions; or
/// `REEF_CONTRACT_TOKEN` to a device token to check a Reef's own
/// `/api/search` and `/api/ask`. Then:
/// `cargo test -p reef --test search -- --ignored a_backend_of_your_own`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a backend: see REEF_CONTRACT_URL"]
async fn a_backend_of_your_own_keeps_the_contract() {
    let url = std::env::var("REEF_CONTRACT_URL").expect("REEF_CONTRACT_URL");
    let index = std::env::var("REEF_CONTRACT_INDEX").expect("REEF_CONTRACT_INDEX");
    let oracle = open(Some(PathBuf::from(index)));
    let target = match std::env::var("REEF_CONTRACT_TOKEN") {
        Ok(token) => Target::reef(&url, &token),
        Err(_) => Target::backend(
            &url,
            std::env::var("REEF_CONTRACT_ASK").is_ok_and(|v| v == "1"),
        ),
    };
    let report = contract::check(&target.unwrap(), oracle.as_ref()).await;
    for name in &report.passed {
        println!("ok   {name}");
    }
    report.assert_ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_check_catches_a_backend_that_breaks_it() {
    let mock = Mock::start().await;
    mock.set(Act::Status(500), Act::Index).await;
    let report = contract::check(
        &Target::backend(&mock.url, false).unwrap(),
        mock.index.as_ref(),
    )
    .await;
    assert!(!report.ok());
    assert!(
        report
            .failed
            .iter()
            .any(|(name, why)| name.contains("matches nothing") && why.contains("500"))
    );
    // Hits that are not records Reef has.
    let other = open(None);
    let renamed: Vec<Value> = (fleet_records().into_iter())
        .map(|mut record| {
            record["id"] = json!(format!("{}-other", record["id"].as_str().unwrap()));
            record
        })
        .collect();
    other.take(&renamed, now()).unwrap();
    mock.set(Act::Index, Act::Index).await;
    let report = contract::check(&Target::backend(&mock.url, false).unwrap(), other.as_ref()).await;
    assert!(
        report
            .failed
            .iter()
            .any(|(_, why)| why.contains("is not a record Reef has")),
        "{:?}",
        report.failed
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_check_tells_an_ask_that_goes_on_after_its_client_left() {
    for (stops, held) in [(true, true), (false, false)] {
        let mock = Mock::start().await;
        let took = Duration::from_millis(600);
        mock.set(Act::Index, Act::Work { took, stops }).await;
        let target = Target::backend(&mock.url, true).unwrap();
        let report = contract::check(&target, mock.index.as_ref()).await;
        let name = "an ask abandoned stops the backend's work";
        assert_eq!(
            report.passed.iter().any(|passed| passed == name),
            held,
            "stops: {stops}: {:?}",
            report.failed
        );
        assert_eq!(
            report.failed.iter().any(|(failed, _)| failed == name),
            !held
        );
    }
    // Too quick to tell by: said so, not passed.
    let mock = Mock::start().await;
    let report = contract::check(
        &Target::backend(&mock.url, true).unwrap(),
        mock.index.as_ref(),
    )
    .await;
    assert!(
        report
            .untold
            .iter()
            .any(|(name, _)| name.contains("abandoned"))
    );
}

// ---- what Reef adds -----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn pages_stay_with_whoever_gave_them() {
    let mock = Mock::start().await;
    let dir = Dir::new("pages");
    let _ = dir.filled();
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;
    let first = search(&handle, json!({ "q": "checklist", "limit": 2 })).await;
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    assert!(cursor.starts_with("mock:"), "{cursor}");
    // The backend gets its own cursor back, and limits within bounds.
    let second = search(
        &handle,
        json!({ "q": "checklist", "limit": 5000, "cursor": cursor }),
    )
    .await;
    let (_, sent) = mock.seen().await.pop().unwrap();
    assert_eq!(sent["cursor"], cursor.strip_prefix("mock:").unwrap());
    assert_eq!(sent["limit"], 200);
    assert!(!second["hits"].as_array().unwrap().is_empty());
    // Down for the second page: no first page again from the index.
    mock.set(Act::Status(500), Act::Index).await;
    let stalled = search(
        &handle,
        json!({ "q": "checklist", "limit": 2, "cursor": cursor }),
    )
    .await;
    assert_eq!(stalled["hits"], json!([]));
    assert!(stalled["next_cursor"].is_null());
    assert!(
        stalled["note"]
            .as_str()
            .unwrap()
            .contains("no more of its results")
    );
    // A cursor Reef never gave.
    let foreign = search(&handle, json!({ "q": "checklist", "cursor": "page-two" })).await;
    assert_eq!(foreign["hits"], json!([]));
    assert!(
        foreign["note"]
            .as_str()
            .unwrap()
            .contains("not one this Reef gave")
    );
    // The index's own pages, its cursors marked as its own.
    let mut seen = Vec::new();
    let mut cursor = Value::Null;
    for _ in 0..20 {
        let page = search(
            &handle,
            json!({ "q": "checklist", "backend": "builtin", "limit": 3, "cursor": cursor }),
        )
        .await;
        seen.extend(
            page["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["record_id"].clone()),
        );
        cursor = page["next_cursor"].clone();
        match cursor.as_str() {
            Some(next) => assert!(next.starts_with("builtin:"), "{next}"),
            None => break,
        }
    }
    let count = seen.len();
    seen.sort_by_key(|id| id.to_string());
    seen.dedup();
    assert_eq!(seen.len(), count, "no repeats");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_answer_out_of_shape_is_answered_for_and_one_in_shape_is_trimmed() {
    let mock = Mock::start().await;
    let dir = Dir::new("shape");
    let _ = dir.filled();
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;
    mock.set(
        Act::Json(json!({ "hits": "error: the store is down" })),
        Act::Index,
    )
    .await;
    let answer = search(&handle, json!({ "q": "checklist" })).await;
    assert_eq!(
        answer["note"],
        "mock sent an answer Reef could not read; showing Reef's built-in index"
    );
    let hit = |n: usize| {
        json!({ "host": "devbox", "agent_id": "agt_docs", "snippet": "x",
        "record_id": format!("devbox/agt_docs/e1/{n}"), "debug": "internal" })
    };
    let many: Vec<Value> = (0..300).map(hit).collect();
    mock.set(
        Act::Json(json!({ "hits": many, "trace": "a stack trace", "note": null })),
        Act::Index,
    )
    .await;
    let answer = search(&handle, json!({ "q": "checklist", "limit": 3 })).await;
    assert_eq!(answer["hits"].as_array().unwrap().len(), 3);
    assert!(answer.get("trace").is_none());
    assert!(answer["hits"][0].get("debug").is_none());

    for bad in [
        json!({ "error": { "message": "db down" } }),
        json!({ "error": "boom", "hits": [] }),
        json!({}),
        json!({ "status": "ok" }),
        json!({ "hits": [{ "host": "devbox", "agent_id": "agt_docs", "title": 123 }] }),
        json!({ "hits": [{ "host": "devbox", "agent_id": "agt_docs", "workspace": {} }] }),
    ] {
        mock.set(Act::Json(bad.clone()), Act::Index).await;
        let answer = search(&handle, json!({ "q": "checklist" })).await;
        assert_eq!(
            answer["note"],
            "mock sent an answer Reef could not read; showing Reef's built-in index",
            "{bad}"
        );
        assert!(
            !answer["hits"].as_array().unwrap().is_empty(),
            "fell back to built-in index for {bad}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_closes_its_sending_side_still_gets_its_answer() {
    let mock = Mock::start().await;
    mock.set(Act::Slow(Duration::from_millis(300)), Act::Index)
        .await;
    let dir = Dir::new("half-close");
    let handle = reef(&dir, with_mock(&mock, json!({ "timeout_ms": 5000 }))).await;
    for tls in [false, true] {
        let mut stream = connected(&handle, tls).await;
        let body = r#"{"q":"checklist"}"#;
        let request = format!(
            "POST /api/search HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {}\r\n\r\n{body}",
            handle.addr,
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut answer)).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert_eq!(answer.matches("HTTP/1.1").count(), 1, "{answer}");
        assert!(answer.contains("agt_docs"), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_that_cannot_open_says_so() {
    let dir = Dir::new("no-index");
    // Where the index would be, a folder.
    std::fs::create_dir_all(dir.index_path()).unwrap();
    let handle = reef(&dir, reef::search::Config::default()).await;
    let answer = search(&handle, json!({ "q": "checklist" })).await;
    assert!(
        answer["note"].as_str().unwrap().contains("unavailable"),
        "{answer}"
    );
    let mut response = http::request(&base(&handle), "GET", "/api/settings", &signed_in(), b"")
        .await
        .unwrap();
    let settings: Value = serde_json::from_slice(&response.all(1 << 20).await.unwrap()).unwrap();
    assert_eq!(settings["search"]["index"], "unavailable");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_body_goes_to_the_backend_without_backend_and_settings_offer_ask() {
    let mock = Mock::start().await;
    let dir = Dir::new("forward");
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;
    let body = json!({ "q": "checklist", "backend": "mock", "limit": 3,
        "filters": { "host": "devbox", "kind": "reply" }, "cursor": null, "extra": { "a": 1 } });
    let answer = search(&handle, body.clone()).await;
    assert!(!answer["hits"].as_array().unwrap().is_empty());
    let seen = mock.seen().await;
    let (path, sent) = seen.last().unwrap();
    assert_eq!(path, "/reef/search");
    let mut expected = body;
    expected.as_object_mut().unwrap().remove("backend");
    assert_eq!(sent, &expected, "the same body, less `backend`");

    // Picking the built-in index by name skips the backend.
    let before = mock.seen().await.len();
    search(&handle, json!({ "q": "checklist", "backend": "builtin" })).await;
    assert_eq!(mock.seen().await.len(), before);

    let mut response = http::request(&base(&handle), "GET", "/api/settings", &signed_in(), b"")
        .await
        .unwrap();
    let settings: Value = serde_json::from_slice(&response.all(1 << 20).await.unwrap()).unwrap();
    assert_eq!(settings["search"]["ask"], true);
    assert_eq!(settings["search"]["backends"], json!(["builtin", "mock"]));
    assert_eq!(settings["search"]["default"], "mock");
    assert_eq!(settings["search"]["ask_default"], "mock");
    assert!(
        settings["notify_default"].is_boolean(),
        "Reef's own settings are still there"
    );
    // A phone is told in its welcome.
    {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let mut ws = support::connect_ws(handle.addr).await;
        let hello = json!({ "type": "hello", "v": 0, "token": TOKEN }).to_string();
        ws.send(Message::text(hello)).await.unwrap();
        let Some(Ok(Message::Text(welcome))) = ws.next().await else {
            panic!("no welcome");
        };
        let welcome: Value = serde_json::from_str(welcome.as_str()).unwrap();
        assert_eq!(welcome["search"]["ask"], true, "{welcome}");
    }

    // A Reef with no backend that answers questions offers no Ask, and an
    // ask there is answered from the built-in index, saying so.
    let plain = Dir::new("no-ask");
    let _ = plain.filled();
    let handle = reef(&plain, reef::search::Config::default()).await;
    let mut response = http::request(&base(&handle), "GET", "/api/settings", &signed_in(), b"")
        .await
        .unwrap();
    let settings: Value = serde_json::from_slice(&response.all(1 << 20).await.unwrap()).unwrap();
    assert_eq!(settings["search"]["ask"], false);
    let (status, answers) = call(
        &handle,
        "/api/ask",
        json!({ "q": "Where is the release checklist?" }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        answers[0]["note"]
            .as_str()
            .unwrap()
            .contains("Ask is not set up")
    );
    assert!(agents_of(&answers[0]).contains(&"agt_docs".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_without_a_token_or_from_another_site_are_refused() {
    let dir = Dir::new("gate");
    let handle = reef(&dir, reef::search::Config::default()).await;
    let body = br#"{"q":"x"}"#;
    let json = ("Content-Type".to_string(), "application/json".to_string());
    let response = http::request(&base(&handle), "POST", "/api/search", &[json], body)
        .await
        .unwrap();
    assert_eq!(response.status, 401);
    let mut foreign = signed_in();
    foreign.push(("Origin".into(), "https://evil.example".into()));
    let response = http::request(&base(&handle), "POST", "/api/ask", &foreign, body)
        .await
        .unwrap();
    assert_eq!(response.status, 403);
    let response = http::request(&base(&handle), "GET", "/api/search", &signed_in(), b"")
        .await
        .unwrap();
    assert_eq!(response.status, 404, "search is a POST");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_answer_comes_line_by_line_without_deleted_agents() {
    let mock = Mock::start().await;
    let hit = |agent: &str| json!({ "host": "buildhost", "agent_id": agent, "snippet": "x" });
    mock.set(
        Act::Index,
        Act::Lines(vec![
            json!({ "hits": [hit("agt_gone"), hit("agt_ci")] }),
            json!({ "answer": "The suite hangs on the fixture.",
                    "agents": [ { "host": "buildhost", "agent_id": "agt_gone", "reason": "x" },
                                { "host": "buildhost", "agent_id": "agt_ci", "reason": "ran it" } ],
                    "hits": [hit("agt_gone"), hit("agt_ci")] }),
        ]),
    )
    .await;
    let dir = Dir::new("stream");
    dir.forgotten(&[("buildhost", "agt_gone")]);
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;

    let body = json!({ "q": "why does the suite hang?" }).to_string();
    let mut response = http::request(
        &base(&handle),
        "POST",
        "/api/ask",
        &signed_in(),
        body.as_bytes(),
    )
    .await
    .unwrap();
    assert_eq!(
        response.header("content-type"),
        Some("application/x-ndjson")
    );
    // The first line arrives while the backend still holds the second.
    let first: Value =
        serde_json::from_slice(&response.line(1 << 20).await.unwrap().unwrap()).unwrap();
    assert_eq!(first, json!({ "hits": [hit("agt_ci")] }));
    mock.release();
    let second: Value =
        serde_json::from_slice(&response.line(1 << 20).await.unwrap().unwrap()).unwrap();
    assert!(second["answer"].is_null(), "{second}");
    assert!(
        second["note"]
            .as_str()
            .is_some_and(|n| n.contains("withheld")),
        "{second}"
    );
    assert_eq!(
        second["agents"],
        json!([{ "host": "buildhost", "agent_id": "agt_ci", "reason": "ran it" }])
    );
    assert_eq!(second["hits"], json!([hit("agt_ci")]));
    assert_eq!(response.line(1 << 20).await.unwrap(), None);

    // An Ask citing no deleted agents keeps its prose answer.
    mock.set(
        Act::Index,
        Act::Json(json!({
            "answer": "Only live agents were used.",
            "agents": [{ "host": "buildhost", "agent_id": "agt_ci", "reason": "ran it" }],
            "hits": [hit("agt_ci")],
        })),
    )
    .await;
    let (status, mut clean) = call(&handle, "/api/ask", json!({ "q": "why?" })).await;
    assert_eq!(status, 200);
    let clean = clean.pop().unwrap();
    assert_eq!(clean["answer"], "Only live agents were used.");

    // A search's hits for the deleted agent go too, though the backend has them.
    let direct = mock
        .index
        .search(
            &Request::parse(&json!({ "q": "pipeline" })).unwrap(),
            Mode::Search,
        )
        .unwrap();
    assert!(agents_of(&direct).contains(&"agt_gone".to_string()));
    let through = search(&handle, json!({ "q": "pipeline" })).await;
    assert!(!agents_of(&through).is_empty());
    assert!(!agents_of(&through).contains(&"agt_gone".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_that_fails_is_answered_for_by_the_built_in_index_with_a_note() {
    let mock = Mock::start().await;
    let dir = Dir::new("fallback");
    let _ = dir.filled();
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;
    for (act, note) in [
        (
            Act::Slow(Duration::from_secs(3)),
            "mock did not answer in time; showing Reef's built-in index",
        ),
        (
            Act::Status(500),
            "mock answered 500; showing Reef's built-in index",
        ),
        (
            Act::Garbage,
            "mock sent an answer Reef could not read; showing Reef's built-in index",
        ),
    ] {
        mock.set(act, Act::Status(502)).await;
        let started = std::time::Instant::now();
        let answer = search(&handle, json!({ "q": "checklist" })).await;
        assert_eq!(answer["note"], note);
        assert!(
            !answer["hits"].as_array().unwrap().is_empty(),
            "{note}: the built-in index's hits"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{note}: not waiting out a slow backend"
        );
    }
    // An ask whose backend fails: matching conversations, by question.
    let (_, answers) = call(
        &handle,
        "/api/ask",
        json!({ "q": "What about the release checklist?" }),
    )
    .await;
    assert_eq!(
        answers[0]["note"],
        "ask backend answered 502; showing matching conversations"
    );
    assert!(agents_of(&answers[0]).contains(&"agt_docs".to_string()));

    // Nothing listening at all.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let down = Dir::new("fallback-down");
    let _ = down.filled();
    // Long enough that a refused connection, which Windows takes a couple of
    // seconds to call refused, is not taken for a slow one.
    let search_config = config(json!({ "default": "down", "backends": {
        "down": { "url": format!("http://{closed}"), "ask": true, "timeout_ms": 10_000 } } }));
    let handle = reef(&down, search_config).await;
    let answer = search(&handle, json!({ "q": "checklist" })).await;
    assert_eq!(
        answer["note"],
        "down is unreachable; showing Reef's built-in index"
    );
    let (_, answers) = call(&handle, "/api/ask", json!({ "q": "release checklist?" })).await;
    assert_eq!(
        answers[0]["note"],
        "ask backend unreachable; showing matching conversations"
    );
    // A backend no one configured.
    let answer = search(&handle, json!({ "q": "checklist", "backend": "nope" })).await;
    assert_eq!(
        answer["note"],
        "No search backend called nope; showing Reef's built-in index"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_hanging_up_drops_the_backends_request() {
    let mock = Mock::start().await;
    mock.set(Act::Hold, Act::Hold).await;
    let dir = Dir::new("abort");
    let handle = reef(&dir, with_mock(&mock, json!({ "timeout_ms": 10_000 }))).await;
    for (path, tls) in [
        ("/api/ask", false),
        ("/api/search", false),
        ("/api/ask", true),
        ("/api/search", true),
    ] {
        let hung_up = mock.calls.hung_up.load(Ordering::SeqCst);
        let mut stream = connected(&handle, tls).await;
        let body = r#"{"q":"release"}"#;
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            handle.addr,
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        eventually("the backend to have the request", async || {
            (mock.calls.holding.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        drop(stream);
        eventually("the backend to see Reef hang up", async || {
            (mock.calls.hung_up.load(Ordering::SeqCst) == hung_up + 1).then_some(())
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_wait_their_turn_in_reef_and_one_that_leaves_never_reaches_the_backend() {
    let mock = Mock::start().await;
    mock.set(Act::Index, Act::Hold).await;
    let dir = Dir::new("turns");
    let handle = Arc::new(reef(&dir, with_mock(&mock, json!({ "ask_concurrency": 1 }))).await);
    let asks = || mock.seen();
    let ask = |q: &'static str| {
        let handle = handle.clone();
        tokio::spawn(async move { call(&handle, "/api/ask", json!({ "q": q })).await })
    };
    let first = ask("release checklist first");
    eventually("the first ask at the backend", async || {
        (mock.calls.holding.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    let second = ask("release checklist second");
    // A third waits too, and leaves before its turn.
    let mut third = TcpStream::connect(handle.addr).await.unwrap();
    let body = r#"{"q":"release checklist third"}"#;
    let request = format!(
        "POST /api/ask HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        handle.addr,
        body.len()
    );
    third.write_all(request.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(asks().await.len(), 1, "the others wait in Reef");
    drop(third);
    // Reef sees it gone once a write to it is refused: a moment.
    tokio::time::sleep(Duration::from_millis(600)).await;

    mock.release();
    let (status, answers) = first.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(
        answers[0]["answer"],
        "From the mock: it is all in the hits."
    );
    eventually("the second ask at the backend", async || {
        (asks().await.len() == 2).then_some(())
    })
    .await;
    mock.release();
    let (status, _) = second.await.unwrap();
    assert_eq!(status, 200);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen = asks().await;
    assert_eq!(seen.len(), 2, "the ask that left never went");
    assert!(
        seen.iter()
            .all(|(_, body)| body["q"] != "release checklist third")
    );
    assert_eq!(mock.calls.most_holding.load(Ordering::SeqCst), 1);
}

// ---- the recorder feeds the index -----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn the_recorder_feeds_the_built_in_index_and_a_deleted_agent_leaves_it() {
    let daemon = FakeDaemon::start("srv_find").await.unwrap();
    daemon.add_workspace(fake::workspace(
        "wks_find",
        "shop",
        "shop-checkout",
        &["billing"],
    ));
    let at = "2026-11-01T10:00:00.000Z";
    daemon.upsert_agent(fake::agent(
        "agt_find",
        "wks_find",
        "Fix the build",
        at,
        json!({}),
    ));
    for n in 0..6 {
        daemon.seed_row(
            "agt_find",
            &format!("turn-old-{n}"),
            at,
            json!({ "type": "user_message", "text": format!("older prompt {n} about flamingos") }),
        );
    }
    let hosts = vec![fleet::HostConfig {
        id: reef::config::host_id("box"),
        name: "box".into(),
        endpoint: Some(daemon.endpoint()),
        password: None,
        disabled: false,
    }];
    let dir = Dir::new("recorder");
    // No record.json: Find's index is fed all the same. Its history is read
    // two entries at a time, with a pause after each page.
    let search_config =
        config(json!({ "index": { "backfill_pause_ms": 800, "backfill_page": 2 } }));
    let handle = reef_with(&dir, search_config, None, hosts).await;
    let flamingos = async || {
        let answer = search(&handle, json!({ "q": "flamingos", "limit": 20 })).await;
        answer["hits"].as_array().unwrap().len()
    };

    // Live first: a turn now is searchable while the history trails behind.
    eventually("Reef to follow the agent", async || {
        (daemon
            .requests()
            .iter()
            .any(|r| r == "fetch_agent_timeline_request"))
        .then_some(())
    })
    .await;
    let when = "2026-11-01T11:00:00.000Z";
    daemon.start_turn("agt_find", when);
    let turn = daemon.current_turn("agt_find");
    daemon.stream_row(
        "agt_find",
        &turn,
        when,
        json!({ "type": "user_message", "text": "Now count the herons" }),
    );
    daemon.finish_turn("agt_find", when, "Eleven herons.");
    eventually("the live turn in the index", async || {
        let answer = search(&handle, json!({ "q": "herons" })).await;
        (!answer["hits"].as_array().unwrap().is_empty()).then_some(())
    })
    .await;
    assert!(flamingos().await < 6, "the history is still being read");

    // Then, a page at a time, the whole history from before Reef came.
    eventually("the history in the index", async || {
        (flamingos().await == 6).then_some(())
    })
    .await;
    let found = search(&handle, json!({ "q": "flamingos" })).await;
    assert_eq!(found["hits"][0]["agent_id"], "agt_find");
    assert_eq!(found["hits"][0]["host"], "box");
    assert_eq!(found["hits"][0]["kind"], "prompt");

    daemon.start_turn("agt_find", when);
    let turn = daemon.current_turn("agt_find");
    daemon.stream_row("agt_find", &turn, when,
        json!({ "type": "user_message", "text": "Rotate the key AKIAABCDEFGHIJKLMNOP for the pelicans" }));
    daemon.finish_turn("agt_find", when, "Rotated; the pelicans are happy.");
    let found = eventually("the new turn in the index", async || {
        let answer = search(&handle, json!({ "q": "pelicans" })).await;
        (answer["hits"].as_array().unwrap().len() == 2).then_some(answer)
    })
    .await;
    // Scrubbed as for any sink.
    let snippets: Vec<&str> = (found["hits"].as_array().unwrap().iter())
        .filter_map(|hit| hit["snippet"].as_str())
        .collect();
    assert!(
        snippets.iter().any(|s| s.contains("[AWS-KEY]")),
        "{snippets:?}"
    );
    assert!(!snippets.iter().any(|s| s.contains("AKIA")), "{snippets:?}");

    daemon.delete_agent("agt_find");
    eventually("the deleted agent to leave Find", async || {
        let answer = search(&handle, json!({ "q": "pelicans" })).await;
        answer["hits"].as_array().unwrap().is_empty().then_some(())
    })
    .await;
    drop(handle);
    // Kept, for a Reef started again. Find drops it at once and the file is
    // written after, so on a slow machine it can lag a moment.
    let path = dir.0.join("search").join("forgotten.json");
    eventually("the deletion on disk", async || {
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        saved.contains("agt_find").then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_deleted_before_eof_is_filtered_from_captured_burrow_answer() {
    let mock = Mock::start().await;
    let hit = |agent: &str| json!({ "host": "buildhost", "agent_id": agent, "snippet": "x" });
    mock.set(
        Act::Index,
        Act::Lines(vec![
            json!({
                "answer": "Based on live agent at first.",
                "agents": [{ "host": "buildhost", "agent_id": "agt_ci", "reason": "ran it" }],
                "hits": [hit("agt_ci")],
            }),
            Value::Null,
        ]),
    )
    .await;
    let dir = Dir::new("burrow-tombstone-eof");
    let cfg = with_mock(&mock, json!({}));
    let search = Arc::new(reef::search::Search::new(Some(cfg), Some(&dir.0)));
    let gone = search.gone();
    let run = tokio::spawn({
        let search = search.clone();
        async move {
            search
                .answer(reef::search::Verb::Ask, &json!({ "q": "who ran it?" }))
                .await
                .unwrap()
        }
    });
    eventually("the backend received the ask", async || {
        (!mock.seen().await.is_empty()).then_some(())
    })
    .await;
    // Wait briefly for line 1 to be processed, then delete agt_ci before releasing EOF.
    tokio::time::sleep(Duration::from_millis(50)).await;
    gone.insert("buildhost", "agt_ci").unwrap();
    mock.release();
    let answer = run.await.unwrap();
    assert!(answer["answer"].is_null(), "{answer}");
    assert_eq!(answer["hits"], json!([]));
    assert_eq!(answer["agents"], json!([]));
    assert!(
        answer["note"]
            .as_str()
            .is_some_and(|n| n.contains("withheld")),
        "{answer}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_deleted_list_keeps_external_backends_off() {
    let mock = Mock::start().await;
    let dir = Dir::new("unreadable-gone");
    let gone_path = dir.0.join("search").join("forgotten.json");
    std::fs::write(&gone_path, "{corrupt json").unwrap();
    let handle = reef(&dir, with_mock(&mock, json!({}))).await;

    let mut settings_resp =
        http::request(&base(&handle), "GET", "/api/settings", &signed_in(), b"")
            .await
            .unwrap();
    assert_eq!(settings_resp.status, 200);
    let settings: Value =
        serde_json::from_slice(&settings_resp.all(1 << 20).await.unwrap()).unwrap();
    assert_eq!(settings["search"]["backends"], json!(["builtin"]));
    assert_eq!(settings["search"]["ask"], false);
    assert!(
        settings["search"]["note"]
            .as_str()
            .is_some_and(|n| n.contains("deleted agents")),
        "{settings}"
    );

    let answer = search(&handle, json!({ "q": "checklist", "backend": "mock" })).await;
    assert!(
        answer["note"]
            .as_str()
            .is_some_and(|n| n.contains("deleted agents")),
        "{answer}"
    );
    let (_, mut ask_answers) = call(&handle, "/api/ask", json!({ "q": "who?" })).await;
    let ask_answer = ask_answers.pop().unwrap();
    assert!(
        ask_answer["note"]
            .as_str()
            .is_some_and(|n| n.contains("deleted agents")),
        "{ask_answer}"
    );
    let stale = search(&handle, json!({ "q": "checklist", "cursor": "mock:c1" })).await;
    assert_eq!(stale["hits"], json!([]));
    assert!(
        stale["note"]
            .as_str()
            .is_some_and(|n| n.contains("deleted agents")),
        "{stale}"
    );
    assert!(mock.seen().await.is_empty(), "mock was never asked");
    assert_eq!(
        std::fs::read_to_string(&gone_path).unwrap(),
        "{corrupt json"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_deletions_are_detected_when_using_an_external_backend_alone() {
    let mock = Mock::start().await;
    let daemon = FakeDaemon::start("srv_ext").await.unwrap();
    daemon.add_workspace(fake::workspace(
        "wks_ext",
        "shop",
        "shop-checkout",
        &["billing"],
    ));
    let at = "2026-11-01T10:00:00.000Z";
    daemon.upsert_agent(fake::agent(
        "agt_ext",
        "wks_ext",
        "External only agent",
        at,
        json!({}),
    ));
    let hosts = vec![fleet::HostConfig {
        id: reef::config::host_id("box"),
        name: "box".into(),
        endpoint: Some(daemon.endpoint()),
        password: None,
        disabled: false,
    }];
    let dir = Dir::new("external-only-deletions");
    let mut cfg = with_mock(&mock, json!({}));
    cfg.index.enabled = false;
    mock.set(
        Act::Json(json!({
            "hits": [{ "host": "box", "agent_id": "agt_ext", "snippet": "ext match" }]
        })),
        Act::Index,
    )
    .await;

    let handle = reef_with(&dir, cfg.clone(), None, hosts.clone()).await;
    // Wait until Reef has synced box and persisted seen.json.
    let seen_path = dir.0.join("record").join("seen.json");
    eventually("Reef to note agt_ext", async || {
        std::fs::read_to_string(&seen_path)
            .ok()
            .filter(|text| text.contains("agt_ext"))
    })
    .await;
    let answer = search(&handle, json!({ "q": "ext" })).await;
    assert_eq!(answer["hits"].as_array().unwrap().len(), 1);

    // Stop Reef, delete agt_ext while Reef is down, then restart Reef.
    handle.stop();
    daemon.delete_agent("agt_ext");
    let handle = reef_with(&dir, cfg, None, hosts).await;
    eventually("Reef to detect offline deletion of agt_ext", async || {
        let answer = search(&handle, json!({ "q": "ext" })).await;
        answer["hits"].as_array().unwrap().is_empty().then_some(())
    })
    .await;
    let gone_path = dir.0.join("search").join("forgotten.json");
    eventually("the tombstone to reach forgotten.json", async || {
        std::fs::read_to_string(&gone_path)
            .ok()
            .filter(|text| text.contains("agt_ext"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
// Windows resets a connection closed over unread bytes, and the trickling
// client's last bytes arrive after the 408, so it can lose the 408 it was
// about to read.
#[cfg_attr(windows, ignore = "a close over unread bytes resets on Windows")]
async fn slow_bodies_and_oversized_find_requests_do_not_starve_reef() {
    let dir = Dir::new("slow-body");
    let (url, _) = service("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let proxy: reef::proxy::Config =
        serde_json::from_value(json!({ "targets": { "fast": { "url": url } } })).unwrap();
    let device = Device {
        name: "test desktop".into(),
        token: TOKEN.into(),
    };
    let mut cfg = ReefConfig::new(Vec::new(), "cid_slow_body", vec![device]);
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.data_dir = Some(dir.0.clone());
    cfg.limits.hello_timeout = Duration::from_millis(400);
    cfg.search = Some(reef::search::Config::off());
    cfg.proxy = Some(proxy);
    let handle = reef::start(cfg).await.unwrap();

    // 1. A huge Content-Length on /api/search gets 413, not 503.
    let mut stream = TcpStream::connect(handle.addr).await.unwrap();
    let huge = format!(
        "POST /api/search HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {}\r\n\r\n",
        handle.addr,
        100 * 1024 * 1024
    );
    stream.write_all(huge.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut reply)).await;
    assert!(
        String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 413 "),
        "{}",
        String::from_utf8_lossy(&reply)
    );

    // 2. 16 slow trickling POSTs to /api/labels release their stranger slots
    //    on authentication and hit the total body deadline; Reef still answers
    //    /healthz while those 16 slow clients hold their connections.
    let ready = Arc::new(tokio::sync::Barrier::new(17));
    let mut slow = Vec::new();
    for _ in 0..16 {
        let addr = handle.addr;
        let ready = ready.clone();
        slow.push(tokio::spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let head = format!(
                "POST /api/labels HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\n\
                 Content-Length: 200\r\n\r\n{{"
            );
            s.write_all(head.as_bytes()).await.unwrap();
            ready.wait().await;
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                if s.write_all(b" ").await.is_err() {
                    break;
                }
            }
            let mut out = Vec::new();
            let _ = tokio::time::timeout(WAIT, s.read_to_end(&mut out)).await;
            String::from_utf8_lossy(&out).to_string()
        }));
    }
    ready.wait().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        slow.iter().all(|h| !h.is_finished()),
        "slow clients are still holding their connections"
    );
    let health = tokio::time::timeout(
        Duration::from_millis(250),
        http::request(&base(&handle), "GET", "/healthz", &[], b""),
    )
    .await
    .expect("Reef answers /healthz while 16 slow clients hold body reads")
    .unwrap();
    assert_eq!(health.status, 200);
    assert!(
        slow.iter().all(|h| !h.is_finished()),
        "slow clients were still in flight when /healthz answered"
    );
    let answers = futures_util::future::join_all(slow).await;
    assert!(
        answers
            .into_iter()
            .map(Result::unwrap)
            .all(|out| out.starts_with("HTTP/1.1 408 ")),
        "every trickling body timed out at the total deadline"
    );

    // 3. Slow trickling body to /api/proxy/* also times out cleanly.
    let mut ps = TcpStream::connect(handle.addr).await.unwrap();
    let phead = format!(
        "POST /api/proxy/fast/x HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: 200\r\n\r\n{{",
        handle.addr
    );
    ps.write_all(phead.as_bytes()).await.unwrap();
    let mut pout = Vec::new();
    let _ = tokio::time::timeout(WAIT, ps.read_to_end(&mut pout)).await;
    assert!(
        String::from_utf8_lossy(&pout).starts_with("HTTP/1.1 408 "),
        "{}",
        String::from_utf8_lossy(&pout)
    );

    let health = http::request(&base(&handle), "GET", "/healthz", &[], b"")
        .await
        .unwrap();
    assert_eq!(health.status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn restoring_an_older_index_database_fills_the_gap_without_missing_entries() {
    let daemon = FakeDaemon::start("srv_restore").await.unwrap();
    daemon.add_workspace(fake::workspace(
        "wks_restore",
        "shop",
        "shop-checkout",
        &["billing"],
    ));
    let at = "2026-11-01T10:00:00.000Z";
    daemon.upsert_agent(fake::agent(
        "agt_restore",
        "wks_restore",
        "Restore test",
        at,
        json!({}),
    ));
    daemon.seed_row(
        "agt_restore",
        "t-seed",
        at,
        json!({ "type": "user_message", "text": "seeded baseline turn" }),
    );
    let hosts = vec![fleet::HostConfig {
        id: reef::config::host_id("box"),
        name: "box".into(),
        endpoint: Some(daemon.endpoint()),
        password: None,
        disabled: false,
    }];
    let dir1 = Dir::new("restore-gap-1");
    let search_cfg = config(json!({ "index": { "backfill_pause_ms": 100, "backfill_page": 10 } }));
    let handle = reef_with(&dir1, search_cfg.clone(), None, hosts.clone()).await;

    eventually("baseline seeded turn indexed", async || {
        let answer = search(&handle, json!({ "q": "baseline" })).await;
        (!answer["hits"].as_array().unwrap().is_empty()).then_some(())
    })
    .await;
    // Wait until backfill has saved `done = 1` in SQLite.
    let db1 = dir1.index_path();
    eventually("backfill marked done in index", async || {
        let index = open(Some(db1.clone()));
        let progress = index.backfill_progress().ok()?;
        progress
            .iter()
            .any(|(_, a, p)| a == "agt_restore" && p.done)
            .then_some(())
    })
    .await;
    handle.stop();
    handle.wait().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Copy dir1 into dir2 so dir1 remains an untouched older backup.
    let dir2 = Dir::new("restore-gap-2");
    copy_dir(&dir1.0, &dir2.0);

    // Run Reef on dir2 and add a live turn so search.index cursors advance past backup.
    let handle = reef_with(&dir2, search_cfg.clone(), None, hosts.clone()).await;
    let when = "2026-11-01T11:00:00.000Z";
    daemon.start_turn("agt_restore", when);
    let turn = daemon.current_turn("agt_restore");
    daemon.stream_row(
        "agt_restore",
        &turn,
        when,
        json!({ "type": "user_message", "text": "gap_entry_between_backup_and_restore" }),
    );
    daemon.finish_turn("agt_restore", when, "gap_reply_between_backup_and_restore");
    eventually("live turn recorded past backup", async || {
        let answer = search(
            &handle,
            json!({ "q": "gap_entry_between_backup_and_restore" }),
        )
        .await;
        (!answer["hits"].as_array().unwrap().is_empty()).then_some(())
    })
    .await;
    // Wait until the live cursors and marker have been saved to disk.
    eventually("newer cursors saved", async || {
        std::fs::read_to_string(dir2.0.join("record").join("search.index.db.json"))
            .ok()
            .filter(|text| text.contains("batches"))
    })
    .await;
    handle.stop();
    handle.wait().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Restore older dir1/search into dir3 alongside newer dir2/record cursors.
    let dir3 = Dir::new("restore-gap-3");
    copy_dir(&dir1.0.join("search"), &dir3.0.join("search"));
    copy_dir(&dir2.0.join("record"), &dir3.0.join("record"));

    // Start Reef on dir3: it must notice the restored DB and backfill the gap!
    let handle = reef_with(&dir3, search_cfg, None, hosts).await;
    eventually("restored index backfilled the gap entry", async || {
        let answer = search(
            &handle,
            json!({ "q": "gap_entry_between_backup_and_restore" }),
        )
        .await;
        (!answer["hits"].as_array().unwrap().is_empty()).then_some(())
    })
    .await;
    handle.stop();
    handle.wait().await;
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ask_turn_permit_is_released_before_fallback_and_write() {
    let mock = Mock::start().await;
    mock.set(Act::Index, Act::Status(500)).await;
    let dir = Dir::new("ask-turn-release");
    dir.filled();
    let cfg = with_mock(
        &mock,
        json!({ "ask_concurrency": 1, "ask_timeout_ms": 5000 }),
    );
    let handle = reef(&dir, cfg).await;

    // A slow-reading client does not hold the ask_concurrency permit across fallback/write.
    let mut slow = TcpStream::connect(handle.addr).await.unwrap();
    let body = r#"{"q":"checklist"}"#;
    let req = format!(
        "POST /api/ask HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        handle.addr,
        body.len()
    );
    slow.write_all(req.as_bytes()).await.unwrap();
    // Wait until the first ask hit the backend and started fallback.
    eventually("first ask hit mock", async || {
        (!mock.seen().await.is_empty()).then_some(())
    })
    .await;

    // Switch mock to Index and send a second ask while slow client hasn't finished reading.
    mock.set(Act::Index, Act::Index).await;
    let (status, answers) = call(&handle, "/api/ask", json!({ "q": "checklist" })).await;
    assert_eq!(status, 200);
    assert!(answers[0]["answer"].is_string(), "{answers:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_builtin_cursors_and_offset_times_behave_correctly() {
    let dir = Dir::new("cursor-and-offset");
    dir.filled();
    let handle = reef(&dir, reef::search::Config::default()).await;

    // Invalid builtin cursor does not restart at page 1.
    let stale = search(
        &handle,
        json!({ "q": "checklist", "cursor": "builtin:garbage" }),
    )
    .await;
    assert_eq!(stale["hits"], json!([]));
    assert!(
        stale["note"]
            .as_str()
            .is_some_and(|n| n.contains("not one this Reef gave out")),
        "{stale}"
    );

    // Nonzero timezone offsets in since/until are converted to UTC properly.
    let hit = search(&handle, json!({ "q": "checklist", "limit": 1 })).await;
    let at = hit["hits"][0]["at"].as_str().unwrap();
    let at_ms = fleet::clock::parse_iso(at).unwrap();
    // Express `at_ms + 6h` with `+06:00` (same instant) vs `-06:00` (12h later UTC).
    let same_instant_plus_6 =
        fleet::clock::iso_from_millis(at_ms + 6 * 3_600_000).replace('Z', "+06:00");
    let shifted = search(
        &handle,
        json!({ "q": "checklist", "filters": { "since": same_instant_plus_6, "until": same_instant_plus_6 } }),
    )
    .await;
    assert!(
        shifted["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["at"] == at),
        "{shifted}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_streamed_ask_or_proxy_client_cancels_upstream_work() {
    // 1. Streamed Ask: client reads line 1, closes socket -> second Ask gets the permit quickly.
    let mock = Mock::start().await;
    mock.set(
        Act::Index,
        Act::Lines(vec![
            json!({ "hits": [{ "host": "devbox", "agent_id": "agt_docs", "snippet": "x" }] }),
            json!({ "answer": "late line", "hits": [] }),
        ]),
    )
    .await;
    let dir = Dir::new("drop-stream-ask");
    let cfg = with_mock(
        &mock,
        json!({ "ask_concurrency": 1, "ask_timeout_ms": 10_000 }),
    );
    let handle = reef(&dir, cfg).await;

    let mut s = TcpStream::connect(handle.addr).await.unwrap();
    let body = r#"{"q":"why?"}"#;
    let req = format!(
        "POST /api/ask HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        handle.addr,
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    // Wait until line 1 arrives on s, then drop s altogether.
    let mut buf = [0u8; 1024];
    let n = tokio::time::timeout(WAIT, s.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0);
    drop(s);

    // Switch mock to immediate JSON answer and verify second ask succeeds within 3s (not 10s).
    mock.set(Act::Index, Act::Index).await;
    let (status, _) = tokio::time::timeout(
        Duration::from_secs(3),
        call(&handle, "/api/ask", json!({ "q": "checklist" })),
    )
    .await
    .expect("ask_concurrency permit was released on client drop");
    assert_eq!(status, 200);
    mock.release();

    // 2. Proxy: target holds before headers, client drops socket cleanly -> target sees EOF.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_url = format!("http://{}", listener.local_addr().unwrap());
    let target_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let closed_flag = target_closed.clone();
    tokio::spawn(async move {
        let Ok((mut t, _)) = listener.accept().await else {
            return;
        };
        let mut b = [0u8; 256];
        loop {
            match t.read(&mut b).await {
                Ok(0) | Err(_) => {
                    closed_flag.store(true, Ordering::SeqCst);
                    return;
                }
                Ok(_) => {}
            }
        }
    });
    let proxy: reef::proxy::Config = serde_json::from_value(json!({
        "targets": { "hold": { "url": target_url, "timeout_ms": 10_000 } }
    }))
    .unwrap();
    let dir2 = Dir::new("drop-proxy");
    let handle2 = reef_with(&dir2, reef::search::Config::off(), Some(proxy), Vec::new()).await;
    let mut ps = TcpStream::connect(handle2.addr).await.unwrap();
    let preq = format!(
        "GET /api/proxy/hold/x HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n",
        handle2.addr
    );
    ps.write_all(preq.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(ps);
    eventually(
        "proxy target sees upstream close on client drop",
        async || target_closed.load(Ordering::SeqCst).then_some(()),
    )
    .await;
}

// ---- the proxy ----------------------------------------------------------

/// A service that answers each request with `answer`, and keeps each
/// request's head and body.
async fn service(answer: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let kept = kept.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                // The head, then a body if it says there is one.
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length: usize = (text.lines())
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().to_string())
                            })
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                kept.lock()
                    .await
                    .push(String::from_utf8_lossy(&request).to_string());
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (url, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_passes_with_the_targets_credential_and_never_reefs() {
    let (url, seen) = service(
        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nSet-Cookie: s=1\r\n\
         Clear-Site-Data: \"*\"\r\nCache-Control: public, max-age=3600\r\nETag: \"v1\"\r\n\
         Strict-Transport-Security: max-age=31536000\r\nX-Total-Count: 2\r\n\
         Transfer-Encoding: chunked\r\n\r\n6\r\n{\"ok\":\r\n5\r\ntrue}\r\n0\r\n\r\n",
    )
    .await;
    let proxy: reef::proxy::Config = serde_json::from_value(json!({ "targets": {
        "notes": { "url": url, "headers": { "X-Key": "target-key" } } } }))
    .unwrap();
    let dir = Dir::new("proxy");
    let handle = reef_with(&dir, reef::search::Config::off(), Some(proxy), Vec::new()).await;
    let mut headers = signed_in();
    headers.push(("Cookie".into(), "reef=1".into()));
    headers.push(("X-Trace".into(), "abc".into()));
    let mut response = http::request(
        &base(&handle),
        "POST",
        "/api/proxy/notes/subjects?depth=2",
        &headers,
        br#"{"topic":"release"}"#,
    )
    .await
    .unwrap();
    assert_eq!(response.status, 201);
    assert_eq!(response.header("content-security-policy"), Some("sandbox"));
    // Nothing that acts on Reef's site, and no caching but the client's.
    for gone in [
        "set-cookie",
        "clear-site-data",
        "strict-transport-security",
        "etag",
    ] {
        assert_eq!(response.header(gone), None, "{gone}");
    }
    assert_eq!(response.header("cache-control"), Some("private, no-store"));
    assert_eq!(response.header("vary"), Some("Authorization"));
    assert_eq!(response.header("x-total-count"), Some("2"));
    assert_eq!(response.all(1 << 20).await.unwrap(), br#"{"ok":true}"#);
    let request = seen.lock().await.pop().unwrap();
    let mut lines = request.lines();
    assert_eq!(lines.next(), Some("POST /api/subjects?depth=2 HTTP/1.1"));
    assert!(request.contains("X-Key: target-key"), "{request}");
    assert!(request.contains("X-Trace: abc"), "{request}");
    assert!(request.ends_with(r#"{"topic":"release"}"#), "{request}");
    // Reef's token is Reef's: it does not go on, nor do Reef's cookies.
    assert!(!request.contains(TOKEN), "{request}");
    assert!(
        !request.to_ascii_lowercase().contains("authorization"),
        "{request}"
    );
    assert!(!request.contains("reef=1"), "{request}");

    for (method, path, headers, status) in [
        ("GET", "/api/proxy/notes/x", vec![], 401),
        ("GET", "/api/proxy/other/x", signed_in(), 404),
        ("GET", "/api/proxy/notes/../admin", signed_in(), 404),
        // TRACE would echo the target's own key back.
        ("TRACE", "/api/proxy/notes/x", signed_in(), 405),
        ("OPTIONS", "/api/proxy/notes/x", signed_in(), 405),
    ] {
        let response = http::request(&base(&handle), method, path, &headers, b"")
            .await
            .unwrap();
        assert_eq!(response.status, status, "{method} {path}");
    }

    // A body cut short comes back as one cut short, not a whole one; and a
    // client that only closes its sending side still gets its answer.
    let (url, _) = service(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n\
         5\r\nhello\r\n",
    )
    .await;
    let proxy: reef::proxy::Config =
        serde_json::from_value(json!({ "targets": { "cut": { "url": url } } })).unwrap();
    let dir = Dir::new("proxy-cut");
    let handle = reef_with(&dir, reef::search::Config::off(), Some(proxy), Vec::new()).await;
    let mut response = http::request(&base(&handle), "GET", "/api/proxy/cut/x", &signed_in(), b"")
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(response.all(1 << 20).await.is_err(), "the cut is seen");
    let mut stream = TcpStream::connect(handle.addr).await.unwrap();
    let request = format!(
        "GET /api/proxy/cut/x HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n",
        handle.addr
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut answer)).await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("hello"), "{answer}");

    // A target that is not there.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let proxy: reef::proxy::Config = serde_json::from_value(json!({ "targets": {
        "down": { "url": format!("http://{closed}") } } }))
    .unwrap();
    let dir = Dir::new("proxy-down");
    let handle = reef_with(&dir, reef::search::Config::off(), Some(proxy), Vec::new()).await;
    let response = http::request(&base(&handle), "GET", "/api/proxy/down/", &signed_in(), b"")
        .await
        .unwrap();
    assert_eq!(response.status, 502);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_drops_control_and_identity_headers_and_refuses_double_slash_paths() {
    let (url, seen) = service(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
         X-Accel-Redirect: /internal/secret\r\nX-Accel-Expires: 60\r\n\
         X-Sendfile: /etc/passwd\r\nX-Total-Count: 4\r\n\r\n{}",
    )
    .await;
    let proxy: reef::proxy::Config =
        serde_json::from_value(json!({ "targets": { "notes": { "url": url } } })).unwrap();
    let dir = Dir::new("proxy-headers");
    let handle = reef_with(&dir, reef::search::Config::off(), Some(proxy), Vec::new()).await;

    let mut headers = signed_in();
    headers.push(("X-Forwarded-For".into(), "198.51.100.1".into()));
    headers.push(("X-Real-IP".into(), "198.51.100.2".into()));
    headers.push(("X-Remote-User".into(), "admin".into()));
    headers.push(("X-Auth-User".into(), "admin".into()));
    headers.push(("X-Trace".into(), "keep-me".into()));

    let mut response = http::request(
        &base(&handle),
        "GET",
        "/api/proxy/notes/subjects",
        &headers,
        b"",
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.header("x-total-count"), Some("4"));
    for gone in ["x-accel-redirect", "x-accel-expires", "x-sendfile"] {
        assert_eq!(response.header(gone), None, "{gone}");
    }
    assert_eq!(response.all(1 << 20).await.unwrap(), b"{}");

    let forwarded = seen.lock().await.pop().unwrap().to_ascii_lowercase();
    assert!(forwarded.contains("x-trace: keep-me"), "{forwarded}");
    for stripped in [
        "x-forwarded-for",
        "x-real-ip",
        "x-remote-user",
        "x-auth-user",
    ] {
        assert!(!forwarded.contains(stripped), "{stripped} in {forwarded}");
    }

    let refused = http::request(
        &base(&handle),
        "GET",
        "/api/proxy/notes//evil.com/foo",
        &signed_in(),
        b"",
    )
    .await
    .unwrap();
    assert_eq!(refused.status, 404);
}
