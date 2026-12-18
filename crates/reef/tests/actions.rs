//! The phone's actions, end to end: each sends exactly the daemon request
//! it should, in the format crusteo and the Paseo app send, and nothing
//! else.

mod support;

use reef::fake::{self, FakeDaemon};
use serde_json::{Value, json};
use support::*;

/// A seeded daemon, a Reef on it, and a phone that has seen the fleet.
async fn fleet() -> (FakeDaemon, Phone) {
    let (daemon, phone, _) = fleet_at().await;
    (daemon, phone)
}

/// [`fleet`], and where Reef listens.
async fn fleet_at() -> (FakeDaemon, Phone, std::net::SocketAddr) {
    let daemon = FakeDaemon::start("srv_a").await.unwrap();
    fake::seed(&daemon, "a");
    let addr = reef_with(&[("example-a", &daemon)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "ny", "view": "needs_you"}))
        .await;
    phone.until("the fleet", |p| p.keys("ny").len() == 3).await;
    (daemon, phone, addr)
}

/// Sends an action and waits for its answer.
async fn act(phone: &mut Phone, action: Value) -> Value {
    let mut message = action;
    message["type"] = json!("action");
    let req = phone.ask(message).await;
    phone
        .until("the action's answer", |p| p.results.contains_key(&req))
        .await;
    phone.results[&req].clone()
}

