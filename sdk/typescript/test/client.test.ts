/**
 * End-to-end client tests against a canned RustXNG server.
 *
 * A single `node:http` server on 127.0.0.1:0 implements every JSON endpoint.
 * Behavior branches on magic request values (`q=invalid` answers 400,
 * `q=deadline` answers 504, ...) so one server covers all methods, parameter
 * encodings, error statuses, cancellation and the SSE stream.
 */

import test from "node:test";
import assert from "node:assert/strict";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import {
  MAX_SSE_EVENT_CHARS,
  MAX_SSE_LINE_CHARS,
  RustXNGClient,
  RustXNGError,
  RustXNGHttpError,
  RustXNGTimeoutError,
} from "../dist/index.js";

const SEARCH_RESPONSE = {
  query: "rust web framework",
  number_of_results: 2,
  results: [
    {
      url: "https://example.com/axum",
      title: "Axum",
      content: "Ergonomic web framework",
      engine: "duckduckgo",
      engines: ["duckduckgo"],
      score: 4.5,
      category: "it",
      publisher: "unknown-field",
    },
    {
      url: "https://example.com/actix",
      title: "Actix Web",
      content: "Actor-based framework",
      engine: "wikipedia",
      engines: ["wikipedia"],
      score: 3.1,
      category: "it",
      score_breakdown: {
        position: 1.0,
        relevance: 2.0,
        agreement: 0.5,
        text_match: 1.0,
        freshness: 0.2,
        spam_penalty: 0.0,
        page_factor: 0.5,
        authority: 0.1,
        language: 0.0,
      },
    },
  ],
  suggestions: ["axum vs actix"],
  unresponsive_engines: [["google", "timeout"]],
  suspended_engines: [{ engine: "bing", reason: "rate limited", seconds_remaining: 30 }],
  answers: [],
};

const SCRAPE_RESPONSE = {
  url: "https://example.com/docs",
  status: "ok",
  elapsed_ms: 123,
  truncated: false,
  title: "Docs",
  description: "The guide",
  canonical: "https://example.com/docs",
  image: "https://example.com/og.png",
  language: "en",
  last_modified: "Wed, 01 Jan 2025 00:00:00 GMT",
  etag: '"abc123"',
  digest: `sha256:${"0".repeat(64)}`,
  author: "Example Author",
  published: "2025-01-01T00:00:00Z",
  modified: "2025-02-01T00:00:00Z",
  feeds: ["https://example.com/feed.xml"],
  robots: "noindex",
  alternates: { fr: "https://example.com/fr/docs" },
  next: "https://example.com/docs?page=2",
  redirects: 1,
  markdown: "# Docs\n\nHello",
  links: ["https://example.com/"],
  records: [{ id: "#main", fields: { name: "Docs" }, source: "jsonld", path: "script[0]" }],
  raw: "<html>...</html>",
  fingerprint: "0123456789abcdef",
};

const SCRAPE_BATCH_RESPONSE = {
  results: [
    SCRAPE_RESPONSE,
    {
      url: "https://example.com/missing",
      status: "error",
      error: "upstream returned 500",
      error_kind: "upstream",
      truncated: false,
      elapsed_ms: 5,
    },
  ],
  elapsed_ms: 250,
};

const CRAWL_RESPONSE = {
  seed: "https://example.com/",
  pages: [
    {
      url: "https://example.com/",
      depth: 0,
      status: "ok",
      truncated: false,
      title: "Home",
      markdown: "# Home",
      fingerprint: "ffffffffffffffff",
      links: ["https://example.com/about"],
      records: [{ fields: { site: "Example" }, source: "document", path: "body" }],
      elapsed_ms: 10,
      language: "en",
    },
  ],
  truncated: true,
  elapsed_ms: 500,
  errors: ["https://example.com/x: timeout"],
};

const MAP_RESPONSE = {
  seed: "https://example.com/",
  origin: "https://example.com",
  used_sitemap: true,
  truncated: false,
  urls: [
    { url: "https://example.com/a", depth: 1, source: "robots_sitemap", lastmod: "2025-01-01" },
  ],
  errors: [],
  elapsed_ms: 42,
};

