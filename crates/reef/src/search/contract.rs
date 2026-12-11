//! The contract check: a black-box suite for any search backend's
//! `POST /search`, and its `POST /ask` when it answers questions, with
//! Reef's built-in index as the oracle for what is real. It runs as well
//! against Reef's own `/api/search` and `/api/ask`.
//!
//! What it checks (docs/reef/search.md):
//! - every answer, and every line of a streamed one, has the response's
//!   shape, and every hit and agent says whose it is (`host`, `agent_id`);
//! - a query that matches nothing is a `200` with no hits; a body that is
//!   not JSON, or has no `q`, is a `4xx`, not a `500`;
//! - every hit is real: a `record_id` is a record the oracle has, of that
//!   agent, and the snippet's text is in its body;
//! - filters are obeyed, not just accepted: host, kind and time;
//! - `limit` and `cursor` page without repeats and without going round;
//! - a client hanging up mid-request leaves the service answering;
//! - an ask, if offered, answers with a well-formed `answer`, `agents` and
//!   `hits` that are real.
//!
//! What Reef adds (deleted agents never shown, a note when it falls back) is
//! Reef's own, and checked by Reef's tests.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::http::{self, Url};
use super::index::{Index, Stored};

/// What is real: the records Reef's index holds.
pub trait Oracle: Send + Sync {
    fn record(&self, id: &str) -> Option<Stored>;
    /// An agent's records, for a hit that names no record.
    fn records_of(&self, host: &str, agent: &str) -> Vec<Stored>;
    /// Some records to search for, newest first.
    fn sample(&self, n: usize) -> Vec<Stored>;
}

impl Oracle for Index {
    fn record(&self, id: &str) -> Option<Stored> {
        Index::record(self, id)
    }

    fn records_of(&self, host: &str, agent: &str) -> Vec<Stored> {
        Index::records_of(self, host, agent)
    }

    fn sample(&self, n: usize) -> Vec<Stored> {
        Index::sample(self, n)
    }
}

/// The most answers (lines) one response may hold before the check gives
/// up on it, so a backend that streams for ever does not run it out of
/// memory.
const LINES_MAX: usize = 200;

/// The service checked, and where its calls are.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: Url,
    pub search: String,
    /// Where it answers questions, if it does.
    pub ask: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl Target {
    /// A search backend at `url`: `POST <url>/search`, and `<url>/ask` when
    /// it answers questions.
    pub fn backend(url: &str, ask: bool) -> Result<Self, String> {
        let url = Url::parse(url)?;
        Ok(Self {
            search: url.target("/search"),
            ask: ask.then(|| url.target("/ask")),
            url,
            headers: Vec::new(),
        })
    }

    /// A Reef at `url`, signed in with a device token.
    pub fn reef(url: &str, token: &str) -> Result<Self, String> {
        let url = Url::parse(url)?;
        Ok(Self {
            search: url.target("/api/search"),
            ask: Some(url.target("/api/ask")),
            url,
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
        })
    }
}

/// What passed, what did not, and what could not be told, and why.
#[derive(Debug, Default)]
pub struct Report {
    pub passed: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub untold: Vec<(String, String)>,
}

/// A check's outcome: it held, it did not, or it could not be told.
enum Outcome {
    Held,
    Failed(String),
    Untold(String),
}

impl Report {
    fn check(&mut self, name: &str, outcome: Result<(), String>) {
        match outcome {
            Ok(()) => self.passed.push(name.to_string()),
            Err(why) => self.failed.push((name.to_string(), why)),
        }
    }

    fn outcome(&mut self, name: &str, outcome: Outcome) {
        match outcome {
            Outcome::Held => self.passed.push(name.to_string()),
            Outcome::Failed(why) => self.failed.push((name.to_string(), why)),
            Outcome::Untold(why) => self.untold.push((name.to_string(), why)),
        }
    }

    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    /// Panics with every failure, for a test.
    pub fn assert_ok(&self) {
        if !self.ok() {
            let failures: Vec<String> = (self.failed.iter())
                .map(|(name, why)| format!("{name}: {why}"))
                .collect();
            panic!("the contract check failed:\n  {}", failures.join("\n  "));
        }
    }
}

