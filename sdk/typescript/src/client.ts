/**
 * Zero-dependency TypeScript client for the RustXNG HTTP API.
 *
 * Uses the native `fetch` of Node >= 20 with `AbortSignal` cancellation and
 * consumes the SSE research stream across chunk boundaries. Redirects are
 * refused by default; when `followRedirects` is enabled, credentials are
 * never forwarded on cross-origin hops. Optional parameters of the upcoming
 * v0.50/v0.60/v0.70 revisions (`explain`, `mode`, `tokenizer`, `max_tokens`,
 * `include_evidence`, `POST /research`) are forwarded only when set, so the
 * client works against current and future servers alike.
 */

import type {
  ClientOptions,
  CrawlOptions,
  CrawlReport,
  ExtractOptions,
  ExtractReport,
  MapOptions,
  MapReport,
  Readiness,
  RequestOptions,
  ResearchEvent,
  ResearchOptions,
  ResearchReport,
  ScrapeBatchOptions,
  ScrapeBatchReport,
  ScrapeOptions,
  ScrapeResult,
  SearchOptions,
  SearchResponse,
} from "./types.js";

export const DEFAULT_BASE_URL = "http://127.0.0.1:29483";
export const DEFAULT_TIMEOUT_MS = 30_000;

// Bounds that keep a hostile or broken SSE stream from growing client memory
// without limit: one line and one pending frame event.
export const MAX_SSE_LINE_CHARS = 1_000_000;
export const MAX_SSE_EVENT_CHARS = 4_000_000;
const MAX_REDIRECTS = 10;

// Header names containing any of these markers are credentials; they must
// never leave the origin the caller pointed the client at.
const SENSITIVE_HEADER_MARKERS = [
  "authorization",
  "auth",
  "token",
  "api-key",
  "cookie",
  "secret",
  "session",
] as const;

function isSensitiveHeader(name: string): boolean {
  const lowered = name.toLowerCase();
  return SENSITIVE_HEADER_MARKERS.some((marker) => lowered.includes(marker));
}

function sameOrigin(first: string, second: string): boolean {
  return new URL(first).origin === new URL(second).origin;
}

function isRedirectStatus(status: number): boolean {
  return status === 301 || status === 302 || status === 303 || status === 307 || status === 308;
}

export class RustXNGError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RustXNGError";
  }
}

export class RustXNGHttpError extends RustXNGError {
  /** Raw HTTP status code. */
  readonly status: number;
  /** Human-readable reason: the JSON `error` field when the body is JSON. */
  readonly reason: string;
  /** Raw response body, kept for `error_kind` inspection. */
  readonly body: string;
  /** `Retry-After` header of 429/503 responses, when the server sent one. */
  readonly retryAfter: string | null;

  constructor(status: number, reason: string, body: string, retryAfter: string | null = null) {
    super(`HTTP ${status}: ${reason}`);
    this.name = "RustXNGHttpError";
    this.status = status;
    this.reason = reason;
    this.body = body;
    this.retryAfter = retryAfter;
  }
}

export class RustXNGTimeoutError extends RustXNGError {
  readonly timeoutMs: number;

  constructor(timeoutMs: number) {
    super(`request timed out after ${timeoutMs}ms`);
    this.name = "RustXNGTimeoutError";
    this.timeoutMs = timeoutMs;
  }
}

function joinList(value: string | string[] | undefined): string | undefined {
  return Array.isArray(value) ? value.join(",") : value;
}

/** Fields that exist only on `POST /research` (v0.50+). */
const RESEARCH_POST_KEYS = ["depth", "timeout_secs", "max_requests", "queries"] as const;

function researchPayload(options: ResearchOptions): Record<string, string | number | string[]> {
  const payload: Record<string, string | number | string[]> = {};
  if (options.max_queries !== undefined) payload.max_queries = options.max_queries;
  if (options.max_sources !== undefined) payload.max_sources = options.max_sources;
  if (options.depth !== undefined) payload.depth = options.depth;
  if (options.timeout_secs !== undefined) payload.timeout_secs = options.timeout_secs;
  if (options.max_requests !== undefined) payload.max_requests = options.max_requests;
  if (options.max_tokens !== undefined) payload.max_tokens = options.max_tokens;
  if (options.tokenizer !== undefined) payload.tokenizer = options.tokenizer;
  if (options.queries !== undefined) payload.queries = options.queries;
  return payload;
}