const EXTRACT_RESPONSE = {
  url: "https://example.com/product",
  records: [
    {
      id: "#product",
      fields: { name: "Widget", "offers.price": "1200" },
      source: "jsonld",
      path: "script[0].@graph[0]",
    },
  ],
  truncated: false,
  elapsed_ms: 7,
};

const RESEARCH_RESPONSE = {
  question: "rust async runtimes",
  queries: ["rust async runtime", "tokio vs async-std"],
  sources: [
    {
      url: "https://example.com/tokio",
      title: "Tokio",
      content: "An async runtime",
      query: "rust async runtime",
    },
  ],
  report: "Summary [1]",
  llm_used: true,
  elapsed_ms: 1500,
};

const SSE_FRAMES = [
  'event: query\ndata: {"query": "rust async runtime"}\n\n',
  ": keepalive comment line\n\n",
  'event: source\ndata: {"url": "https://example.com/tokio", "title": "Tokio",\n',
  'data:  "content": "An async runtime", "query": "rust async runtime"}\n\n',
  "data: plain-text-not-json\n\n",
  'event: report\ndata: {"report": "Summary [1]"}\n\n',
  `event: done\ndata: ${JSON.stringify(RESEARCH_RESPONSE)}\n\n`,
];

// Written with pauses to exercise the parser across chunk boundaries.
const SSE_CHUNKED_WRITES = [
  "event: query\nda",
  'ta: {"que',
  'ry": "chunked"}\n',
  "\n",
  "event: done\ndata: {}\n",
  "\n",
];

// CRLF frames plus an event: line with no data: line: the lonely event must
// reset without dispatching an extra empty frame.
const SSE_CRLF_FRAMES =
  'event: query\r\ndata: {"query": "crlf"}\r\n\r\n' +
  "event: lonely\r\n\r\n" +
  "data: plain-crlf\r\n\r\n" +
  'event: done\r\ndata: {"ok": 1}\r\n\r\n';

// The same frames with bare CR terminators only.
const SSE_CR_FRAMES =
  'event: query\rdata: {"query": "cr-only"}\r\r' +
  "data: plain-cr\r\r" +
  "event: done\rdata: {}\r\r";

const SSE_HUGE_LINE = `data: ${"x".repeat(MAX_SSE_LINE_CHARS + 10)}\n\n`;
// Eight sub-limit lines with no blank line: the pending event crosses the cap.
const SSE_HUGE_EVENT = `data: ${"y".repeat(600_000)}\n`.repeat(8);

interface RecordedRequest {
  method: string;
  url: string;
  headers: Record<string, string | string[] | undefined>;
  body?: string;
}

const requests: RecordedRequest[] = [];
const crossRequests: RecordedRequest[] = [];
let readyzStatus = 200;
let server: Server;
let crossServer: Server;
let baseUrl: string;
let crossBaseUrl: string;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function lastRequest(): RecordedRequest {
  assert.ok(requests.length > 0, "no request was recorded");
  return requests[requests.length - 1];
}

function lastQuery(): URLSearchParams {
  return new URL(`http://127.0.0.1${lastRequest().url}`).searchParams;
}

function sendJson(res: import("node:http").ServerResponse, status: number, payload: unknown, extraHeaders: Record<string, string> = {}): void {
  const encoded = JSON.stringify(payload);
  res.writeHead(status, { "content-type": "application/json", "content-length": Buffer.byteLength(encoded), ...extraHeaders });
  res.end(encoded);
}

function readBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve) => {
    let text = "";
    req.on("data", (chunk: Buffer) => {
      text += chunk.toString("utf-8");
    });
    req.on("end", () => resolve(text));
  });
}

