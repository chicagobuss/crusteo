//! Find across the fleet, through Reef (docs/reef/search.md). Clients ask
//! only Reef: `POST /api/search` while typing pauses, and `POST /api/ask`
//! with a question. Reef answers a search from its built-in index or passes
//! it to a search backend's `POST /search`, and passes an ask to a backend's
//! `POST /ask`. Backend addresses and credentials live in `search.json`,
//! never on clients.
//!
//! What Reef adds on the way:
//! - **Deleted agents never come back**: their hits and agents are dropped
//!   from every answer and every line of one, whatever the backend sent
//!   ([`gone`]).
//! - **No raw errors**: a backend that is down, fails, is too slow, or
//!   sends something that is not a response is answered for by the built-in
//!   index, with a `note` saying so. What a backend sends is checked against
//!   the response's shape and passed on with only its fields, and no more
//!   hits than were asked for.
//! - **Pages stay with who gave them**: a `next_cursor` goes to the client
//!   with the name of the backend (or `builtin`) in front, and a cursor
//!   comes back to the one that gave it; one backend's cursor is never fed
//!   to another, nor to the index.
//! - **Asks wait their turn** in Reef, `ask_concurrency` at a time per
//!   backend; a client that leaves stops waiting, and one that stops reading
//!   gives up its turn.
//! - **Hanging up stops the work**: when a client drops its request, Reef
//!   drops the backend's, so a backend can stop too.
//!
//! A backend may stream its answer (`application/x-ndjson`): each line is a
//! whole answer that replaces the one before, and Reef passes each on as it
//! comes.

pub mod backfill;
pub mod config;
pub mod contract;
pub mod gone;
pub mod index;
pub mod query;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// The HTTP client backends and proxy targets are reached with, shared
/// with the desktop.
pub use http_lines as http;

pub use config::{BUILTIN, Config, IndexConfig};
pub use gone::Gone;
pub use index::{Index, IndexSink, Mode};
pub use query::Request;

use crate::record::config::{SinkConfig, SinkKind, SinkRedact};

/// The recorder's name for the index's sink: not one `record.json` can
/// give a sink of its own, which has letters, digits, `-` and `_` only.
pub const SINK: &str = "search.index";
/// How often the index indexes records that went quiet and drops what is
/// past its bounds; and how soon again while it has more to do.
const MAINTAIN_EVERY: Duration = Duration::from_secs(10);
const MAINTAIN_BUSY: Duration = Duration::from_secs(1);
/// The most a backend's answer, or one line of a streamed one, may be.
const ANSWER_MAX: usize = 8 * 1024 * 1024;
/// How long a client has to take each write of its answer. One that takes
/// none for this long is gone, and what it held (an ask's turn) is let go.
const WRITE_WAIT: Duration = Duration::from_secs(10);
/// After a client closed its sending side, how often Reef looks whether it
/// has gone altogether.
const GONE_EVERY: Duration = Duration::from_millis(250);

/// `search` or `ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Search,
    Ask,
}

impl Verb {
    fn path(self) -> &'static str {
        match self {
            Verb::Search => "/search",
            Verb::Ask => "/ask",
        }
    }
}

/// A configured backend, ready to be asked.
struct Backend {
    config: config::Backend,
    url: http::Url,
    /// The headers sent with each request: the config's, and its token.
    headers: Vec<(String, String)>,
    /// Asks given to it at once.
    asks: Arc<Semaphore>,
}

/// Find's side of Reef: its config, the built-in index, and the deleted
/// agents. Shared by the listener's tasks.
pub struct Search {
    config: Config,
    backends: BTreeMap<String, Backend>,
    index: Option<Arc<Index>>,
    /// Why there is no index when one was asked for: said in every answer
    /// that would have come from it, and in `/api/settings`.
    index_problem: Option<String>,
    gone: Arc<Gone>,
    /// The only agents devices may be given anything from, if not all.
    only: Arc<Only>,
    /// The last problem logged for each backend, so a backend that is down
    /// is not logged at every keystroke.
    logged: Mutex<HashMap<String, String>>,
    /// Shared request and memory admission limits for HTTP and Burrow Find.
    admission: Arc<crate::server::Admission>,
}

/// Stops a search when its request is dropped.
struct CancelOnDrop(Arc<index::Cancel>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl std::fmt::Debug for Search {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Search")
            .field("backends", &self.backends.keys().collect::<Vec<_>>())
            .field("index", &self.index.is_some())
            .finish()
    }
}

/// Where a request goes: the built-in index, or a backend by name; and the
/// cursor it gets, as the one going to it gave it.
enum Route<'a> {
    Builtin {
        note: Option<String>,
    },
    Backend {
        name: &'a str,
        backend: &'a Backend,
    },
    /// A cursor no one here gave out: nothing more to show from it.
    Stale(String),
}

/// Agents, as (host, id).
pub type Agents = std::collections::HashSet<(String, String)>;
/// Looked at for each answer as it goes, not once a request: a search can
/// still be running when agents are hidden.
type Only = std::sync::RwLock<Option<Agents>>;

const ASK_OFF: &str = "Ask is off while some agents are hidden";

/// Why [`Search::answer`] could not return a Find response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    Invalid(String),
    Failed(String),
    Off,
}