/// An answer: its status, and each answer in it (one, or a line each).
struct Got {
    status: u16,
    answers: Vec<Value>,
}

/// Runs every check against `target`.
pub async fn check(target: &Target, oracle: &dyn Oracle) -> Report {
    let mut report = Report::default();
    let samples: Vec<(Stored, String)> = (oracle.sample(200).into_iter())
        .filter_map(|record| {
            let word = word_in(&record.body)?;
            Some((record, word))
        })
        .take(8)
        .collect();

    let nothing = json!({ "q": "zqxjvkwb nonesuchword" });
    let outcome = match post(target, &target.search, nothing.to_string().as_bytes()).await {
        Ok(got) if got.status != 200 => Err(format!("answered {}", got.status)),
        Ok(got) => (got.answers.iter()).try_for_each(|answer| {
            shape(answer)?;
            match answer["hits"].as_array() {
                Some(hits) if !hits.is_empty() => Err(format!("{} hits", hits.len())),
                _ => Ok(()),
            }
        }),
        Err(err) => Err(err),
    };
    report.check(
        "a query that matches nothing is a 200 with no hits",
        outcome,
    );

    for (name, body) in [
        ("a body that is not JSON is a 4xx", "{\"q\": "),
        ("a body with no q is a 4xx", "{}"),
    ] {
        let outcome = match post(target, &target.search, body.as_bytes()).await {
            Ok(got) if (400..500).contains(&got.status) => Ok(()),
            Ok(got) => Err(format!("answered {}", got.status)),
            Err(err) => Err(err),
        };
        report.check(name, outcome);
    }

    if samples.is_empty() {
        report.check(
            "the oracle has records to search for",
            Err("Reef's index has no record with a word to search for".into()),
        );
        return report;
    }

    // Each sampled word: answers well formed, every hit real; some found.
    let mut found = 0;
    let mut outcome = Ok(());
    for (_, word) in &samples {
        let body = json!({ "q": word }).to_string();
        match answers(target, &target.search, &body).await {
            Ok(got) => {
                found += got.iter().any(|answer| hits(answer).next().is_some()) as usize;
                if let Err(why) = (got.iter()).try_for_each(|answer| real(answer, oracle)) {
                    outcome = Err(format!("searching {word:?}: {why}"));
                }
            }
            Err(why) => outcome = Err(format!("searching {word:?}: {why}")),
        }
    }
    report.check(
        "every hit is a real record, its snippet in its body",
        outcome,
    );
    report.check(
        "words from known records find something",
        if found > 0 {
            Ok(())
        } else {
            Err("no sampled word found anything".into())
        },
    );

    let (sample, word) = &samples[0];
    report.check(
        "host and kind filters are obeyed",
        filtered(target, oracle, word, sample).await,
    );
    report.check(
        "time filters are obeyed",
        timed(target, oracle, word, sample).await,
    );
    let common = most_common(&samples);
    report.check(
        "limit and cursor page without repeats",
        paged(target, &common).await,
    );
    report.check(
        "a client hanging up leaves it answering",
        hang_up(target, word).await,
    );

    if let Some(ask) = &target.ask {
        let words: Vec<&str> = samples.iter().take(2).map(|(_, w)| w.as_str()).collect();
        let question = format!("What happened with {}?", words.join(" and "));
        let outcome = match answers(target, ask, &json!({ "q": question }).to_string()).await {
            Ok(got) => (got.iter()).try_for_each(|answer| {
                if !(answer["answer"].is_null() || answer["answer"].is_string()) {
                    return Err("\"answer\" is not a string".into());
                }
                real(answer, oracle)
            }),
            Err(why) => Err(why),
        };
        report.check(
            "an ask answers with an answer, agents and real hits",
            outcome,
        );
        let outcome = match post(target, ask, b"{}").await {
            Ok(got) if (400..500).contains(&got.status) => Ok(()),
            Ok(got) => Err(format!("answered {}", got.status)),
            Err(err) => Err(err),
        };
        report.check("an ask with no q is a 4xx", outcome);
        report.outcome(
            "an ask abandoned stops the backend's work",
            abandoned(target, ask, &question).await,
        );
    }
    report
}

