# Find over Elasticsearch

A search backend for Reef's Find ([docs/reef/search.md](../../../../docs/reef/search.md)) that
answers from the daily `reef-fleet-*` indices Reef's recorder fills through Vector
([../../record/vector-elasticsearch](../../record/vector-elasticsearch)). It is one Python file,
standard library only, and it answers `POST /search`; it does not answer questions, so with it alone
Reef offers no Ask.

- Every word typed must be in a record's `body`, the last as a prefix (it is still being typed).
- `host`, `kind`, `label` and `workspace` filter on the `.keyword` fields; `since` and `until` on
  `time`.
- Newest first, a page at a time. The newest daily indices (`NEWEST_DAYS`, 7) are searched first and
  answered at once; when they hold fewer hits than asked for, the rest follow as a second line that
  replaces the first, so recent work shows without waiting for the whole history.
- `forget` records are never hits; Reef also drops a deleted agent's hits itself.
- Elasticsearch down: it answers `502`, and Reef answers from its built-in index, saying so.

## Run it

```sh
ES_URL=http://127.0.0.1:9200 LISTEN=127.0.0.1:8791 python3 adapter.py
```

| Variable | Meaning |
|---|---|
| `LISTEN` | Where it listens (`127.0.0.1:8791`). |
| `ES_URL` | Elasticsearch (`http://127.0.0.1:9200`). |
| `ES_INDEX_PREFIX` | The daily indices' prefix (`reef-fleet-`). |
| `ES_API_KEY` | Sent as `Authorization: ApiKey …`, if set. |
| `ES_USER`, `ES_PASSWORD` | Basic auth instead, if set. |
| `NEWEST_DAYS` | How many of the newest daily indices go first (7). |

Then tell Reef about it in `search.json` in its data dir, and restart Reef:

```json
{ "default": "es", "backends": { "es": { "url": "http://127.0.0.1:8791", "timeout_ms": 2000 } } }
```

## Check it

Reef's contract check runs against this adapter in CI, with a stand-in for Elasticsearch
(`crates/reef/tests/search_elasticsearch.rs`). Against your own, with a copy of a Reef's
`search/index.sqlite3` that saw the same records as the oracle:

```sh
REEF_CONTRACT_URL=http://127.0.0.1:8791 REEF_CONTRACT_INDEX=/tmp/index.sqlite3 \
  cargo test -p reef --test search -- --ignored a_backend_of_your_own
```