enum RunError {
    Io(io::Error),
    Off,
}

impl From<io::Error> for RunError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl Search {
    /// Find with `config`, keeping the index and the deleted agents in
    /// `<dir>/search/`, or in memory with no dir. With no config, the built-in
    /// index is off and there are no backends. An index that cannot be
    /// opened is reported, and Reef runs without it. Blocks on the disk.
    pub fn new(config: Option<Config>, dir: Option<&Path>) -> Self {
        let config = config.unwrap_or_else(Config::off);
        let folder = dir.map(|dir| dir.join("search"));
        let gone = Arc::new(Gone::load(folder.as_ref().map(|f| f.join(gone::FILE))));
        let index = config.index.enabled.then(|| {
            let path = folder.as_ref().map(|f| f.join("index.sqlite3"));
            Index::open(path.as_deref(), config.index.clone(), gone.clone())
        });
        let (index, index_problem) = match index {
            Some(Ok(index)) => (Some(Arc::new(index)), None),
            Some(Err(err)) => {
                eprintln!("reef: Find's built-in index: {err}; searching without it");
                (None, Some(err))
            }
            None => (None, None),
        };
        let backends = (config.backends.iter())
            .filter_map(|(name, backend)| {
                // Checked when the config was read; a test's may not be.
                let url = http::Url::parse(&backend.url).ok()?;
                let mut headers: Vec<(String, String)> = (backend.headers.0.iter())
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                if let Some(variable) = &backend.token_env {
                    match std::env::var(variable) {
                        Ok(token) if !token.trim().is_empty() => headers
                            .push(("Authorization".into(), format!("Bearer {}", token.trim()))),
                        _ => eprintln!(
                            "reef: search backend {name}: the environment variable \
                             {variable} is not set; asking it without a token"
                        ),
                    }
                }
                let turns = backend
                    .ask_concurrency
                    .clamp(1, config::ASK_CONCURRENCY_MAX);
                let asks = Arc::new(Semaphore::new(turns));
                let backend = Backend {
                    config: backend.clone(),
                    url,
                    headers,
                    asks,
                };
                Some((name.clone(), backend))
            })
            .collect();
        Self {
            config,
            backends,
            index,
            index_problem,
            gone,
            only: Default::default(),
            logged: Mutex::new(HashMap::new()),
            admission: Arc::new(crate::server::Admission::default()),
        }
    }

    /// Gives devices nothing from agents outside `agents`, and no Ask: its
    /// answer is free text, and could be about the others. None is every
    /// agent. What agents ask through Reef ([`Self::answer`]) is as before.
    pub fn show_only(&self, agents: Option<Agents>) {
        *self.only.write().unwrap_or_else(|p| p.into_inner()) = agents;
    }

    pub(crate) fn admission(&self) -> &crate::server::Admission {
        &self.admission
    }

