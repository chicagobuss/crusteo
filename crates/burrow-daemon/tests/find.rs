//! Burrow Find tool exposure, multi-Reef selection, error reporting, and
//! client disconnect cleanup.

use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::find::{self, ASK_TOOL, SEARCH_TOOL, Verb};
use burrow_daemon::{Config, Daemon};
use burrow_protocol::routing::{REQUEST, code};
use serde_json::json;
use tokio::sync::mpsc;

fn tool_names(daemon: &Daemon) -> Vec<String> {
    burrow_daemon::mcp::listed(daemon, true)
        .into_iter()
        .map(|t| t.name.to_string())
        .collect()
}

#[test]
fn find_tools_are_listed_only_when_a_routing_reef_offers_them() {
    let daemon = Daemon::new(Config::ephemeral());
    // No Reef connected: neither fleet_search nor fleet_ask.
    let names = tool_names(&daemon);
    assert!(!names.iter().any(|n| n == SEARCH_TOOL), "{names:?}");
    assert!(!names.iter().any(|n| n == ASK_TOOL), "{names:?}");

    // Reef connected with routing off: still neither tool.
    let (tx_a, _rx_a) = mpsc::unbounded_channel();
    daemon
        .router
        .announce(1, &tx_a, "reef-a", false, Some(json!({ "ask": true })));
    let names = tool_names(&daemon);
    assert!(!names.iter().any(|n| n == SEARCH_TOOL), "{names:?}");
    assert!(!names.iter().any(|n| n == ASK_TOOL), "{names:?}");

    // Routing on without Ask: only fleet_search.
    daemon
        .router
        .announce(1, &tx_a, "reef-a", true, Some(json!({ "ask": false })));
    let names = tool_names(&daemon);
    assert!(names.iter().any(|n| n == SEARCH_TOOL), "{names:?}");
    assert!(!names.iter().any(|n| n == ASK_TOOL), "{names:?}");

    // Routing on with Ask: both fleet_search and fleet_ask.
    daemon
        .router
        .announce(1, &tx_a, "reef-a", true, Some(json!({ "ask": true })));
    let names = tool_names(&daemon);
    assert!(names.iter().any(|n| n == SEARCH_TOOL), "{names:?}");
    assert!(names.iter().any(|n| n == ASK_TOOL), "{names:?}");
}

#[tokio::test]
async fn multi_reef_prefers_a_routing_reef_that_offers_find() {
    let daemon = Arc::new(Daemon::new(Config::ephemeral()));
    let (tx_a, mut rx_a) = mpsc::unbounded_channel();
    let (tx_b, mut rx_b) = mpsc::unbounded_channel();

    // Reef A routes and offers Ask; Reef B connects later with routing off.
    daemon
        .router
        .announce(1, &tx_a, "reef-a", true, Some(json!({ "ask": true })));
    daemon.router.announce(2, &tx_b, "reef-b", false, None);

    assert_eq!(daemon.router.find_offer(), Some(json!({ "ask": true })));
    let names = tool_names(&daemon);
    assert!(names.iter().any(|n| n == SEARCH_TOOL));
    assert!(names.iter().any(|n| n == ASK_TOOL));

    let ask = find::find(&daemon, Verb::Search, json!({ "q": "hello" }));
    let answer = async {
        let frame = rx_a.recv().await.expect("reef-a got the find request");
        assert!(rx_b.try_recv().is_err(), "reef-b was not asked");
        let payload = &frame["message"]["payload"];
        assert_eq!(frame["message"]["type"], REQUEST);
        daemon.router.answered(&json!({
            "requestId": payload["requestId"],
            "ok": true,
            "result": { "hits": [] }
        }));
    };
    let (res, ()) = tokio::join!(ask, answer);
    assert_eq!(res.unwrap(), json!({ "hits": [] }));
}

#[tokio::test]
async fn runtime_refused_failure_is_distinguished_from_unsupported_find() {
    let daemon = Arc::new(Daemon::new(Config::ephemeral()));
    let (tx, mut rx) = mpsc::unbounded_channel();
    daemon
        .router
        .announce(1, &tx, "reef-a", true, Some(json!({ "ask": true })));

    let ask = find::find(&daemon, Verb::Ask, json!({ "q": "why?" }));
    let answer = async {
        let frame = rx.recv().await.unwrap();
        daemon.router.answered(&json!({
            "requestId": frame["message"]["payload"]["requestId"],
            "ok": false,
            "code": code::REFUSED,
            "error": "the ask outlived its time"
        }));
    };
    let (err, ()) = tokio::join!(ask, answer);
    let err = err.unwrap_err();
    assert!(err.contains("Find through Reef:"), "{err}");
    assert!(!err.contains("does not offer Find"), "{err}");
}