async function handle(req: IncomingMessage, res: import("node:http").ServerResponse): Promise<void> {
  const url = new URL(req.url ?? "/", "http://127.0.0.1");
  const query = url.searchParams;
  let body: string | undefined;
  await new Promise<void>((resolve) => {
    let text = "";
    req.on("data", (chunk: Buffer) => {
      text += chunk.toString("utf-8");
    });
    req.on("end", () => {
      body = text.length > 0 ? text : undefined;
      resolve();
    });
  });
  requests.push({ method: req.method ?? "GET", url: url.pathname + url.search, headers: req.headers, body });
  const bodyJson = body === undefined ? undefined : (JSON.parse(body) as Record<string, unknown>);

  const path = url.pathname;
  if (path === "/healthz") {
    res.writeHead(200, { "content-type": "text/plain", "content-length": 2 });
    res.end("OK");
    return;
  }
  if (path === "/readyz") {
    if (readyzStatus !== 200 && readyzStatus !== 503) {
      sendJson(res, readyzStatus, { error: "boom", error_kind: "validation" });
      return;
    }
    sendJson(res, readyzStatus, {
      ready: readyzStatus === 200,
      engines: 42,
      local_index: false,
      reasons: readyzStatus === 200 ? [] : ["no engines configured"],
    });
    return;
  }
  if (path === "/search") {
    if (query.get("q") === "redirect") {
      res.writeHead(302, { location: `${crossBaseUrl}/leak`, "content-length": 0 });
      res.end();
      return;
    }
    if (query.get("q") === "sameorigin") {
      res.writeHead(302, { location: "/search?q=rust", "content-length": 0 });
      res.end();
      return;
    }
    if (query.get("q") === "invalid") {
      sendJson(res, 400, { error: "missing question", error_kind: "validation" });
      return;
    }
    if (query.get("q") === "rate") {
      sendJson(res, 429, { error: "rate limited", error_kind: "validation" }, { "retry-after": "7" });
      return;
    }
    if (query.get("q") === "slow") await sleep(500);
    sendJson(res, 200, SEARCH_RESPONSE);
    return;
  }
  if (path === "/scrape" && req.method === "GET") {
    if ((query.get("url") ?? "").includes("unreachable")) {
      sendJson(res, 502, { error: "fetch failed", error_kind: "upstream" });
      return;
    }
    sendJson(res, 200, SCRAPE_RESPONSE);
    return;
  }
  if (path === "/scrape" && req.method === "POST") {
    sendJson(res, 200, SCRAPE_BATCH_RESPONSE);
    return;
  }
  if (path === "/crawl") {
    sendJson(res, 200, CRAWL_RESPONSE);
    return;
  }
  if (path === "/map") {
    sendJson(res, 200, MAP_RESPONSE);
    return;
  }
  if (path === "/extract") {
    sendJson(res, 200, EXTRACT_RESPONSE);
    return;
  }
  if (path === "/research") {
    const question = req.method === "POST" ? bodyJson?.question : query.get("q");
    if (!question) {
      sendJson(res, 400, { error: "missing question" });
      return;
    }
    if (question === "deadline") {
      sendJson(res, 504, {
        error: "research did not finish within 120s; reduce max_queries or max_sources",
        error_kind: "timeout",
      });
      return;
    }
    if (query.get("q") === "jsonmode") {
      sendJson(res, 200, RESEARCH_RESPONSE);
      return;
    }
    if (req.headers.accept === "text/event-stream") {
      const chunks = query.get("q") === "chunked" ? SSE_CHUNKED_WRITES : [SSE_FRAMES.join("")];
      let payload: string[];
      switch (query.get("q")) {
        case "crlf":
          payload = [SSE_CRLF_FRAMES];
          break;
        case "cr-only":
          payload = [SSE_CR_FRAMES];
          break;
        case "huge":
          payload = [SSE_HUGE_LINE];
          break;
        case "huge-event":
          payload = [SSE_HUGE_EVENT];
          break;
        default:
          payload = chunks;
      }
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
      for (const chunk of payload) {
        res.write(chunk);
        await sleep(10);
      }
      res.end();
      return;
    }
    sendJson(res, 200, RESEARCH_RESPONSE);
    return;
  }
  sendJson(res, 404, { error: "not found", error_kind: "validation" });
}

test.before(async () => {
  server = createServer((req, res) => {
    void handle(req, res);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address !== null && typeof address === "object");
  baseUrl = `http://127.0.0.1:${address.port}`;
  // A second loopback server on another port: a different origin that
  // records exactly what a redirect would have handed to it.
  crossServer = createServer((req, res) => {
    void (async () => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");
      const text = await readBody(req);
      crossRequests.push({
        method: req.method ?? "GET",
        url: url.pathname + url.search,
        headers: req.headers,
        body: text.length > 0 ? text : undefined,
      });
      sendJson(res, 200, { query: "leak", results: [] });
    })();
  });
  await new Promise<void>((resolve) => crossServer.listen(0, "127.0.0.1", resolve));
  const crossAddress = crossServer.address();
  assert.ok(crossAddress !== null && typeof crossAddress === "object");
  crossBaseUrl = `http://127.0.0.1:${crossAddress.port}`;
});