    /// What answers from the built-in index say when there is none: off,
    /// or not there for a reason in Reef's log.
    fn no_index(&self) -> Option<&'static str> {
        if self.index.is_some() {
            None
        } else if self.index_problem.is_some() {
            Some("Reef's built-in index is unavailable; see Reef's log")
        } else {
            Some("Reef's built-in index is off")
        }
    }

    /// The deleted agents, for the recorder to add to.
    pub fn gone(&self) -> Arc<Gone> {
        self.gone.clone()
    }

    /// The built-in index, if Reef keeps one.
    pub fn index(&self) -> Option<&Arc<Index>> {
        self.index.as_ref()
    }

    /// The agent `key` names, from its records: one no host lists any more.
    /// Blocks on the disk.
    pub fn recorded(&self, key: &str) -> Option<index::Recorded> {
        self.index.as_ref()?.agent(key)
    }

    /// [`Self::recorded`] for a device. None while some agents are hidden:
    /// whether this was one is not known.
    pub async fn recorded_for_device(self: &Arc<Self>, key: String) -> Option<index::Recorded> {
        let limited = || {
            self.only
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        };
        if limited() {
            return None;
        }
        let search = self.clone();
        let found = tokio::task::spawn_blocking(move || search.recorded(&key)).await;
        found.ok().flatten().filter(|_| !limited())
    }

    /// The recorder's sink that feeds the built-in index, if there is one.
    pub fn sink(&self) -> Option<SinkConfig> {
        let index = self.index.as_ref()?;
        Some(SinkConfig {
            name: SINK.into(),
            kind: SinkKind::Index(IndexSink(index.clone())),
            kinds: self.config.index.kinds.clone(),
            hosts: Vec::new(),
            labels: Vec::new(),
            redact: SinkRedact::default(),
            batch: 200,
            // History is the backfill's, behind; see [`Self::backfill`].
            from: crate::record::config::Begin::Now,
        })
    }

    /// The reader of agents' history for the index, when its `from` is
    /// `start`, with how far it had got.
    pub fn backfill(&self) -> Option<backfill::Backfill> {
        let index = self.index.as_ref()?;
        if self.config.index.from != crate::record::config::Begin::Start {
            return None;
        }
        let saved = index.backfill_progress().unwrap_or_else(|err| {
            eprintln!("reef: Find's built-in index: {err}; reading history from the start");
            Vec::new()
        });
        let pause = Duration::from_millis(self.config.index.backfill_pause_ms);
        let mut backfill = backfill::Backfill::new(saved, self.config.index.backfill_page, pause);
        backfill.index = Some(index.clone());
        Some(backfill)
    }

    /// What clients are told in `/api/settings`: the backends they may pick,
    /// whether the built-in index is there, and whether Ask is offered, so a
    /// client shows its Ask button only then.
    pub fn advertise(&self) -> Value {
        let index = match (&self.index, &self.index_problem) {
            (Some(_), _) => "ok",
            (None, Some(_)) => "unavailable",
            (None, None) => "off",
        };
        if self.gone.unreadable().is_some() {
            return json!({
                "backends": [BUILTIN],
                "default": BUILTIN,
                "index": index,
                "ask": false,
                "ask_backends": [],
                "ask_default": Value::Null,
                "note": "External search backends are off until Find's list of deleted agents is recovered",
            });
        }
        let mut names = vec![BUILTIN.to_string()];
        names.extend(self.backends.keys().cloned());
        let asks: Vec<&String> = (self.backends.iter())
            .filter(|(_, backend)| backend.config.ask)
            .map(|(name, _)| name)
            .collect();
        json!({
            "backends": names,
            "default": self.config.default,
            "index": index,
            "ask": !asks.is_empty(),
            "ask_backends": asks,
            "ask_default": self.config.ask_default(),
        })
    }

    /// Indexes what went quiet and keeps the index within bounds, every few
    /// seconds (each second while it has more to do), until Reef stops.
    pub fn maintain(self: &Arc<Self>) {
        let Some(index) = self.index.clone() else {
            return;
        };
        let search = Arc::downgrade(self);
        tokio::spawn(maintain(search, index));
    }

    /// Answers a Find request directly (for Reef's Burrow channel, without an
    /// HTTP socket). A streamed answer returns its last whole line.
    pub async fn answer(&self, verb: Verb, body: &Value) -> Result<Value, AnswerError> {
        self.answer_while(verb, body, || true).await
    }

    /// [`Self::answer`], stopping before starting backend work or fallback if
    /// `allow()` becomes false.
    pub async fn answer_while(
        &self,
        verb: Verb,
        body: &Value,
        allow: impl Fn() -> bool + Send + Sync,
    ) -> Result<Value, AnswerError> {
        let request = Request::parse(body).map_err(AnswerError::Invalid)?;
        let mut out = Out::capture();
        self.run_while(verb, &request, &mut out, &allow)
            .await
            .map_err(|err| match err {
                RunError::Off => AnswerError::Off,
                RunError::Io(err) => AnswerError::Failed(err.to_string()),
            })?;
        if !allow() {
            return Err(AnswerError::Off);
        }
        let mut answer = out.last.unwrap_or_else(|| json!({ "hits": [] }));
        self.gone.filter(&mut answer);
        Ok(answer)
    }

    /// Answers a client's request, whose body has been read; a `400` for
    /// one that is not a request.
    pub(crate) async fn serve(
        &self,
        verb: Verb,
        body: &Value,
        stream: &mut tokio::net::TcpStream,
    ) -> io::Result<()> {
        let request = match Request::parse(body) {
            Ok(request) => request,
            Err(problem) => {
                return crate::server::respond(stream, "400 Bad Request", "text/plain", &problem)
                    .await;
            }
        };
        let (mut client, out) = stream.split();
        let writer = tokio::sync::Mutex::new(Writer {
            out,
            status_sent: false,
            started: false,
            streaming: false,
        });
        let limited = (self.only.read().unwrap_or_else(|p| p.into_inner())).is_some();
        let ask_off = verb == Verb::Ask && limited;
        let mut out = Out::new(&writer, self.only.clone());
        if ask_off {
            return out.once(&json!({ "hits": [], "note": ASK_OFF })).await;
        }
        // A client that hangs up ends the request: the backend's, dropped
        // with it, closes its connection, and an ask still waiting its turn
        // leaves the queue.
        tokio::select! {
            done = self.run(verb, &request, &mut out) => done,
            () = hung_up(&mut client, &writer) => Ok(()),
        }
    }

    /// Where a request goes, from its `backend`, its cursor's issuer, and
    /// the defaults.
    fn route(&self, verb: Verb, request: &mut Request) -> Route<'_> {
        // A page after the first goes to whoever gave the cursor.
        let issuer = match (verb, request.cursor.take()) {
            (Verb::Ask, _) | (_, None) => None,
            (Verb::Search, Some(cursor)) => match cursor.split_once(':') {
                Some((issuer, raw)) if !raw.is_empty() => {
                    request.cursor = Some(raw.to_string());
                    Some(issuer.to_string())
                }
                _ => return Route::Stale("That page is not one this Reef gave out".into()),
            },
        };
        let asked = issuer.as_deref().or(request.backend.as_deref());
        if self.gone.unreadable().is_some() {
            if issuer.as_deref().is_some_and(|name| name != BUILTIN) {
                return Route::Stale(
                    "External search backends are off until Find's list of deleted agents is \
                     recovered"
                        .into(),
                );
            }
            let note = (!self.backends.is_empty()
                || verb == Verb::Ask
                || asked.is_some_and(|name| name != BUILTIN))
            .then(|| match verb {
                Verb::Search => "External search backends are off until Find's list of deleted \
                                 agents is recovered; showing Reef's built-in index"
                    .into(),
                Verb::Ask => "External search backends are off until Find's list of deleted \
                              agents is recovered; showing matching conversations"
                    .into(),
            });
            return Route::Builtin { note };
        }
        let name = match verb {
            Verb::Search => asked.unwrap_or(&self.config.default),
            Verb::Ask => match asked.or(self.config.ask_default()) {
                Some(name) => name,
                None => {
                    let note = "Ask is not set up on this Reef; showing matching conversations";
                    return Route::Builtin {
                        note: Some(note.into()),
                    };
                }
            },
        };
        if name == BUILTIN {
            if verb == Verb::Search
                && request
                    .cursor
                    .as_deref()
                    .is_some_and(|raw| index::parse_cursor(raw).is_none())
            {
                return Route::Stale("That page is not one this Reef gave out".into());
            }
            return Route::Builtin { note: None };
        }
        match self.backends.get_key_value(name) {
            None if issuer.is_some() => {
                Route::Stale(format!("{name} gave that page and is no longer here"))
            }
            None => Route::Builtin {
                note: Some(match verb {
                    Verb::Search => {
                        format!("No search backend called {name}; showing Reef's built-in index")
                    }
                    Verb::Ask => {
                        format!("No ask backend called {name}; showing matching conversations")
                    }
                }),
            },
            Some((_, backend)) if verb == Verb::Ask && !backend.config.ask => Route::Builtin {
                note: Some(format!(
                    "{name} does not answer questions; showing matching conversations"
                )),
            },
            Some((name, backend)) => Route::Backend { name, backend },
        }
    }

    async fn run(&self, verb: Verb, request: &Request, out: &mut Out<'_, '_>) -> io::Result<()> {
        match self.run_while(verb, request, out, &|| true).await {
            Ok(()) => Ok(()),
            Err(RunError::Io(err)) => Err(err),
            Err(RunError::Off) => Err(io::Error::other("routing turned off")),
        }
    }

    async fn run_while(
        &self,
        verb: Verb,
        request: &Request,
        out: &mut Out<'_, '_>,
        allow: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), RunError> {
        if !allow() {
            return Err(RunError::Off);
        }
        let mut request = request.clone();
        match self.route(verb, &mut request) {
            Route::Builtin { note } => {
                if !allow() {
                    return Err(RunError::Off);
                }
                Ok(out.once(&self.builtin(verb, &request, note).await).await?)
            }
            Route::Stale(why) => Ok(out.once(&json!({ "hits": [], "note": why })).await?),
            Route::Backend { name, backend } => {
                self.forward_while(verb, &request, name, backend, out, allow)
                    .await
            }
        }
    }

    /// Passes a request to a backend and its answer back, or the built-in
    /// index's with a note when the backend does not give one.
    async fn forward_while(
        &self,
        verb: Verb,
        request: &Request,
        name: &str,
        backend: &Backend,
        out: &mut Out<'_, '_>,
        allow: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), RunError> {
        enum Phase {
            /// Non-streaming answer ready to send after `_turn` is dropped.
            Once(Value),
            /// Streaming answer finished cleanly; optional updated final line.
            End(Option<Value>),
            /// Streaming failed after at least one line; send partial replacement.
            Partial,
            /// Backend failed before sending anything; fall back after `_turn` drops.
            FallBack(String),
        }

        let started = Instant::now();
        let ask_by = started + Duration::from_millis(backend.config.ask_timeout_ms);
        let wait = Duration::from_millis(backend.config.timeout_ms);
        let backend_by = ask_by + WRITE_WAIT;

        let phase = {
            // An ask waits here for its turn, not at the backend, and holds
            // `_turn` only across the backend exchange.
            let _turn = match verb {
                Verb::Search => None,
                Verb::Ask => match tokio::time::timeout_at(ask_by, backend.asks.acquire()).await {
                    Ok(Ok(turn)) => Some(turn),
                    _ => {
                        return self
                            .fall_back_while(verb, request, name, "is busy", out, allow)
                            .await;
                    }
                },
            };
            if !allow() {
                return Err(RunError::Off);
            }
            let first_by = match verb {
                Verb::Search => Instant::now() + wait,
                Verb::Ask => ask_by,
            };
            let exchange = async {
                let mut headers = vec![
                    ("Content-Type".to_string(), "application/json".to_string()),
                    (
                        "Accept".to_string(),
                        "application/x-ndjson, application/json".to_string(),
                    ),
                    (
                        "User-Agent".to_string(),
                        format!("reef/{}", env!("CARGO_PKG_VERSION")),
                    ),
                ];
                headers.extend(backend.headers.iter().cloned());
                let target = backend.url.target(verb.path());
                let body = request.forwarded();
                let sent = tokio::time::timeout_at(
                    first_by,
                    http::request(&backend.url, "POST", &target, &headers, &body),
                )
                .await;
                let mut response = match sent {
                    Ok(Ok(response)) => response,
                    Ok(Err(err)) => {
                        self.log(name, &format!("unreachable: {err}"));
                        return Ok::<Phase, io::Error>(Phase::FallBack("is unreachable".into()));
                    }
                    Err(_) => {
                        return Ok(Phase::FallBack("did not answer in time".into()));
                    }
                };
                if !(200..300).contains(&response.status) {
                    let why = format!("answered {}", response.status);
                    self.log(name, &why);
                    return Ok(Phase::FallBack(why));
                }
                let streams = (response.header("content-type").unwrap_or_default())
                    .split(';')
                    .next()
                    .is_some_and(|kind| {
                        let kind = kind.trim().to_ascii_lowercase();
                        matches!(
                            kind.as_str(),
                            "application/x-ndjson" | "application/ndjson" | "application/jsonl"
                        )
                    });
                let take = |bytes: &[u8]| self.take_answer(verb, request, name, bytes);
                if !streams {
                    let answer = tokio::time::timeout_at(first_by, response.all(ANSWER_MAX)).await;
                    let answer = match answer {
                        Ok(Ok(bytes)) => take(&bytes),
                        Ok(Err(err)) => Err(err.to_string()),
                        Err(_) => {
                            return Ok(Phase::FallBack("did not answer in time".into()));
                        }
                    };
                    return match answer {
                        Ok(answer) => {
                            self.clear(name);
                            Ok(Phase::Once(answer))
                        }
                        Err(err) => {
                            self.log(name, &format!("an answer Reef could not read: {err}"));
                            Ok(Phase::FallBack("sent an answer Reef could not read".into()))
                        }
                    };
                }
                // Streamed: each line replaces the one before, and is passed on as
                // it comes. A search's lines may each take as long as its first; an
                // ask's all come within its time.
                let mut by = first_by;
                loop {
                    let line = tokio::time::timeout_at(by, response.line(ANSWER_MAX)).await;
                    let (problem, why) = match line {
                        Ok(Ok(Some(line))) if line.iter().all(u8::is_ascii_whitespace) => continue,
                        Ok(Ok(Some(line))) => match take(&line) {
                            Ok(answer) => {
                                out.line(&answer).await?;
                                if verb == Verb::Search {
                                    by = Instant::now() + wait;
                                }
                                continue;
                            }
                            Err(err) => (
                                format!("a line Reef could not read: {err}"),
                                "sent an answer Reef could not read",
                            ),
                        },
                        Ok(Ok(None)) if out.last.is_some() => {
                            self.clear(name);
                            let updated = out.last.take().and_then(|mut last| {
                                if self.gone.filter(&mut last) {
                                    Some(last)
                                } else {
                                    out.last = Some(last);
                                    None
                                }
                            });
                            return Ok(Phase::End(updated));
                        }
                        Ok(Ok(None)) => (
                            "an empty answer".to_string(),
                            "sent an answer Reef could not read",
                        ),
                        Ok(Err(err)) => (err.to_string(), "sent an answer Reef could not read"),
                        Err(_) => ("no more in time".to_string(), "did not answer in time"),
                    };
                    self.log(name, &problem);
                    if out.last.is_none() {
                        return Ok(Phase::FallBack(why.into()));
                    }
                    return Ok(Phase::Partial);
                }
            };
            if verb == Verb::Ask {
                match tokio::time::timeout_at(backend_by, exchange).await {
                    Ok(done) => done?,
                    Err(_) => {
                        return Err(RunError::Io(io::Error::other("the ask outlived its time")));
                    }
                }
            } else {
                exchange.await?
            }
        };

        // `_turn` and `response` are dropped before fallback or final writes.
        match phase {
            Phase::Once(answer) => Ok(out.once(&answer).await?),
            Phase::End(updated) => {
                if let Some(last) = updated {
                    out.line(&last).await?;
                }
                Ok(out.end().await?)
            }
            Phase::Partial => {
                let mut last = out.last.take().expect("a line");
                self.gone.filter(&mut last);
                add_note(&mut last, &format!("{name} stopped partway"));
                out.line(&last).await?;
                Ok(out.end().await?)
            }
            Phase::FallBack(why) => {
                self.fall_back_while(verb, request, name, &why, out, allow)
                    .await
            }
        }
    }

    /// A backend's answer, or one line of a streamed one, as it goes to the
    /// client: a response in shape, with only its fields, no more hits or
    /// agents than were asked for, no deleted agents, its cursor marked as
    /// this backend's. An error for one that is not a response.
    fn take_answer(
        &self,
        verb: Verb,
        request: &Request,
        name: &str,
        bytes: &[u8],
    ) -> Result<Value, String> {
        let answer: Value = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
        contract::shape(&answer)?;
        let mut kept = Map::new();
        for field in ["answer", "agents", "hits", "note"] {
            if let Some(value) = answer.get(field).filter(|value| !value.is_null()) {
                kept.insert(field.into(), value.clone());
            }
        }
        // An ask is one page; a search's next one is this backend's to give.
        if verb == Verb::Search
            && let Some(cursor) = answer["next_cursor"].as_str()
        {
            kept.insert("next_cursor".into(), json!(format!("{name}:{cursor}")));
        }
        let mut answer = Value::Object(kept);
        // Check deletions on the full lists before truncating so an Ask
        // cannot leak a prose answer citing a deleted agent past `limit`.
        self.gone.filter(&mut answer);
        for list in ["hits", "agents"] {
            if let Some(items) = answer.get_mut(list).and_then(Value::as_array_mut) {
                items.truncate(request.limit);
                for item in items.iter_mut() {
                    keep_fields(item, list);
                }
            }
        }
        Ok(answer)
    }

    /// The built-in index's answer in place of a backend's, saying why.
    async fn fall_back_while(
        &self,
        verb: Verb,
        request: &Request,
        name: &str,
        why: &str,
        out: &mut Out<'_, '_>,
        allow: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(), RunError> {
        if !allow() {
            return Err(RunError::Off);
        }
        let answer = if verb == Verb::Search && request.cursor.is_some() {
            // A later page of the backend's: the index cannot go on from it,
            // and starting over would show the first page again.
            json!({ "hits": [], "note": format!("{name} {why}; no more of its results to show") })
        } else {
            let note = match (verb, self.no_index()) {
                (_, Some(_)) => format!("{name} {why}, and Reef's built-in index is not there"),
                (Verb::Search, None) => format!("{name} {why}; showing Reef's built-in index"),
                (Verb::Ask, None) if why == "is unreachable" => {
                    "ask backend unreachable; showing matching conversations".to_string()
                }
                (Verb::Ask, None) => format!("ask backend {why}; showing matching conversations"),
            };
            self.builtin(verb, request, Some(note)).await
        };
        if out.streaming {
            out.line(&answer).await?;
            return Ok(out.end().await?);
        }
        Ok(out.once(&answer).await?)
    }

    /// The built-in index's answer: search mode for a search, question mode
    /// for an ask, with `note` first. Its cursor is marked as the index's.
    async fn builtin(&self, verb: Verb, request: &Request, note: Option<String>) -> Value {
        let mode = match verb {
            Verb::Search => Mode::Search,
            Verb::Ask => Mode::Question,
        };
        let found = match self.index.clone() {
            Some(index) => {
                let request = request.clone();
                let cancel = Arc::new(index::Cancel::default());
                // Dropped with this request, it stops the search.
                let _stop = CancelOnDrop(cancel.clone());
                tokio::task::spawn_blocking(move || {
                    index.search_cancellable(&request, mode, &cancel)
                })
                .await
                .unwrap_or_else(|err| Err(err.to_string()))
            }
            None => Ok(json!({ "hits": [], "note": self.no_index() })),
        };
        let mut answer = found.unwrap_or_else(|err| {
            eprintln!("reef: Find's built-in index: {err}");
            json!({ "hits": [], "note": "Reef's built-in index failed; see Reef's log" })
        });
        if let Some(note) = note {
            let own = answer["note"].as_str().map(str::to_string);
            answer["note"] = json!(note);
            if let Some(own) = own.filter(|own| *own != answer["note"]) {
                add_note(&mut answer, &own);
            }
        }
        if let Some(fields) = answer.as_object_mut() {
            match (verb, fields.remove("next_cursor")) {
                // An ask is answered once; there is no next page of it.
                (Verb::Ask, _) => {}
                (Verb::Search, Some(Value::String(cursor))) => {
                    fields.insert("next_cursor".into(), json!(format!("{BUILTIN}:{cursor}")));
                }
                (Verb::Search, _) => {
                    fields.insert("next_cursor".into(), Value::Null);
                }
            }
        }
        self.gone.filter(&mut answer);
        answer
    }

    fn log(&self, name: &str, problem: &str) {
        let mut logged = self.logged.lock().expect("the log");
        if logged.get(name).map(String::as_str) != Some(problem) {
            eprintln!("reef: search backend {name}: {problem}");
            logged.insert(name.to_string(), problem.to_string());
        }
    }

    fn clear(&self, name: &str) {
        let mut logged = self.logged.lock().expect("the log");
        if logged.remove(name).is_some() {
            eprintln!("reef: search backend {name} is answering again");
        }
    }
}

