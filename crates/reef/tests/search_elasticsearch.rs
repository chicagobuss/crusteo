//! The Elasticsearch example backend (`packaging/reef/search/elasticsearch`)
//! keeps Find's contract: run against a small stand-in for Elasticsearch
//! made here, which answers the few calls the adapter makes, and checked
//! with Reef's index of the same records as the oracle. Needs Python 3; on a
//! machine without it the test says so and passes.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use reef::search::contract::{self, Target};
use reef::search::{Gone, Index, IndexConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const DAY: i64 = 86_400_000;

fn records() -> Vec<Value> {
    let now = fleet::clock::now_millis();
    let record = |host: &str, agent: &str, seq: u32, kind: &str, back: i64, body: &str| {
        json!({ "v": "fleet-event/1", "id": format!("{host}/{agent}/e1/{seq}"), "host": host,
            "agent": { "id": agent, "title": format!("Agent {agent}") },
            "workspace": { "id": "wks_shop", "title": "shop-checkout", "labels": ["billing"] },
            "turn": format!("t{}", seq / 3), "kind": kind, "partial": false,
            "time": fleet::clock::iso_from_millis(now - back), "body": body })
    };
    let mut records = vec![
        record(
            "devbox",
            "agt_build",
            1,
            "prompt",
            9 * DAY,
            "Fix the failing release pipeline",
        ),
        record(
            "devbox",
            "agt_build",
            2,
            "reply",
            9 * DAY - 1000,
            "The release pipeline failed: permission denied",
        ),
        record(
            "devbox",
            "agt_docs",
            1,
            "prompt",
            4 * DAY,
            "Draft the release checklist for the docs site",
        ),
        record(
            "buildhost",
            "agt_ci",
            1,
            "tool_call",
            DAY,
            "Bash\nrun_tests --suite integration",
        ),
        record(
            "buildhost",
            "agt_ci",
            2,
            "reply",
            DAY - 1000,
            "The integration suite hangs waiting for the fixture",
        ),
    ];
    for seq in 10..20 {
        let body = format!("Checklist item {seq} for the release, reviewed");
        records.push(record(
            "devbox",
            "agt_docs",
            seq,
            "reply",
            2 * DAY + i64::from(seq) * 1000,
            &body,
        ));
    }
    // A deleted agent's word, which an index honouring forget would not have.
    records.push(
        json!({ "v": "fleet-event/1", "id": "devbox/agt_old/forget", "kind": "forget",
        "host": "devbox", "agent": { "id": "agt_old" }, "time": fleet::clock::iso_from_millis(now),
        "body": "" }),
    );
    records
}

/// The daily index a record goes in, as Vector names it.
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

fn field<'a>(doc: &'a Value, path: &str) -> &'a Value {
    path.trim_end_matches(".keyword")
        .split('.')
        .fold(doc, |value, part| &value[part])
}

/// Whether `doc` meets one query clause of the few the adapter sends.
fn meets(doc: &Value, clause: &Value) -> bool {
    if let Some(term) = clause.get("term").and_then(Value::as_object) {
        let (path, wanted) = term.iter().next().unwrap();
        return match field(doc, path) {
            Value::Array(items) => items.contains(wanted),
            value => value == wanted,
        };
    }
    if let Some(range) = clause.get("range") {
        let at = fleet::clock::parse_iso(doc["time"].as_str().unwrap_or_default()).unwrap_or(0);
        let bound = |key: &str| {
            range["time"][key]
                .as_str()
                .and_then(fleet::clock::parse_iso)
        };
        return bound("gte").is_none_or(|b| at >= b) && bound("lte").is_none_or(|b| at <= b);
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
        let should = boolean["should"].as_array();
        let any = should.is_none_or(|s| s.iter().any(|c| meets(doc, c)));
        return all("must") && all("filter") && none && any;
    }
    clause.get("match_all").is_some()
}

/// The first place a query word is in the body, as a verbatim fragment.
fn fragment(body: &str, query: &str) -> String {
    let words = tokens(query);
    let lower = body.to_lowercase();
    let at = if lower.len() == body.len() {
        words
            .iter()
            .filter_map(|w| lower.find(w.as_str()))
            .min()
            .unwrap_or(0)
    } else {
        0
    };
    let mut start = at.saturating_sub(40);
    while !body.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + 200).min(body.len());
    while !body.is_char_boundary(end) {
        end += 1;
    }
    body[start..end].to_string()
}

/// A stand-in for Elasticsearch: `_cat/indices` and `_search` over these
/// documents, enough of each for the adapter.
async fn elasticsearch(docs: Vec<Value>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let docs = Arc::new(docs);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(answer(stream, docs.clone()));
        }
    });
    url
}

async fn answer(mut stream: TcpStream, docs: Arc<Vec<Value>>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let (head, body) = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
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
            break (head, buffer[end + 4..end + 4 + length].to_vec());
        }
    };
    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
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
    } else if let Some((indices, _)) = path.trim_start_matches('/').split_once("/_search") {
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
                let at = fleet::clock::parse_iso(doc["time"].as_str().unwrap()).unwrap();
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
        let query = request["query"]["bool"]["must"][0]["match_bool_prefix"]["body"]["query"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let hits: Vec<Value> = (matched.into_iter().take(size))
            .map(|(at, id, doc)| {
                json!({ "_source": doc, "sort": [at, id],
                        "highlight": { "body": [fragment(doc["body"].as_str().unwrap(), &query)] } })
            })
            .collect();
        json!({ "hits": { "hits": hits } })
    } else {
        json!({ "error": "not here" })
    };
    let body = reply.to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
}

/// Python 3, by the name this machine has it under.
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

#[tokio::test(flavor = "multi_thread")]
async fn the_elasticsearch_example_keeps_the_contract() {
    let Some(python) = python() else {
        eprintln!("no Python 3 here: the Elasticsearch example is not checked");
        return;
    };
    let records = records();
    let oracle = Index::open(None, IndexConfig::default(), Arc::new(Gone::default())).unwrap();
    oracle.take(&records, fleet::clock::now_millis()).unwrap();
    let es = elasticsearch(records).await;

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/reef/search/elasticsearch/adapter.py");
    let _adapter = Adapter(
        Command::new(python)
            .arg("-I")
            .arg(&script)
            .env("ES_URL", &es)
            .env("LISTEN", format!("127.0.0.1:{port}"))
            // The newest day first, then the rest as a second line.
            .env("NEWEST_DAYS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the adapter starts"),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the adapter listens"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let target = Target::backend(&format!("http://127.0.0.1:{port}"), false).unwrap();
    let report = contract::check(&target, &oracle).await;
    report.assert_ok();
    assert!(report.passed.len() >= 9, "{:?}", report.passed);
}
