//! Find on the board (Ctrl+F, Cmd+F on macOS). As you type, literal matches
//! from everything the board knows: card titles, workspaces, hosts, tools,
//! and the text of every conversation already loaded. Matching cards are
//! outlined and the rest dimmed. Once typing pauses, or on Enter with no
//! result chosen, find sources (Reef in reef mode, then extensions') add
//! matches from conversations crusteo has not loaded, in a section of their
//! own below, "In older conversations"; they never move the result chosen.
//! The arrow keys step through the results, pointing the board at each;
//! Enter on one opens its card at the match.
//!
//! Ask: a question typed after a `?`, the Ask button or its key, sent on
//! Enter to the first source that answers questions; offered only when one
//! does. While the box starts with `?` it neither finds nor searches.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use fleet::HostId;
use fleet::lanes::{LaneCard, LaneGrouping, LaneKind};
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, Entity, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div, px,
};
use gpui_kit::prelude::FluentBuilder;

use super::find_chat::Side;
use super::{Lane, Lanes, Row};
use crate::extensions::Found as SourceFound;
use crate::extensions::{EntryAt, Excerpt};
use crate::theme::{palette, size, with_alpha};
use crate::ui;

/// The most results listed; a query that matches more is too broad to step
/// through anyway.
const MAX_HITS: usize = 200;
/// The most results from older conversations listed.
const MAX_OLDER: usize = 50;
/// How long typing pauses before find sources are asked.
pub(crate) const PAUSE: Duration = Duration::from_millis(500);

/// The question in a query that asks, after its leading `?`.
pub(crate) fn question(query: &str) -> Option<&str> {
    query.trim_start().strip_prefix('?').map(str::trim)
}

/// What an edit does to an ask already on screen. The text is no longer the
/// question that was sent, so the bar must not stay on "Asking…" and the
/// previous answer must not stay under the new text.
fn edit_drops_ask(extra: &Extra, query: &str) -> bool {
    matches!(
        extra,
        Extra::Asking(_) | Extra::Answered(_) | Extra::Failed(_, _)
    ) || question(query).is_some()
}

/// Whether the edit timer armed at `armed` should still run. Enter moves
/// `typed` on, so a timer from before Enter does not cancel what Enter started.
fn edit_timer_due(typed: u64, armed: u64) -> bool {
    typed == armed
}

/// What Enter does with the bar as it stands.
struct EnterDoes {
    /// The edit's pass is still waiting, so it runs before Enter acts.
    refresh: bool,
    act: EnterAct,
}

/// Open the highlighted result, ask the question, or search. An empty
/// question (a bare `?`) is `Ask` with nothing to send.
enum EnterAct {
    Open,
    Ask(String),
    Search,
}

/// What Enter does. A pass still waiting runs first: the rows on screen
/// are the previous query until it does, so a highlight from before it
/// is not opened. Then the highlight opens, a question is asked, or the
/// query is searched.
fn enter_does(pending: bool, highlighted: bool, query: &str) -> EnterDoes {
    let act = if highlighted && !pending {
        EnterAct::Open
    } else {
        match question(query) {
            Some(text) => EnterAct::Ask(text.to_string()),
            None => EnterAct::Search,
        }
    };
    EnterDoes {
        refresh: pending,
        act,
    }
}

/// A task that has already finished. One still sitting in the list would
/// make the next search leave at once.
fn drop_finished(tasks: &mut Vec<Task<()>>) {
    tasks.retain(|task| !task.is_ready());
}

/// Cards, as host and agent.
type CardKeys = Rc<HashSet<(HostId, String)>>;

pub(super) struct Find {
    pub(super) input: Entity<InputState>,
    pub(super) chat: Option<super::find_chat::ChatFind>,
    pub(super) side: Side,
    pub(super) bar: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// The board's own results, from what is loaded.
    hits: Vec<Hit>,
    /// Find sources' results, from conversations not loaded: listed after
    /// the board's, under "In older conversations".
    older: Vec<Hit>,
    /// Each source's latest answer, by name, which `older` is made from.
    answers: Vec<(SharedString, SourceFound)>,
    /// A source's note on its answer, shown quietly under the summary.
    note: Option<String>,
    /// Find sources asked for the current query; dropping them stops them.
    tasks: Vec<Task<()>>,
    /// Sources not done answering yet.
    searching: usize,
    /// The result the board points at, in the board's results then the
    /// older ones; none means Enter searches (or asks, after a `?`).
    selected: Option<usize>,
    /// The cards that match, as host and agent, for outlining and dimming.
    pub(super) matches: Rc<HashSet<(HostId, String)>>,
    /// Collapsed lanes whose name or cards match, by key, so their tabs
    /// light up too.
    pub(super) collapsed: Rc<HashSet<String>>,
    /// The cards a label, host or workspace result covers, while the bar
    /// points at it: outlined in place of the matches.
    pub(super) cover: Option<CardKeys>,
    extra: Extra,
    /// A query is typed: the board outlines matches and dims the rest.
    pub(super) active: bool,
    /// Bumped per query, so a late source's reply for an old one is dropped.
    generation: u64,
    /// The last query and every card it matched, so a longer one need only
    /// check those.
    last: Option<(String, CardKeys)>,
    /// Keystrokes so far, and whether the search for the latest is to come.
    typed: u64,
    pending: bool,
    _events: Subscription,
}

#[derive(Clone)]
struct Hit {
    host: HostId,
    agent: String,
    title: String,
    lane: String,
    snippet: String,
    /// The conversation item the match is in, to scroll to.
    item: Option<String>,
    /// The timeline entry a source's match is in, as its epoch, place and
    /// time, to load and scroll to.
    entry: Option<EntryAt>,
    /// The record id a source's match is, when it has one. The highlight
    /// follows this, not the snippet, which changes as the age label ticks.
    record: Option<String>,
    /// The find source it came from, by name; none for the board's own.
    from: Option<SharedString>,
    /// What the result is: a card, or a collapsed lane, label, host or
    /// workspace that matches by name.
    target: Target,
}

