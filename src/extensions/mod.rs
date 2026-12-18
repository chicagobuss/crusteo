//! Extensions: features that add to crusteo through its extension points
//! rather than being woven into the shell.
//!
//! An extension is Rust compiled into a binary that runs crusteo: the
//! `crusteo` binary runs it with [`builtin`] only, and another binary can
//! pass its own to [`crate::run`]. When the window opens, each extension's
//! [`Extension::contribute`] says what it adds; every part is optional:
//!
//! - toolbar items, and through them bars of their own;
//! - [`Command`]s, with default keys, in the command palette, the help panel
//!   and on macOS the menu bar;
//! - a [`Panel`] beside the layout, opened by one of its commands;
//! - a [`FindSource`] that adds results to Find (on the Lanes board and in
//!   History), and can answer questions (Ask);
//! - [`WorkspaceAction`]s in a workspace's header;
//! - a [`NeedsSource`] of items for the "Needs you" strip;
//! - a [`UsageSource`] of numbers for the usage gauges;
//! - [`Setting`]s, one line of text each, such as a service's address, in
//!   Settings under Extensions and kept in `integrations.json`.
//!
//! An extension can also keep hosts and agents off every view
//! ([`Extension::filter`]).
//!
//! [`lua`] loads toolbar items from scripts.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::gpui::{AnyElement, AnyView, App, Entity, Global, SharedString, Window};

use crate::app::Core;
use crate::toolbars::ToolbarItem;

pub mod lua;
pub mod needs;
pub mod paseo_usage;
pub mod usage;

/// What extensions get from the shell to build on.
pub struct Host {
    pub core: Core,
    /// The "Needs you" model, which the shell also reads for its palette.
    pub needs: Entity<crate::needs_you::NeedsYou>,
}

pub trait Extension {
    /// What it adds, asked once when the window opens.
    fn contribute(&self, host: &Host, window: &mut Window, cx: &mut App) -> Contributions;

    /// What to keep off the screen from the start, asked before any host is
    /// connected to; the first extension that gives one has its way. Change
    /// it later with [`crate::app::FleetStore::set_filter`].
    fn filter(&self) -> Option<Arc<dyn fleet::filter::Filter>> {
        None
    }
}

/// An extension's parts. Leave out what it does not use.
#[derive(Default)]
pub struct Contributions {
    pub toolbar_items: Vec<Rc<dyn ToolbarItem>>,
    pub commands: Vec<Command>,
    pub panel: Option<Rc<dyn Panel>>,
    pub find: Option<Arc<dyn FindSource>>,
    pub workspace_actions: Vec<WorkspaceAction>,
    pub needs: Option<Rc<dyn NeedsSource>>,
    pub usage: Option<Arc<dyn UsageSource>>,
    /// Offered even while the extension is off, so it can be turned on.
    pub settings: Vec<Setting>,
    pub toggles: Vec<Toggle>,
}

/// A setting an extension keeps in `integrations.json` under [`Self::key`]:
/// one line of text, shown in Settings under Extensions, where it can be
/// changed or cleared. Saved first, then [`Self::changed`] is told.
#[derive(Clone)]
pub struct Setting {
    pub key: &'static str,
    pub title: SharedString,
    pub description: SharedString,
    /// What an empty value means, such as "Off".
    pub empty: SharedString,
    pub parse: ParseSetting,
    pub changed: SettingChanged,
}

/// A switch among the [`Setting`]s, which the extension keeps itself. Unlike
/// them it stays there while a filter ([`Extension::filter`]) is on, so it
/// must not say what is hidden.
#[derive(Clone)]
pub struct Toggle {
    pub id: &'static str,
    pub title: SharedString,
    pub description: SharedString,
    pub on: Rc<dyn Fn() -> bool>,
    pub set: SetToggle,
}

/// Told a [`Toggle`] was switched on or off.
pub type SetToggle = Rc<dyn Fn(bool, &mut App)>;

