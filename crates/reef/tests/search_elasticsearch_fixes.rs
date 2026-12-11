//! Regression tests for the Elasticsearch search adapter fixes (C21, G19, C13).

mod support;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reef::search::http::{self, Url};
use reef::{Device, ReefConfig};
use serde_json::{Value, json};
use support::{TOKEN, WAIT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

const DAY: i64 = 86_400_000;

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("Python 3")
            })
    })
}

struct Adapter(Child);

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn adapter_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/reef/search/elasticsearch/adapter.py")
}

async fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let length: usize = (head.lines())
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if buffer.len() >= end + 4 + length {
            return Some((head, buffer[end + 4..end + 4 + length].to_vec()));
        }
    }
}

fn daily(record: &Value) -> String {
    let day = record["time"]
        .as_str()
        .unwrap_or_default()
        .get(..10)
        .unwrap_or_default();
    format!("reef-fleet-{}", day.replace('-', "."))
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn meets(doc: &Value, clause: &Value) -> bool {
    if let Some(term) = clause.get("term").and_then(Value::as_object) {
        let (path, wanted) = term.iter().next().unwrap();
        let val = path
            .trim_end_matches(".keyword")
            .split('.')
            .fold(doc, |v, p| &v[p]);
        return match val {
            Value::Array(items) => items.contains(wanted),
            value => value == wanted,
        };
    }
    if let Some(prefix) = clause.get("match_bool_prefix") {
        let words = tokens(prefix["body"]["query"].as_str().unwrap_or_default());
        let body = tokens(doc["body"].as_str().unwrap_or_default());
        let Some((last, whole)) = words.split_last() else {
            return false;
        };
        return whole.iter().all(|w| body.contains(w))
            && body.iter().any(|t| t.starts_with(last.as_str()));
    }
    if let Some(boolean) = clause.get("bool") {
        let all = |key: &str| {
            boolean[key]
                .as_array()
                .into_iter()
                .flatten()
                .all(|c| meets(doc, c))
        };
        let none = boolean["must_not"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|c| !meets(doc, c));
        return all("must") && all("filter") && none;
    }
    clause.get("match_all").is_some()
}

async fn start_mock_es(docs: Vec<Value>, fail_all_indices: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let docs = Arc::new(docs);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let docs = docs.clone();
            tokio::spawn(async move {
                let Some((head, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                if fail_all_indices && path.contains('*') && path.contains("/_search") {
                    let msg = r#"{"error":"boom"}"#;
                    let reply = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                        msg.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    return;
                }
                let reply = if path.starts_with("/_cat/indices/") {
                    let mut names: Vec<String> = docs.iter().map(daily).collect();
                    names.sort();
                    names.dedup();
                    json!(
                        names
                            .iter()
                            .map(|n| json!({ "index": n }))
                            .collect::<Vec<_>>()
                    )
                } else if let Some((indices, _)) =
                    path.trim_start_matches('/').split_once("/_search")
                {
                    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let wanted: Vec<&str> = indices.split(',').collect();
                    let in_index = |doc: &Value| {
                        let name = daily(doc);
                        wanted.iter().any(|w| match w.strip_suffix('*') {
                            Some(prefix) => name.starts_with(prefix),
                            None => *w == name,
                        })
                    };
                    let mut matched: Vec<(i64, String, &Value)> = (docs.iter())
                        .filter(|doc| in_index(doc) && meets(doc, &request["query"]))
                        .map(|doc| {
                            let at =
                                fleet::clock::parse_iso(doc["time"].as_str().unwrap()).unwrap();
                            (at, doc["id"].as_str().unwrap().to_string(), doc)
                        })
                        .collect();
                    matched.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
                    if let Some(after) = request["search_after"].as_array() {
                        let (at, id) = (
                            after[0].as_i64().unwrap(),
                            after[1].as_str().unwrap().to_string(),
                        );
                        matched.retain(|(a, i, _)| (*a, i.clone()) < (at, id.clone()));
                    }
                    let size = request["size"].as_u64().unwrap_or(10) as usize;
                    let hits: Vec<Value> = (matched.into_iter().take(size))
                        .map(|(at, id, doc)| json!({ "_source": doc, "sort": [at, id] }))
                        .collect();
                    json!({ "hits": { "hits": hits } })
                } else {
                    json!({ "error": "unknown" })
                };
                let body = reply.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

async fn spawn_adapter(python: &str, envs: &[(&str, &str)], pipe_stderr: bool) -> (Adapter, u16) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // What the adapter says goes to a file unless the test reads it, so a
    // start that fails can say why: GitHub's macOS runner once timed out
    // here with nothing to go on.
    let said = std::env::temp_dir().join(format!("es-adapter-{port}.err"));
    let mut cmd = Command::new(python);
    cmd.arg("-I")
        .arg(adapter_script())
        .env("LISTEN", format!("127.0.0.1:{port}"))
        .stdout(Stdio::null())
        .stderr(if pipe_stderr {
            Stdio::piped()
        } else {
            Stdio::from(std::fs::File::create(&said).unwrap())
        });
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = Adapter(cmd.spawn().expect("adapter spawns"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        if tokio::time::Instant::now() >= deadline {
            let exited = child.0.try_wait().ok().flatten();
            let stderr = std::fs::read_to_string(&said).unwrap_or_default();
            panic!(
                "the adapter ({python}) is not listening on {port} after 30s; exited: \
                 {exited:?}; stderr: {stderr}"
            );
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let _ = std::fs::remove_file(&said);
    (child, port)
}

async fn post_search(url: &Url, body: Value) -> Vec<Value> {
    let headers = vec![("Content-Type".into(), "application/json".into())];
    let mut response = http::request(
        url,
        "POST",
        "/search",
        &headers,
        body.to_string().as_bytes(),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    let streams = response
        .header("content-type")
        .unwrap_or_default()
        .contains("ndjson");
    if streams {
        let mut lines = Vec::new();
        while let Some(line) = response.line(1 << 20).await.unwrap() {
            if !line.iter().all(u8::is_ascii_whitespace) {
                lines.push(serde_json::from_slice(&line).unwrap());
            }
        }
        lines
    } else {
        vec![serde_json::from_slice(&response.all(1 << 20).await.unwrap()).unwrap()]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exact_page_boundary_in_newest_indices_still_returns_next_cursor_for_older_history() {
    let Some(python) = python() else {
        return;
    };
    let now = fleet::clock::now_millis();
    let doc = |id: &str, agent: &str, back: i64| {
        json!({
            "v": "fleet-event/1",
            "id": id,
            "host": "host-a",
            "agent": { "id": agent, "title": agent },
            "workspace": { "id": "wks_1", "title": "shop", "labels": [] },
            "turn": "t1",
            "kind": "reply",
            "partial": false,
            "time": fleet::clock::iso_from_millis(now - back),
            "body": "release checklist item"
        })
    };
    let es = start_mock_es(
        vec![
            doc("host-a/new-1", "agt_new_1", 1000),
            doc("host-a/new-2", "agt_new_2", 2000),
            doc("host-a/old-1", "agt_old_1", 5 * DAY),
            doc("host-a/old-2", "agt_old_2", 5 * DAY + 1000),
        ],
        false,
    )
    .await;

    let (_adapter, port) =
        spawn_adapter(python, &[("ES_URL", &es), ("NEWEST_DAYS", "1")], false).await;
    let url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();

    // Exact page boundary: newest day has limit (2) hits, while older days hold 2 more.
    let page1_frames = post_search(&url, json!({ "q": "release", "limit": 2 })).await;
    let page1 = page1_frames.last().unwrap();
    assert_eq!(page1["hits"].as_array().unwrap().len(), 2);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("exact page boundary in newest days still gives next_cursor for older hits");

    let page2_frames = post_search(
        &url,
        json!({ "q": "release", "limit": 2, "cursor": cursor }),
    )
    .await;
    let page2 = page2_frames.last().unwrap();
    let ids: Vec<&str> = page2["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["record_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["host-a/old-1", "host-a/old-2"]);
    assert!(page2["next_cursor"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_stream_failure_after_first_page_reports_stopped_partway_through_reef() {
    let Some(python) = python() else {
        return;
    };
    let now = fleet::clock::now_millis();
    let doc = |id: &str, back: i64| {
        json!({
            "v": "fleet-event/1",
            "id": id,
            "host": "host-a",
            "agent": { "id": "agt_1", "title": "Agent One" },
            "workspace": { "id": "wks_1", "title": "shop", "labels": [] },
            "turn": "t1",
            "kind": "reply",
            "partial": false,
            "time": fleet::clock::iso_from_millis(now - back),
            "body": "release pipeline partial stream"
        })
    };
    let es = start_mock_es(
        vec![doc("host-a/recent", 1000), doc("host-a/older", 5 * DAY)],
        true,
    )
    .await;

    let (_adapter, port) =
        spawn_adapter(python, &[("ES_URL", &es), ("NEWEST_DAYS", "1")], false).await;

    let dir = std::env::temp_dir().join(format!("reef-es-fix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("search")).unwrap();
    let search_cfg: reef::search::Config = serde_json::from_value(json!({
        "default": "es",
        "backends": {
            "es": { "url": format!("http://127.0.0.1:{port}"), "timeout_ms": 5000 }
        }
    }))
    .unwrap();
    let mut cfg = ReefConfig::new(
        Vec::new(),
        "cid_es_partial",
        vec![Device {
            name: "test".into(),
            token: TOKEN.into(),
        }],
    );
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.data_dir = Some(dir.clone());
    cfg.search = Some(search_cfg);
    let handle = reef::start(cfg).await.unwrap();

    let base = Url::parse(&format!("http://{}", handle.addr)).unwrap();
    let headers = vec![
        ("Authorization".into(), format!("Bearer {TOKEN}")),
        ("Content-Type".into(), "application/json".into()),
    ];
    let mut response = http::request(
        &base,
        "POST",
        "/api/search",
        &headers,
        br#"{"q":"release","limit":10}"#,
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    let mut lines = Vec::new();
    while let Some(line) = tokio::time::timeout(WAIT, response.line(1 << 20))
        .await
        .unwrap()
        .unwrap()
    {
        if !line.iter().all(u8::is_ascii_whitespace) {
            lines.push(serde_json::from_slice::<Value>(&line).unwrap());
        }
    }
    let last = lines.last().expect("at least partial replacement line");
    let note = last["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("stopped partway"),
        "expected stopped partway in {lines:?}"
    );

    handle.stop();
    handle.wait().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_log_redacts_credentials_in_es_url() {
    let Some(python) = python() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://esuser:supersecret@{addr}");

    let (mut adapter, _port) = spawn_adapter(python, &[("ES_URL", &url)], true).await;
    let stderr = adapter.0.stderr.take().unwrap();
    let line = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    })
    .await
    .unwrap();

    assert!(line.contains(&addr.to_string()), "{line}");
    assert!(!line.contains("esuser"), "{line}");
    assert!(!line.contains("supersecret"), "{line}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_origin_redirect_strips_authorization_header() {
    let Some(python) = python() else {
        return;
    };
    let srv1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = srv1.local_addr().unwrap();
    let srv2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = srv2.local_addr().unwrap();

    let srv1_headers = Arc::new(Mutex::new(Vec::new()));
    let srv2_headers = Arc::new(Mutex::new(Vec::new()));

    let h1 = srv1_headers.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = srv1.accept().await else {
                return;
            };
            let h1 = h1.clone();
            tokio::spawn(async move {
                let Some((head, _)) = read_http_request(&mut stream).await else {
                    return;
                };
                let path = head.split(' ').nth(1).unwrap_or("/").to_string();
                h1.lock().await.push(head.to_ascii_lowercase());
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr2}{path}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });

    let h2 = srv2_headers.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = srv2.accept().await else {
                return;
            };
            let h2 = h2.clone();
            tokio::spawn(async move {
                let Some((head, _)) = read_http_request(&mut stream).await else {
                    return;
                };
                h2.lock().await.push(head.to_ascii_lowercase());
                let reply = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: 2\r\nConnection: close\r\n\r\n[]";
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });

    let es = format!("http://{addr1}");
    let (_adapter, port) = spawn_adapter(
        python,
        &[("ES_URL", &es), ("ES_API_KEY", "secret-api-key")],
        false,
    )
    .await;
    let url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let frames = post_search(&url, json!({ "q": "release", "limit": 5 })).await;
    assert_eq!(frames.len(), 1);

    let first_req = srv1_headers.lock().await.join("\n");
    let redirected_req = srv2_headers.lock().await.join("\n");
    assert!(
        first_req.contains("authorization: apikey secret-api-key"),
        "{first_req}"
    );
    assert!(
        !redirected_req.contains("authorization:") && !redirected_req.contains("secret-api-key"),
        "{redirected_req}"
    );
}