impl Hit {
    /// What a source's result is, to keep it chosen as results change.
    /// The record when it has one; otherwise the agent, the item, and the
    /// entry's epoch and place. The snippet and the age label are drawn
    /// text, so they are not part of it, and neither is the time's shape.
    fn key(&self) -> HitKey {
        if let Some(record) = self.record.as_ref().filter(|id| !id.is_empty()) {
            return HitKey::Record(record.clone());
        }
        HitKey::Place {
            host: self.host.clone(),
            agent: self.agent.clone(),
            item: self.item.clone(),
            epoch: self.entry.as_ref().map(|entry| entry.epoch.clone()),
            seq: self.entry.as_ref().map(|entry| entry.seq),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HitKey {
    Record(String),
    Place {
        host: HostId,
        agent: String,
        item: Option<String>,
        epoch: Option<String>,
        seq: Option<u64>,
    },
}

/// The "searching…" line when no older hit has arrived yet. It follows
/// the board's own hits; it does not sit above them.
fn searching_status_below(board: usize, hits: usize, searching: bool) -> bool {
    searching && hits == board
}

/// An ask that came back with hits or a note and no answer text. Reef does
/// that when its backend is quiet and it answers from its own index.
fn ask_fell_back(answers: &[(SharedString, SourceFound)]) -> bool {
    answers.iter().any(|(_, found)| {
        found.answer.as_ref().is_none_or(|text| text.is_empty())
            && (found.note.is_some() || !found.excerpts.is_empty())
    })
}

/// Cards to outline: the board's own matches, plus older hits still in the
/// latest answers. A card a source no longer returns is not kept.
fn board_matches(
    local: impl IntoIterator<Item = (HostId, String)>,
    older: impl IntoIterator<Item = (HostId, String)>,
) -> HashSet<(HostId, String)> {
    local.into_iter().chain(older).collect()
}

#[derive(Clone, PartialEq)]
enum Target {
    Card,
    /// An agent not on the board, as its workspace: opened where it is.
    Agent(String),
    /// The agent id is on more than one host and the source named none.
    /// Shown, and not opened: guessing a host would open the wrong one.
    SeveralHosts,
    /// A collapsed lane, by key.
    Lane(String),
    /// A label, by key.
    Label(String),
    Host(HostId),
    /// A workspace, as host and id.
    Workspace(HostId, String),
}

/// The most results of each kind that is not a card.
const MAX_NAMED: usize = 6;

/// What extensions' find sources are doing for the current query.
enum Extra {
    Idle,
    Searching,
    /// Asking the named source.
    Asking(SharedString),
    Answered(String),
    /// The named source failed.
    Failed(SharedString, String),
}

impl Find {
    /// The result at `at`: the board's, then the older ones.
    fn hit(&self, at: usize) -> Option<&Hit> {
        self.hits
            .get(at)
            .or_else(|| self.older.get(at - self.hits.len()))
    }

    fn count(&self) -> usize {
        self.hits.len() + self.older.len()
    }

    /// The card the board points at, if any.
    pub(super) fn pointed(&self) -> Option<(&HostId, &str)> {
        let hit = self.hit(self.selected?)?;
        if hit.target != Target::Card {
            return None;
        }
        Some((&hit.host, hit.agent.as_str()))
    }

    /// The collapsed lane the find bar points at, if any.
    pub(super) fn pointed_lane(&self) -> Option<&str> {
        match &self.hit(self.selected?)?.target {
            Target::Lane(key) => Some(key),
            _ => None,
        }
    }

    /// Drops what find sources were asked and have said.
    fn forget_sources(&mut self) {
        self.tasks.clear();
        self.searching = 0;
        self.answers.clear();
        self.older.clear();
        self.note = None;
        if self.selected.is_some_and(|at| at >= self.hits.len()) {
            self.selected = None;
        }
    }
}

/// Where `needle` (lowercase) is in `haystack`, ignoring case, as a byte
/// offset into `haystack` at a character's start. Lower case can change a
/// character's length, so the lowered text maps back to where each of its
/// bytes came from rather than its offsets being used as they are.
pub(super) fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let mut lower = String::with_capacity(haystack.len());
    let mut from = Vec::with_capacity(haystack.len());
    for (at, c) in haystack.char_indices() {
        for low in c.to_lowercase() {
            lower.push(low);
            from.resize(lower.len(), at);
        }
    }
    let at = lower.find(needle)?;
    Some(from.get(at).copied().unwrap_or(0))
}

/// A loaded conversation's messages, lowercased once for find, with what
/// they were made from: its length and its last message's, so a conversation
/// that grew or is streaming is lowercased again.
pub(super) struct Indexed {
    stamp: (usize, usize),
    items: Vec<(String, String)>,
}

/// What a card matched: the line to show, and the conversation item when
/// the match is in one.
type Found = HashMap<(HostId, String), (String, Option<String>)>;

pub(super) fn message_text(kind: &fleet::timeline::ItemKind) -> Option<&str> {
    match kind {
        fleet::timeline::ItemKind::User { text, .. }
        | fleet::timeline::ItemKind::Assistant { text, .. } => Some(text),
        _ => None,
    }
}

/// Where a card matches: in its loaded conversation first, which says where
/// to scroll, else in its title, workspace, host, tool or model.
fn card_match(
    card: &fleet::lanes::LaneCard,
    query: &str,
    store: &crate::app::FleetStore,
    index: &mut HashMap<(HostId, String), Indexed>,
    cx: &gpui_kit::gpui::App,
) -> Option<(String, Option<String>)> {
    let in_conversation = store
        .session(&card.host, &card.agent_id)
        .and_then(|session| {
            let timeline = &session.read(cx).timeline;
            let stamp = (
                timeline.items().count(),
                timeline
                    .items()
                    .last()
                    .and_then(|item| message_text(&item.kind))
                    .map_or(0, str::len),
            );
            let key = (card.host.clone(), card.agent_id.clone());
            let indexed = index.entry(key).or_insert_with(|| Indexed {
                stamp: (usize::MAX, 0),
                items: Vec::new(),
            });
            if indexed.stamp != stamp {
                indexed.items = timeline
                    .items()
                    .filter_map(|item| {
                        Some((item.id.clone(), message_text(&item.kind)?.to_lowercase()))
                    })
                    .collect();
                indexed.stamp = stamp;
            }
            let (id, _) = indexed
                .items
                .iter()
                .find(|(_, lower)| lower.contains(query))?;
            let text = timeline
                .items()
                .find(|item| item.id == *id)
                .and_then(|item| message_text(&item.kind))?;
            Some((
                snippet(text, find_ci(text, query).unwrap_or(0)),
                Some(id.clone()),
            ))
        });
    in_conversation.or_else(|| {
        [
            card.title.as_str(),
            card.workspace_name.as_str(),
            card.host.as_str(),
            card.provider.as_str(),
            card.model.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .find(|field| find_ci(field, query).is_some())
        .map(|field| (field.to_string(), None))
    })
}
/// A source's excerpt as an older result: on its agent's card when the
/// board shows it (a collapsed lane included), else on the agent where it
/// is. An agent the fleet no longer lists is kept when the excerpt names a
/// workspace, so an archived agent's hit can still be opened.
fn older_hit(
    name: &SharedString,
    excerpt: &Excerpt,
    lanes: &[Rc<Lane>],
    fleet: &fleet::Fleet,
) -> Option<Hit> {
    let whose = |host: &HostId| excerpt.host.as_ref().is_none_or(|h| h == host);
    let what = {
        let ago = (excerpt.at.as_deref())
            .map(fleet::clock::time_ago)
            .unwrap_or_default();
        let text = snippet(excerpt.text.trim(), 0);
        [excerpt.kind.clone().unwrap_or_default(), ago, text]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    };
    // No host, and the id is on more than one: do not pick the first.
    if excerpt.host.is_none() && hosts_naming(fleet, lanes, &excerpt.agent).len() > 1 {
        return Some(Hit {
            host: HostId::default(),
            agent: excerpt.agent.clone(),
            title: excerpt
                .title
                .clone()
                .unwrap_or_else(|| excerpt.agent.clone()),
            lane: "more than one host".into(),
            snippet: what,
            item: None,
            entry: excerpt.entry(),
            record: excerpt.record.clone(),
            from: Some(name.clone()),
            target: Target::SeveralHosts,
        });
    }
    let on_board = lanes.iter().find_map(|lane| {
        let card = (lane.cards.iter()).find(|c| c.agent_id == excerpt.agent && whose(&c.host))?;
        Some((lane, card))
    });
    if let Some((lane, card)) = on_board {
        return Some(Hit {
            host: card.host.clone(),
            agent: card.agent_id.clone(),
            title: card.title.clone(),
            lane: lane.title.clone(),
            snippet: what.clone(),
            item: None,
            entry: excerpt.entry(),
            record: excerpt.record.clone(),
            from: Some(name.clone()),
            target: Target::Card,
        });
    }
    let listed = fleet.hosts.iter().find_map(|host| {
        if !whose(host.id()) {
            return None;
        }
        let agent = fleet.agent(host.id(), &excerpt.agent)?;
        Some((
            host.id().clone(),
            agent.display_title(),
            agent.workspace_id.clone(),
        ))
    });
    let (host, title, workspace) = match listed {
        Some((host, title, Some(workspace))) => (host, title, workspace),
        Some(_) => return None,
        None => {
            let host = excerpt.host.clone()?;
            let workspace = excerpt.workspace.clone().filter(|name| !name.is_empty())?;
            let title = excerpt
                .title
                .clone()
                .unwrap_or_else(|| excerpt.agent.clone());
            (host, title, workspace)
        }
    };
    Some(Hit {
        host,
        agent: excerpt.agent.clone(),
        title,
        lane: "not on the board".into(),
        snippet: what,
        item: None,
        entry: excerpt.entry(),
        record: excerpt.record.clone(),
        from: Some(name.clone()),
        target: Target::Agent(workspace),
    })
}

/// Hosts that list `agent`, on the board or in a directory.
fn hosts_naming(fleet: &fleet::Fleet, lanes: &[Rc<Lane>], agent: &str) -> Vec<HostId> {
    let mut hosts = Vec::new();
    let mut add = |host: &HostId| {
        if !host.is_empty() && !hosts.contains(host) {
            hosts.push(host.clone());
        }
    };
    for lane in lanes {
        for card in &lane.cards {
            if card.agent_id == agent {
                add(&card.host);
            }
        }
    }
    for host in &fleet.hosts {
        if host.directory.agents.contains_key(agent) {
            add(host.id());
        }
    }
    hosts
}

/// The workspace id `name` is, when it is an id already or the title of one
/// on `host`. A name the fleet does not know is kept, so the tab can still
/// be asked for.
fn workspace_id(fleet: &fleet::Fleet, host: &HostId, name: &str) -> String {
    let Some(host) = fleet.host(host) else {
        return name.to_string();
    };
    if host.directory.workspaces.contains_key(name) {
        return name.to_string();
    }
    host.directory
        .workspaces
        .values()
        .find(|workspace| workspace.title.as_deref() == Some(name) || workspace.name == name)
        .map(|workspace| workspace.id.clone())
        .unwrap_or_else(|| name.to_string())
}

/// A line of context around `at` in `text`.
pub(super) fn snippet(text: &str, at: usize) -> String {
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(40)
        .map_or(0, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .nth(100)
        .map_or(text.len(), |(i, _)| at + i);
    let mut line: String = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if start > 0 {
        line.insert(0, '…');
    }
    if end < text.len() {
        line.push('…');
    }
    line
}

impl Lanes {
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = &self.find {
            let input = find.input.clone();
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find on the board…"));
        let _events =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.find_changed(window, cx),
                    InputEvent::PressEnter { .. } => this.find_enter(window, cx),
                    _ => {}
                },
            );
        input.update(cx, |input, cx| input.focus(window, cx));
        self.find = Some(Find {
            input,
            chat: None,
            side: Side::Fleet,
            bar: Rc::default(),
            hits: Vec::new(),
            older: Vec::new(),
            answers: Vec::new(),
            note: None,
            tasks: Vec::new(),
            searching: 0,
            selected: None,
            matches: Rc::new(HashSet::new()),
            collapsed: Rc::new(HashSet::new()),
            cover: None,
            extra: Extra::Idle,
            active: false,
            generation: 0,
            last: None,
            typed: 0,
            pending: false,
            _events,
        });
        if let Some((host, agent)) = self.find_chat_target() {
            self.scope_find_chat(&host, &agent, window, cx);
            if let Some(find) = &mut self.find {
                find.side = Side::Chat;
            }
        }
        cx.notify();
    }

    /// Ask: the find bar, open, with a `?` in it for the question.
    pub(super) fn open_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_find(window, cx);
        let Some(find) = &self.find else {
            return;
        };
        let input = find.input.clone();
        let typed = input.read(cx).value().to_string();
        if question(&typed).is_none() {
            input.update(cx, |input, cx| input.set_value("? ", window, cx));
            // Setting the value sends no change event.
            self.find_changed(window, cx);
        }
        input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub(super) fn escape_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_find_chat(true, cx);
        self.close_find(window, cx);
    }

    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_find_chat(false, cx);
        if self.find.take().is_some() {
            // The index copies every searched conversation; don't hold it
            // while the bar is closed.
            self.find_index.borrow_mut().clear();
            self.focus.focus(window, cx);
            // The collapsed-lane tabs live in a toolbar.
            self.core.toolbars.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub(super) fn find_query(&self, cx: &Context<Self>) -> String {
        self.find
            .as_ref()
            .map(|find| find.input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default()
    }

    /// The query changed. The search runs a frame later, so what was typed
    /// shows first, with "Searching…" if it takes a moment; quick typing
    /// skips the searches in between.
    fn find_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        find.typed += 1;
        find.pending = true;
        // The rows on screen belong to the previous query. Enter must not
        // open one of them, and an ask for that query is no longer the one
        // in the box.
        find.selected = None;
        let query = find.input.read(cx).value().to_string();
        if edit_drops_ask(&find.extra, &query) {
            find.generation += 1;
            find.forget_sources();
            find.extra = Extra::Idle;
        }
        let typed = find.typed;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(find) = &mut this.find else {
                    return;
                };
                if !edit_timer_due(find.typed, typed) {
                    return;
                }
                find.pending = false;
                this.run_find(window, cx);
            });
        })
        .detach();
    }

    /// Lists the literal matches, and find sources' ones once typing
    /// pauses. A query that asks (`?…`) does neither: it waits for Enter.
    fn run_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.find_query(cx);
        if question(&query).is_some() {
            if let Some(find) = &mut self.find {
                find.generation += 1;
                find.forget_sources();
                find.hits.clear();
                find.selected = None;
                find.active = false;
                find.cover = None;
                find.matches = Rc::new(HashSet::new());
                find.collapsed = Rc::new(HashSet::new());
                find.last = None;
                // A question waits for Enter. Nothing is asking until then,
                // so a timer must not leave the bar on "Asking…".
                find.extra = Extra::Idle;
                find.side = Side::Fleet;
            }
            self.find_chat_grew(cx);
            self.core.toolbars.update(cx, |_, cx| cx.notify());
            cx.notify();
            return;
        }
        let found = if query.is_empty() {
            Found::new()
        } else {
            self.match_cards(&query, cx)
        };
        let mut hits = self.local_hits(&found, cx);
        let collapsed = if query.is_empty() {
            HashSet::new()
        } else {
            self.collapsed_matches(&query, &found, cx)
        };
        let last =
            (!query.is_empty()).then(|| (query.clone(), Rc::new(found.into_keys().collect())));
        // Matching collapsed lanes come first: on the board they are only
        // tabs, easy to miss.
        let lane_hits: Vec<Hit> = self
            .current_lanes(cx)
            .iter()
            .filter(|lane| collapsed.contains(&lane.key))
            .map(|lane| Hit {
                host: HostId::default(),
                agent: String::new(),
                title: lane.title.clone(),
                lane: "collapsed lane".into(),
                snippet: match lane.cards.len() {
                    1 => "1 card · Enter restores the lane".into(),
                    n => format!("{n} cards · Enter restores the lane"),
                },
                item: None,
                entry: None,
                record: None,
                from: None,
                target: Target::Lane(lane.key.clone()),
            })
            .collect();
        // Then labels, hosts and workspaces whose names match.
        let mut named = lane_hits;
        if !query.is_empty() {
            named.extend(self.named_hits(&query, cx));
        }
        hits.splice(0..0, named);
        let Some(find) = &mut self.find else {
            return;
        };
        find.generation += 1;
        // A new query: what sources said of the last one goes, and they stop.
        find.forget_sources();
        find.selected = None;
        find.active = !query.is_empty();
        find.extra = Extra::Idle;
        find.cover = None;
        find.matches = Rc::new(
            hits.iter()
                .filter(|h| h.target == Target::Card)
                .map(|h| (h.host.clone(), h.agent.clone()))
                .collect(),
        );
        find.hits = hits;
        find.collapsed = Rc::new(collapsed);
        find.last = last;
        let (generation, typed) = (find.generation, find.typed);
        self.find_chat_grew(cx);
        self.core.toolbars.update(cx, |_, cx| cx.notify());
        cx.notify();
        // Find sources once typing pauses: the board's matches stay instant.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            let _ = this.update(cx, |this, cx| {
                let still = (this.find.as_ref()).is_some_and(|find| {
                    find.generation == generation && edit_timer_due(find.typed, typed)
                });
                if still {
                    this.search_sources(cx);
                }
            });
        })
        .detach();
    }

    /// Asks every find source for what matches the query, in conversations
    /// not loaded. Their answers stream into the older results as they come.
    fn search_sources(&mut self, cx: &mut Context<Self>) {
        let query = self.find_query(cx);
        if query.chars().count() < 2 || question(&query).is_some() {
            return;
        }
        let sources = crate::app::find::sources(&self.core, cx);
        let Some(find) = &mut self.find else {
            return;
        };
        if sources.is_empty() || find.searching > 0 || !find.tasks.is_empty() {
            return;
        }
        let generation = find.generation;
        find.extra = Extra::Searching;
        find.searching = sources.len();
        for source in sources {
            let name = source.name();
            let mut answers = crate::extensions::in_find_consumer(&format!("board:{name}"), || {
                source.search(&query)
            });
            find.tasks.push(cx.spawn(async move |this, cx| {
                while let Some(answer) = answers.next().await {
                    let name = name.clone();
                    let kept = this.update(cx, |this, cx| {
                        this.source_answered(generation, name, answer, false, cx)
                    });
                    if !matches!(kept, Ok(true)) {
                        return;
                    }
                }
                let _ = this.update(cx, |this, cx| this.source_done(generation, cx));
            }));
        }
        cx.notify();
    }

    /// A source's answer (each replacing its last): its excerpts become
    /// older results; an ask's answer and note show. False when the query
    /// has moved on and the source should stop.
    fn source_answered(
        &mut self,
        generation: u64,
        name: SharedString,
        answer: Result<SourceFound, String>,
        asking: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(find) = &mut self.find else {
            return false;
        };
        if find.generation != generation {
            return false;
        }
        match answer {
            Ok(found) => {
                if found.note.is_some() {
                    find.note = found.note.clone();
                }
                if asking && let Some(text) = &found.answer {
                    find.extra = Extra::Answered(text.clone());
                }
                match find.answers.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, last)) => *last = found,
                    None => find.answers.push((name, found)),
                }
            }
            // One source failing leaves the others' results; an ask's says so.
            Err(error) if asking => find.extra = Extra::Failed(name, error),
            Err(_) => {}
        }
        self.rebuild_older(cx);
        true
    }

    /// A source has said all it will.
    fn source_done(&mut self, generation: u64, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        if find.generation != generation {
            return;
        }
        find.searching = find.searching.saturating_sub(1);
        if find.searching == 0 {
            find.extra = match std::mem::replace(&mut find.extra, Extra::Idle) {
                Extra::Searching => Extra::Idle,
                // A fallback answers with hits or a note and no answer text.
                // That is an answer, not a failure.
                Extra::Asking(name) if !ask_fell_back(&find.answers) => {
                    Extra::Failed(name, "no answer came".into())
                }
                Extra::Asking(_) => Extra::Idle,
                other => other,
            };
        }
        cx.notify();
    }

    /// The older results, made again from the sources' latest answers: each
    /// excerpt as a result on its agent's card, or on its agent where it is
    /// when the board does not show it. The result chosen stays chosen.
    fn rebuild_older(&mut self, cx: &mut Context<Self>) {
        // Collapsed lanes are off the board but their cards are still there.
        let lanes = self.current_lanes(cx);
        let store = self.core.store.read(cx);
        let fleet = &store.fleet;
        let Some(find) = &self.find else {
            return;
        };
        let chosen = (find.selected)
            .filter(|at| *at >= find.hits.len())
            .and_then(|at| find.hit(at))
            .map(Hit::key);
        let mut older: Vec<Hit> = Vec::new();
        for (name, found) in &find.answers {
            for excerpt in &found.excerpts {
                if older.len() >= MAX_OLDER {
                    break;
                }
                let Some(hit) = older_hit(name, excerpt, &lanes[..], fleet) else {
                    continue;
                };
                if !older.iter().any(|seen| seen.key() == hit.key()) {
                    older.push(hit);
                }
            }
        }
        let on_board: Vec<(HostId, String)> = (older.iter())
            .filter(|hit| hit.target == Target::Card)
            .map(|hit| (hit.host.clone(), hit.agent.clone()))
            .collect();
        let Some(find) = &mut self.find else {
            return;
        };
        let board = find.hits.len();
        find.selected = match (find.selected, chosen) {
            (Some(at), None) if at < board => Some(at),
            (_, Some(key)) => (older.iter())
                .position(|hit| hit.key() == key)
                .map(|at| board + at),
            _ => None,
        };
        find.older = older;
        if find.active {
            let local = find
                .hits
                .iter()
                .filter(|hit| hit.target == Target::Card)
                .map(|hit| (hit.host.clone(), hit.agent.clone()));
            find.matches = Rc::new(board_matches(local, on_board));
        }
        cx.notify();
    }

    /// Every card on the board, collapsed lanes too, that matches, each
    /// checked once. A query that only adds to the last one checks just the
    /// cards that matched that.
    fn match_cards(&self, query: &str, cx: &Context<Self>) -> Found {
        let narrow = self.find.as_ref().and_then(|find| {
            let (last, found) = find.last.as_ref()?;
            query.contains(last.as_str()).then(|| found.clone())
        });
        let store = self.core.store.read(cx);
        let mut index = self.find_index.borrow_mut();
        let mut found = Found::new();
        let mut checked: HashSet<(&str, &str)> = HashSet::new();
        let lanes = self.current_lanes(cx);
        for card in lanes.iter().flat_map(|lane| lane.cards.iter()) {
            if !checked.insert((card.host.as_str(), card.agent_id.as_str())) {
                continue;
            }
            let key = (card.host.clone(), card.agent_id.clone());
            if narrow.as_ref().is_some_and(|narrow| !narrow.contains(&key)) {
                continue;
            }
            if let Some(matched) = card_match(card, query, store, &mut index, cx) {
                found.insert(key, matched);
            }
        }
        // Agents that left the board take their copied text with them.
        index.retain(|(host, agent), _| checked.contains(&(host.as_str(), agent.as_str())));
        found
    }

    /// The collapsed lanes whose name, or any of whose cards, match.
    fn collapsed_matches(&self, query: &str, found: &Found, cx: &Context<Self>) -> HashSet<String> {
        self.current_lanes(cx)
            .iter()
            .filter(|lane| lane.collapsed)
            .filter(|lane| {
                find_ci(&lane.title, query).is_some()
                    || lane
                        .cards
                        .iter()
                        .any(|card| found.contains_key(&(card.host.clone(), card.agent_id.clone())))
            })
            .map(|lane| lane.key.clone())
            .collect()
    }

    /// The matching cards on the board, one result each, first lane first.
    fn local_hits(&self, found: &Found, cx: &Context<Self>) -> Vec<Hit> {
        let lanes = self.arranged(&self.visible_lanes(cx), cx);
        let mut seen: HashSet<(&str, &str)> = HashSet::new();
        let mut hits = Vec::new();
        for lane in lanes.iter() {
            for card in &lane.cards {
                if hits.len() >= MAX_HITS {
                    return hits;
                }
                if !seen.insert((card.host.as_str(), card.agent_id.as_str())) {
                    continue;
                }
                let key = (card.host.clone(), card.agent_id.clone());
                if let Some((snippet, item)) = found.get(&key) {
                    hits.push(Hit {
                        host: card.host.clone(),
                        agent: card.agent_id.clone(),
                        title: card.title.clone(),
                        lane: lane.title.clone(),
                        snippet: snippet.clone(),
                        item: item.clone(),
                        entry: None,
                        record: None,
                        from: None,
                        target: Target::Card,
                    });
                }
            }
        }
        hits
    }

    /// Enter: open the chosen result. With none chosen, a question (after
    /// a `?`) is asked; anything else is searched for in older conversations
    /// at once, without waiting out the pause.
    fn find_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        let query = find.input.read(cx).value().trim().to_string();
        // Typing debounces the search, so Enter right after a keystroke
        // must run the pending pass or it acts on the previous query's hits.
        if find.side == Side::Chat && find.chat.is_some() && question(&query).is_none() {
            if find.pending {
                self.run_find(window, cx);
            }
            self.find_chat_enter(window, cx);
            return;
        }
        let highlighted = find.selected.and_then(|at| find.hit(at)).is_some();
        let decision = enter_does(find.pending, highlighted, &query);
        // A paste plus Enter is still inside the edit delay. The local hits
        // are the previous query until that pass runs; run it before Enter
        // moves past the delay, or the search goes out with the stale rows.
        if decision.refresh {
            self.run_find(window, cx);
        }
        let Some(find) = &mut self.find else {
            return;
        };
        // The edit's deferred pass must not drop the request Enter starts.
        find.typed += 1;
        find.pending = false;
        // A search that already finished is not still running. Left in the
        // list, it makes this search return without asking anyone.
        drop_finished(&mut find.tasks);
        match decision.act {
            EnterAct::Open => {
                if let Some(hit) = find.selected.and_then(|at| find.hit(at)).cloned() {
                    self.open_hit(&hit, window, cx);
                }
            }
            EnterAct::Ask(text) if !text.is_empty() => self.find_ask(text, cx),
            EnterAct::Ask(_) => {}
            EnterAct::Search => self.search_sources(cx),
        }
    }

    /// Asks the first source that answers questions; its answer, and the
    /// excerpts it cites, stream in as they come.
    fn find_ask(&mut self, question: String, cx: &mut Context<Self>) {
        let asker = crate::app::find::asker(&self.core, cx);
        let Some(find) = &mut self.find else {
            return;
        };
        find.generation += 1;
        find.forget_sources();
        let Some(asker) = asker else {
            let why = "nothing here answers questions".to_string();
            find.extra = Extra::Failed("Ask".into(), why);
            cx.notify();
            return;
        };
        let name = asker.name();
        let Some(mut answers) =
            crate::extensions::in_find_consumer(&format!("board:{name}"), || asker.ask(&question))
        else {
            find.extra = Extra::Failed(name, "it does not answer questions".into());
            cx.notify();
            return;
        };
        let generation = find.generation;
        find.extra = Extra::Asking(name.clone());
        find.searching = 1;
        find.tasks.push(cx.spawn(async move |this, cx| {
            while let Some(answer) = answers.next().await {
                let name = name.clone();
                let kept = this.update(cx, |this, cx| {
                    this.source_answered(generation, name, answer, true, cx)
                });
                if !matches!(kept, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.source_done(generation, cx));
        }));
        cx.notify();
    }

    /// Points the board at a result: its lane in view, its card in view in
    /// the lane and focused, without opening it.
    fn point_at(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.find.as_ref().and_then(|find| find.hit(at)).cloned() else {
            return;
        };
        if let Some(find) = &mut self.find {
            find.selected = Some(at);
        }
        // An agent not on the board, or one that is on more than one host:
        // nothing on the board to point at.
        if matches!(hit.target, Target::Agent(_) | Target::SeveralHosts) {
            cx.notify();
            return;
        }
        // A label, host or workspace: the cards it covers outlined.
        if !matches!(hit.target, Target::Card | Target::Lane(_)) {
            self.point_at_named(&hit.target, cx);
            return;
        }
        if let Some(find) = &mut self.find {
            find.cover = None;
        }
        // A collapsed lane: its tab scrolled into view and singled out.
        if let Target::Lane(key) = &hit.target {
            let tab = self
                .current_lanes(cx)
                .iter()
                .filter(|lane| lane.collapsed)
                .position(|lane| lane.key == *key);
            if let Some(tab) = tab {
                self.collapsed_scroll.scroll_to_item(tab);
            }
            self.core.toolbars.update(cx, |_, cx| cx.notify());
            cx.notify();
            return;
        }
        self.core.toolbars.update(cx, |_, cx| cx.notify());
        let lanes = self.arranged(&self.visible_lanes(cx), cx);
        let Some(lane) = lanes.iter().find(|lane| {
            lane.cards
                .iter()
                .any(|card| card.host == hit.host && card.agent_id == hit.agent)
        }) else {
            cx.notify();
            return;
        };
        self.focused_lane = Some(lane.key.clone());
        self.focused_agent = Some((hit.host.clone(), hit.agent.clone()));
        self.focused_row = None;
        self.reveal_column = Some(lane.key.clone());
        let box_single = self.core.nav.read(cx).box_single_workspaces;
        let rows = self.rows(lane, box_single, cx);
        let row = rows.iter().position(|row| {
            matches!(row, Row::Card { card, .. }
                if lane.cards[*card].host == hit.host && lane.cards[*card].agent_id == hit.agent)
        });
        if let Some(row) = row
            && let Some(list) = self.lists.get(&lane.key)
        {
            list.state.scroll_to_reveal_item(row);
        }
        cx.notify();
    }

    /// Opens a result's card and scrolls its conversation to the match,
    /// keeping the find bar and its keyboard focus for the next one.
    fn open_hit(&mut self, hit: &Hit, window: &mut Window, cx: &mut Context<Self>) {
        // A collapsed lane is restored, and the results found again so its
        // cards are among them.
        match &hit.target {
            Target::Card | Target::Lane(_) => {}
            // The id is on more than one host. Opening one would be a guess.
            Target::SeveralHosts => return,
            // Not on the board. Lanes' own open stays on the board and does
            // nothing when the card is not there, and it drops the entry.
            // Paseo opens the agent's tab, and the jump waits on the session
            // until that conversation exists.
            Target::Agent(workspace) => {
                let (host, agent) = (hit.host.clone(), hit.agent.clone());
                let workspace = {
                    let fleet = &self.core.store.read(cx).fleet;
                    workspace_id(fleet, &host, workspace)
                };
                if let Some(entry) = hit.entry.clone() {
                    self.core.store.update(cx, |store, cx| {
                        let session = store.open_session(&host, &agent, cx);
                        session.update(cx, |session, cx| {
                            session.remember_find_jump(entry.epoch, entry.seq, entry.at);
                            // A view already open is watching this session.
                            // Without a notice it keeps the jump it applied
                            // and never sees this one.
                            cx.notify();
                        });
                    });
                }
                self.core.nav.update(cx, |nav, cx| {
                    nav.set_layout("paseo", cx);
                    nav.select(&host, &workspace, cx);
                    nav.focus_tab(
                        &format!("{host}:{workspace}"),
                        crate::app::Tab::Agent(agent.clone()),
                        cx,
                    );
                });
                return;
            }
            other => {
                let other = other.clone();
                self.open_named(&other, window, cx);
                return;
            }
        }
        if let Target::Lane(key) = hit.target.clone() {
            self.restore_lane(&key, window, cx);
            self.find_changed(window, cx);
            if let Some(find) = &self.find {
                let input = find.input.clone();
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            return;
        }
        self.reveal_agent(&hit.host, &hit.agent, window, cx);
        self.flash_card(&hit.host, &hit.agent, cx);
        self.scope_find_chat(&hit.host, &hit.agent, window, cx);
        self.focus_composer = None;
        if let Some(item) = hit.item.clone() {
            let view = self.conversation(&hit.host, &hit.agent, window, cx);
            view.update(cx, |view, cx| view.reveal_item(item, cx));
        } else if let Some(entry) = hit.entry.clone() {
            // In history not loaded yet: paged back to it, then shown.
            let view = self.conversation(&hit.host, &hit.agent, window, cx);
            view.update(cx, |view, cx| {
                view.reveal_entry(entry.epoch, entry.seq, entry.at, cx)
            });
        }
        if let Some(find) = &self.find {
            let input = find.input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    fn step_find(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        if find.count() == 0 {
            return;
        }
        let last = find.count() as isize - 1;
        let next = match find.selected {
            None if delta > 0 => 0,
            None => last,
            Some(at) => (at as isize + delta).clamp(0, last),
        };
        self.point_at(next as usize, cx);
    }

    /// The find bar, over the top of the board.
    pub(super) fn find_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let p = palette();
        let two = find.chat.is_some() && question(find.input.read(cx).value().trim()).is_none();
        let fleet_active = !two || find.side == Side::Fleet;
        let chat_column = if two {
            self.find_chat_column(!fleet_active, cx)
        } else {
            None
        };
        let count = find
            .hits
            .iter()
            .filter(|hit| hit.target == Target::Card)
            .count();
        let query = find.input.read(cx).value().trim().to_string();
        let query_empty = query.is_empty();
        let collapsed = match find.collapsed.len() {
            0 => String::new(),
            1 => " · 1 collapsed lane matches".to_string(),
            n => format!(" · {n} collapsed lanes match"),
        };
        let asker = crate::app::find::asker(&self.core, cx).map(|source| source.name());
        let searches = !crate::app::find::sources(&self.core, cx).is_empty();
        // Enter with none chosen searches at once, rather than wait out the pause.
        let older = match (searches, find.selected) {
            (true, None) => " · Enter searches older conversations",
            _ => "",
        };
        let summary = match (&find.extra, count) {
            _ if query_empty => match &asker {
                Some(name) => format!("Type to find on the board, or ? to ask {name}"),
                None => "Type to find on the board".to_string(),
            },
            _ if question(&query).is_some() => match (&find.extra, &asker) {
                (Extra::Asking(name), _) => format!("Asking {name}…"),
                (Extra::Answered(_), Some(name)) => format!("{name} answered · Enter asks again"),
                (_, Some(name)) => format!("Ask {name} · Enter asks"),
                (_, None) => "Nothing here answers questions".to_string(),
            },
            _ if find.pending => "Searching…".to_string(),
            (_, 0) => format!("No matches on the board{older}"),
            (_, 1) => format!("1 card · ↑↓ steps · Enter opens{older}"),
            (_, n) => format!("{n} cards · ↑↓ steps · Enter opens{older}"),
        };
        let summary = if query_empty || question(&query).is_some() {
            summary
        } else {
            format!("{summary}{collapsed}")
        };
        let fleet_line = summary.clone();
        let summary = if two {
            "Tab switches sides · ↑↓ steps · Enter goes there · Esc puts the chat back".to_string()
        } else {
            summary
        };
        let searching = matches!(find.extra, Extra::Searching);
        let answer = match &find.extra {
            Extra::Answered(text) => Some((text.clone(), p.foreground)),
            Extra::Failed(name, error) => Some((format!("{name}: {error}"), p.status_danger)),
            _ => None,
        };
        let note = find.note.clone();
        let hits: Vec<Hit> = find.hits.iter().chain(&find.older).cloned().collect();
        let board = find.hits.len();
        let fleet = &self.core.store.read(cx).fleet;
        let host_names: Vec<String> = (hits.iter())
            .map(|hit| fleet.host_name(&hit.host).to_string())
            .collect();
        let older_header = || {
            div()
                .px(px(10.))
                .pt(px(6.))
                .pb(px(2.))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(11.))
                .text_color(p.extra_muted)
                .child(ui::icon("list-clock", 11., p.extra_muted))
                .child("In older conversations")
                .when(searching, |row| row.child("· searching…"))
                .into_any_element()
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (at, hit) in hits.iter().enumerate() {
            if at == board {
                rows.push(older_header());
            }
            rows.push({
                let chosen = find.selected == Some(at);
                let open = hit.clone();
                div()
                    .id(SharedString::from(format!("find-hit-{at}")))
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(chosen, |row| {
                        row.bg(with_alpha(p.accent, if fleet_active { 0.18 } else { 0.08 }))
                    })
                    .hover(|row| row.bg(p.surface2))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(size::sm())
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_color(p.foreground)
                                    .child(hit.title.clone()),
                            )
                            .child(div().flex_shrink_0().text_color(p.extra_muted).child(
                                if matches!(hit.target, Target::Card | Target::Agent(_)) {
                                    format!("{} · {}", hit.lane, host_names[at])
                                } else {
                                    hit.lane.clone()
                                },
                            ))
                            .children(
                                target_icon(&hit.target)
                                    .map(|icon| ui::icon(icon, 11., p.extra_muted)),
                            )
                            .when(hit.from.is_some(), |row| {
                                row.child(ui::icon("sparkles", 11., p.extra_muted))
                            }),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(11.))
                            .text_color(p.muted)
                            .child(hit.snippet.clone()),
                    )
                    // No select-on-hover: Enter must act on what the
                    // arrows chose, not on where the pointer happened to rest.
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.point_at(at, cx);
                        this.open_hit(&open, window, cx);
                        this.close_find(window, cx);
                    }))
                    .into_any_element()
            });
        }
        // Still searching, and nothing older has arrived yet: say so under
        // the board's own hits. Once older hits are in, their header is
        // already with them.
        if searching_status_below(board, hits.len(), searching) {
            rows.push(older_header());
        }
        let filters = filter_row(&hits, cx);
        Some(
            div()
                .absolute()
                .top(px(8.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("lanes-find")
                        .relative()
                        // What is under the bar takes no hover or tooltips.
                        .occlude()
                        .child({
                            let bar = find.bar.clone();
                            canvas(move |bounds, _, _| bar.set(Some(bounds)), |_, _, _, _| {})
                                .absolute()
                                .size_full()
                        })
                        .w(px(if two { 1000. } else { 620. }))
                        .max_w(gpui_kit::gpui::relative(0.9))
                        .p(px(8.))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(with_alpha(p.accent, 0.6))
                        .bg(p.surface1)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            this.close_find(window, cx)
                        }))
                        // The arrows and Escape are the bar's, not the board's.
                        // Tab: see its binding in shell.rs.
                        .key_context("LanesFind")
                        .on_action(cx.listener(|this, _: &super::FindSwitchSide, _, cx| {
                            if let Some(find) = &mut this.find
                                && find.chat.is_some()
                            {
                                find.side = match find.side {
                                    Side::Chat => Side::Fleet,
                                    Side::Fleet => Side::Chat,
                                };
                                cx.notify();
                            }
                        }))
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                            let side = this.find.as_ref().map_or(Side::Fleet, |find| find.side);
                            match (event.keystroke.key.as_str(), side) {
                                ("down", Side::Chat) => this.step_find_chat(1, cx),
                                ("up", Side::Chat) => this.step_find_chat(-1, cx),
                                ("down", Side::Fleet) => this.step_find(1, cx),
                                ("up", Side::Fleet) => this.step_find(-1, cx),
                                ("escape", _) => this.escape_find(window, cx),
                                _ => return,
                            }
                            cx.stop_propagation();
                        }))
                        // Other keys are left alone: a key press marked handled
                        // never becomes typed text on Windows, and the board's
                        // own keys act only while the board itself has focus.
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(ui::icon("search", 14., p.muted))
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&find.input).appearance(false)),
                                )
                                .when(searching, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.extra_muted)
                                            .child("Searching…"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .px(px(4.))
                                .text_size(px(11.))
                                .text_color(p.extra_muted)
                                .child(summary),
                        )
                        // A source's word on its results, quietly.
                        .when_some(note, |bar, note| {
                            bar.child(
                                div()
                                    .px(px(4.))
                                    .text_size(px(11.))
                                    .text_color(p.extra_muted)
                                    .italic()
                                    .child(note),
                            )
                        })
                        .when_some(answer, |bar, (text, color)| {
                            bar.child(
                                div()
                                    .id("lanes-find-answer")
                                    .max_h(px(160.))
                                    .overflow_y_scroll()
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(6.))
                                    .bg(p.surface0)
                                    .text_size(size::sm())
                                    .text_color(color)
                                    .child(text),
                            )
                        })
                        .map(|bar| {
                            let list = (!rows.is_empty()).then(|| {
                                div()
                                    .id("lanes-find-hits")
                                    .max_h(px(360.))
                                    .overflow_y_scroll()
                                    .flex()
                                    .flex_col()
                                    .children(rows)
                            });
                            let Some(chat_column) = chat_column else {
                                return bar.children(list);
                            };
                            let header = if fleet_active {
                                p.accent
                            } else {
                                p.extra_muted
                            };
                            bar.child(
                                div()
                                    .flex()
                                    .gap(px(10.))
                                    .child(chat_column)
                                    .child(div().w(px(1.)).bg(p.surface2))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .px(px(10.))
                                                    .pb(px(2.))
                                                    .text_size(px(11.))
                                                    .text_color(header)
                                                    .child("Across the fleet"),
                                            )
                                            .child(
                                                div()
                                                    .px(px(10.))
                                                    .text_size(px(11.))
                                                    .text_color(p.extra_muted)
                                                    .child(fleet_line),
                                            )
                                            .children(list),
                                    ),
                            )
                        })
                        .children(filters),
                )
                .into_any_element(),
        )
    }

    /// A row of the board as find shows it: a matching card outlined, the
    /// one pointed at strongly, and everything else dimmed.
    pub(super) fn find_row(&self, lane: &Lane, row: &Row, element: AnyElement) -> AnyElement {
        let Some(find) = &self.find else {
            return element;
        };
        if !find.active {
            return element;
        }
        let p = palette();
        let card = match row {
            Row::Card { card, .. } => Some(&lane.cards[*card]),
            _ => None,
        };
        // A label, host or workspace pointed at outlines what it covers.
        let lit = find.cover.as_ref().unwrap_or(&find.matches);
        let Some(card) =
            card.filter(|card| lit.contains(&(card.host.clone(), card.agent_id.clone())))
        else {
            return div().opacity(0.3).child(element).into_any_element();
        };
        let pointed = find.pointed() == Some((&card.host, card.agent_id.as_str()));
        div()
            .relative()
            .child(element)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(6.))
                    .border_color(p.accent)
                    .map(|outline| {
                        if pointed {
                            outline.border_2()
                        } else {
                            outline.border_1()
                        }
                    }),
            )
            .into_any_element()
    }
}

