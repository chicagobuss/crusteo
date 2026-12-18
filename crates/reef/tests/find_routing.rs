//! `op::FIND` routing-off cancellation, pre-backend checks, and shared
//! admission limits with HTTP Find.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use burrow_daemon::find::{self, Verb};
use burrow_daemon::{Config, Daemon};
use burrow_protocol::routing::{code, op};
use reef::search::http::{self, Url};
use reef::{Device, ReefConfig, ReefHandle};
use serde_json::json;
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

struct HoldBackend {
    url: String,
    calls: Arc<AtomicUsize>,
    hung_up: Arc<AtomicUsize>,
    hung_up_notify: Arc<tokio::sync::Notify>,
    releases: Arc<Semaphore>,
}

impl HoldBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let hung_up = Arc::new(AtomicUsize::new(0));
        let hung_up_notify = Arc::new(tokio::sync::Notify::new());
        let releases = Arc::new(Semaphore::new(0));
        let (c, h, h_notify, r) = (
            calls.clone(),
            hung_up.clone(),
            hung_up_notify.clone(),
            releases.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (c, h, h_notify, r) = (c.clone(), h.clone(), h_notify.clone(), r.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    let len: usize = (head.lines())
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_string())
                        })
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    while buf.len() < end + len {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    c.fetch_add(1, Ordering::SeqCst);
                    let (mut read, mut write) = stream.split();
                    let mut byte = [0u8; 1];
                    let released = tokio::select! {
                        permit = r.acquire() => { permit.unwrap().forget(); true }
                        _ = read.read(&mut byte) => false,
                    };
                    if !released {
                        h.fetch_add(1, Ordering::SeqCst);
                        h_notify.notify_waiters();
                        return;
                    }
                    let body = json!({
                        "answer": "secret fleet answer",
                        "agents": [{ "host": "box", "agent_id": "agt_1", "reason": "x" }],
                        "hits": [],
                    })
                    .to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = write.write_all(reply.as_bytes()).await;
                    let _ = write.shutdown().await;
                });
            }
        });
        Self {
            url,
            calls,
            hung_up,
            hung_up_notify,
            releases,
        }
    }

    fn release(&self) {
        self.releases.add_permits(1);
    }

    async fn wait_hung_up(&self) {
        loop {
            let notified = self.hung_up_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.hung_up.load(Ordering::SeqCst) >= 1 {
                return;
            }
            notified.await;
        }
    }
}

