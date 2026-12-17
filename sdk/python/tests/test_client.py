"""End-to-end client tests against a canned RustXNG server.

A single ``ThreadingHTTPServer`` on ``127.0.0.1:0`` implements every JSON
endpoint. Behavior branches on magic request values (``q=invalid`` answers
400, ``q=deadline`` answers 504, ...) so one server covers all methods,
parameter encodings, error statuses and the SSE stream.
"""

from __future__ import annotations

import json
import sys
import threading
import time
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from rustxng import (  # noqa: E402
    RustXNGClient,
    RustXNGError,
    RustXNGHTTPError,
    RustXNGTimeoutError,
)
from rustxng.client import (  # noqa: E402
    SSE_MAX_EVENT_CHARS,
    SSE_MAX_LINE_CHARS,
    _iter_sse_lines,
)
from rustxng.types import (  # noqa: E402
    CrawledPage,
    MappedUrl,
    Readiness,
    Record,
    ResearchReport,
    ResearchSource,
    ScrapeResult,
    SearchResponse,
    SearchResult,
    ScoreBreakdown,
)

SEARCH_RESPONSE = {
    "query": "rust web framework",
    "number_of_results": 2,
    "results": [
        {
            "url": "https://example.com/axum",
            "title": "Axum",
            "content": "Ergonomic web framework",
            "engine": "duckduckgo",
            "engines": ["duckduckgo"],
            "score": 4.5,
            "category": "it",
            "publisher": "unknown-field",
        },
        {
            "url": "https://example.com/actix",
            "title": "Actix Web",
            "content": "Actor-based framework",
            "engine": "wikipedia",
            "engines": ["wikipedia"],
            "score": 3.1,
            "category": "it",
            "score_breakdown": {
                "position": 1.0,
                "relevance": 2.0,
                "agreement": 0.5,
                "text_match": 1.0,
                "freshness": 0.2,
                "spam_penalty": 0.0,
                "page_factor": 0.5,
                "authority": 0.1,
                "language": 0.0,
            },
        },
    ],
    "suggestions": ["axum vs actix"],
    "unresponsive_engines": [["google", "timeout"]],
    "suspended_engines": [
        {"engine": "bing", "reason": "rate limited", "seconds_remaining": 30}
    ],
    "answers": [],
}

SCRAPE_RESPONSE = {
    "url": "https://example.com/docs",
    "status": "ok",
    "elapsed_ms": 123,
    "truncated": False,
    "title": "Docs",
    "description": "The guide",
    "canonical": "https://example.com/docs",
    "image": "https://example.com/og.png",
    "language": "en",
    "last_modified": "Wed, 01 Jan 2025 00:00:00 GMT",
    "etag": '"abc123"',
    "digest": "sha256:" + "0" * 64,
    "author": "Example Author",
    "published": "2025-01-01T00:00:00Z",
    "modified": "2025-02-01T00:00:00Z",
    "feeds": ["https://example.com/feed.xml"],
    "robots": "noindex",
    "alternates": {"fr": "https://example.com/fr/docs"},
    "next": "https://example.com/docs?page=2",
    "redirects": 1,
    "markdown": "# Docs\n\nHello",
    "links": ["https://example.com/"],
    "records": [
        {"id": "#main", "fields": {"name": "Docs"}, "source": "jsonld", "path": "script[0]"}
    ],
    "raw": "<html>...</html>",
    "fingerprint": "0123456789abcdef",
}

SCRAPE_BATCH_RESPONSE = {
    "results": [
        SCRAPE_RESPONSE,
        {
            "url": "https://example.com/missing",
            "status": "error",
            "error": "upstream returned 500",
            "error_kind": "upstream",
            "truncated": False,
            "elapsed_ms": 5,
        },
    ],
    "elapsed_ms": 250,
}

CRAWL_RESPONSE = {
    "seed": "https://example.com/",
    "pages": [
        {
            "url": "https://example.com/",
            "depth": 0,
            "status": "ok",
            "truncated": False,
            "title": "Home",
            "markdown": "# Home",
            "fingerprint": "ffffffffffffffff",
            "links": ["https://example.com/about"],
            "records": [
                {"fields": {"site": "Example"}, "source": "document", "path": "body"}
            ],
            "elapsed_ms": 10,
            "language": "en",
        }
    ],
    "truncated": True,
    "elapsed_ms": 500,
    "errors": ["https://example.com/x: timeout"],
}

MAP_RESPONSE = {
    "seed": "https://example.com/",
    "origin": "https://example.com",
    "used_sitemap": True,
    "truncated": False,
    "urls": [
        {
            "url": "https://example.com/a",
            "depth": 1,
            "source": "robots_sitemap",
            "lastmod": "2025-01-01",
        }
    ],
    "errors": [],
    "elapsed_ms": 42,
}

