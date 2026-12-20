//! The `reef` command: keeps a Paseo fleet current and serves phones.
//!
//! `reef <hosts.json>` connects to every host in the file.
//! `reef --demo` serves a made-up fleet from fake daemons inside
//! the process instead, contacting nothing, to try Skiff.

use std::time::Duration;

use fleet::HostConfig;
use serde_json::json;

use crate::config::{self, Device};
use crate::extension::Make;
use crate::{ReefConfig, fake};

/// Runs the command until it ends, with the extension `make` makes.
#[tokio::main]
pub async fn run(make: Option<Make>) {
    let args = match config::parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(problem) => {
            if !problem.is_empty() {
                eprintln!("reef: {problem}\n");
            }
            eprint!("{}", config::USAGE);
            std::process::exit(2);
        }
    };
    if args.version {
        println!("reef {}", crate::VERSION);
        return;
    }
    let done = if args.pin {
        print_pin(&args)
    } else {
        serve(args, make).await
    };
    if let Err(problem) = done {
        eprintln!("reef: {problem}");
        std::process::exit(1);
    }
}

fn print_pin(args: &config::Args) -> Result<(), String> {
    let dir = args.data_dir();
    let identity = burrow_tls::Identity::existing_in(&dir).map_err(|err| err.to_string())?;
    let identity =
        identity.ok_or_else(|| format!("no Reef with TLS has run on {} yet", dir.display()))?;
    println!("{}", identity.pin());
    Ok(())
}

async fn serve(args: config::Args, make: Option<Make>) -> Result<(), String> {
    let data_dir = args.data_dir();
    let (hosts, client_id) = if args.demo {
        (demo_fleet().await?, paseo_client::generate_client_id())
    } else {
        let path = args.hosts_file.as_deref().ok_or("no hosts file given")?;
        (config::read_hosts(path)?, config::client_id(&data_dir)?)
    };
    let devices = match &args.token {
        // An open Reef asks no phone for a token.
        None if args.open => Vec::new(),
        Some(token) => vec![Device {
            name: "command line".into(),
            token: token.clone(),
        }],
        None if args.demo => vec![Device {
            name: "demo".into(),
            token: config::new_token()?,
        }],
        None => {
            let (devices, made) = config::devices(&data_dir)?;
            if let Some(device) = made {
                println!("New device token for \"{}\": {}", device.name, device.token);
                println!(
                    "It is kept in {}.",
                    config::tokens_path(&data_dir).display()
                );
            } else {
                println!(
                    "{} device token(s) in {}.",
                    devices.len(),
                    config::tokens_path(&data_dir).display()
                );
            }
            devices
        }
    };
    if args.open {
        eprintln!(
            "reef: open: no device token needed; anyone who can reach {} can act on agents.",
            args.bind.ip()
        );
    } else if !args.bind.ip().is_loopback() {
        eprintln!(
            "reef: listening on {}: any device on that network with a token can act on agents.",
            args.bind.ip()
        );
    }
    // Find and the proxy, from the data dir; the demo searches a built-in
    // index in memory.
    let (search, proxy) = if args.demo {
        (crate::search::Config::default(), Default::default())
    } else {
        (
            config::search_config(&data_dir)?,
            config::proxy_config(&data_dir)?,
        )
    };
    let mut reef_config = ReefConfig {
        search: Some(search),
        proxy: Some(proxy),
        open: args.open,
        bind: args.bind,
        require_tls: args.require_tls,
        // The demo keeps its settings in memory.
        data_dir: (!args.demo).then(|| data_dir.clone()),
        hosts_file: args.hosts_file.clone().filter(|_| !args.demo),
        host_names: args.host_names.clone(),
        usage: args.usage.clone(),
        // The demo records only into a dir it is given.
        record_dir: args.data_dir.clone().filter(|_| args.demo),
        extension: make.map(|make| make(&data_dir)),
        ..ReefConfig::new(hosts, client_id, devices.clone())
    };
    if args.demo {
        // The demo's CLI upgrades are told within seconds, not minutes.
        reef_config.limits.updates = Duration::from_secs(8);
    }
    let names: Vec<String> = reef_config
        .hosts
        .iter()
        .map(|h| {
            if h.disabled {
                format!("{} (paused)", h.name)
            } else {
                h.name.clone()
            }
        })
        .collect();
    let handle = crate::start(reef_config)
        .await
        .map_err(|err| format!("cannot listen on {}: {err}", args.bind))?;
    println!(
        "reef {} listening on http://{}",
        crate::VERSION,
        handle.addr
    );
    let port = handle.addr.port();
    let desktop = match handle.addr.ip().is_unspecified() {
        true => format!("<this machine's address>:{port}"),
        false => handle.addr.to_string(),
    };
    println!(
        "For the desktop app, encrypted: https://{desktop}?pin={}",
        handle.pin
    );
    println!("Hosts: {}", names.join(", "));
    if args.open {
        let here = if args.require_tls {
            " on this machine"
        } else {
            ""
        };
        println!("Open http://{}{here} to use it.", handle.addr);
    } else if args.demo || args.token.is_some() {
        println!(
            "Open http://{}/#token={} on this machine to try it.",
            handle.addr, devices[0].token
        );
    }
    handle.wait().await;
    Ok(())
}

