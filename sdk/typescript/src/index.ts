/**
 * RustXNG TypeScript SDK: a zero-dependency client for the RustXNG HTTP API.
 */

export {
  DEFAULT_BASE_URL,
  DEFAULT_TIMEOUT_MS,
  MAX_SSE_EVENT_CHARS,
  MAX_SSE_LINE_CHARS,
  RustXNGClient,
  RustXNGError,
  RustXNGHttpError,
  RustXNGTimeoutError,
} from "./client.js";

export type {
  ClientOptions,
  CrawlOptions,
  CrawlReport,
  CrawledPage,
  EvidenceBundle,
  ExtractOptions,
  ExtractReport,
  ExtractedRecord,
  Health,
  MapOptions,
  MapReport,
  MappedUrl,
  RawContentStatus,
  Readiness,
  RequestOptions,
  ResearchEvent,
  ResearchOptions,
  ResearchReport,
  ResearchSource,
  ScrapeBatchOptions,
  ScrapeBatchReport,
  ScrapeOptions,
  ScrapeResult,
  ScrapeStatus,
  ScoreBreakdown,
  SearchOptions,
  SearchResponse,
  SearchResult,
  SuspendedEngine,
} from "./types.js";