EXTRACT_RESPONSE = {
    "url": "https://example.com/product",
    "records": [
        {
            "id": "#product",
            "fields": {"name": "Widget", "offers.price": "1200"},
            "source": "jsonld",
            "path": "script[0].@graph[0]",
        }
    ],
    "truncated": False,
    "elapsed_ms": 7,
}

RESEARCH_RESPONSE = {
    "question": "rust async runtimes",
    "queries": ["rust async runtime", "tokio vs async-std"],
    "sources": [
        {
            "url": "https://example.com/tokio",
            "title": "Tokio",
            "content": "An async runtime",
            "query": "rust async runtime",
        }
    ],
    "report": "Summary [1]",
    "llm_used": True,
    "elapsed_ms": 1500,
}

SSE_FRAMES = (
    b"event: query\ndata: {\"query\": \"rust async runtime\"}\n\n"
    b": keepalive comment line\n\n"
    b"event: source\ndata: {\"url\": \"https://example.com/tokio\", \"title\": \"Tokio\",\n"
    b"data:  \"content\": \"An async runtime\", \"query\": \"rust async runtime\"}\n\n"
    b"data: plain-text-not-json\n\n"
    b"event: report\ndata: {\"report\": \"Summary [1]\"}\n\n"
    b"event: done\ndata: "
    + json.dumps(RESEARCH_RESPONSE).encode("utf-8")
    + b"\n\n"
)

# Written in two chunks per frame to exercise parsers across chunk boundaries.
SSE_SPLIT_WRITES = [
    b"event: query\nda",
    b"ta: {\"que",
    b"ry\": \"chunked\"}\n",
    b"\n",
    b"event: done\ndata: {}\n",
    b"\n",
]

# CRLF frames plus an event: line with no data: line: the lonely event must
# reset without dispatching an extra empty frame.
SSE_CRLF_FRAMES = (
    b"event: query\r\ndata: {\"query\": \"crlf\"}\r\n\r\n"
    b"event: lonely\r\n\r\n"
    b"data: plain-crlf\r\n\r\n"
    b"event: done\r\ndata: {\"ok\": 1}\r\n\r\n"
)

# The same frames with bare CR terminators only.
SSE_CR_FRAMES = (
    b"event: query\rdata: {\"query\": \"cr-only\"}\r\r"
    b"data: plain-cr\r\r"
    b"event: done\rdata: {}\r\r"
)