/// The requests the daemon got that are not reads, by type.
fn writes(daemon: &FakeDaemon) -> Vec<String> {
    daemon
        .requests()
        .into_iter()
        .filter(|r| !reef::upstream::READ_REQUESTS.contains(&r.as_str()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn allowing_a_permission_sends_one_permission_response() {
    let (daemon, mut phone) = fleet().await;
    let answer = act(
        &mut phone,
        json!({"action": "permission", "host": "example-a", "agent": "agt_a_perm",
               "ask": "perm_a_s", "decision": "allow"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["agent_permission_response"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["agentId"], "agt_a_perm");
    assert_eq!(sent["requestId"], "perm_a_s");
    assert_eq!(
        sent["response"],
        json!({"behavior": "allow", "selectedActionId": "accept"})
    );
    phone
        .until("the agent to leave needs-you", |p| {
            !p.keys("ny").contains(&"example-a/agt_a_perm".to_string())
        })
        .await;

    // The same ask again is no longer pending: refused at Reef.
    let again = act(
        &mut phone,
        json!({"action": "permission", "host": "example-a", "agent": "agt_a_perm",
               "ask": "perm_a_s", "decision": "deny"}),
    )
    .await;
    assert_eq!(again["ok"], false);
    assert_eq!(again["error"]["code"], "not_found");
    assert_eq!(writes(&daemon).len(), 1);
    assert!(daemon.refused().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn denying_a_permission_says_so_as_the_paseo_app_does() {
    let (daemon, mut phone) = fleet().await;
    let answer = act(
        &mut phone,
        json!({"action": "permission", "host": "example-a", "agent": "agt_a_perm",
               "ask": "perm_a_s", "decision": "deny"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(
        daemon.writes()[0]["response"],
        json!({"behavior": "deny", "selectedActionId": "reject", "message": "Denied by user"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_cancels_the_turn_and_is_no_news() {
    let (daemon, mut phone) = fleet().await;
    let answer = act(
        &mut phone,
        json!({"action": "stop", "host": "example-a", "agent": "agt_a_run"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["cancel_agent_request"]);
    assert_eq!(
        daemon.writes()[0],
        json!({"type": "cancel_agent_request", "agentId": "agt_a_run",
               "requestId": daemon.writes()[0]["requestId"]})
    );
    phone
        .send(json!({"type": "subscribe", "id": "busy", "view": "agents", "filter": {"states": ["running"]}}))
        .await;
    phone
        .until("the agent to stop", |p| {
            p.views.get("busy").is_some_and(|v| v.parts.is_empty())
        })
        .await;
    // The phone stopped it: no notification that its turn ended.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    phone.send(json!({"type": "ping", "t": 1})).await;
    phone.until("the pong", |p| p.pongs > 0).await;
    assert!(phone.notifications.is_empty(), "{:?}", phone.notifications);
}

/// Opens an agent's conversation and waits for it to load.
async fn open(phone: &mut Phone, agent: &str) {
    phone
        .send(
            json!({"type": "subscribe", "id": "c", "view": "conversation",
                     "host": "example-a", "agent": agent}),
        )
        .await;
    phone
        .until("the conversation", |p| {
            p.views
                .get("c")
                .is_some_and(|v| v.fields["loading"] == false)
        })
        .await;
}

fn queued(phone: &Phone) -> Vec<String> {
    phone.view("c").fields["queued"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap().to_string())
        .collect()
}

fn user_texts(phone: &Phone) -> Vec<String> {
    phone
        .view("c")
        .parts
        .iter()
        .flat_map(|t| t["items"].as_array().unwrap().clone())
        .filter(|i| i["kind"] == "user")
        .map(|i| i["text"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_an_idle_agent_goes_at_once() {
    let (daemon, mut phone) = fleet().await;
    open(&mut phone, "agt_a_orch").await;
    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_orch",
               "text": "Do the refunds next.", "message_id": "msg-1"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["sent"], true);
    assert_eq!(writes(&daemon), ["send_agent_message_request"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["agentId"], "agt_a_orch");
    assert_eq!(sent["text"], "Do the refunds next.");
    assert_eq!(sent["messageId"], "msg-1");
    assert!(sent.get("activeTurnBehavior").is_none());
    phone
        .until("the message in the conversation", |p| {
            user_texts(p).last().map(String::as_str) == Some("Do the refunds next.")
        })
        .await;
}

/// Paseo 0.19: a phone moves a chat to another provider with its next
/// message. A host that cannot switch is refused before anything is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_carries_its_message_to_a_host_that_can_switch() {
    let switch = json!({"action": "switch_provider", "host": "example-a",
                        "agent": "agt_a_orch", "provider": "codex", "model": "gpt-6",
                        "text": "Carry on from here.", "message_id": "msg-s1"});
    let (daemon, mut phone) = fleet().await;
    let refused = act(&mut phone, switch.clone()).await;
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(writes(&daemon).is_empty(), "{:?}", writes(&daemon));

    let daemon = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&daemon, "a");
    daemon.set_provider_switching(true);
    let addr = reef_with(&[("example-a", &daemon)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "ny", "view": "needs_you"}))
        .await;
    phone.until("the fleet", |p| p.keys("ny").len() == 3).await;
    let answer = act(&mut phone, switch).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["agent.provider.switch.request"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["agentId"], "agt_a_orch");
    assert_eq!(sent["provider"], "codex");
    assert_eq!(sent["model"], "gpt-6");
    assert_eq!(sent["text"], "Carry on from here.");
    assert_eq!(sent["messageId"], "msg-s1");
    // An idle agent switches now; only a running one would wait.
    assert!(sent.get("activeTurnBehavior").is_none(), "{sent}");
}

#[tokio::test(flavor = "multi_thread")]
async fn images_go_with_a_message_or_alone_in_the_daemons_format() {
    let (daemon, mut phone) = fleet().await;
    open(&mut phone, "agt_a_orch").await;
    // Bigger than a plain frame may be: only a message with images may.
    let big = "A".repeat(100 * 1024);
    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_orch",
               "text": "What is wrong here?", "message_id": "msg-img",
               "images": [{"data": big, "mime_type": "image/jpeg"}]}),
    )
    .await;
    assert_eq!(answer["sent"], true, "{answer}");
    let sent = &daemon.writes()[0];
    assert_eq!(sent["text"], "What is wrong here?");
    assert_eq!(
        sent["images"],
        json!([{"data": big, "mimeType": "image/jpeg"}])
    );

    let answer = act(
        &mut phone,
        // The first started a turn; steering sends into it now.
        json!({"action": "steer", "host": "example-a", "agent": "agt_a_orch",
               "text": "", "message_id": "msg-img2",
               "images": [{"data": "cG5n", "mime_type": "image/png"}]}),
    )
    .await;
    assert_eq!(answer["sent"], true, "{answer}");
    assert_eq!(daemon.writes()[1]["images"][0]["mimeType"], "image/png");

    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_orch",
               "text": "x", "message_id": "msg-bad",
               "images": [{"data": "cG5n", "mime_type": "text/html"}]}),
    )
    .await;
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(daemon.writes().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_takes_a_photo_and_a_frame_too_big_is_answered() {
    let daemon = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&daemon, "a");
    daemon.set_provider_switching(true);
    let addr = reef_with(&[("example-a", &daemon)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "ny", "view": "needs_you"}))
        .await;
    phone.until("the fleet", |p| p.keys("ny").len() == 3).await;
    let big = "A".repeat(100 * 1024);
    let answer = act(
        &mut phone,
        json!({"action": "switch_provider", "host": "example-a", "agent": "agt_a_orch",
               "provider": "codex", "text": "Look at this.", "message_id": "msg-sw",
               "images": [{"data": big, "mime_type": "image/jpeg"}]}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["agent.provider.switch.request"]);

    // Too big with no images: refused, but answered, so the phone's
    // button does not wait for good.
    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_orch",
               "text": big, "message_id": "msg-big"}),
    )
    .await;
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(writes(&daemon).len(), 1);
}

/// A plain HTTP GET: the status line and headers, and the body.
async fn get(addr: std::net::SocketAddr, path: &str) -> (String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..end]).to_string();
    (head, response[end + 4..].to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desktop_gets_the_hosts_with_a_device_token_and_no_passwords() {
    let (daemon, _phone, addr) = fleet_at().await;
    let bearer = format!("Bearer {TOKEN}");
    let (head, body) = http(
        addr,
        "GET",
        "/api/hosts",
        &[("Authorization", &bearer)],
        None,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("Content-Type: application/json"), "{head}");
    let answer: Value = serde_json::from_slice(&body).unwrap();
    let host = &answer["hosts"][0];
    assert_eq!(host["id"], "example-a");
    assert_eq!(host["name"], "example-a");
    assert_eq!(host["endpoint"], daemon.endpoint());
    assert_eq!(host["password"], false);
    assert!(host["link"].is_object(), "{host}");
    assert!(answer["reef"].is_string());
    let (head, _) = get(addr, "/api/hosts").await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = get(addr, "/api/hosts?t=wrong").await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
}

/// A plain HTTP request with extra headers: the status line and headers, and
/// the body.
async fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> (String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
    } else {
        request.push_str("\r\n");
    }
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..end]).to_string();
    (head, response[end + 4..].to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desktop_sends_its_token_in_a_header_and_only_images_take_it_in_the_query() {
    let (daemon, _phone, addr) = fleet_at().await;
    let bearer = format!("Bearer {TOKEN}");

    // The header, on every route the desktop uses.
    let header = [("Authorization", bearer.as_str())];
    let (head, body) = http(addr, "GET", "/api/hosts", &header, None).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["hosts"][0]["endpoint"], daemon.endpoint());
    let (head, body) = http(addr, "GET", "/api/labels", &header, None).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let before: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(before["ok"], true);
    let edit = r#"{"op": "create", "name": "urgent"}"#;
    let (head, body) = http(addr, "POST", "/api/labels", &header, Some(edit)).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let made: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(made["ok"], true, "{made}");
    assert!(made["revision"].as_u64() > before["catalog"]["revision"].as_u64());
    // The scheme's case does not matter; the images take the header too.
    let lower = format!("bearer {TOKEN}");
    let lower = [("Authorization", lower.as_str())];
    let (head, _) = http(addr, "GET", "/api/hosts", &lower, None).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let (head, _) = http(addr, "GET", "/image/0123456789abcdef", &header, None).await;
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "authorized, and no such image: {head}"
    );

    // The API does not read it from the query any more; an image does.
    for (method, path) in [
        ("GET", "/api/hosts"),
        ("GET", "/api/labels"),
        ("POST", "/api/labels"),
    ] {
        let body = (method == "POST").then_some(edit);
        let (head, _) = http(addr, method, &format!("{path}?t={TOKEN}"), &[], body).await;
        assert!(
            head.starts_with("HTTP/1.1 401"),
            "{method} {path}?t=: {head}"
        );
    }
    let (head, _) = http(
        addr,
        "GET",
        &format!("/image/0123456789abcdef?t={TOKEN}"),
        &[],
        None,
    )
    .await;
    assert!(
        head.starts_with("HTTP/1.1 404"),
        "authorized by the query: {head}"
    );

    // Neither, or not the token: nothing, on each route and in each way.
    for (method, path, authorization) in [
        ("GET", "/api/hosts", None),
        ("GET", "/api/hosts", Some("Bearer wrong")),
        ("GET", "/api/hosts", Some("Basic dXNlcjpwYXNz")),
        ("GET", "/api/hosts", Some(TOKEN)),
        ("GET", "/api/labels", Some("Bearer wrong")),
        ("POST", "/api/labels", Some("Bearer wrong")),
        ("POST", "/api/labels", None),
        ("GET", "/image/0123456789abcdef", Some("Bearer wrong")),
    ] {
        let headers: Vec<(&str, &str)> = authorization
            .map(|value| ("Authorization", value))
            .into_iter()
            .collect();
        // No body: Reef turns it away before it reads one.
        let (head, _) = http(addr, method, path, &headers, None).await;
        assert!(
            head.starts_with("HTTP/1.1 401"),
            "{method} {path} {authorization:?}: {head}"
        );
    }
    // A wrong token in the query is not made right by anything else wrong,
    // and the right one in the header wins over a wrong one in the query.
    let (head, _) = http(
        addr,
        "GET",
        "/api/hosts?t=wrong",
        &[("Authorization", "Bearer wrong")],
        None,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = http(addr, "GET", "/api/hosts?t=wrong", &header, None).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversations_images_are_fetched_by_key_with_a_device_token() {
    use base64::Engine;
    let (_daemon, mut phone, addr) = fleet_at().await;
    open(&mut phone, "agt_a_orch").await;
    let png: Vec<u8> = b"\x89PNG\r\n\x1a\n not really a picture".to_vec();
    let data = base64::engine::general_purpose::STANDARD.encode(&png);
    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_orch",
               "text": "look", "message_id": "msg-pic",
               "images": [{"data": data, "mime_type": "image/png"}]}),
    )
    .await;
    assert_eq!(answer["sent"], true, "{answer}");
    phone
        .until("the image's key", |p| {
            p.view("c").parts.iter().any(|t| {
                t["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|i| i["image_keys"].is_array())
            })
        })
        .await;
    let item = phone
        .view("c")
        .parts
        .iter()
        .flat_map(|t| t["items"].as_array().unwrap().clone())
        .find(|i| i["image_keys"].is_array())
        .unwrap();
    assert_eq!(item["images"], 1);
    let key = item["image_keys"][0].as_str().unwrap().to_string();

    let (head, body) = get(addr, &format!("/image/{key}?t={TOKEN}")).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("Content-Type: image/png"), "{head}");
    assert!(head.contains("immutable"), "{head}");
    assert_eq!(body, png);

    // No token, a wrong one, or a key nobody has: nothing.
    let (head, _) = get(addr, &format!("/image/{key}")).await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = get(addr, &format!("/image/{key}?t=wrong")).await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    let (head, _) = get(addr, &format!("/image/0123456789abcdef?t={TOKEN}")).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn images_a_daemon_keeps_in_files_are_read_from_it_by_key() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let (daemon, mut phone, addr) = fleet_at().await;
    let (shot, chart) = (
        b"\x89PNG a prompt's".to_vec(),
        b"\x89PNG a reply's".to_vec(),
    );
    let kept = "/home/dev/.burrow/attachments/ab12.png";
    daemon.add_file(kept, "image/png", &encode(&shot));
    daemon.add_file(
        "/tmp/paseo-attachments-x/chart.png",
        "image/png",
        &encode(&chart),
    );
    // History from another client: a Burrow lists a prompt's images by
    // path, and a reply names the file an image was saved to.
    daemon.seed_row(
        "agt_a_orch",
        "turn-pic",
        "2026-10-26T10:00:00.000Z",
        json!({"type": "user_message", "text": "", "messageId": "msg-kept",
               "images": [{"path": kept, "mimeType": "image/png"}]}),
    );
    daemon.seed_row(
        "agt_a_orch",
        "turn-pic",
        "2026-10-26T10:00:05.000Z",
        json!({"type": "assistant_message", "messageId": "msg-kept-reply",
               "text": "Here:\n\n![Image](file:///tmp/paseo-attachments-x/chart.png)\n"}),
    );
    open(&mut phone, "agt_a_orch").await;
    let items = |phone: &Phone| -> Vec<Value> {
        (phone.view("c").parts.iter())
            .flat_map(|t| t["items"].as_array().cloned().unwrap_or_default())
            .collect()
    };
    phone
        .until("both images' keys", |p| {
            let items = items(p);
            items
                .iter()
                .any(|i| i["id"] == "msg-kept" && i["image_keys"].is_array())
                && items.iter().any(|i| i["image_sources"].is_object())
        })
        .await;
    let items = items(&phone);
    let prompt = items.iter().find(|i| i["id"] == "msg-kept").unwrap();
    assert_eq!(prompt["images"], 1);
    let reply = items
        .iter()
        .find(|i| i["image_sources"].is_object())
        .unwrap();
    let sources = reply["image_sources"].as_object().unwrap();
    assert_eq!(
        sources.keys().collect::<Vec<_>>(),
        ["file:///tmp/paseo-attachments-x/chart.png"]
    );

    let keys = [
        (prompt["image_keys"][0].as_str().unwrap(), shot),
        (sources.values().next().unwrap().as_str().unwrap(), chart),
    ];
    for (key, bytes) in keys {
        let (head, body) = get(addr, &format!("/image/{key}?t={TOKEN}")).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: image/png"), "{head}");
        // Named by where it is, so kept for a day rather than for good.
        assert!(
            head.contains("max-age=86400") && !head.contains("immutable"),
            "{head}"
        );
        assert_eq!(body, bytes);
    }
    // Only the files the conversation names are read.
    let reads = || (daemon.requests().into_iter()).filter(|r| r == "file_explorer_request");
    assert_eq!(reads().count(), 2);
    let (head, _) = get(addr, &format!("/image/0123456789abcdef?t={TOKEN}")).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    assert_eq!(reads().count(), 2);
    assert!(daemon.refused().is_empty());
}

/// A seeded Paseo 0.19 daemon that keeps agents' queues, a Reef on it, and
/// a phone that has seen the fleet.
async fn queue_fleet() -> (FakeDaemon, Phone) {
    let daemon = FakeDaemon::start("srv_q").await.unwrap();
    fake::seed(&daemon, "a");
    daemon.set_message_queue(true);
    let addr = reef_with(&[("example-a", &daemon)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "ny", "view": "needs_you"}))
        .await;
    phone.until("the fleet", |p| p.keys("ny").len() == 3).await;
    (daemon, phone)
}

/// A message sent while the agent is mid-turn waits in its host's queue,
/// not Reef's (S2): it goes to the host at once with
/// `activeTurnBehavior: "queue"`, the phone sees the host's queue, and the
/// host sends it when the turn ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_busy_agent_waits_in_its_hosts_queue() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_run").await;
    assert_eq!(phone.view("c").fields["queues"], true);
    assert_eq!(phone.view("c").fields["steers"], true);
    let answer = act(
        &mut phone,
        json!({"action": "send", "host": "example-a", "agent": "agt_a_run",
               "text": "Add a section on tests.", "message_id": "msg-q"}),
    )
    .await;
    assert_eq!(answer["queued"], true, "{answer}");
    assert_eq!(writes(&daemon), ["send_agent_message_request"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["messageId"], "msg-q");
    assert_eq!(sent["activeTurnBehavior"], "queue");
    assert_eq!(daemon.queued("agt_a_run"), ["Add a section on tests."]);
    phone
        .until("the host's queue", |p| {
            queued(p) == ["Add a section on tests."]
        })
        .await;
    // It is not in the conversation until it goes.
    assert!(!user_texts(&phone).contains(&"Add a section on tests.".to_string()));

    // The turn ends; the host sends it, and nothing more comes from Reef.
    daemon.finish_turn(
        "agt_a_run",
        "2026-10-17T10:00:00.000Z",
        "Drafted the guide.",
    );
    phone
        .until("the queue to drain", |p| queued(p).is_empty())
        .await;
    phone
        .until("the message in the conversation", |p| {
            user_texts(p).last().map(String::as_str) == Some("Add a section on tests.")
        })
        .await;
    assert_eq!(writes(&daemon), ["send_agent_message_request"]);
}

/// Steer and Drop on a waiting message are the host's promote and
/// withdraw; a steer with text goes into the running turn.
#[tokio::test(flavor = "multi_thread")]
async fn steer_and_drop_on_a_queued_message_go_to_the_hosts_queue() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_run").await;
    let steer = act(
        &mut phone,
        json!({"action": "steer", "host": "example-a", "agent": "agt_a_run",
               "text": "Keep it short.", "message_id": "msg-s"}),
    )
    .await;
    assert_eq!(steer["sent"], true, "{steer}");
    assert_eq!(daemon.writes()[0]["activeTurnBehavior"], "steer");

    // Queued, then steered in after all, with what waits before it.
    let waiting = [
        ("Mention the chat room.", "msg-2"),
        ("And the docs.", "msg-3"),
    ];
    for (text, id) in waiting {
        let answer = act(&mut phone, send("agt_a_run", text, id)).await;
        assert_eq!(answer["queued"], true, "{answer}");
    }
    phone.until("the queue", |p| queued(p).len() == 2).await;
    let now = act(
        &mut phone,
        json!({"action": "steer", "host": "example-a", "agent": "agt_a_run", "message_id": "msg-3"}),
    )
    .await;
    assert_eq!(now["ok"], true, "{now}");
    let promote = &daemon.writes()[3];
    assert_eq!(
        *promote,
        json!({"type": "agent.queue.promote.request", "agentId": "agt_a_run",
               "messageId": "msg-3", "activeTurnBehavior": "steer",
               "requestId": promote["requestId"]})
    );
    phone
        .until("both in the turn, and an empty queue", |p| {
            let texts = user_texts(p);
            queued(p).is_empty()
                && texts.ends_with(&["Mention the chat room.".into(), "And the docs.".into()])
        })
        .await;

    // Queued, then dropped: nothing goes.
    act(&mut phone, send("agt_a_run", "Never mind.", "msg-4")).await;
    phone.until("the queue", |p| queued(p).len() == 1).await;
    let dropped = act(
        &mut phone,
        json!({"action": "unqueue", "host": "example-a", "agent": "agt_a_run", "message_id": "msg-4"}),
    )
    .await;
    assert_eq!(dropped["ok"], true, "{dropped}");
    let withdraw = daemon.writes().last().cloned().unwrap();
    assert_eq!(withdraw["type"], "agent.queue.withdraw.request");
    assert_eq!(withdraw["messageId"], "msg-4");
    phone
        .until("an empty queue", |p| queued(p).is_empty())
        .await;
    assert!(daemon.queued("agt_a_run").is_empty());

    // One no longer waiting: the host's reason, in words.
    let gone = act(
        &mut phone,
        json!({"action": "unqueue", "host": "example-a", "agent": "agt_a_run", "message_id": "msg-4"}),
    )
    .await;
    assert_eq!(gone["ok"], false, "{gone}");
    let error = gone["error"]["message"].as_str().unwrap();
    assert!(error.contains("no longer queued"), "{error}");
    assert!(daemon.refused().is_empty(), "{:?}", daemon.refused());
}

/// What waits from another agent says who sent it, and the host's queue is
/// read again after a reconnect: an update missed meanwhile is not lost.
#[tokio::test(flavor = "multi_thread")]
async fn the_hosts_queue_shows_its_sender_and_is_read_again_after_a_reconnect() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_run").await;
    let from = json!({"kind": "agent_message", "agentId": "agt_a_orch", "title": "Planner"});
    daemon.enqueue("agt_a_run", "m-peer", "Check the totals.", from);
    phone
        .until("the peer's message", |p| queued(p) == ["Check the totals."])
        .await;
    assert_eq!(phone.view("c").fields["queued"][0]["from"], "Planner");

    daemon.drop_connections();
    // Changed while Reef was away: no update reaches it, the sync does.
    let user = json!({"kind": "user"});
    daemon.enqueue("agt_a_run", "m-user", "Then ship it.", user);
    phone
        .until("the queue as the host has it", |p| {
            queued(p) == ["Check the totals.", "Then ship it."]
        })
        .await;
    assert!(phone.view("c").fields["queued"][1].get("from").is_none());
}

/// Gemini's M5 review 7, Grok's 3: an update the host sends right after a
/// sync's answer, which can reach Reef before that answer is applied, is
/// kept and applied, not dropped.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_before_its_syncs_answer_is_not_lost() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.queue_during_next_sync("agt_a_run", "m-early", "Sent as the queue was read.");
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the early message", |p| {
            queued(p) == ["Sent as the queue was read."]
        })
        .await;
}

