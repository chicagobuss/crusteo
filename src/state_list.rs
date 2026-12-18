//! The lists behind the title bar's counts and its History button: a
//! click on "56 ready to review" slides in, under the title bar, every
//! agent in that state, and History docks at the window's right, beside
//! the layout, every agent in any state, the latest change first, each with
//! what it is about, until the button is pressed again; its left edge drags
//! its width. A click on one opens it as a notification's click does. See
//! [`crate::pane`] for the pane the counts' lists slide in on.
//!
//! The list only reads. Building it, scrolling it and reading replies for
//! the rows in view leave "ready to review" alone; opening an agent from
//! it is the one thing that may change that, as opening it anywhere does.
//!
//! The rows are [`fleet::state_list::rows`], rebuilt at most a few times a
//! second while the fleet churns, in a uniform list that draws only the
//! rows in view, however many agents are in the state.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

use fleet::state_list::{Sort, StateRow};
use fleet::{Bucket, HostId};
use gpui_kit::AppContext as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Focusable as _, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollStrategy, StatefulInteractiveElement, Styled,
    Subscription, Task, UniformListScrollHandle, Window, div, point, px, uniform_list,
};
use gpui_kit::prelude::FluentBuilder as _;

use crate::app::Core;
use crate::app::store::time_ago;
use crate::extensions::Excerpt;
use crate::theme::{palette, size as sz};
use crate::ui;

/// The pane's width, where the window has room for it.
pub const WIDTH: f32 = 420.;
/// Every row is this tall, so the list lays out only the rows in view.
const ROW_HEIGHT: f32 = 66.;
/// While the fleet churns, rebuild at most this often, as the counts
/// recount: a list a quarter second behind is not visible.
const REBUILD_INTERVAL: Duration = Duration::from_millis(250);
/// Reply reads in flight at once, across the fleet: enough to fill a
/// screen of rows in a couple of rounds, few enough for any daemon.
const IN_FLIGHT: usize = 6;
/// A reply is read again once the agent has changed since, but no sooner
/// than this after the last read, so a busy agent is not read on every
/// update.
const REREAD_AFTER: Duration = Duration::from_secs(20);
/// A read that failed or found no reply is not tried again sooner than
/// this.
const RETRY: Duration = Duration::from_secs(120);
/// How often the "3m ago"s are redrawn while the list is open.
const TICK: Duration = Duration::from_secs(30);

type Key = (HostId, String);

/// An agent's latest reply as last read, and the change it was read at.
struct Reply {
    line: Option<String>,
    read_for: Option<String>,
    read_at: Instant,
}

/// Whether a row's reply is worth reading: never read, or the agent has
/// changed since and the last read is not recent, or the last read found
/// nothing and is old.
fn needs_read(reply: Option<&Reply>, changed_at: Option<&String>) -> bool {
    let Some(reply) = reply else {
        return true;
    };
    let age = reply.read_at.elapsed();
    if reply.line.is_none() {
        return age >= RETRY;
    }
    reply.read_for.as_ref() != changed_at && age >= REREAD_AFTER
}

/// Where the list should be scrolled to, `top` pixels down, so the row at
/// its top stays there when the rows change; None to leave it. A list at
/// its very top stays at the top, so newly changed agents show.
fn kept_top(top: f32, old: &[StateRow], new: &[StateRow]) -> Option<f32> {
    if top <= 0. {
        return None;
    }
    let ix = (top / ROW_HEIGHT).floor() as usize;
    let row = old.get(ix)?;
    let moved = new
        .iter()
        .position(|other| other.host == row.host && other.agent_id == row.agent_id)?;
    Some(moved as f32 * ROW_HEIGHT + (top - ix as f32 * ROW_HEIGHT))
}

