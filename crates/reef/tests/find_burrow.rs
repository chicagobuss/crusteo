//! Find through Reef from a connected Burrow (`op::FIND`): refused while
//! routing is off, and answered from Reef's search core once routing is on.

mod support;

use std::time::Duration;

use burrow_daemon::find::{self, Verb};
use burrow_daemon::{Config, Daemon};
use reef::{Device, ReefConfig};
use serde_json::json;
use support::*;

#[tokio::test(flavor = "multi_thread")]
async fn burrow_find_through_reef_follows_routing() {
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
    let mut config = ReefConfig::new(hosts, "cid_reef_find_burrow", vec![device]);
    config.bind = "127.0.0.1:0".parse().unwrap();
    config.search = Some(reef::search::Config::default());
    let addr = reef::start(config).await.unwrap().addr;
    let (mut phone, _) = Phone::connect(addr, TOKEN).await;
    phone
        .until("host online", |p| {
            p.hosts.as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["name"] == "box" && h["state"] == "online")
            })
        })
        .await;

    // Wait until Burrow sees the Reef router announcement (routing off).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !running.daemon.router.has_reef() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "burrow never saw Reef"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // With routing off, Reef refuses op::FIND and does not advertise find.
    assert!(running.daemon.router.find_offer().is_none());
    let err = find::find(&running.daemon, Verb::Search, json!({ "q": "anything" }))
        .await
        .expect_err("refused while routing is off");
    assert!(err.contains("does not offer Find"), "{err}");

    // Turn routing on: Reef re-announces with `find` and answers op::FIND.
    phone
        .ask(json!({"type": "action", "action": "settings", "agent_routing": true}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while running.daemon.router.find_offer().is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "burrow never received find offer"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let offer = running.daemon.router.find_offer().unwrap();
    assert_eq!(offer["index"], "ok", "{offer}");

    let answer = find::find(&running.daemon, Verb::Search, json!({ "q": "anything" }))
        .await
        .expect("answered");
    assert!(answer["hits"].is_array(), "{answer}");

    // An invalid request returns an invalid error, not a crash.
    let err = find::find(&running.daemon, Verb::Search, json!({ "q": 123 }))
        .await
        .expect_err("non-string q rejected");
    assert!(!err.is_empty());

    running.shutdown().await;
}
