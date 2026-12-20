//! Reef mode: with `reef.json` in the data dir, the desktop takes its hosts
//! from a Reef (`GET /api/hosts`) instead of its own `hosts.json`, keeps
//! following that list, and reaches every host's daemon through Reef:
//! `ws://<reef>/daemon/<id>/ws` (`wss://` for an `https://` Reef) with the
//! device token, Reef reaching the
//! daemon with its own address, ssh and password for it, as it does for
//! Skiff. Nothing is connected to directly, and nothing in `reef.json`
//! changes a host. A Reef from before 0.2.1, which daemons cannot be reached
//! through, is refused, saying why.
//!
//! Reef keeps the fleet's labels too (`/api/labels`); in reef mode they
//! belong to agents ([`fleet::labels`]), and Lanes places agents by them.

use std::collections::HashMap;
use std::time::Duration;

use fleet::labels::Catalog;
use fleet::{HostConfig, HostId};
use http_lines::{Service, Url, encode};
use paseo_client::LinkHealth;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `reef.json`: which Reef. A field it does not know (`direct` and
/// `overrides`, which 0.3.0 dropped, say) makes it unreadable, so it is
/// fixed rather than half-followed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReefLink {
    /// Where Reef is, such as `http://192.0.2.10:6798`, or encrypted
    /// `https://192.0.2.10:6798?pin=sha256-…`, with the pin `reef --pin` prints.
    pub url: String,
    /// A device token, unless Reef runs `--open`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// How often the list is asked for again.
pub const EVERY: Duration = Duration::from_secs(30);

/// The most an answer of Reef's `/api` may be.
const ANSWER_MAX: usize = 10 * 1024 * 1024;

impl ReefLink {
    pub(super) fn parsed(&self) -> Result<Url, String> {
        let url = Url::parse(self.url.trim()).map_err(|error| format!("Reef's address {error}"))?;
        Ok(url.strict())
    }

    /// What Reef serves at `path`, with the device token.
    pub fn service(&self, path: &str) -> Result<Service, String> {
        let mut url = self.parsed()?;
        url.path.push_str(path);
        Ok(Service::new(url, self.token.clone()))
    }

    /// The WebSocket address of `path` at this Reef, in two parts: up to
    /// `path`, and the pin after it, if Reef has one.
    fn socket(&self) -> Result<(String, String), String> {
        let url = self.parsed()?;
        let scheme = if url.tls { "wss" } else { "ws" };
        let pin = (url.pin).map_or_else(String::new, |pin| format!("?pin={pin}"));
        Ok((format!("{scheme}://{}{}", url.authority(), url.path), pin))
    }

    /// Whether `endpoint` is this Reef's, a daemon through its pass-through:
    /// it is opened with the device token.
    pub fn passes(&self, endpoint: &str) -> bool {
        self.socket().is_ok_and(|(base, pin)| {
            (endpoint.strip_suffix(&pin))
                .is_some_and(|endpoint| endpoint.starts_with(&format!("{base}/")))
        })
    }

    /// The hosts in Reef's answer to `/api/hosts`, each reached through
    /// Reef's pass-through (`relay`). A Reef without one is refused, saying
    /// why.
    pub fn hosts(&self, answer: &Value) -> Result<Vec<HostConfig>, String> {
        let list = answer["hosts"].as_array().ok_or("Reef sent no host list")?;
        let (base, pin) = self.socket()?;
        let relay = answer["relay"].as_str().ok_or_else(|| {
            format!(
                "Reef at {} does not pass daemons through (it is older than 0.2.1): upgrade it",
                self.url
            )
        })?;
        let mut hosts = Vec::new();
        for entry in list {
            if entry["disabled"].as_bool() == Some(true) {
                continue;
            }
            let (Some(id), Some(name)) = (entry["id"].as_str(), entry["name"].as_str()) else {
                continue;
            };
            hosts.push(HostConfig {
                id: HostId::new(id),
                name: name.to_string(),
                endpoint: Some(format!("{base}{relay}{}/ws{pin}", encode(id))),
                // Reef adds the daemon's password; the desktop sends its token.
                password: None,
                disabled: false,
            });
        }
        Ok(hosts)
    }

    /// Every host in Reef's `/api/hosts` answer, including paused ones, with
    /// the upstream address Reef dials.
    pub fn reef_hosts(&self, answer: &Value) -> Vec<ReefHost> {
        answer["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let (Some(id), Some(name)) = (entry["id"].as_str(), entry["name"].as_str()) else {
                    return None;
                };
                Some(ReefHost {
                    id: HostId::new(id),
                    name: name.to_string(),
                    endpoint: entry["endpoint"].as_str().map(str::to_string),
                    has_password: entry["password"].as_bool().unwrap_or(false),
                    disabled: entry["disabled"].as_bool().unwrap_or(false),
                })
            })
            .collect()
    }
}