pub struct StateList {
    core: Core,
    /// The docked History beside the layouts, rather than the slide-in
    /// pane's list: it shows while History is docked.
    docked: bool,
    /// The agent last picked in it, marked while docked.
    chosen: Option<Key>,
    /// Each host's name, as of the last rebuild.
    host_names: HashMap<HostId, String>,
    /// The state listed, None for every state, and whether background
    /// workspaces are left out.
    shown: Option<(Option<Bucket>, bool)>,
    rows: Vec<StateRow>,
    /// The store revision the rows were built from, and when.
    built: Option<(u64, Instant)>,
    rebuild_queued: bool,
    scroll: UniformListScrollHandle,
    replies: HashMap<Key, Reply>,
    reading: HashSet<Key>,
    tick_queued: bool,
    /// The docked History's Grep box: only rows holding every word typed
    /// show. None in the slide-in pane's lists.
    grep: Option<Entity<InputState>>,
    _grep_events: Option<Subscription>,
    /// How the rows were last ordered (the docked History's Sort).
    sorted_by: Sort,
    /// Rows before the grep, for "12 of 136".
    total: usize,
    /// The row the keyboard is on in a docked History: Up and Down in the
    /// Grep box move it, Enter opens it. None until a key moves it, so a
    /// frame that reorders the rows cannot move the highlight by itself.
    selected: Option<Key>,
    /// Whether the Grep box has the cursor, as of the last draw: the
    /// keyboard's row is ringed only then.
    keyboard: bool,
    /// Whether History was docked at the last look, so opening it is told
    /// from its staying open.
    was_docked: bool,
    _grep_focus: Vec<Subscription>,
    /// What find sources (Reef, extensions) found for the grep in older
    /// conversations, by source, latest answer each.
    found: Vec<(gpui_kit::gpui::SharedString, Vec<Excerpt>)>,
    /// The first of those for each agent: its row says where it matched.
    matched: HashMap<Key, Excerpt>,
    /// Find sources asked for the current grep; dropping them stops them.
    asking: Vec<Task<()>>,
    /// Grep edits so far, so a search waits for typing to pause.
    typed: u64,
    /// The store's, when last looked at.
    filter_revision: u64,
}

impl StateList {
    /// The slide-in pane's list.
    pub fn new(core: Core, cx: &mut Context<Self>) -> Self {
        Self::with(core, false, cx)
    }

    /// The docked History, with its Grep box and Sort.
    pub fn docked(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut list = Self::with(core, true, cx);
        let grep =
            cx.new(|cx| InputState::new(window, cx).placeholder("Grep names, labels, replies…"));
        list._grep_events =
            Some(
                cx.subscribe_in(&grep, window, |this, _, event: &InputEvent, _, cx| {
                    if let InputEvent::Change = event {
                        // A new grep has no highlight until a key moves it.
                        this.selected = None;
                        this.grep_changed(cx);
                        this.rebuild(cx);
                    }
                }),
            );
        // The ring shows while the box has the cursor: draw again as it
        // comes and goes (the dock is drawn cached).
        let focus = grep.read(cx).focus_handle(cx);
        list._grep_focus = vec![
            cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
            cx.on_blur(&focus, window, |_, _, cx| cx.notify()),
        ];
        // However History is opened (its key, its button, the command
        // center), the cursor goes to the Grep box.
        list.was_docked = core_docked(&list.core, cx);
        cx.observe_in(&list.core.nav.clone(), window, |this, _, window, cx| {
            let docked = core_docked(&this.core, cx);
            if docked && !this.was_docked {
                this.selected = None;
                this.focus_grep(window, cx);
            }
            this.was_docked = docked;
        })
        .detach();
        list.grep = Some(grep);
        list.follow_nav(cx);
        list
    }

    /// The row the keyboard is on: its agent's, and none until a key chose one.
    fn selected_ix(&self) -> Option<usize> {
        row_highlight(self.selected.as_ref(), &self.rows)
    }