/// Gemini's M5 review 9, Grok's 3: a sync the host could not answer is
/// asked again, while the conversation is open.
#[tokio::test(flavor = "multi_thread")]
async fn a_queue_sync_that_fails_is_asked_again() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.enqueue("agt_a_run", "m1", "Waiting.", json!({"kind": "user"}));
    daemon.fail_next_queue_syncs(1);
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the queue, after a retry", |p| queued(p) == ["Waiting."])
        .await;
}

/// Gemini's M5 review 9: a queue the host refuses after a reconnect (its
/// agent was archived meanwhile) is no longer shown.
#[tokio::test(flavor = "multi_thread")]
async fn a_queue_the_host_refuses_is_shown_empty() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.enqueue("agt_a_run", "m1", "Waiting.", json!({"kind": "user"}));
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the queue", |p| queued(p) == ["Waiting."])
        .await;
    daemon.refuse_next_queue_sync("Agent is archived: agt_a_run");
    daemon.drop_connections();
    phone
        .until("no queue shown", |p| queued(p).is_empty())
        .await;
}

/// Codex's M6b review 28: a queue the host refused (an archived agent) is
/// asked again while the conversation stays open, so one the agent takes
/// once it is back shows.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_queue_is_asked_again_while_open() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.refuse_next_queue_sync("Agent is archived: agt_a_run");
    open(&mut phone, "agt_a_run").await;
    phone
        .until("no queue shown", |p| queued(p).is_empty())
        .await;
    daemon.enqueue("agt_a_run", "m1", "Back again.", json!({"kind": "user"}));
    phone
        .until("the queue, asked again", |p| queued(p) == ["Back again."])
        .await;
}