/// The icon a result shows for its kind; cards show none.
fn target_icon(target: &Target) -> Option<&'static str> {
    match target {
        Target::Card => None,
        Target::Agent(_) => Some("external-link"),
        Target::SeveralHosts => None,
        Target::Lane(_) => Some("fold-horizontal"),
        Target::Label(_) => Some("tag"),
        Target::Host(_) => Some("server"),
        Target::Workspace(..) => Some("folder"),
    }
}

// Filtering is only ever this explicit row, never Enter or hover on a
// result: a filter applied by accident hides agents with nothing to say why.
fn filter_row(hits: &[Hit], cx: &mut Context<Lanes>) -> Option<AnyElement> {
    let p = palette();
    let buttons: Vec<AnyElement> = (hits.iter())
        .filter(|hit| matches!(hit.target, Target::Label(_) | Target::Host(_)))
        .take(MAX_NAMED)
        .enumerate()
        .map(|(at, hit)| {
            let target = hit.target.clone();
            let icon = if matches!(target, Target::Host(_)) {
                "icons/server.svg"
            } else {
                "icons/tag.svg"
            };
            Button::new(SharedString::from(format!("find-filter-{at}")))
                .icon(gpui_kit::component::Icon::empty().path(icon))
                .label(hit.title.clone())
                .ghost()
                .xsmall()
                .tooltip("Show only what this covers; the × by the filter clears it")
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.filter_to(&target, window, cx);
                }))
                .into_any_element()
        })
        .collect();
    if buttons.is_empty() {
        return None;
    }
    Some(
        div()
            .pt(px(6.))
            .border_t_1()
            .border_color(p.surface2)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .px(px(4.))
                    .text_size(px(11.))
                    .text_color(p.extra_muted)
                    .child("Filter the board to"),
            )
            .children(buttons)
            .into_any_element(),
    )
}

