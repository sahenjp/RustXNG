"""Zero-dependency HTTP client for the RustXNG API.

The client uses only the Python standard library (``urllib.request``) so it can
be dropped into any agent environment without installing anything. It speaks
the JSON endpoints documented in ``docs/openapi.yaml`` and forwards the optional
parameters of the upcoming v0.50/v0.60/v0.70 revisions (``explain``, ``mode``,
``tokenizer``, ``max_tokens``, ``include_evidence``, ``POST /research`` and
SSE streaming) only when the caller sets them, so it stays compatible with both
current and future servers.
"""

from __future__ import annotations

import json
import re
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Iterable, Iterator, Mapping
from http.client import HTTPResponse
from types import TracebackType
from typing import Any

from .types import (
    CrawlReport,
    ExtractReport,
    MapReport,
    Readiness,
    ResearchReport,
    ScrapeBatchReport,
    ScrapeResult,
    SearchResponse,
)

DEFAULT_BASE_URL = "http://127.0.0.1:29483"
DEFAULT_TIMEOUT = 30.0

# Bounds that keep a hostile or broken SSE stream from growing the buffers
# without limit: one line and one pending frame event.
SSE_MAX_LINE_CHARS = 1_000_000
SSE_MAX_EVENT_CHARS = 4_000_000
_SSE_READ_CHUNK = 8192
_SSE_LINE_TERMINATOR = re.compile(r"\r\n|\n|\r")

# Header names containing any of these markers are credentials; they must
# never leave the origin the caller pointed the client at.
_SENSITIVE_HEADER_MARKERS = (
    "authorization",
    "auth",
    "token",
    "api-key",
    "cookie",
    "secret",
    "session",
)


def _is_sensitive_header(name: str) -> bool:
    lowered = name.lower()
    return any(marker in lowered for marker in _SENSITIVE_HEADER_MARKERS)


def _same_origin(first: str, second: str) -> bool:
    """True when both URLs share scheme and host:port."""
    left = urllib.parse.urlsplit(first)
    right = urllib.parse.urlsplit(second)
    return (left.scheme, left.netloc) == (right.scheme, right.netloc)


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse every redirect: the 3xx answer surfaces as an ``HTTPError``."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: D102
        return None


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Follow redirects, but credentials never leave the original origin."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: D102
        request = super().redirect_request(req, fp, code, msg, headers, newurl)
        if request is None or _same_origin(req.full_url, newurl):
            return request
        for name in list(request.headers):
            if _is_sensitive_header(name):
                del request.headers[name]
        for name in list(request.unredirected_hdrs):
            if _is_sensitive_header(name):
                del request.unredirected_hdrs[name]
        return request


class RustXNGError(Exception):
    """Base class for every error raised by this client."""


class RustXNGHTTPError(RustXNGError):
    """The server answered with a non-2xx status.

    ``status`` and ``body`` keep the raw HTTP answer, ``message`` carries the
    human-readable reason (the JSON ``error`` field when the body is JSON) and
    ``retry_after`` holds the ``Retry-After`` header of 429/503 responses so
    callers can schedule retries without parsing the body.
    """

    def __init__(
        self,
        status: int,
        message: str,
        body: str,
        retry_after: str | None = None,
    ) -> None:
        super().__init__(f"HTTP {status}: {message}")
        self.status = status
        self.message = message
        self.body = body
        self.retry_after = retry_after


class RustXNGTimeoutError(RustXNGError):
    """The server did not answer within the configured timeout."""


def _join(value: str | Iterable[str]) -> str:
    """Comma-join list values; the wire format is comma separated."""
    if isinstance(value, str):
        return value
    return ",".join(value)


def _iter_sse_lines(response: HTTPResponse) -> Iterator[str]:
    """Yield decoded lines for any of the SSE terminators: ``\\r\\n``, ``\\n``,
    ``\\r``.

    A trailing ``\\r`` is held back until more data arrives so ``\\r\\n`` is
    never read as two line breaks. A line longer than ``SSE_MAX_LINE_CHARS``
    is rejected instead of buffered forever.
    """
    buffer = ""
    while True:
        chunk = response.read(_SSE_READ_CHUNK)
        if not chunk:
            break
        buffer += chunk.decode("utf-8", errors="replace")
        while True:
            match = _SSE_LINE_TERMINATOR.search(buffer)
            if match is None:
                break
            if match.group(0) == "\r" and match.end() == len(buffer):
                # May be the first half of a CRLF arriving in the next chunk.
                break
            line, buffer = buffer[: match.start()], buffer[match.end() :]
            if len(line) > SSE_MAX_LINE_CHARS:
                raise RustXNGError(f"SSE line exceeds {SSE_MAX_LINE_CHARS} characters")
            yield line
        if len(buffer) > SSE_MAX_LINE_CHARS:
            raise RustXNGError(f"SSE line exceeds {SSE_MAX_LINE_CHARS} characters")
    if buffer:
        yield buffer[:-1] if buffer.endswith("\r") else buffer