/// Whether an ask whose client leaves stops the work it started, as far as
/// can be told from outside: an ask is timed; then one is begun and left a
/// tenth of the way in, and another is timed at once. A backend that takes
/// one ask at a time and went on with the abandoned one makes the second
/// wait for it, nearly twice as long. An ask too quick to tell by leaves it
/// untold, not passed; a backend that takes asks side by side passes it
/// whatever it does.
async fn abandoned(target: &Target, ask: &str, question: &str) -> Outcome {
    const QUICK: Duration = Duration::from_millis(300);
    let body = json!({ "q": question }).to_string();
    let timed = |body: String| async move {
        let started = std::time::Instant::now();
        answers(target, ask, &body).await.map(|_| started.elapsed())
    };
    let alone = match timed(body.clone()).await {
        Ok(took) => took,
        Err(why) => return Outcome::Failed(format!("timing an ask: {why}")),
    };
    if alone < QUICK {
        return Outcome::Untold(format!("an ask takes {alone:?}: too quick to tell by"));
    }
    let url = target.url.clone();
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.extend(target.headers.iter().cloned());
    let left = {
        let (ask, body) = (ask.to_string(), body.clone());
        tokio::spawn(async move {
            let _ = http::request(&url, "POST", &ask, &headers, body.as_bytes()).await;
            // Held until aborted, as a client that leaves without reading.
            std::future::pending::<()>().await;
        })
    };
    tokio::time::sleep(alone / 10).await;
    left.abort();
    let _ = left.await;
    match timed(body).await {
        Ok(next) if next > alone + alone / 2 => Outcome::Failed(format!(
            "an ask took {next:?} after one was left, against {alone:?} alone: the one left \
             went on"
        )),
        Ok(_) => Outcome::Held,
        Err(why) => Outcome::Failed(format!("the ask after one was left: {why}")),
    }
}

/// The response's shape: every field optional, each of its type, and every
/// hit and agent saying whose it is.
pub fn shape(answer: &Value) -> Result<(), String> {
    let Some(fields) = answer.as_object() else {
        return Err("an answer that is not a JSON object".into());
    };
    if fields.get("error").is_some_and(|v| !v.is_null()) {
        return Err("the answer carried an error field".into());
    }
    const RECOGNISED: &[&str] = &["answer", "agents", "hits", "next_cursor", "note"];
    if !RECOGNISED.iter().any(|name| fields.contains_key(*name)) {
        let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
        keys.sort_unstable();
        return Err(format!(
            "the answer has no recognised fields (fields: {})",
            keys.join(", ")
        ));
    }
    let text = |value: &Value, name: &str| -> Result<(), String> {
        if value.is_null() || value.is_string() {
            Ok(())
        } else {
            Err(format!("{name} is not a string"))
        }
    };
    for name in ["answer", "next_cursor", "note"] {
        text(fields.get(name).unwrap_or(&Value::Null), name)?;
    }
    for list in ["hits", "agents"] {
        let items = match fields.get(list) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items,
            Some(_) => return Err(format!("{list} is not a list")),
        };
        for item in items {
            let Some(obj) = item.as_object() else {
                return Err(format!("one of the {list} is not an object"));
            };
            for name in ["host", "agent_id"] {
                if !item[name].is_string() {
                    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    return Err(format!(
                        "one of the {list} has no {name} (fields: {})",
                        keys.join(", ")
                    ));
                }
            }
            let optional: &[&str] = match list {
                "hits" => &[
                    "record_id",
                    "turn_id",
                    "kind",
                    "at",
                    "snippet",
                    "title",
                    "workspace",
                ],
                _ => &["reason", "title"],
            };
            let singular = list.strip_suffix('s').unwrap_or(list);
            for name in optional {
                text(&item[*name], &format!("a {singular}'s {name}"))?;
            }
        }
    }
    Ok(())
}