/// One host as Reef keeps it in `hosts.json`, including paused hosts that
/// Reef does not connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReefHost {
    pub id: HostId,
    pub name: String,
    /// The address Reef dials, not the relay URL.
    pub endpoint: Option<String>,
    pub has_password: bool,
    pub disabled: bool,
}

/// Active relay hosts, Reef's full configured host list, and link health.
#[derive(Debug)]
pub struct HostList {
    pub hosts: Vec<HostConfig>,
    pub reef_hosts: Vec<ReefHost>,
    pub links: HashMap<HostId, LinkHealth>,
}

/// Hosts, the link health Reef reported for them, and the label catalog.
pub struct Fetched {
    pub hosts: Vec<HostConfig>,
    pub reef_hosts: Vec<ReefHost>,
    pub links: HashMap<HostId, LinkHealth>,
    pub labels: Catalog,
}

impl ReefLink {
    /// Asks Reef for its hosts and its label catalog. Blocks; call off the
    /// UI thread. Link health rides along on each host when Reef sends it.
    pub fn fetch(&self) -> Result<Fetched, String> {
        let answer = self.call("hosts", None)?;
        let hosts = self.hosts(&answer)?;
        let reef_hosts = self.reef_hosts(&answer);
        let links = host_links(&answer);
        let labels = catalog(&self.call("labels", None)?)?;
        Ok(Fetched {
            hosts,
            reef_hosts,
            links,
            labels,
        })
    }

    /// Adds, updates or removes a host at Reef (`POST /api/hosts`), and
    /// answers the updated host list and link health. Blocks.
    pub fn edit_hosts(&self, edit: &Value) -> Result<HostList, String> {
        let (status, text) = self.call_raw("hosts", Some(edit))?;
        if status == 404 {
            return Err("This Reef is too old to edit hosts from here: upgrade it".into());
        }
        if !(200..300).contains(&status) {
            return Err(format!("Reef at {} answered {status}", self.url));
        }
        let answer: Value =
            serde_json::from_str(&text).map_err(|error| format!("Reef's hosts: {error}"))?;
        if answer["ok"] != true {
            let error = answer["error"]
                .as_str()
                .unwrap_or("Reef refused the host change");
            return Err(error.to_string());
        }
        let hosts = self.hosts(&answer)?;
        let reef_hosts = self.reef_hosts(&answer);
        let links = host_links(&answer);
        Ok(HostList {
            hosts,
            reef_hosts,
            links,
        })
    }

    /// Makes a label at Reef (`{"op": "create", "name"}`, Reef picking its
    /// colour) or changes one, and answers the catalog after it. Blocks.
    pub fn edit_labels(&self, edit: &Value) -> Result<(Value, Catalog), String> {
        let answer = self.call("labels", Some(edit))?;
        if answer["ok"] != true {
            let error = answer["error"]
                .as_str()
                .unwrap_or("Reef refused the label change");
            return Err(error.to_string());
        }
        let labels = catalog(&answer)?;
        Ok((answer, labels))
    }

    /// Reef's own settings (`/api/settings`), after `edit` if one is given,
    /// such as `{"agent_routing": true}`. Blocks.
    pub fn settings(&self, edit: Option<&Value>) -> Result<Value, String> {
        self.call("settings", edit)
    }

    /// What an agent no host lists any more was called, by its id or the
    /// start of it; none for one Reef has no record of. Blocks.
    pub fn recorded_name(&self, key: &str) -> Result<Option<String>, String> {
        let path = format!("agents/{}", encode(key));
        match self.call_raw(&path, None)? {
            (404, _) => Ok(None),
            (200, text) => {
                let found: Value = serde_json::from_str(&text)
                    .map_err(|error| format!("Reef's {path}: {error}"))?;
                Ok(found["title"].as_str().map(str::to_string))
            }
            (status, _) => Err(format!("Reef at {} answered {status}", self.url)),
        }
    }

    /// What an extension of Reef's called `name` answers
    /// (`/api/extensions/<name>`), after `edit` if one is given. Blocks.
    pub fn extension(&self, name: &str, edit: Option<&Value>) -> Result<Value, String> {
        self.call(&format!("extensions/{name}"), edit)
    }

