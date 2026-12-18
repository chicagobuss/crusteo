//! Full-pane screens reached from the sidebar: hosts, new workspace and
//! history. Settings is here too, though it slides in over any layout in
//! the pane of [`crate::pane`].

use fleet::providers::Provider;
use fleet::{Connection, HostConfig, HostId};
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants};
use gpui_kit::component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::gpui::{
    App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, WeakEntity, Window, div, px,
};
use gpui_kit::prelude::FluentBuilder;
use serde_json::json;

use crate::app::notifications::{Corner, Route};
use crate::app::store::ProvidersState;
use crate::app::{Core, Screen, Tab};
use crate::theme::{palette, size};
use crate::ui;
use crate::widgets::workspace_form::{FormChanged, FormPicked, FormSubmit, WorkspaceForm};

fn page(title: &str) -> gpui_kit::gpui::Div {
    let p = palette();
    div().size_full().bg(p.surface0).flex().flex_col().child(
        div()
            .h(px(size::HEADER_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px(px(16.))
            .border_b_1()
            .border_color(p.border)
            .text_color(p.foreground)
            .child(title.to_string()),
    )
}

/// A slide-in pane's title bar, with its close button.
fn pane_header(key: &str, icon: &'static str, title: &str, core: &Core) -> gpui_kit::gpui::Div {
    let p = palette();
    let nav = core.nav.clone();
    div()
        .h(px(40.))
        .flex_shrink_0()
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(8.))
        .border_b_1()
        .border_color(p.border)
        .child(ui::icon(icon, 14., p.muted))
        .child(
            div()
                .flex_1()
                .text_color(p.foreground)
                .child(title.to_string()),
        )
        .child(
            Button::new(SharedString::from(format!("{key}-close")))
                .icon(gpui_kit::component::Icon::empty().path("icons/x.svg"))
                .ghost()
                .xsmall()
                .tooltip("Close (Esc)")
                .on_click(move |_, _, cx| nav.update(cx, |nav, cx| nav.set_pane(None, cx))),
        )
}

fn card() -> gpui_kit::gpui::Div {
    let p = palette();
    div()
        .rounded(px(8.))
        .border_1()
        .border_color(p.border)
        .bg(p.surface1)
        .flex()
        .flex_col()
}

// ---- hosts -------------------------------------------------------------------

/// The Hosts pane's width, where the window has room for it: enough for a
/// host's name and state beside its buttons.
pub const HOSTS_WIDTH: f32 = 600.;

/// Where a host action's error should appear.
#[derive(Clone, PartialEq, Eq)]
enum HostErrorAt {
    List,
    Edit(String),
    Add,
}

/// Inline edit state for one Reef host.
struct EditingHost {
    name: String,
    has_password: bool,
    clear_password: bool,
}

/// The fleet's hosts, sliding in over any layout as Settings does.
pub struct HostsPane {
    core: Core,
    name: Entity<InputState>,
    endpoint: Entity<InputState>,
    /// The daemon's password, for one that has one; shown as dots.
    password: Entity<InputState>,
    edit_endpoint: Entity<InputState>,
    edit_password: Entity<InputState>,
    editing: Option<EditingHost>,
    /// Why the last host change could not be saved.
    error: Option<(HostErrorAt, String)>,
    /// A Reef host edit is in flight.
    busy: bool,
    /// The host whose Restart was clicked while agents run on it: it asks
    /// once more, saying how many it interrupts.
    confirming: Option<HostId>,
    /// The Reef host whose Remove was clicked: asks once more before
    /// deleting it from Reef's `hosts.json`.
    confirming_remove: Option<String>,
    /// A redraw is already waiting, so the link line keeps up while this
    /// pane is on screen.
    link_tick: bool,
}

impl HostsPane {
    pub fn new(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&core.store, |_, _, cx| cx.notify()).detach();
        Self {
            core,
            name: cx.new(|cx| InputState::new(window, cx).placeholder("Name, e.g. workstation")),
            endpoint: cx
                .new(|cx| InputState::new(window, cx).placeholder("host:port, or ssh://user@host")),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Password, if it has one")
                    .masked(true)
            }),
            edit_endpoint: cx
                .new(|cx| InputState::new(window, cx).placeholder("host:port, or ssh://user@host")),
            edit_password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("New password")
                    .masked(true)
            }),
            editing: None,
            error: None,
            busy: false,
            confirming: None,
            confirming_remove: None,
            link_tick: false,
        }
    }

    /// Draws again shortly, so a link's age and round trip move while the
    /// pane is open. The next draw schedules the one after it; once the
    /// pane is off screen it is not drawn, and the chain stops.
    fn keep_link_fresh(&mut self, cx: &mut Context<Self>) {
        if self.link_tick {
            return;
        }
        self.link_tick = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.link_tick = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Restarts `host` at once when nothing runs there, else asks first.
    fn restart(&mut self, host: &HostId, confirmed: bool, cx: &mut Context<Self>) {
        let running = self.core.store.read(cx).running_on(host);
        if running > 0 && !confirmed {
            self.confirming = Some(host.clone());
            self.confirming_remove = None;
        } else {
            self.confirming = None;
            self.core
                .store
                .update(cx, |store, cx| store.restart_host(host, cx));
        }
        cx.notify();
    }

    fn start_edit(
        &mut self,
        host: &crate::app::reef::ReefHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirming = None;
        self.confirming_remove = None;
        self.error = None;
        let endpoint = host.endpoint.clone().unwrap_or_default();
        self.edit_endpoint
            .update(cx, |i, cx| i.set_value(endpoint, window, cx));
        self.edit_password
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.editing = Some(EditingHost {
            name: host.name.clone(),
            has_password: host.has_password,
            clear_password: false,
        });
        cx.notify();
    }

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(editing) = self.editing.as_ref() else {
            return;
        };
        let name = editing.name.clone();
        let clear_password = editing.clear_password;
        let endpoint = self.edit_endpoint.read(cx).value().trim().to_string();
        let password = self.edit_password.read(cx).value().trim().to_string();
        if endpoint.is_empty() {
            self.error = Some((
                HostErrorAt::Edit(name),
                "A host needs an address, like host:port or ssh://user@host.".into(),
            ));
            cx.notify();
            return;
        }
        if let Some(Err(err)) = paseo_client::ssh::Target::parse(&endpoint) {
            self.error = Some((
                HostErrorAt::Edit(name),
                format!(
                    "{err}. An SSH address is ssh://[user@]host[:port], with ?daemonPort=N when the daemon is not on 6767."
                ),
            ));
            cx.notify();
            return;
        }
        let mut body = json!({
            "op": "update",
            "name": name,
            "endpoint": endpoint,
        });
        if clear_password {
            body["clear_password"] = json!(true);
        } else if !password.is_empty() {
            body["password"] = json!(password);
        }
        let Some(task) = self
            .core
            .store
            .update(cx, |store, cx| store.edit_reef_hosts(body, cx))
        else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        this.editing = None;
                        this.edit_endpoint
                            .update(cx, |i, cx| i.set_value("", window, cx));
                        this.edit_password
                            .update(cx, |i, cx| i.set_value("", window, cx));
                    }
                    Err(err) => {
                        this.error = Some((HostErrorAt::Edit(name), err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_reef_disabled(&mut self, name: String, disabled: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let body = json!({
            "op": "update",
            "name": name,
            "disabled": disabled,
        });
        let Some(task) = self
            .core
            .store
            .update(cx, |store, cx| store.edit_reef_hosts(body, cx))
        else {
            return;
        };
        self.busy = true;
        self.error = None;
        self.confirming = None;
        self.confirming_remove = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                if let Err(err) = result {
                    this.error = Some((HostErrorAt::List, err));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_reef_host(&mut self, name: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let body = json!({
            "op": "remove",
            "name": name,
        });
        let Some(task) = self
            .core
            .store
            .update(cx, |store, cx| store.edit_reef_hosts(body, cx))
        else {
            return;
        };
        self.busy = true;
        self.error = None;
        self.confirming_remove = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        if this.editing.as_ref().is_some_and(|e| e.name == name) {
                            this.editing = None;
                        }
                    }
                    Err(err) => {
                        this.error = Some((HostErrorAt::List, err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name.read(cx).value().trim().to_string();
        let endpoint = self.endpoint.read(cx).value().trim().to_string();
        // Sent in the hello, as Paseo's app sends a host's password.
        let password = Some(self.password.read(cx).value().trim().to_string())
            .filter(|password| !password.is_empty());
        let reef_mode = self.core.store.read(cx).reef.is_some();
        if name.is_empty() || endpoint.is_empty() {
            if reef_mode {
                self.error = Some((
                    HostErrorAt::Add,
                    "Enter both a host name and an address.".into(),
                ));
                cx.notify();
            }
            return;
        }
        if let Some(Err(err)) = paseo_client::ssh::Target::parse(&endpoint) {
            self.error = Some((
                HostErrorAt::Add,
                format!(
                    "{err}. An SSH address is ssh://[user@]host[:port], with ?daemonPort=N when the daemon is not on 6767."
                ),
            ));
            cx.notify();
            return;
        }
        self.error = None;
        if reef_mode {
            let mut body = json!({
                "op": "add",
                "name": name,
                "endpoint": endpoint,
            });
            if let Some(password) = password {
                body["password"] = json!(password);
            }
            let Some(task) = self
                .core
                .store
                .update(cx, |store, cx| store.edit_reef_hosts(body, cx))
            else {
                return;
            };
            self.busy = true;
            cx.notify();
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.busy = false;
                    match result {
                        Ok(()) => {
                            this.name.update(cx, |i, cx| i.set_value("", window, cx));
                            this.endpoint
                                .update(cx, |i, cx| i.set_value("", window, cx));
                            this.password
                                .update(cx, |i, cx| i.set_value("", window, cx));
                        }
                        Err(err) => {
                            this.error = Some((HostErrorAt::Add, err));
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let mut hosts: Vec<HostConfig> = self
            .core
            .store
            .read(cx)
            .fleet
            .hosts
            .iter()
            .map(|h| h.config.clone())
            .collect();
        // A name already saved edits that host, keeping its id; a new one
        // gets an id when saved.
        let id =
            (hosts.iter().find(|h| h.name == name)).map_or_else(HostId::default, |h| h.id.clone());
        hosts.retain(|h| h.name != name);
        hosts.push(HostConfig {
            id,
            name,
            endpoint: Some(endpoint),
            password,
            disabled: false,
        });
        self.core
            .store
            .update(cx, |store, cx| store.set_hosts(hosts, cx));
        self.name.update(cx, |i, cx| i.set_value("", window, cx));
        self.endpoint
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.password
            .update(cx, |i, cx| i.set_value("", window, cx));
    }
}

impl Render for HostsPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let reef = self.core.store.read(cx).reef.clone();
        let can_edit_reef = reef.as_ref().is_some_and(|r| !r.link.url.trim().is_empty());
        let use_reef_list = reef
            .as_ref()
            .is_some_and(|r| !r.hosts.is_empty() || r.synced_at.is_some());
        let mut list = card();
        if use_reef_list {
            let reef_hosts = reef.as_ref().map(|r| r.hosts.clone()).unwrap_or_default();
            for (i, reef_host) in reef_hosts.iter().enumerate() {
                let host_id = reef_host.id.clone();
                let host_name = reef_host.name.clone();
                let paused = reef_host.disabled;
                let store = self.core.store.read(cx);
                let live = (!paused).then(|| store.fleet.host(&host_id)).flatten();
                let connection = live
                    .map(|h| h.connection.clone())
                    .unwrap_or(Connection::Idle);
                let online = matches!(connection, Connection::Online);
                let detail = if paused {
                    "Paused · Reef is not connecting to this host".to_string()
                } else if let Some(host) = live {
                    match &host.connection {
                        Connection::Online => host
                            .server
                            .as_ref()
                            .map(|s| {
                                format!(
                                    "{} · v{} · {} workspaces · {} agents",
                                    s.hostname,
                                    s.version,
                                    host.directory.workspaces.len(),
                                    host.directory.agents.len()
                                )
                            })
                            .unwrap_or_default(),
                        Connection::Offline(reason) | Connection::Refused(reason) => reason.clone(),
                        other => other.label().to_string(),
                    }
                } else {
                    "Connecting".to_string()
                };
                let clis = if paused {
                    Vec::new()
                } else {
                    store.cli_rows(&host_id)
                };
                let link_line = (!paused)
                    .then(|| store.link_health(&host_id))
                    .flatten()
                    .map(|health| health.summary(crate::app::store::now_millis()));
                let asking = (!paused && self.confirming.as_ref() == Some(&host_id))
                    .then(|| store.running_on(&host_id))
                    .filter(|running| *running > 0);
                let asking_remove = self.confirming_remove.as_deref() == Some(host_name.as_str());
                let editing_this = self
                    .editing
                    .as_ref()
                    .filter(|e| e.name == host_name)
                    .map(|e| (e.has_password, e.clear_password));
                let address = reef_host
                    .endpoint
                    .clone()
                    .unwrap_or_else(|| "no address".into());
                let core = self.core.clone();
                let reconnect_id = host_id.clone();
                let restart_id = host_id.clone();
                let toggle_name = host_name.clone();
                let edit_host = reef_host.clone();
                let remove_ask_name = host_name.clone();
                let remove_do_name = host_name.clone();
                let busy = self.busy;

                let row = div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .child(div().pt(px(5.)).child(ui::host_status_dot(&connection)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(if paused {
                                                p.muted
                                            } else {
                                                p.foreground
                                            })
                                            .child(host_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(size::sm())
                                            .text_color(p.muted)
                                            .child(address),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(size::sm())
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(detail),
                            )
                            .when_some(link_line, |col, (text, warn)| {
                                col.child(
                                    div()
                                        .text_size(size::sm())
                                        .text_color(if warn { p.status_warning } else { p.muted })
                                        .truncate()
                                        .child(text),
                                )
                            })
                            .when(!clis.is_empty(), |col| {
                                col.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(12.))
                                        .text_size(size::sm())
                                        .children(clis.iter().map(|row| {
                                            let mut text = format!(
                                                "{} {}",
                                                row.label,
                                                row.version.as_deref().unwrap_or("?")
                                            );
                                            if let Some(kind) = row
                                                .install_kind
                                                .as_deref()
                                                .filter(|k| *k != "unknown")
                                            {
                                                text.push_str(&format!(" \u{b7} {kind}"));
                                            }
                                            if row.behind {
                                                text.push_str(" \u{b7} behind");
                                            }
                                            div()
                                                .text_color(if row.behind {
                                                    p.status_warning
                                                } else {
                                                    p.muted
                                                })
                                                .child(text)
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(2.))
                            .when(!paused, |col| {
                                let restart_id = restart_id.clone();
                                col.child(
                                    div()
                                        .flex()
                                        .gap(px(2.))
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "reconnect-{i}"
                                            )))
                                            .label("Reconnect")
                                            .ghost()
                                            .xsmall()
                                            .on_click(move |_, _, cx| {
                                                core.store.update(cx, |store, _| {
                                                    store.reconnect(&reconnect_id)
                                                });
                                            }),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!("restart-{i}")))
                                                .label("Restart")
                                                .ghost()
                                                .xsmall()
                                                .disabled(!online)
                                                .tooltip(if online {
                                                    "Restart its daemon: running turns are interrupted"
                                                } else {
                                                    "Not connected"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.restart(&restart_id, false, cx)
                                                })),
                                        ),
                                )
                            })
                            .when(can_edit_reef, |col| {
                                let pause_btn = if paused {
                                    Button::new(SharedString::from(format!("toggle-host-{i}")))
                                        .label("Enable")
                                        .primary()
                                        .xsmall()
                                        .disabled(busy)
                                        .tooltip("Let Reef connect to this host again")
                                } else {
                                    Button::new(SharedString::from(format!("toggle-host-{i}")))
                                        .label("Pause")
                                        .ghost()
                                        .xsmall()
                                        .disabled(busy)
                                        .tooltip(
                                            "Stop Reef from connecting to this host (keeps its config)",
                                        )
                                }
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_reef_disabled(toggle_name.clone(), !paused, cx)
                                }));
                                col.child(
                                    div()
                                        .flex()
                                        .gap(px(2.))
                                        .child(pause_btn)
                                        .child(
                                            Button::new(SharedString::from(format!("edit-{i}")))
                                                .label("Edit")
                                                .ghost()
                                                .xsmall()
                                                .disabled(busy)
                                                .tooltip("Edit address or password in Reef")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.start_edit(&edit_host, window, cx)
                                                })),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!("remove-{i}")))
                                                .label("Remove")
                                                .ghost()
                                                .xsmall()
                                                .disabled(busy)
                                                .tooltip("Remove this host from Reef")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.confirming = None;
                                                    this.confirming_remove =
                                                        Some(remove_ask_name.clone());
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            }),
                    );

                let confirm_restart = asking.map(|running| {
                    let agents = if running == 1 { "agent" } else { "agents" };
                    div()
                        .ml(px(18.))
                        .mt(px(8.))
                        .p(px(8.))
                        .rounded(px(6.))
                        .bg(p.surface0)
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(size::sm())
                                .text_color(p.status_warning)
                                .child(format!(
                                    "{running} {agents} mid-turn here. Restarting interrupts them; they stay, and pick up when sent a prompt."
                                )),
                        )
                        .child({
                            let id = restart_id.clone();
                            Button::new(SharedString::from(format!("restart-anyway-{i}")))
                                .label("Restart")
                                .danger()
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restart(&id, true, cx)
                                }))
                        })
                        .child(
                            Button::new(SharedString::from(format!("restart-cancel-{i}")))
                                .label("Cancel")
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming = None;
                                    cx.notify();
                                })),
                        )
                });

                let confirm_remove = asking_remove.then(|| {
                    div()
                        .ml(px(18.))
                        .mt(px(8.))
                        .p(px(8.))
                        .rounded(px(6.))
                        .bg(p.surface0)
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(size::sm())
                                .text_color(p.status_warning)
                                .child(format!(
                                    "Remove {host_name} from Reef? Reef will stop connecting to it and delete it from hosts.json."
                                )),
                        )
                        .child(
                            Button::new(SharedString::from(format!("remove-confirm-{i}")))
                                .label("Remove")
                                .danger()
                                .xsmall()
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_reef_host(remove_do_name.clone(), cx)
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("remove-cancel-{i}")))
                                .label("Cancel")
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_remove = None;
                                    cx.notify();
                                })),
                        )
                });

                let edit_form =
                    editing_this.map(|(has_password, clear_password)| {
                        let edit_error = self
                            .error
                            .as_ref()
                            .filter(|(where_, _)| *where_ == HostErrorAt::Edit(host_name.clone()))
                            .map(|(_, msg)| msg.clone());
                        div()
                            .ml(px(18.))
                            .mt(px(8.))
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(p.surface0)
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .child(Input::new(&self.edit_endpoint).small()),
                                    )
                                    .child(
                                        div()
                                            .w(px(170.))
                                            .child(Input::new(&self.edit_password).small()),
                                    ),
                            )
                            .when(has_password, |form| {
                                form.child(
                                    div()
                                        .text_size(size::sm())
                                        .text_color(p.muted)
                                        .child("Leave blank to keep the saved password on this address; changing the address clears it."),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .when(has_password, |row| {
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "clear-password-{i}"
                                            )))
                                            .label(if clear_password {
                                                "Password will be cleared"
                                            } else {
                                                "Clear saved password"
                                            })
                                            .ghost()
                                            .xsmall()
                                            .selected(clear_password)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if let Some(editing) = this.editing.as_mut() {
                                                    editing.clear_password =
                                                        !editing.clear_password;
                                                    if editing.clear_password {
                                                        this.edit_password.update(cx, |i, cx| {
                                                            i.set_value("", window, cx)
                                                        });
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                        )
                                    })
                                    .child(div().flex_1())
                                    .child(
                                        Button::new(SharedString::from(format!("edit-cancel-{i}")))
                                            .label("Cancel")
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.editing = None;
                                                this.error = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("edit-save-{i}")))
                                            .label("Save")
                                            .primary()
                                            .xsmall()
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_edit(window, cx)
                                            })),
                                    ),
                            )
                            .when_some(edit_error, |box_, error| {
                                box_.child(
                                    div()
                                        .text_size(size::sm())
                                        .text_color(p.status_warning)
                                        .child(error),
                                )
                            })
                    });

                list = list.child(
                    div()
                        .p(px(12.))
                        .when(i > 0, |d| d.border_t_1().border_color(p.border))
                        .child(row)
                        .children(confirm_restart)
                        .children(confirm_remove)
                        .children(edit_form),
                );
            }
            if reef_hosts.is_empty() {
                list = list.child(
                    div()
                        .p(px(12.))
                        .text_size(size::sm())
                        .text_color(p.muted)
                        .child("No hosts configured on Reef yet."),
                );
            }
        } else {
            let hosts = &self.core.store.read(cx).fleet.hosts;
            for (i, host) in hosts.iter().enumerate() {
                let name = host.id().clone();
                let core = self.core.clone();
                let core_remove = self.core.clone();
                let online = matches!(host.connection, Connection::Online);
                let restart_id = host.id().clone();
                let asking = (self.confirming.as_ref() == Some(host.id()))
                    .then(|| self.core.store.read(cx).running_on(host.id()))
                    .filter(|running| *running > 0);
                let detail = match &host.connection {
                    Connection::Online => host
                        .server
                        .as_ref()
                        .map(|s| {
                            format!(
                                "{} · v{} · {} workspaces · {} agents",
                                s.hostname,
                                s.version,
                                host.directory.workspaces.len(),
                                host.directory.agents.len()
                            )
                        })
                        .unwrap_or_default(),
                    Connection::Offline(reason) | Connection::Refused(reason) => reason.clone(),
                    other => other.label().to_string(),
                };
                // The coding-agent CLIs the host runs; one behind the fleet's
                // newest version is marked.
                let clis = self.core.store.read(cx).cli_rows(host.id());
                let link_line = self
                    .core
                    .store
                    .read(cx)
                    .link_health(host.id())
                    .map(|health| health.summary(crate::app::store::now_millis()));
                let row = div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .child(
                        div()
                            .pt(px(5.))
                            .child(ui::host_status_dot(&host.connection)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(p.foreground)
                                            .child(host.config.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_size(size::sm())
                                            .text_color(p.muted)
                                            .child(match &host.config.endpoint {
                                                // Its pass-through address says
                                                // nothing the reader can use.
                                                Some(endpoint)
                                                    if (reef.as_ref()).is_some_and(|r| {
                                                        r.link.passes(endpoint)
                                                    }) =>
                                                {
                                                    "through Reef".to_string()
                                                }
                                                Some(endpoint) => endpoint.clone(),
                                                None => "no address".into(),
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(size::sm())
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(detail),
                            )
                            .when_some(link_line, |col, (text, warn)| {
                                col.child(
                                    div()
                                        .text_size(size::sm())
                                        .text_color(if warn { p.status_warning } else { p.muted })
                                        .truncate()
                                        .child(text),
                                )
                            })
                            .when(!clis.is_empty(), |col| {
                                col.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(12.))
                                        .text_size(size::sm())
                                        .children(clis.iter().map(|row| {
                                            let mut text = format!(
                                                "{} {}",
                                                row.label,
                                                row.version.as_deref().unwrap_or("?")
                                            );
                                            if let Some(kind) = row
                                                .install_kind
                                                .as_deref()
                                                .filter(|k| *k != "unknown")
                                            {
                                                text.push_str(&format!(" \u{b7} {kind}"));
                                            }
                                            if row.behind {
                                                text.push_str(" \u{b7} behind");
                                            }
                                            div()
                                                .text_color(if row.behind {
                                                    p.status_warning
                                                } else {
                                                    p.muted
                                                })
                                                .child(text)
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .gap(px(2.))
                            .child(
                                Button::new(SharedString::from(format!("reconnect-{i}")))
                                    .label("Reconnect")
                                    .ghost()
                                    .xsmall()
                                    .on_click(move |_, _, cx| {
                                        core.store.update(cx, |store, _| store.reconnect(&name));
                                    }),
                            )
                            .child({
                                let restart_id = restart_id.clone();
                                Button::new(SharedString::from(format!("restart-{i}")))
                                    .label("Restart")
                                    .ghost()
                                    .xsmall()
                                    .disabled(!online)
                                    .tooltip(if online {
                                        "Restart its daemon: running turns are interrupted"
                                    } else {
                                        "Not connected"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.restart(&restart_id, false, cx)
                                    }))
                            })
                            .when(reef.is_none(), |row| {
                                row.child({
                                    let remove = host.id().clone();
                                    Button::new(SharedString::from(format!("remove-{i}")))
                                        .label("Remove")
                                        .ghost()
                                        .xsmall()
                                        .on_click(move |_, _, cx| {
                                            let hosts: Vec<HostConfig> = core_remove
                                                .store
                                                .read(cx)
                                                .fleet
                                                .hosts
                                                .iter()
                                                .map(|h| h.config.clone())
                                                .filter(|h| h.id != remove)
                                                .collect();
                                            core_remove
                                                .store
                                                .update(cx, |store, cx| store.set_hosts(hosts, cx));
                                        })
                                })
                            }),
                    );
                // Restart while agents run: say what it interrupts, and ask.
                let confirm = asking.map(|running| {
                    let agents = if running == 1 { "agent" } else { "agents" };
                    div()
                        .ml(px(18.))
                        .mt(px(8.))
                        .p(px(8.))
                        .rounded(px(6.))
                        .bg(p.surface0)
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(size::sm())
                                .text_color(p.status_warning)
                                .child(format!(
                                    "{running} {agents} mid-turn here. Restarting interrupts them; they stay, and pick up when sent a prompt."
                                )),
                        )
                        .child({
                            let id = restart_id.clone();
                            Button::new(SharedString::from(format!("restart-anyway-{i}")))
                                .label("Restart")
                                .danger()
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restart(&id, true, cx)
                                }))
                        })
                        .child(
                            Button::new(SharedString::from(format!("restart-cancel-{i}")))
                                .label("Cancel")
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming = None;
                                    cx.notify();
                                })),
                        )
                });
                list = list.child(
                    div()
                        .p(px(12.))
                        .when(i > 0, |d| d.border_t_1().border_color(p.border))
                        .child(row)
                        .children(confirm),
                );
            }
        }
        // In reef mode the list is Reef's: say whose, and how the last ask went.
        let intro = match &reef {
            None => "Each host is a Paseo daemon. Crusteo keeps a live connection to all of them at once.".to_string(),
            Some(reef) => {
                let synced = reef.synced_at.map_or_else(
                    || "not yet".to_string(),
                    |at| crate::app::store::time_ago(&crate::app::store::iso_from_millis(at)),
                );
                match &reef.error {
                    Some(error) => format!("Hosts come from Reef at {}, which did not answer: {error}. These are the hosts it gave last ({synced}).", reef.url),
                    None => format!("Hosts come from Reef at {} (last asked {synced}). Changes here update Reef's hosts.json.", reef.url),
                }
            }
        };
        let list_error = self
            .error
            .as_ref()
            .filter(|(where_, _)| *where_ == HostErrorAt::List)
            .map(|(_, msg)| msg.clone());
        let add_error = self
            .error
            .as_ref()
            .filter(|(where_, _)| *where_ == HostErrorAt::Add)
            .map(|(_, msg)| msg.clone());
        let show_add = reef.is_none() || can_edit_reef;
        let add_hint = if reef.is_some() {
            "Reef connects to the host from its own machine and saves it to hosts.json."
        } else {
            "A name already listed is replaced, its password with it."
        };
        let header = pane_header("hosts", "server", "Hosts", &self.core);
        self.keep_link_fresh(cx);
        div().size_full().flex().flex_col().child(header).child(
            div()
                .id("hosts-scroll")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .p(px(16.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().text_size(size::sm()).text_color(p.muted).child(intro))
                .when_some(list_error, |page, error| {
                    page.child(
                        div()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(p.surface1)
                            .border_1()
                            .border_color(p.status_warning)
                            .text_size(size::sm())
                            .text_color(p.status_warning)
                            .child(error),
                    )
                })
                .child(list)
                .when(show_add, |page| {
                    page.child(
                        card()
                            .p(px(16.))
                            .gap(px(8.))
                            .child(div().text_color(p.foreground).child("Add host"))
                            .child(
                                div()
                                    .text_size(size::sm())
                                    .text_color(p.muted)
                                    .child(add_hint),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(div().w(px(150.)).child(Input::new(&self.name).small()))
                                    .child(div().flex_1().child(Input::new(&self.endpoint).small()))
                                    .child(
                                        div().w(px(150.)).child(Input::new(&self.password).small()),
                                    )
                                    .child(
                                        Button::new("add-host")
                                            .label("Add")
                                            .primary()
                                            .small()
                                            .loading(self.busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add(window, cx)
                                            })),
                                    ),
                            )
                            .when_some(add_error, |card, error| {
                                card.child(
                                    div()
                                        .text_size(size::sm())
                                        .text_color(p.status_warning)
                                        .child(error),
                                )
                            }),
                    )
                }),
        )
    }
}

