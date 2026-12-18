//! Hosts added and removed from a phone: dialed or closed at once, and
//! saved to the hosts file for the next start.

mod support;

use reef::fake::{self, FakeDaemon};
use serde_json::{Value, json};
use support::*;

async fn act(phone: &mut Phone, action: Value) -> Value {
    let mut message = action;
    message["type"] = json!("action");
    let req = phone.ask(message).await;
    phone
        .until("the action's answer", |p| p.results.contains_key(&req))
        .await;
    phone.results[&req].clone()
}

fn names(phone: &Phone) -> Vec<String> {
    phone
        .hosts
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| h["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn saved(path: &std::path::Path) -> Vec<Value> {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_added_from_a_phone_connects_and_is_saved_and_one_removed_goes() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    let b = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&b, "b");
    let dir = std::env::temp_dir().join(format!("reef-hosts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.json");
    let addr = reef_with_hosts_file(&[("example-a", &a)], file.clone()).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("host a's agents", |p| p.keys("all").len() == 5)
        .await;

    let answer = act(
        &mut phone,
        json!({"action": "host_add", "name": "example-b", "endpoint": b.endpoint()}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    phone
        .until("host b online", |p| {
            p.hosts
                .as_array()
                .into_iter()
                .flatten()
                .any(|h| h["name"] == "example-b" && h["state"] == "online")
        })
        .await;
    phone
        .until("both hosts' agents", |p| p.keys("all").len() == 10)
        .await;
    let file_hosts = saved(&file);
    assert_eq!(file_hosts.len(), 2);
    assert_eq!(file_hosts[1]["name"], "example-b");
    assert_eq!(file_hosts[1]["endpoint"], json!(b.endpoint()));

    // A name in use, or no address, is refused and nothing is saved.
    for bad in [
        json!({"action": "host_add", "name": "EXAMPLE-B", "endpoint": "10.0.0.9"}),
        json!({"action": "host_add", "name": "example-c", "endpoint": " "}),
        json!({"action": "host_remove", "name": "nowhere"}),
    ] {
        let answer = act(&mut phone, bad).await;
        assert_eq!(answer["ok"], false, "{answer}");
    }
    assert_eq!(saved(&file).len(), 2);

    let answer = act(
        &mut phone,
        json!({"action": "host_remove", "name": "example-a"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    phone
        .until("host a gone", |p| names(p) == ["example-b"])
        .await;
    phone
        .until("only host b's agents", |p| p.keys("all").len() == 5)
        .await;
    assert_eq!(saved(&file).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_without_a_port_gets_the_daemons() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    let dir = std::env::temp_dir().join(format!("reef-port-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.json");
    let addr = reef_with_hosts_file(&[("example-a", &a)], file.clone()).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    let answer = act(
        &mut phone,
        json!({"action": "host_add", "name": "example-z", "endpoint": "192.0.2.7"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(saved(&file)[1]["endpoint"], "192.0.2.7:6767");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_address_is_kept_as_given_and_a_malformed_one_refused() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    let dir = std::env::temp_dir().join(format!("reef-ssh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.json");
    let addr = reef_with_hosts_file(&[("example-a", &a)], file.clone()).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    let answer = act(
        &mut phone,
        json!({"action": "host_add", "name": "example-ssh", "endpoint": "ssh://dev@example-ssh.invalid"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(saved(&file)[1]["endpoint"], "ssh://dev@example-ssh.invalid");
    let answer = act(
        &mut phone,
        json!({"action": "host_add", "name": "example-bad", "endpoint": "ssh://dev:secret@box"}),
    )
    .await;
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(saved(&file).len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn http_json(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (String, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http response head");
    let head = String::from_utf8_lossy(&response[..end]).into_owned();
    let json = serde_json::from_slice(&response[end + 4..]).unwrap_or(Value::Null);
    (head, json)
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_api_hosts_can_add_update_pause_resume_and_remove() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    let b = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&b, "b");
    let c = FakeDaemon::start("srv_c").await.unwrap();
    fake::seed(&c, "c");
    let dir = std::env::temp_dir().join(format!("reef-api-hosts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("hosts.json");
    let addr = reef_with_hosts_file(&[("example-a", &a)], file.clone()).await;
    let bearer = format!("Bearer {TOKEN}");
    let auth = [("Authorization", bearer.as_str())];

    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("host a's agents", |p| p.keys("all").len() == 5)
        .await;

    // Unauthorized and cross-origin POSTs are refused before reading/mutating.
    let (head, _) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &[],
        Some(&json!({"op": "add", "name": "nope", "endpoint": b.endpoint()})),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &[
            ("Authorization", bearer.as_str()),
            ("Origin", "http://evil.example"),
        ],
        Some(&json!({"op": "add", "name": "nope", "endpoint": b.endpoint()})),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");

    // Add host b with a password.
    let (head, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "add",
            "name": "example-b",
            "endpoint": b.endpoint(),
            "password": "secret"
        })),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(body["hosts"][1]["password"], true);
    phone
        .until("both hosts' agents", |p| p.keys("all").len() == 10)
        .await;
    assert_eq!(saved(&file)[1]["password"], "secret");

    // Pause host b: stays in hosts.json with disabled=true and its password,
    // disconnects from Reef, and disappears from Skiff's live fleet.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({"op": "update", "name": "example-b", "disabled": true})),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"][1]["disabled"], true);
    assert_eq!(body["hosts"][1]["password"], true);
    phone
        .until("only host a's agents while b paused", |p| {
            p.keys("all").len() == 5
        })
        .await;
    let on_disk = saved(&file);
    assert_eq!(on_disk[1]["disabled"], true);
    assert_eq!(on_disk[1]["password"], "secret");

    // Relay refuses a paused host.
    let (head, _) = http_json(
        addr,
        "GET",
        "/daemon/example-b/ws",
        &[
            ("Authorization", bearer.as_str()),
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
        None,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");

    // Sending the same endpoint again without a password keeps the saved password.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "update",
            "name": "example-b",
            "endpoint": b.endpoint(),
            "disabled": false
        })),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert!(body["hosts"][1].get("disabled").is_none());
    assert_eq!(body["hosts"][1]["endpoint"], b.endpoint());
    assert_eq!(body["hosts"][1]["password"], true);
    phone
        .until("resumed host brings b's agents", |p| {
            p.keys("all").len() == 10
        })
        .await;
    let on_disk = saved(&file);
    assert!(on_disk[1].get("disabled").is_none());
    assert_eq!(on_disk[1]["endpoint"], b.endpoint());
    assert_eq!(on_disk[1]["password"], "secret");

    // Changing the endpoint with a new password in the same request uses the new password.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "update",
            "name": "example-b",
            "endpoint": c.endpoint(),
            "password": "next-secret"
        })),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"][1]["endpoint"], c.endpoint());
    assert_eq!(body["hosts"][1]["password"], true);
    let on_disk = saved(&file);
    assert_eq!(on_disk[1]["endpoint"], c.endpoint());
    assert_eq!(on_disk[1]["password"], "next-secret");

    // Changing the endpoint without a new password clears the saved password
    // so Reef never sends it to the new address.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "update",
            "name": "example-b",
            "endpoint": b.endpoint()
        })),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"][1]["endpoint"], b.endpoint());
    assert_eq!(body["hosts"][1]["password"], false);
    assert!(saved(&file)[1].get("password").is_none());

    // Set a password on the same endpoint, then clear it explicitly.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "update",
            "name": "example-b",
            "endpoint": b.endpoint(),
            "password": "temp-secret"
        })),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"][1]["password"], true);
    assert_eq!(saved(&file)[1]["password"], "temp-secret");

    // Clear password explicitly.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({
            "op": "update",
            "name": "example-b",
            "clear_password": true
        })),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"][1]["password"], false);
    assert!(saved(&file)[1].get("password").is_none());

    // Remove host b.
    let (_, body) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({"op": "remove", "name": "example-b"})),
    )
    .await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["hosts"].as_array().unwrap().len(), 1);
    phone
        .until("back to host a's agents", |p| p.keys("all").len() == 5)
        .await;
    assert_eq!(saved(&file).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_host_at_start_is_not_dialed_until_enabled() {
    let a = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&a, "a");
    let b = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&b, "b");
    let b_endpoint = b.endpoint();
    let addr = reef_configured(&[("example-a", &a)], |config| {
        config.hosts.push(fleet::HostConfig {
            id: reef::config::host_id("example-b"),
            name: "example-b".into(),
            endpoint: Some(b_endpoint),
            password: None,
            disabled: true,
        });
    })
    .await;
    let bearer = format!("Bearer {TOKEN}");
    let auth = [("Authorization", bearer.as_str())];

    let (_, listed) = http_json(addr, "GET", "/api/hosts", &auth, None).await;
    assert_eq!(listed["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(listed["hosts"][1]["name"], "example-b");
    assert_eq!(listed["hosts"][1]["disabled"], true);

    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "all", "view": "agents", "limit": 50}))
        .await;
    phone
        .until("only enabled host's agents", |p| p.keys("all").len() == 5)
        .await;
    assert_eq!(names(&phone), ["example-a"]);

    let (_, resumed) = http_json(
        addr,
        "POST",
        "/api/hosts",
        &auth,
        Some(&json!({"op": "update", "name": "example-b", "disabled": false})),
    )
    .await;
    assert_eq!(resumed["ok"], true, "{resumed}");
    phone
        .until("host b connects once enabled", |p| {
            p.keys("all").len() == 10
        })
        .await;
}