test.after(async () => {
  server.closeAllConnections();
  crossServer.closeAllConnections();
  await Promise.all([
    new Promise<void>((resolve) => server.close(() => resolve())),
    new Promise<void>((resolve) => crossServer.close(() => resolve())),
  ]);
});

test.beforeEach(() => {
  requests.length = 0;
  crossRequests.length = 0;
  readyzStatus = 200;
});

function makeClient(timeoutMs = 5000): RustXNGClient {
  return new RustXNGClient({ baseUrl, timeoutMs });
}

test("healthz returns OK", async () => {
  assert.equal(await makeClient().healthz(), "OK");
});

test("readyz parses the ready state", async () => {
  const readiness = await makeClient().readyz();
  assert.equal(readiness.ready, true);
  assert.equal(readiness.engines, 42);
  assert.equal(readiness.local_index, false);
  assert.deepEqual(readiness.reasons, []);
});

test("readyz 503 is a valid answer, not an error", async () => {
  readyzStatus = 503;
  const readiness = await makeClient().readyz();
  assert.equal(readiness.ready, false);
  assert.deepEqual(readiness.reasons, ["no engines configured"]);
});

test("default and custom headers are sent", async () => {
  const client = new RustXNGClient({ baseUrl, headers: { authorization: "Bearer tok" } });
  await client.search("rust");
  const headers = lastRequest().headers;
  assert.equal(headers.authorization, "Bearer tok");
  assert.equal(headers.accept, "application/json");
});

test("search encodes query parameters", async () => {
  const client = makeClient();
  const response = await client.search("rust web framework", {
    categories: ["general", "it"],
    engines: ["duckduckgo", "wikipedia"],
    language: "ja",
    pageno: 3,
    time_range: "week",
    safesearch: 1,
  });
  assert.equal(response.query, "rust web framework");
  const query = lastQuery();
  assert.equal(query.get("q"), "rust web framework");
  assert.equal(query.get("format"), "json");
  assert.equal(query.get("pageno"), "3");
  assert.equal(query.get("categories"), "general,it");
  assert.equal(query.get("engines"), "duckduckgo,wikipedia");
  assert.equal(query.get("language"), "ja");
  assert.equal(query.get("time_range"), "week");
  assert.equal(query.get("safesearch"), "1");
  // Off-by-default flags are not sent at all.
  for (const flag of ["include_raw_content", "explain", "mode", "include_evidence", "tokenizer", "max_tokens"]) {
    assert.equal(query.get(flag), null, `${flag} must not be sent`);
  }
});

test("search forwards v0.50+ parameters when set", async () => {
  await makeClient().search("rust", {
    include_raw_content: true,
    explain: true,
    mode: "hybrid",
    include_evidence: true,
    tokenizer: "cl100k_base",
    max_tokens: 4096,
  });
  const query = lastQuery();
  assert.equal(query.get("include_raw_content"), "1");
  assert.equal(query.get("explain"), "1");
  assert.equal(query.get("mode"), "hybrid");
  assert.equal(query.get("include_evidence"), "1");
  assert.equal(query.get("tokenizer"), "cl100k_base");
  assert.equal(query.get("max_tokens"), "4096");
});

test("search response is parsed and extras survive", async () => {
  const response = await makeClient().search("rust");
  assert.equal(response.number_of_results, 2);
  assert.deepEqual(response.suggestions, ["axum vs actix"]);
  assert.deepEqual(response.unresponsive_engines, [["google", "timeout"]]);
  assert.equal(response.results.length, 2);
  const [first, second] = response.results;
  assert.equal(first.url, "https://example.com/axum");
  assert.equal(first.score, 4.5);
  assert.equal(first.score_breakdown, undefined);
  assert.equal(first.publisher, "unknown-field");
  assert.deepEqual((response as Record<string, unknown>).answers, []);
  assert.equal(second.score_breakdown?.relevance, 2.0);
  assert.equal(second.score_breakdown?.page_factor, 0.5);
  assert.equal(response.suspended_engines?.[0].engine, "bing");
  assert.equal(response.suspended_engines?.[0].seconds_remaining, 30);
});

