//! A TCP proxy that makes the path to a Burrow worse: delay, jitter, stalls
//! and dropped connections. A Reef pointed at a Burrow through it sees a bad link.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[derive(Clone, Debug)]
pub struct ProxyOpts {
    pub listen: SocketAddr,
    pub to: SocketAddr,
    pub delay: Duration,
    pub jitter: Duration,
    pub stall_every: Option<Duration>,
    pub stall_for: Duration,
    pub drop_every: Option<Duration>,
}

pub struct Proxy {
    pub local: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }
}

impl Proxy {
    pub async fn start(opts: ProxyOpts) -> std::io::Result<Self> {
        let listener = TcpListener::bind(opts.listen).await?;
        let local = listener.local_addr()?;
        let (shutdown, mut stop) = watch::channel(false);
        let opts = Arc::new(opts);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => return,
                    accepted = listener.accept() => {
                        let Ok((client, _)) = accepted else { continue };
                        let (opts, stop) = (Arc::clone(&opts), stop.clone());
                        tokio::spawn(async move {
                            let _ = carry(client, &opts, stop).await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            local,
            shutdown,
            task,
        })
    }
}

async fn carry(
    mut client: TcpStream,
    opts: &ProxyOpts,
    mut stop: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut upstream = TcpStream::connect(opts.to).await?;
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let started = Instant::now();
    let (mut client_read, mut client_write) = client.split();
    let (mut upstream_read, mut upstream_write) = upstream.split();
    let toward_up = forward(
        &mut client_read,
        &mut upstream_write,
        opts,
        started,
        stop.clone(),
    );
    let toward_client = forward(
        &mut upstream_read,
        &mut client_write,
        opts,
        started,
        stop.clone(),
    );
    tokio::select! {
        _ = stop.changed() => {}
        _ = toward_up => {}
        _ = toward_client => {}
        _ = drop_after(opts.drop_every) => {}
    }
    Ok(())
}

async fn drop_after(every: Option<Duration>) {
    match every {
        Some(every) => tokio::time::sleep(every).await,
        None => std::future::pending::<()>().await,
    }
}

async fn forward(
    read: &mut (impl AsyncReadExt + Unpin),
    write: &mut (impl AsyncWriteExt + Unpin),
    opts: &ProxyOpts,
    started: Instant,
    mut stop: watch::Receiver<bool>,
) {
    let mut buf = [0u8; 8192];
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            read = read.read(&mut buf) => {
                let count = match read {
                    Ok(0) | Err(_) => return,
                    Ok(count) => count,
                };
                if let Some(left) = stall_left(opts, started) {
                    tokio::time::sleep(left).await;
                }
                let pause = opts.delay + jitter(opts.jitter);
                if !pause.is_zero() {
                    tokio::time::sleep(pause).await;
                }
                if write.write_all(&buf[..count]).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// How long the current stall has left, when the byte stream is inside one.
fn stall_left(opts: &ProxyOpts, started: Instant) -> Option<Duration> {
    let every = opts.stall_every?;
    if opts.stall_for.is_zero() {
        return None;
    }
    let cycle = every.saturating_add(opts.stall_for);
    if cycle.is_zero() {
        return None;
    }
    let at = Duration::from_millis((started.elapsed().as_millis() % cycle.as_millis()) as u64);
    (at >= every).then(|| cycle.saturating_sub(at))
}

fn jitter(max: Duration) -> Duration {
    let max = max.as_millis() as u64;
    if max == 0 {
        return Duration::ZERO;
    }
    static STEP: AtomicU64 = AtomicU64::new(1);
    let step = STEP.fetch_add(1, Ordering::Relaxed);
    Duration::from_millis(step % (max + 1))
}
