//! Providers found again while the daemon runs.
//!
//! Coding agents' CLIs are upgraded all the time, often by themselves, and
//! new models come with them. Each CLI's `--version` is looked at every
//! [`CHECK_EVERY`] (the CLI is run for it only when its file changed, see
//! [`burrow_provider::CachedVersion`]); when it changed (or a CLI turned up), the provider is
//! found again with its models and replaces the old one, and clients get a
//! `providers_snapshot_update`. Every [`PROBE_EVERY`], and when a client asks
//! (`refresh_providers_snapshot_request`), providers are probed again even
//! when the CLI is the same: an account can be offered a new model without an
//! upgrade.
//!
//! New sessions use the new provider. A running agent keeps its CLI until
//! it is idle and gets its next prompt, which restarts the CLI on the same
//! provider session ([`crate::agents::send`]).

use std::sync::Arc;
use std::time::Duration;

use burrow_provider::Discovery;
use tracing::{info, warn};

use crate::agents::publish_providers;
use crate::daemon::Daemon;

/// How often each CLI's `--version` is read.
pub const CHECK_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often providers are probed again with the CLI unchanged.
pub const PROBE_EVERY: Duration = Duration::from_secs(60 * 60);
/// How often providers still finding their models are looked at.
const LOADING_POLL: Duration = Duration::from_millis(250);

/// One provider's discovery, and what its CLI's `--version` said last.
pub struct Watched {
    discovery: Arc<Discovery>,
    stamp: Option<String>,
    /// Whether it has been looked for yet (at startup, not until its turn).
    looked: bool,
}

/// One provider looked for, as [`watched`] reports it.
pub struct Looked {
    pub id: String,
    /// Its CLI as given.
    pub program: Option<std::path::PathBuf>,
    /// What the CLI's `--version` said last (`None`: it would not run).
    pub stamp: Option<String>,
    /// False until it has been looked for at startup.
    pub looked: bool,
}

/// Starts finding each provider, one after another, and returns at once:
/// Burrow listens meanwhile, since some providers take many seconds to say
/// what they offer. Each provider is offered, and pushed to subscribers of
/// `providers_snapshot_update`, as soon as it is found; what needs a
/// provider not found yet waits for it ([`crate::agents::Agents::until_found`]).
/// Then keeps looking at them for as long as the daemon runs.
/// [`Agents::until_discovered`](crate::agents::Agents::until_discovered)
/// waits for the first look.
pub async fn start(daemon: &Arc<Daemon>, discoveries: Vec<Discovery>) {
    let discoveries: Vec<Arc<Discovery>> = discoveries.into_iter().map(Arc::new).collect();
    *daemon.agents.watched.lock().await = (discoveries.iter())
        .map(|discovery| Watched {
            discovery: discovery.clone(),
            stamp: None,
            looked: false,
        })
        .collect();
    daemon.agents.set_discovering(true);
    let daemon = daemon.clone();
    tokio::spawn(async move {
        for (index, discovery) in discoveries.iter().enumerate() {
            let (stamp, found) = blocking(discovery, true).await;
            if let Some(provider) = found {
                daemon.agents.register(provider);
                publish_providers(&daemon);
            }
            if let Some(entry) = daemon.agents.watched.lock().await.get_mut(index) {
                entry.stamp = stamp;
                entry.looked = true;
            }
        }
        // A provider pushed while it was still loading its models is pushed
        // again once they are in.
        while daemon.agents.any_loading() {
            tokio::time::sleep(LOADING_POLL).await;
        }
        publish_providers(&daemon);
        daemon.agents.set_discovering(false);
        info!(
            providers = ?daemon.agents.infos().iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
            "providers found"
        );
        let daemon = Arc::downgrade(&daemon);
        let probe_every = (PROBE_EVERY.as_secs() / CHECK_EVERY.as_secs()).max(1);
        let mut ticks = 0u64;
        loop {
            tokio::time::sleep(CHECK_EVERY).await;
            let Some(daemon) = daemon.upgrade() else {
                return;
            };
            ticks += 1;
            recheck(&daemon, None, ticks.is_multiple_of(probe_every)).await;
        }
    });
}

/// Each provider looked for, or to be looked for at startup.
pub async fn watched(daemon: &Daemon) -> Vec<Looked> {
    (daemon.agents.watched.lock().await.iter())
        .map(|w| Looked {
            id: w.discovery.id.clone(),
            program: w.discovery.program.clone(),
            stamp: w.stamp.clone(),
            looked: w.looked,
        })
        .collect()
}