/// Made-up accounts' usage, as three of the demo daemons report it. One
/// account is on two, so it shows once; one failed its latest read.
fn demo_usage(daemon: &fake::FakeDaemon, prefix: &str) {
    const HOUR: i64 = 3_600;
    let shared = fake::usage_report(
        "codex:team",
        "codex",
        "team@example.com",
        "Pro",
        &[
            ("five_hour", "5h", 64., 2 * HOUR),
            ("seven_day", "Weekly", 88., 30 * HOUR),
        ],
    );
    let reports = match prefix {
        "a" => vec![
            fake::usage_report(
                "claude:work",
                "claude",
                "sam@work.example",
                "Max",
                &[
                    ("five_hour", "5h", 22., 3 * HOUR),
                    ("seven_day", "Weekly", 41., 4 * 24 * HOUR),
                ],
            ),
            shared,
        ],
        "b" => vec![
            fake::usage_report(
                "claude:home",
                "claude",
                "sam@home.example",
                "Pro",
                &[
                    ("five_hour", "5h", 7., HOUR),
                    ("seven_day", "Weekly", 63., 2 * 24 * HOUR),
                ],
            ),
            fake::usage_report(
                "gemini:home",
                "gemini",
                "sam@home.example",
                "AI Pro",
                // Grouped by model as Gemini's limits are.
                &[
                    (
                        "gemini-weekly",
                        "Gemini Models (weekly)",
                        42.,
                        3 * 24 * HOUR,
                    ),
                    ("gemini-5h", "Gemini Models (5h)", 0., 5 * HOUR),
                    (
                        "3p-weekly",
                        "Claude and GPT models (weekly)",
                        0.,
                        7 * 24 * HOUR,
                    ),
                    ("argon-weekly", "Gemini 4 Argon (weekly)", 75., 58 * HOUR),
                ],
            ),
            shared,
        ],
        // An account whose latest read failed, as Paseo 0.12 reports it:
        // its last good numbers, from seven minutes before.
        "c" => vec![fake::usage_failure(
            &fake::usage_report(
                "codex:personal",
                "codex",
                "sam@home.example",
                "Plus",
                &[
                    ("five_hour", "5h", 35., 4 * HOUR),
                    ("seven_day", "Weekly", 52., 3 * 24 * HOUR),
                ],
            ),
            "Rate limited",
            Some(7 * 60),
        )],
        _ => return,
    };
    daemon.set_usage_reports(reports);
}

/// Two fake daemons with the test fleet, and a little activity: every
/// few seconds the running agent streams a sentence.
async fn demo_fleet() -> Result<Vec<HostConfig>, String> {
    let mut hosts = Vec::new();
    let mut daemons = Vec::new();
    // Four hosts and about ninety agents, enough to show grouping and a
    // board of columns.
    for (name, prefix, many) in [
        ("demo-a", "a", 14),
        ("demo-b", "b", 22),
        ("demo-c", "c", 26),
        ("demo-d", "d", 20),
    ] {
        let daemon = fake::FakeDaemon::start(name)
            .await
            .map_err(|err| format!("demo daemon: {err}"))?;
        if prefix == "a" {
            // A Paseo 0.12 host, with a background workspace.
            daemon.set_background_workspaces(true);
            fake::seed(&daemon, prefix);
            fake::seed_tiers(&daemon, prefix);
            fake::seed_agent_messages(&daemon, prefix);
            fake::seed_images(&daemon, "agt_a_orch");
            // It waits on the subagent it asked.
            daemon.patch_agent("agt_a_orch", serde_json::json!({"waitingOn": 1}));
            fake::seed_background(&daemon, prefix);
        }
        fake::seed_many(&daemon, prefix, many);
        demo_usage(&daemon, prefix);
        hosts.push(HostConfig {
            id: config::host_id(name),
            name: name.into(),
            endpoint: Some(daemon.endpoint()),
            password: None,
            disabled: false,
        });
        daemons.push(daemon);
    }
    // Claude Code upgrades itself on three of the four hosts, a few seconds
    // apart, one of them adding a model, as a Burrow reports it.
    let upgrading = daemons[..3].to_vec();
    tokio::spawn(async move {
        for (daemon, wait, new_model) in [
            (upgrading[1].clone(), 20, true),
            (upgrading[2].clone(), 6, true),
            (upgrading[0].clone(), 40, true),
        ] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            daemon.update_providers(fake::providers_upgraded("2.1.320", new_model));
        }
    });
    let daemon = daemons[0].clone();
    // Now and then an agent elsewhere runs a turn and replies, so the
    // newest-first list moves.
    let others = daemons[1..].to_vec();
    tokio::spawn(async move {
        let mut n = 0usize;
        loop {
            tokio::time::sleep(Duration::from_secs(9)).await;
            n += 1;
            let daemon = &others[n % others.len()];
            let prefix = ["b", "c", "d"][n % others.len()];
            let agent = format!("agt_{prefix}_m{}", (n * 5) % 12);
            daemon.start_turn(&agent, &fleet::clock::now_iso());
            tokio::time::sleep(Duration::from_secs(4)).await;
            let reply = [
                "Checked again: still green.",
                "Pushed the follow-up fix.",
                "Waiting on review now.",
            ][n % 3];
            daemon.finish_turn(&agent, &fleet::clock::now_iso(), reply);
        }
    });
    tokio::spawn(async move {
        let words =
            "Reading the contributing notes, then the build steps, then the first-issue labels. ";
        let mut n = 0u64;
        // A turn of a few words every half minute, so turn-finished
        // notifications show too.
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            n += 1;
            let at = fleet::clock::now_iso();
            match n % 10 {
                0 => daemon.start_turn("agt_a_run", &at),
                9 => daemon.finish_turn("agt_a_run", &at, "Finished another pass over the guide."),
                _ => {
                    let word = words.split(' ').nth((n % 12) as usize).unwrap_or("and");
                    daemon.stream_row(
                        "agt_a_run",
                        &daemon.current_turn("agt_a_run"),
                        &at,
                        json!({"type": "assistant_message", "text": format!("{word} "),
                               "messageId": format!("demo-reply-{}", n / 10)}),
                    );
                }
            }
        }
    });
    Ok(hosts)
}