test("search 400 raises a typed HTTP error", async () => {
  await assert.rejects(
    makeClient().search("invalid"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.ok(error instanceof RustXNGError);
      assert.equal(error.status, 400);
      assert.equal(error.reason, "missing question");
      assert.ok(error.body.includes("error_kind"));
      return true;
    },
  );
});

test("search 429 carries Retry-After", async () => {
  await assert.rejects(
    makeClient().search("rate"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 429);
      assert.equal(error.reason, "rate limited");
      assert.equal(error.retryAfter, "7");
      return true;
    },
  );
});

test("scrape encodes query parameters", async () => {
  const result = await makeClient().scrape("https://example.com/docs", {
    formats: ["markdown", "links"],
    max_chars: 8000,
    accept_language: "ja,en;q=0.8",
    include_fingerprint: true,
    if_modified_since: "Wed, 01 Jan 2025 00:00:00 GMT",
    if_none_match: '"abc123"',
    tokenizer: "o200k_base",
    max_tokens: 2048,
  });
  assert.equal(result.status, "ok");
  const query = lastQuery();
  assert.equal(query.get("url"), "https://example.com/docs");
  assert.equal(query.get("formats"), "markdown,links");
  assert.equal(query.get("max_chars"), "8000");
  assert.equal(query.get("accept_language"), "ja,en;q=0.8");
  assert.equal(query.get("include_fingerprint"), "1");
  assert.equal(query.get("if_modified_since"), "Wed, 01 Jan 2025 00:00:00 GMT");
  assert.equal(query.get("if_none_match"), '"abc123"');
  assert.equal(query.get("tokenizer"), "o200k_base");
  assert.equal(query.get("max_tokens"), "2048");
});

test("scrape response is parsed with records", async () => {
  const result = await makeClient().scrape("https://example.com/docs", { formats: "markdown" });
  assert.equal(result.title, "Docs");
  assert.equal(result.markdown, "# Docs\n\nHello");
  assert.equal(result.fingerprint, "0123456789abcdef");
  assert.deepEqual(result.feeds, ["https://example.com/feed.xml"]);
  assert.deepEqual(result.alternates, { fr: "https://example.com/fr/docs" });
  assert.equal(result.next, "https://example.com/docs?page=2");
  const record = result.records?.[0];
  assert.equal(record?.source, "jsonld");
  assert.equal(record?.path, "script[0]");
  assert.deepEqual(record?.fields, { name: "Docs" });
});

test("scrape upstream failure raises 502", async () => {
  await assert.rejects(
    makeClient().scrape("https://unreachable.example/"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 502);
      assert.equal(error.reason, "fetch failed");
      return true;
    },
  );
});

test("scrapeBatch posts a JSON body in request order", async () => {
  const report = await makeClient().scrapeBatch(
    ["https://example.com/a", "https://example.com/b", "https://example.com/a"],
    {
      formats: ["markdown", "records"],
      max_chars: 4000,
      accept_language: "en",
      if_none_match: '"etag"',
    },
  );
  const request = lastRequest();
  assert.equal(request.method, "POST");
  assert.equal(request.headers["content-type"], "application/json");
  const body = JSON.parse(request.body ?? "{}");
  assert.deepEqual(body.urls, ["https://example.com/a", "https://example.com/b", "https://example.com/a"]);
  assert.deepEqual(body.formats, ["markdown", "records"]);
  assert.equal(body.max_chars, 4000);
  assert.equal(body.accept_language, "en");
  assert.equal(body.if_none_match, '"etag"');
  assert.equal(report.results.length, 2);
  assert.equal(report.elapsed_ms, 250);
  assert.equal(report.results[0].status, "ok");
  assert.equal(report.results[1].status, "error");
  assert.equal(report.results[1].error_kind, "upstream");
});

test("scrapeBatch accepts formats as a string", async () => {
  await makeClient().scrapeBatch(["https://example.com/a"], { formats: "raw" });
  const body = JSON.parse(lastRequest().body ?? "{}");
  assert.deepEqual(body.formats, ["raw"]);
});