/// The fields a hit or an agent keeps on its way to a client.
fn keep_fields(item: &mut Value, list: &str) {
    let known: &[&str] = match list {
        "hits" => &[
            "record_id",
            "host",
            "agent_id",
            "turn_id",
            "kind",
            "at",
            "snippet",
            "title",
            "workspace",
        ],
        _ => &["host", "agent_id", "reason", "title"],
    };
    if let Some(fields) = item.as_object_mut() {
        fields.retain(|key, value| known.contains(&key.as_str()) && !value.is_null());
    }
}

async fn maintain(search: Weak<Search>, index: Arc<Index>) {
    let mut wait = MAINTAIN_EVERY;
    loop {
        tokio::time::sleep(wait).await;
        // Reef stopped: nothing serves Find any more.
        if search.upgrade().is_none() {
            return;
        }
        let index = index.clone();
        let done = tokio::task::spawn_blocking(move || {
            let now = fleet::clock::now_millis();
            index.settle(now).and_then(|_| index.evict(now))
        })
        .await;
        wait = match done {
            Ok(Ok((_, true))) => MAINTAIN_BUSY,
            Ok(Ok(_)) => MAINTAIN_EVERY,
            Ok(Err(err)) => {
                eprintln!("reef: Find's built-in index: {err}");
                MAINTAIN_EVERY
            }
            Err(_) => MAINTAIN_EVERY,
        };
    }
}