    /// Up (-1) or Down (+1) from the Grep box: the keyboard's row moves,
    /// stopping at either end, and is scrolled into view.
    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(to) = highlight_step(self.selected_ix(), self.rows.len(), by) else {
            return;
        };
        let row = &self.rows[to];
        self.selected = Some((row.host.clone(), row.agent_id.clone()));
        self.scroll.scroll_to_item(to, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Opens a row's agent, as a click on it does.
    fn open_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix) else {
            return;
        };
        let Some(workspace) = row.workspace_id.clone() else {
            return;
        };
        let (host, agent) = (row.host.clone(), row.agent_id.clone());
        let docked = self.docked;
        self.core.nav.update(cx, |nav, cx| {
            nav.set_pane(None, cx);
            if docked {
                // Docked, it stays beside the layout up, which shows the
                // agent without being left.
                nav.pick_agent(&host, &workspace, &agent, cx);
            } else {
                // As a notification's click does: its card in Lanes, else
                // its tab.
                nav.open_agent(&host, &workspace, &agent, cx);
            }
        });
        if docked {
            self.chosen = Some((host, agent));
            cx.notify();
        }
    }

    /// Empties the Grep box and shows every row again. Setting the box's
    /// value sends no change event, so the rows are rebuilt here.
    fn clear_grep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grep) = &self.grep {
            grep.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.selected = None;
        self.grep_changed(cx);
        self.rebuild(cx);
    }

    /// Puts the cursor in the Grep box (Ctrl+G), its text selected.
    pub fn focus_grep(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(grep) = &self.grep {
            grep.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
    }

    /// The words typed in the Grep box, if any.
    fn grep_terms(&self, cx: &App) -> Vec<String> {
        (self.grep.as_ref())
            .map(|grep| fleet::state_list::grep_terms(&grep.read(cx).value()))
            .unwrap_or_default()
    }

    /// Whether a row holds every word: its own fields, its host's name, and
    /// a reply read for it (from a daemon that sends no preview).
    fn matches(&self, row: &StateRow, terms: &[String]) -> bool {
        let mut text = row.grep_text();
        if let Some(name) = self.host_names.get(&row.host) {
            text.push('\n');
            text.push_str(name);
        }
        let key = (row.host.clone(), row.agent_id.clone());
        if let Some(line) = self
            .replies
            .get(&key)
            .and_then(|reply| reply.line.as_deref())
        {
            text.push('\n');
            text.push_str(line);
        }
        fleet::state_list::grep_matches(&text, terms)
    }

    fn with(core: Core, docked: bool, cx: &mut Context<Self>) -> Self {
        cx.observe(&core.store, |this, _, cx| this.store_changed(cx))
            .detach();
        cx.observe(&core.nav, |this, _, cx| this.follow_nav(cx))
            .detach();
        Self {
            core,
            docked,
            chosen: None,
            host_names: HashMap::new(),
            shown: None,
            rows: Vec::new(),
            built: None,
            rebuild_queued: false,
            scroll: UniformListScrollHandle::new(),
            replies: HashMap::new(),
            reading: HashSet::new(),
            tick_queued: false,
            grep: None,
            _grep_events: None,
            sorted_by: Sort::default(),
            total: 0,
            selected: None,
            keyboard: false,
            was_docked: false,
            _grep_focus: Vec::new(),
            found: Vec::new(),
            matched: HashMap::new(),
            asking: Vec::new(),
            typed: 0,
            filter_revision: 0,
        }
    }

    /// The grep changed: what sources found for the last one goes, and they
    /// are asked again once typing pauses.
    fn grep_changed(&mut self, cx: &mut Context<Self>) {
        self.asking.clear();
        self.found.clear();
        self.typed += 1;
        let typed = self.typed;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(crate::layouts::lanes::FIND_PAUSE)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.typed == typed {
                    this.search_sources(cx);
                }
            });
        })
        .detach();
    }

    /// Asks find sources for the grep in conversations not loaded: an
    /// agent they find is marked where it matched, and one the grep left out
    /// is added below. Late answers move no row the keyboard is on.
    fn search_sources(&mut self, cx: &mut Context<Self>) {
        let query = (self.grep.as_ref())
            .map(|grep| grep.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if query.chars().count() < 2 || query.starts_with('?') || !self.asking.is_empty() {
            return;
        }
        let typed = self.typed;
        for source in crate::app::find::sources(&self.core, cx) {
            let name = source.name();
            let mut answers = source.search(&query);
            self.asking.push(cx.spawn(async move |this, cx| {
                while let Some(answer) = answers.next().await {
                    let Ok(found) = answer else {
                        continue;
                    };
                    let name = name.clone();
                    let current = this.update(cx, |this, cx| {
                        if this.typed != typed {
                            return false;
                        }
                        match this.found.iter_mut().find(|(n, _)| *n == name) {
                            Some((_, excerpts)) => *excerpts = found.excerpts,
                            None => this.found.push((name, found.excerpts)),
                        }
                        this.rebuild(cx);
                        true
                    });
                    if !matches!(current, Ok(true)) {
                        return;
                    }
                }
            }));
        }
    }

    /// Opens, switches or closes the list as the nav says.
    fn follow_nav(&mut self, cx: &mut Context<Self>) {
        let nav = self.core.nav.read(cx);
        let listing = if self.docked {
            nav.history_docked.then_some(None)
        } else {
            nav.pane.and_then(|(pane, _)| pane.listing())
        };
        let wanted = listing.map(|listing| (listing, !nav.show_background()));
        let sort = if self.docked {
            nav.history_sort
        } else {
            Sort::Recent
        };
        if wanted == self.shown {
            if sort != self.sorted_by {
                self.rebuild(cx);
            }
            return;
        }
        let switched = wanted.map(|(state, _)| state) != self.shown.map(|(state, _)| state);
        self.shown = wanted;
        if switched {
            self.scroll
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.), px(0.)));
            self.rows.clear();
        }
        self.rebuild(cx);
    }

    /// The fleet changed: rebuild, at most every [`REBUILD_INTERVAL`].
    /// Nothing is done while the list is closed.
    fn store_changed(&mut self, cx: &mut Context<Self>) {
        let filter = self.core.store.read(cx).filter_revision;
        if std::mem::replace(&mut self.filter_revision, filter) != filter {
            // Not at the next interval: a row may be one to hide now.
            self.grep_changed(cx);
            self.rebuild(cx);
            return;
        }
        if self.shown.is_none() || self.rebuild_queued {
            return;
        }
        if self
            .built
            .is_some_and(|(revision, _)| revision == self.core.store.read(cx).revision)
        {
            return;
        }
        let since = self.built.map_or(REBUILD_INTERVAL, |(_, at)| at.elapsed());
        if since >= REBUILD_INTERVAL {
            self.rebuild(cx);
            return;
        }
        self.rebuild_queued = true;
        let wait = REBUILD_INTERVAL - since;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.rebuild_queued = false;
                this.rebuild(cx);
            });
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some((listing, hide)) = self.shown else {
            if !self.rows.is_empty() {
                self.rows.clear();
                cx.notify();
            }
            return;
        };
        let store = self.core.store.read(cx);
        let mut rows = fleet::state_list::rows(&store.fleet, listing, hide);
        self.built = Some((store.revision, Instant::now()));
        // Hosts by the names the rest of the app shows, not their ids.
        let names: HashMap<HostId, String> = (store.fleet.hosts.iter())
            .map(|host| {
                (
                    host.id().clone(),
                    store.fleet.host_name(host.id()).to_string(),
                )
            })
            .collect();
        if names != self.host_names {
            self.host_names = names;
            cx.notify();
        }
        // The docked History's Grep and Sort. The rows come newest change
        // first, which is Sort's Recent.
        let total = rows.len();
        if self.docked {
            let terms = self.grep_terms(cx);
            // Where find sources found each agent, the first place each.
            let mut matched: HashMap<Key, Excerpt> = HashMap::new();
            let mut several: Vec<Excerpt> = Vec::new();
            for excerpt in self.found.iter().flat_map(|(_, found)| found) {
                match citation(&rows, excerpt) {
                    Citation::Row(row) => {
                        let key = (row.host.clone(), row.agent_id.clone());
                        matched.entry(key).or_insert_with(|| excerpt.clone());
                    }
                    // The id is on more than one host and the source named
                    // none. It is listed on its own, not under the first host.
                    Citation::Several
                        if !several.iter().any(|seen| seen.agent == excerpt.agent) =>
                    {
                        several.push(excerpt.clone());
                    }
                    Citation::Several | Citation::None => {}
                }
            }
            // Agents only the sources found go below the grep's own, in the
            // order found.
            let mut only_found: Vec<StateRow> = Vec::new();
            if !terms.is_empty() {
                for excerpt in self.found.iter().flat_map(|(_, found)| found) {
                    let Citation::Row(row) = citation(&rows, excerpt) else {
                        continue;
                    };
                    if !self.matches(row, &terms) && !only_found.iter().any(|seen| seen == row) {
                        only_found.push(row.clone());
                    }
                }
                rows.retain(|row| self.matches(row, &terms));
            }
            if matched != self.matched {
                self.matched = matched;
                cx.notify();
            }
            self.sorted_by = self.core.nav.read(cx).history_sort;
            fleet::state_list::sort_for_grep(&mut rows, self.sorted_by, &terms);
            rows.extend(only_found);
            rows.extend(several.iter().map(unlinked_citation));
        }
        if total != self.total {
            self.total = total;
            cx.notify();
        }
        if rows == self.rows {
            return;
        }
        let handle = self.scroll.0.borrow().base_handle.clone();
        let offset = handle.offset();
        if let Some(top) = kept_top(-offset.y.as_f32(), &self.rows, &rows) {
            handle.set_offset(point(offset.x, px(-top)));
        }
        self.rows = rows;
        cx.notify();
    }

    /// Reads the latest replies of rows in view that have none yet, or an
    /// old one, a few at a time; each that lands redraws the list, which
    /// starts the next.
    fn read_replies(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        for ix in range {
            if self.reading.len() >= IN_FLIGHT {
                return;
            }
            let Some(row) = self.rows.get(ix) else {
                return;
            };
            // What it waits on or failed with is its line already, and a
            // daemon that sends the reply with the agent needs no read.
            if row.detail.is_some() || row.reply.is_some() {
                continue;
            }
            let key = (row.host.clone(), row.agent_id.clone());
            if self.reading.contains(&key)
                || !needs_read(self.replies.get(&key), row.changed_at.as_ref())
            {
                continue;
            }
            let read_for = row.changed_at.clone();
            self.reading.insert(key.clone());
            // Asked of the store outside this draw: a view that reads the
            // store while drawing is drawn again on its every change.
            cx.spawn(async move |this, cx| {
                let Ok(read) = this.update(cx, |this, cx| {
                    (this.core.store.read(cx)).last_reply(&key.0, &key.1, cx)
                }) else {
                    return;
                };
                let found = read.await;
                let _ = this.update(cx, |this, cx| {
                    this.reading.remove(&key);
                    let line = (found.ok().flatten())
                        .map(|text| fleet::preview::first_line(&text))
                        .filter(|line| !line.is_empty());
                    this.replies.insert(
                        key,
                        Reply {
                            line,
                            read_for,
                            read_at: Instant::now(),
                        },
                    );
                    // A reply read may be what a grep was looking for.
                    if !this.grep_terms(cx).is_empty() {
                        this.rebuild(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// What a row is about: what it waits on or failed with, else its
    /// latest reply, as its daemon sent it or as last read.
    fn about(&self, row: &StateRow) -> Option<String> {
        if let Some(detail) = &row.detail {
            return Some(detail.clone());
        }
        if let Some(reply) = &row.reply {
            return Some(fleet::preview::first_line(reply)).filter(|line| !line.is_empty());
        }
        let key = (row.host.clone(), row.agent_id.clone());
        self.replies.get(&key).and_then(|reply| reply.line.clone())
    }

    fn row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let Some(row) = self.rows.get(ix) else {
            return div().h(px(ROW_HEIGHT)).into_any_element();
        };
        let state = row.state;
        let about = self.about(row);
        // Not read yet, or being read: its line is on its way.
        let key = (row.host.clone(), row.agent_id.clone());
        let reading = row.reply.is_none()
            && (self.reading.contains(&key) || !self.replies.contains_key(&key));
        let (about, about_color) = match about {
            Some(line) => (
                line,
                match state {
                    Bucket::NeedsInput => p.status_warning,
                    Bucket::Failed => p.status_danger,
                    _ => p.foreground,
                },
            ),
            None if reading => ("…".to_string(), p.extra_muted),
            None if state == Bucket::Failed => ("Error".to_string(), p.status_danger),
            None => ("No reply yet".to_string(), p.extra_muted),
        };
        // Found in an older conversation: where, in place of what it is about.
        let (about, about_color) = match self.matched.get(&key) {
            Some(excerpt) => (matched_line(excerpt), p.accent),
            None => (about, about_color),
        };
        let model = row.model_label();
        let host = (self.host_names.get(&row.host)).map_or(row.host.as_str(), String::as_str);
        let meta = [host, row.place.as_str(), model.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let ago = row.changed_at.as_deref().map(time_ago).unwrap_or_default();
        let open = (row.workspace_id.is_some())
            .then(|| cx.listener(move |this, _: &ClickEvent, _, cx| this.open_row(ix, cx)));
        let chosen = self.chosen.as_ref() == Some(&key);
        // The keyboard's row, while the Grep box has the cursor.
        let ringed = self.keyboard && self.selected_ix() == Some(ix);
        // Every line is one line, cut with an ellipsis at the panel's edge,
        // whatever its text: the flex children may shrink to nothing.
        let line = |text: String, color| {
            div()
                .min_w(px(0.))
                .overflow_hidden()
                .h(px(16.))
                .line_height(px(16.))
                .text_size(sz::sm())
                .text_color(color)
                .truncate()
                .child(text)
        };
        div()
            .id(("state-row", ix))
            .w_full()
            .h(px(ROW_HEIGHT))
            .overflow_hidden()
            .px(px(12.))
            .py(px(5.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .border_b_1()
            .border_color(p.border)
            // The one picked last, in a docked History.
            .when(chosen, |el| {
                el.bg(p.surface2).border_l_2().border_color(p.accent)
            })
            .when_some(open, |el, open| {
                el.cursor_pointer()
                    .hover(|style| style.bg(p.surface2))
                    .on_click(open)
            })
            .child(
                div()
                    .w_full()
                    .h(px(20.))
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(ui::agent_dot(state))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .truncate()
                            .text_color(p.foreground)
                            .child(row.title.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(sz::sm())
                            .text_color(p.extra_muted)
                            .child(ago),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_w(px(0.))
                    .child(line(meta, p.muted).flex_1())
                    .when(row.background, |el| el.child(ui::background_tag())),
            )
            .child(line(about, about_color).w_full())
            // Drawn over the row, so its lines stay where they are.
            .when(ringed, |el| {
                el.relative().child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(4.))
                        .border_2()
                        .border_color(p.accent),
                )
            })
            .into_any_element()
    }

    /// The docked History's tools, in its header after the count: Grep
    /// and Sort.
    fn tools(&self, cx: &mut Context<Self>) -> Option<[AnyElement; 2]> {
        let grep = self.grep.clone()?;
        let p = palette();
        let nav = self.core.nav.clone();
        let current = self.sorted_by;
        let sort = Button::new("history-sort")
            .ghost()
            .xsmall()
            .tooltip("Sort History")
            .child(current.label())
            .child(ui::icon("chevron-down", 12., p.muted))
            .dropdown_menu(move |mut menu, _, _| {
                for sort in Sort::ALL {
                    let nav = nav.clone();
                    let label = if sort == current {
                        format!("✓ {}", sort.label())
                    } else {
                        sort.label().to_string()
                    };
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        nav.update(cx, |nav, cx| nav.set_history_sort(sort, cx));
                    }));
                }
                menu
            });
        let typed = !grep.read(cx).value().is_empty();
        let field = div()
            .id("history-grep")
            .flex_1()
            .min_w(px(0.))
            .h(px(26.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface1)
            // Escape empties the box, or closes History when it is empty,
            // Up and Down move the keyboard's row and Enter opens it. A key press marked handled never becomes
            // typed text on Windows, so only these, which type nothing, are
            // taken, and only with no modifier held.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    // Empties the box; in an empty one, closes History.
                    "escape" => match &this.grep {
                        Some(grep) if !grep.read(cx).value().is_empty() => {
                            this.clear_grep(window, cx);
                        }
                        _ => {
                            let nav = this.core.nav.clone();
                            nav.update(cx, |nav, cx| {
                                if nav.history_docked {
                                    nav.toggle_history_dock(cx);
                                }
                            });
                        }
                    },
                    "up" => this.move_selection(-1, cx),
                    "down" => this.move_selection(1, cx),
                    // Enter opens the keyboard's row; with no row, it looks in
                    // older conversations at once, not waiting out the pause.
                    "enter" => match this.selected_ix() {
                        Some(ix) => this.open_row(ix, cx),
                        None => this.search_sources(cx),
                    },
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(ui::icon("search", 13., p.muted))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(Input::new(&grep).appearance(false)),
            )
            .when(typed, |field| {
                field.child(
                    Button::new("history-grep-clear")
                        .icon(gpui_kit::component::Icon::empty().path("icons/x.svg"))
                        .ghost()
                        .xsmall()
                        .tooltip("Clear (Esc)")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.clear_grep(window, cx);
                        })),
                )
            });
        Some([field.into_any_element(), sort.into_any_element()])
    }

    fn header(&self, listing: Option<Bucket>, tools: Option<[AnyElement; 2]>) -> AnyElement {
        let p = palette();
        let nav = self.core.nav.clone();
        let docked = self.docked;
        let close = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            nav.update(cx, |nav, cx| {
                if docked {
                    nav.toggle_history_dock(cx);
                } else {
                    nav.set_pane(None, cx);
                }
            });
        };
        let close = Button::new(if docked {
            "history-dock-close"
        } else {
            "state-list-close"
        })
        .icon(gpui_kit::component::Icon::empty().path("icons/x.svg"))
        .ghost()
        .xsmall()
        .tooltip(if docked {
            "Hide History"
        } else {
            "Close (Esc)"
        })
        .on_click(close);
        // "12 of 136" while a grep leaves some out.
        let count = if self.rows.len() == self.total {
            self.rows.len().to_string()
        } else {
            format!("{} of {}", self.rows.len(), self.total)
        };
        // The count takes the spare room, unless the Grep box is there to.
        let count = div()
            .when(tools.is_none(), |el| el.flex_1())
            .flex_shrink_0()
            .min_w(px(0.))
            .text_size(sz::sm())
            .text_color(p.extra_muted)
            .child(count);
        let header = div()
            .h(px(40.))
            .flex_shrink_0()
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(p.border);
        let Some(state) = listing else {
            return header
                .child(ui::icon("list-clock", 14., p.muted))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(p.foreground)
                        .child("History"),
                )
                .child(count)
                .children(tools.into_iter().flatten())
                .child(close)
                .into_any_element();
        };
        let nav = self.core.nav.clone();
        let show = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            // What a click on the count did before it opened this list.
            nav.update(cx, |nav, cx| {
                nav.set_pane(None, cx);
                if nav.layout != "lanes" {
                    nav.layout = "lanes".into();
                    nav.save();
                }
                nav.set_state_highlight(Some(state), cx);
                cx.notify();
            });
        };
        header
            .child(ui::agent_dot(state))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(p.foreground)
                    .child(state.label()),
            )
            .child(count)
            .child(
                Button::new("state-list-board")
                    .icon(gpui_kit::component::Icon::empty().path("icons/kanban.svg"))
                    .label("Show on board")
                    .ghost()
                    .xsmall()
                    .tooltip("Single them out on the Lanes board")
                    .on_click(show),
            )
            .child(close)
            .into_any_element()
    }

    /// Redraws now and then while open, so "3m ago" keeps up.
    fn keep_ticking(&mut self, cx: &mut Context<Self>) {
        if self.tick_queued || self.shown.is_none() {
            return;
        }
        self.tick_queued = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TICK).await;
            let _ = this.update(cx, |this, cx| {
                this.tick_queued = false;
                if this.shown.is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// Where a hostless citation lands. `Several` when the agent id is on more
/// than one host: it is not the first of them.
enum Citation<'a> {
    Row(&'a StateRow),
    Several,
    None,
}

fn citation<'a>(rows: &'a [StateRow], excerpt: &Excerpt) -> Citation<'a> {
    if excerpt.host.is_none() {
        let mut hosts: Vec<&HostId> = Vec::new();
        for row in rows.iter().filter(|row| row.agent_id == excerpt.agent) {
            if !hosts.contains(&&row.host) {
                hosts.push(&row.host);
            }
        }
        if hosts.len() > 1 {
            return Citation::Several;
        }
    }
    match rows.iter().find(|row| {
        row.agent_id == excerpt.agent && excerpt.host.as_ref().is_none_or(|host| host == &row.host)
    }) {
        Some(row) => Citation::Row(row),
        None => Citation::None,
    }
}