// ---- new workspace -------------------------------------------------------

pub struct NewWorkspaceScreen {
    core: Core,
    form: Entity<WorkspaceForm>,
    provider: Option<String>,
    prompt: Entity<TextareaState>,
    creating: bool,
    error: Option<String>,
}

/// The project a New workspace screen opens on: the one asked for, else,
/// on the host asked for, the selected workspace's.
fn screen_target(core: &Core, cx: &App) -> (Option<HostId>, Option<String>) {
    let Screen::NewWorkspace { host, project } = core.nav.read(cx).screen.clone() else {
        return (None, None);
    };
    if project.is_some() {
        return (host, project);
    }
    let selected = core.nav.read(cx).selection.clone().and_then(|selection| {
        let workspace =
            (core.store.read(cx).fleet).workspace(&selection.host, &selection.workspace)?;
        Some((selection.host.clone(), workspace.project_id.clone()))
    });
    match (host, selected) {
        (Some(host), Some((on, project))) if host == on => (Some(host), Some(project)),
        (None, Some((on, project))) => (Some(on), Some(project)),
        (host, _) => (host, None),
    }
}

impl NewWorkspaceScreen {
    pub fn new(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&core.store, |_, _, cx| cx.notify()).detach();
        cx.observe(&core.nav, |this, _, cx| {
            // Opened again for another project, from a project's "+".
            let (host, project) = screen_target(&this.core, cx);
            if let (Some(host), Some(project)) = (host, project) {
                let form = this.form.read(cx);
                if form.host() != Some(&host) || form.project() != Some(project.as_str()) {
                    this.form
                        .update(cx, |form, cx| form.set_project(&host, &project, cx));
                }
            }
        })
        .detach();
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 12)
                .submit_on_enter(true)
                .placeholder("Describe the work for the first agent, or leave it blank")
        });
        let (host, project) = screen_target(&core, cx);
        let form = {
            let core = core.clone();
            cx.new(|cx| WorkspaceForm::new(core, host, project, Vec::new(), window, cx))
        };
        cx.subscribe(&form, |this, form, _: &FormChanged, cx| {
            if let Some(host) = form.read(cx).host().cloned() {
                this.core
                    .store
                    .update(cx, |store, cx| store.ensure_providers(&host, cx));
            }
            this.error = None;
            cx.notify();
        })
        .detach();
        cx.subscribe_in(&form, window, |this, _, _: &FormPicked, window, cx| {
            this.prompt.update(cx, |input, cx| input.focus(window, cx));
        })
        .detach();
        cx.subscribe(&form, |this, _, _: &FormSubmit, cx| this.create(cx))
            .detach();
        cx.subscribe(
            &prompt,
            |this, prompt, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let text = prompt.read(cx).value().to_string();
                    this.form.update(cx, |form, cx| form.set_prompt(&text, cx));
                }
                InputEvent::PressEnter { shift: false, .. } => this.create(cx),
                _ => {}
            },
        )
        .detach();
        if let Some(host) = form.read(cx).host().cloned() {
            core.store
                .update(cx, |store, cx| store.ensure_providers(&host, cx));
        }
        Self {
            core,
            form,
            provider: None,
            prompt,
            creating: false,
            error: None,
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if self.creating {
            return;
        }
        let plan = match self.form.read(cx).plan(cx) {
            Ok(plan) => plan,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        let prompt = self.prompt.read(cx).value().trim().to_string();
        let agent = if prompt.is_empty() {
            None
        } else {
            let store = self.core.store.read(cx);
            let providers: Vec<Provider> = (store.providers.get(&plan.host).cloned())
                .unwrap_or_default()
                .into_iter()
                .filter(Provider::ready)
                .collect();
            let provider = (self.provider.as_ref())
                .and_then(|id| providers.iter().find(|p| &p.id == id))
                .or_else(|| providers.iter().find(|p| p.id == "claude"))
                .or_else(|| providers.first());
            let Some(provider) = provider else {
                self.error = Some(match store.providers_state(&plan.host) {
                    ProvidersState::Ready => format!("No ready providers on {}", plan.host_name),
                    state => format!("{}: {}", plan.host_name, state.label()),
                });
                cx.notify();
                return;
            };
            let model = provider.default_model();
            let config = fleet::creation::agent_config(
                provider,
                model.map(|m| m.id.as_str()),
                model.and_then(|m| m.default_thinking.as_deref()),
                None,
                &plan.root,
            );
            Some((
                config,
                fleet::prompt::Prompt {
                    text: prompt,
                    ..Default::default()
                },
            ))
        };
        self.creating = true;
        self.error = None;
        cx.notify();
        let task = self.core.store.update(cx, |store, cx| {
            store.create_workspace(&plan, agent, &[], cx)
        });
        let (nav, host) = (self.core.nav.clone(), plan.host.clone());
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.creating = false;
                match result {
                    Ok(created) => {
                        this.form.update(cx, |form, cx| form.remember(cx));
                        let workspace = created.workspace.clone();
                        nav.update(cx, |nav, cx| {
                            nav.select(&host, &workspace, cx);
                            if let Ok(Some(agent)) = &created.agent {
                                nav.focus_tab(
                                    &format!("{host}:{workspace}"),
                                    Tab::Agent(agent.clone()),
                                    cx,
                                );
                            }
                        });
                        if let Err(error) = created.agent {
                            this.core.store.update(cx, |store, cx| {
                                store.toast(
                                    format!("The workspace is made, but its agent did not start: {error}"),
                                    cx,
                                )
                            });
                        }
                    }
                    Err(err) => this.error = Some(err),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for NewWorkspaceScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let host = self.form.read(cx).host().cloned();
        let store = self.core.store.read(cx);
        let providers: Vec<Provider> = host
            .as_ref()
            .and_then(|h| store.providers.get(h).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(Provider::ready)
            .collect();
        let state = host.as_ref().map(|h| store.providers_state(h));
        let provider_label = self
            .provider
            .clone()
            .or_else(|| {
                providers
                    .iter()
                    .find(|p| p.id == "claude")
                    .map(|p| p.id.clone())
            })
            .or_else(|| providers.first().map(|p| p.id.clone()))
            .and_then(|id| {
                providers
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.label.clone())
            })
            .unwrap_or_else(|| {
                state
                    .as_ref()
                    .map_or("Provider", ProvidersState::label)
                    .to_string()
            });

        let this = cx.entity().downgrade();
        let provider_menu = {
            let this = this.clone();
            Button::new("nw-provider")
                .label(provider_label)
                .small()
                .dropdown_menu(move |mut menu, _, _| {
                    for provider in &providers {
                        let this = this.clone();
                        let id = provider.id.clone();
                        menu = menu.item(PopupMenuItem::new(provider.label.clone()).on_click(
                            move |_, _, cx| {
                                let id = id.clone();
                                let _ = this.update(cx, |this, cx| {
                                    this.provider = Some(id);
                                    cx.notify();
                                });
                            },
                        ));
                    }
                    menu
                })
        };

        page("New workspace").child(
            div().flex_1().flex().justify_center().p(px(24.)).child(
                div()
                    .w_full()
                    .max_w(px(size::COMPOSER_MAX_WIDTH))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(self.form.clone())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().w(px(80.)).text_color(p.muted).child("Agent"))
                            .child(provider_menu),
                    )
                    .child(
                        div()
                            .rounded(px(16.))
                            .border_1()
                            .border_color(p.border_accent)
                            .bg(p.surface1)
                            .p(px(12.))
                            .child(
                                Textarea::new(&self.prompt)
                                    .appearance(false)
                                    .text_size(size::content()),
                            ),
                    )
                    .when_some(self.error.clone(), |d, e| {
                        d.child(div().text_color(p.status_danger).child(e))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(size::sm())
                                    .text_color(p.extra_muted)
                                    .child("Enter creates · Shift+Enter for a new line · a blank prompt makes the workspace alone"),
                            )
                            .child(
                                Button::new("nw-create")
                                    .label("Create workspace")
                                    .primary()
                                    .loading(self.creating)
                                    .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
                            ),
                    ),
            ),
        )
    }
}