    fn call_raw(&self, path: &str, body: Option<&Value>) -> Result<(u16, String), String> {
        let body = body.map(Value::to_string);
        self.service("")?
            .call(
                &format!("/api/{path}"),
                body.as_deref(),
                Duration::from_secs(8),
                ANSWER_MAX,
            )
            .map_err(|error| format!("Reef at {}: {error}", self.url))
    }

    /// `GET /api/<path>`, or a POST of `body`, as JSON. The token goes in an
    /// `Authorization: Bearer` header, where a log of requests does not keep
    /// it.
    fn call(&self, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let (status, text) = self.call_raw(path, body)?;
        if !(200..300).contains(&status) {
            return Err(format!("Reef at {} answered {status}", self.url));
        }
        serde_json::from_str(&text).map_err(|error| format!("Reef's {path}: {error}"))
    }
}

/// Link health on each host in an `/api/hosts` answer, by id. A host
/// without one, or one this desktop cannot read, is left out.
fn host_links(answer: &Value) -> HashMap<HostId, LinkHealth> {
    let mut links = HashMap::new();
    for entry in answer["hosts"].as_array().into_iter().flatten() {
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        let Some(link) = entry.get("link") else {
            continue;
        };
        if let Ok(health) = serde_json::from_value::<LinkHealth>(link.clone()) {
            links.insert(HostId::new(id), health);
        }
    }
    links
}

