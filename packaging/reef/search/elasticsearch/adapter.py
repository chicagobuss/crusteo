#!/usr/bin/env python3
"""A search backend for Reef's Find, over Elasticsearch.

Reef sends `POST /search` with `{"q", "filters", "limit", "cursor"}`; this
answers from the daily `reef-fleet-*` indices that Reef's recorder fills
(see ../../record/vector-elasticsearch), in the response shape of
docs/reef/search.md. It answers no questions: there is no `/ask`.

- Every word of `q` must be in a record's `body`, the last as a prefix,
  since it is still being typed (`match_bool_prefix`, `operator: and`).
- `filters` become `.keyword` terms on `host`, `kind`, `workspace.labels`
  and `workspace.title` (or `.id`), and a range on `time`.
- Newest first, a page at a time: `cursor` is the last hit's sort values.
- The newest daily indices are searched first and answered at once; when
  they hold fewer hits than asked for, the rest follow as a second line
  that replaces the first (NDJSON), so recent work shows without waiting
  for the whole history.
- `forget` records (an agent deleted) are never hits. Reef also drops every
  hit of a deleted agent itself, whatever this sends.

Standard library only. Settings, from the environment:

  LISTEN            where to listen (127.0.0.1:8791)
  ES_URL            Elasticsearch (http://127.0.0.1:9200)
  ES_INDEX_PREFIX   the daily indices' prefix (reef-fleet-)
  ES_API_KEY        sent as `Authorization: ApiKey <key>`, if set
  ES_USER, ES_PASSWORD   basic auth instead, if set
  NEWEST_DAYS       how many of the newest daily indices go first (7)
"""

import base64
import json
import os
import re
import socketserver
import sys
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LISTEN = os.environ.get("LISTEN", "127.0.0.1:8791")
ES_URL = os.environ.get("ES_URL", "http://127.0.0.1:9200").rstrip("/")
PREFIX = os.environ.get("ES_INDEX_PREFIX", "reef-fleet-")
NEWEST_DAYS = int(os.environ.get("NEWEST_DAYS", "7"))
LIMIT_DEFAULT, LIMIT_MAX = 50, 200
BODY_MAX = 64 * 1024
SNIPPET = 200
TIMEOUT = 10


def redacted_url(url):
    parts = urllib.parse.urlsplit(url)
    if parts.username is None and parts.password is None:
        return url
    host = parts.hostname or ""
    if ":" in host:
        host = f"[{host}]"
    netloc = f"{host}:{parts.port}" if parts.port is not None else host
    return urllib.parse.urlunsplit((parts.scheme, netloc, parts.path, parts.query, parts.fragment))


def origin(url):
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    port = parts.port
    if port is None:
        port = 80 if scheme == "http" else 443 if scheme == "https" else None
    return (scheme, (parts.hostname or "").lower(), port)


class SameOriginAuthRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None and origin(req.full_url) != origin(new_req.full_url):
            for store in (new_req.headers, new_req.unredirected_hdrs):
                for key in [k for k in store if k.lower() == "authorization"]:
                    del store[key]
        return new_req


OPENER = urllib.request.build_opener(SameOriginAuthRedirect())


def es_headers():
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    if os.environ.get("ES_API_KEY"):
        headers["Authorization"] = "ApiKey " + os.environ["ES_API_KEY"]
    elif os.environ.get("ES_USER"):
        pair = os.environ["ES_USER"] + ":" + os.environ.get("ES_PASSWORD", "")
        headers["Authorization"] = "Basic " + base64.b64encode(pair.encode()).decode()
    return headers


