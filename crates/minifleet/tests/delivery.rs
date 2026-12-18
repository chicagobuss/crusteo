//! Scenarios against Burrows and a Reef this test starts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use burrow_daemon::{Config as BurrowConfig, Daemon, Running};
use burrow_provider::echo::EchoProvider;
use minifleet::{Config, Fleet, Report, run};

struct FleetUp {
    fleet: Fleet,
    burrows: Vec<(Arc<Daemon>, Running)>,
    reef: reef::ReefHandle,
    dirs: Vec<PathBuf>,
}

impl FleetUp {
    async fn stop(self) {
        drop(self.fleet);
        self.reef.stop();
        for (daemon, running) in self.burrows {
            running.shutdown().await;
            let _ = daemon.close();
        }
        for dir in self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn fleet_up() -> FleetUp {
    let root = std::env::temp_dir().join(format!(
        "minifleet-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let names = ["alpha", "beta", "gamma"];
    let mut burrows = Vec::new();
    let mut hosts = Vec::new();
    for name in names {
        let mut config = BurrowConfig::ephemeral();
        config.hostname = Some(name.into());
        config.timing.inbox_quiet = Duration::from_millis(250);
        config.timing.inbox_cap = Duration::from_millis(4_000);
        let daemon = Daemon::new(config);
        daemon.agents.register(Arc::new(EchoProvider {
            chunk_delay: Duration::from_millis(1),
            slow_delay: Duration::from_millis(3_000),
        }));
        let running = burrow_daemon::start(daemon.clone()).await.unwrap();
        hosts.push(fleet::HostConfig {
            id: reef::config::host_id(name),
            name: name.into(),
            endpoint: Some(running.local_addr.to_string()),
            password: None,
            disabled: false,
        });
        burrows.push((daemon, running));
    }
    let data = root.join("reef");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("reef-settings.json"),
        "{\"agent_routing\":true}\n",
    )
    .unwrap();
    let mut reef_config = reef::ReefConfig::new(hosts, "cid_minifleet_test", Vec::new());
    reef_config.open = true;
    reef_config.bind = "127.0.0.1:0".parse().unwrap();
    reef_config.data_dir = Some(data);
    let handle = reef::start(reef_config).await.unwrap();
    let addr = handle.addr;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if burrows
                .iter()
                .all(|(daemon, _)| daemon.router.reach() == burrow_daemon::router::Reach::On)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("routing did not turn on");
    let config = Config::parse(&format!(
        r#"{{
            "reef": "http://{addr}",
            "cwd": {},
            "inboxQuietMs": 250,
            "inboxCapMs": 4000,
            "hosts": {{"alpha": {{}}, "beta": {{}}, "gamma": {{}}}}
        }}"#,
        serde_json::Value::from(cwd.display().to_string())
    ))
    .unwrap();
    let fleet = Fleet::connect(config).await.unwrap();
    FleetUp {
        fleet,
        burrows,
        reef: handle,
        dirs: vec![root],
    }
}

fn assert_pass(report: &Report, name: &str) {
    let scenario = report
        .scenarios
        .iter()
        .find(|scenario| scenario.name == name)
        .unwrap_or_else(|| panic!("no {name} in {report:?}"));
    assert!(
        scenario.passed,
        "{name} failed: {}",
        serde_json::to_string_pretty(scenario).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn storm_busy_steer_stop_close_and_notices_pass() {
    let up = fleet_up().await;
    for name in ["storm", "busy", "steer", "stop", "close", "notices"] {
        let report = run(&up.fleet, name, None, None, Duration::from_secs(120)).await;
        assert_pass(&report, name);
    }
    up.stop().await;
}