/// Opens Settings at its Extensions section, where every extension's
/// [`Setting`]s are: for an entry such as "Notes settings…" in a toolbar
/// item's right-click menu ([`crate::toolbars::ToolbarItem::menu`]).
pub fn open_settings(window: &mut Window, cx: &mut App) {
    cx.set_global(crate::layouts::paseo::SettingsAt::Extensions);
    window.dispatch_action(Box::new(crate::shell::OpenSettings), cx);
    window.refresh();
}

/// Turns what was typed into what is kept, or why not; `Ok(None)` clears it.
pub type ParseSetting = Rc<dyn Fn(&str) -> Result<Option<String>, String>>;
/// Told a [`Setting`]'s new value, none when cleared, once it is saved.
pub type SettingChanged = Rc<dyn Fn(Option<String>, &mut App)>;

/// Something to do, by name: in the command palette and the help panel,
/// on a key, and on macOS in a menu.
#[derive(Clone)]
pub struct Command {
    /// Unique across extensions, such as `"notes.open"`.
    pub id: SharedString,
    pub name: SharedString,
    /// A default key, in GPUI's form, such as `"secondary-i"` for Ctrl+I
    /// (Cmd+I on macOS).
    pub key: Option<&'static str>,
    /// The macOS menu it goes in, such as `"Help"`; none for none.
    pub menu: Option<&'static str>,
    pub run: Run,
}

/// What a [`Command`] does.
pub type Run = Rc<dyn Fn(&mut Window, &mut App)>;

/// Runs the [`Command`] with this id. Keys and menu items carry it.
#[derive(Clone, PartialEq, Debug, gpui_kit::gpui::Action)]
#[action(namespace = crusteo, no_json)]
pub struct RunCommand {
    pub id: SharedString,
}

/// A view beside the layout, at most one open at a time. Open and close it
/// with [`crate::app::nav::Nav::open_panel`] and
/// [`crate::app::nav::Nav::toggle_panel`], which can hand it some text.
pub trait Panel {
    fn id(&self) -> &str;
    fn view(&self) -> AnyView;
    /// Called when it opens, a frame later, so it can take focus.
    fn focus(&self, window: &mut Window, cx: &mut App);
    /// Whether focus is inside it. The shell takes focus back when it
    /// closes with focus still there.
    fn contains_focus(&self, window: &Window, cx: &App) -> bool;
    /// Which side of the layout it docks on; the right unless it says.
    fn side(&self) -> crate::toolbars::Side {
        crate::toolbars::Side::Right
    }
}

/// An excerpt a [`FindSource`] found, from the conversation of `agent`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Excerpt {
    /// The agent's host, when the source knows it; without one the agent
    /// is looked for by its id on every host.
    pub host: Option<fleet::HostId>,
    pub agent: String,
    pub text: String,
    /// The entry it is from, as Reef names it (`host/agent/epoch/seq`), so
    /// the conversation can be opened there.
    pub record: Option<String>,
    /// What the entry is: `prompt`, `reply`, `tool_call`…
    pub kind: Option<String>,
    /// When, as an ISO time.
    pub at: Option<String>,
    /// The agent's title as the source has it, for an agent not on screen.
    pub title: Option<String>,
    /// The workspace the source names, an id or a title. An archived agent
    /// is no longer listed, and this is how its hit can still be opened.
    pub workspace: Option<String>,
}

/// Where an excerpt sits in its agent's timeline: the epoch the sequence
/// belongs to, the sequence, and the time. The epoch is part of the record
/// id; a sequence alone is shared by every epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryAt {
    pub epoch: String,
    pub seq: u64,
    pub at: String,
}

