# Find across the fleet

Find looks for **an agent, or something an agent did**: what it said, the tools it ran, the prompts
it was sent. With Reef it reaches every host's history, not only what a client has loaded. Clients
ask only Reef; Reef answers from its built-in index or from a **search backend**, a service that
speaks the small HTTP contract below. Backend addresses and credentials live in Reef's config,
never on desktops or phones.

## Three verbs

| | **grep** | **search** | **ask** |
|---|---|---|---|
| Runs in | the client, over what it holds | Reef: its built-in index or a backend's `POST /search` | Reef: a backend's `POST /ask` |
| Fires | every keystroke | when typing pauses (500 ms by default), or on Enter | on `?` + Enter, the Ask button or its shortcut |
| Takes | no time, no network | well under a second; cancelled constantly | seconds to a minute; streams |
| Returns | rows already shown | `hits` | `answer`, ranked `agents`, `hits` |
| A backend must | – | implement `POST /search` | implement `POST /ask` to offer Ask (optional) |

The line between search and ask is time and intent, not technique: a backend may use whatever it
likes for search if it answers fast enough. Ask is for a question in prose; it never fires while
typing.

## Calls

| Client → Reef | Reef → a backend |
|---|---|
| `POST /api/search` | the built-in index, or `POST <url>/search` |
| `POST /api/ask` | `POST <url>/ask` |

Clients use the same `Authorization: Bearer <device token>` as for `/api/settings`. Reef passes the
client's JSON body on unchanged, less `backend`. There is no handshake, no query id and no cancel
call.

### Request

```json
{
  "q": "permission denied",
  "filters": { "host": "devbox", "workspace": "shop-checkout", "label": "billing", "kind": "tool_call",
               "since": "2026-11-15T00:00:00Z", "until": null },
  "limit": 50,
  "cursor": null,
  "backend": null
}
```

Only `q` is required. `limit` is 50 by default and at most 200; `cursor` pages a search (an ask
has one page). `backend` picks a configured backend by name, or `builtin`; without it Reef uses its
default for the verb. A body that is not JSON, or has no `q`, is a `400`.

### Response

```json
{
  "answer": "The release checklist was drafted on devbox...",
  "agents": [ { "host": "devbox", "agent_id": "59a186c3", "reason": "drafted the checklist" } ],
  "hits": [
    { "record_id": "devbox/59a186c3/epoch-1/42", "host": "devbox", "agent_id": "59a186c3",
      "turn_id": "t-12", "kind": "reply", "at": "2026-11-22T18:04:12Z",
      "snippet": "…drafted the release checklist…", "title": "Ship 0.3", "workspace": "crusteo" }
  ],
  "next_cursor": null,
  "note": null
}
```

- **Every field is optional;** clients show what comes back. A search returns `hits`,
  `next_cursor` and `note`; an ask may add `answer` and `agents`.
- **Every hit and agent says whose it is**, with `host` and `agent_id`; Reef drops any that do
  not. `record_id` and `turn_id` are the coordinates of a [`fleet-event/1`](record.md) record
  (`id` and `turn`), so a client can open that agent at that turn or entry. `kind` and `at` are the
  record's `kind` and `time`. `title` and `workspace` are the agent's and workspace's titles, for
  an agent the client does not have on screen.
- **`snippet`** is the record's own text about the match, `…` where it was cut.
- **No scores across backends:** each returns hits and agents in its own order. Reef's built-in
  index puts a search's newest first.
- **`note`** is one plain line shown quietly under the box: a filter not supported, the built-in
  index covering only from a date on, or Reef answering in a backend's place.
- **`next_cursor`** is opaque. Reef puts the name of whoever gave it in front (`kw:…`,
  `builtin:…`), and a cursor sent back goes to that backend, as it gave it; a client passes it on
  as it came. A later page from a backend that has failed is an empty page with a note, never the
  first page again.

A desktop's find source maps onto this directly: each hit is an excerpt (`agent_id` and
`snippet`), and an ask's `answer` with its hits is an answer with excerpts. A hit's `record_id`
ends in the entry's number in its agent's timeline, which is how a client opens the conversation
at that entry.

### In the clients

