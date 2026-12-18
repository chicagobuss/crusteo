//! What the user asks of a host's directory: labels, images, archiving,
//! providers, and creating workspaces and agents.

use fleet::prompt::{ImageAttachment, Prompt};
use fleet::{HostId, requests};
use gpui_kit::gpui::{App, AppContext, Context, Task};
use serde_json::{Value, json};

use super::{
    Created, FleetStore, LabelBatch, LabelChange, ProvidersState, WRITE_TIMEOUT, reply_error,
    send_request, uuid_v4,
};
use crate::app::images;

impl FleetStore {
    /// The text of an agent's newest reply: from its conversation when one
    /// is open and loaded, else read from the end of its timeline
    /// ([`fleet::requests::last_reply`]). A read only: unlike opening the
    /// agent, it leaves "ready to review" as it is. A synthetic fleet
    /// answers from its made-up conversation, after a moment.
    pub fn last_reply(
        &self,
        host: &HostId,
        agent_id: &str,
        cx: &App,
    ) -> Task<Result<Option<String>, String>> {
        if let Some(session) = self.session(host, agent_id) {
            let timeline = &session.read(cx).timeline;
            if timeline.baseline {
                return Task::ready(Ok(timeline.newest_reply().map(str::to_string)));
            }
        }
        if self.stress {
            let page = crate::app::stress::exchange(agent_id);
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(120));
            return cx.background_spawn(async move {
                timer.await;
                Ok(fleet::preview::newest_reply(&page).map(|(text, _)| text))
            });
        }
        let task = self.request(host, fleet::requests::last_reply(agent_id), cx);
        cx.background_spawn(async move {
            let payload = task.await?;
            if let Some(error) = payload["error"].as_str() {
                return Err(error.to_string());
            }
            Ok(fleet::preview::newest_reply(&payload).map(|(text, _)| text))
        })
    }

    /// A new agent's `labels` for its create request: its tiers
    /// ([`fleet::tiers`]), such as the lane it was made from. None with no
    /// tiers: it starts unplaced.
    fn new_agent_labels(tiers: &[Option<String>]) -> Option<Value> {
        let request = fleet::tiers::set_request("", tiers, &serde_json::Map::new());
        let labels = &request["labels"];
        (labels.as_object().is_some_and(|map| !map.is_empty())).then(|| labels.clone())
    }

    /// Reef's label catalog, when it is newer than the one there is: Lanes
    /// place agents by it, so everything is looked at again.
    pub fn set_catalog(&mut self, catalog: fleet::labels::Catalog, cx: &mut Context<Self>) {
        let current = self.catalog.as_ref();
        if current.is_some_and(|c| c.revision == catalog.revision && *c == catalog) {
            return;
        }
        self.catalog = Some(catalog);
        self.show_labels();
        if self.filter.is_some() {
            (self.fleet).set_filter(self.filter.clone(), self.catalog.as_ref());
        }
        self.publish(true, cx);
    }

    /// Changes how tier values look or sort at Reef ([`fleet::tiers`]):
    /// `{"op": "tier_color", "value", "color"}` or `{"op": "tier_order",
    /// "values"}`. Every client then shows it; this one at once, from the
    /// catalog Reef answers with. None outside reef mode, where tiers take
    /// their colours from their names; else whether Reef took it.
    pub fn edit_tiers(
        &mut self,
        edit: Value,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<(), String>>> {
        let link = self.reef.as_ref().map(|status| status.link.clone())?;
        Some(cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { link.edit_labels(&edit) })
                .await;
            this.update(cx, |store, cx| match answer {
                Ok((_, catalog)) => {
                    store.set_catalog(catalog, cx);
                    Ok(())
                }
                Err(error) => {
                    // A Reef from before tiers refuses the op. Nothing is
                    // lost: this desktop keeps the change as its own.
                    eprintln!("crusteo: Reef kept no tier change: {error}");
                    Err(error)
                }
            })
            .map_err(|_| "closed".to_string())?
        }))
    }

    /// Moves `agents` on `host` to the lane of `path`: each one's tier
    /// labels set, those it has beyond `path` cleared, its other labels
    /// left alone ([`fleet::tiers::set_request`]). Agents already there are
    /// left out. The writes go together; the first that fails is the error.
    pub fn set_tiers(
        &self,
        host: &HostId,
        agents: &[String],
        path: &[Option<String>],
        cx: &App,
    ) -> Task<Result<(), String>> {
        let Some(found) = self.fleet.host(host) else {
            return Task::ready(Err(self.not_connected(host)));
        };
        let writes: Vec<Task<Result<Value, String>>> = (agents.iter())
            .filter_map(|id| found.directory.agents.get(id))
            .filter(|agent| fleet::tiers::path(&agent.labels) != path)
            .map(|agent| fleet::tiers::set_request(&agent.id, path, &agent.labels))
            .map(|message| self.write(host, message, cx))
            .collect();
        cx.background_spawn(async move {
            let mut failure = None;
            for write in writes {
                let error = match write.await {
                    Err(error) => Some(error),
                    Ok(payload) => reply_error(&payload),
                };
                failure = failure.or(error);
            }
            failure.map_or(Ok(()), Err)
        })
    }

    /// The protocol has one assignment per request. Preserve successful writes
    /// on partial failure so the view can reconcile against the actual labels.
    pub fn set_workspace_labels(
        &self,
        host: &HostId,
        workspace: &str,
        changes: Vec<LabelChange>,
        cx: &App,
    ) -> Task<LabelBatch> {
        let Some(link) = self.links.get(host) else {
            return Task::ready(LabelBatch {
                applied: vec![],
                error: Some(format!("{} is not connected", self.fleet.host_name(host))),
            });
        };
        let client = link.client.clone();
        let workspace = workspace.to_string();
        cx.background_spawn(async move {
            let mut batch = LabelBatch {
                applied: vec![],
                error: None,
            };
            for change in changes {
                let message =
                    requests::set_label(&workspace, &change.name, &change.color, change.assigned);
                let result = send_request(&client, message, WRITE_TIMEOUT).await;
                let failure = match result {
                    Err(error) => Some(error),
                    Ok(payload) => reply_error(&payload),
                };
                if let Some(error) = failure {
                    batch.error = Some(error);
                    break;
                }
                batch.applied.push(change);
            }
            batch
        })
    }

    // ---- images ---------------------------------------------------------

    /// What to show for images `host` keeps as files, reading each one not
    /// yet read. Views call it as they draw a row, so only what is on screen
    /// is read; when a read lands, `images.revision` moves.
    pub fn show_images(
        &mut self,
        host: &HostId,
        files: &[fleet::images::ImageFile],
        cx: &mut Context<Self>,
    ) -> Vec<images::Shown> {
        let now = std::time::Instant::now();
        files
            .iter()
            .map(|file| {
                let (shown, read) = self.images.show(host, file, now);
                if read {
                    self.load_image(host, file.clone(), cx);
                }
                shown
            })
            .collect()
    }

    fn load_image(
        &mut self,
        host: &HostId,
        file: fleet::images::ImageFile,
        cx: &mut Context<Self>,
    ) {
        let read = self.read_image(host, &file, cx);
        let host = host.clone();
        cx.spawn(async move |this, cx| {
            let result = match read.await {
                Ok(image) => cx
                    .background_executor()
                    .spawn(async move { images::prepare(&image) })
                    .await
                    .map_err(images::Failure::Refused),
                Err(failure) => Err(failure),
            };
            let _ = this.update(cx, |this, cx| {
                let now = std::time::Instant::now();
                for forgotten in this.images.finish(&host, &file, result, now) {
                    forgotten.remove_asset(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reads one image a daemon keeps as a file; see [`fleet::images`].
    pub fn read_image(
        &self,
        host: &HostId,
        file: &fleet::images::ImageFile,
        cx: &App,
    ) -> Task<Result<ImageAttachment, images::Failure>> {
        if self.stress {
            return crate::app::stress::read_image(file, cx);
        }
        let Some(link) = self.links.get(host) else {
            return Task::ready(Err(images::Failure::Unreachable));
        };
        let client = link.client.clone();
        let message = file.request();
        cx.background_spawn(async move {
            match client.request_with_timeout(message, WRITE_TIMEOUT).await {
                Ok(payload) => {
                    fleet::images::image_from_reply(&payload).map_err(images::Failure::Refused)
                }
                Err(paseo_client::Error::Disconnected | paseo_client::Error::Timeout) => {
                    Err(images::Failure::Unreachable)
                }
                // Among them `unknown_schema`, from a daemon that serves no files.
                Err(error) => Err(images::Failure::Refused(error.to_string())),
            }
        })
    }

    /// Keep duplicate archive requests out; directory pushes own view removal.
    pub fn workspace_archive_pending(&self, host: &HostId, workspace: &str) -> bool {
        self.workspace_archives.contains(host, workspace)
    }

    pub fn archive_workspace(
        &mut self,
        host: &HostId,
        workspace: &str,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (host.clone(), workspace.to_string());
        let Some(attempt) = self.workspace_archives.begin(host, workspace) else {
            return;
        };
        let task = self.write(host, requests::archive_workspace(workspace, force), cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let (failure, left) = match result {
                Err(error) => (Some(error), None),
                Ok(payload) => (reply_error(&payload), super::left_behind(&payload)),
            };
            let succeeded = failure.is_none();
            let _ = this.update(cx, |store, cx| {
                if let Some(left) = left {
                    store.toast(left, cx);
                }
                if let Some(error) = failure {
                    store.workspace_archives.release(&key.0, &key.1, attempt);
                    store.toast(error, cx);
                }
                cx.notify();
            });
            if succeeded {
                // One deadline per successful request, never a polling loop.
                // A late deadline must not release a newer attempt's guard.
                cx.background_executor().timer(std::time::Duration::from_secs(30)).await;
                let _ = this.update(cx, |store, cx| {
                    if store.workspace_archives.release(&key.0, &key.1, attempt) {
                        store.toast("Archive was acknowledged, but its directory update has not arrived. Reconnect the host to refresh its state.", cx);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Loads a host's providers snapshot once; views observe the store.
    /// After a failure, the next call tries again.
    pub fn ensure_providers(&mut self, host: &HostId, cx: &mut Context<Self>) {
        if self.providers.contains_key(host) || !self.providers_loading.insert(host.clone()) {
            return;
        }
        self.providers_failed.remove(host);
        let task = self.request(host, requests::providers_snapshot(), cx);
        let host = host.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |store, cx| {
                store.providers_loading.remove(&host);
                match result {
                    Ok(payload) => {
                        store.keep_providers(&host, &payload);
                        store.schedule_cli_flush(cx);
                    }
                    Err(error) => {
                        store.providers_failed.insert(host.clone(), error);
                    }
                }
                if store.providers_stale.remove(&host) {
                    store.forget_providers(&host);
                    store.ensure_providers(&host, cx);
                }
                store.changed(cx);
            });
        })
        .detach();
    }

    /// Keeps a full providers snapshot for `host`, with its hash.
    fn keep_providers(&mut self, host: &HostId, payload: &Value) {
        self.providers
            .insert(host.clone(), fleet::providers::parse(payload));
        if let (Some(name), Some(list)) = (
            self.fleet.host(host).map(|h| h.name().to_string()),
            self.providers.get(host),
        ) {
            self.cli_watch
                .observe(&name, list, std::time::Instant::now());
        }
        match payload["snapshotHash"].as_str() {
            Some(hash) => self.providers_hash.insert(host.clone(), hash.to_string()),
            None => self.providers_hash.remove(host),
        };
    }

    /// Waits until what the CLI watch has gathered is due, then tells the
    /// user in a toast: one per CLI version for the whole fleet, as hosts
    /// upgrade. The desktop's toasts are its notices.
    pub(super) fn schedule_cli_flush(&mut self, cx: &mut Context<Self>) {
        if self.cli_flush_scheduled {
            return;
        }
        let Some(due) = self.cli_watch.next_due() else {
            return;
        };
        self.cli_flush_scheduled = true;
        let wait = due.saturating_duration_since(std::time::Instant::now());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |store, cx| {
                store.cli_flush_scheduled = false;
                let notices = store.cli_watch.flush(std::time::Instant::now());
                // They tell of every host.
                for notice in notices.into_iter().filter(|_| store.filter().is_none()) {
                    store.toast(format!("{}: {}", notice.title, notice.body), cx);
                }
                store.schedule_cli_flush(cx);
                store.changed(cx);
            });
        })
        .detach();
    }

    /// A host's CLIs for the hosts screen, with those behind the fleet's
    /// newest version marked.
    pub fn cli_rows(&self, host: &HostId) -> Vec<fleet::cli_watch::Row> {
        match self.fleet.host(host) {
            Some(host) => self.cli_watch.rows(host.name()),
            None => Vec::new(),
        }
    }

    /// Drops what `host` was known to offer; true if anything was known.
    pub(super) fn forget_providers(&mut self, host: &HostId) -> bool {
        self.providers_failed.remove(host);
        self.providers_hash.remove(host);
        self.providers.remove(host).is_some()
    }

    /// A daemon's providers changed, typically as a probe landed after it
    /// started. A client that takes snapshot references (we do) is sent
    /// only the new hash, so a changed hash means asking again; an older
    /// daemon sends the snapshot itself. A snapshot for one project's
    /// directory (`cwd`) is not the host-wide one kept here.
    pub(super) fn on_providers_update(
        &mut self,
        host: &HostId,
        payload: &Value,
        cx: &mut Context<Self>,
    ) {
        let known = self.providers_hash.get(host).map(String::as_str);
        match fleet::providers::update(payload, known) {
            fleet::providers::Update::Ignore => {}
            fleet::providers::Update::Keep => {
                self.providers_failed.remove(host);
                self.keep_providers(host, payload);
                self.schedule_cli_flush(cx);
                self.changed(cx);
            }
            fleet::providers::Update::Reload => {
                if self.providers_loading.contains(host) {
                    self.providers_stale.insert(host.clone());
                } else if self.forget_providers(host) {
                    self.ensure_providers(host, cx);
                    self.changed(cx);
                }
            }
        }
    }

    /// What a draft can say about `host`'s providers while it has none to
    /// offer, so it never sits on "Loading…" for a host that is gone.
    pub fn providers_state(&self, host: &HostId) -> ProvidersState {
        if self.providers.contains_key(host) {
            return ProvidersState::Ready;
        }
        if !self
            .fleet
            .host(host)
            .is_some_and(|record| record.connection.is_online())
        {
            return ProvidersState::Offline;
        }
        match self.providers_failed.get(host) {
            Some(error) if !self.providers_loading.contains(host) => {
                ProvidersState::Failed(error.clone())
            }
            _ => ProvidersState::Loading,
        }
    }

    /// Takes a project the daemon just described into its host's
    /// directory, before the push that would bring it, so a form can pick
    /// it at once.
    pub fn upsert_project(&mut self, host: &HostId, project: &Value, cx: &mut Context<Self>) {
        if project["projectId"].is_string() {
            let message = json!({"type": "project.update",
                "payload": {"kind": "upsert", "project": project}});
            self.on_push(host, message, cx);
        }
    }

    /// [`Self::upsert_project`] for a workspace the daemon just made.
    pub fn upsert_workspace(&mut self, host: &HostId, workspace: &Value, cx: &mut Context<Self>) {
        if workspace["id"].is_string() {
            let message = json!({"type": "workspace_update",
                "payload": {"kind": "upsert", "workspace": workspace}});
            self.on_push(host, message, cx);
        }
    }

    /// Makes a workspace as `plan` says, with a first agent when `agent`
    /// gives its config and prompt: in one request where the host takes
    /// both, else the workspace and then the agent in it.
    pub fn create_workspace(
        &mut self,
        plan: &fleet::creation::Plan,
        agent: Option<(Value, Prompt)>,
        tiers: &[Option<String>],
        cx: &mut Context<Self>,
    ) -> Task<Result<Created, String>> {
        let labels = Self::new_agent_labels(tiers);
        let support = self
            .fleet
            .host(&plan.host)
            .map(fleet::creation::Support::for_host)
            .unwrap_or_default();
        let one_step = plan.agent_in_create(support);
        let prompt_text = agent
            .as_ref()
            .map(|(_, prompt)| prompt.text.clone())
            .unwrap_or_default();
        let message_id = uuid_v4();
        let initial = agent.as_ref().filter(|_| one_step).map(|(config, prompt)| {
            let mut agent = fleet::creation::initial_agent(config.clone(), prompt, &message_id);
            if let Some(labels) = &labels {
                agent["labels"] = labels.clone();
            }
            agent
        });
        let message = plan.create_request(&prompt_text, initial, &uuid_v4(), support);
        let create = self.write(&plan.host, message, cx);
        // The agent's own request, for when it could not go in the first.
        let follow = (!one_step).then_some(agent).flatten();
        let host = plan.host.clone();
        cx.spawn(async move |this, cx| {
            let reply = create.await;
            let made = match &reply {
                Ok(payload) => payload["workspace"]["id"].as_str().map(str::to_string),
                Err(_) => None,
            };
            let Some(workspace) = made else {
                return Err(match reply {
                    Ok(payload) => reply_error(&payload)
                        .unwrap_or_else(|| "The host did not return the new workspace".into()),
                    Err(error) => error,
                });
            };
            let payload = reply.unwrap_or_default();
            let directory = payload["workspace"]["workspaceDirectory"]
                .as_str()
                .filter(|dir| !dir.is_empty())
                .or_else(|| payload["workspace"]["projectRootPath"].as_str())
                .unwrap_or_default()
                .to_string();
            let mut created = Created {
                workspace,
                directory,
                agent: Ok(payload["agent"]["id"].as_str().map(str::to_string)),
            };
            // The workspace is made but its agent failed in the same request.
            if let Some(error) = reply_error(&payload) {
                created.agent = Err(error);
                return Ok(created);
            }
            if let Some((mut config, prompt)) = follow {
                config["cwd"] = json!(created.directory);
                let mut message = requests::create_agent(
                    Some(&created.workspace),
                    config,
                    Some(prompt),
                    &message_id,
                );
                if let Some(labels) = labels {
                    message["labels"] = labels;
                }
                let reply = match this.update(cx, |store, cx| store.write(&host, message, cx)) {
                    Ok(task) => task.await,
                    Err(_) => Err("crusteo is closing".to_string()),
                };
                created.agent = match reply {
                    Ok(payload) => match reply_error(&payload) {
                        Some(error) => Err(error),
                        None => Ok(payload["agent"]["id"].as_str().map(str::to_string)),
                    },
                    Err(error) => Err(error),
                };
            }
            Ok(created)
        })
    }

    /// Creates an agent in a workspace, with `tiers`, and returns its id
    /// when ready.
    pub fn create_agent(
        &mut self,
        host: &HostId,
        workspace_id: &str,
        config: Value,
        prompt: Option<Prompt>,
        tiers: &[Option<String>],
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let mut message = requests::create_agent(Some(workspace_id), config, prompt, &uuid_v4());
        if let Some(labels) = Self::new_agent_labels(tiers) {
            message["labels"] = labels;
        }
        let task = self.write(host, message, cx);
        cx.background_spawn(async move {
            let payload = task.await?;
            if let Some(error) = payload["error"].as_str() {
                return Err(error.to_string());
            }
            payload["agent"]["id"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "The host did not return an agent".to_string())
        })
    }
}
