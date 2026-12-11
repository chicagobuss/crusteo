//! Each host's link health on the lists a desktop and a phone already read.

mod support;

use reef::fake::FakeDaemon;
use serde_json::Value;
use support::*;

async fn hosts(addr: std::net::SocketAddr) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /api/hosts HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..end]);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    serde_json::from_slice(&response[end + 4..]).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hosts_link_is_up_and_a_drop_is_counted() {
    let daemon = FakeDaemon::start("srv_link").await.unwrap();
    let addr = reef_with(&[("example-a", &daemon)]).await;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .until("the host online", |p| {
            p.hosts[0]["state"] == "online" && p.hosts[0]["link"]["state"] == "connected"
        })
        .await;
    let since = phone.hosts[0]["link"]["connectedSince"]
        .as_i64()
        .expect("connectedSince");
    assert!(since > 0);
    assert_eq!(phone.hosts[0]["link"]["dropsLastHour"], 0);
    assert_eq!(phone.hosts[0]["link"]["drops24h"], 0);

    let listed = hosts(addr).await;
    assert_eq!(listed["hosts"][0]["name"], "example-a");
    assert_eq!(listed["hosts"][0]["link"]["state"], "connected");
    assert_eq!(listed["hosts"][0]["link"]["dropsLastHour"], 0);
    assert!(listed["hosts"][0]["password"] == false);

    daemon.drop_connections();
    phone
        .until("a drop", |p| {
            p.hosts[0]["link"]["dropsLastHour"].as_u64().unwrap_or(0) >= 1
        })
        .await;
    let dropped = hosts(addr).await;
    let link = &dropped["hosts"][0]["link"];
    assert!(link["dropsLastHour"].as_u64().unwrap() >= 1, "{link}");
    assert!(link["drops24h"].as_u64().unwrap() >= 1, "{link}");

    phone
        .until("back, on a new connection", |p| {
            p.hosts[0]["link"]["state"] == "connected"
                && p.hosts[0]["link"]["connectedSince"].as_i64().unwrap_or(0) > since
        })
        .await;
    let again = hosts(addr).await;
    assert!(again["hosts"][0]["link"]["dropsLastHour"].as_u64().unwrap() >= 1);
    assert!(
        again["hosts"][0]["link"]["connectedSince"]
            .as_i64()
            .unwrap()
            > since
    );
}