/// Adds a sentence to an answer's note.
fn add_note(answer: &mut Value, note: &str) {
    answer["note"] = match answer["note"].as_str() {
        Some(own) if !own.is_empty() => json!(format!("{own}; {note}")),
        _ => json!(note),
    };
}

/// Returns once the client has gone. A failed read is gone. The end of
/// what it sends is not by itself: it may only have closed its sending
/// side, and still read. So Reef then sends the status line, which every
/// answer here starts with, and a client that has gone altogether resets
/// the connection on it, which shows.
async fn hung_up(client: &mut ReadHalf<'_>, writer: &tokio::sync::Mutex<Writer<'_>>) {
    let mut buffer = [0u8; 512];
    loop {
        match client.read(&mut buffer).await {
            Err(_) => return,
            Ok(0) => break,
            Ok(_) => {}
        }
    }
    {
        let mut writer = writer.lock().await;
        if !writer.started && !writer.status_sent {
            let sent = tokio::time::timeout(WRITE_WAIT, async {
                writer.out.write_all(b"HTTP/1.1 200 OK\r\n").await?;
                writer.out.flush().await
            })
            .await;
            if !matches!(sent, Ok(Ok(()))) {
                return;
            }
            writer.status_sent = true;
        } else if writer.streaming {
            let sent = tokio::time::timeout(WRITE_WAIT, async {
                writer.out.write_all(b"\n").await?;
                writer.out.flush().await
            })
            .await;
            if !matches!(sent, Ok(Ok(()))) {
                return;
            }
        }
    }
    // A reset comes back about as fast as the status line went: look soon,
    // then now and then. When streaming NDJSON, also probe with a blank
    // line periodically so a client that vanished after line 1 shows up.
    let mut wait = GONE_EVERY / 5;
    let mut probes = 0u32;
    loop {
        tokio::time::sleep(wait).await;
        wait = GONE_EVERY;
        probes = probes.wrapping_add(1);
        let stream: &tokio::net::TcpStream = client.as_ref();
        if !matches!(stream.take_error(), Ok(None)) {
            return;
        }
        match client.try_read(&mut buffer) {
            Err(err) if err.kind() != io::ErrorKind::WouldBlock => return,
            _ => {}
        }
        if probes == 1 || probes.is_multiple_of(4) {
            let mut writer = writer.lock().await;
            if writer.streaming {
                let sent = tokio::time::timeout(WRITE_WAIT, async {
                    writer.out.write_all(b"\n").await?;
                    writer.out.flush().await
                })
                .await;
                if !matches!(sent, Ok(Ok(()))) {
                    return;
                }
            }
        }
    }
}

