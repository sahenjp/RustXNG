#!/usr/bin/env python3
"""Chunk fetched pages to a token budget, then verify every quote against the source.

Retrieval-augmented answers fail in one of two ways: the context did not fit, or
a quote was not in the page. This example shows both checks against a live
`rustxng`: `/research` (or `--url`) picks the sources, `/scrape` returns the
text, chunks are consumed until the budget is spent, and each citation is
matched back against the fetched text before it is printed.

Standard library only. Usage:

    python examples/agent/rag_chunk_verify.py --url https://doc.rust-lang.org/book/ch04-00-understanding-ownership.html
    python examples/agent/rag_chunk_verify.py --query "rust ownership" --max-tokens 200
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone

DEFAULT_BASE_URL = "http://127.0.0.1:29483"
CHARS_PER_TOKEN = 4
QUOTE_CHARS = 120
SENTENCE = re.compile(r"[^.!?\n]{24,}?[.!?](?=\s|$)")


class RequestFailed(RuntimeError):
    """A request the server answered with an error body."""

    def __init__(self, path: str, status: int, kind: str, detail: str) -> None:
        reason = f"{path} failed with {status}: {detail}" if status else f"{path} failed: {detail}"
        super().__init__(reason)
        self.kind = kind
        self.status = status
        self.detail = detail


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch_json(base_url: str, path: str, params: dict, timeout: float) -> dict:
    url = base_url.rstrip("/") + path + "?" + urllib.parse.urlencode(params)
    request = urllib.request.Request(url, headers={"accept": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        # HTTPError is a URLError subclass, so it must be caught first or the
        # status and structured error body below would be lost.
        with error:
            raw = error.read().decode("utf-8", "replace")
        try:
            body = json.loads(raw)
        except json.JSONDecodeError:
            body = {}
        raise RequestFailed(path, error.code, str(body.get("error_kind", "")), str(body.get("error", raw))) from None
    except urllib.error.URLError as error:
        raise RequestFailed(path, 0, "connection", str(error.reason)) from None


def collect_sources(args: argparse.Namespace) -> list[dict]:
    """`--url` wins; otherwise `/research` plans, searches and fetches for us."""
    if args.url:
        return [{"url": url, "title": url, "content": ""} for url in args.url]
    report = fetch_json(
        args.base_url,
        "/research",
        {"q": args.query, "max_queries": args.max_queries, "max_sources": args.max_sources},
        args.timeout,
    )
    sources = report.get("sources") or []
    print(f"research: {len(report.get('queries') or [])} sub-queries, {len(sources)} sources")
    for query in report.get("queries") or []:
        print(f"  queried: {query}")
    return sources


def page_text(base_url: str, source: dict, args: argparse.Namespace) -> tuple[str, str]:
    """The canonical text of one source: scraped when possible, research text otherwise."""
    try:
        page = fetch_json(
            base_url,
            "/scrape",
            {"url": source["url"], "formats": "markdown", "max_chars": args.max_chars},
            args.timeout,
        )
    except RequestFailed as error:
        return source.get("content", ""), f"scrape failed ({error.kind or error.status})"
    if page.get("status") != "ok":
        return source.get("content", ""), f"scrape status {page.get('status')} ({page.get('error_kind', '')})"
    return page.get("markdown") or source.get("content", ""), "ok"


def split_chunks(text: str, chunk_chars: int) -> list[tuple[int, int, str]]:
    """Paragraph-sized chunks with the character offsets they came from."""
    chunks = []
    for match in re.finditer(r"[^\n].*?(?=\n\s*\n|\Z)", text, re.S):
        raw = match.group(0)
        block = raw.strip()
        if not block:
            continue
        # Offsets must point into the served text, so they account for the
        # leading whitespace that was trimmed off the block.
        start = match.start() + (len(raw) - len(raw.lstrip()))
        for offset in range(0, len(block), chunk_chars):
            piece = block[offset : offset + chunk_chars]
            chunks.append((start + offset, start + offset + len(piece), piece))
    return chunks


def candidate_quotes(text: str, limit: int) -> list[str]:
    quotes = [" ".join(match.group(0).split()) for match in SENTENCE.finditer(text)]
    return [quote[:QUOTE_CHARS] for quote in quotes[:limit]]


def fallback_quote(consumed: list[tuple[int, int, str]]) -> list[str]:
    """A verbatim slice for pages without a usable sentence (headings, tables, code).

    It is still matched against the page, so a fallback citation is as
    checkable as a picked one.
    """
    longest = max((piece for _start, _end, piece in consumed), key=len)
    lines = [re.sub(r"^#+\s*", "", line).strip() for line in longest.splitlines()]
    usable = next((line for line in lines if len(line) >= 40), "")
    return [usable[:QUOTE_CHARS]] if usable else []


def find_quote(quote: str, text: str) -> tuple[int, int] | None:
    """The ``[start, end)`` range of the quote in the page text, or ``None``.

    Whitespace between words is matched loosely so a quote still verifies when
    the page wraps or indents it, while the returned offsets stay real
    character positions in the served text.
    """
    pattern = r"\s+".join(re.escape(word) for word in quote.split())
    match = re.search(pattern, text, re.IGNORECASE)
    return (match.start(), match.end()) if match else None


def covering_chunks(
    consumed: list[tuple[int, int, str]], start: int, end: int
) -> tuple[int, int] | None:
    """The chunk range covering ``[start, end)`` fully, or ``None``.

    Chunks are contiguous only within one block, so coverage is walked chunk
    by chunk: a quote that only starts inside the budget does not count.
    """
    cursor = start
    holder: tuple[int, int] | None = None
    for chunk_start, chunk_end, _piece in consumed:
        if chunk_end <= cursor:
            continue
        if chunk_start > cursor:
            return None
        if holder is None:
            holder = (chunk_start, chunk_end)
        cursor = max(cursor, chunk_end)
        if cursor >= end:
            return holder
    return None


def consume(text: str, chunk_chars: int, budget: int, spent: int) -> tuple[list[tuple[int, int, str]], int]:
    """Chunks that still fit the budget, and the budget after taking them."""
    consumed = []
    for start, end, piece in split_chunks(text, chunk_chars):
        cost = max(1, -(-len(piece) // CHARS_PER_TOKEN))
        if spent + cost > budget:
            break
        spent += cost
        consumed.append((start, end, piece))
    return consumed, spent


def run(args: argparse.Namespace) -> int:
    try:
        sources = collect_sources(args)
    except RequestFailed as error:
        print(f"could not collect sources: {error}", file=sys.stderr)
        return 1
    if not sources:
        print("no sources: nothing to chunk", file=sys.stderr)
        return 1

    budget = args.max_tokens
    spent = 0
    citations = []
    for source in sources:
        if spent >= budget:
            break
        text, status = page_text(args.base_url, source, args)
        if not text:
            print(f"skipped {source['url']}: {status}")
            continue
        consumed, spent = consume(text, args.chunk_chars, budget, spent)
        if not consumed:
            print(f"stopped before {source['url']}: the budget is spent")
            break
        # An explicit quote is checked once against the whole page; auto-picked
        # quotes come from the chunks that actually fit the budget. Blank
        # quotes are rejected: an empty pattern would "verify" anywhere.
        requested = [quote for quote in (args.quote or []) if quote.strip()]
        if args.quote and len(requested) != len(args.quote):
            print("ignored blank --quote values", file=sys.stderr)
        quotes = requested or [
            quote
            for _start, _end, piece in consumed
            for quote in candidate_quotes(piece, args.quotes_per_chunk)
        ] or fallback_quote(consumed)
        span = (consumed[0][0], consumed[-1][1])
        for quote in quotes:
            match = find_quote(quote, text)
            holder = covering_chunks(consumed, match[0], match[1]) if match else None
            citations.append(
                {
                    "source_url": source["url"],
                    "title": source.get("title", ""),
                    "retrieved_at": utc_now(),
                    "quote": quote,
                    "verified": match is not None,
                    "offset": match[0] if match else -1,
                    # A quote outside the consumed chunks still verifies: it is
                    # simply evidence the budget did not pay for.
                    "in_chunk": holder is not None,
                    "chunk": holder or span,
                }
            )

    print(f"\nchunks consumed: {spent}/{budget} tokens (estimate, {CHARS_PER_TOKEN} chars per token)\n")
    if not citations:
        print("no citations: nothing quotable in the chunks the budget allowed")
        return 1
    printed_at = utc_now()
    for index, citation in enumerate(citations, start=1):
        start, end = citation["chunk"]
        print(f'[{index}] "{citation["quote"]}"')
        print(f"    source:     {citation['source_url']}")
        if citation["verified"]:
            where = f"chunk {start}-{end}" if citation["in_chunk"] else "outside the consumed chunks"
            print(f"    verified:   char {citation['offset']} of the page ({where})")
        else:
            print(f"    verified:   not in the page text (searched chunks {start}-{end})")
        print(f"    retrieved:  {citation['retrieved_at']}   printed: {printed_at}")
        print()
    verified = sum(1 for citation in citations if citation["verified"])
    print(f"citations: {verified}/{len(citations)} found in their source text")
    return 0 if verified == len(citations) else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default=DEFAULT_BASE_URL, help="running rustxng instance")
    parser.add_argument("--url", action="append", help="source URL to fetch (repeatable)")
    parser.add_argument("--query", default="rust ownership", help="topic for /research")
    parser.add_argument("--max-queries", type=int, default=2, help="/research sub-queries")
    parser.add_argument("--max-sources", type=int, default=3, help="/research sources")
    parser.add_argument("--max-tokens", type=int, default=200, help="context budget for the chunks")
    parser.add_argument("--chunk-chars", type=int, default=600, help="characters per chunk")
    parser.add_argument("--max-chars", type=int, default=20000, help="markdown characters per page")
    parser.add_argument("--quotes-per-chunk", type=int, default=1, help="auto-picked quotes per chunk")
    parser.add_argument("--quote", action="append", help="quote to verify (repeatable, overrides auto)")
    parser.add_argument("--timeout", type=float, default=60.0, help="per-request timeout in seconds")
    args = parser.parse_args(argv)
    if args.max_tokens < 1:
        parser.error("--max-tokens must be positive")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