impl Lanes {
    /// Labels, hosts and workspaces whose names match, a few of each.
    fn named_hits(&self, query: &str, cx: &Context<Self>) -> Vec<Hit> {
        let store = self.core.store.read(cx);
        let fleet = &store.fleet;
        let lanes = self.current_lanes(cx);
        let mut seen: HashSet<(&str, &str)> = HashSet::new();
        let cards: Vec<&LaneCard> = lanes
            .iter()
            .flat_map(|lane| lane.cards.iter())
            .filter(|card| seen.insert((card.host.as_str(), card.agent_id.as_str())))
            .collect();
        let mut hits = Vec::new();

        // Every label a filter can choose: agents' own and workspaces'.
        for (key, name) in fleet::lanes::filter_choices(fleet)
            .into_iter()
            .filter(|(_, name)| find_ci(name, query).is_some())
            .take(MAX_NAMED)
        {
            let count = cards
                .iter()
                .filter(|card| card_labels(fleet, card).contains(&key))
                .count();
            let snippet = if self.label_lane(&key, cx).is_some() {
                format!("{} · Enter goes to its lane", cards_text(count))
            } else {
                cards_text(count)
            };
            hits.push(named_hit(name, "label", snippet, Target::Label(key)));
        }

        for host in fleet
            .hosts
            .iter()
            .filter(|host| find_ci(host.name(), query).is_some())
            .take(MAX_NAMED)
        {
            let count = cards.iter().filter(|card| &card.host == host.id()).count();
            let state = if host.connection.is_online() {
                "online"
            } else {
                "offline"
            };
            hits.push(named_hit(
                host.name().to_string(),
                "host",
                format!("{state} · {}", cards_text(count)),
                Target::Host(host.id().clone()),
            ));
        }

        let mut workspaces: Vec<(&HostId, &str, &str)> = Vec::new();
        for ws in lanes.iter().flat_map(|lane| lane.workspaces.iter()) {
            let entry = (&ws.host, ws.workspace_id.as_str(), ws.name.as_str());
            if !workspaces.contains(&entry) && find_ci(&ws.name, query).is_some() {
                workspaces.push(entry);
            }
        }
        for (host, id, name) in workspaces.into_iter().take(MAX_NAMED) {
            let count = cards
                .iter()
                .filter(|card| &card.host == host && card.workspace_id.as_deref() == Some(id))
                .count();
            hits.push(named_hit(
                name.to_string(),
                &format!("workspace · {}", fleet.host_name(host)),
                format!("{} · Enter goes to it", cards_text(count)),
                Target::Workspace(host.clone(), id.to_string()),
            ));
        }
        hits
    }