test("crawl encodes parameters and parses pages", async () => {
  const report = await makeClient().crawl("https://example.com/", {
    limit: 25,
    depth: 2,
    max_chars: 6000,
    include_links: true,
    include_records: true,
    include_sitemap: true,
    include_paths: ["/docs", "/blog"],
    exclude_paths: "/admin",
    accept_language: "en",
  });
  const query = lastQuery();
  assert.equal(query.get("url"), "https://example.com/");
  assert.equal(query.get("limit"), "25");
  assert.equal(query.get("depth"), "2");
  assert.equal(query.get("max_chars"), "6000");
  assert.equal(query.get("include_links"), "1");
  assert.equal(query.get("include_records"), "1");
  assert.equal(query.get("include_sitemap"), "1");
  assert.equal(query.get("include_paths"), "/docs,/blog");
  assert.equal(query.get("exclude_paths"), "/admin");
  assert.equal(query.get("accept_language"), "en");
  assert.equal(report.truncated, true);
  assert.deepEqual(report.errors, ["https://example.com/x: timeout"]);
  const page = report.pages[0];
  assert.equal(page.depth, 0);
  assert.equal(page.title, "Home");
  assert.deepEqual(page.links, ["https://example.com/about"]);
  assert.equal(page.records?.[0].source, "document");
});

test("crawl default flags are not sent", async () => {
  await makeClient().crawl("https://example.com/");
  const query = lastQuery();
  for (const flag of ["include_links", "include_records", "include_sitemap"]) {
    assert.equal(query.get(flag), null, `${flag} must not be sent`);
  }
});

test("map encodes parameters and parses URLs", async () => {
  const report = await makeClient().map("https://example.com/", { limit: 100 });
  const query = lastQuery();
  assert.equal(query.get("url"), "https://example.com/");
  assert.equal(query.get("limit"), "100");
  // True keeps the server default: the flag is not sent.
  assert.equal(query.get("include_seed_links"), null);
  assert.equal(report.used_sitemap, true);
  const mapped = report.urls[0];
  assert.equal(mapped.source, "robots_sitemap");
  assert.equal(mapped.lastmod, "2025-01-01");
});

test("map sends include_seed_links=0 when disabled", async () => {
  await makeClient().map("https://example.com/", { include_seed_links: false });
  assert.equal(lastQuery().get("include_seed_links"), "0");
});

test("extract encodes parameters and parses records", async () => {
  const report = await makeClient().extract("https://example.com/product", { limit: 50, accept_language: "en" });
  const query = lastQuery();
  assert.equal(query.get("url"), "https://example.com/product");
  assert.equal(query.get("limit"), "50");
  assert.equal(query.get("accept_language"), "en");
  assert.equal(report.url, "https://example.com/product");
  const record = report.records[0];
  assert.equal(record.id, "#product");
  assert.deepEqual(record.fields, { name: "Widget", "offers.price": "1200" });
});

test("research GET parameters and response parsing", async () => {
  const report = await makeClient().research("rust async runtimes", {
    max_queries: 3,
    max_sources: 10,
  });
  assert.equal(lastRequest().method, "GET");
  const query = lastQuery();
  assert.equal(query.get("q"), "rust async runtimes");
  assert.equal(query.get("max_queries"), "3");
  assert.equal(query.get("max_sources"), "10");
  assert.equal(report.question, "rust async runtimes");
  assert.deepEqual(report.queries, ["rust async runtime", "tokio vs async-std"]);
  assert.equal(report.llm_used, true);
  assert.equal(report.report, "Summary [1]");
  assert.equal(report.sources[0].url, "https://example.com/tokio");
});

test("research keeps tokenizer/max_tokens on GET", async () => {
  await makeClient().research("rust", { tokenizer: "cl100k_base", max_tokens: 1000 });
  assert.equal(lastRequest().method, "GET");
  const query = lastQuery();
  assert.equal(query.get("tokenizer"), "cl100k_base");
  assert.equal(query.get("max_tokens"), "1000");
});

