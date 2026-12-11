//! The daemons' side of recording ([`crate::record`]): following every
//! agent, and reading the pages the recorder asks for.

use serde_json::json;

use super::{Upstream, guarded};
use crate::config::host_id;
use crate::record::{self, Key, Read, event::Context};
use crate::search::backfill::{Landed, Step};

/// Entries per page when catching an agent up.
const PAGE: u32 = 200;

impl Upstream {
    /// About once a second: `record.json` again if it changed, the reads
    /// due, the sinks' next batches, the cursors they moved.
    pub fn record_tick(&mut self) {
        // New settings: follow every agent, or stop, and start any new
        // sink at each agent's end.
        if self.record.reload() {
            let hosts: Vec<String> = self.links.keys().cloned().collect();
            for host in hosts {
                self.resubscribe_timelines(&host, false);
                self.record_host_ready(&host);
            }
        }
        // Deletions are asked about for Find even when nothing records.
        self.record_sync_seen();
        self.record_checks();
        self.record_flush_gone();
        self.record_save_seen();
        if !self.record.following() {
            return;
        }
        self.record_reads();
        self.record_backfill();
        self.record.pump();
        self.record.save();
    }

    /// The next page of history for Find's index on each connected host
    /// whose turn it is ([`crate::search::backfill`]).
    fn record_backfill(&mut self) {
        // Not while the index is not fed (`record.json` does not read).
        if !self.record.feeds_index() {
            return;
        }
        let Some(backfill) = self.record.backfill.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let mut due = Vec::new();
        for (host, link) in &self.links {
            if !link.sync.online() {
                continue;
            }
            let Some(listed) = self.fleet.host(&host_id(host)) else {
                continue;
            };
            if !listed.directory.agents_hydrated {
                continue;
            }
            let agents = listed.directory.agents.keys().map(String::as_str);
            if let Some((agent, step)) = backfill.due(host, agents, now) {
                due.push(((host.clone(), agent), step));
            }
        }
        for (key, step) in due {
            self.backfill_read(key, step);
        }
    }