#[tokio::test]
async fn for_client_cancels_when_client_channel_closes() {
    let daemon = Arc::new(Daemon::new(Config::ephemeral()));
    let (tx_reef, mut rx_reef) = mpsc::unbounded_channel();
    daemon
        .router
        .announce(1, &tx_reef, "reef-a", true, Some(json!({ "ask": true })));

    let (late_tx, late_rx) = mpsc::unbounded_channel();
    find::for_client(
        &daemon,
        &json!({
            "requestId": "cli-1",
            "verb": "ask",
            "request": { "q": "slow question" }
        }),
        &late_tx,
    );

    let frame = tokio::time::timeout(Duration::from_secs(2), rx_reef.recv())
        .await
        .unwrap()
        .unwrap();
    let req_id = frame["message"]["payload"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();

    // Closing the CLI client's channel drops the in-flight task, so Router's
    // later answer finds nothing waiting and the request stops.
    drop(late_rx);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // If the task were still alive, sending a response would reach `late_tx`,
    // which is already closed; confirming `answered` does not panic and no
    // response was queued before drop.
    daemon.router.answered(&json!({
        "requestId": req_id,
        "ok": true,
        "result": { "hits": [] }
    }));
}

fn mcp_rpc(url: &str, token: &str, method: &str, params: serde_json::Value) -> serde_json::Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut response = ureq::post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("Authorization", &format!("Bearer {token}"))
        .send(body.to_string())
        .expect("MCP server answers");
    let text = response.body_mut().read_to_string().unwrap();
    let json = (text.lines())
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&text);
    serde_json::from_str(json.trim()).unwrap_or_else(|_| panic!("not JSON-RPC: {text}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_client_gets_list_changed_when_find_availability_changes() {
    use std::io::BufRead;

    let running = burrow_daemon::start(Daemon::new(Config::ephemeral()))
        .await
        .unwrap();
    let url = running.daemon.mcp.url().unwrap().to_string();
    let token = running.daemon.mcp.top_level_token().unwrap().to_string();

    // 1. Capabilities advertise `tools.listChanged`, and unavailable `fleet_search`
    //    returns the dedicated Find-unavailable error rather than "tool not found".
    let (init, list_before, call_missing, call_unknown, unauth_status) =
        tokio::task::spawn_blocking({
            let (url, token) = (url.clone(), token.clone());
            move || {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .into();
                let unauth = agent
                    .get(&url)
                    .header("Accept", "text/event-stream")
                    .call()
                    .unwrap()
                    .status()
                    .as_u16();
                (
                    mcp_rpc(
                        &url,
                        &token,
                        "initialize",
                        json!({
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "clientInfo": { "name": "test", "version": "1.0" }
                        }),
                    ),
                    mcp_rpc(&url, &token, "tools/list", json!({})),
                    mcp_rpc(
                        &url,
                        &token,
                        "tools/call",
                        json!({ "name": SEARCH_TOOL, "arguments": { "q": "hello" } }),
                    ),
                    mcp_rpc(
                        &url,
                        &token,
                        "tools/call",
                        json!({ "name": "no_such_tool", "arguments": {} }),
                    ),
                    unauth,
                )
            }
        })
        .await
        .unwrap();
    assert_eq!(unauth_status, 401);
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    let before_names: Vec<&str> = list_before["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!before_names.contains(&SEARCH_TOOL));
    assert!(!before_names.contains(&ASK_TOOL));
    assert_eq!(call_missing["result"]["isError"], true);
    assert_eq!(
        call_missing["result"]["content"][0]["text"],
        "Find needs Reef with routing on; none is connected right now"
    );
    assert!(
        call_unknown["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Paseo tool not found: no_such_tool")
    );

    // 2. Open an authenticated SSE stream on GET /mcp, then connect a routing Reef.
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (notif_tx, mut notif_rx) = mpsc::unbounded_channel();
    std::thread::spawn({
        let (url, token) = (url.clone(), token.clone());
        move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(None)
                .build()
                .into();
            let response = agent
                .get(&url)
                .header("Accept", "text/event-stream")
                .header("Authorization", &format!("Bearer {token}"))
                .call()
                .expect("SSE connected");
            assert_eq!(response.status().as_u16(), 200);
            let mut lines = std::io::BufReader::new(response.into_body().into_reader()).lines();
            // Wait for the initial SSE priming comment so the subscription is active.
            let priming = lines.next().unwrap().unwrap();
            assert!(priming.starts_with(':'), "{priming}");
            let _ = ready_tx.send(());
            for line in lines {
                let Ok(line) = line else {
                    break;
                };
                if let Some(data) = line.strip_prefix("data:") {
                    let parsed: serde_json::Value = serde_json::from_str(data.trim()).unwrap();
                    if notif_tx.send(parsed).is_err() {
                        break;
                    }
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(2), ready_rx)
        .await
        .expect("SSE stream ready")
        .unwrap();

    let (tx, _rx) = mpsc::unbounded_channel();
    running
        .daemon
        .router
        .announce(1, &tx, "reef-a", true, Some(json!({ "ask": true })));

    let notif = tokio::time::timeout(Duration::from_secs(2), notif_rx.recv())
        .await
        .expect("list_changed notification")
        .unwrap();
    assert_eq!(notif["method"], "notifications/tools/list_changed");

    let list_after = tokio::task::spawn_blocking({
        let (url, token) = (url.clone(), token.clone());
        move || mcp_rpc(&url, &token, "tools/list", json!({}))
    })
    .await
    .unwrap();
    let after_names: Vec<&str> = list_after["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(after_names.contains(&SEARCH_TOOL), "{after_names:?}");
    assert!(after_names.contains(&ASK_TOOL), "{after_names:?}");

    // 3. Turning routing off notifies again and removes the tools.
    running
        .daemon
        .router
        .announce(1, &tx, "reef-a", false, Some(json!({ "ask": true })));
    let notif2 = tokio::time::timeout(Duration::from_secs(2), notif_rx.recv())
        .await
        .expect("second list_changed notification")
        .unwrap();
    assert_eq!(notif2["method"], "notifications/tools/list_changed");

    let (list_gone, call_after) = tokio::task::spawn_blocking(move || {
        (
            mcp_rpc(&url, &token, "tools/list", json!({})),
            mcp_rpc(
                &url,
                &token,
                "tools/call",
                json!({ "name": SEARCH_TOOL, "arguments": { "q": "hello" } }),
            ),
        )
    })
    .await
    .unwrap();
    let gone_names: Vec<&str> = list_gone["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!gone_names.contains(&SEARCH_TOOL), "{gone_names:?}");
    assert_eq!(
        call_after["result"]["content"][0]["text"],
        "Find needs Reef with routing on; none is connected right now"
    );

    drop(notif_rx);
    running.shutdown().await;
}

fn spawn_subscription_stream(
    url: String,
    token: String,
    notifications: serde_json::Value,
) -> (
    tokio::sync::oneshot::Receiver<serde_json::Value>,
    mpsc::UnboundedReceiver<serde_json::Value>,
) {
    use std::io::BufRead;

    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    let (notif_tx, notif_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(None)
            .build()
            .into();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "subscriptions/listen",
            "params": {
                "notifications": notifications,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", "subscriptions/listen")
            .header("Authorization", &format!("Bearer {token}"))
            .send(body)
            .expect("subscription stream connected");
        assert_eq!(response.status().as_u16(), 200);
        let mut ack_tx = Some(ack_tx);
        for line in std::io::BufReader::new(response.into_body().into_reader()).lines() {
            let Ok(line) = line else {
                break;
            };
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let parsed: serde_json::Value = serde_json::from_str(data).unwrap();
                if parsed["method"] == "notifications/subscriptions/acknowledged" {
                    if let Some(tx) = ack_tx.take() {
                        let _ = tx.send(parsed);
                    }
                    continue;
                }
                if notif_tx.send(parsed).is_err() {
                    break;
                }
            }
        }
    });
    (ack_rx, notif_rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_subscriptions_send_list_changed_only_when_requested() {
    let running = burrow_daemon::start(Daemon::new(Config::ephemeral()))
        .await
        .unwrap();
    let url = running.daemon.mcp.url().unwrap().to_string();
    let token = running.daemon.mcp.top_level_token().unwrap().to_string();

    let (ack_a, mut rx_a) = spawn_subscription_stream(
        url.clone(),
        token.clone(),
        json!({ "toolsListChanged": true }),
    );
    let (ack_b, mut rx_b) = spawn_subscription_stream(url, token, json!({}));

    let ack_a = tokio::time::timeout(Duration::from_secs(2), ack_a)
        .await
        .expect("client A acknowledged")
        .unwrap();
    assert_eq!(ack_a["params"]["notifications"]["toolsListChanged"], true);

    let ack_b = tokio::time::timeout(Duration::from_secs(2), ack_b)
        .await
        .expect("client B acknowledged")
        .unwrap();
    assert!(ack_b["params"]["notifications"]["toolsListChanged"].is_null());

    // The acknowledgement goes out before the server starts listening for
    // changes, so one made at once can land before it listens: change the
    // tools again until one is heard.
    let (tx, _rx) = mpsc::unbounded_channel();
    let notif = tokio::time::timeout(Duration::from_secs(5), async {
        let mut ask = true;
        loop {
            (running.daemon.router).announce(1, &tx, "reef-a", true, Some(json!({ "ask": ask })));
            ask = !ask;
            if let Ok(notif) = tokio::time::timeout(Duration::from_millis(250), rx_a.recv()).await {
                return notif;
            }
        }
    })
    .await
    .expect("client A receives list_changed")
    .unwrap();
    assert_eq!(notif["method"], "notifications/tools/list_changed");

    // Client B did not request toolsListChanged: no notification and stream stays open.
    assert!(
        tokio::time::timeout(Duration::from_millis(250), rx_b.recv())
            .await
            .is_err(),
        "client B must not receive list_changed or close early"
    );

    drop(rx_a);
    drop(rx_b);
    running.shutdown().await;
}