/// A citation that names no host, shown on its own. Enter does not open it:
/// it has no workspace, so it is not a link to a guessed host.
fn unlinked_citation(excerpt: &Excerpt) -> StateRow {
    StateRow {
        host: HostId::default(),
        agent_id: excerpt.agent.clone(),
        state: Bucket::Attention,
        workspace_id: None,
        title: excerpt
            .title
            .clone()
            .unwrap_or_else(|| excerpt.agent.clone()),
        place: "more than one host".into(),
        provider: String::new(),
        model: None,
        changed_at: None,
        background: false,
        detail: Some(matched_line(excerpt)),
        reply: None,
        labels: Vec::new(),
        created_at: None,
        prompted_at: None,
    }
}

/// Where a find source found an agent, as its row says it: "matched in a
/// reply 3d ago: …the release checklist…".
fn matched_line(excerpt: &Excerpt) -> String {
    let kind = excerpt.kind.as_deref().map(|kind| match kind {
        "tool_call" => "tool call".to_string(),
        other => other.replace('_', " "),
    });
    let ago = excerpt.at.as_deref().map(time_ago);
    let place = match (kind, ago) {
        (Some(kind), Some(ago)) => format!("matched in a {kind} {ago}"),
        (Some(kind), None) => format!("matched in a {kind}"),
        (None, Some(ago)) => format!("matched {ago}"),
        (None, None) => "matched".to_string(),
    };
    let text = fleet::preview::first_line(excerpt.text.trim());
    if text.is_empty() {
        place
    } else {
        format!("{place}: {text}")
    }
}