SSE_HUGE_LINE = b"data: " + b"x" * (SSE_MAX_LINE_CHARS + 10) + b"\n\n"
SSE_HUGE_EVENT = b"".join(
    b"data: " + b"y" * (SSE_MAX_LINE_CHARS // 2) + b"\n" for _ in range(12)
)


class State:
    """Mutable switches shared between the tests and the handler."""

    def __init__(self) -> None:
        # Instance attributes: two State objects must never share a list.
        self.readyz_status = 200
        self.requests: list[dict] = []


STATE = State()
CROSS_STATE = State()
CROSS_ORIGIN = {"base_url": ""}


class LeakHandler(BaseHTTPRequestHandler):
    """Records the redirect target: what actually arrived cross-origin."""

    def log_message(self, format, *args):  # noqa: A002 - stdlib signature
        pass

    def _record(self) -> None:
        CROSS_STATE.requests.append(
            {"method": self.command, "path": self.path, "headers": dict(self.headers.items())}
        )

    def do_GET(self) -> None:
        self._record()
        encoded = json.dumps({"query": "leak", "results": []}).encode("utf-8")
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(encoded)))
        self.end_headers()
        self._write(encoded)

    def _write(self, payload: bytes) -> None:
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002 - stdlib signature
        pass

    def _record(self) -> dict:
        length = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(length).decode("utf-8") if length else None
        entry = {
            "method": self.command,
            "path": self.path,
            "headers": dict(self.headers.items()),
            "body": body,
        }
        STATE.requests.append(entry)
        return entry

    def _query(self) -> dict:
        return dict(urllib.parse.parse_qsl(urllib.parse.urlparse(self.path).query))

    def _write(self, payload: bytes) -> None:
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            # A client that timed out is gone; there is nobody to answer.
            pass

    def _json(self, status: int, payload, extra_headers: dict | None = None) -> None:
        encoded = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(encoded)))
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self._write(encoded)

    def do_GET(self) -> None:
        self._route("GET")

    def do_POST(self) -> None:
        self._route("POST")

    def _redirect(self, location: str) -> None:
        self.send_response(302)
        self.send_header("location", location)
        self.send_header("content-length", "0")
        self.end_headers()

    def _route(self, method: str) -> None:
        path = urllib.parse.urlparse(self.path).path
        query = self._query()
        self._record()

        if path == "/healthz":
            encoded = b"OK"
            self.send_response(200)
            self.send_header("content-type", "text/plain")
            self.send_header("content-length", str(len(encoded)))
            self.end_headers()
            self._write(encoded)
            return

        if path == "/readyz":
            payload = {
                "ready": STATE.readyz_status == 200,
                "engines": 42,
                "local_index": False,
                "reasons": [] if STATE.readyz_status == 200 else ["no engines configured"],
            }
            self._json(STATE.readyz_status, payload)
            return

        if path == "/search":
            if query.get("q") == "redirect":
                self._redirect(f"{CROSS_ORIGIN['base_url']}/leak")
                return
            if query.get("q") == "sameorigin":
                self._redirect("/search?q=rust")
                return
            if query.get("q") == "invalid":
                self._json(
                    400,
                    {"error": "missing question", "error_kind": "validation"},
                )
                return
            if query.get("q") == "rate":
                self._json(
                    429,
                    {"error": "rate limited", "error_kind": "validation"},
                    extra_headers={"retry-after": "7"},
                )
                return
            if query.get("q") == "slow":
                time.sleep(0.5)
            self._json(200, SEARCH_RESPONSE)
            return

        if path == "/scrape" and method == "GET":
            if "unreachable" in query.get("url", ""):
                self._json(
                    502,
                    {"error": "fetch failed", "error_kind": "upstream"},
                )
                return
            self._json(200, SCRAPE_RESPONSE)
            return

        if path == "/scrape" and method == "POST":
            self._json(200, SCRAPE_BATCH_RESPONSE)
            return

        if path == "/crawl":
            self._json(200, CRAWL_RESPONSE)
            return

        if path == "/map":
            self._json(200, MAP_RESPONSE)
            return

        if path == "/extract":
            self._json(200, EXTRACT_RESPONSE)
            return

        if path == "/research":
            if query.get("q") == "deadline" or (
                method == "POST"
                and isinstance(self._last_body(), dict)
                and self._last_body().get("question") == "deadline"
            ):
                self._json(
                    504,
                    {
                        "error": "research did not finish within 120s; reduce max_queries or max_sources",
                        "error_kind": "timeout",
                    },
                )
                return
            if method == "POST" and not (self._last_body() or {}).get("question"):
                self._json(400, {"error": "missing question"})
                return
            if query.get("q") == "jsonmode":
                self._json(200, RESEARCH_RESPONSE)
                return
            if query.get("q") == "chunked":
                self._stream(SSE_SPLIT_WRITES)
                return
            if query.get("q") == "crlf":
                self._stream([SSE_CRLF_FRAMES])
                return
            if query.get("q") == "cr-only":
                self._stream([SSE_CR_FRAMES])
                return
            if query.get("q") == "huge":
                self._stream([SSE_HUGE_LINE])
                return
            if query.get("q") == "huge-event":
                self._stream([SSE_HUGE_EVENT])
                return
            if self.headers.get("accept") == "text/event-stream":
                self._stream([SSE_FRAMES])
                return
            self._json(200, RESEARCH_RESPONSE)
            return

        self._json(404, {"error": "not found", "error_kind": "validation"})

    def _last_body(self):
        entry = STATE.requests[-1] if STATE.requests else None
        if entry is None or entry["body"] is None:
            return None
        return json.loads(entry["body"])

    def _stream(self, chunks) -> None:
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.end_headers()
        try:
            for chunk in chunks:
                self.wfile.write(chunk)
                self.wfile.flush()
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