/// The client's side to write to, shared with [`hung_up`], which may send
/// the status line first.
struct Writer<'a> {
    out: WriteHalf<'a>,
    status_sent: bool,
    /// The answer's head has begun.
    started: bool,
    /// An NDJSON stream head has been sent.
    streaming: bool,
}

enum Sink<'w, 'a> {
    Http(&'w tokio::sync::Mutex<Writer<'a>>),
    Capture,
}

/// The answer to a client: one JSON answer, or lines of them as they come.
/// Every write must be taken within [`WRITE_WAIT`].
struct Out<'w, 'a> {
    sink: Sink<'w, 'a>,
    /// Lines are being sent: the head has gone.
    streaming: bool,
    /// The last line sent.
    last: Option<Value>,
    only: Arc<Only>,
}

impl<'w, 'a> Out<'w, 'a> {
    fn new(writer: &'w tokio::sync::Mutex<Writer<'a>>, only: Arc<Only>) -> Self {
        Self {
            sink: Sink::Http(writer),
            streaming: false,
            last: None,
            only,
        }
    }

    /// `answer` as the client gets it.
    fn text(&self, answer: &Value) -> String {
        let only = self.only.read().unwrap_or_else(|p| p.into_inner());
        let Some(only) = only.as_ref() else {
            return answer.to_string();
        };
        let mut answer = answer.clone();
        if let Some(fields) = answer.as_object_mut() {
            // One asked for before the agents were hidden.
            fields.remove("answer");
            fields.remove("agents");
        }
        if let Some(hits) = answer.get_mut("hits").and_then(Value::as_array_mut) {
            hits.retain(|hit| {
                // A message from a hidden agent is a call of the one it went
                // to, so calls tell of others.
                let said = matches!(hit["kind"].as_str(), Some("prompt" | "reply"));
                let (host, agent) = (hit["host"].as_str(), hit["agent_id"].as_str());
                said && (host.zip(agent)).is_some_and(|(host, agent)| {
                    only.contains(&(host.to_string(), agent.to_string()))
                })
            });
        }
        answer.to_string()
    }