test("research posts a body for v0.50+ options", async () => {
  const report = await makeClient().research("rust async runtimes", {
    max_queries: 3,
    max_sources: 10,
    depth: 2,
    timeout_secs: 60,
    max_requests: 20,
    queries: ["rust async runtime", "tokio vs async-std"],
    tokenizer: "cl100k_base",
    max_tokens: 8000,
  });
  const request = lastRequest();
  assert.equal(request.method, "POST");
  assert.equal(request.headers["content-type"], "application/json");
  const body = JSON.parse(request.body ?? "{}");
  assert.equal(body.question, "rust async runtimes");
  assert.ok(!("q" in body));
  assert.equal(body.max_queries, 3);
  assert.equal(body.max_sources, 10);
  assert.equal(body.depth, 2);
  assert.equal(body.timeout_secs, 60);
  assert.equal(body.max_requests, 20);
  assert.deepEqual(body.queries, ["rust async runtime", "tokio vs async-std"]);
  assert.equal(body.tokenizer, "cl100k_base");
  assert.equal(body.max_tokens, 8000);
  assert.equal(report.question, "rust async runtimes");
});

test("research 504 raises a typed HTTP error", async () => {
  await assert.rejects(
    makeClient().research("deadline"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 504);
      assert.match(error.reason, /did not finish/);
      return true;
    },
  );
});

test("research POST 504 raises a typed HTTP error", async () => {
  await assert.rejects(
    makeClient().research("deadline", { queries: ["a"] }),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 504);
      return true;
    },
  );
});

test("researchStream parses SSE frames", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("rust async runtimes")) {
    events.push(event);
  }
  assert.deepEqual(
    events.map((event) => event.event),
    ["query", "source", "message", "report", "done"],
  );
  assert.deepEqual(events[0].data, { query: "rust async runtime" });
  // Multi-line data: two data: lines joined with a newline before parsing.
  const source = events[1].data as Record<string, string>;
  assert.equal(source.url, "https://example.com/tokio");
  assert.equal(source.title, "Tokio");
  // Non-JSON payloads stay strings.
  assert.equal(events[2].data, "plain-text-not-json");
  assert.deepEqual(events[3].data, { report: "Summary [1]" });
  const done = events[4].data as Record<string, unknown>;
  assert.equal(done.question, "rust async runtimes");
  assert.equal(done.llm_used, true);
  // The stream request asked for SSE.
  assert.equal(lastRequest().headers.accept, "text/event-stream");
});

test("researchStream reassembles frames across chunk boundaries", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("chunked")) {
    events.push(event);
  }
  assert.equal(events.length, 2);
  assert.equal(events[0].event, "query");
  assert.deepEqual(events[0].data, { query: "chunked" });
  assert.equal(events[1].event, "done");
  assert.deepEqual(events[1].data, {});
});

test("researchStream surfaces a plain JSON answer as one done event", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("jsonmode")) {
    events.push(event);
  }
  assert.equal(events.length, 1);
  assert.equal(events[0].event, "done");
  const data = events[0].data as Record<string, unknown>;
  assert.equal(data.question, "rust async runtimes");
});

test("researchStream posts a body for v0.50+ options", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("rust async runtimes", {
    depth: 2,
    queries: ["rust async runtime"],
  })) {
    events.push(event);
  }
  const request = lastRequest();
  assert.equal(request.method, "POST");
  assert.equal(request.headers.accept, "text/event-stream");
  const body = JSON.parse(request.body ?? "{}");
  assert.equal(body.question, "rust async runtimes");
  assert.ok(!("q" in body));
  assert.equal(body.depth, 2);
  assert.deepEqual(body.queries, ["rust async runtime"]);
});

test("researchStream 504 raises a typed HTTP error", async () => {
  const client = makeClient();
  await assert.rejects(
    async () => {
      for await (const _event of client.researchStream("deadline")) {
        // not reached
      }
    },
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 504);
      return true;
    },
  );
});

test("timeout raises RustXNGTimeoutError", async () => {
  const client = new RustXNGClient({ baseUrl, timeoutMs: 150 });
  await assert.rejects(
    client.search("slow"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGTimeoutError);
      assert.ok(error instanceof RustXNGError);
      return true;
    },
  );
});

test("caller abort propagates unchanged", async () => {
  const client = makeClient();
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(
    client.search("rust", {}, { signal: controller.signal }),
    (error: unknown) => {
      assert.ok(!(error instanceof RustXNGError), "caller abort must not be wrapped");
      assert.equal((error as Error).name, "AbortError");
      return true;
    },
  );
});