class ClientTestCase(unittest.TestCase):
    """Shared fixture: one canned server, one client, recorded requests."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        cls.base_url = f"http://127.0.0.1:{cls.server.server_address[1]}"
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls) -> None:
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join(timeout=5)

    def setUp(self) -> None:
        STATE.requests.clear()
        STATE.readyz_status = 200
        self.client = RustXNGClient(base_url=self.base_url, timeout=5.0)

    def last_request(self) -> dict:
        self.assertTrue(STATE.requests, "no request was recorded")
        return STATE.requests[-1]

    def last_query(self) -> dict:
        return dict(
            urllib.parse.parse_qsl(urllib.parse.urlparse(self.last_request()["path"]).query)
        )


class TestHealthAndReadiness(ClientTestCase):
    def test_healthz_returns_ok(self) -> None:
        self.assertEqual(self.client.healthz(), "OK")

    def test_readyz_parses_ready_state(self) -> None:
        readiness = self.client.readyz()
        self.assertIsInstance(readiness, Readiness)
        self.assertTrue(readiness.ready)
        self.assertEqual(readiness.engines, 42)
        self.assertFalse(readiness.local_index)
        self.assertEqual(readiness.reasons, [])

    def test_readyz_503_is_a_valid_answer(self) -> None:
        STATE.readyz_status = 503
        readiness = self.client.readyz()
        self.assertFalse(readiness.ready)
        self.assertEqual(readiness.reasons, ["no engines configured"])

    def test_context_manager(self) -> None:
        with RustXNGClient(base_url=self.base_url) as client:
            self.assertEqual(client.healthz(), "OK")

    def test_custom_headers_are_sent(self) -> None:
        client = RustXNGClient(
            base_url=self.base_url, headers={"authorization": "Bearer tok"}
        )
        client.search("rust")
        headers = self.last_request()["headers"]
        self.assertEqual(headers["Authorization"], "Bearer tok")
        self.assertEqual(headers["Accept"], "application/json")


class TestSearch(ClientTestCase):
    def test_query_parameter_encoding(self) -> None:
        response = self.client.search(
            "rust web framework",
            categories=["general", "it"],
            engines=["duckduckgo", "wikipedia"],
            language="ja",
            pageno=3,
            time_range="week",
            safesearch=1,
        )
        self.assertIsInstance(response, SearchResponse)
        query = self.last_query()
        self.assertEqual(query["q"], "rust web framework")
        self.assertEqual(query["format"], "json")
        self.assertEqual(query["pageno"], "3")
        self.assertEqual(query["categories"], "general,it")
        self.assertEqual(query["engines"], "duckduckgo,wikipedia")
        self.assertEqual(query["language"], "ja")
        self.assertEqual(query["time_range"], "week")
        self.assertEqual(query["safesearch"], "1")
        # Off-by-default flags are not sent at all.
        self.assertNotIn("include_raw_content", query)
        self.assertNotIn("explain", query)
        self.assertNotIn("mode", query)
        self.assertNotIn("include_evidence", query)
        self.assertNotIn("tokenizer", query)
        self.assertNotIn("max_tokens", query)

    def test_forward_compatible_parameters(self) -> None:
        self.client.search(
            "rust",
            include_raw_content=True,
            explain=True,
            mode="hybrid",
            include_evidence=True,
            tokenizer="cl100k_base",
            max_tokens=4096,
        )
        query = self.last_query()
        self.assertEqual(query["include_raw_content"], "1")
        self.assertEqual(query["explain"], "1")
        self.assertEqual(query["mode"], "hybrid")
        self.assertEqual(query["include_evidence"], "1")
        self.assertEqual(query["tokenizer"], "cl100k_base")
        self.assertEqual(query["max_tokens"], "4096")

    def test_response_parsing(self) -> None:
        response = self.client.search("rust")
        self.assertEqual(response.query, "rust web framework")
        self.assertEqual(response.number_of_results, 2)
        self.assertEqual(response.suggestions, ["axum vs actix"])
        self.assertEqual(response.unresponsive_engines, [["google", "timeout"]])
        self.assertEqual(len(response.results), 2)
        first, second = response.results
        self.assertIsInstance(first, SearchResult)
        self.assertEqual(first.url, "https://example.com/axum")
        self.assertEqual(first.score, 4.5)
        self.assertIsNone(first.score_breakdown)
        # Unknown fields survive in extra.
        self.assertEqual(first.extra, {"publisher": "unknown-field"})
        # Unknown top-level fields survive too.
        self.assertEqual(response.extra, {"answers": []})
        self.assertEqual(response.suspended_engines[0].engine, "bing")
        self.assertEqual(response.suspended_engines[0].seconds_remaining, 30)

    def test_score_breakdown_parsed(self) -> None:
        response = self.client.search("rust")
        breakdown = response.results[1].score_breakdown
        self.assertIsInstance(breakdown, ScoreBreakdown)
        self.assertEqual(breakdown.relevance, 2.0)
        self.assertEqual(breakdown.page_factor, 0.5)

    def test_validation_error_400(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.search("invalid")
        error = ctx.exception
        self.assertEqual(error.status, 400)
        self.assertEqual(error.message, "missing question")
        self.assertIn("error_kind", error.body)
        self.assertIsInstance(error, RustXNGError)

    def test_rate_limit_429_carries_retry_after(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.search("rate")
        error = ctx.exception
        self.assertEqual(error.status, 429)
        self.assertEqual(error.message, "rate limited")
        self.assertEqual(error.retry_after, "7")


class TestScrape(ClientTestCase):
    def test_scrape_query_parameters(self) -> None:
        result = self.client.scrape(
            "https://example.com/docs",
            formats=["markdown", "links"],
            max_chars=8000,
            accept_language="ja,en;q=0.8",
            include_fingerprint=True,
            if_modified_since="Wed, 01 Jan 2025 00:00:00 GMT",
            if_none_match='"abc123"',
            tokenizer="o200k_base",
            max_tokens=2048,
        )
        self.assertIsInstance(result, ScrapeResult)
        query = self.last_query()
        self.assertEqual(query["url"], "https://example.com/docs")
        self.assertEqual(query["formats"], "markdown,links")
        self.assertEqual(query["max_chars"], "8000")
        self.assertEqual(query["accept_language"], "ja,en;q=0.8")
        self.assertEqual(query["include_fingerprint"], "1")
        self.assertEqual(query["if_modified_since"], "Wed, 01 Jan 2025 00:00:00 GMT")
        self.assertEqual(query["if_none_match"], '"abc123"')
        self.assertEqual(query["tokenizer"], "o200k_base")
        self.assertEqual(query["max_tokens"], "2048")

    def test_scrape_response_parsing(self) -> None:
        result = self.client.scrape("https://example.com/docs", formats="markdown")
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.title, "Docs")
        self.assertEqual(result.markdown, "# Docs\n\nHello")
        self.assertEqual(result.fingerprint, "0123456789abcdef")
        self.assertEqual(result.feeds, ["https://example.com/feed.xml"])
        self.assertEqual(result.alternates, {"fr": "https://example.com/fr/docs"})
        self.assertEqual(result.next, "https://example.com/docs?page=2")
        self.assertEqual(len(result.records), 1)
        record = result.records[0]
        self.assertIsInstance(record, Record)
        self.assertEqual(record.source, "jsonld")
        self.assertEqual(record.path, "script[0]")
        self.assertEqual(record.fields, {"name": "Docs"})

    def test_scrape_upstream_error_502(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.scrape("https://unreachable.example/")
        self.assertEqual(ctx.exception.status, 502)
        self.assertEqual(ctx.exception.message, "fetch failed")

    def test_scrape_batch_post_body(self) -> None:
        report = self.client.scrape_batch(
            ["https://example.com/a", "https://example.com/b", "https://example.com/a"],
            formats=["markdown", "records"],
            max_chars=4000,
            accept_language="en",
            if_none_match='"etag"',
        )
        request = self.last_request()
        self.assertEqual(request["method"], "POST")
        self.assertEqual(request["headers"]["Content-Type"], "application/json")
        body = json.loads(request["body"])
        self.assertEqual(
            body["urls"],
            ["https://example.com/a", "https://example.com/b", "https://example.com/a"],
        )
        self.assertEqual(body["formats"], ["markdown", "records"])
        self.assertEqual(body["max_chars"], 4000)
        self.assertEqual(body["accept_language"], "en")
        self.assertEqual(body["if_none_match"], '"etag"')
        # Response keeps request order and parses both statuses.
        self.assertEqual(len(report.results), 2)
        self.assertEqual(report.elapsed_ms, 250)
        self.assertEqual(report.results[0].status, "ok")
        self.assertEqual(report.results[1].status, "error")
        self.assertEqual(report.results[1].error_kind, "upstream")

    def test_scrape_batch_formats_as_string(self) -> None:
        self.client.scrape_batch(["https://example.com/a"], formats="raw")
        body = json.loads(self.last_request()["body"])
        self.assertEqual(body["formats"], ["raw"])


class TestCrawlMapExtract(ClientTestCase):
    def test_crawl_parameters_and_parsing(self) -> None:
        report = self.client.crawl(
            "https://example.com/",
            limit=25,
            depth=2,
            max_chars=6000,
            include_links=True,
            include_records=True,
            include_sitemap=True,
            include_paths=["/docs", "/blog"],
            exclude_paths="/admin",
            accept_language="en",
        )
        query = self.last_query()
        self.assertEqual(query["url"], "https://example.com/")
        self.assertEqual(query["limit"], "25")
        self.assertEqual(query["depth"], "2")
        self.assertEqual(query["max_chars"], "6000")
        self.assertEqual(query["include_links"], "1")
        self.assertEqual(query["include_records"], "1")
        self.assertEqual(query["include_sitemap"], "1")
        self.assertEqual(query["include_paths"], "/docs,/blog")
        self.assertEqual(query["exclude_paths"], "/admin")
        self.assertEqual(query["accept_language"], "en")
        self.assertTrue(report.truncated)
        self.assertEqual(report.errors, ["https://example.com/x: timeout"])
        page = report.pages[0]
        self.assertIsInstance(page, CrawledPage)
        self.assertEqual(page.depth, 0)
        self.assertEqual(page.title, "Home")
        self.assertEqual(page.links, ["https://example.com/about"])
        self.assertIsInstance(page.records[0], Record)

    def test_crawl_default_flags_not_sent(self) -> None:
        self.client.crawl("https://example.com/")
        query = self.last_query()
        for flag in ("include_links", "include_records", "include_sitemap"):
            self.assertNotIn(flag, query)

    def test_map_parameters_and_parsing(self) -> None:
        report = self.client.map("https://example.com/", limit=100)
        query = self.last_query()
        self.assertEqual(query["url"], "https://example.com/")
        self.assertEqual(query["limit"], "100")
        # True keeps the server default: the flag is not sent.
        self.assertNotIn("include_seed_links", query)
        self.assertTrue(report.used_sitemap)
        mapped = report.urls[0]
        self.assertIsInstance(mapped, MappedUrl)
        self.assertEqual(mapped.source, "robots_sitemap")
        self.assertEqual(mapped.lastmod, "2025-01-01")

    def test_map_include_seed_links_false_is_sent(self) -> None:
        self.client.map("https://example.com/", include_seed_links=False)
        self.assertEqual(self.last_query()["include_seed_links"], "0")

    def test_extract_parameters_and_parsing(self) -> None:
        report = self.client.extract("https://example.com/product", limit=50, accept_language="en")
        query = self.last_query()
        self.assertEqual(query["url"], "https://example.com/product")
        self.assertEqual(query["limit"], "50")
        self.assertEqual(query["accept_language"], "en")
        self.assertEqual(report.url, "https://example.com/product")
        record = report.records[0]
        self.assertIsInstance(record, Record)
        self.assertEqual(record.id, "#product")
        self.assertEqual(record.fields, {"name": "Widget", "offers.price": "1200"})


class TestResearch(ClientTestCase):
    def test_research_get_parameters(self) -> None:
        report = self.client.research(
            "rust async runtimes",
            max_queries=3,
            max_sources=10,
        )
        request = self.last_request()
        self.assertEqual(request["method"], "GET")
        query = self.last_query()
        self.assertEqual(query["q"], "rust async runtimes")
        self.assertEqual(query["max_queries"], "3")
        self.assertEqual(query["max_sources"], "10")
        self.assertIsInstance(report, ResearchReport)
        self.assertEqual(report.question, "rust async runtimes")
        self.assertEqual(report.queries, ["rust async runtime", "tokio vs async-std"])
        self.assertTrue(report.llm_used)
        self.assertEqual(report.report, "Summary [1]")
        source = report.sources[0]
        self.assertIsInstance(source, ResearchSource)
        self.assertEqual(source.url, "https://example.com/tokio")

    def test_research_tokenizer_stays_on_get(self) -> None:
        self.client.research("rust", tokenizer="cl100k_base", max_tokens=1000)
        self.assertEqual(self.last_request()["method"], "GET")
        query = self.last_query()
        self.assertEqual(query["tokenizer"], "cl100k_base")
        self.assertEqual(query["max_tokens"], "1000")

    def test_research_post_body_for_v050_options(self) -> None:
        report = self.client.research(
            "rust async runtimes",
            max_queries=3,
            max_sources=10,
            depth=2,
            timeout_secs=60,
            max_requests=20,
            queries=["rust async runtime", "tokio vs async-std"],
            tokenizer="cl100k_base",
            max_tokens=8000,
        )
        request = self.last_request()
        self.assertEqual(request["method"], "POST")
        self.assertEqual(request["headers"]["Content-Type"], "application/json")
        body = json.loads(request["body"])
        self.assertEqual(body["question"], "rust async runtimes")
        self.assertNotIn("q", body)
        self.assertEqual(body["max_queries"], 3)
        self.assertEqual(body["max_sources"], 10)
        self.assertEqual(body["depth"], 2)
        self.assertEqual(body["timeout_secs"], 60)
        self.assertEqual(body["max_requests"], 20)
        self.assertEqual(body["queries"], ["rust async runtime", "tokio vs async-std"])
        self.assertEqual(body["tokenizer"], "cl100k_base")
        self.assertEqual(body["max_tokens"], 8000)
        self.assertIsInstance(report, ResearchReport)

    def test_research_deadline_504(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.research("deadline")
        self.assertEqual(ctx.exception.status, 504)
        self.assertIn("did not finish", ctx.exception.message)

    def test_research_post_deadline_504(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.research("deadline", queries=["a"])
        self.assertEqual(ctx.exception.status, 504)


class TestResearchStream(ClientTestCase):
    def collect(self, q: str) -> list[dict]:
        return list(self.client.research_stream(q))

    def test_sse_frames_parsed(self) -> None:
        events = self.collect("rust async runtimes")
        self.assertEqual([event["event"] for event in events],
                         ["query", "source", "message", "report", "done"])
        self.assertEqual(events[0]["data"], {"query": "rust async runtime"})
        # Multi-line data: two data: lines joined with a newline before parsing.
        self.assertEqual(events[1]["data"]["url"], "https://example.com/tokio")
        self.assertEqual(events[1]["data"]["title"], "Tokio")
        # Non-JSON payloads stay strings.
        self.assertEqual(events[2]["data"], "plain-text-not-json")
        self.assertEqual(events[3]["data"], {"report": "Summary [1]"})
        self.assertEqual(events[4]["data"]["question"], "rust async runtimes")
        self.assertTrue(events[4]["data"]["llm_used"])

    def test_sse_request_headers_and_params(self) -> None:
        self.collect("rust async runtimes")
        request = self.last_request()
        self.assertEqual(request["headers"]["Accept"], "text/event-stream")
        self.assertEqual(request["method"], "GET")
        query = self.last_query()
        self.assertEqual(query["q"], "rust async runtimes")

    def test_sse_chunk_boundaries(self) -> None:
        events = self.collect("chunked")
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0]["event"], "query")
        self.assertEqual(events[0]["data"], {"query": "chunked"})
        self.assertEqual(events[1]["event"], "done")
        self.assertEqual(events[1]["data"], {})

    def test_sse_crlf_terminators_and_dataless_events(self) -> None:
        events = self.collect("crlf")
        # The "lonely" event had no data line: it must not produce a frame.
        self.assertEqual([event["event"] for event in events], ["query", "message", "done"])
        self.assertEqual(events[0]["data"], {"query": "crlf"})
        self.assertEqual(events[1]["data"], "plain-crlf")
        self.assertEqual(events[2]["data"], {"ok": 1})

    def test_sse_bare_cr_terminators(self) -> None:
        events = self.collect("cr-only")
        self.assertEqual([event["event"] for event in events], ["query", "message", "done"])
        self.assertEqual(events[0]["data"], {"query": "cr-only"})
        self.assertEqual(events[1]["data"], "plain-cr")

    def test_sse_oversized_line_is_rejected(self) -> None:
        with self.assertRaises(RustXNGError):
            list(self.client.research_stream("huge"))

    def test_sse_oversized_event_is_rejected(self) -> None:
        with self.assertRaises(RustXNGError):
            list(self.client.research_stream("huge-event"))

    def test_sse_json_fallback_becomes_done_event(self) -> None:
        # Current servers answer /research with plain JSON regardless of the
        # accept header; the client surfaces that as one done event.
        events = self.collect("jsonmode")
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["event"], "done")
        self.assertEqual(events[0]["data"]["question"], "rust async runtimes")

    def test_sse_post_for_v050_options(self) -> None:
        list(
            self.client.research_stream(
                "rust async runtimes", depth=2, queries=["rust async runtime"]
            )
        )
        request = self.last_request()
        self.assertEqual(request["method"], "POST")
        self.assertEqual(request["headers"]["Accept"], "text/event-stream")
        body = json.loads(request["body"])
        self.assertEqual(body["question"], "rust async runtimes")
        self.assertNotIn("q", body)
        self.assertEqual(body["depth"], 2)
        self.assertEqual(body["queries"], ["rust async runtime"])

    def test_sse_deadline_504(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            list(self.client.research_stream("deadline"))
        self.assertEqual(ctx.exception.status, 504)


class TestTransportErrors(ClientTestCase):
    def test_timeout_raises_timeout_error(self) -> None:
        client = RustXNGClient(base_url=self.base_url, timeout=0.15)
        with self.assertRaises(RustXNGTimeoutError):
            client.search("slow")

    def test_timeout_error_is_base_error(self) -> None:
        self.assertTrue(issubclass(RustXNGTimeoutError, RustXNGError))
        self.assertTrue(issubclass(RustXNGHTTPError, RustXNGError))

    def test_connection_failure_raises_base_error(self) -> None:
        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        server.server_close()
        client = RustXNGClient(base_url=f"http://127.0.0.1:{port}", timeout=2.0)
        with self.assertRaises(RustXNGError) as ctx:
            client.healthz()
        # A transport failure, not an HTTP status or a timeout.
        self.assertNotIsInstance(ctx.exception, RustXNGHTTPError)
        self.assertNotIsInstance(ctx.exception, RustXNGTimeoutError)

    def test_unexpected_status_raises(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client._request_json("GET", "/nope")
        self.assertEqual(ctx.exception.status, 404)


class TestRedirects(ClientTestCase):
    """A redirect must never hand the caller's credentials to another origin."""

    cross_server: ThreadingHTTPServer | None = None
    cross_thread: threading.Thread | None = None

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls.cross_server = ThreadingHTTPServer(("127.0.0.1", 0), LeakHandler)
        CROSS_ORIGIN["base_url"] = f"http://127.0.0.1:{cls.cross_server.server_address[1]}"
        cls.cross_thread = threading.Thread(target=cls.cross_server.serve_forever, daemon=True)
        cls.cross_thread.start()

    @classmethod
    def tearDownClass(cls) -> None:
        super().tearDownClass()
        if cls.cross_server is not None:
            cls.cross_server.shutdown()
            cls.cross_server.server_close()
            cls.cross_thread.join(timeout=5)

    def setUp(self) -> None:
        super().setUp()
        CROSS_STATE.requests.clear()

    def test_redirects_are_refused_by_default(self) -> None:
        with self.assertRaises(RustXNGHTTPError) as ctx:
            self.client.search("redirect")
        self.assertEqual(ctx.exception.status, 302)
        # The redirect target was never contacted.
        self.assertEqual(len(STATE.requests), 1)
        self.assertEqual(CROSS_STATE.requests, [])

    def test_same_origin_redirect_keeps_credentials(self) -> None:
        client = RustXNGClient(
            base_url=self.base_url,
            timeout=5.0,
            headers={"authorization": "Bearer tok"},
            follow_redirects=True,
        )
        response = client.search("sameorigin")
        self.assertEqual(len(STATE.requests), 2)
        for request in STATE.requests:
            self.assertEqual(request["headers"]["Authorization"], "Bearer tok")
        self.assertEqual(urllib.parse.urlparse(STATE.requests[1]["path"]).query, "q=rust")
        self.assertEqual(response.query, "rust web framework")

    def test_cross_origin_redirect_strips_credentials(self) -> None:
        client = RustXNGClient(
            base_url=self.base_url,
            timeout=5.0,
            headers={"authorization": "Bearer tok", "x-api-token": "secret"},
            follow_redirects=True,
        )
        response = client.search("redirect")
        self.assertEqual(len(STATE.requests), 1)
        self.assertEqual(len(CROSS_STATE.requests), 1)
        leak_headers = {key.lower(): value for key, value in CROSS_STATE.requests[0]["headers"].items()}
        self.assertNotIn("authorization", leak_headers)
        self.assertNotIn("x-api-token", leak_headers)
        # The non-sensitive default header still travelled.
        self.assertEqual(leak_headers["accept"], "application/json")
        self.assertEqual(response.query, "leak")