/// Codex's M6 review 26, Gemini's 6: an answer overtaken by what Reef
/// already has is refused without wiping the queue; the conversation syncs
/// again rather than show it empty.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_queue_answer_does_not_empty_the_queue() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.enqueue("agt_a_run", "m1", "Waiting.", json!({"kind": "user"}));
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the queue", |p| queued(p) == ["Waiting."])
        .await;
    daemon.stale_next_queue_sync();
    daemon.drop_connections();
    let syncs = |d: &FakeDaemon| {
        let sync = "agent.queue.sync.request";
        d.requests().iter().filter(|r| *r == sync).count()
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while syncs(&daemon) < 3 {
        let late = tokio::time::Instant::now() >= deadline;
        assert!(!late, "no sync after the stale one");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    phone
        .until("the queue again", |p| queued(p) == ["Waiting."])
        .await;
}

/// Codex's M6 review 27, Gemini's 7: a sync asked to repair a missed
/// update, on a conversation with a subscription, is asked again when it
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_repair_sync_is_asked_again() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_run").await;
    daemon.fail_next_queue_syncs(1);
    daemon.gap_next_queue_change();
    daemon.enqueue("agt_a_run", "m1", "After a gap.", json!({"kind": "user"}));
    phone
        .until("the queue, repaired", |p| queued(p) == ["After a gap."])
        .await;
}