fn hits(answer: &Value) -> impl Iterator<Item = &Value> {
    answer["hits"].as_array().into_iter().flatten()
}

/// Each hit in an answer is real: a record Reef has, of the agent it says,
/// its snippet in the record's body. A hit that names no record is real
/// when its snippet is in a body of that agent's records; an agent named
/// is real when Reef has records of it.
fn real(answer: &Value, oracle: &dyn Oracle) -> Result<(), String> {
    shape(answer)?;
    for hit in hits(answer) {
        let (host, agent) = (hit["host"].as_str(), hit["agent_id"].as_str());
        let (host, agent) = (host.unwrap_or_default(), agent.unwrap_or_default());
        let snippet = hit["snippet"].as_str().map(snippet_parts);
        let Some(id) = hit["record_id"].as_str() else {
            let records = oracle.records_of(host, agent);
            let found = records.iter().any(|record| match &snippet {
                Some(parts) => in_body(&record.body, parts),
                None => true,
            });
            if !found {
                return Err(format!(
                    "a hit on {host}/{agent} with no record_id matches none of its records"
                ));
            }
            continue;
        };
        let Some(record) = oracle.record(id) else {
            return Err(format!("{id} is not a record Reef has"));
        };
        if host != record.host || agent != record.agent {
            return Err(format!("{id} is not {host}/{agent}'s"));
        }
        if let Some(kind) = hit["kind"].as_str()
            && kind != record.kind
        {
            return Err(format!("{id} is a {}, not a {kind}", record.kind));
        }
        if let Some(parts) = &snippet
            && !in_body(&record.body, parts)
        {
            return Err(format!("{id}'s snippet {parts:?} is not in its body"));
        }
    }
    for agent in answer["agents"].as_array().into_iter().flatten() {
        let host = agent["host"].as_str().unwrap_or_default();
        let id = agent["agent_id"].as_str().unwrap_or_default();
        if oracle.records_of(host, id).is_empty() {
            return Err(format!(
                "the agent {host}/{id} is not one Reef has records of"
            ));
        }
    }
    Ok(())
}

