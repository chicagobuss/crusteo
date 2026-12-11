//! `minifleet run storm` and `minifleet proxy`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use minifleet::{Config, Fleet, Proxy, ProxyOpts, run};

#[derive(Parser)]
#[command(
    name = "minifleet",
    about = "Drive message-delivery scenarios against a Burrow fleet reached through Reef"
)]
struct Cli {
    /// `minifleet.json`, with the reef url and the hosts by reef name.
    #[arg(long, global = true, default_value = "minifleet.json")]
    config: PathBuf,
    /// Print the report as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one scenario (`storm`, `busy`, `steer`, `stop`, `close`, `restart`,
    /// `notices`, `soak`), or `all` except soak unless `--minutes` is set.
    Run {
        name: String,
        /// How long `soak` runs.
        #[arg(long)]
        minutes: Option<u64>,
        /// One JSON object per round: the agents it used and when each step happened.
        #[arg(long)]
        trace: Option<PathBuf>,
        /// After an unavailable round, how long to wait for a host to answer
        /// and for its acknowledged sends to be checked.
        #[arg(long, default_value_t = 120)]
        late_check_s: u64,
    },
    /// A TCP proxy that delays, stalls and drops the byte stream.
    Proxy {
        #[arg(long)]
        listen: String,
        #[arg(long)]
        to: String,
        #[arg(long, default_value_t = 0)]
        delay_ms: u64,
        #[arg(long, default_value_t = 0)]
        jitter_ms: u64,
        #[arg(long)]
        stall_every_s: Option<u64>,
        #[arg(long)]
        stall_for_s: Option<u64>,
        #[arg(long)]
        drop_every_s: Option<u64>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("minifleet: {error}");
            return ExitCode::from(2);
        }
    };
    match runtime.block_on(run_cli(cli)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("minifleet: {error}");
            ExitCode::from(2)
        }
    }
}

async fn run_cli(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Run {
            name,
            minutes,
            trace,
            late_check_s,
        } => {
            let config = Config::load(&cli.config)?;
            let fleet = Fleet::connect(config).await?;
            let report = run(
                &fleet,
                &name,
                minutes,
                trace.as_deref(),
                Duration::from_secs(late_check_s),
            )
            .await;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                print!("{}", report.text());
            }
            Ok(if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        Command::Proxy {
            listen,
            to,
            delay_ms,
            jitter_ms,
            stall_every_s,
            stall_for_s,
            drop_every_s,
        } => {
            let listen = parse_addr(&listen, "--listen")?;
            let to = parse_addr(&to, "--to")?;
            if stall_every_s.is_some() != stall_for_s.is_some() {
                return Err("--stall-every-s and --stall-for-s are set together".into());
            }
            let proxy = Proxy::start(ProxyOpts {
                listen,
                to,
                delay: Duration::from_millis(delay_ms),
                jitter: Duration::from_millis(jitter_ms),
                stall_every: stall_every_s.map(Duration::from_secs),
                stall_for: stall_for_s.map(Duration::from_secs).unwrap_or_default(),
                drop_every: drop_every_s.map(Duration::from_secs),
            })
            .await
            .map_err(|error| error.to_string())?;
            eprintln!("minifleet proxy on {}", proxy.local);
            let _ = tokio::signal::ctrl_c().await;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn parse_addr(text: &str, flag: &str) -> Result<SocketAddr, String> {
    text.parse()
        .map_err(|_| format!("{flag} needs a host:port, not {text}"))
}