/// Whether History is docked.
fn core_docked(core: &Core, cx: &App) -> bool {
    core.nav.read(cx).history_docked
}

impl Render for StateList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let Some((listing, _)) = self.shown else {
            return div().into_any_element();
        };
        self.keep_ticking(cx);
        self.keyboard = (self.grep.as_ref())
            .is_some_and(|grep| grep.read(cx).focus_handle(cx).is_focused(window));
        let tools = if listing.is_none() {
            self.tools(cx)
        } else {
            None
        };
        let header = self.header(listing, tools);
        let body = if self.rows.is_empty() {
            div()
                .flex_1()
                .p(px(16.))
                .text_size(sz::sm())
                .text_color(p.extra_muted)
                .child(if listing.is_some() {
                    "None right now."
                } else if self.total > 0 {
                    "No agents match."
                } else {
                    "No agents yet."
                })
                .into_any_element()
        } else {
            let list = uniform_list(
                "state-list-rows",
                self.rows.len(),
                cx.processor(move |this, range: Range<usize>, _, cx| {
                    this.read_replies(range.clone(), cx);
                    range.map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll)
            .size_full();
            div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .child(list)
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(Scrollbar::vertical(&self.scroll)),
                )
                .into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }
}

/// Where the keyboard's row is. None when nothing has been chosen, even
/// when rows exist: the first row is not an implicit choice.
fn row_highlight(selected: Option<&(HostId, String)>, rows: &[StateRow]) -> Option<usize> {
    let (host, agent) = selected?;
    rows.iter()
        .position(|row| &row.host == host && &row.agent_id == agent)
}

