/**
 * Types for the RustXNG HTTP API.
 *
 * Field names match the wire format of `docs/openapi.yaml` exactly. Response
 * objects carry an index signature so unknown fields from newer servers
 * (including the v0.50/v0.60/v0.70 additions) survive without breaking the
 * client.
 */

/** Per-signal ranking contributions (`/search?explain=1`, v0.50+). */
export interface ScoreBreakdown {
  position: number;
  relevance: number;
  agreement: number;
  text_match: number;
  freshness: number;
  spam_penalty: number;
  page_factor: number;
  authority: number;
  language: number;
}

/** An engine the server rests temporarily, with the reason. */
export interface SuspendedEngine {
  engine: string;
  reason: string;
  seconds_remaining: number;
}

export type RawContentStatus =
  | "ok"
  | "not_requested"
  | "too_large"
  | "fetch_failed"
  | "robots_blocked"
  | "extract_failed"
  | "render_failed"
  | "unknown";

/** One web result of `/search?format=json`. */
export interface SearchResult {
  url: string;
  title: string;
  content?: string;
  engine?: string;
  engines?: string[];
  score?: number;
  category?: string;
  /** Present when include_raw_content=1 was requested. */
  raw_content?: string;
  raw_content_status?: RawContentStatus;
  raw_content_error?: string;
  raw_content_truncated?: boolean;
  /** Present when explain=1 was requested (v0.50+). */
  score_breakdown?: ScoreBreakdown;
  [key: string]: unknown;
}

/** SearXNG-compatible JSON answer of `/search?format=json`. */
export interface SearchResponse {
  query?: string;
  number_of_results?: number;
  results: SearchResult[];
  suggestions?: string[];
  unresponsive_engines?: string[][];
  suspended_engines?: SuspendedEngine[];
  [key: string]: unknown;
}

/** One structured record extracted from a page (JSON-LD, table, ...). */
export interface ExtractedRecord {
  id?: string | null;
  fields: Record<string, string>;
  source: "jsonld" | "definition-list" | "table" | "document";
  path: string;
  [key: string]: unknown;
}

export type ScrapeStatus = "ok" | "error" | "not_modified";

/** Answer of `GET /scrape` (also one entry of a batch scrape). */
export interface ScrapeResult {
  url: string;
  status: ScrapeStatus;
  elapsed_ms?: number;
  truncated?: boolean;
  error?: string;
  error_kind?: "robots" | "ssrf" | "timeout" | "upstream" | "redirect" | "body" | "fetch" | "validation";
  retry_after_secs?: number;
  title?: string;
  description?: string;
  canonical?: string;
  image?: string;
  language?: string;
  media_type?: "pdf";
  last_modified?: string;
  etag?: string;
  digest?: string;
  author?: string;
  published?: string;
  modified?: string;
  feeds?: string[];
  robots?: string;
  alternates?: Record<string, string>;
  next?: string;
  prev?: string;
  redirects?: number;
  markdown?: string;
  links?: string[];
  records?: ExtractedRecord[];
  raw?: string;
  fingerprint?: string;
  [key: string]: unknown;
}

/** Answer of `POST /scrape`, results in request order. */
export interface ScrapeBatchReport {
  results: ScrapeResult[];
  elapsed_ms?: number;
  [key: string]: unknown;
}

/** One page visited by `/crawl` (url is the post-redirect URL). */
export interface CrawledPage {
  url: string;
  depth: number;
  status: "ok" | "error";
  truncated?: boolean;
  error?: string;
  error_kind?: "robots" | "ssrf" | "timeout" | "upstream" | "redirect" | "body" | "fetch" | "validation";
  retry_after_secs?: number;
  title?: string;
  description?: string;
  canonical?: string;
  image?: string;
  language?: string;
  media_type?: "pdf";
  last_modified?: string;
  etag?: string;
  digest?: string;
  author?: string;
  published?: string;
  modified?: string;
  feeds?: string[];
  robots?: string;
  alternates?: Record<string, string>;
  next?: string;
  prev?: string;
  redirects?: number;
  markdown?: string;
  links?: string[];
  records?: ExtractedRecord[];
  fingerprint?: string | null;
  elapsed_ms?: number;
  [key: string]: unknown;
}

/** Answer of `GET /crawl`: visited pages plus the run summary. */
export interface CrawlReport {
  seed: string;
  pages: CrawledPage[];
  truncated: boolean;
  elapsed_ms?: number;
  errors?: string[];
  [key: string]: unknown;
}

export type MappedUrlSource = "robots_sitemap" | "sitemap_index" | "seed_links";

/** One URL discovered by `/map`. */
export interface MappedUrl {
  url: string;
  depth: number;
  source: MappedUrlSource;
  lastmod?: string;
  [key: string]: unknown;
}