    fn backfill_read(&mut self, key: Key, step: Step) {
        let page = self.record.backfill.as_ref().map_or(1, |b| b.page);
        let Some(link) = self.links.get(&key.0).filter(|link| link.sync.online()) else {
            if let Some(backfill) = self.record.backfill.as_mut() {
                backfill.failed(&key, std::time::Instant::now());
            }
            return;
        };
        let message = match &step {
            Step::Bounds => json!({
                "type": "fetch_agent_timeline_request", "agentId": key.1, "direction": "tail",
                "limit": 1, "projection": "projected",
            }),
            Step::After { epoch, seq } => json!({
                "type": "fetch_agent_timeline_request", "agentId": key.1, "direction": "after",
                "cursor": { "epoch": epoch, "seq": seq }, "limit": page,
                "projection": "projected",
            }),
        };
        let reply = guarded(&link.client, message);
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = reply
                .await
                .and_then(|payload| match payload["error"].as_str() {
                    Some(error) => Err(error.to_string()),
                    None => Ok(payload),
                });
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.backfill_page(key, step, result)
            }));
        });
    }

    /// A page of history: its records made and scrubbed as the index's sink
    /// scrubs, then written to the index with how far the backfill got, all
    /// off this task. One page per host at a time, so what waits is bounded.
    fn backfill_page(&mut self, key: Key, step: Step, result: Result<serde_json::Value, String>) {
        let now = std::time::Instant::now();
        let Some(backfill) = self.record.backfill.as_ref() else {
            return;
        };
        let (progress, entries, epoch) = match backfill.landed(&key, &step, result) {
            Landed::Failed(err) => {
                eprintln!("reef: Find's history of {}/{}: {err}", key.0, key.1);
                if let Some(backfill) = self.record.backfill.as_mut() {
                    backfill.failed(&key, now);
                }
                return;
            }
            Landed::Begin(progress) => (progress, Vec::new(), String::new()),
            Landed::Page {
                epoch,
                entries,
                progress,
            } => (progress, entries, epoch),
        };
        // The index's scrubbing as it is now; none, and the page waits.
        let (Some(chain), Some(index)) = (
            self.record.chain_of(crate::search::SINK),
            backfill.index.clone(),
        ) else {
            if let Some(backfill) = self.record.backfill.as_mut() {
                backfill.failed(&key, now);
            }
            return;
        };
        // Archived or gone meanwhile: do not advance progress with empty records.
        let Some(context) = self.record_context(&key) else {
            if let Some(backfill) = self.record.backfill.as_mut() {
                backfill.saved(&key, None, now);
            }
            return;
        };
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let written = tokio::task::spawn_blocking({
                let (key, progress) = (key.clone(), progress.clone());
                move || {
                    let records: Vec<serde_json::Value> = (entries.iter())
                        .filter_map(|entry| record::event::from_entry(&context, &epoch, entry))
                        .filter_map(|record| {
                            let mut value = record.value;
                            value["partial"] = json!(false);
                            chain.apply(&mut value).then_some(value)
                        })
                        .collect();
                    let now = fleet::clock::now_millis();
                    index.take_history(&key.0, &key.1, &records, &progress, now)
                }
            })
            .await
            .unwrap_or_else(|err| Err(err.to_string()));
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                let Some(backfill) = up.record.backfill.as_mut() else {
                    return;
                };
                let now = std::time::Instant::now();
                match written {
                    Ok(()) => backfill.saved(&key, Some(progress), now),
                    Err(err) => {
                        eprintln!("reef: Find's history of {}/{}: {err}", key.0, key.1);
                        backfill.failed(&key, now);
                    }
                }
            }));
        });
    }

    /// Asks the daemons about the agents that left their active lists, a few
    /// at a time: archived, or deleted?
    fn record_checks(&mut self) {
        for key in self.record.checks_due() {
            self.record_check(key);
        }
    }

    /// A daemon's `remove` says an agent left its active list, and says the
    /// same of one archived and one deleted. Asked for by id, an archived
    /// agent is still there and a deleted one is not.
    fn record_check(&mut self, key: Key) {
        let Some(link) = self.links.get(&key.0).filter(|link| link.sync.online()) else {
            self.record.unchecked(&key);
            return;
        };
        let reply = guarded(
            &link.client,
            json!({ "type": "fetch_agent_request", "agentId": key.1 }),
        );
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = reply
                .await
                .and_then(|payload| record::is_gone(&payload, &key.1));
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.record.checked(&key, result)
            }));
        });
    }

    /// Reconciles each settled host once per connection epoch so previously
    /// seen agents that disappeared while disconnected are suspected without
    /// rescanning every tick.
    fn record_sync_seen(&mut self) {
        if !self.record.tracks_deletions() {
            return;
        }
        let hosts: Vec<(String, u64)> = self
            .links
            .iter()
            .filter(|(host, link)| {
                link.sync.settled() && !self.record.is_epoch_synced(host, link.sync.epoch())
            })
            .map(|(host, link)| (host.clone(), link.sync.epoch()))
            .collect();
        for (host, epoch) in hosts {
            let Some(listed) = self.fleet.host(&host_id(&host)) else {
                continue;
            };
            if !listed.directory.agents_hydrated {
                continue;
            }
            self.record
                .note_seen(&host, listed.directory.agents.keys().map(String::as_str));
            let missing: Vec<Key> = self
                .record
                .known_agents(&host)
                .into_iter()
                .filter(|key| !listed.directory.agents.contains_key(&key.1))
                .collect();
            for key in missing {
                self.record.suspect(key, false);
            }
            self.record.mark_epoch_synced(&host, epoch);
        }
    }

    fn record_save_seen(&mut self) {
        let Some((path, agents)) = self.record.save_seen_due() else {
            return;
        };
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || record::write_seen(&path, &agents))
                .await
                .unwrap_or_else(|err| Err(err.to_string()));
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.record.seen_saved(result);
                up.record_save_seen();
            }));
        });
    }

    fn record_flush_gone(&mut self) {
        let Some(gone) = self.record.flush_gone_due() else {
            return;
        };
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || gone.flush())
                .await
                .unwrap_or_else(|err| Err(err.to_string()));
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.record.gone_flushed(result)
            }));
        });
    }

    /// Starts the reads due, keeping [`record::READS`] in flight.
    fn record_reads(&mut self) {
        let room = record::READS.saturating_sub(self.record.reads);
        for ((host, agent), read) in self.record.due(room) {
            self.record_read(&host, &agent, read);
        }
    }

    /// The agents whose timelines Reef streams on `host`: those phones
    /// have open, and every one when recording.
    pub(super) fn timeline_agents(&self, host: &str) -> Vec<String> {
        let mut agents = (self.links.get(host))
            .map(|link| link.sync.watched.clone())
            .unwrap_or_default();
        if self.record.following()
            && let Some(host) = self.fleet.host(&host_id(host))
        {
            agents.extend(host.directory.agents.keys().cloned());
        }
        agents.into_iter().collect()
    }

    /// A host's agent list is complete: follow them all, and read those
    /// that changed while Reef was away. Agents seen before (or in a sink's
    /// cursors) that the host no longer lists were archived or deleted while
    /// Reef was not looking: the daemon is asked which.
    pub(super) fn record_host_ready(&mut self, host: &str) {
        if !self.record.tracks_deletions() {
            return;
        }
        let Some(listed) = self.fleet.host(&host_id(host)) else {
            return;
        };
        let agents: Vec<(String, Option<String>)> = (listed.directory.agents.values())
            .map(|agent| (agent.id.clone(), agent.updated_at.clone()))
            .collect();
        let missing: Vec<Key> = if listed.directory.agents_hydrated {
            self.record
                .note_seen(host, listed.directory.agents.keys().map(String::as_str));
            if let Some(link) = self.links.get(host).filter(|l| l.sync.settled()) {
                self.record.mark_epoch_synced(host, link.sync.epoch());
            }
            (self.record.known_agents(host).into_iter())
                .filter(|key| !listed.directory.agents.contains_key(&key.1))
                .collect()
        } else {
            Vec::new()
        };
        if self.record.following() {
            for (agent, updated) in agents {
                let key = (host.to_string(), agent);
                if self.record.stale(&key, updated.as_deref()) {
                    self.record.touch(key, false);
                }
            }
        }
        for key in missing {
            self.record.suspect(key, false);
        }
        self.record_save_seen();
    }

    fn record_read(&mut self, host: &str, agent: &str, read: Read) {
        let key = (host.to_string(), agent.to_string());
        let Some(link) = self.links.get(host).filter(|link| link.sync.online()) else {
            self.record.unread(&key);
            return;
        };
        let message = match read {
            Read::Tail => json!({
                "type": "fetch_agent_timeline_request", "agentId": agent, "direction": "tail",
                "limit": 1, "projection": "projected",
            }),
            Read::After(cursor) => json!({
                "type": "fetch_agent_timeline_request", "agentId": agent, "direction": "after",
                "cursor": { "epoch": cursor.epoch, "seq": cursor.seq }, "limit": PAGE,
                "projection": "projected",
            }),
        };
        let reply = guarded(&link.client, message);
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = reply
                .await
                .and_then(|payload| match payload["error"].as_str() {
                    Some(error) => Err(error.to_string()),
                    None => Ok(payload),
                });
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.record_page(key, result)
            }));
        });
    }

    fn record_page(&mut self, key: Key, result: Result<serde_json::Value, String>) {
        let Some(context) = self.record_context(&key) else {
            // Gone meanwhile.
            self.record.unread(&key);
            self.record.forget(&key);
            return;
        };
        let running = self.running(&key.0, &key.1);
        let updated =
            (self.fleet.agent(&host_id(&key.0), &key.1)).and_then(|agent| agent.updated_at.clone());
        if let Some(cursor) = self
            .record
            .on_page(&key, &context, running, updated, result)
        {
            self.record.read_on(&key, &cursor);
            self.record_read(&key.0, &key.1, Read::After(cursor));
        }
        // The next agent waiting goes now, not at the next tick.
        self.record_reads();
        self.record.pump();
    }

    /// Who an agent is, as records carry it.
    fn record_context(&self, key: &Key) -> Option<Context> {
        let host = host_id(&key.0);
        let agent = self.fleet.agent(&host, &key.1)?;
        let workspace =
            (agent.workspace_id.as_deref()).and_then(|id| self.fleet.workspace(&host, id));
        // The labels the lists show for it: its tiers' values, t1 first. An
        // agent placed in no tier has the older labels: with Reef's
        // catalog, the agent's own (or its workspace's, matched by name);
        // without one, or before its first import has run, the workspace's
        // Paseo labels.
        let tiers: Vec<String> = (fleet::tiers::path(&agent.labels).into_iter())
            .flatten()
            .collect();
        let labels: Vec<String> = match self.fleet.labels.as_ref() {
            _ if !tiers.is_empty() => tiers,
            Some(catalog) if catalog.imported => {
                (fleet::labels::effective(agent, workspace, catalog).iter())
                    .filter_map(|id| catalog.get(id))
                    .map(|label| label.name.clone())
                    .collect()
            }
            _ => workspace.map(|w| w.labels.clone()).unwrap_or_default(),
        };
        Some(Context {
            host: key.0.clone(),
            agent: json!({
                "id": agent.id, "title": agent.display_title(), "provider": agent.provider,
                "model": agent.model,
            }),
            workspace: json!({
                "id": agent.workspace_id,
                "title": workspace.map(|w| w.title.clone().unwrap_or_else(|| w.name.clone())),
                "labels": labels,
                "cwd": agent.cwd,
                "branch": workspace.and_then(|w| w.branch()),
            }),
        })
    }
}