def _parse_sse(response: HTTPResponse) -> Iterator[dict[str, Any]]:
    """Yield one ``{"event": ..., "data": ...}`` dict per SSE frame.

    Frames are delimited by blank lines, so payloads split across network
    chunks or across multiple ``data:`` lines are reassembled before parsing.
    ``event:``/``data:`` state resets on every blank line, but a frame is only
    dispatched when it collected at least one ``data:`` line (a lone
    ``event:`` line carries no payload). ``data`` holds the decoded JSON value
    when the payload parses, otherwise the raw string.
    """
    event: str | None = None
    data_lines: list[str] = []
    event_chars = 0

    def dispatch() -> dict[str, Any] | None:
        nonlocal event, data_lines, event_chars
        if not data_lines:
            # A blank line with no data: resets the pending event name.
            event = None
            return None
        payload = "\n".join(data_lines)
        try:
            data: Any = json.loads(payload)
        except ValueError:
            data = payload
        frame = {"event": event or "message", "data": data}
        event = None
        data_lines = []
        event_chars = 0
        return frame

    for line in _iter_sse_lines(response):
        if line == "":
            frame = dispatch()
            if frame is not None:
                yield frame
        elif line.startswith(":"):
            # Comment / keepalive line.
            continue
        elif line.startswith("event:"):
            event = line[len("event:"):].strip()
        elif line.startswith("data:"):
            payload = line[len("data:"):]
            # The spec strips exactly one leading space after the colon.
            if payload.startswith(" "):
                payload = payload[1:]
            event_chars += len(payload) + 1
            if event_chars > SSE_MAX_EVENT_CHARS:
                raise RustXNGError(f"SSE event exceeds {SSE_MAX_EVENT_CHARS} characters")
            data_lines.append(payload)
        # ``id:`` and ``retry:`` carry no useful payload for a research stream.
    frame = dispatch()
    if frame is not None:
        yield frame