/// A snippet's text, in the parts between its `…`, highlight tags out.
fn snippet_parts(snippet: &str) -> Vec<String> {
    let plain = ["<em>", "</em>", "<mark>", "</mark>", "<b>", "</b>"]
        .iter()
        .fold(snippet.to_string(), |text, tag| text.replace(tag, ""));
    plain
        .split('…')
        .map(spaced)
        .map(|part| part.trim_matches('.').trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn in_body(body: &str, parts: &[String]) -> bool {
    let body = spaced(body);
    parts.iter().all(|part| body.contains(part.as_str()))
}

/// Text with every run of white space one space, so a backend that tidies
/// a snippet's line breaks is not counted wrong.
fn spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A word in a record to search for: letters only, long enough to be
/// telling, the first of them.
fn word_in(body: &str) -> Option<String> {
    body.split(|c: char| !c.is_alphabetic())
        .find(|word| word.chars().count() >= 6 && word.is_ascii())
        .map(str::to_lowercase)
}

/// The sampled word in the most of the samples' bodies: one to page through.
fn most_common(samples: &[(Stored, String)]) -> String {
    let count = |word: &str| {
        (samples.iter())
            .filter(|(record, _)| record.body.to_lowercase().contains(word))
            .count()
    };
    (samples.iter())
        .map(|(_, word)| word.clone())
        .max_by_key(|word| count(word))
        .unwrap_or_default()
}

/// The record a hit is, by the oracle, else as the hit says.
fn kind_and_time(hit: &Value, oracle: &dyn Oracle) -> (Option<String>, Option<i64>) {
    let known = hit["record_id"].as_str().and_then(|id| oracle.record(id));
    let kind = hit["kind"].as_str().map(str::to_string);
    let kind = kind.or_else(|| known.as_ref().map(|r| r.kind.clone()));
    let at = (hit["at"].as_str()).and_then(fleet::clock::parse_iso);
    let at = at.or_else(|| known.as_ref().map(|r| r.at_ms));
    (kind, at)
}

async fn filtered(
    target: &Target,
    oracle: &dyn Oracle,
    word: &str,
    sample: &Stored,
) -> Result<(), String> {
    let body = json!({ "q": word, "filters": { "host": sample.host, "kind": sample.kind } });
    for answer in answers(target, &target.search, &body.to_string()).await? {
        for hit in hits(&answer) {
            if hit["host"] != sample.host.as_str() {
                return Err(format!("a hit on {} for host {}", hit["host"], sample.host));
            }
            match kind_and_time(hit, oracle).0 {
                Some(kind) if kind != sample.kind => {
                    return Err(format!("a {kind} for kind {}", sample.kind));
                }
                _ => {}
            }
        }
    }
    let body = json!({ "q": word, "filters": { "host": "no-such-host-zqxj" } });
    for answer in answers(target, &target.search, &body.to_string()).await? {
        if hits(&answer).next().is_some() {
            return Err("hits for a host there is none of".into());
        }
    }
    Ok(())
}

async fn timed(
    target: &Target,
    oracle: &dyn Oracle,
    word: &str,
    sample: &Stored,
) -> Result<(), String> {
    const HOUR: i64 = 3_600_000;
    let (since, until) = (sample.at_ms - HOUR, sample.at_ms + HOUR);
    let body = json!({ "q": word, "filters": {
        "since": fleet::clock::iso_from_millis(since), "until": fleet::clock::iso_from_millis(until) } });
    for answer in answers(target, &target.search, &body.to_string()).await? {
        for hit in hits(&answer) {
            // A second either way, for a backend that keeps times in seconds.
            if let Some(at) = kind_and_time(hit, oracle).1
                && (at < since - 1_000 || at > until + 1_000)
            {
                return Err(format!("a hit at {} is outside the times asked", hit["at"]));
            }
        }
    }
    Ok(())
}

async fn paged(target: &Target, word: &str) -> Result<(), String> {
    const PAGES: usize = 30;
    let mut seen = std::collections::HashSet::new();
    let mut cursors = std::collections::HashSet::new();
    let mut cursor = Value::Null;
    for _ in 0..PAGES {
        let body = json!({ "q": word, "limit": 2, "cursor": cursor });
        let got = answers(target, &target.search, &body.to_string()).await?;
        let last = got.last().cloned().unwrap_or_default();
        let page: Vec<&Value> = hits(&last).collect();
        if page.len() > 2 {
            return Err(format!("{} hits for a limit of 2", page.len()));
        }
        for hit in page {
            let key = match hit["record_id"].as_str() {
                Some(id) => id.to_string(),
                None => format!("{}/{}/{}", hit["host"], hit["agent_id"], hit["snippet"]),
            };
            if !seen.insert(key.clone()) {
                return Err(format!("{key} came again on a later page"));
            }
        }
        match last["next_cursor"].as_str() {
            None => return Ok(()),
            Some(next) if !cursors.insert(next.to_string()) => {
                return Err(format!("the cursor {next:?} came round again"));
            }
            Some(next) => cursor = json!(next),
        }
    }
    // Many pages, none repeated: as far as is worth going.
    Ok(())
}

/// Clients that leave partway, and one that leaves once asked: the service
/// still answers the next. (Whether it stopped the work left is told for an
/// ask, by [`abandoned`]: a search is too quick to tell by.)
async fn hang_up(target: &Target, word: &str) -> Result<(), String> {
    // Over HTTPS too: a request begun and dropped before its answer.
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.extend(target.headers.iter().cloned());
    let body = json!({ "q": word }).to_string();
    let request = http::request(
        &target.url,
        "POST",
        &target.search,
        &headers,
        body.as_bytes(),
    );
    let _ = tokio::time::timeout(Duration::from_millis(20), request).await;
    if !target.url.tls {
        let body = json!({ "q": word }).to_string();
        for (sent, said) in [(body.len() / 2, body.len() + 100), (body.len(), body.len())] {
            let mut stream =
                tokio::net::TcpStream::connect((target.url.host.as_str(), target.url.port))
                    .await
                    .map_err(|err| err.to_string())?;
            let mut head = format!(
                "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
                 Content-Length: {said}\r\n",
                target.search,
                target.url.authority()
            );
            for (name, value) in &target.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stream
                .write_all(&body.as_bytes()[..sent])
                .await
                .map_err(|e| e.to_string())?;
            drop(stream);
        }
    }
    let got = answers(target, &target.search, &json!({ "q": word }).to_string()).await;
    got.map(|_| ()).map_err(|why| format!("afterwards: {why}"))
}

/// The answers to a request that should succeed: a `200`, each well formed.
async fn answers(target: &Target, path: &str, body: &str) -> Result<Vec<Value>, String> {
    let got = post(target, path, body.as_bytes()).await?;
    if got.status != 200 {
        return Err(format!("answered {}", got.status));
    }
    if got.answers.is_empty() {
        return Err("an empty answer".into());
    }
    for answer in &got.answers {
        shape(answer)?;
    }
    Ok(got.answers)
}

async fn post(target: &Target, path: &str, body: &[u8]) -> Result<Got, String> {
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.extend(target.headers.iter().cloned());
    let exchange = async {
        let mut response = http::request(&target.url, "POST", path, &headers, body)
            .await
            .map_err(|err| err.to_string())?;
        let streams = (response.header("content-type").unwrap_or_default()).contains("ndjson");
        let mut answers = Vec::new();
        if !(200..300).contains(&response.status) {
            return Ok(Got {
                status: response.status,
                answers,
            });
        }
        if streams {
            while let Some(line) = response
                .line(super::ANSWER_MAX)
                .await
                .map_err(|e| e.to_string())?
            {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let answer = serde_json::from_slice(&line)
                    .map_err(|err| format!("a line that is not JSON: {err}"))?;
                if answers.len() >= LINES_MAX {
                    return Err(format!("more than {LINES_MAX} lines in one answer"));
                }
                answers.push(answer);
            }
        } else {
            let all = response
                .all(super::ANSWER_MAX)
                .await
                .map_err(|e| e.to_string())?;
            answers.push(serde_json::from_slice(&all).map_err(|err| format!("not JSON: {err}"))?);
        }
        Ok(Got {
            status: response.status,
            answers,
        })
    };
    tokio::time::timeout(Duration::from_secs(150), exchange)
        .await
        .map_err(|_| "no answer in time".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shape_is_checked_field_by_field() {
        assert!(shape(&json!({ "hits": [] })).is_ok());
        assert!(
            shape(
                &json!({ "answer": "a", "agents": [{ "host": "h", "agent_id": "a",
            "reason": "r", "title": "t" }], "hits": [{ "host": "h", "agent_id": "a",
            "record_id": "h/a/e/1", "title": "t", "workspace": "w" }],
            "next_cursor": null, "note": "n" })
            )
            .is_ok()
        );
        for bad in [
            json!([]),
            json!({}),
            json!({ "status": "ok" }),
            json!({ "error": "boom" }),
            json!({ "error": { "code": 500 }, "hits": [] }),
            json!({ "hits": {} }),
            json!({ "hits": [{ "host": "h" }] }),
            json!({ "agents": [{ "agent_id": "a" }] }),
            json!({ "note": 1 }),
            json!({ "hits": [{ "host": "h", "agent_id": "a", "at": 5 }] }),
            json!({ "hits": [{ "host": "h", "agent_id": "a", "title": 123 }] }),
            json!({ "hits": [{ "host": "h", "agent_id": "a", "workspace": {} }] }),
            json!({ "agents": [{ "host": "h", "agent_id": "a", "title": 9 }] }),
        ] {
            assert!(shape(&bad).is_err(), "{bad}");
        }
        let err = shape(&json!({
            "hits": [{ "host": "h", "secret_body": "DO_NOT_LOG_SECRET" }]
        }))
        .unwrap_err();
        assert!(err.contains("secret_body"), "{err}");
        assert!(!err.contains("DO_NOT_LOG_SECRET"), "{err}");
    }
}