// ---- settings ------------------------------------------------------------

/// The narrowest a preference's words get before its control goes under
/// them, in a pane too narrow for both side by side.
const PREFERENCE_TEXT_MIN: f32 = 200.;

fn preference_toggle(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    checked: bool,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> gpui_kit::gpui::Div {
    let p = palette();
    div()
        .p(px(16.))
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(title)
                .child(
                    div()
                        .text_size(size::sm())
                        .text_color(p.muted)
                        .child(description),
                ),
        )
        .child(
            Switch::new(id)
                .accessibility_label(title)
                .checked(checked)
                .on_click(on_click),
        )
}

/// A preference with a few named options, one selected.
fn preference_choice(
    title: &'static str,
    description: &'static str,
    group: ButtonGroup,
) -> gpui_kit::gpui::Div {
    preference_row(title, description, group.small().compact())
}

/// A preference's title and description, with the control that sets it.
fn preference_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
) -> gpui_kit::gpui::Div {
    let (title, description) = (title.into(), description.into());
    let p = palette();
    div()
        .p(px(16.))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w(px(PREFERENCE_TEXT_MIN))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(title)
                .child(
                    div()
                        .text_size(size::sm())
                        .text_color(p.muted)
                        .child(description),
                ),
        )
        .child(div().flex_shrink_0().child(control))
}