/// The row Up or Down lands on. With nothing chosen, Down takes the first
/// and Up the last; a chosen row stops at either end.
fn highlight_step(current: Option<usize>, len: usize, by: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len as isize - 1;
    let ix = match current {
        Some(ix) => ix as isize + by,
        None if by < 0 => last,
        None => 0,
    };
    Some(ix.clamp(0, last) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_on(host: &str, agent: &str) -> StateRow {
        StateRow {
            host: HostId::new(host),
            ..row(agent)
        }
    }

    fn row(agent: &str) -> StateRow {
        StateRow {
            host: HostId::new("h"),
            agent_id: agent.into(),
            state: Bucket::Attention,
            workspace_id: None,
            title: agent.into(),
            place: String::new(),
            provider: String::new(),
            model: None,
            changed_at: None,
            background: false,
            detail: None,
            reply: None,
            labels: Vec::new(),
            created_at: None,
            prompted_at: None,
        }
    }

    #[test]
    fn the_row_at_the_top_stays_there_as_rows_move() {
        let old: Vec<StateRow> = ["a", "b", "c", "d"].map(row).into();
        let new: Vec<StateRow> = ["x", "y", "a", "b", "c", "d"].map(row).into();
        // Two rows and ten pixels down, at "c": "c" moved down two.
        let top = 2. * ROW_HEIGHT + 10.;
        assert_eq!(kept_top(top, &old, &new), Some(4. * ROW_HEIGHT + 10.));
        // At the very top the list stays at the top, new rows in view.
        assert_eq!(kept_top(0., &old, &new), None);
        // A row that left the state leaves the scroll where it was.
        let gone: Vec<StateRow> = ["a", "b", "d"].map(row).into();
        assert_eq!(kept_top(top, &old, &gone), None);
    }

    #[test]
    fn replies_are_read_once_and_again_only_after_a_change() {
        assert!(needs_read(None, None));
        let changed = Some("2026-10-02T00:00:00Z".to_string());
        let fresh = Reply {
            line: Some("Done.".into()),
            read_for: changed.clone(),
            read_at: Instant::now(),
        };
        assert!(!needs_read(Some(&fresh), changed.as_ref()));
        // Changed since, but read a moment ago: not yet.
        let later = Some("2026-10-03T00:00:00Z".to_string());
        assert!(!needs_read(Some(&fresh), later.as_ref()));
        let old = Reply {
            read_at: Instant::now().checked_sub(REREAD_AFTER).unwrap(),
            ..fresh
        };
        assert!(needs_read(Some(&old), later.as_ref()));
        assert!(!needs_read(Some(&old), changed.as_ref()));
        // Nothing found: tried again only after a while.
        let empty = Reply {
            line: None,
            read_for: changed.clone(),
            read_at: Instant::now(),
        };
        assert!(!needs_read(Some(&empty), later.as_ref()));
    }

    #[test]
    fn the_highlight_stays_on_its_agent_as_rows_reorder() {
        let rows: Vec<StateRow> = ["a", "b", "c"].map(row).into();
        let key = (HostId::new("h"), "b".into());
        assert_eq!(row_highlight(Some(&key), &rows), Some(1));
        let reordered: Vec<StateRow> = ["c", "a", "b"].map(row).into();
        assert_eq!(row_highlight(Some(&key), &reordered), Some(2));
        assert_eq!(row_highlight(None, &reordered), None);
        let gone: Vec<StateRow> = ["a", "c"].map(row).into();
        assert_eq!(row_highlight(Some(&key), &gone), None);
    }

    #[test]
    fn the_first_move_from_no_highlight_lands_on_an_end() {
        assert_eq!(highlight_step(None, 4, 1), Some(0));
        assert_eq!(highlight_step(None, 4, -1), Some(3));
        assert_eq!(highlight_step(Some(1), 4, 1), Some(2));
        assert_eq!(highlight_step(Some(0), 4, -1), Some(0));
        assert_eq!(highlight_step(None, 0, 1), None);
    }

    #[test]
    fn a_hostless_citation_on_two_hosts_is_not_given_one() {
        let rows = vec![row_on("host-a", "agent-1"), row_on("host-b", "agent-1")];
        let excerpt = Excerpt {
            host: None,
            agent: "agent-1".into(),
            text: "needle".into(),
            title: Some("One".into()),
            ..Excerpt::default()
        };
        assert!(matches!(citation(&rows, &excerpt), Citation::Several));
        let shown = unlinked_citation(&excerpt);
        assert!(shown.host.is_empty());
        assert!(shown.workspace_id.is_none());
        assert_eq!(shown.place, "more than one host");
        let one = vec![row_on("host-a", "agent-1")];
        assert!(
            matches!(citation(&one, &excerpt), Citation::Row(row) if row.host.as_str() == "host-a")
        );
        let known = Excerpt {
            host: Some(HostId::new("host-b")),
            ..excerpt
        };
        assert!(
            matches!(citation(&rows, &known), Citation::Row(row) if row.host.as_str() == "host-b")
        );
    }
}