impl Excerpt {
    /// An excerpt that says only whose it is and what it says.
    pub fn new(agent: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    /// Where in its agent's timeline it is, from its record
    /// (`host/agent/epoch/seq`): the epoch, the place, and the time.
    pub fn entry(&self) -> Option<EntryAt> {
        let record = self.record.as_deref()?;
        let mut parts = record.rsplitn(3, '/');
        let seq = parts.next()?.parse().ok()?;
        let epoch = parts.next().filter(|epoch| !epoch.is_empty())?;
        parts.next()?;
        Some(EntryAt {
            epoch: epoch.to_string(),
            seq,
            at: self.at.clone()?,
        })
    }
}

/// What a [`FindSource`] has found so far: excerpts, and for a question the
/// answer and the agents it names. Each replaces the one before.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Found {
    pub excerpts: Vec<Excerpt>,
    /// An ask's answer, once it has one.
    pub answer: Option<String>,
    /// One line to show quietly beside the results, such as that the source
    /// answered from somewhere else.
    pub note: Option<String>,
}

/// A source's answers as they come, each a [`Found`] that replaces the one
/// before, then the end. Dropping it stops the source: a request it made
/// is dropped, and its service can stop working on it.
pub struct Answers(AnswersFrom);

enum AnswersFrom {
    Channel(flume::Receiver<Result<Found, String>>),
    Lines(http_lines::Lines, fn(&[u8]) -> Result<Found, String>),
}

impl Answers {
    /// One answer, already here.
    pub fn once(answer: Result<Found, String>) -> Self {
        let (tx, rx) = flume::bounded(1);
        let _ = tx.send(answer);
        Self(AnswersFrom::Channel(rx))
    }

    /// One answer, from a call that blocks. One thread runs these. Within
    /// one consumer, only the latest call still waiting starts, so a query
    /// that was replaced does not pile up. Another consumer's search or ask
    /// is its own, and is not cancelled by this one.
    pub fn blocking(call: impl FnOnce() -> Result<Found, String> + Send + 'static) -> Self {
        let (tx, rx) = flume::bounded(1);
        {
            let mut waiting = blocking_slots()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            waiting.insert(
                current_consumer(),
                BlockingJob {
                    call: Box::new(call),
                    tx,
                },
            );
        }
        blocking_wake().notify_one();
        blocking_worker();
        Self(AnswersFrom::Channel(rx))
    }

    /// Answers sent over `tx` as they come.
    pub fn channel() -> (flume::Sender<Result<Found, String>>, Self) {
        let (tx, rx) = flume::unbounded();
        (tx, Self(AnswersFrom::Channel(rx)))
    }

    /// The lines of an HTTP answer, each made a [`Found`] by `parse`.
    pub fn lines(lines: http_lines::Lines, parse: fn(&[u8]) -> Result<Found, String>) -> Self {
        Self(AnswersFrom::Lines(lines, parse))
    }

    /// The next answer; none at the end.
    pub async fn next(&mut self) -> Option<Result<Found, String>> {
        match &mut self.0 {
            AnswersFrom::Channel(rx) => rx.recv_async().await.ok(),
            AnswersFrom::Lines(lines, parse) => {
                // The slot already kept only the newest frame. An error that
                // ended the stream waits behind it, so it is its own answer.
                let line = lines.next().await?;
                Some(line.and_then(|bytes| parse(&bytes)))
            }
        }
    }
}

struct BlockingJob {
    call: Box<dyn FnOnce() -> Result<Found, String> + Send>,
    tx: flume::Sender<Result<Found, String>>,
}

