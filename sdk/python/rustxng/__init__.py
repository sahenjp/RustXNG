"""RustXNG Python SDK: a zero-dependency client for the RustXNG HTTP API."""

from .client import (
    DEFAULT_BASE_URL,
    DEFAULT_TIMEOUT,
    RustXNGClient,
    RustXNGError,
    RustXNGHTTPError,
    RustXNGTimeoutError,
)
from .types import (
    CrawledPage,
    CrawlReport,
    EvidenceBundle,
    ExtractReport,
    MapReport,
    MappedUrl,
    Readiness,
    Record,
    ResearchReport,
    ResearchSource,
    ScoreBreakdown,
    ScrapeBatchReport,
    ScrapeResult,
    SearchResponse,
    SearchResult,
    SuspendedEngine,
)

__version__ = "0.70.0"

__all__ = [
    "DEFAULT_BASE_URL",
    "DEFAULT_TIMEOUT",
    "CrawledPage",
    "CrawlReport",
    "EvidenceBundle",
    "ExtractReport",
    "MapReport",
    "MappedUrl",
    "Readiness",
    "Record",
    "ResearchReport",
    "ResearchSource",
    "RustXNGClient",
    "RustXNGError",
    "RustXNGHTTPError",
    "RustXNGTimeoutError",
    "ScoreBreakdown",
    "ScrapeBatchReport",
    "ScrapeResult",
    "SearchResponse",
    "SearchResult",
    "SuspendedEngine",
]
