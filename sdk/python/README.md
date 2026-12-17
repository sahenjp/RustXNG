# rustxng (Python)

Zero-dependency Python client for the RustXNG HTTP API:
search, scrape, crawl, map, extract and deep research, using only the Python
standard library (`urllib.request`, `dataclasses`). Drop it into any agent or
virtual environment without installing anything.

Requires Python 3.11+.

## Install

```bash
pip install .
```

or copy the `rustxng/` package next to your code.

## Usage

```python
from rustxng import RustXNGClient

# Default endpoint is the loopback bind; supports use as a context manager.
with RustXNGClient(base_url="http://127.0.0.1:29483", timeout=30.0) as client:
    # Liveness / searchability. readyz() also parses the 503 answer
    # (ready=False with reasons) instead of raising.
    client.healthz()          # -> "OK"
    client.readyz()           # -> Readiness(ready=True, engines=42, ...)

    # SearXNG-compatible search. Lists are joined with commas.
    results = client.search(
        "rust web framework",
        categories=["general", "it"],
        engines=["duckduckgo", "wikipedia"],
        language="ja",
        pageno=1,
        include_raw_content=True,
    )
    print(results.results[0].title, results.results[0].url)

    # One page, several output formats.
    page = client.scrape("https://example.com/docs", formats=["markdown", "links"])
    print(page.markdown)

    # Up to 16 pages per batch; results keep request order.
    batch = client.scrape_batch(["https://example.com/a", "https://example.com/b"])

    # Site operations.
    client.crawl("https://example.com/", depth=2, limit=25, include_links=True)
    client.map("https://example.com/", limit=1000)
    client.extract("https://example.com/product", limit=50)

    # Deep research: plan sub-queries, search, fetch, synthesise.
    report = client.research("rust async runtimes", max_queries=3, max_sources=10)
    print(report.report, [s.url for s in report.sources])

    # Streaming variant: yields {"event": ..., "data": ...} dicts parsed from
    # the SSE frames (query / source / report / done ...).
    for event in client.research_stream("rust async runtimes"):
        print(event["event"], event["data"])
```

## Forward compatibility

The optional v0.50/v0.60/v0.70 parameters are forwarded only when set, so the
client works against both current and future servers:

- `search(explain=..., mode=..., include_evidence=..., tokenizer=..., max_tokens=...)`
- `scrape(..., tokenizer=..., max_tokens=...)`
- `map(..., include_seed_links=False)`
- `research(..., depth=..., timeout_secs=..., max_requests=..., queries=[...])`
  switches to `POST /research`; with only `max_queries`/`max_sources` it stays
  on `GET /research`.
- `research_stream(...)` consumes the run over SSE and also accepts the `POST`
  options.

## Errors

```python
from rustxng import RustXNGError, RustXNGHTTPError, RustXNGTimeoutError

try:
    client.search("rust")
except RustXNGHTTPError as error:
    print(error.status, error.message)   # 429 "rate limited"
    print(error.retry_after)             # Retry-After header, e.g. "7"
except RustXNGTimeoutError:
    ...                                   # request exceeded the timeout
except RustXNGError:
    ...                                   # transport-level failure
```

`RustXNGHTTPError.body` keeps the raw response body; `error_kind`
(`validation`, `timeout`, `upstream`, ...) can be read from it to decide
whether a retry makes sense.

## Redirects and validation

Redirects are not followed by default: a 3xx answer raises
`RustXNGHTTPError` with the redirect status, so a misconfigured endpoint
cannot silently point the client (and its credentials) somewhere else.

```python
client = RustXNGClient(base_url, follow_redirects=True)
```

With `follow_redirects=True`, hops are followed and credential-bearing
headers (`Authorization`, tokens, cookies, ...) are dropped on any
cross-origin hop; same-origin redirects keep them. A `base_url` containing
a query string or fragment is rejected at construction, and SSE frames
accept `\r\n`, `\n` and `\r` line endings, dispatch only frames that carried
at least one `data:` line, and bound line and frame sizes.

## Tests

```bash
python3 -m unittest discover -s sdk/python/tests -v
```

The suite spins up canned servers on `127.0.0.1:0` and covers every method,
parameter encoding, POST bodies, 400/429/504 handling, redirect and
credential handling, SSE parsing across chunk boundaries, SSE size limits
and timeout behavior.

License: AGPL-3.0-or-later.