/// The Settings pane's width, where the window has room for it.
pub const SETTINGS_WIDTH: f32 = 560.;

/// A section the Settings pane scrolls to the next time it draws; see
/// [`crate::extensions::open_settings`].
pub enum SettingsAt {
    Extensions,
}

impl gpui_kit::gpui::Global for SettingsAt {}

pub struct SettingsPane {
    core: Core,
    /// The window border's color, chosen with a picker.
    border_color: Entity<ColorPickerState>,
    /// How long an agent's notification stays up, 0 until closed.
    notification_seconds: Entity<SliderState>,
    /// The gap between columns, in pixels.
    column_gap: Entity<SliderState>,
    /// Extension settings as last read or saved, by key, and why the last
    /// change of one was refused.
    extension_errors: std::collections::HashMap<&'static str, String>,
    /// The pane's scroll, to bring a section into view ([`SettingsAt`]).
    scroll: gpui_kit::gpui::ScrollHandle,
}

/// Bright colors offered first for the window border.
const BORDER_COLORS: [u32; 10] = [
    0x3b9eff, 0x00d4ff, 0x30d158, 0xffd60a, 0xff9f0a, 0xff453a, 0xff375f, 0xbf5af2, 0x5e5ce6,
    0xffffff,
];

impl SettingsPane {
    pub fn new(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&core.store, |_, _, cx| cx.notify()).detach();
        cx.observe(&core.nav, |_, _, cx| cx.notify()).detach();
        let current = crate::app::nav::parse_hex(&core.nav.read(cx).window_border_color)
            .unwrap_or(BORDER_COLORS[0]);
        let border_color = cx.new(|cx| {
            ColorPickerState::new(window, cx).default_value(gpui_kit::gpui::rgb(current))
        });
        let nav = core.nav.clone();
        cx.subscribe(&border_color, move |_, _, event: &ColorPickerEvent, cx| {
            let ColorPickerEvent::Change(Some(color)) = event else {
                return;
            };
            let rgba = gpui_kit::gpui::Rgba::from(*color);
            let byte = |channel: f32| (channel.clamp(0., 1.) * 255.).round() as u8;
            let hex = format!(
                "#{:02x}{:02x}{:02x}",
                byte(rgba.r),
                byte(rgba.g),
                byte(rgba.b)
            );
            nav.update(cx, |nav, cx| nav.set_window_border_color(&hex, cx));
        })
        .detach();
        let seconds = core.nav.read(cx).notification_seconds;
        let notification_seconds = cx.new(|_| {
            // Max first: `min` clamps against the current max.
            SliderState::new()
                .max(crate::app::notifications::SECONDS_MAX)
                .min(0.)
                .step(0.5)
                .default_value(seconds)
        });
        let nav = core.nav.clone();
        cx.subscribe(
            &notification_seconds,
            move |_, _, event: &SliderEvent, cx| {
                let (value, persist) = match event {
                    SliderEvent::Change(value) => (value.start(), false),
                    SliderEvent::Release(value) => (value.start(), true),
                };
                nav.update(cx, |nav, cx| {
                    nav.set_notification_seconds(value, persist, cx)
                });
            },
        )
        .detach();
        let gap = core.nav.read(cx).column_gap;
        let column_gap = cx.new(|_| {
            // Max first: `min` clamps against the current max.
            SliderState::new()
                .max(crate::app::nav::COLUMN_GAP_MAX)
                .min(0.)
                .step(1.)
                .default_value(gap)
        });
        let nav = core.nav.clone();
        cx.subscribe(&column_gap, move |_, _, event: &SliderEvent, cx| {
            let (value, persist) = match event {
                SliderEvent::Change(value) => (value.start(), false),
                SliderEvent::Release(value) => (value.start(), true),
            };
            nav.update(cx, |nav, cx| nav.set_column_gap(value, persist, cx));
        })
        .detach();
        Self {
            core,
            border_color,
            notification_seconds,
            column_gap,
            extension_errors: Default::default(),
            scroll: Default::default(),
        }
    }

    /// The Extensions card: each extension setting with its value and a
    /// Change button; none when no extension offers one.
    fn extensions_card(&mut self, cx: &mut Context<Self>) -> Option<gpui_kit::gpui::Div> {
        let toggles = self.core.extensions.read(cx).toggles.clone();
        // What a filter hides, and where an extension's service is, may be
        // among them.
        let settings = match self.core.store.read(cx).filter() {
            Some(_) => Vec::new(),
            None => self.core.extensions.read(cx).settings.clone(),
        };
        if settings.is_empty() && toggles.is_empty() {
            return None;
        }
        let p = palette();
        let pane = cx.entity().downgrade();
        let mut extensions = card();
        for toggle in toggles {
            let pane = pane.clone();
            let switch = Switch::new(toggle.id)
                .accessibility_label(toggle.title.clone())
                .checked((toggle.on)())
                .on_click(move |on: &bool, _, cx| {
                    (toggle.set)(*on, cx);
                    let _ = pane.update(cx, |_, cx| cx.notify());
                });
            extensions = extensions.child(preference_row(toggle.title, toggle.description, switch));
        }
        // Read each time: an extension may change its own.
        let values = crate::app::config::integrations();
        for setting in settings {
            let key = setting.key;
            let value = (values.get(key))
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            let shown = value.clone().unwrap_or_else(|| setting.empty.to_string());
            let set = value.is_some();
            let error = self.extension_errors.get(key).cloned();
            let pane = pane.clone();
            let change = Button::new(SharedString::from(format!("extension-setting-{key}")))
                .label("Change")
                .small()
                .on_click({
                    let setting = setting.clone();
                    move |_, window, cx| {
                        let (setting, pane) = (setting.clone(), pane.clone());
                        let current = value.clone().unwrap_or_default();
                        ui::prompt_text(window, cx, &setting.title, &current, "Save", {
                            move |typed, cx| {
                                let saved = (setting.parse)(&typed).and_then(|kept| {
                                    crate::app::config::set_integration(key, kept.as_deref())?;
                                    Ok(kept)
                                });
                                if let Ok(kept) = &saved {
                                    (setting.changed)(kept.clone(), cx);
                                }
                                let _ = pane.update(cx, |pane, cx| {
                                    match saved {
                                        Ok(_) => {
                                            pane.extension_errors.remove(key);
                                        }
                                        Err(error) => {
                                            pane.extension_errors.insert(key, error);
                                        }
                                    }
                                    cx.notify();
                                });
                            }
                        });
                    }
                });
            let control = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_color(if set { p.foreground } else { p.muted })
                        .child(shown),
                )
                .child(change);
            extensions = extensions.child(
                preference_row(setting.title.clone(), setting.description.clone(), control)
                    .when_some(error, |row, error| {
                        row.child(
                            div()
                                .w_full()
                                .text_size(size::sm())
                                .text_color(p.status_warning)
                                .child(error),
                        )
                    }),
            );
        }
        Some(extensions)
    }
}