function researchUsesPost(payload: Record<string, string | number | string[]>): boolean {
  return RESEARCH_POST_KEYS.some((key) => key in payload);
}

/**
 * Parse an SSE body into `ResearchEvent` frames.
 *
 * Lines may end with any of the SSE terminators (`\r\n`, `\n`, `\r`);
 * frames are delimited by blank lines, so payloads split across network
 * chunks or across multiple `data:` lines are reassembled before parsing.
 * `event:`/`data:` state resets on every blank line, but a frame is only
 * dispatched when it collected at least one `data:` line (a lone `event:`
 * line carries no payload). `data` holds the decoded JSON value when the
 * payload parses, otherwise the raw string. Line and frame sizes are
 * bounded so a broken stream cannot grow client memory without limit.
 */
async function* parseSse(
  body: ReadableStream<Uint8Array>,
): AsyncGenerator<ResearchEvent, void, unknown> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  let eventName: string | undefined;
  const dataLines: string[] = [];
  let eventChars = 0;

  const dispatch = (): ResearchEvent | undefined => {
    if (dataLines.length === 0) {
      // A blank line with no data: resets the pending event name.
      eventName = undefined;
      return undefined;
    }
    const payload = dataLines.join("\n");
    dataLines.length = 0;
    eventChars = 0;
    const name = eventName ?? "message";
    eventName = undefined;
    let data: unknown = payload;
    try {
      data = JSON.parse(payload);
    } catch {
      // Non-JSON payloads stay raw strings.
    }
    return { event: name, data };
  };

  const processLine = (line: string): ResearchEvent | undefined => {
    if (line === "") return dispatch();
    if (line.startsWith(":")) return undefined; // comment / keepalive
    if (line.startsWith("event:")) {
      eventName = line.slice("event:".length).trim();
      return undefined;
    }
    if (line.startsWith("data:")) {
      let payload = line.slice("data:".length);
      // The spec strips exactly one leading space after the colon.
      if (payload.startsWith(" ")) payload = payload.slice(1);
      eventChars += payload.length + 1;
      if (eventChars > MAX_SSE_EVENT_CHARS) {
        throw new RustXNGError(`SSE event exceeds ${MAX_SSE_EVENT_CHARS} characters`);
      }
      dataLines.push(payload);
    }
    // `id:` and `retry:` carry nothing useful for a research stream.
    return undefined;
  };

  /** The next complete line, or null when none arrived yet. A trailing `\r`
   * is held back so `\r\n` is never read as two line breaks. */
  const takeLine = (): string | null => {
    const cr = buffer.indexOf("\r");
    const lf = buffer.indexOf("\n");
    if (cr === -1 && lf === -1) {
      if (buffer.length > MAX_SSE_LINE_CHARS) {
        throw new RustXNGError(`SSE line exceeds ${MAX_SSE_LINE_CHARS} characters`);
      }
      return null;
    }
    if (cr === -1 || (lf !== -1 && lf < cr)) {
      const line = buffer.slice(0, lf);
      buffer = buffer.slice(lf + 1);
      return line;
    }
    if (cr === buffer.length - 1) return null; // may join a `\n` in the next chunk
    const line = buffer.slice(0, cr);
    buffer = buffer.slice(buffer.charCodeAt(cr + 1) === 10 ? cr + 2 : cr + 1);
    return line;
  };

  try {
    let chunk = await reader.read();
    while (!chunk.done) {
      buffer += decoder.decode(chunk.value, { stream: true });
      for (let line = takeLine(); line !== null; line = takeLine()) {
        if (line.length > MAX_SSE_LINE_CHARS) {
          throw new RustXNGError(`SSE line exceeds ${MAX_SSE_LINE_CHARS} characters`);
        }
        const frame = processLine(line);
        if (frame !== undefined) yield frame;
      }
      chunk = await reader.read();
    }
    buffer += decoder.decode();
    if (buffer.length > 0) {
      // The stream may end mid-line: a trailing `\r` still terminates it.
      const frame = processLine(buffer.replace(/\r$/, ""));
      if (frame !== undefined) yield frame;
    }
    const final = dispatch();
    if (final !== undefined) yield final;
  } finally {
    reader.releaseLock();
  }
}