/// The catalog in an `/api/labels` answer.
fn catalog(answer: &Value) -> Result<Catalog, String> {
    serde_json::from_value(answer["catalog"].clone())
        .map_err(|error| format!("Reef's labels: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link(url: &str) -> ReefLink {
        ReefLink {
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn every_host_is_reached_through_reef() {
        let answer = json!({"reef": "0.2.1", "relay": "/daemon/", "hosts": [
            {"id": "devbox", "name": "devbox", "endpoint": "192.0.2.20:6767", "password": true},
            {"id": "build box", "name": "build box", "endpoint": "ssh://dev@buildbox", "password": false},
            {"id": "reefbox", "name": "reefbox", "endpoint": "127.0.0.1:6767", "password": false},
        ]});
        let reef = link("http://192.0.2.10:6798/");
        let endpoints: Vec<(String, Option<String>)> = (reef.hosts(&answer).unwrap().into_iter())
            .map(|h| (h.endpoint.unwrap(), h.password))
            .collect();
        assert_eq!(
            endpoints,
            [
                // Its password is Reef's to add, not this desktop's.
                ("ws://192.0.2.10:6798/daemon/devbox/ws".into(), None),
                ("ws://192.0.2.10:6798/daemon/build%20box/ws".into(), None),
                ("ws://192.0.2.10:6798/daemon/reefbox/ws".into(), None),
            ]
        );
        assert!(reef.passes("ws://192.0.2.10:6798/daemon/devbox/ws"));
        assert!(!reef.passes("192.0.2.20:6767"));
        assert!(!reef.passes("ws://192.0.2.10:67980/daemon/devbox/ws"));

        // A Reef that passes no daemons through is refused.
        let mut old = answer.clone();
        old.as_object_mut().unwrap().remove("relay");
        let refused = reef.hosts(&old).unwrap_err();
        assert!(refused.contains("older than 0.2.1"), "{refused}");
        assert!(reef.hosts(&json!({})).is_err());
    }

    #[test]
    fn an_encrypted_reef_is_reached_over_tls_for_everything_and_by_its_pin() {
        let answer = json!({"relay": "/daemon/", "hosts": [{"id": "devbox", "name": "devbox"}]});
        let pin = format!("?pin=sha256-{}", "ab".repeat(32));
        for slash in ["", "/"] {
            let reef = link(&format!("https://192.0.2.10:6798{slash}{pin}"));
            let endpoint = reef.hosts(&answer).unwrap()[0].endpoint.clone().unwrap();
            assert_eq!(
                endpoint,
                format!("wss://192.0.2.10:6798/daemon/devbox/ws{pin}")
            );
            assert!(reef.passes(&endpoint), "so it is sent the token");
            let target = paseo_client::tls::Target::parse(&endpoint)
                .unwrap()
                .unwrap();
            assert!(target.pin.is_some());
            // The token goes to this Reef over TLS, and nowhere else.
            let other = format!("?pin=sha256-{}", "cd".repeat(32));
            for elsewhere in [
                endpoint.replace(&pin, &other),
                endpoint.replace(&pin, ""),
                endpoint.replace("wss://", "ws://"),
                endpoint.replace("192.0.2.10", "192.0.2.11"),
            ] {
                assert!(!reef.passes(&elsewhere), "{elsewhere}");
            }
        }
        // One without a pin, behind a proxy the web's authorities vouch for.
        let reef = link("https://reef.example");
        let hosts = reef.hosts(&answer).unwrap();
        assert_eq!(
            hosts[0].endpoint.as_deref(),
            Some("wss://reef.example/daemon/devbox/ws")
        );
        // Under a path of the proxy's, as the calls are.
        let reef = link("https://proxy.example/reef/");
        let hosts = reef.hosts(&answer).unwrap();
        let endpoint = hosts[0].endpoint.as_deref().unwrap();
        assert_eq!(endpoint, "wss://proxy.example/reef/daemon/devbox/ws");
        assert!(reef.passes(endpoint));
        assert!(!reef.passes("wss://proxy.example/daemon/devbox/ws"));
        // A pin that nothing would check is refused before anything is sent.
        let plain = link(&format!("http://192.0.2.10:6798{pin}"));
        let refused = plain.call("hosts", None).unwrap_err();
        assert!(refused.contains("https://"), "{refused}");
    }

    #[test]
    fn a_reef_json_from_before_0_3_0_does_not_read() {
        let old = r#"{"url": "http://192.0.2.10:6798", "direct": true,
                      "overrides": {"devbox": {"endpoint": "192.0.2.20:6767"}}}"#;
        assert!(serde_json::from_str::<ReefLink>(old).is_err());
        let now: ReefLink = serde_json::from_str(r#"{"url": "http://192.0.2.10:6798"}"#).unwrap();
        assert_eq!(now.url, "http://192.0.2.10:6798");
    }

    /// What a test Reef was sent: each request's line and headers (lower
    /// case), and body.
    type Seen = std::sync::Arc<std::sync::Mutex<Vec<(Vec<String>, String)>>>;

    /// A Reef for a test, on its own thread: each request it is sent is
    /// kept, and answered by `answer` from what the line and headers said.
    fn reef_that(
        answer: impl Fn(&[String]) -> (u16, &'static str) + Send + 'static,
    ) -> (String, Seen) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body_at) = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        let length = (head.lines())
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break (head, end + 4);
                        }
                    }
                    if n == 0 {
                        break (String::new(), request.len());
                    }
                };
                let lines: Vec<String> = head.lines().map(str::to_string).collect();
                let (status, body) = answer(&lines);
                let text = String::from_utf8_lossy(&request[body_at..]).to_string();
                kept.lock().unwrap().push((lines, text));
                let reply = format!(
                    "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (url, seen)
    }

    const HOSTS: &str = r#"{"reef": "0.2.1", "relay": "/daemon/", "hosts": [{"id": "box", "name": "box", "endpoint": "192.0.2.20:6767"}]}"#;
    const LABELS: &str = r#"{"ok": true, "revision": 1, "catalog": {"revision": 1, "labels": []}}"#;

    #[test]
    fn the_token_goes_in_a_header_and_never_in_the_address() {
        let (url, seen) = reef_that(|lines| {
            let right = lines.contains(&"authorization: bearer tok+/=".to_string());
            match (lines[0].as_str(), right) {
                ("get /api/hosts http/1.1", true) => (200, HOSTS),
                ("get /api/labels http/1.1", true) => (200, LABELS),
                ("post /api/labels http/1.1", true) => (200, LABELS),
                _ => (401, "Unauthorized"),
            }
        });
        let reef = ReefLink {
            url: format!("{url}/"),
            token: Some("tok+/=".into()),
        };
        let fetched = reef.fetch().expect("both asked for, with the header");
        let (hosts, links, labels) = (fetched.hosts, fetched.links, fetched.labels);
        assert!(links.is_empty(), "this fixture sends no link health");
        assert_eq!(
            hosts[0].endpoint.as_deref(),
            Some(format!("{}/daemon/box/ws", url.replacen("http://", "ws://", 1)).as_str()),
            "through Reef"
        );
        assert_eq!(labels.revision, 1);
        let edited = reef.edit_labels(&json!({"op": "create", "name": "urgent"}));
        assert!(edited.is_ok(), "{edited:?}");

        let seen = seen.lock().unwrap();
        let lines: Vec<&str> = seen.iter().map(|(head, _)| head[0].as_str()).collect();
        // One request each, none in the query: the first answer was taken.
        assert_eq!(
            lines,
            [
                "get /api/hosts http/1.1",
                "get /api/labels http/1.1",
                "post /api/labels http/1.1"
            ]
        );
        assert!(seen.iter().all(|(head, _)| !head[0].contains("t=")));
        assert!(seen[2].1.contains(r#""op":"create""#), "{}", seen[2].1);
    }

    #[test]
    fn the_token_goes_only_in_the_header_and_a_refusal_is_said() {
        let (url, seen) = reef_that(|lines| {
            if lines.iter().any(|l| l == "authorization: bearer tok+/=") {
                (200, HOSTS)
            } else {
                (401, "Unauthorized")
            }
        });
        let reef = ReefLink {
            url: url.clone(),
            token: Some("tok+/=".into()),
        };
        let answer = reef.call("hosts", None).expect("read with the header");
        assert_eq!(answer["reef"], "0.2.1");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "one request");
            assert!(!seen[0].0[0].contains("?t="), "never in the URL");
        }
        // A wrong token is told so, once.
        let wrong = ReefLink {
            token: Some("nope".into()),
            ..reef.clone()
        };
        let refused = wrong.call("hosts", None).unwrap_err();
        assert!(refused.contains("401"), "{refused}");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_reef_that_is_open_is_asked_with_no_token_at_all() {
        let (url, seen) = reef_that(|_| (200, HOSTS));
        let reef = ReefLink {
            url,
            ..Default::default()
        };
        assert!(reef.call("hosts", None).is_ok());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0[0], "get /api/hosts http/1.1");
        assert!(
            !seen[0]
                .0
                .iter()
                .any(|line| line.starts_with("authorization"))
        );
        // Another status is an error that says which.
        let (url, _) = reef_that(|_| (500, "oops"));
        let broken = ReefLink {
            url,
            ..Default::default()
        };
        assert!(broken.call("hosts", None).unwrap_err().contains("500"));
    }

    #[test]
    fn disabled_hosts_are_kept_for_the_hosts_pane_and_skipped_for_relay() {
        let answer = json!({"reef": "0.3.1", "relay": "/daemon/", "hosts": [
            {"id": "devbox", "name": "devbox", "endpoint": "192.0.2.20:6767", "password": true},
            {"id": "sleepy", "name": "sleepy", "endpoint": "ssh://dev@sleepy", "password": false, "disabled": true},
        ]});
        let reef = link("http://192.0.2.10:6798");
        let active = reef.hosts(&answer).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name, "devbox");
        let all = reef.reef_hosts(&answer);
        assert_eq!(all.len(), 2);
        assert!(!all[0].disabled);
        assert!(all[0].has_password);
        assert_eq!(all[0].endpoint.as_deref(), Some("192.0.2.20:6767"));
        assert!(all[1].disabled);
        assert!(!all[1].has_password);
        assert_eq!(all[1].endpoint.as_deref(), Some("ssh://dev@sleepy"));
    }

    #[test]
    fn edit_hosts_posts_with_header_and_surfaces_reef_errors() {
        let (url, seen) = reef_that(|lines| {
            let right = lines.contains(&"authorization: bearer tok+/=".to_string());
            match (lines[0].as_str(), right) {
                ("post /api/hosts http/1.1", true) => (
                    200,
                    r#"{"ok": true, "reef": "0.3.1", "relay": "/daemon/", "hosts": [{"id": "box", "name": "box", "endpoint": "192.0.2.20:6767", "disabled": true}]}"#,
                ),
                _ => (401, "Unauthorized"),
            }
        });
        let reef = ReefLink {
            url,
            token: Some("tok+/=".into()),
        };
        let updated = reef
            .edit_hosts(&json!({"op": "update", "name": "box", "disabled": true}))
            .unwrap();
        assert!(updated.hosts.is_empty(), "paused host is not relayed");
        assert_eq!(updated.reef_hosts.len(), 1);
        assert!(updated.reef_hosts[0].disabled);
        assert!(seen.lock().unwrap()[0].1.contains(r#""op":"update""#));

        let (url, _) = reef_that(|_| (404, "Not found"));
        let old = ReefLink {
            url,
            ..Default::default()
        };
        assert!(
            old.edit_hosts(&json!({"op": "remove", "name": "box"}))
                .unwrap_err()
                .contains("too old")
        );

        let (url, _) = reef_that(|_| {
            (
                200,
                r#"{"ok": false, "error": "A host has that name already", "reef": "0.3.1", "relay": "/daemon/", "hosts": []}"#,
            )
        });
        let dup = ReefLink {
            url,
            ..Default::default()
        };
        assert_eq!(
            dup.edit_hosts(&json!({"op": "add", "name": "box", "endpoint": "192.0.2.20"}))
                .unwrap_err(),
            "A host has that name already"
        );
    }
}
