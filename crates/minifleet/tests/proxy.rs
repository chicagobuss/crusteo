//! Delay and a dropped connection are visible through the proxy.

use std::time::{Duration, Instant};

use minifleet::{Proxy, ProxyOpts};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn upstream() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let _ = stream.write_all(b"ready").await;
                let mut buf = [0u8; 64];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {
                            if stream.write_all(b"x").await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_delay_is_visible_on_the_first_bytes() {
    let to = upstream().await;
    let proxy = Proxy::start(ProxyOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        to,
        delay: Duration::from_millis(200),
        jitter: Duration::ZERO,
        stall_every: None,
        stall_for: Duration::ZERO,
        drop_every: None,
    })
    .await
    .unwrap();
    let started = Instant::now();
    let mut client = TcpStream::connect(proxy.local).await.unwrap();
    let mut buf = [0u8; 5];
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ready");
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "arrived in {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_drop_closes_the_connection() {
    let to = upstream().await;
    let proxy = Proxy::start(ProxyOpts {
        listen: "127.0.0.1:0".parse().unwrap(),
        to,
        delay: Duration::ZERO,
        jitter: Duration::ZERO,
        stall_every: None,
        stall_for: Duration::ZERO,
        drop_every: Some(Duration::from_millis(300)),
    })
    .await
    .unwrap();
    let started = Instant::now();
    let mut client = TcpStream::connect(proxy.local).await.unwrap();
    let mut buf = [0u8; 5];
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ready");
    let _ = client.write_all(b"ping").await;
    let mut saw_end = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), client.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                saw_end = true;
                break;
            }
            Err(_) => saw_end = true,
            Ok(Ok(_)) => {}
        }
    }
    assert!(saw_end, "the proxy did not drop the connection");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drop took {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "dropped too soon: {:?}",
        started.elapsed()
    );
}