class RustXNGClient:
    """Client for the JSON API of a RustXNG instance.

    Redirects are not followed by default: a 3xx answer raises
    ``RustXNGHTTPError`` with the redirect status. With
    ``follow_redirects=True`` redirects are followed, but ``Authorization``
    and other credential-bearing headers are stripped on cross-origin hops.

    The v0.50+ research parameters (``depth``, ``timeout_secs``,
    ``max_requests``, ``queries``) switch ``research()``/``research_stream()``
    to ``POST /research``; with only ``max_queries``/``max_sources`` (plus the
    forward-compatible ``tokenizer``/``max_tokens``) the request stays on the
    implemented ``GET /research``.
    """

    def __init__(
        self,
        base_url: str = DEFAULT_BASE_URL,
        timeout: float = DEFAULT_TIMEOUT,
        headers: Mapping[str, str] | None = None,
        follow_redirects: bool = False,
    ) -> None:
        if "?" in base_url or "#" in base_url:
            # A stray query or fragment would be silently concatenated onto
            # every endpoint path, corrupting every request.
            raise ValueError("base_url must not contain a query string or fragment")
        self._base_url = base_url.rstrip("/")
        self._timeout = timeout
        self._headers = dict(headers or {})
        self._follow_redirects = follow_redirects
        # Redirects are refused by default: an automatic hop could hand the
        # caller's credentials to whatever the server points at.
        handler = _SafeRedirectHandler if follow_redirects else _NoRedirectHandler
        self._opener = urllib.request.build_opener(handler)

    def __enter__(self) -> RustXNGClient:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        # urllib opens a fresh connection per request, so there is nothing to
        # close; the context manager exists for call-site symmetry.
        return None

    # -- HTTP plumbing ----------------------------------------------------

    def _build_request(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any | None = None,
        headers: Mapping[str, str] | None = None,
    ) -> urllib.request.Request:
        url = self._base_url + path
        if params:
            clean = {key: value for key, value in params.items() if value is not None}
            url += "?" + urllib.parse.urlencode(clean)
        data = None
        request_headers = {"accept": "application/json"}
        # Per-request headers win over client headers, which win over defaults.
        request_headers.update(self._headers)
        if json_body is not None:
            data = json.dumps(json_body).encode("utf-8")
            request_headers["content-type"] = "application/json"
        if headers:
            request_headers.update(headers)
        return urllib.request.Request(url, data=data, method=method, headers=request_headers)

    def _urlopen(self, request: urllib.request.Request) -> Any:
        """Open a connection, mapping timeout and transport failures."""
        try:
            return self._opener.open(request, timeout=self._timeout)
        except urllib.error.HTTPError:
            raise
        except TimeoutError as exc:
            raise RustXNGTimeoutError(
                f"request timed out after {self._timeout:g}s"
            ) from exc
        except urllib.error.URLError as exc:
            if isinstance(exc.reason, TimeoutError):
                raise RustXNGTimeoutError(
                    f"request timed out after {self._timeout:g}s"
                ) from exc
            raise RustXNGError(f"request failed: {exc.reason}") from exc

    def _fetch(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any | None = None,
        headers: Mapping[str, str] | None = None,
    ) -> tuple[int, Any, str]:
        """Perform a request and read the whole body. HTTP errors are
        returned as ``(status, headers, body)`` instead of raised so callers
        like ``readyz`` can accept specific non-2xx statuses."""
        request = self._build_request(method, path, params=params, json_body=json_body, headers=headers)
        try:
            response = self._urlopen(request)
        except urllib.error.HTTPError as exc:
            with exc:
                return exc.code, exc.headers, exc.read().decode("utf-8", errors="replace")
        with response:
            try:
                body = response.read()
            except TimeoutError as exc:
                raise RustXNGTimeoutError(
                    f"request timed out after {self._timeout:g}s"
                ) from exc
            return response.status, response.headers, body.decode("utf-8", errors="replace")

    @staticmethod
    def _http_error(status: int, headers: Any, body: str) -> RustXNGHTTPError:
        message = body
        try:
            parsed = json.loads(body)
        except ValueError:
            parsed = None
        if isinstance(parsed, dict) and isinstance(parsed.get("error"), str):
            message = parsed["error"]
        retry_after = headers.get("retry-after") if headers is not None else None
        return RustXNGHTTPError(status, message, body, retry_after=retry_after)

    def _request_json(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any | None = None,
        ok: frozenset[int] = frozenset({200}),
    ) -> Any:
        status, headers, body = self._fetch(
            method, path, params=params, json_body=json_body
        )
        if status not in ok:
            raise self._http_error(status, headers, body)
        return json.loads(body) if body else None

    def _open_stream(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any | None = None,
    ) -> Any:
        """Open a request with an SSE accept header and return the response
        object unread, so frames can be consumed incrementally."""
        request = self._build_request(
            method,
            path,
            params=params,
            json_body=json_body,
            headers={"accept": "text/event-stream"},
        )
        try:
            response = self._urlopen(request)
        except urllib.error.HTTPError as exc:
            with exc:
                body = exc.read().decode("utf-8", errors="replace")
                raise self._http_error(exc.code, exc.headers, body) from None
        return response

    # -- Endpoints ---------------------------------------------------------

    def healthz(self) -> str:
        """Liveness probe; the body is always the plain text ``OK``."""
        status, headers, body = self._fetch("GET", "/healthz")
        if status != 200:
            raise self._http_error(status, headers, body)
        return body.strip()

    def readyz(self) -> Readiness:
        """Searchability check.

        A 503 is a valid answer (``ready=False`` with reasons), not an error:
        only transport problems and unexpected statuses raise.
        """
        status, headers, body = self._fetch("GET", "/readyz")
        if status not in (200, 503):
            raise self._http_error(status, headers, body)
        return Readiness.from_dict(json.loads(body))

    def search(
        self,
        q: str,
        *,
        categories: str | Iterable[str] | None = None,
        engines: str | Iterable[str] | None = None,
        language: str | None = None,
        pageno: int = 1,
        time_range: str | None = None,
        safesearch: int | None = None,
        explain: bool = False,
        mode: str | None = None,
        include_evidence: bool = False,
        tokenizer: str | None = None,
        max_tokens: int | None = None,
        include_raw_content: bool = False,
    ) -> SearchResponse:
        """Search the web (SearXNG-compatible JSON).

        ``explain``, ``mode``, ``include_evidence``, ``tokenizer`` and
        ``max_tokens`` are forwarded only when set (v0.50+ server features;
        current servers ignore unknown query parameters).
        """
        params: dict[str, Any] = {"q": q, "format": "json", "pageno": pageno}
        if categories is not None:
            params["categories"] = _join(categories)
        if engines is not None:
            params["engines"] = _join(engines)
        if language is not None:
            params["language"] = language
        if time_range is not None:
            params["time_range"] = time_range
        if safesearch is not None:
            params["safesearch"] = int(safesearch)
        if include_raw_content:
            params["include_raw_content"] = "1"
        if explain:
            params["explain"] = "1"
        if mode is not None:
            params["mode"] = mode
        if include_evidence:
            params["include_evidence"] = "1"
        if tokenizer is not None:
            params["tokenizer"] = tokenizer
        if max_tokens is not None:
            params["max_tokens"] = int(max_tokens)
        data = self._request_json("GET", "/search", params=params)
        return SearchResponse.from_dict(data)

    def scrape(
        self,
        url: str,
        *,
        formats: str | Iterable[str] | None = None,
        max_chars: int | None = None,
        accept_language: str | None = None,
        include_fingerprint: bool = False,
        if_modified_since: str | None = None,
        if_none_match: str | None = None,
        tokenizer: str | None = None,
        max_tokens: int | None = None,
    ) -> ScrapeResult:
        """Fetch one page and return it in the requested formats."""
        params: dict[str, Any] = {"url": url}
        if formats is not None:
            params["formats"] = _join(formats)
        if max_chars is not None:
            params["max_chars"] = int(max_chars)
        if accept_language is not None:
            params["accept_language"] = accept_language
        if include_fingerprint:
            params["include_fingerprint"] = "1"
        if if_modified_since is not None:
            params["if_modified_since"] = if_modified_since
        if if_none_match is not None:
            params["if_none_match"] = if_none_match
        if tokenizer is not None:
            params["tokenizer"] = tokenizer
        if max_tokens is not None:
            params["max_tokens"] = int(max_tokens)
        data = self._request_json("GET", "/scrape", params=params)
        return ScrapeResult.from_dict(data)

    def scrape_batch(
        self,
        urls: Iterable[str],
        *,
        formats: str | Iterable[str] | None = None,
        max_chars: int | None = None,
        accept_language: str | None = None,
        include_fingerprint: bool = False,
        if_modified_since: str | None = None,
        if_none_match: str | None = None,
        tokenizer: str | None = None,
        max_tokens: int | None = None,
    ) -> ScrapeBatchReport:
        """Fetch up to 16 pages in one batch; results come back in request
        order and one failing URL never fails the batch."""
        body: dict[str, Any] = {"urls": list(urls)}
        if formats is not None:
            body["formats"] = [formats] if isinstance(formats, str) else list(formats)
        if max_chars is not None:
            body["max_chars"] = int(max_chars)
        if accept_language is not None:
            body["accept_language"] = accept_language
        if include_fingerprint:
            body["include_fingerprint"] = True
        if if_modified_since is not None:
            body["if_modified_since"] = if_modified_since
        if if_none_match is not None:
            body["if_none_match"] = if_none_match
        if tokenizer is not None:
            body["tokenizer"] = tokenizer
        if max_tokens is not None:
            body["max_tokens"] = int(max_tokens)
        data = self._request_json("POST", "/scrape", json_body=body)
        return ScrapeBatchReport.from_dict(data)

    def crawl(
        self,
        url: str,
        *,
        limit: int | None = None,
        depth: int | None = None,
        max_chars: int | None = None,
        include_links: bool = False,
        include_records: bool = False,
        include_sitemap: bool = False,
        include_paths: str | Iterable[str] | None = None,
        exclude_paths: str | Iterable[str] | None = None,
        accept_language: str | None = None,
    ) -> CrawlReport:
        """Crawl one site breadth-first within the same origin."""
        params: dict[str, Any] = {"url": url}
        if limit is not None:
            params["limit"] = int(limit)
        if depth is not None:
            params["depth"] = int(depth)
        if max_chars is not None:
            params["max_chars"] = int(max_chars)
        if include_links:
            params["include_links"] = "1"
        if include_records:
            params["include_records"] = "1"
        if include_sitemap:
            params["include_sitemap"] = "1"
        if include_paths is not None:
            params["include_paths"] = _join(include_paths)
        if exclude_paths is not None:
            params["exclude_paths"] = _join(exclude_paths)
        if accept_language is not None:
            params["accept_language"] = accept_language
        data = self._request_json("GET", "/crawl", params=params)
        return CrawlReport.from_dict(data)

    def map(
        self,
        url: str,
        *,
        limit: int | None = None,
        include_seed_links: bool = True,
    ) -> MapReport:
        """List the URLs of a site via robots sitemaps and seed links.

        ``include_seed_links=False`` (v0.50+) disables the seed-page link
        fallback; by default it is left to the server.
        """
        params: dict[str, Any] = {"url": url}
        if limit is not None:
            params["limit"] = int(limit)
        if not include_seed_links:
            params["include_seed_links"] = "0"
        data = self._request_json("GET", "/map", params=params)
        return MapReport.from_dict(data)

    def extract(
        self,
        url: str,
        *,
        limit: int | None = None,
        accept_language: str | None = None,
    ) -> ExtractReport:
        """Extract structured records (JSON-LD, tables, definition lists)."""
        params: dict[str, Any] = {"url": url}
        if limit is not None:
            params["limit"] = int(limit)
        if accept_language is not None:
            params["accept_language"] = accept_language
        data = self._request_json("GET", "/extract", params=params)
        return ExtractReport.from_dict(data)

    @staticmethod
    def _research_payload(
        *,
        max_queries: int | None,
        max_sources: int | None,
        depth: int | None,
        timeout_secs: int | None,
        max_requests: int | None,
        max_tokens: int | None,
        tokenizer: str | None,
        queries: Iterable[str] | None,
    ) -> dict[str, Any]:
        """Collect the set research options; unset options are omitted."""
        payload: dict[str, Any] = {}
        if max_queries is not None:
            payload["max_queries"] = int(max_queries)
        if max_sources is not None:
            payload["max_sources"] = int(max_sources)
        if depth is not None:
            payload["depth"] = int(depth)
        if timeout_secs is not None:
            payload["timeout_secs"] = int(timeout_secs)
        if max_requests is not None:
            payload["max_requests"] = int(max_requests)
        if max_tokens is not None:
            payload["max_tokens"] = int(max_tokens)
        if tokenizer is not None:
            payload["tokenizer"] = tokenizer
        if queries is not None:
            payload["queries"] = [str(query) for query in queries]
        return payload

    @staticmethod
    def _research_uses_post(payload: Mapping[str, Any]) -> bool:
        # POST /research ships in v0.50+; GET only covers max_queries and
        # max_sources (plus the tolerated tokenizer/max_tokens pass-through).
        return any(
            key in payload for key in ("depth", "timeout_secs", "max_requests", "queries")
        )

    def research(
        self,
        q: str,
        *,
        max_queries: int | None = None,
        max_sources: int | None = None,
        depth: int | None = None,
        timeout_secs: int | None = None,
        max_requests: int | None = None,
        max_tokens: int | None = None,
        tokenizer: str | None = None,
        queries: Iterable[str] | None = None,
    ) -> ResearchReport:
        """Deep research: plan sub-queries, search, fetch, synthesise.

        The v0.50+ options (``depth``, ``timeout_secs``, ``max_requests``,
        ``queries``) switch the request to ``POST /research``.
        """
        payload = self._research_payload(
            max_queries=max_queries,
            max_sources=max_sources,
            depth=depth,
            timeout_secs=timeout_secs,
            max_requests=max_requests,
            max_tokens=max_tokens,
            tokenizer=tokenizer,
            queries=queries,
        )
        if self._research_uses_post(payload):
            data = self._request_json("POST", "/research", json_body={"question": q, **payload})
        else:
            data = self._request_json("GET", "/research", params={"q": q, **payload})
        return ResearchReport.from_dict(data)

    def research_stream(
        self,
        q: str,
        *,
        max_queries: int | None = None,
        max_sources: int | None = None,
        depth: int | None = None,
        timeout_secs: int | None = None,
        max_requests: int | None = None,
        max_tokens: int | None = None,
        tokenizer: str | None = None,
        queries: Iterable[str] | None = None,
    ) -> Iterator[dict[str, Any]]:
        """Like ``research`` but consumes the run as an SSE stream.

        Yields one ``{"event": ..., "data": ...}`` dict per frame with the
        ``data`` payload decoded from JSON when possible. A server without SSE
        support (current releases) answers with plain JSON; that answer is
        surfaced as a single ``done`` event.
        """
        payload = self._research_payload(
            max_queries=max_queries,
            max_sources=max_sources,
            depth=depth,
            timeout_secs=timeout_secs,
            max_requests=max_requests,
            max_tokens=max_tokens,
            tokenizer=tokenizer,
            queries=queries,
        )
        if self._research_uses_post(payload):
            response = self._open_stream("POST", "/research", json_body={"question": q, **payload})
        else:
            response = self._open_stream("GET", "/research", params={"q": q, **payload})
        with response:
            content_type = response.headers.get_content_type() if response.headers else ""
            if content_type == "application/json":
                body = response.read().decode("utf-8", errors="replace")
                yield {"event": "done", "data": json.loads(body)}
                return
            yield from _parse_sse(response)