/// Looks at the providers (`only` those named), finding again those whose
/// CLI changed, or all of them when `probe`. Publishes the providers
/// snapshot when what they offer changed, or always when `announce`.
pub async fn recheck(daemon: &Arc<Daemon>, only: Option<&[String]>, probe: bool) {
    recheck_announcing(daemon, only, probe, false).await;
}

/// How soon an unavailable provider may be probed again on demand.
pub const RECHECK_UNAVAILABLE_AFTER: Duration = Duration::from_secs(30);
/// How long an on-demand probe is waited for: an ACP probe's own limit.
const RECHECK_WAIT: Duration = Duration::from_secs(35);

/// A provider that is unavailable (its CLI signed out when it was probed,
/// say, and signed in since) is probed again when something needs it:
/// creating an agent, or inspecting the provider. At most every
/// [`RECHECK_UNAVAILABLE_AFTER`] per provider, and waited for, so the answer
/// is about the CLI as it is now, not as it was at the last hourly probe.
pub async fn recheck_if_unavailable(daemon: &Arc<Daemon>, id: &str) {
    let unavailable =
        |daemon: &Daemon| (daemon.agents.provider(id)).is_some_and(|p| p.unavailable().is_some());
    if !unavailable(daemon) {
        return;
    }
    {
        let mut rechecked = (daemon.agents.rechecked.lock()).unwrap_or_else(|p| p.into_inner());
        let now = std::time::Instant::now();
        if (rechecked.get(id)).is_some_and(|at| now.duration_since(*at) < RECHECK_UNAVAILABLE_AFTER)
        {
            return;
        }
        rechecked.insert(id.to_string(), now);
    }
    info!(provider = id, "unavailable; probing it again");
    recheck(daemon, Some(&[id.to_string()]), true).await;
    // A provider found again probes in the background.
    let _ = tokio::time::timeout(RECHECK_WAIT, async {
        while daemon.agents.provider(id).is_some_and(|p| p.loading()) {
            tokio::time::sleep(LOADING_POLL).await;
        }
    })
    .await;
}

/// `refresh_providers_snapshot_request`: probes the providers named, or
/// all, and pushes the snapshot once they are done, changed or not.
pub async fn refresh(daemon: &Arc<Daemon>, only: Option<&[String]>) {
    recheck_announcing(daemon, only, true, true).await;
}

async fn recheck_announcing(
    daemon: &Arc<Daemon>,
    only: Option<&[String]>,
    probe: bool,
    announce: bool,
) {
    // After the first look, which does not hold the lock.
    daemon.agents.until_discovered().await;
    // Held throughout, so two rechecks never find the same CLI at once.
    let mut watched = daemon.agents.watched.lock().await;
    let before = (daemon.agents.infos(), daemon.agents.clis());
    for entry in watched
        .iter_mut()
        .filter(|w| only.is_none_or(|ids| ids.contains(&w.discovery.id)))
    {
        let id = entry.discovery.id.clone();
        let (stamp, _) = blocking(&entry.discovery, false).await;
        let changed = stamp != entry.stamp;
        match &stamp {
            None if changed => {
                warn!(
                    provider = id,
                    "its CLI no longer runs; still offering what it had"
                )
            }
            None => {}
            Some(_) if !changed && !probe => {}
            Some(now) => {
                if changed {
                    info!(provider = id, was = ?entry.stamp, now, "its CLI changed; finding it again");
                }
                match blocking(&entry.discovery, true).await.1 {
                    Some(provider) if changed => daemon.agents.register(provider),
                    Some(provider) => daemon.agents.refresh(provider),
                    None => {
                        warn!(
                            provider = id,
                            "could not find it again; still offering what it had"
                        );
                        // Its stamp stays the old one: the next check looks
                        // again, and an upgrade is still one then.
                        continue;
                    }
                }
            }
        }
        entry.stamp = stamp;
    }
    drop(watched);
    while daemon.agents.any_loading() {
        tokio::time::sleep(LOADING_POLL).await;
    }
    if announce || (daemon.agents.infos(), daemon.agents.clis()) != before {
        publish_providers(daemon);
    }
    crate::agents::refresh_cli_versions(daemon);
}

/// The discovery's stamp and, when `find`, the provider, off the runtime's
/// threads: both run the CLI.
async fn blocking(
    discovery: &Arc<Discovery>,
    find: bool,
) -> (Option<String>, Option<Arc<dyn burrow_provider::Provider>>) {
    let discovery = discovery.clone();
    tokio::task::spawn_blocking(move || {
        let stamp = (discovery.stamp)();
        let found = (find && stamp.is_some())
            .then(|| (discovery.find)())
            .flatten();
        (stamp, found)
    })
    .await
    .unwrap_or((None, None))
}