export class RustXNGClient {
  readonly baseUrl: string;
  readonly timeoutMs: number;
  private readonly defaultHeaders: Record<string, string>;
  private readonly followRedirects: boolean;

  constructor(options: ClientOptions = {}) {
    const baseUrl = options.baseUrl ?? DEFAULT_BASE_URL;
    if (baseUrl.includes("?") || baseUrl.includes("#")) {
      // A stray query or fragment would be silently appended to every
      // endpoint path, corrupting every request.
      throw new RustXNGError("baseUrl must not contain a query string or fragment");
    }
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS;
    this.defaultHeaders = { ...(options.headers ?? {}) };
    // Redirects are refused by default: an automatic hop could hand the
    // caller's credentials to whatever the server points at.
    this.followRedirects = options.followRedirects ?? false;
  }

  // -- HTTP plumbing ------------------------------------------------------

  private buildUrl(path: string, params?: Record<string, string | number | undefined>): string {
    const url = new URL(`${this.baseUrl}${path}`);
    if (params !== undefined) {
      for (const [key, value] of Object.entries(params)) {
        if (value !== undefined) url.searchParams.set(key, String(value));
      }
    }
    return url.toString();
  }

  /**
   * Perform one request and resolve on response headers. `timeoutMs` bounds
   * the wait for headers; an SSE response body may outlive it on purpose.
   * A caller `signal` abort propagates unchanged; an internal timeout
   * becomes `RustXNGTimeoutError`.
   *
   * Redirects are handled manually: by default a 3xx answer is surfaced as
   * `RustXNGHttpError`. With `followRedirects` enabled, hops are followed up
   * to a bound, and credential-bearing headers are dropped on cross-origin
   * hops so they never leave the configured origin.
   */
  private async request(
    path: string,
    init: {
      method?: string;
      params?: Record<string, string | number | undefined>;
      jsonBody?: unknown;
      headers?: Record<string, string>;
      signal?: AbortSignal;
      timeoutMs?: number;
    } = {},
  ): Promise<Response> {
    const method = init.method ?? "GET";
    const timeoutMs = init.timeoutMs ?? this.timeoutMs;
    // Per-request headers win over client headers, which win over defaults.
    let headers: Record<string, string> = {
      accept: "application/json",
      ...this.defaultHeaders,
      ...init.headers,
    };
    let body: string | undefined;
    if (init.jsonBody !== undefined) {
      body = JSON.stringify(init.jsonBody);
      headers["content-type"] = "application/json";
    }

    const controller = new AbortController();
    const timer = setTimeout(() => {
      controller.abort(new DOMException("request timed out", "TimeoutError"));
    }, timeoutMs);
    const callerSignal = init.signal;
    const forwardAbort = () => controller.abort(callerSignal?.reason);
    if (callerSignal !== undefined) {
      if (callerSignal.aborted) controller.abort(callerSignal.reason);
      else callerSignal.addEventListener("abort", forwardAbort, { once: true });
    }

    try {
      let url = this.buildUrl(path, init.params);
      let requestMethod = method;
      let requestHeaders = headers;
      let requestBody = body;
      let response = await fetch(url, {
        method: requestMethod,
        headers: requestHeaders,
        body: requestBody,
        redirect: "manual",
        signal: controller.signal,
      });
      for (let hops = 0; this.followRedirects && isRedirectStatus(response.status); hops++) {
        const location = response.headers.get("location");
        if (location === null || hops >= MAX_REDIRECTS) {
          await response.body?.cancel();
          throw new RustXNGError(`too many redirects (max ${MAX_REDIRECTS})`);
        }
        const target = new URL(location, url).toString();
        if (!sameOrigin(url, target)) {
          requestHeaders = Object.fromEntries(
            Object.entries(requestHeaders).filter(([name]) => !isSensitiveHeader(name)),
          );
        }
        // 307/308 preserve the method and body; the others become GET.
        if (response.status !== 307 && response.status !== 308) {
          requestMethod = "GET";
          requestBody = undefined;
        }
        url = target;
        response = await fetch(url, {
          method: requestMethod,
          headers: requestHeaders,
          body: requestBody,
          redirect: "manual",
          signal: controller.signal,
        });
      }
      return response;
    } catch (error) {
      if (callerSignal?.aborted) throw error;
      if (error instanceof RustXNGError) throw error;
      const reason = controller.signal.reason;
      const timedOut =
        (error instanceof DOMException && error.name === "TimeoutError") ||
        (reason instanceof DOMException && reason.name === "TimeoutError");
      if (timedOut) throw new RustXNGTimeoutError(timeoutMs);
      const detail = error instanceof Error ? error.message : String(error);
      throw new RustXNGError(`request failed: ${detail}`);
    } finally {
      clearTimeout(timer);
      callerSignal?.removeEventListener("abort", forwardAbort);
    }
  }

