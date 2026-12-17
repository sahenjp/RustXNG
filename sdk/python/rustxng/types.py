"""Dataclass models for RustXNG API responses.

Every ``from_dict`` keeps the fields documented in ``docs/openapi.yaml`` and
parks unknown keys in ``extra``, so responses from newer servers (including the
v0.50/v0.60/v0.70 additions such as ``score_breakdown`` and ``evidence``) never
break the parser. Nested objects are parsed recursively into their models.
"""

from __future__ import annotations

import dataclasses
from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any, Self


def _split(cls: type, data: Mapping[str, Any]) -> tuple[dict[str, Any], dict[str, Any]]:
    """Split a payload into known constructor kwargs and unknown leftovers.

    The internal ``extra`` parking field is excluded from the recognized
    wire-field set, so a server field literally named ``"extra"`` survives
    in ``extra`` instead of being mistaken for the parking field itself.
    """
    names = {f.name for f in dataclasses.fields(cls)} - {"extra"}
    known = {key: value for key, value in data.items() if key in names}
    extra = {key: value for key, value in data.items() if key not in names}
    return known, extra


def _build(cls: type, data: Mapping[str, Any]) -> Any:
    known, extra = _split(cls, data)
    return cls(**known, extra=extra)


@dataclass
class ScoreBreakdown:
    """Per-signal ranking contributions of one result.

    Returned by ``/search?explain=1`` (v0.50+); the server-side total is
    ``(position + relevance + agreement + text_match + freshness
    - spam_penalty) * page_factor + authority + language``.
    """

    position: float = 0.0
    relevance: float = 0.0
    agreement: float = 0.0
    text_match: float = 0.0
    freshness: float = 0.0
    spam_penalty: float = 0.0
    page_factor: float = 0.0
    authority: float = 0.0
    language: float = 0.0
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)


@dataclass
class SuspendedEngine:
    """An engine temporarily rested by the server, with the reason."""

    engine: str = ""
    reason: str = ""
    seconds_remaining: int = 0
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)


@dataclass
class SearchResult:
    """One web result of ``/search?format=json``."""

    url: str = ""
    title: str = ""
    content: str | None = None
    engine: str | None = None
    engines: list[str] = field(default_factory=list)
    score: float | None = None
    category: str | None = None
    # Present when include_raw_content=1 was requested.
    raw_content: str | None = None
    raw_content_status: str | None = None
    raw_content_error: str | None = None
    raw_content_truncated: bool | None = None
    # Present when explain=1 was requested (v0.50+).
    score_breakdown: ScoreBreakdown | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        breakdown = known.get("score_breakdown")
        if isinstance(breakdown, Mapping):
            known["score_breakdown"] = ScoreBreakdown.from_dict(breakdown)
        return cls(**known, extra=extra)


@dataclass
class SearchResponse:
    """SearXNG-compatible JSON answer of ``/search?format=json``."""

    query: str | None = None
    number_of_results: int | None = None
    results: list[SearchResult] = field(default_factory=list)
    suggestions: list[str] = field(default_factory=list)
    unresponsive_engines: list[list[str]] = field(default_factory=list)
    suspended_engines: list[SuspendedEngine] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["results"] = [SearchResult.from_dict(item) for item in known.get("results", [])]
        known["suspended_engines"] = [
            SuspendedEngine.from_dict(item) for item in known.get("suspended_engines", [])
        ]
        return cls(**known, extra=extra)


@dataclass
class Record:
    """One structured record extracted from a page (JSON-LD, table, ...)."""

    id: str | None = None
    fields: dict[str, str] = field(default_factory=dict)
    source: str = ""
    path: str = ""
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)


@dataclass
class ScrapeResult:
    """Answer of ``GET /scrape`` (also one entry of a batch scrape)."""

    url: str = ""
    status: str = "ok"
    elapsed_ms: int | None = None
    truncated: bool | None = None
    error: str | None = None
    error_kind: str | None = None
    retry_after_secs: int | None = None
    title: str | None = None
    description: str | None = None
    canonical: str | None = None
    image: str | None = None
    language: str | None = None
    media_type: str | None = None
    last_modified: str | None = None
    etag: str | None = None
    digest: str | None = None
    author: str | None = None
    published: str | None = None
    modified: str | None = None
    feeds: list[str] = field(default_factory=list)
    robots: str | None = None
    alternates: dict[str, str] = field(default_factory=dict)
    next: str | None = None
    prev: str | None = None
    redirects: int | None = None
    markdown: str | None = None
    links: list[str] = field(default_factory=list)
    records: list[Record] = field(default_factory=list)
    raw: str | None = None
    fingerprint: str | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["records"] = [Record.from_dict(item) for item in known.get("records", [])]
        return cls(**known, extra=extra)