impl Render for SettingsPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Asked to show the Extensions section: the content's children are
        // three headings and three cards before its heading.
        if cx.has_global::<SettingsAt>() {
            let SettingsAt::Extensions = cx.remove_global::<SettingsAt>();
            self.scroll.scroll_to_top_of_item(6);
        }
        let p = palette();
        let data_dir = crate::app::config::data_dir().display().to_string();
        let client_id = crate::app::config::client_id();
        let hosts = &self.core.store.read(cx).fleet.hosts;
        let row = |label: &str, value: String| {
            div()
                .flex()
                .gap(px(12.))
                .p(px(16.))
                .border_b_1()
                .border_color(p.border)
                .child(
                    div()
                        .w(px(120.))
                        .flex_shrink_0()
                        .text_color(p.muted)
                        .child(label.to_string()),
                )
                // Long values, such as a path, wrap within the pane.
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_color(p.foreground)
                        .child(value),
                )
        };
        let versions = hosts
            .iter()
            .map(|h| {
                format!(
                    "{}: {}",
                    h.config.name,
                    h.server
                        .as_ref()
                        .map(|s| format!("v{}", s.version))
                        .unwrap_or_else(|| "offline".into())
                )
            })
            .collect::<Vec<_>>()
            .join("   ");
        let nav = self.core.nav.clone();
        let follow = nav.read(cx).follow_relabel;
        let colors = nav.read(cx).colored_lanes;
        let recency = nav.read(cx).recency_headers;
        let box_single = nav.read(cx).box_single_workspaces;
        let show_background = nav.read(cx).show_background();
        let colors_nav = nav.clone();
        let recency_nav = nav.clone();
        let box_nav = nav.clone();
        let background_nav = nav.clone();
        // Reef's, for the whole fleet; without a Reef there is nothing to
        // route through.
        let reef = self.core.store.read(cx).reef.clone();
        let routing_store = self.core.store.clone();
        let routing = match &reef {
            Some(reef) => preference_toggle(
                "agent-routing",
                "Agents can message agents on other hosts",
                "Reef routes their prompts and finish notices, for the whole fleet. Not a lock: anything that reaches a host can still prompt its agents.",
                reef.routing.unwrap_or(false),
                move |checked, _, cx| {
                    routing_store.update(cx, |store, cx| store.set_agent_routing(*checked, cx))
                },
            )
            .when_some(reef.routing_error.clone(), |row, error| {
                row.child(div().text_size(size::sm()).text_color(p.status_warning).child(error))
            }),
            None => preference_toggle(
                "agent-routing",
                "Agents can message agents on other hosts",
                "Needs a Reef: it routes between hosts. Without one, agents message agents on their own host.",
                false,
                |_, _, _| {},
            ),
        };
        let preferences = card()
            .child(routing)
            .child(preference_toggle(
                "show-background",
                "Show background",
                "List background workspaces, which Paseo 0.12 keeps out of its sidebar, and their agents in every view, tagged “background”.",
                show_background,
                move |checked, _, cx| {
                    background_nav.update(cx, |nav, cx| nav.set_show_background(*checked, cx))
                },
            ))
            .child(preference_toggle(
                "follow-relabel",
                "Follow cards after relabeling",
                "Move the view to the expanded card’s new lane. Turn off to keep your place.",
                follow,
                move |checked, _, cx| {
                    nav.update(cx, |nav, cx| nav.set_follow_relabel(*checked, cx))
                },
            ))
            .child(preference_toggle(
                "colored-lanes",
                "Colored lanes",
                "Tint label lanes. Click a lane’s color dot to choose from 32 colors.",
                colors,
                move |checked, _, cx| {
                    colors_nav.update(cx, |nav, cx| nav.set_colored_lanes(*checked, cx))
                },
            ))
            .child(preference_toggle(
                "recency-headers",
                "Smart recency headers",
                "Balance recent activity with waiting permissions and errors: blue → green → yellow → red.",
                recency,
                move |checked, _, cx| {
                    recency_nav.update(cx, |nav, cx| nav.set_recency_headers(*checked, cx))
                },
            ))
            .child(preference_toggle(
                "box-single-workspaces",
                "Box single-agent workspaces",
                "In Lanes, outline every workspace. Turn off to box only workspaces with several agents or none.",
                box_single,
                move |checked, _, cx| {
                    box_nav.update(cx, |nav, cx| nav.set_box_single_workspaces(*checked, cx))
                },
            ))
            .child(preference_row(
                "Gap between columns",
                "The space between lanes in Lanes, and between columns in Board and Fleet.",
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(div().w(px(160.)).child(Slider::new(&self.column_gap)))
                    .child(
                        div()
                            .w(px(40.))
                            .text_color(p.foreground)
                            .child(format!("{} px", self.core.nav.read(cx).column_gap)),
                    ),
            ));
        let (corner, route) = {
            let nav = self.core.nav.read(cx);
            (nav.notification_corner, nav.notification_route)
        };
        let corner_nav = self.core.nav.clone();
        let route_nav = self.core.nav.clone();
        let flash = self.core.nav.read(cx).notification_flash;
        let flash_nav = self.core.nav.clone();
        let (seconds, layout, keep) = {
            let nav = self.core.nav.read(cx);
            (
                nav.notification_seconds,
                nav.notification_layout,
                nav.notification_keep,
            )
        };
        let (layout_nav, keep_nav) = (self.core.nav.clone(), self.core.nav.clone());
        let stay_open = div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .w(px(220.))
                    .child(Slider::new(&self.notification_seconds)),
            )
            .child(
                div()
                    .w(px(90.))
                    .text_color(p.foreground)
                    .child(crate::app::notifications::seconds_label(seconds)),
            );
        let notifications = card()
            .child(preference_choice(
                "Show notifications",
                "In the app, in the system's notification center, or both.",
                ButtonGroup::new("notification-route")
                    .children(Route::ALL.into_iter().map(|option| {
                        Button::new(option.as_str())
                            .label(option.label())
                            .selected(option == route)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(route) = indices.first().and_then(|ix| Route::ALL.get(*ix)) {
                            route_nav.update(cx, |nav, cx| nav.set_notification_route(*route, cx));
                        }
                    }),
            ))
            .child(preference_choice(
                "Notification corner",
                "Where notifications in the app appear.",
                ButtonGroup::new("notification-corner")
                    .children(Corner::ALL.into_iter().map(|option| {
                        Button::new(option.as_str())
                            .label(option.label())
                            .selected(option == corner)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(corner) = indices.first().and_then(|ix| Corner::ALL.get(*ix)) {
                            corner_nav
                                .update(cx, |nav, cx| nav.set_notification_corner(*corner, cx));
                        }
                    }),
            ))
            .child(preference_row(
                "Stay open",
                "How long an agent's notification stays up, all the way down to until you close it. Hovering one pauses it.",
                stay_open,
            ))
            .child(preference_choice(
                "When several arrive",
                "A compact stack that fans out on hover, a list of each in full that never runs past the window, or only the newest.",
                ButtonGroup::new("notification-layout")
                    .children(crate::app::notifications::Layout::ALL.into_iter().map(|option| {
                        Button::new(SharedString::from(format!("notification-layout-{}", option.as_str())))
                            .label(option.label())
                            .selected(option == layout)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(&layout) = indices
                            .first()
                            .and_then(|ix| crate::app::notifications::Layout::ALL.get(*ix))
                        {
                            layout_nav.update(cx, |nav, cx| nav.set_notification_layout(layout, cx));
                        }
                    }),
            ))
            .child(preference_choice(
                "Keep at most",
                "How many stay up at once; a new one past that closes the oldest.",
                ButtonGroup::new("notification-keep")
                    .children(crate::app::notifications::KEEP_CHOICES.into_iter().map(|count| {
                        Button::new(SharedString::from(format!("notification-keep-{count}")))
                            .label(count.to_string())
                            .selected(count == keep)
                            .disabled(layout == crate::app::notifications::Layout::Newest)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(&count) =
                            indices.first().and_then(|ix| crate::app::notifications::KEEP_CHOICES.get(*ix))
                        {
                            keep_nav.update(cx, |nav, cx| nav.set_notification_keep(count, cx));
                        }
                    }),
            ))
            .child(preference_choice(
                "Flash the card",
                "In Lanes, how long a card you jump to from a notification, Find or Ask blinks its outline, so it's easy to find.",
                ButtonGroup::new("notification-flash")
                    .children(crate::app::nav::NOTIFICATION_FLASH_CHOICES.into_iter().map(
                        |seconds| {
                            Button::new(SharedString::from(format!("notification-flash-{seconds}")))
                                .label(if seconds == 0 {
                                    "Off".to_string()
                                } else {
                                    format!("{seconds} s")
                                })
                                .selected(seconds == flash)
                        },
                    ))
                    .on_click(move |indices, _, cx| {
                        if let Some(&seconds) = indices
                            .first()
                            .and_then(|ix| crate::app::nav::NOTIFICATION_FLASH_CHOICES.get(*ix))
                        {
                            flash_nav.update(cx, |nav, cx| nav.set_notification_flash(seconds, cx));
                        }
                    }),
            ));
        let border = self.core.nav.read(cx).window_border;
        let border_nav = self.core.nav.clone();
        let appearance = self.core.nav.read(cx).appearance;
        let appearance_nav = self.core.nav.clone();
        let window_card = card()
            .child(preference_choice(
                "Theme",
                "Light or dark, or whichever your system shows, switching when it does.",
                ButtonGroup::new("appearance")
                    .children(crate::theme::Appearance::ALL.into_iter().map(|option| {
                        Button::new(SharedString::from(format!("appearance-{}", option.label())))
                            .label(option.label())
                            .selected(option == appearance)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(&option) =
                            indices.first().and_then(|ix| crate::theme::Appearance::ALL.get(*ix))
                        {
                            appearance_nav.update(cx, |nav, cx| nav.set_appearance(option, cx));
                        }
                    }),
            ))
            .child(preference_choice(
                "Window border",
                "A solid line around the window's edge, to tell it apart from the windows beside it.",
                ButtonGroup::new("window-border")
                    .children((0..=crate::app::nav::WINDOW_BORDER_MAX).map(|width| {
                        Button::new(SharedString::from(format!("window-border-{width}")))
                            .label(if width == 0 {
                                "Off".to_string()
                            } else {
                                width.to_string()
                            })
                            .selected(width == border)
                    }))
                    .on_click(move |indices, _, cx| {
                        if let Some(&width) = indices.first() {
                            border_nav.update(cx, |nav, cx| nav.set_window_border(width as u8, cx));
                        }
                    }),
            ))
            .child(preference_row(
                "Border color",
                "Pick one, or enter any color as hex.",
                ColorPicker::new(&self.border_color)
                    .featured_colors(
                        BORDER_COLORS
                            .iter()
                            .map(|&color| gpui_kit::gpui::rgb(color).into())
                            .collect(),
                    )
                    .anchor(gpui_kit::gpui::Anchor::TopRight),
            ));
        let extensions = self.extensions_card(cx);
        let header = pane_header("settings", "settings", "Settings", &self.core);
        div().size_full().flex().flex_col().child(header).child(
            div()
                .id("settings-content")
                .track_scroll(&self.scroll)
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .restrict_scroll_to_axis()
                .p(px(16.))
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(div().text_color(p.muted).child("Preferences"))
                .child(preferences)
                .child(div().text_color(p.muted).child("Notifications"))
                .child(notifications)
                .child(div().text_color(p.muted).child("Window"))
                .child(window_card)
                .when_some(extensions, |content, extensions| {
                    content
                        .child(div().text_color(p.muted).child("Extensions"))
                        .child(extensions)
                })
                .child(
                    card()
                        .child(row("Crusteo", env!("CRUSTEO_VERSION").to_string()))
                        .child(row("Data directory", data_dir))
                        .child(row("Client id", client_id))
                        .child(row("Daemons", versions)),
                ),
        )
    }
}

// ---- history -----------------------------------------------------------

#[derive(Clone)]
struct HistoryRow {
    host: HostId,
    agent: fleet::Agent,
    workspace_name: String,
    project_name: String,
}

fn sort_history_rows(rows: &mut [HistoryRow], query: &str) {
    let terms = fleet::state_list::grep_terms(query);
    rows.sort_by(|a, b| {
        fleet::state_list::name_match_tier(&a.agent.display_title(), &terms)
            .cmp(&fleet::state_list::name_match_tier(
                &b.agent.display_title(),
                &terms,
            ))
            .then_with(|| b.agent.activity_at().cmp(&a.agent.activity_at()))
    });
}

/// Every host's agent history, merged newest first. Opening an archived
/// agent restores it first, the way Paseo's "Unarchive" does.
pub struct HistoryScreen {
    core: Core,
    search: Entity<InputState>,
    rows: Vec<HistoryRow>,
    loading: usize,
    generation: u64,
}

impl HistoryScreen {
    pub fn new(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search agents, workspaces, projects…")
        });
        cx.subscribe(
            &search,
            |this, _, event: &gpui_kit::component::input::InputEvent, cx| {
                if let gpui_kit::component::input::InputEvent::Change = event {
                    this.reload(cx);
                }
            },
        )
        .detach();
        let mut filtered = core.store.read(cx).filter_revision;
        cx.observe(&core.store, move |_, store, cx| {
            let revision = store.read(cx).filter_revision;
            if std::mem::replace(&mut filtered, revision) != revision {
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            core,
            search,
            rows: Vec::new(),
            loading: 0,
            generation: 0,
        };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let query = self.search.read(cx).value().trim().to_string();
        let hosts: Vec<HostId> = self
            .core
            .store
            .read(cx)
            .fleet
            .hosts
            .iter()
            .filter(|h| h.connection.is_online())
            .map(|h| h.id().clone())
            .collect();
        self.rows.clear();
        self.loading = hosts.len();
        for host in hosts {
            let mut message = json!({
                "type": "fetch_agent_history_request",
                "sort": [{"key": "updated_at", "direction": "desc"}],
                "page": {"limit": 100},
            });
            if !query.is_empty() {
                message["search"] = json!(query);
            }
            let task = self.core.store.read(cx).request(&host, message, cx);
            let query = query.clone();
            cx.spawn(async move |this: WeakEntity<Self>, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.loading = this.loading.saturating_sub(1);
                    if let Ok(payload) = result {
                        for entry in payload["entries"].as_array().into_iter().flatten() {
                            if let Some(agent) = fleet::Agent::from_value(entry["agent"].clone()) {
                                let workspace_name = entry["project"]["workspaceName"]
                                    .as_str()
                                    .or(entry["project"]["projectName"].as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let project_name = entry["project"]["projectName"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_string();
                                this.rows.push(HistoryRow {
                                    host: host.clone(),
                                    agent,
                                    workspace_name,
                                    project_name,
                                });
                            }
                        }
                        sort_history_rows(&mut this.rows, &query);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn open(&mut self, row: HistoryRow, cx: &mut Context<Self>) {
        let Some(workspace) = row.agent.workspace_id.clone() else {
            return;
        };
        let nav = self.core.nav.clone();
        let key = format!("{}:{workspace}", row.host);
        let agent_id = row.agent.id.clone();
        let host = row.host.clone();
        let go = move |cx: &mut gpui_kit::gpui::App| {
            nav.update(cx, |nav, cx| {
                nav.select(&host, &workspace, cx);
                nav.focus_tab(&key, Tab::Agent(agent_id.clone()), cx);
            });
        };
        if row.agent.archived_at.is_none() {
            go(cx);
            return;
        }
        let task = self.core.store.read(cx).request(
            &row.host,
            json!({"type": "refresh_agent_request", "agentId": row.agent.id}),
            cx,
        );
        cx.spawn(async move |_, cx| {
            if task.await.is_ok() {
                cx.update(|cx| go(cx));
            }
        })
        .detach();
    }
}

impl Render for HistoryScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let multi = self.core.store.read(cx).fleet.hosts.len() > 1;
        let mut list = div()
            .id("history-list")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col();
        for (i, row) in self.rows.clone().into_iter().enumerate() {
            let places = [row.workspace_name.as_str(), row.project_name.as_str()];
            if !(self.core.store.read(cx)).shows(&row.host, &row.agent, &places) {
                continue;
            }
            let archived = row.agent.archived_at.is_some();
            let subtitle = [
                multi.then(|| {
                    self.core
                        .store
                        .read(cx)
                        .fleet
                        .host_name(&row.host)
                        .to_string()
                }),
                Some(row.workspace_name.clone()).filter(|s| !s.is_empty()),
                Some(row.agent.provider_id().to_string()),
                row.agent.activity_at().map(crate::app::store::time_ago),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            let clicked = row.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("history-{i}")))
                    .px(px(24.))
                    .py(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(p.border)
                    .hover(|s| s.bg(p.surface1))
                    .child(ui::agent_dot(if archived {
                        fleet::Bucket::Done
                    } else {
                        row.agent.bucket()
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_color(p.foreground)
                                    .child(row.agent.display_title()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(size::sm())
                                    .text_color(p.muted)
                                    .child(subtitle),
                            ),
                    )
                    .when(archived, |d| {
                        let restore = clicked.clone();
                        d.child(
                            div()
                                .px(px(6.))
                                .rounded(px(4.))
                                .bg(p.surface2)
                                .text_size(size::sm())
                                .text_color(p.muted)
                                .child("archived"),
                        )
                        .child(
                            Button::new(SharedString::from(format!("restore-{i}")))
                                .label("Restore")
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open(restore.clone(), cx)
                                })),
                        )
                    })
                    .when(!archived, |d| {
                        d.on_click(cx.listener(
                            move |this, _: &gpui_kit::gpui::ClickEvent, _, cx| {
                                this.open(clicked.clone(), cx)
                            },
                        ))
                    }),
            );
        }
        let status = if self.loading > 0 {
            "Loading…".to_string()
        } else {
            format!("{} agents", self.rows.len())
        };
        page("History")
            .child(
                div()
                    .px(px(24.))
                    .py(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(div().flex_1().child(Input::new(&self.search)))
                    .child(
                        div()
                            .text_size(size::sm())
                            .text_color(p.muted)
                            .child(status),
                    ),
            )
            .child(list)
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn row(id: &str, title: &str, updated_at: &str) -> HistoryRow {
        let agent = fleet::Agent::from_value(json!({
            "id": id,
            "title": title,
            "updatedAt": updated_at,
        }))
        .unwrap();
        HistoryRow {
            host: HostId::new("box-a"),
            agent,
            workspace_name: "shop".into(),
            project_name: "shop".into(),
        }
    }

    #[test]
    fn history_screen_ranks_name_matches_first_and_keeps_recency_within_tiers() {
        let mut rows = vec![
            row("a1", "notes", "2026-10-10T00:00:00Z"),
            row("a2", "worker-old", "2026-10-05T00:00:00Z"),
            row("a3", "worker-new", "2026-10-08T00:00:00Z"),
            row("a4", "other", "2026-10-07T00:00:00Z"),
        ];
        sort_history_rows(&mut rows, "worker");
        let ids: Vec<&str> = rows.iter().map(|r| r.agent.id.as_str()).collect();
        assert_eq!(ids, ["a3", "a2", "a1", "a4"]);

        // Empty query keeps pure recency order.
        sort_history_rows(&mut rows, "");
        let ids: Vec<&str> = rows.iter().map(|r| r.agent.id.as_str()).collect();
        assert_eq!(ids, ["a1", "a3", "a4", "a2"]);
    }
}
