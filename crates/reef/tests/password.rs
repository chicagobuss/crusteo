//! A Burrow with a password, as Reef reaches it: with the host's saved
//! password it is online; without one, or with a wrong one, it is refused
//! and says why, rather than retried as if it were down.

mod support;

use burrow_daemon::auth::Password;
use burrow_daemon::{Config, Daemon};
use reef::{Device, ReefConfig};
use support::*;

#[tokio::test(flavor = "multi_thread")]
async fn reef_gives_a_burrow_the_hosts_password() {
    let mut config = Config::ephemeral();
    config.password = Password::new("hunter2");
    let running = burrow_daemon::start(Daemon::new(config)).await.unwrap();
    let host = |name: &str, password: Option<&str>| fleet::HostConfig {
        id: reef::config::host_id(name),
        name: name.into(),
        endpoint: Some(running.local_addr.to_string()),
        password: password.map(str::to_string),
        disabled: false,
    };
    let hosts = vec![
        host("right", Some("hunter2")),
        host("wrong", Some("hunter3")),
        host("none", None),
    ];
    let device = Device {
        name: "test phone".into(),
        token: TOKEN.into(),
    };
    let mut config = ReefConfig::new(hosts, "cid_reef_password", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    let addr = reef::start(config).await.unwrap().addr;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    let state = |phone: &Phone, name: &str| {
        let hosts = phone.hosts.as_array().cloned().unwrap_or_default();
        (hosts.into_iter()).find(|h| h["name"] == name)
    };
    phone
        .until("each host settled", |p| {
            ["right", "wrong", "none"]
                .iter()
                .all(|name| state(p, name).is_some_and(|h| h["state"] != "connecting"))
        })
        .await;
    let right = state(&phone, "right").unwrap();
    assert_eq!(right["state"], "online", "{right}");
    let wrong = state(&phone, "wrong").unwrap();
    assert_eq!(wrong["state"], "refused", "{wrong}");
    assert_eq!(wrong["reason"], "The daemon refused this host's password");
    let none = state(&phone, "none").unwrap();
    assert_eq!(none["state"], "refused", "{none}");
    assert_eq!(
        none["reason"],
        "The daemon wants a password; this host has none saved"
    );
    running.shutdown().await;
}