    /// The one lane a tier value names, when the board groups by label and
    /// only one lane has it at that tier.
    fn label_lane(&self, key: &str, cx: &Context<Self>) -> Option<Rc<Lane>> {
        if self.core.nav.read(cx).lane_grouping != LaneGrouping::Label {
            return None;
        }
        let (tier, value) = key.split_once('=')?;
        let tier = fleet::tiers::tier_of(tier)?;
        let lanes = self.current_lanes(cx);
        let mut with = lanes.iter().filter(|lane| {
            lane.kind == LaneKind::Label
                && lane.path.get(tier - 1).cloned().flatten().as_deref() == Some(value)
        });
        let lane = with.next()?;
        with.next().is_none().then(|| lane.clone())
    }

    /// The cards a label, host or workspace covers.
    fn covered(&self, target: &Target, cx: &Context<Self>) -> CardKeys {
        let store = self.core.store.read(cx);
        let fleet = &store.fleet;
        let covers = |card: &LaneCard| match target {
            Target::Label(key) => card_labels(fleet, card).contains(key),
            Target::Host(host) => card.host == *host,
            Target::Workspace(host, id) => {
                card.host == *host && card.workspace_id.as_deref() == Some(id.as_str())
            }
            Target::Card | Target::Lane(_) | Target::Agent(_) | Target::SeveralHosts => false,
        };
        Rc::new(
            self.current_lanes(cx)
                .iter()
                .flat_map(|lane| lane.cards.iter())
                .filter(|card| covers(card))
                .map(|card| (card.host.clone(), card.agent_id.clone()))
                .collect(),
        )
    }