@dataclass
class ScrapeBatchReport:
    """Answer of ``POST /scrape``, results in request order."""

    results: list[ScrapeResult] = field(default_factory=list)
    elapsed_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["results"] = [ScrapeResult.from_dict(item) for item in known.get("results", [])]
        return cls(**known, extra=extra)


@dataclass
class CrawledPage:
    """One page visited by ``/crawl`` (url is the post-redirect URL)."""

    url: str = ""
    depth: int = 0
    status: str = "ok"
    truncated: bool | None = None
    error: str | None = None
    error_kind: str | None = None
    retry_after_secs: int | None = None
    title: str | None = None
    description: str | None = None
    canonical: str | None = None
    image: str | None = None
    language: str | None = None
    media_type: str | None = None
    last_modified: str | None = None
    etag: str | None = None
    digest: str | None = None
    author: str | None = None
    published: str | None = None
    modified: str | None = None
    feeds: list[str] = field(default_factory=list)
    robots: str | None = None
    alternates: dict[str, str] = field(default_factory=dict)
    next: str | None = None
    prev: str | None = None
    redirects: int | None = None
    markdown: str | None = None
    links: list[str] = field(default_factory=list)
    records: list[Record] = field(default_factory=list)
    fingerprint: str | None = None
    elapsed_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["records"] = [Record.from_dict(item) for item in known.get("records", [])]
        return cls(**known, extra=extra)


@dataclass
class CrawlReport:
    """Answer of ``GET /crawl``: visited pages plus the run summary."""

    seed: str = ""
    pages: list[CrawledPage] = field(default_factory=list)
    truncated: bool | None = None
    elapsed_ms: int | None = None
    errors: list[str] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["pages"] = [CrawledPage.from_dict(item) for item in known.get("pages", [])]
        return cls(**known, extra=extra)


@dataclass
class MappedUrl:
    """One URL discovered by ``/map``."""

    url: str = ""
    depth: int = 0
    source: str = ""
    lastmod: str | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)


@dataclass
class MapReport:
    """Answer of ``GET /map``."""

    seed: str = ""
    origin: str = ""
    used_sitemap: bool | None = None
    truncated: bool | None = None
    urls: list[MappedUrl] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    elapsed_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["urls"] = [MappedUrl.from_dict(item) for item in known.get("urls", [])]
        return cls(**known, extra=extra)


@dataclass
class ExtractReport:
    """Answer of ``GET /extract``."""

    url: str = ""
    records: list[Record] = field(default_factory=list)
    truncated: bool | None = None
    elapsed_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["records"] = [Record.from_dict(item) for item in known.get("records", [])]
        return cls(**known, extra=extra)


@dataclass
class ResearchSource:
    """One source gathered during a ``/research`` run."""

    url: str = ""
    title: str = ""
    content: str = ""
    query: str = ""
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)


@dataclass
class EvidenceBundle:
    """The raw evidence of a research run, usable without an LLM report."""

    question: str = ""
    queries: list[str] = field(default_factory=list)
    sources: list[ResearchSource] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["sources"] = [ResearchSource.from_dict(item) for item in known.get("sources", [])]
        return cls(**known, extra=extra)


@dataclass
class ResearchReport:
    """Answer of ``GET|POST /research``: evidence bundle plus optional report."""

    question: str = ""
    queries: list[str] = field(default_factory=list)
    sources: list[ResearchSource] = field(default_factory=list)
    report: str | None = None
    llm_used: bool = False
    elapsed_ms: int | None = None
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        known, extra = _split(cls, data)
        known["sources"] = [ResearchSource.from_dict(item) for item in known.get("sources", [])]
        return cls(**known, extra=extra)


@dataclass
class Readiness:
    """Answer of ``GET /readyz`` (200 = ready, 503 = not searchable)."""

    ready: bool = False
    engines: int = 0
    local_index: bool = False
    reasons: list[str] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Self:
        return _build(cls, data)