test("connection failure raises the base error", async () => {
  const probe = createServer();
  await new Promise<void>((resolve) => probe.listen(0, "127.0.0.1", resolve));
  const address = probe.address();
  assert.ok(address !== null && typeof address === "object");
  const port = address.port;
  await new Promise<void>((resolve) => probe.close(() => resolve()));
  const client = new RustXNGClient({ baseUrl: `http://127.0.0.1:${port}`, timeoutMs: 2000 });
  await assert.rejects(
    client.healthz(),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGError);
      assert.ok(!(error instanceof RustXNGHttpError));
      assert.ok(!(error instanceof RustXNGTimeoutError));
      return true;
    },
  );
});

test("unexpected readyz status raises a typed HTTP error", async () => {
  readyzStatus = 502;
  await assert.rejects(
    makeClient().readyz(),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 502);
      assert.equal(error.reason, "boom");
      return true;
    },
  );
});

test("a redirect is not followed by default", async () => {
  await assert.rejects(
    makeClient().search("redirect"),
    (error: unknown) => {
      assert.ok(error instanceof RustXNGHttpError);
      assert.equal(error.status, 302);
      return true;
    },
  );
  // The redirect target was never contacted.
  assert.equal(requests.length, 1);
  assert.equal(crossRequests.length, 0);
});

test("a same-origin redirect is followed with credentials intact", async () => {
  const client = new RustXNGClient({
    baseUrl,
    headers: { authorization: "Bearer tok" },
    followRedirects: true,
  });
  const response = await client.search("sameorigin");
  assert.equal(requests.length, 2);
  for (const request of requests) {
    assert.equal(request.headers.authorization, "Bearer tok");
  }
  assert.equal(new URL(`http://127.0.0.1${requests[1].url}`).searchParams.get("q"), "rust");
  assert.equal(response.query, "rust web framework");
});

test("a cross-origin redirect never carries credentials", async () => {
  const client = new RustXNGClient({
    baseUrl,
    headers: { authorization: "Bearer tok", "x-api-token": "secret" },
    followRedirects: true,
  });
  const response = await client.search("redirect");
  assert.equal(requests.length, 1);
  assert.equal(crossRequests.length, 1);
  const leakHeaders = crossRequests[0].headers;
  assert.equal(leakHeaders.authorization, undefined);
  assert.equal(leakHeaders["x-api-token"], undefined);
  // The non-sensitive default header still travelled.
  assert.equal(leakHeaders.accept, "application/json");
  assert.equal(response.query, "leak");
});

test("baseUrl with a query or fragment is rejected", () => {
  assert.throws(() => new RustXNGClient({ baseUrl: "http://127.0.0.1:29483?key=1" }), RustXNGError);
  assert.throws(() => new RustXNGClient({ baseUrl: "http://127.0.0.1:29483#frag" }), RustXNGError);
});

test("researchStream handles CRLF and dataless events", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("crlf")) {
    events.push(event);
  }
  // The "lonely" event had no data line: it must not produce a frame.
  assert.deepEqual(
    events.map((event) => event.event),
    ["query", "message", "done"],
  );
  assert.deepEqual(events[0].data, { query: "crlf" });
  assert.equal(events[1].data, "plain-crlf");
  assert.deepEqual(events[2].data, { ok: 1 });
});

test("researchStream handles bare CR terminators", async () => {
  const client = makeClient();
  const events = [];
  for await (const event of client.researchStream("cr-only")) {
    events.push(event);
  }
  assert.deepEqual(
    events.map((event) => event.event),
    ["query", "message", "done"],
  );
  assert.deepEqual(events[0].data, { query: "cr-only" });
  assert.equal(events[1].data, "plain-cr");
});

test("researchStream rejects an oversized SSE line", async () => {
  const client = makeClient();
  await assert.rejects(
    async () => {
      for await (const _event of client.researchStream("huge")) {
        // not reached
      }
    },
    (error: unknown) => {
      assert.ok(error instanceof RustXNGError);
      assert.ok(!(error instanceof RustXNGHttpError));
      return true;
    },
  );
});

test("researchStream rejects an oversized SSE event", async () => {
  const client = makeClient();
  await assert.rejects(
    async () => {
      for await (const _event of client.researchStream("huge-event")) {
        // not reached
      }
    },
    (error: unknown) => {
      assert.ok(error instanceof RustXNGError);
      assert.ok(!(error instanceof RustXNGHttpError));
      return true;
    },
  );
});