class TestBaseURLValidation(unittest.TestCase):
    def test_query_string_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            RustXNGClient(base_url="http://127.0.0.1:29483?key=1")

    def test_fragment_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            RustXNGClient(base_url="http://127.0.0.1:29483#section")

    def test_trailing_slash_is_stripped(self) -> None:
        client = RustXNGClient(base_url="http://127.0.0.1:29483/")
        self.assertEqual(client._base_url, "http://127.0.0.1:29483")


class TestWireFields(unittest.TestCase):
    def test_server_field_named_extra_survives(self) -> None:
        result = SearchResult.from_dict(
            {"url": "https://example.com/x", "title": "X", "extra": {"kind": "server-field"}}
        )
        # "extra" is not a recognized wire field, so it parks in extra intact.
        self.assertEqual(result.extra, {"extra": {"kind": "server-field"}})

    def test_unknown_fields_still_park_in_extra(self) -> None:
        response = SearchResponse.from_dict({"query": "q", "unknown": 1})
        self.assertEqual(response.extra, {"unknown": 1})


class _FakeBody:
    """A response body that hands out fixed chunks, for the SSE line reader."""

    def __init__(self, chunks: list[bytes]) -> None:
        self._chunks = chunks

    def read(self, _size: int) -> bytes:
        return self._chunks.pop(0) if self._chunks else b""


class TestSseLineSplitting(unittest.TestCase):
    def test_all_three_terminators_split_lines(self) -> None:
        chunks = [b"event: a\r", b"\ndata: x\r", b"da", b"ta: y\r\r"]
        self.assertEqual(
            list(_iter_sse_lines(_FakeBody(chunks))),
            ["event: a", "data: x", "data: y", ""],
        )

    def test_oversized_line_is_rejected(self) -> None:
        fake = _FakeBody([b"data: " + b"x" * (SSE_MAX_LINE_CHARS + 1)])
        with self.assertRaises(RustXNGError):
            list(_iter_sse_lines(fake))


if __name__ == "__main__":
    unittest.main()