/// Codex's M6c review 25: a repair whose answer is older than what Reef
/// has (a stale one) keeps the subscription and is asked again, so the gap
/// it was asked for is still filled.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_repair_answer_is_asked_again() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_run").await;
    daemon.enqueue("agt_a_run", "m0", "Waiting.", json!({"kind": "user"}));
    phone
        .until("the queue", |p| queued(p) == ["Waiting."])
        .await;
    daemon.stale_next_queue_sync();
    daemon.gap_next_queue_change();
    daemon.enqueue("agt_a_run", "m1", "After a gap.", json!({"kind": "user"}));
    phone
        .until("the queue, repaired", |p| {
            queued(p) == ["Waiting.", "After a gap."]
        })
        .await;
}

/// Codex's M6 review 28: an update held for a sync's answer and then
/// pushed out by others is not silently lost; the sync is asked again.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_pushed_out_of_the_held_ones_is_synced_again() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.queue_during_next_sync("agt_a_run", "m-early", "Sent as the queue was read.");
    daemon.junk_during_next_queue_sync(70);
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the early message", |p| {
            queued(p) == ["Sent as the queue was read."]
        })
        .await;
}

/// Codex's M6 review 29: after a reconnect to a host that keeps no queue
/// now, Skiff shows none.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_no_longer_keeps_a_queue_shows_none() {
    let (daemon, mut phone) = queue_fleet().await;
    daemon.enqueue("agt_a_run", "m1", "Waiting.", json!({"kind": "user"}));
    open(&mut phone, "agt_a_run").await;
    phone
        .until("the queue", |p| queued(p) == ["Waiting."])
        .await;
    daemon.set_message_queue(false);
    daemon.drop_connections();
    phone
        .until("no queue", |p| {
            queued(p).is_empty() && p.view("c").fields["queues"] == false
        })
        .await;
}

