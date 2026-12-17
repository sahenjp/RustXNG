# rustxng (TypeScript)

Zero-dependency TypeScript client for the RustXNG HTTP API: search, scrape,
crawl, map, extract and deep research, built on the native `fetch` of
Node >= 20 with `AbortSignal` cancellation and SSE stream parsing. There are
no runtime dependencies; the only dev dependency is TypeScript for the build.

The published package ships compiled `.js` plus `.d.ts` files in `dist/`, so
it imports cleanly on every Node >= 20 LTS release without type stripping.

## Build and test

```bash
npm install        # dev dependency: typescript
npm run build      # tsc -p tsconfig.build.json -> dist/*.js + dist/*.d.ts
npm test           # builds, then node --test test/ against the fresh dist
npm run typecheck  # tsc --noEmit (strict)
```

## Usage

```ts
import { RustXNGClient } from "rustxng";

// Default endpoint is the loopback bind.
const client = new RustXNGClient({
  baseUrl: "http://127.0.0.1:29483",
  timeoutMs: 30_000,
  headers: { authorization: "Bearer ..." }, // optional default headers
});

// Liveness / searchability. readyz() also parses the 503 answer
// (ready: false with reasons) instead of throwing.
await client.healthz(); // -> "OK"
await client.readyz(); // -> { ready: true, engines: 42, ... }

// SearXNG-compatible search. Lists are joined with commas.
const results = await client.search("rust web framework", {
  categories: ["general", "it"],
  engines: ["duckduckgo", "wikipedia"],
  language: "ja",
  pageno: 1,
  include_raw_content: true,
});
console.log(results.results[0].title, results.results[0].url);

// One page, several output formats.
const page = await client.scrape("https://example.com/docs", {
  formats: ["markdown", "links"],
});

// Up to 16 pages per batch; results keep request order.
const batch = await client.scrapeBatch(["https://example.com/a", "https://example.com/b"]);

// Site operations.
await client.crawl("https://example.com/", { depth: 2, limit: 25, include_links: true });
await client.map("https://example.com/", { limit: 1000 });
await client.extract("https://example.com/product", { limit: 50 });

// Deep research: plan sub-queries, search, fetch, synthesise.
const report = await client.research("rust async runtimes", {
  max_queries: 3,
  max_sources: 10,
});

// Streaming variant: an async generator over the SSE frames, each one a
// typed { event, data } pair (query / source / report / done ...). Frames
// split across network chunks are reassembled transparently.
for await (const event of client.researchStream("rust async runtimes")) {
  console.log(event.event, event.data);
}
```

Every method accepts a trailing `RequestOptions` bag for cancellation and a
per-call timeout:

```ts
const controller = new AbortController();
setTimeout(() => controller.abort(), 5_000);
await client.search("rust", {}, { signal: controller.signal, timeoutMs: 2_000 });
```

## Forward compatibility

The optional v0.50/v0.60/v0.70 parameters are forwarded only when set, so the
client works against both current and future servers:

- `search({ explain, mode, include_evidence, tokenizer, max_tokens })`
- `scrape` / `scrapeBatch` with `tokenizer` and `max_tokens`
- `map({ include_seed_links: false })`
- `research({ depth, timeout_secs, max_requests, queries })` switches to
  `POST /research`; with only `max_queries`/`max_sources` it stays on
  `GET /research`.

## Errors

```ts
import { RustXNGError, RustXNGHttpError, RustXNGTimeoutError } from "rustxng";

try {
  await client.search("rust");
} catch (error) {
  if (error instanceof RustXNGHttpError) {
    console.log(error.status, error.reason); // 429 "rate limited"
    console.log(error.retryAfter); // Retry-After header, e.g. "7"
  } else if (error instanceof RustXNGTimeoutError) {
    // request exceeded timeoutMs
  } else if (error instanceof RustXNGError) {
    // transport-level failure
  }
}
```

`RustXNGHttpError.body` keeps the raw response body; its `error_kind`
(`validation`, `timeout`, `upstream`, ...) decides whether a retry makes
sense. A caller-initiated `AbortSignal` abort propagates unchanged.

## Redirects

Redirects are not followed by default: a 3xx answer raises
`RustXNGHttpError` with the redirect status, so a misconfigured endpoint
cannot silently point the client (and its credentials) somewhere else.

```ts
const client = new RustXNGClient({ followRedirects: true });
```

With `followRedirects: true`, hops are followed up to a bound and
credential-bearing headers (`Authorization`, tokens, cookies, ...) are
dropped on any cross-origin hop; same-origin redirects keep them. SSE frames
accept `\r\n`, `\n` and `\r` line endings, dispatch only frames that carried
at least one `data:` line, and bound line and frame sizes.

## Tests

```bash
npm test          # builds dist, then node --test test/
npm run typecheck # tsc --noEmit (strict)
```

The suite spins up canned servers on `127.0.0.1:0` and covers every method,
parameter encoding, POST bodies, 400/429/504 handling, redirect and
credential handling, cancellation, SSE parsing across chunk boundaries,
SSE size limits and timeout behavior.

License: AGPL-3.0-or-later.