    /// Points at a label, host or workspace: what it covers outlined, and
    /// its lane or box brought into view where it has one.
    fn point_at_named(&mut self, target: &Target, cx: &mut Context<Self>) {
        let cover = self.covered(target, cx);
        if let Some(find) = &mut self.find {
            find.cover = Some(cover);
        }
        match target {
            Target::Label(key) => {
                if let Some(lane) = self.label_lane(key, cx).filter(|lane| !lane.collapsed) {
                    self.focused_lane = Some(lane.key.clone());
                    self.reveal_column = Some(lane.key.clone());
                }
            }
            Target::Workspace(host, id) => self.reveal_workspace(host, id, cx),
            _ => {}
        }
        self.core.toolbars.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    /// Scrolls the board to a workspace's box, in the first lane showing it.
    fn reveal_workspace(&mut self, host: &HostId, id: &str, cx: &mut Context<Self>) {
        let lanes = self.arranged(&self.visible_lanes(cx), cx);
        let Some(lane) = lanes.iter().find(|lane| {
            lane.workspaces
                .iter()
                .any(|ws| &ws.host == host && ws.workspace_id == id)
        }) else {
            return;
        };
        self.focused_lane = Some(lane.key.clone());
        self.reveal_column = Some(lane.key.clone());
        let in_workspace = |card: usize| {
            &lane.cards[card].host == host && lane.cards[card].workspace_id.as_deref() == Some(id)
        };
        let box_single = self.core.nav.read(cx).box_single_workspaces;
        let rows = self.rows(lane, box_single, cx);
        let row = rows.iter().position(|row| match row {
            Row::Header { card, .. } | Row::Card { card, .. } => in_workspace(*card),
            Row::Empty { workspace, .. } => {
                let ws = &lane.workspaces[*workspace];
                &ws.host == host && ws.workspace_id == id
            }
            _ => false,
        });
        if let Some(row) = row
            && let Some(list) = self.lists.get(&lane.key)
        {
            list.state.scroll_to_reveal_item(row);
        }
    }

    /// Enter on a label, host or workspace: a label goes to its lane, or
    /// filters the board when it has none; a host filters the board; a
    /// workspace goes to its box, restoring its lane if collapsed.
    fn open_named(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            // Deliberately no filter here; see filter_row.
            Target::Label(key) => {
                if let Some(lane) = self.label_lane(key, cx) {
                    if lane.collapsed {
                        self.restore_lane(&lane.key, window, cx);
                    }
                    self.focused_lane = Some(lane.key.clone());
                    self.reveal_column = Some(lane.key.clone());
                }
            }
            Target::Host(_) => {}
            Target::Workspace(host, id) => {
                let hidden_in = self
                    .current_lanes(cx)
                    .iter()
                    .filter(|lane| {
                        lane.workspaces
                            .iter()
                            .any(|ws| ws.host == *host && ws.workspace_id == *id)
                    })
                    .map(|lane| (lane.key.clone(), lane.collapsed))
                    .collect::<Vec<_>>();
                if hidden_in.iter().all(|(_, collapsed)| *collapsed)
                    && let Some((key, _)) = hidden_in.first()
                {
                    self.restore_lane(key, window, cx);
                }
                self.reveal_workspace(host, id, cx);
            }
            Target::Card | Target::Lane(_) | Target::Agent(_) | Target::SeveralHosts => {}
        }
        if let Some(find) = &self.find {
            let input = find.input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// Filters the board to a label or host, in place of any filter of that
    /// kind, then finds again on what is left.
    fn filter_to(&mut self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        self.core.nav.update(cx, |nav, cx| {
            let mut filter = nav.lane_filter.clone();
            match target {
                Target::Label(key) => filter.labels = [key.clone()].into(),
                Target::Host(host) => filter.hosts = [host.clone()].into(),
                _ => return,
            }
            nav.set_lane_filter(filter, cx);
        });
        self.find_changed(window, cx);
        if let Some(find) = &self.find {
            let input = find.input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }
}

/// A card's labels, as the label filter matches them: a background
/// workspace's labels are not its own while the Background lane holds it.
fn card_labels(fleet: &fleet::Fleet, card: &LaneCard) -> Vec<String> {
    let workspace = card.workspace_id.as_deref();
    fleet::lanes::filter_keys(fleet, &card.host, workspace, Some(&card.agent_id))
}

fn cards_text(count: usize) -> String {
    match count {
        1 => "1 card".into(),
        n => format!("{n} cards"),
    }
}

fn named_hit(title: String, kind: &str, snippet: String, target: Target) -> Hit {
    Hit {
        host: HostId::default(),
        agent: String::new(),
        title,
        lane: kind.to_string(),
        snippet,
        item: None,
        entry: None,
        record: None,
        from: None,
        target,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_frame_the_match_on_one_line() {
        let text = "first line\nthe needle is here\nlast";
        let at = find_ci(text, "needle").unwrap();
        assert_eq!(snippet(text, at), "first line the needle is here last");
        let long = format!("{}needle{}", "a ".repeat(60), "b ".repeat(80));
        let at = find_ci(&long, "needle").unwrap();
        let line = snippet(&long, at);
        assert!(line.starts_with('…') && line.ends_with('…') && line.contains("needle"));
        assert_eq!(find_ci("Hello World", "world"), Some(6));
        assert_eq!(find_ci("Hello", "bye"), None);
    }

    #[test]
    fn enter_refreshes_a_pending_pass_then_opens_asks_or_searches() {
        // Pending or not, a highlight or none, a question or not. This is
        // the decision `find_enter` acts on: a pass still waiting is
        // refreshed, and a highlight from before that pass is not opened.
        let cases = [
            (true, true, "? why", true, "ask"),
            (true, true, "release", true, "search"),
            (true, false, "? why", true, "ask"),
            (true, false, "release", true, "search"),
            (false, true, "? why", false, "open"),
            (false, true, "release", false, "open"),
            (false, false, "? why", false, "ask"),
            (false, false, "release", false, "search"),
        ];
        for (pending, highlighted, query, refresh, act) in cases {
            let decision = enter_does(pending, highlighted, query);
            assert_eq!(
                decision.refresh, refresh,
                "pending {pending}, highlight {highlighted}, {query:?}"
            );
            let got = match decision.act {
                EnterAct::Open => "open",
                EnterAct::Ask(text) => {
                    assert_eq!(text, "why", "{query:?}");
                    "ask"
                }
                EnterAct::Search => "search",
            };
            assert_eq!(
                got, act,
                "pending {pending}, highlight {highlighted}, {query:?}"
            );
        }
        let bare = enter_does(false, false, "?");
        assert!(
            matches!(bare.act, EnterAct::Ask(text) if text.is_empty()),
            "a bare ? asks nothing"
        );
    }

    #[test]
    fn editing_a_question_drops_the_answer_on_screen() {
        assert!(edit_drops_ask(
            &Extra::Asking("Reef".into()),
            "? what broke"
        ));
        assert!(edit_drops_ask(
            &Extra::Answered("the old answer".into()),
            "? what broke now"
        ));
        assert!(edit_drops_ask(&Extra::Idle, "? "));
        assert!(!edit_drops_ask(&Extra::Searching, "release"));
        assert!(!edit_drops_ask(&Extra::Idle, "release"));
    }

    #[test]
    fn a_finished_search_does_not_block_the_one_enter_starts() {
        let mut tasks = vec![Task::ready(()), Task::ready(())];
        drop_finished(&mut tasks);
        assert!(
            tasks.is_empty(),
            "a finished task left in the list would make the next search return at once"
        );
    }

    #[test]
    fn a_hits_identity_stays_as_its_snippet_changes() {
        let mut hit = named_hit(
            "Agent".into(),
            "lane",
            "reply · 2m ago · needle".into(),
            Target::Card,
        );
        hit.host = HostId::new("host-a");
        hit.agent = "agent-1".into();
        hit.record = Some("host-a/agent-1/e1/42".into());
        let first = hit.key();
        hit.snippet = "reply · 3m ago · needle".into();
        hit.entry = Some(EntryAt {
            epoch: "e1".into(),
            seq: 42,
            at: "2026-01-01T00:00:00Z".into(),
        });
        assert_eq!(hit.key(), first);

        hit.record = None;
        hit.item = Some("item-9".into());
        let place = hit.key();
        hit.snippet = "a different line".into();
        assert_eq!(hit.key(), place);
        hit.item = Some("item-10".into());
        assert_ne!(hit.key(), place);
    }

    #[test]
    fn two_hits_on_one_agent_without_a_record_stay_apart() {
        let mut hit = named_hit("Agent".into(), "lane", "needle".into(), Target::Card);
        hit.host = HostId::new("host-a");
        hit.agent = "agent-1".into();
        hit.item = None;
        hit.entry = Some(EntryAt {
            epoch: "e1".into(),
            seq: 3,
            at: "2026-01-01T00:00:00Z".into(),
        });
        let first = hit.key();
        hit.entry = Some(EntryAt {
            epoch: "e1".into(),
            seq: 9,
            at: "2026-01-01T00:00:02Z".into(),
        });
        assert_ne!(hit.key(), first);
        hit.entry = Some(EntryAt {
            epoch: "e1".into(),
            seq: 3,
            at: "2026-01-01T00:00:00.000Z".into(),
        });
        assert_eq!(hit.key(), first);
    }

    #[test]
    fn a_withdrawn_match_is_no_longer_outlined() {
        let host = HostId::new("host-a");
        let now = board_matches(
            [(host.clone(), "agent-1".into())],
            [(host.clone(), "agent-2".into())],
        );
        assert!(now.contains(&(host.clone(), "agent-1".into())));
        assert!(now.contains(&(host.clone(), "agent-2".into())));
        assert!(!now.contains(&(host, "gone".into())));
    }

    #[test]
    fn an_archived_agents_hit_is_kept() {
        let excerpt = Excerpt {
            host: Some(HostId::new("host-a")),
            agent: "agent-1".into(),
            text: "needle".into(),
            record: Some("host-a/agent-1/e1/42".into()),
            kind: Some("reply".into()),
            at: Some("2026-01-01T00:00:00Z".into()),
            title: Some("Agent".into()),
            workspace: Some("shop".into()),
        };
        let fleet = fleet::Fleet::new(std::iter::empty::<fleet::HostConfig>());
        let name = SharedString::from("reef");
        let hit = older_hit(&name, &excerpt, &[], &fleet).expect("an archived hit is kept");
        assert!(matches!(hit.target, Target::Agent(workspace) if workspace == "shop"));
        let entry = hit.entry.expect("epoch and place");
        assert_eq!(entry.epoch, "e1");
        assert_eq!(entry.seq, 42);
    }

    fn host(id: &str) -> fleet::HostConfig {
        fleet::HostConfig {
            id: HostId::new(id),
            name: id.into(),
            endpoint: None,
            password: None,
        }
    }

    fn listed(id: &str) -> fleet::Agent {
        fleet::Agent::from_value(serde_json::json!({
            "id": "agent-1",
            "title": "One",
            "workspaceId": "shop",
        }))
        .unwrap_or_else(|| panic!("agent {id}"))
    }

    #[test]
    fn a_hostless_citation_on_two_hosts_is_not_given_one() {
        let mut fleet = fleet::Fleet::new([host("host-a"), host("host-b")]);
        for id in ["host-a", "host-b"] {
            fleet
                .host_mut(&HostId::new(id))
                .unwrap()
                .directory
                .agents
                .insert("agent-1".into(), listed(id));
        }
        let excerpt = Excerpt {
            host: None,
            agent: "agent-1".into(),
            text: "needle".into(),
            title: Some("One".into()),
            ..Excerpt::default()
        };
        let name = SharedString::from("reef");
        let hit = older_hit(&name, &excerpt, &[], &fleet).expect("shown");
        assert!(matches!(hit.target, Target::SeveralHosts));
        assert!(hit.host.is_empty());

        let known = Excerpt {
            host: Some(HostId::new("host-b")),
            ..excerpt
        };
        let hit = older_hit(&name, &known, &[], &fleet).expect("the named host");
        assert_eq!(hit.host, HostId::new("host-b"));
    }

    #[test]
    fn a_fallback_answer_is_not_an_error() {
        let fell_back = SourceFound {
            excerpts: vec![Excerpt::new("agent-1", "needle")],
            answer: None,
            note: Some("showing matching conversations".into()),
        };
        assert!(ask_fell_back(&[("Reef".into(), fell_back)]));
        assert!(!ask_fell_back(&[("Reef".into(), SourceFound::default())]));
    }

    #[test]
    fn the_searching_status_goes_below_the_boards_hits() {
        assert!(searching_status_below(3, 3, true));
        assert!(!searching_status_below(3, 5, true));
        assert!(!searching_status_below(3, 3, false));
    }
}