/// Grok's M5 review 4: Reef does what the phone's button showed. A phone
/// that showed the turn running queues, though the directory says idle;
/// one that showed it idle sends, though the directory says running.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_does_what_the_phone_showed() {
    let (daemon, mut phone) = queue_fleet().await;
    let mut queued_send = send("agt_a_orch", "After this turn.", "m1");
    queued_send["busy"] = json!(true);
    act(&mut phone, queued_send).await;
    assert_eq!(daemon.writes()[0]["activeTurnBehavior"], "queue");
    let mut now = send("agt_a_run", "Now.", "m2");
    now["busy"] = json!(false);
    act(&mut phone, now).await;
    let sent = &daemon.writes()[1];
    assert!(sent.get("activeTurnBehavior").is_none(), "{sent}");
}

/// A host without the queue has none in Skiff: a message sent mid-turn
/// steers there, as Paseo's app sends it, and Steer and Drop on a queued
/// message are refused before anything is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_queue_takes_a_busy_message_as_a_steer() {
    let (daemon, mut phone) = fleet().await;
    open(&mut phone, "agt_a_run").await;
    assert_eq!(phone.view("c").fields["queues"], false);
    let answer = act(&mut phone, send("agt_a_run", "Keep going.", "msg-1")).await;
    assert_eq!(answer["sent"], true, "{answer}");
    assert_eq!(daemon.writes()[0]["activeTurnBehavior"], "steer");
    phone
        .until("the message in the turn", |p| {
            user_texts(p).last().map(String::as_str) == Some("Keep going.")
        })
        .await;
    assert!(queued(&phone).is_empty());
    for action in ["steer", "unqueue"] {
        let refused = act(
            &mut phone,
            json!({"action": action, "host": "example-a", "agent": "agt_a_run", "message_id": "msg-1"}),
        )
        .await;
        assert_eq!(refused["ok"], false, "{refused}");
    }
    assert_eq!(writes(&daemon), ["send_agent_message_request"]);
    let asked = daemon.requests();
    let queue_asks = asked.iter().filter(|r| r.starts_with("agent.queue."));
    assert_eq!(queue_asks.count(), 0, "{asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn archiving_sends_one_archive_request_and_the_agent_goes() {
    let (daemon, mut phone) = fleet().await;
    let answer = act(
        &mut phone,
        json!({"action": "archive", "host": "example-a", "agent": "agt_a_failed"}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["archive_agent_request"]);
    assert_eq!(daemon.writes()[0]["agentId"], "agt_a_failed");
    phone
        .until("the agent to go", |p| {
            !p.keys("ny").contains(&"example-a/agt_a_failed".to_string())
        })
        .await;
    // Gone, so nothing more can be done to it.
    let again = act(
        &mut phone,
        json!({"action": "archive", "host": "example-a", "agent": "agt_a_failed"}),
    )
    .await;
    assert_eq!(again["error"]["code"], "not_found");
    assert_eq!(writes(&daemon).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_answered_by_header_or_dismissed() {
    let (daemon, mut phone) = fleet().await;
    // Every question needs an answer before anything is sent.
    let empty = act(
        &mut phone,
        json!({"action": "answer", "host": "example-a", "agent": "agt_a_asks",
               "ask": "perm_a_q", "answers": [{"selected": []}]}),
    )
    .await;
    assert_eq!(empty["ok"], false);
    assert_eq!(empty["error"]["code"], "bad_request");
    assert!(writes(&daemon).is_empty());

    let answer = act(
        &mut phone,
        json!({"action": "answer", "host": "example-a", "agent": "agt_a_asks",
               "ask": "perm_a_q", "answers": [{"selected": [1]}]}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["agent_permission_response"]);
    let response = &daemon.writes()[0]["response"];
    assert_eq!(response["behavior"], "allow");
    assert_eq!(
        response["updatedInput"]["answers"],
        json!({"Scope": "With the refactor"})
    );
    // The question's own input goes back with the answers, as crusteo
    // sends it.
    assert_eq!(response["updatedInput"]["questions"][0]["header"], "Scope");

    // Another daemon's question, dismissed.
    let other = FakeDaemon::start("srv_b").await.unwrap();
    fake::seed(&other, "b");
    let addr = reef_with(&[("example-b", &other)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .send(json!({"type": "subscribe", "id": "ny", "view": "needs_you"}))
        .await;
    phone.until("the fleet", |p| p.keys("ny").len() == 3).await;
    let dismissed = act(
        &mut phone,
        json!({"action": "answer", "host": "example-b", "agent": "agt_b_asks",
               "ask": "perm_b_q", "dismiss": true}),
    )
    .await;
    assert_eq!(dismissed["ok"], true, "{dismissed}");
    assert_eq!(
        other.writes()[0]["response"],
        json!({"behavior": "deny", "message": "Dismissed by user"})
    );
}

/// The texts of the sends the daemon got, in order.
fn sent_texts(daemon: &FakeDaemon) -> Vec<String> {
    daemon
        .writes()
        .iter()
        .filter(|w| w["type"] == "send_agent_message_request")
        .map(|w| w["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn send(agent: &str, text: &str, id: &str) -> Value {
    json!({"action": "send", "host": "example-a", "agent": agent, "text": text, "message_id": id})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_message_is_the_phones_error_and_leaves_the_conversation() {
    let (daemon, mut phone) = queue_fleet().await;
    open(&mut phone, "agt_a_orch").await;
    daemon.fail_next_sends(1);
    let refused = act(&mut phone, send("agt_a_orch", "first", "m1")).await;
    assert_eq!(refused["ok"], false, "{refused}");
    phone
        .until("the refused one gone", |p| {
            !user_texts(p).contains(&"first".to_string())
        })
        .await;
    // Not tried again by itself; the next one goes.
    let answer = act(&mut phone, send("agt_a_orch", "second", "m2")).await;
    assert_eq!(answer["sent"], true, "{answer}");
    phone
        .until("the second sent", |p| {
            user_texts(p).last().map(String::as_str) == Some("second")
        })
        .await;
    assert_eq!(sent_texts(&daemon), ["first", "second"]);
    assert!(queued(&phone).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_sends_the_name_alone_and_the_conversation_shows_it() {
    let (daemon, mut phone) = fleet().await;
    open(&mut phone, "agt_a_failed").await;
    // No name, or one too long, is refused before anything is sent.
    for bad in [json!("   "), json!("x".repeat(201))] {
        let refused = act(
            &mut phone,
            json!({"action": "rename", "host": "example-a", "agent": "agt_a_failed", "name": bad}),
        )
        .await;
        assert_eq!(refused["error"]["code"], "bad_request", "{refused}");
        let why = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(
            why.contains("name"),
            "refused for its name, not as unknown: {refused}"
        );
    }
    assert!(writes(&daemon).is_empty());

    let answer = act(
        &mut phone,
        json!({"action": "rename", "host": "example-a", "agent": "agt_a_failed",
               "name": "  Retry the flaky test  "}),
    )
    .await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(writes(&daemon), ["update_agent_request"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["agentId"], "agt_a_failed");
    assert_eq!(sent["name"], "Retry the flaky test");
    assert!(sent.get("labels").is_none(), "{sent}");
    phone
        .until("the new title", |p| {
            p.views
                .get("c")
                .is_some_and(|v| v.fields["agent"]["title"] == "Retry the flaky test")
        })
        .await;

    let missing = act(
        &mut phone,
        json!({"action": "rename", "host": "example-a", "agent": "agt_nope", "name": "x"}),
    )
    .await;
    assert_eq!(missing["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_model_effort_and_mode_sends_each_and_the_conversation_shows_it() {
    let (daemon, mut phone) = fleet().await;
    open(&mut phone, "agt_a_failed").await;
    // A missing or empty field is refused before anything is sent.
    for (action, field) in [
        ("set_model", "model"),
        ("set_thinking", "thinking"),
        ("set_mode", "mode"),
    ] {
        for value in [None, Some(json!("")), Some(json!("   ")), Some(json!(3))] {
            let mut body = json!({"action": action, "host": "example-a", "agent": "agt_a_failed"});
            if let Some(value) = value {
                body[field] = value;
            }
            let refused = act(&mut phone, body).await;
            assert_eq!(refused["error"]["code"], "bad_request", "{refused}");
            let why = refused["error"]["message"].as_str().unwrap_or_default();
            assert!(
                why.contains(field),
                "refused for its {field}, not as unknown: {refused}"
            );
        }
    }
    assert!(writes(&daemon).is_empty());

    let model = act(
        &mut phone,
        json!({"action": "set_model", "host": "example-a", "agent": "agt_a_failed",
               "model": "  claude-sonnet-5  "}),
    )
    .await;
    assert_eq!(model["ok"], true, "{model}");
    assert_eq!(writes(&daemon), ["set_agent_model_request"]);
    let sent = &daemon.writes()[0];
    assert_eq!(sent["agentId"], "agt_a_failed");
    assert_eq!(sent["modelId"], "claude-sonnet-5");
    phone
        .until("the new model", |p| {
            p.views
                .get("c")
                .is_some_and(|v| v.fields["agent"]["model"] == "claude-sonnet-5")
        })
        .await;

    let effort = act(
        &mut phone,
        json!({"action": "set_thinking", "host": "example-a", "agent": "agt_a_failed",
               "thinking": " high "}),
    )
    .await;
    assert_eq!(effort["ok"], true, "{effort}");
    assert_eq!(
        writes(&daemon),
        ["set_agent_model_request", "set_agent_thinking_request"]
    );
    let sent = &daemon.writes()[1];
    assert_eq!(sent["agentId"], "agt_a_failed");
    assert_eq!(sent["thinkingOptionId"], "high");
    phone
        .until("the new effort", |p| {
            p.views
                .get("c")
                .is_some_and(|v| v.fields["agent"]["thinking"] == "high")
        })
        .await;

    let mode = act(
        &mut phone,
        json!({"action": "set_mode", "host": "example-a", "agent": "agt_a_failed",
               "mode": " plan "}),
    )
    .await;
    assert_eq!(mode["ok"], true, "{mode}");
    assert_eq!(
        writes(&daemon),
        [
            "set_agent_model_request",
            "set_agent_thinking_request",
            "set_agent_mode_request"
        ]
    );
    let sent = &daemon.writes()[2];
    assert_eq!(sent["agentId"], "agt_a_failed");
    assert_eq!(sent["modeId"], "plan");
    phone
        .until("the new mode", |p| {
            p.views
                .get("c")
                .is_some_and(|v| v.fields["details"]["mode"] == "plan")
        })
        .await;

    let missing = act(
        &mut phone,
        json!({"action": "set_model", "host": "example-a", "agent": "agt_nope",
               "model": "claude-sonnet-5"}),
    )
    .await;
    assert_eq!(missing["error"]["code"], "not_found");
    assert_eq!(writes(&daemon).len(), 3, "an unknown agent sends nothing");

    daemon.fail_next_settings(1);
    let declined = act(
        &mut phone,
        json!({"action": "set_model", "host": "example-a", "agent": "agt_a_failed",
               "model": "claude-haiku-4-5"}),
    )
    .await;
    assert_eq!(declined["ok"], false, "{declined}");
    assert_eq!(declined["error"]["code"], "upstream");
    assert_eq!(declined["error"]["message"], "declined");
    assert_eq!(
        phone.view("c").fields["agent"]["model"],
        "claude-sonnet-5",
        "a refusal leaves the model as it was"
    );
    assert!(daemon.refused().is_empty(), "{:?}", daemon.refused());
}