async fn setup(backend: &HoldBackend) -> (burrow_daemon::Running, ReefHandle, Phone) {
    let running = burrow_daemon::start(Daemon::new(Config::ephemeral()))
        .await
        .unwrap();
    let hosts = vec![fleet::HostConfig {
        id: reef::config::host_id("box"),
        name: "box".into(),
        endpoint: Some(running.local_addr.to_string()),
        password: None,
        disabled: false,
    }];
    let device = Device {
        name: "test phone".into(),
        token: TOKEN.into(),
    };
    let mut config = ReefConfig::new(hosts, "cid_find_routing", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    let search_cfg: reef::search::Config = serde_json::from_value(json!({
        "default": "mock",
        "backends": {
            "mock": {
                "url": backend.url,
                "ask": true,
                "ask_concurrency": 1,
                "timeout_ms": 5_000,
                "ask_timeout_ms": 30_000,
            }
        }
    }))
    .unwrap();
    config.search = Some(search_cfg);
    let handle = reef::start(config).await.unwrap();
    let (mut phone, _) = Phone::connect(handle.addr, TOKEN).await;
    phone
        .until("host online", |p| {
            p.hosts.as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["name"] == "box" && h["state"] == "online")
            })
        })
        .await;
    phone
        .ask(json!({"type": "action", "action": "settings", "agent_routing": true}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !running.daemon.router.has_reef()
        || running.daemon.router.reach() != burrow_daemon::router::Reach::On
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (running, handle, phone)
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_routing_off_stops_inflight_and_queued_burrow_find() {
    let backend = HoldBackend::start().await;
    let (running, handle, mut phone) = setup(&backend).await;

    // First ask enters the backend and holds; second waits for ask_concurrency = 1.
    let first = tokio::spawn({
        let daemon = running.daemon.clone();
        async move {
            daemon
                .router
                .ask_any(
                    op::FIND,
                    json!({ "verb": "ask", "request": { "q": "first" } }),
                    Duration::from_secs(10),
                )
                .await
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while backend.calls.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = tokio::spawn({
        let daemon = running.daemon.clone();
        async move {
            daemon
                .router
                .ask_any(
                    op::FIND,
                    json!({ "verb": "ask", "request": { "q": "second" } }),
                    Duration::from_secs(10),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    // Turning routing off cancels both immediately without starting the second backend call.
    phone
        .ask(json!({"type": "action", "action": "settings", "agent_routing": false}))
        .await;
    let err1 = first.await.unwrap().unwrap_err();
    let err2 = second.await.unwrap().unwrap_err();
    assert_eq!(err1.code, code::OFF, "{err1:?}");
    assert_eq!(err2.code, code::OFF, "{err2:?}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while backend.hung_up.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    backend.release();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        1,
        "queued ask never started backend work after routing turned off"
    );

    handle.stop();
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn burrow_find_shares_reefs_request_size_and_admission_limits() {
    let backend = HoldBackend::start().await;
    let (running, handle, _phone) = setup(&backend).await;

    // Oversized op::FIND request (> 64 KiB) is refused as invalid.
    let big = "a".repeat(70 * 1024);
    let err = find::find(&running.daemon, Verb::Search, json!({ "q": big }))
        .await
        .unwrap_err();
    assert!(err.contains("big"), "{err}");

    // Hold all 64 Admission request slots via HTTP /api/ask.
    let base = Url::parse(&format!("http://{}", handle.addr)).unwrap();
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {TOKEN}")),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    let mut held_http = Vec::new();
    for i in 0..64 {
        let (base, headers) = (base.clone(), headers.clone());
        held_http.push(tokio::spawn(async move {
            loop {
                match http::request(&base, "POST", "/api/ask", &headers, br#"{"q":"hold"}"#).await {
                    Ok(mut resp) => {
                        let status = resp.status;
                        let _ = resp.all(1 << 20).await;
                        if status == 503 {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        }
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }));
        if i % 8 == 7 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while backend.calls.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Probe until all 64 Admission slots are held: an invalid JSON body fails
    // fast with 400 without touching the backend while room remains, and gets
    // 503 once every slot is taken.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for all 64 admission slots to fill"
        );
        if let Ok(mut resp) =
            http::request(&base, "POST", "/api/search", &headers, b"not-json").await
        {
            let status = resp.status;
            let _ = resp.all(1 << 20).await;
            if status == 503 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let refused = running
        .daemon
        .router
        .ask_any(
            op::FIND,
            json!({ "verb": "search", "request": { "q": "anything" } }),
            Duration::from_secs(15),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, code::RATE_LIMITED, "{refused:?}");

    for task in held_http {
        task.abort();
    }
    handle.stop();
    running.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnecting_burrow_cancels_inflight_fleet_find() {
    let backend = HoldBackend::start().await;
    let (running, handle, _phone) = setup(&backend).await;

    let daemon = running.daemon.clone();
    let ask_task = tokio::spawn(async move {
        let _ = daemon
            .router
            .ask_any(
                op::FIND,
                json!({ "verb": "ask", "request": { "q": "slow" } }),
                Duration::from_secs(10),
            )
            .await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while backend.calls.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Shutting down Burrow closes its link to Reef; Reef must cancel the Ask backend call promptly.
    let started = tokio::time::Instant::now();
    running.shutdown().await;
    let _ = ask_task.await;
    tokio::time::timeout(Duration::from_millis(200), backend.wait_hung_up())
        .await
        .expect("backend call cancelled promptly within 200 ms");
    assert!(started.elapsed() < Duration::from_millis(200));
    handle.stop();
}
