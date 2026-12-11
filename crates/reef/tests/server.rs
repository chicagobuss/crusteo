//! The listener's gates: which Host names it answers, what a socket may
//! send before it signs in, how many strangers it holds, image tokens,
//! and stopping.

mod support;

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reef::{Device, ReefConfig, ReefHandle};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

const TOKEN: &str = "a+b/c=";

async fn reef(host_names: &[&str]) -> ReefHandle {
    let mut config = ReefConfig::new(
        Vec::new(),
        "cid_reef_test",
        vec![Device {
            name: "test phone".into(),
            token: TOKEN.into(),
        }],
    );
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.host_names = host_names.iter().map(|n| n.to_string()).collect();
    reef::start(config).await.unwrap()
}

/// A raw request with the Host header given; the status line back.
async fn status(addr: SocketAddr, path: &str, host: &str, upgrade: bool) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let extra = if upgrade {
        "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    } else {
        ""
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut response))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&response[..n])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn only_addresses_and_given_names_reach_the_reef() {
    let handle = reef(&["reef.example.test"]).await;
    let addr = handle.addr;
    let local = format!("127.0.0.1:{}", addr.port());
    assert!(status(addr, "/", &local, false).await.contains("200"));
    assert!(
        status(addr, "/", "reef.example.test", false)
            .await
            .contains("200")
    );
    // A page that rebinds its own name to Reef sends that name.
    for path in ["/", "/ws", "/image/ab?t=x", "/healthz"] {
        let line = status(addr, path, "rebound.example.com", path == "/ws").await;
        assert!(line.contains("403"), "{path}: {line}");
    }
    assert!(status(addr, "/ws", &local, true).await.contains("101"));
}

#[tokio::test(flavor = "multi_thread")]
async fn image_tokens_are_read_percent_decoded() {
    let handle = reef(&[]).await;
    let local = format!("127.0.0.1:{}", handle.addr.port());
    // The right token, as encodeURIComponent sends it: past the gate, to a
    // missing image.
    let right = status(handle.addr, "/image/ab?t=a%2Bb%2Fc%3D", &local, false).await;
    assert!(right.contains("404"), "{right}");
    let wrong = status(handle.addr, "/image/ab?t=a%2Bb", &local, false).await;
    assert!(wrong.contains("401"), "{wrong}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_big_first_frame_is_dropped_before_the_hello() {
    let handle = reef(&[]).await;
    let mut ws = support::connect_ws(handle.addr).await;
    let big = "x".repeat(2 * 1024 * 1024);
    let _ = ws.send(Message::text(big)).await;
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "Reef hung up");
    // A small hello still gets in.
    let mut ws = support::connect_ws(handle.addr).await;
    let hello = format!(r#"{{"type":"hello","v":0,"token":"{TOKEN}"}}"#);
    ws.send(Message::text(hello)).await.unwrap();
    let Some(Ok(Message::Text(welcome))) = ws.next().await else {
        panic!("no welcome")
    };
    assert!(welcome.as_str().contains("welcome"));
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_are_capped_and_leaving_frees_a_place() {
    let handle = reef(&[]).await;
    // Sixteen sockets that never say anything hold every place.
    let mut idle = Vec::new();
    for _ in 0..16 {
        idle.push(TcpStream::connect(handle.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut extra = TcpStream::connect(handle.addr).await.unwrap();
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), extra.read(&mut byte))
        .await
        .expect("turned away at once");
    assert!(matches!(read, Ok(0) | Err(_)), "the seventeenth is closed");
    drop(idle);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let local = format!("127.0.0.1:{}", handle.addr.port());
    assert!(
        status(handle.addr, "/healthz", &local, false)
            .await
            .contains("200")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_closes_the_listener() {
    let handle = reef(&[]).await;
    let addr = handle.addr;
    let local = format!("127.0.0.1:{}", addr.port());
    assert!(
        status(addr, "/healthz", &local, false)
            .await
            .contains("200")
    );
    handle.stop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(TcpStream::connect(addr).await.is_err(), "nothing listens");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_steady_reader_still_gets_the_whole_page() {
    let handle = reef(&[]).await;
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let mut stream = sock.connect(handle.addr).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
        handle.addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    // Read 8 KiB every 750 ms (~10.7 KB/s, below the ~24 KB/s that a 10 s total
    // deadline would cut off) for 12 s total, then drain the rest.
    let mut received = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    for _ in 0..16 {
        tokio::time::sleep(Duration::from_millis(750)).await;
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("read did not stall")
            .unwrap();
        assert!(n > 0, "server closed connection before 12s");
        received.extend_from_slice(&buf[..n]);
    }
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut received))
        .await
        .expect("remainder arrived")
        .unwrap();

    let split = received
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP headers present");
    let head = std::str::from_utf8(&received[..split]).unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    let content_length: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .expect("Content-Length header present");
    let body = &received[split + 4..];
    assert!(
        content_length >= 200_000,
        "unexpectedly small page: {content_length}"
    );
    assert_eq!(body.len(), content_length);
    let body_text = std::str::from_utf8(body).unwrap();
    assert!(body_text.trim_end().ends_with("</html>"));
}

async fn try_healthz(addr: SocketAddr, host: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(addr).await else {
        return false;
    };
    let request = format!("GET /healthz HTTP/1.1\r\nHost: {host}\r\n\r\n");
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }
    let mut response = vec![0u8; 256];
    let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut response)).await
    else {
        return false;
    };
    n > 0 && String::from_utf8_lossy(&response[..n]).contains("200")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_reads_nothing_is_dropped_and_frees_its_stranger_slot() {
    let mut config = ReefConfig::new(
        Vec::new(),
        "cid_reef_test",
        vec![Device {
            name: "test phone".into(),
            token: TOKEN.into(),
        }],
    );
    config.bind = "127.0.0.1:0".parse().unwrap();
    // Keep the 15 idle sockets held past the 12s deadline so /healthz only
    // succeeds once the silent GET / client frees its own slot.
    config.limits.hello_timeout = Duration::from_secs(60);
    let handle = reef::start(config).await.unwrap();

    let mut idle = Vec::new();
    for _ in 0..15 {
        idle.push(TcpStream::connect(handle.addr).await.unwrap());
    }
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    let mut silent = sock.connect(handle.addr).await.unwrap();
    let local = format!("127.0.0.1:{}", handle.addr.port());
    let request = format!("GET / HTTP/1.1\r\nHost: {local}\r\n\r\n");
    silent.write_all(request.as_bytes()).await.unwrap();
    let started = tokio::time::Instant::now();

    tokio::time::sleep(Duration::from_millis(200)).await;

    // The 15 idle sockets stay held for 60s, so /healthz answering within 12s
    // proves the silent GET / client freed its stranger slot whether the
    // kernel send buffer absorbed the page or respond timed out after 10s.
    let deadline = started + Duration::from_secs(12);
    loop {
        if tokio::time::Instant::now() >= deadline {
            panic!("silent GET / client still held stranger slot after 12s");
        }
        if try_healthz(handle.addr, &local).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(idle);
    drop(silent);
}
