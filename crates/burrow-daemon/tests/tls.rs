//! `wss://` to a Burrow, with crusteo's client and the command line's.

use std::path::PathBuf;
use std::time::Duration;

use burrow_daemon::client::Client as CliClient;
use burrow_daemon::{Config, Daemon, Running, seed, start};
use paseo_client::{Client, Config as ClientConfig, ConnState, Event};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(10);

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("burrow-tls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn identity(&self) -> PathBuf {
        self.0.join("tls-identity.pem")
    }

    fn config(&self) -> Config {
        Config {
            home: Some(self.0.clone()),
            ..Config::ephemeral()
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn daemon() -> Running {
    let daemon = Daemon::new(Config::ephemeral());
    seed::demo(&daemon);
    start(daemon).await.expect("start")
}

#[tokio::test(flavor = "multi_thread")]
async fn crusteos_client_works_over_tls() {
    let running = daemon().await;
    let client = Client::connect(ClientConfig::new(running.tls_endpoint(), "cid_tls_test"));
    let events = client.events();
    let connected = async {
        loop {
            match events.recv().await.expect("events") {
                Event::State(ConnState::Connected(info)) => return info,
                _ => continue,
            }
        }
    };
    let info = tokio::time::timeout(WAIT, connected).await.expect("hello");
    assert_eq!(info.server_id, running.daemon.config.server_id);
    let agents = client
        .request(json!({"type": "fetch_agents_request"}))
        .await
        .expect("a request answered over TLS");
    assert_eq!(agents["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_port_takes_both_and_the_wrong_pin_takes_neither() {
    let running = daemon().await;
    let secure = CliClient::connect(&running.tls_endpoint()).await.unwrap();
    let plain = CliClient::connect(&running.local_addr.to_string())
        .await
        .unwrap();
    assert_eq!(secure.info["serverId"], plain.info["serverId"]);
    assert!(secure.url().starts_with("wss://"));

    let other = daemon().await;
    let imposter = format!("wss://{}?pin={}", other.local_addr, running.pin);
    let Err(err) = CliClient::connect(&imposter).await else {
        panic!("took another daemon's certificate");
    };
    assert!(err.contains("not the one pinned"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_pin() {
    let home = Home::new();
    let first = start(Daemon::new(home.config())).await.unwrap();
    let pin = first.pin;
    first.shutdown().await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.identity()).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
    let again = start(Daemon::new(home.config())).await.unwrap();
    assert_eq!(again.pin, pin);
    again.shutdown().await;
}

#[tokio::test]
async fn an_identity_it_cannot_read_is_not_replaced() {
    let home = Home::new();
    std::fs::write(home.identity(), "not a certificate").unwrap();
    assert!(start(Daemon::new(home.config())).await.is_err());
    assert_eq!(
        std::fs::read_to_string(home.identity()).unwrap(),
        "not a certificate"
    );
}