  /** Read the body and raise a typed error for a non-2xx response. */
  private async httpError(response: Response): Promise<never> {
    const body = await response.text();
    let reason = body;
    try {
      const parsed: unknown = JSON.parse(body);
      if (
        parsed !== null &&
        typeof parsed === "object" &&
        "error" in parsed &&
        typeof (parsed as { error: unknown }).error === "string"
      ) {
        reason = (parsed as { error: string }).error;
      }
    } catch {
      // Non-JSON body: keep the raw text as the reason.
    }
    throw new RustXNGHttpError(
      response.status,
      reason,
      body,
      response.headers.get("retry-after"),
    );
  }

  private async parseJson<T>(response: Response): Promise<T> {
    if (!response.ok) await this.httpError(response);
    const body = await response.text();
    return (body.length > 0 ? JSON.parse(body) : null) as T;
  }

  // -- Endpoints ----------------------------------------------------------

  /** Liveness probe; the body is always the plain text "OK". */
  async healthz(options: RequestOptions = {}): Promise<string> {
    const response = await this.request("/healthz", options);
    if (!response.ok) await this.httpError(response);
    return (await response.text()).trim();
  }

  /**
   * Searchability check. A 503 is a valid answer (`ready: false` with
   * reasons), not an error: only unexpected statuses and transport problems
   * raise.
   */
  async readyz(options: RequestOptions = {}): Promise<Readiness> {
    const response = await this.request("/readyz", options);
    if (response.status !== 200 && response.status !== 503) {
      // httpError always throws; the parse below only runs for valid answers.
      await this.httpError(response);
    }
    return (await response.json()) as Readiness;
  }

  /** Search the web (SearXNG-compatible JSON). Lists are joined with commas. */
  async search(
    q: string,
    options: SearchOptions = {},
    request: RequestOptions = {},
  ): Promise<SearchResponse> {
    const params: Record<string, string | number | undefined> = {
      q,
      format: "json",
      pageno: options.pageno,
      categories: joinList(options.categories),
      engines: joinList(options.engines),
      language: options.language,
      time_range: options.time_range,
      safesearch: options.safesearch,
      include_raw_content: options.include_raw_content ? "1" : undefined,
      explain: options.explain ? "1" : undefined,
      mode: options.mode,
      include_evidence: options.include_evidence ? "1" : undefined,
      tokenizer: options.tokenizer,
      max_tokens: options.max_tokens,
    };
    const response = await this.request("/search", { ...request, params });
    return this.parseJson<SearchResponse>(response);
  }

  /** Fetch one page and return it in the requested formats. */
  async scrape(
    url: string,
    options: ScrapeOptions = {},
    request: RequestOptions = {},
  ): Promise<ScrapeResult> {
    const params: Record<string, string | number | undefined> = {
      url,
      formats: joinList(options.formats),
      max_chars: options.max_chars,
      accept_language: options.accept_language,
      include_fingerprint: options.include_fingerprint ? "1" : undefined,
      if_modified_since: options.if_modified_since,
      if_none_match: options.if_none_match,
      tokenizer: options.tokenizer,
      max_tokens: options.max_tokens,
    };
    const response = await this.request("/scrape", { ...request, params });
    return this.parseJson<ScrapeResult>(response);
  }

  /**
   * Fetch up to 16 pages in one batch; results come back in request order
   * and one failing URL never fails the batch.
   */
  async scrapeBatch(
    urls: string[],
    options: ScrapeBatchOptions = {},
    request: RequestOptions = {},
  ): Promise<ScrapeBatchReport> {
    const body: Record<string, unknown> = { urls };
    if (options.formats !== undefined) {
      body.formats = Array.isArray(options.formats) ? options.formats : [options.formats];
    }
    if (options.max_chars !== undefined) body.max_chars = options.max_chars;
    if (options.accept_language !== undefined) body.accept_language = options.accept_language;
    if (options.include_fingerprint) body.include_fingerprint = true;
    if (options.if_modified_since !== undefined) body.if_modified_since = options.if_modified_since;
    if (options.if_none_match !== undefined) body.if_none_match = options.if_none_match;
    if (options.tokenizer !== undefined) body.tokenizer = options.tokenizer;
    if (options.max_tokens !== undefined) body.max_tokens = options.max_tokens;
    const response = await this.request("/scrape", { ...request, method: "POST", jsonBody: body });
    return this.parseJson<ScrapeBatchReport>(response);
  }