The desktop and Skiff use the same Find box. Typing finds on the board at once. After a short
pause, or on Enter with no result chosen, Reef's search runs too, and its hits show below the
board's under **In older conversations**; results that come late never move what is chosen, and
Enter always opens the chosen result. A query that starts with `?` is a question: Enter asks it
(the desktop also has an Ask button and Ctrl/Cmd+Shift+F). A note, when Reef sends one, shows
under the box. The desktop's History box also shows Reef's hits on the agents' rows, and agents
only Reef found below them.

### Streaming and cancelling

A backend may answer with `Content-Type: application/x-ndjson`: several lines, **each a whole
response that replaces the one before**, so a client needs no merging. A typical ask sends hits and
agents first and the answer when it is ready. Reef passes each line on as it comes. A fast search
just answers `application/json` once.

To cancel, a client drops its request. Reef then drops its request to the backend, and an ask still
waiting its turn in Reef leaves the queue. A backend **should stop work when its client hangs up**,
for an ask above all: an abandoned model call holds the model otherwise.

## What Reef adds

- **Deleted agents never come back.** When the recorder finds an agent deleted on its host (the
  check that sends sinks `forget`), Reef drops its hits and agents from every answer, whatever a
  backend sends, and remembers it across restarts.
- **No raw errors.** A search whose backend is unreachable, answers with an error, sends something
  that is not a response (in the response's shape, field by field), or is too slow is answered
  from the built-in index, with a note such as `kw did not answer in time; showing Reef's built-in
  index`. An ask whose backend fails is answered by the built-in index's question mode: `ask
  backend unreachable; showing matching conversations`. A backend that fails partway through a
  stream leaves its last whole line, with a note. What a backend sends goes on with only the
  response's fields, and no more hits than `limit`.
- **Asks wait their turn in Reef**, `ask_concurrency` at a time per backend (at most 64), so a
  backend that can run one model call at a time is never sent two. A client that stops reading
  gives up its turn.
- **Ask is offered only where a backend answers questions.** `GET /api/settings` says so under
  `search`: `{ "backends": ["builtin", "kw", "deep"], "default": "kw", "index": "ok", "ask": true,
  "ask_backends": ["deep"], "ask_default": "deep" }`, and Skiff's welcome carries the same object as
  `search`. Clients hide Ask when `ask` is false.
  `index` is `ok`, `off`, or `unavailable` (it would not open; Reef's log says why, and its
  answers say so too).

## Config: `search.json`

In Reef's data dir, read when Reef starts. With no file, Find searches the built-in index and Ask
is not offered.

```json
{
  "default": "kw",
  "ask_default": "deep",
  "backends": {
    "kw":   { "url": "http://127.0.0.1:8791", "timeout_ms": 2000 },
    "deep": { "url": "https://search.example/reef", "ask": true, "ask_concurrency": 1,
              "timeout_ms": 2000, "ask_timeout_ms": 120000, "token_env": "DEEP_SEARCH_TOKEN" }
  },
  "index": { "max_days": 90, "max_bytes": 1073741824 }
}
```

| Field | Meaning |
|---|---|
| `default` | The backend a search goes to: `builtin` (the default) or a backend's name. |
| `ask_default` | The backend an ask goes to; left out, the first with `ask: true`. |
| `backends.<name>.url` | Its base address, `http://` or `https://`; Reef posts to `<url>/search` and `<url>/ask`. No credentials in it. |
| `ask` | It answers `POST /ask`, so Reef offers Ask. |
| `ask_concurrency` | Asks it is sent at once (default 1); more wait in Reef. |
| `timeout_ms` | How long a search waits for its answer, and between the lines of a streamed one (default 2000). |
| `ask_timeout_ms` | How long an ask may take, waiting its turn included (default 120000). |
| `token_env` | An environment variable holding a token sent as `Authorization: Bearer`. |
| `headers` | Headers sent with each request, such as a key. Never logged. |

## The built-in index

Always there, needing no other service: SQLite FTS5 in `search/index.sqlite3` in the data dir,
fed by the recorder as one more sink, so it gets the same scrubbed records any sink gets, resumes
from its own cursors and honours `forget`. It follows every agent whether or not `record.json`
does.

It starts at each agent's end, so new activity is searchable at once. With `from: "start"` (the
default) it then reads each agent's history, back as far as the daemon holds it, slowly and behind:
one agent at a time on each host, `backfill_page` entries (50) a page, `backfill_pause_ms` (2000)
after each page, and nothing while a host is away. How far it got on each agent is saved with each
page, so a restart goes on from there.