def es(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(ES_URL + path, data=data, method=method, headers=es_headers())
    with OPENER.open(request, timeout=TIMEOUT) as response:
        return json.loads(response.read())


def daily_indices():
    """The daily indices, newest first."""
    rows = es("GET", "/_cat/indices/" + PREFIX + "*?format=json&h=index")
    return sorted({row["index"] for row in rows if row.get("index")}, reverse=True)


class Bad(Exception):
    """A request this backend will not answer: a 400."""


def read_request(raw):
    try:
        request = json.loads(raw or b"")
    except ValueError:
        raise Bad("the body is not JSON")
    if not isinstance(request, dict) or not isinstance(request.get("q"), str):
        raise Bad('"q" is missing, or not a string')
    filters = request.get("filters") or {}
    if not isinstance(filters, dict):
        raise Bad('"filters" is not an object')
    for name in ("host", "kind", "label", "workspace", "since", "until"):
        value = filters.get(name)
        if value is not None and not isinstance(value, str):
            raise Bad(f'"{name}" filter is not a string')
    limit = request.get("limit")
    limit = LIMIT_DEFAULT if limit is None else limit
    if not isinstance(limit, int) or isinstance(limit, bool):
        raise Bad('"limit" is not a whole number')
    cursor = request.get("cursor")
    after = None
    if cursor:
        if not isinstance(cursor, str):
            raise Bad("that cursor is not this backend's")
        try:
            after = json.loads(base64.urlsafe_b64decode(cursor.encode()))
        except (ValueError, TypeError):
            raise Bad("that cursor is not this backend's")
        if not isinstance(after, list) or len(after) != 2:
            raise Bad("that cursor is not this backend's")
    return request["q"], filters, max(1, min(limit, LIMIT_MAX)), after


def es_query(q, filters, limit, after):
    words = re.findall(r"\w+", q.lower())
    if not words:
        return None
    term = lambda field, value: {"term": {field: value}}
    must_filter = []
    for name, field in [("host", "host.keyword"), ("kind", "kind.keyword"),
                        ("label", "workspace.labels.keyword")]:
        if filters.get(name):
            must_filter.append(term(field, filters[name]))
    if filters.get("workspace"):
        workspace = filters["workspace"]
        must_filter.append({"bool": {"minimum_should_match": 1, "should": [
            term("workspace.title.keyword", workspace), term("workspace.id.keyword", workspace)]}})
    span = {}
    if filters.get("since"):
        span["gte"] = filters["since"]
    if filters.get("until"):
        span["lte"] = filters["until"]
    if span:
        must_filter.append({"range": {"time": span}})
    body = {
        "size": limit + 1,
        "query": {"bool": {
            "must": [{"match_bool_prefix": {"body": {"query": " ".join(words), "operator": "and"}}}],
            "filter": must_filter,
            "must_not": [term("kind.keyword", "forget")],
        }},
        "sort": [{"time": "desc"}, {"id.keyword": "desc"}],
        # Fragments as the body has them, so a snippet is the record's own text.
        "highlight": {"fields": {"body": {"fragment_size": SNIPPET, "number_of_fragments": 1,
                                          "pre_tags": [""], "post_tags": [""]}}},
        "_source": ["id", "host", "agent", "turn", "kind", "time", "workspace", "body"],
    }
    if after is not None:
        body["search_after"] = after
    return body


def hit(found):
    source = found.get("_source", {})
    agent, workspace = source.get("agent") or {}, source.get("workspace") or {}
    if not source.get("host") or not agent.get("id"):
        return None
    body = source.get("body") or ""
    fragments = (found.get("highlight") or {}).get("body") or []
    snippet = fragments[0] if fragments else body[:SNIPPET]
    if snippet and not body.startswith(snippet):
        snippet = "…" + snippet
    if snippet and not body.endswith(snippet.lstrip("…")):
        snippet = snippet + "…"
    answer = {"record_id": source.get("id"), "host": source["host"], "agent_id": agent["id"],
              "turn_id": source.get("turn"), "kind": source.get("kind"), "at": source.get("time"),
              "snippet": snippet, "title": agent.get("title"), "workspace": workspace.get("title")}
    return {k: v for k, v in answer.items() if v is not None}


def search(indices, body, limit):
    found = es("POST", "/" + ",".join(indices) + "/_search?ignore_unavailable=true", body)
    rows = found.get("hits", {}).get("hits", [])
    hits = [h for h in (hit(row) for row in rows[:limit]) if h]
    more = len(rows) > limit
    cursor = None
    if more and rows[:limit]:
        last = rows[limit - 1].get("sort")
        cursor = base64.urlsafe_b64encode(json.dumps(last).encode()).decode()
    return {"hits": hits, "next_cursor": cursor}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = TIMEOUT

    def log_message(self, form, *args):
        sys.stderr.write("adapter: " + (form % args) + "\n")

    def answer(self, status, body, kind="application/json"):
        data = body.encode() if isinstance(body, str) else body
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.close_connection = True
        self.end_headers()
        self.wfile.write(data)

    def write_chunk(self, data):
        if not data:
            return
        self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
        self.wfile.flush()

    def do_POST(self):
        if self.path.rstrip("/") != "/search":
            return self.answer(404, json.dumps({"note": "this backend answers /search only"}))
        raw_length = self.headers.get("Content-Length")
        if raw_length is None or not raw_length.strip():
            length = 0
        else:
            try:
                length = int(raw_length)
            except ValueError:
                return self.answer(400, "bad Content-Length", "text/plain")
            if length < 0:
                return self.answer(400, "bad Content-Length", "text/plain")
            if length > BODY_MAX:
                return self.answer(413, "request body too large", "text/plain")
        raw = self.rfile.read(length) if length else b""
        try:
            q, filters, limit, after = read_request(raw)
        except Bad as why:
            return self.answer(400, str(why), "text/plain")
        body = es_query(q, filters, limit, after)
        if body is None:
            return self.answer(200, json.dumps({"hits": [], "next_cursor": None}))
        try:
            indices = daily_indices()
            if not indices:
                return self.answer(200, json.dumps({"hits": [], "next_cursor": None}))
            newest = indices[:NEWEST_DAYS]
            if after is not None or len(indices) <= len(newest):
                return self.answer(200, json.dumps(search([PREFIX + "*"], body, limit)))
            first = search(newest, body, limit)
            if len(first["hits"]) >= limit and first["next_cursor"] is not None:
                return self.answer(200, json.dumps(first))
            # The newest days first, at once; then all of them, in its place.
            # Chunked HTTP/1.1 so stopping without a final chunk signals failure.
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.close_connection = True
            self.end_headers()
            self.write_chunk((json.dumps(first) + "\n").encode())
            try:
                whole = search([PREFIX + "*"], body, limit)
            except (urllib.error.URLError, OSError, ValueError) as why:
                # Omit the terminating chunk so Reef detects the interrupted stream.
                self.log_message("Elasticsearch: %s", why)
                return
            self.write_chunk((json.dumps(whole) + "\n").encode())
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except (urllib.error.URLError, OSError, ValueError) as why:
            # Reef answers from its own index when a backend fails.
            self.log_message("Elasticsearch: %s", why)
            try:
                self.answer(502, "Elasticsearch could not be reached", "text/plain")
            except OSError:
                pass


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def server_bind(self):
        # HTTPServer's own looks its address up in DNS (socket.getfqdn)
        # before it listens, for a name only its logs use; a resolver that
        # stalls kept it from listening for over 30 seconds on GitHub's
        # macOS runner.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def main():
    host, _, port = LISTEN.rpartition(":")
    server = Server((host or "127.0.0.1", int(port)), Handler)
    sys.stderr.write("adapter: listening on %s, Elasticsearch at %s\n" % (LISTEN, redacted_url(ES_URL)))
    server.serve_forever()


if __name__ == "__main__":
    main()