  /** Crawl one site breadth-first within the same origin. */
  async crawl(
    url: string,
    options: CrawlOptions = {},
    request: RequestOptions = {},
  ): Promise<CrawlReport> {
    const params: Record<string, string | number | undefined> = {
      url,
      limit: options.limit,
      depth: options.depth,
      max_chars: options.max_chars,
      include_links: options.include_links ? "1" : undefined,
      include_records: options.include_records ? "1" : undefined,
      include_sitemap: options.include_sitemap ? "1" : undefined,
      include_paths: joinList(options.include_paths),
      exclude_paths: joinList(options.exclude_paths),
      accept_language: options.accept_language,
    };
    const response = await this.request("/crawl", { ...request, params });
    return this.parseJson<CrawlReport>(response);
  }

  /**
   * List the URLs of a site via robots sitemaps and seed links.
   * `include_seed_links: false` (v0.50+) disables the seed-page link
   * fallback; by default the flag is left to the server.
   */
  async map(
    url: string,
    options: MapOptions = {},
    request: RequestOptions = {},
  ): Promise<MapReport> {
    const params: Record<string, string | number | undefined> = {
      url,
      limit: options.limit,
      include_seed_links: options.include_seed_links === false ? "0" : undefined,
    };
    const response = await this.request("/map", { ...request, params });
    return this.parseJson<MapReport>(response);
  }

  /** Extract structured records (JSON-LD, tables, definition lists). */
  async extract(
    url: string,
    options: ExtractOptions = {},
    request: RequestOptions = {},
  ): Promise<ExtractReport> {
    const params: Record<string, string | number | undefined> = {
      url,
      limit: options.limit,
      accept_language: options.accept_language,
    };
    const response = await this.request("/extract", { ...request, params });
    return this.parseJson<ExtractReport>(response);
  }

  /**
   * Deep research: plan sub-queries, search, fetch, synthesise.
   * The v0.50+ options (`depth`, `timeout_secs`, `max_requests`, `queries`)
   * switch the request to `POST /research`.
   */
  async research(
    q: string,
    options: ResearchOptions = {},
    request: RequestOptions = {},
  ): Promise<ResearchReport> {
    const payload = researchPayload(options);
    let response: Response;
    if (researchUsesPost(payload)) {
      response = await this.request("/research", {
        ...request,
        method: "POST",
        jsonBody: { question: q, ...payload },
      });
    } else {
      // `queries` implies POST above, so the GET query string is safe here.
      response = await this.request("/research", {
        ...request,
        params: { q, ...payload } as Record<string, string | number | undefined>,
      });
    }
    return this.parseJson<ResearchReport>(response);
  }

  /**
   * Like `research` but consumes the run as an SSE stream, yielding one
   * `ResearchEvent` per frame. A server without SSE support (current
   * releases) answers with plain JSON; that answer is surfaced as a single
   * `done` event.
   */
  async *researchStream(
    q: string,
    options: ResearchOptions = {},
    request: RequestOptions = {},
  ): AsyncGenerator<ResearchEvent, void, unknown> {
    const payload = researchPayload(options);
    const init = { ...request, headers: { accept: "text/event-stream" } };
    let response: Response;
    if (researchUsesPost(payload)) {
      response = await this.request("/research", {
        ...init,
        method: "POST",
        jsonBody: { question: q, ...payload },
      });
    } else {
      response = await this.request("/research", {
        ...init,
        params: { q, ...payload } as Record<string, string | number | undefined>,
      });
    }
    if (!response.ok) await this.httpError(response);
    const contentType = response.headers.get("content-type") ?? "";
    if (contentType.includes("application/json")) {
      yield { event: "done", data: await response.json() };
      return;
    }
    if (response.body === null) throw new RustXNGError("research stream has no body");
    yield* parseSse(response.body);
  }
}