/** Answer of `GET /map`. */
export interface MapReport {
  seed: string;
  origin: string;
  used_sitemap: boolean;
  truncated: boolean;
  urls: MappedUrl[];
  errors: string[];
  elapsed_ms?: number;
  [key: string]: unknown;
}

/** Answer of `GET /extract`. */
export interface ExtractReport {
  url: string;
  records: ExtractedRecord[];
  truncated: boolean;
  elapsed_ms?: number;
  [key: string]: unknown;
}

/** One source gathered during a `/research` run. */
export interface ResearchSource {
  url: string;
  title: string;
  content: string;
  query: string;
  [key: string]: unknown;
}

/** The raw evidence of a research run, usable without an LLM report. */
export interface EvidenceBundle {
  question: string;
  queries: string[];
  sources: ResearchSource[];
  [key: string]: unknown;
}

/** Answer of `GET|POST /research`: evidence bundle plus optional report. */
export interface ResearchReport extends EvidenceBundle {
  report: string | null;
  llm_used: boolean;
  elapsed_ms?: number;
  [key: string]: unknown;
}

/** Answer of `GET /readyz` (200 = ready, 503 = not searchable). */
export interface Readiness {
  ready: boolean;
  engines: number;
  local_index: boolean;
  reasons: string[];
  [key: string]: unknown;
}

/** `GET /healthz` always answers with this literal plain-text body. */
export type Health = "OK";

/**
 * One parsed SSE frame of a research stream. `data` is the decoded JSON value
 * when the payload parses, otherwise the raw string. Current server events:
 * `query`, `source`, `report`, `done`, `error`; the default event name per the
 * SSE specification is `message`.
 */
export interface ResearchEvent {
  event: string;
  data: unknown;
}

/** Constructor options for `RustXNGClient`. */
export interface ClientOptions {
  baseUrl?: string;
  /** Bound on time until response headers arrive (default 30s). */
  timeoutMs?: number;
  /** Default headers merged into every request (e.g. an MCP bearer token). */
  headers?: Record<string, string>;
  /**
   * Follow 3xx redirects (default: false, a redirect raises
   * `RustXNGHttpError`). When enabled, credential-bearing headers
   * (Authorization, tokens, cookies, ...) are dropped on cross-origin hops.
   */
  followRedirects?: boolean;
}

/** Per-call options shared by every endpoint method. */
export interface RequestOptions {
  /** Cancels the request; the fetch abort error propagates unchanged. */
  signal?: AbortSignal;
  timeoutMs?: number;
}

/** Query parameters of `search()`. */
export interface SearchOptions {
  categories?: string | string[];
  engines?: string | string[];
  language?: string;
  pageno?: number;
  time_range?: string;
  safesearch?: number;
  /** v0.50+: attach a ScoreBreakdown to each result. */
  explain?: boolean;
  /** v0.50+: ranking/answering mode hint. */
  mode?: string;
  /** v0.50+: attach an evidence bundle. */
  include_evidence?: boolean;
  /** v0.60+: tokenizer name for payload budgeting. */
  tokenizer?: string;
  /** v0.60+: payload token budget. */
  max_tokens?: number;
  include_raw_content?: boolean;
}

/** Query parameters of `scrape()`. */
export interface ScrapeOptions {
  formats?: string | string[];
  max_chars?: number;
  accept_language?: string;
  include_fingerprint?: boolean;
  if_modified_since?: string;
  if_none_match?: string;
  tokenizer?: string;
  max_tokens?: number;
}

/** Body fields of `scrapeBatch()` (urls are passed positionally). */
export interface ScrapeBatchOptions extends ScrapeOptions {}

/** Query parameters of `crawl()`. */
export interface CrawlOptions {
  limit?: number;
  depth?: number;
  max_chars?: number;
  include_links?: boolean;
  include_records?: boolean;
  include_sitemap?: boolean;
  include_paths?: string | string[];
  exclude_paths?: string | string[];
  accept_language?: string;
}

/** Query parameters of `map()`. */
export interface MapOptions {
  limit?: number;
  /** v0.50+: disable the seed-page link fallback (server default: on). */
  include_seed_links?: boolean;
}

/** Query parameters of `extract()`. */
export interface ExtractOptions {
  limit?: number;
  accept_language?: string;
}

/** Parameters of `research()` and `researchStream()`. */
export interface ResearchOptions {
  max_queries?: number;
  max_sources?: number;
  /** v0.50+ options switch the request to `POST /research`. */
  depth?: number;
  timeout_secs?: number;
  max_requests?: number;
  max_tokens?: number;
  tokenizer?: string;
  queries?: string[];
}