thread_local! {
    static CONSUMER: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Runs `body` as one consumer of the blocking search thread. The calls
/// it starts replace one another. A different consumer's call keeps waiting.
/// The board passes its own name; a caller that does not shares one slot.
pub fn in_find_consumer<R>(consumer: &str, body: impl FnOnce() -> R) -> R {
    CONSUMER.with(|current| {
        let previous = std::mem::replace(&mut *current.borrow_mut(), consumer.to_string());
        let result = body();
        *current.borrow_mut() = previous;
        result
    })
}

fn current_consumer() -> String {
    CONSUMER.with(|current| {
        let name = current.borrow();
        if name.is_empty() {
            "shared".to_string()
        } else {
            name.clone()
        }
    })
}

fn blocking_slots() -> &'static std::sync::Mutex<HashMap<String, BlockingJob>> {
    static SLOTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, BlockingJob>>> =
        std::sync::OnceLock::new();
    SLOTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn blocking_wake() -> &'static std::sync::Condvar {
    static WAKE: std::sync::OnceLock<std::sync::Condvar> = std::sync::OnceLock::new();
    WAKE.get_or_init(std::sync::Condvar::new)
}

fn blocking_worker() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        std::thread::spawn(|| {
            let slots = blocking_slots();
            let wake = blocking_wake();
            let mut guard = slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                let Some(key) = guard.keys().next().cloned() else {
                    guard = wake
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                };
                let Some(job) = guard.remove(&key) else {
                    continue;
                };
                drop(guard);
                // Replaced while it waited, or dropped before it started.
                if !job.tx.is_disconnected() {
                    let result = (job.call)();
                    let _ = job.tx.send(result);
                }
                guard = slots
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocking_call_still_waiting_is_dropped_for_a_later_one() {
        let _lock = blocking_test_lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let ran = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let first = ran.clone();
        let _held = Answers::blocking(move || {
            first.lock().unwrap().push(1);
            let _ = started_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
            Ok(Found::default())
        });
        started_rx.recv().unwrap();
        let second = ran.clone();
        let _replaced = Answers::blocking(move || {
            second.lock().unwrap().push(2);
            Ok(Found::default())
        });
        let third = ran.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let kept = Answers::blocking(move || {
            third.lock().unwrap().push(3);
            let _ = done_tx.send(());
            Ok(Found::default())
        });
        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        drop(kept);
        assert_eq!(ran.lock().unwrap().as_slice(), &[1, 3]);
    }

    #[test]
    fn one_boxes_search_does_not_cancel_anothers_ask() {
        let _lock = blocking_test_lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let _hold = in_find_consumer("hold", || {
            Answers::blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok(Found::default())
            })
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let ran = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let history = ran.clone();
        let history_done = done_tx.clone();
        let _history = in_find_consumer("history", || {
            Answers::blocking(move || {
                history.lock().unwrap().push("history");
                let _ = history_done.send(());
                Ok(Found::default())
            })
        });
        let board = ran.clone();
        let _board = in_find_consumer("board", || {
            Answers::blocking(move || {
                board.lock().unwrap().push("board");
                let _ = done_tx.send(());
                Ok(Found::default())
            })
        });
        release_tx.send(()).unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let mut got = ran.lock().unwrap().clone();
        got.sort();
        assert_eq!(got, ["board", "history"]);
    }

    fn blocking_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// More results for Find, beyond what is loaded: on the Lanes board, in a
/// section of their own, and in History, on their agents' rows. The calls
/// return at once; their answers come as they come, and dropping them
/// stops them.
pub trait FindSource: Send + Sync {
    /// What results from it are marked with, such as `"Notes"`.
    fn name(&self) -> SharedString;
    /// Excerpts that match `query`, asked once typing pauses, or on Enter.
    fn search(&self, query: &str) -> Answers;
    /// Whether it answers questions now: Ask is offered only when a source
    /// does.
    fn asks(&self) -> bool {
        false
    }
    /// An answer to the question `query`, asked on `?` + Enter, the Ask
    /// button or its key. `None` when this source does not answer questions.
    fn ask(&self, _query: &str) -> Option<Answers> {
        None
    }
}

/// A button in a workspace's header.
#[derive(Clone)]
pub struct WorkspaceAction {
    pub label: SharedString,
    /// An icon from crusteo's set, such as `"brain"`.
    pub icon: Option<&'static str>,
    pub run: RunFor,
}

/// What a [`WorkspaceAction`] does, for its workspace.
pub type RunFor = Rc<dyn Fn(&WorkspaceTarget, &mut Window, &mut App)>;

/// The workspace, and the agent shown in it, a [`WorkspaceAction`] is for.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceTarget {
    pub host: fleet::HostId,
    pub workspace: String,
    pub agent: Option<String>,
    pub agent_title: String,
}

/// An item in the "Needs you" strip.
#[derive(Debug, Clone, PartialEq)]
pub struct NeedsItem {
    pub id: String,
    pub title: String,
    /// What is waiting, after the title.
    pub detail: String,
    /// Shown as chosen, such as while its details are open.
    pub selected: bool,
}

/// Items for the "Needs you" strip, which also shows Paseo's permission
/// prompts. The source keeps itself current, and notifies [`Host::needs`]
/// when its items change.
pub trait NeedsSource {
    /// What its items are, as the palette names them, such as `"Task"`.
    fn kind(&self) -> SharedString;
    /// The icon its items show, from crusteo's set.
    fn icon(&self) -> &'static str {
        "list-checks"
    }
    fn items(&self, cx: &App) -> Vec<NeedsItem>;
    /// A short status at the strip's end, such as when it last heard from
    /// its service, or that it cannot reach it.
    fn status(&self, _cx: &App) -> Option<SharedString> {
        None
    }
    /// The item was clicked, or chosen in the palette.
    fn open(&self, id: &str, window: &mut Window, cx: &mut App);
    /// Something to draw over the window, such as an open item's details.
    fn overlay(&self, _window: &mut Window, _cx: &mut App) -> Option<AnyElement> {
        None
    }
}