    fn capture() -> Self {
        Self {
            sink: Sink::Capture,
            streaming: false,
            last: None,
            only: Default::default(),
        }
    }

    /// Writes `head` (without the status line, if that went already) and
    /// `body`, within the time a client has.
    async fn write(&self, head: Option<&str>, body: &[u8], end: bool) -> io::Result<()> {
        let Sink::Http(writer) = self.sink else {
            return Ok(());
        };
        let mut writer = writer.lock().await;
        let written = tokio::time::timeout(WRITE_WAIT, async {
            if let Some(head) = head {
                writer.started = true;
                if head.contains("application/x-ndjson") {
                    writer.streaming = true;
                }
                let head = match writer.status_sent {
                    true => head.strip_prefix("HTTP/1.1 200 OK\r\n").unwrap_or(head),
                    false => head,
                };
                writer.out.write_all(head.as_bytes()).await?;
            }
            writer.out.write_all(body).await?;
            writer.out.flush().await?;
            if end {
                writer.out.shutdown().await?;
            }
            Ok(())
        })
        .await;
        match written {
            Ok(done) => done,
            Err(_) => Err(io::Error::other("the client stopped reading")),
        }
    }

    async fn once(&mut self, answer: &Value) -> io::Result<()> {
        self.last = Some(answer.clone());
        if matches!(self.sink, Sink::Capture) {
            return Ok(());
        }
        let body = self.text(answer);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        self.write(Some(&head), body.as_bytes(), true).await
    }

