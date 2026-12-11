//! Slow steady proxied upload tests.

mod support;

use std::time::Duration;

use reef::{Device, ReefConfig};
use serde_json::json;
use support::{TOKEN, WAIT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn counting_upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                let (end, length) = loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..pos]);
                        let length: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().to_string())
                            })
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                        break (pos + 4, length);
                    }
                };
                while request.len() < end + length {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                }
                let received = (request.len() - end).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{received}",
                    received.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_steady_one_mib_proxied_upload_succeeds() {
    let url = counting_upstream().await;
    let proxy: reef::proxy::Config =
        serde_json::from_value(json!({ "targets": { "up": { "url": url } } })).unwrap();
    let device = Device {
        name: "test desktop".into(),
        token: TOKEN.into(),
    };
    let mut cfg = ReefConfig::new(Vec::new(), "cid_proxy_upload", vec![device]);
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.limits.hello_timeout = Duration::from_millis(150);
    cfg.search = Some(reef::search::Config::off());
    cfg.proxy = Some(proxy);
    let handle = reef::start(cfg).await.unwrap();

    const TOTAL: usize = 1024 * 1024;
    const PART: usize = 64 * 1024;
    let mut stream = TcpStream::connect(handle.addr).await.unwrap();
    let head = format!(
        "POST /api/proxy/up/upload HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: {TOTAL}\r\n\r\n",
        handle.addr
    );
    stream.write_all(head.as_bytes()).await.unwrap();

    // 16 x 64 KiB chunks spaced 30 ms apart: ~480 ms total (> 150 ms hello_timeout),
    // but each gap stays below the per-read idle timeout and total is within the
    // scaled Content-Length deadline (150 ms + 16 s).
    let chunk = vec![b'a'; PART];
    for _ in 0..(TOTAL / PART) {
        tokio::time::sleep(Duration::from_millis(30)).await;
        stream.write_all(&chunk).await.unwrap();
    }

    let mut reply = Vec::new();
    tokio::time::timeout(WAIT, stream.read_to_end(&mut reply))
        .await
        .expect("upload response")
        .unwrap();
    let reply = String::from_utf8_lossy(&reply);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(reply.ends_with(&TOTAL.to_string()), "{reply}");
}