/// Where the usage gauges get numbers, such as a quota service. Polled off
/// the UI thread, every [`UsageSource::every`]; the gauges show every
/// source's pools together.
pub trait UsageSource: Send + Sync {
    fn poll(&self) -> Result<crate::app::usage::Reading, String>;
    fn every(&self) -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }
}

/// Every extension's parts, merged. In [`Core::extensions`].
#[derive(Default)]
pub struct Contributed {
    pub commands: Vec<Command>,
    pub panels: Vec<Rc<dyn Panel>>,
    pub find: Vec<Arc<dyn FindSource>>,
    pub workspace_actions: Vec<WorkspaceAction>,
    pub needs: Vec<Rc<dyn NeedsSource>>,
    pub settings: Vec<Setting>,
    pub toggles: Vec<Toggle>,
}

impl Contributed {
    pub fn command(&self, id: &str) -> Option<&Command> {
        self.commands.iter().find(|command| command.id == id)
    }
    pub fn panel(&self, id: &str) -> Option<&Rc<dyn Panel>> {
        self.panels.iter().find(|panel| panel.id() == id)
    }
}

/// The extensions [`crate::run`] was given, until the window takes them.
struct Pending(RefCell<Vec<Box<dyn Extension>>>);

impl Global for Pending {}

pub(crate) fn set_pending(extensions: Vec<Box<dyn Extension>>, cx: &mut App) {
    cx.set_global(Pending(RefCell::new(extensions)));
}

pub(crate) fn take_pending(cx: &mut App) -> Vec<Box<dyn Extension>> {
    cx.try_global::<Pending>()
        .map(|pending| pending.0.take())
        .unwrap_or_default()
}

/// The filter to start with ([`Extension::filter`]).
pub(crate) fn pending_filter(cx: &App) -> Option<Arc<dyn fleet::filter::Filter>> {
    let pending = cx.try_global::<Pending>()?;
    (pending.0.borrow().iter()).find_map(|extension| extension.filter())
}

/// The extensions every crusteo has.
pub fn builtin() -> Vec<Box<dyn Extension>> {
    vec![
        Box::new(needs::NeedsStrip),
        Box::new(usage::Usage),
        Box::new(paseo_usage::PaseoUsage),
        Box::new(lua::Scripts),
    ]
}