    /// One more line; the first also sends the head. The body ends when the
    /// connection does.
    async fn line(&mut self, answer: &Value) -> io::Result<()> {
        self.last = Some(answer.clone());
        if matches!(self.sink, Sink::Capture) {
            self.streaming = true;
            return Ok(());
        }
        let head = (!std::mem::replace(&mut self.streaming, true)).then_some(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Connection: close\r\n\r\n",
        );
        let mut line = self.text(answer);
        line.push('\n');
        self.write(head, line.as_bytes(), false).await?;
        Ok(())
    }

    async fn end(&mut self) -> io::Result<()> {
        self.write(None, b"", true).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_is_given_only_the_agents_it_may_see() {
        let answer = json!({ "hits": [
            { "host": "box", "agent_id": "agt_shown", "kind": "reply", "snippet": "ok" },
            { "host": "box", "agent_id": "agt_hidden", "kind": "reply", "snippet": "no" },
            { "host": "other", "agent_id": "agt_shown", "kind": "reply", "snippet": "no" },
            { "host": "box", "agent_id": "agt_shown", "kind": "tool_call", "snippet": "no" },
            { "snippet": "whose?" }
        ], "note": "n", "answer": "prose" });
        let out = Out::capture();
        assert_eq!(out.text(&answer), answer.to_string());
        *out.only.write().unwrap() = Some(Agents::from([("box".into(), "agt_shown".into())]));
        let given: Value = serde_json::from_str(&out.text(&answer)).unwrap();
        assert_eq!(given["hits"], json!([answer["hits"][0]]));
        assert_eq!(given["note"], "n");
        assert!(given["answer"].is_null());
    }

    #[test]
    fn an_ask_citing_a_deleted_agent_past_the_limit_is_withheld() {
        let search = Search::new(None, None);
        search.gone().remember("box", "agt_gone");
        let request = Request::parse(&json!({ "q": "x", "limit": 1 })).unwrap();

        let with_deleted_hit = json!({
            "answer": "secret prose",
            "hits": [
                { "host": "box", "agent_id": "agt_live", "snippet": "ok" },
                { "host": "box", "agent_id": "agt_gone", "snippet": "bad" }
            ]
        });
        let answer = search
            .take_answer(
                Verb::Ask,
                &request,
                "mock",
                &serde_json::to_vec(&with_deleted_hit).unwrap(),
            )
            .unwrap();
        assert!(answer["answer"].is_null(), "{answer}");
        assert!(
            answer["note"]
                .as_str()
                .is_some_and(|n| n.contains("withheld")),
            "{answer}"
        );
        assert_eq!(answer["hits"].as_array().unwrap().len(), 1);
        assert_eq!(answer["hits"][0]["agent_id"], "agt_live");

        let with_deleted_agent = json!({
            "answer": "secret prose",
            "agents": [
                { "host": "box", "agent_id": "agt_live", "reason": "ok" },
                { "host": "box", "agent_id": "agt_gone", "reason": "bad" }
            ]
        });
        let answer = search
            .take_answer(
                Verb::Ask,
                &request,
                "mock",
                &serde_json::to_vec(&with_deleted_agent).unwrap(),
            )
            .unwrap();
        assert!(answer["answer"].is_null(), "{answer}");
        assert!(
            answer["note"]
                .as_str()
                .is_some_and(|n| n.contains("withheld")),
            "{answer}"
        );
        assert_eq!(answer["agents"].as_array().unwrap().len(), 1);
        assert_eq!(answer["agents"][0]["agent_id"], "agt_live");

        let clean = json!({
            "answer": "clean prose",
            "hits": [
                { "host": "box", "agent_id": "agt_live_1", "snippet": "a" },
                { "host": "box", "agent_id": "agt_live_2", "snippet": "b" }
            ]
        });
        let answer = search
            .take_answer(
                Verb::Ask,
                &request,
                "mock",
                &serde_json::to_vec(&clean).unwrap(),
            )
            .unwrap();
        assert_eq!(answer["answer"], "clean prose");
        assert_eq!(answer["hits"].as_array().unwrap().len(), 1);
    }
}