- **Search mode**, for typing: every word, the last as a prefix. Words are stemmed (`porter
  unicode61`, `_` kept inside words, so `run_tests` is one word).
- **Question mode**, only for an ask with no backend to answer it: the words that carry meaning,
  any of them, best match first.
- **Growing records** (a reply still streaming) are indexed once their id has been quiet for
  30 seconds, or when their final version comes; one cut off by a crash is still indexed.
- **Bounded:** each record's text is cut to `max_body` (32 KiB). Rows older than `max_days` (90)
  go. Over `max_bytes` (1 GiB) of pages in use (not the file's size, which does not shrink), the
  oldest rows go down to about a tenth under it (never more than half at once), then the full-text
  index is merged, a little each second, until the dropped rows' pages are free, and only then is
  the size measured again. A merge needs room of its own for a while, so the file can grow past
  `max_bytes` while one runs. Once rows have gone, `note` says from when the index covers.
- **Private:** on Unix the index and the list of deleted agents are the owner's alone.
- If the database is made anew, or restored from an older copy, the index's recording cursors are
  thrown away and it fills again. If `record.json` is there and does not read, the index is not fed
  until it does, so nothing goes in scrubbed less than the file asks.

| `index` field | Default |
|---|---|
| `enabled` | `true` |
| `from` | `"start"`: an agent's history too, read behind; `"now"` for only what follows |
| `backfill_page`, `backfill_pause_ms` | 50 entries, 2000 ms |
| `kinds` | `prompt`, `reply`, `tool_call`, `todo`, `error`, `notice` |
| `max_days`, `max_bytes`, `max_body` | 90, 1 GiB, 32 KiB |

## Checking a backend

`reef::search::contract` checks any `POST /search` (and `/ask`, if it answers questions) with
Reef's index as the oracle: well-formed answers and lines, `200` with no hits for no match, `4xx`
for a bad body, every hit a real record with its snippet in it (a hit that names no record, in one
of its agent's), filters obeyed, pages without repeats, a client hanging up handled, and, for an
ask, that one left partway stops: timed against one alone, the next ask must not wait out the one
left. An ask too quick to tell by is reported as untold, not passed. Against your own backend,
with a copy of a Reef's index that saw the same records:

```sh
REEF_CONTRACT_URL=http://127.0.0.1:8791 REEF_CONTRACT_INDEX=/tmp/index.sqlite3 \
  cargo test -p reef --test search -- --ignored a_backend_of_your_own
```

## Services through Reef: `/api/proxy/<name>/`

Services a client uses beside Find can be reached through Reef too, so a client needs only Reef's
address and token. `proxy.json` in the data dir names them:

```json
{ "targets": { "notes": { "url": "http://127.0.0.1:8785/api", "headers": { "X-Key": "…" } } } }
```

`GET /api/proxy/notes/subjects?x=1` with the device token goes to
`http://127.0.0.1:8785/api/subjects?x=1`. The device token is Reef's and is not passed on; a
target's own credential (`headers`, or `token_env`) is added, and never logged. It is for API
calls, not pages to browse, and a target is not trusted with Reef's site:

- only `GET`, `HEAD`, `POST`, `PUT`, `PATCH` and `DELETE`;
- the path is decoded once, checked (no `.` or `..`, no encoded slash) and sent in one spelling;
- of the client's headers only those about what it asks go on (`Accept`, `Content-Type`,
  conditionals, `Range`, `User-Agent`, and `X-` headers but those that route or vouch, such as
  `X-Forwarded-*`);
- of the answer's headers only those about its body and rate-limit or request-id metadata come back
  (`Content-Type`, `Content-Length` when sized, `Content-Encoding`, `Content-Language`,
  `Content-Disposition`, `Content-Range`, `Accept-Ranges`, `Retry-After`, `X-Total-Count`,
  `X-Request-Id`, `X-Correlation-Id`, `X-RateLimit-Limit`, `X-RateLimit-Remaining`, and
  `X-RateLimit-Reset`), with `Cache-Control: private, no-store`, `Vary: Authorization` and a
  `sandbox` policy; no cookies, `Clear-Site-Data`, HSTS, `X-Accel-*`, `X-Sendfile` or the like;
- a head with a bare line break, either way, is refused; a body cut short ends as one.

`GET /api/settings` lists the targets under `proxy`.
