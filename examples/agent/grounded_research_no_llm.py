#!/usr/bin/env python3
"""An LLM-free agent loop over the RustXNG HTTP API.

The shape a grounded answer needs: search, pick sources, fetch each one, and
report what the page actually said with its URL and retrieval time. No model is
involved, so every field below is either served by `rustxng` or measured here.

    /search?format=json  -> ranked URLs and snippets
    /scrape?url=...      -> one page as Markdown plus metadata
    /extract?url=...     -> structured records the page declares

Standard library only. Usage:

    python examples/agent/grounded_research_no_llm.py --query "rust async runtime"
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone

DEFAULT_BASE_URL = "http://127.0.0.1:29483"
DEFAULT_QUERY = "rust async runtime"
EXCERPT_CHARS = 240


class RequestFailed(RuntimeError):
    """A request the server answered with an error body."""

    def __init__(self, path: str, status: int, kind: str, detail: str) -> None:
        reason = f"{path} failed with {status}: {detail}" if status else f"{path} failed: {detail}"
        super().__init__(reason)
        self.path = path
        self.status = status
        self.kind = kind
        self.detail = detail


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch_json(base_url: str, path: str, params: dict, timeout: float) -> dict:
    """GET a JSON endpoint; error bodies keep the server's machine-readable kind."""
    url = base_url.rstrip("/") + path
    if params:
        url += "?" + urllib.parse.urlencode(params)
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


def search(base_url: str, query: str, limit: int, timeout: float) -> list[dict]:
    payload = fetch_json(base_url, "/search", {"q": query, "format": "json", "max_results": limit}, timeout)
    return payload.get("results") or []


def scrape(base_url: str, url: str, max_chars: int, timeout: float) -> dict:
    return fetch_json(base_url, "/scrape", {"url": url, "formats": "markdown", "max_chars": max_chars}, timeout)


def extract(base_url: str, url: str, limit: int, timeout: float) -> dict:
    return fetch_json(base_url, "/extract", {"url": url, "limit": limit}, timeout)


def source_report(base_url: str, result: dict, args: argparse.Namespace) -> dict:
    """One finding: what the page returned, or why it could not be read."""
    url = result.get("url", "")
    finding = {
        "url": url,
        "title": result.get("title", ""),
        "search_snippet": result.get("content", ""),
        "retrieved_at": utc_now(),
    }
    try:
        page = scrape(base_url, url, args.max_chars, args.timeout)
    except RequestFailed as error:
        finding["status"] = "error"
        finding["error_kind"] = error.kind or "request"
        finding["error"] = error.detail
        return finding
    finding["status"] = page.get("status", "ok")
    finding["error_kind"] = page.get("error_kind", "")
    finding["excerpt"] = " ".join((page.get("markdown") or "").split())[:EXCERPT_CHARS]
    finding["markdown_chars"] = len(page.get("markdown") or "")
    finding["truncated"] = bool(page.get("truncated"))
    if finding["status"] != "ok":
        finding["error"] = page.get("error", "")
        return finding
    # Records are optional: a page without JSON-LD, tables or definition lists
    # simply has none, which is not an error.
    try:
        found = extract(base_url, url, args.max_records, args.timeout)
    except RequestFailed as error:
        finding["records"] = {"available": False, "error_kind": error.kind or "request"}
        return finding
    records = found.get("records") or []
    finding["records"] = {
        "available": True,
        "count": len(records),
        "kinds": sorted({str(record.get("source", "")) for record in records}),
        "fields": sorted({field for record in records for field in (record.get("fields") or {})})[:8],
    }
    return finding


def render_text(query: str, base_url: str, findings: list[dict], started_at: str) -> str:
    lines = [
        f'grounded report for "{query}"',
        f"base url:   {base_url}",
        f"started:    {started_at}",
        f"generated:  {utc_now()}",
        "",
    ]
    if not findings:
        lines.append("no results: the instance returned nothing for this query")
        return "\n".join(lines)
    for index, finding in enumerate(findings, start=1):
        lines.append(f"[{index}] {finding['title'] or finding['url']}")
        lines.append(f"    url:        {finding['url']}")
        lines.append(f"    retrieved:  {finding['retrieved_at']}")
        if finding["status"] == "ok":
            lines.append(
                f"    status:     ok ({finding['markdown_chars']} markdown chars,"
                f" truncated={finding['truncated']})"
            )
            if finding["excerpt"]:
                lines.append(f"    excerpt:    {finding['excerpt']}")
            records = finding.get("records") or {}
            if records.get("available") and records.get("count"):
                kinds = ", ".join(records["kinds"])
                fields = ", ".join(records["fields"])
                lines.append(f"    records:    {records['count']} ({kinds}); fields: {fields}")
            elif records.get("available"):
                lines.append("    records:    none declared by the page")
            else:
                lines.append(f"    records:    unavailable ({records.get('error_kind', 'request')})")
        else:
            lines.append(f"    status:     {finding['status']} ({finding.get('error_kind', '')})")
            lines.append(f"    error:      {finding.get('error', '')[:EXCERPT_CHARS]}")
        if finding.get("search_snippet"):
            lines.append(f"    snippet:    {finding['search_snippet'][:EXCERPT_CHARS]}")
        lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default=DEFAULT_BASE_URL, help="running rustxng instance")
    parser.add_argument("--query", default=DEFAULT_QUERY, help="search query")
    parser.add_argument("--max-sources", type=int, default=3, help="pages to fetch (1-10)")
    parser.add_argument("--max-chars", type=int, default=2000, help="markdown characters per page")
    parser.add_argument("--max-records", type=int, default=20, help="records to ask /extract for")
    parser.add_argument("--timeout", type=float, default=30.0, help="per-request timeout in seconds")
    parser.add_argument("--json", action="store_true", help="print the findings as JSON")
    args = parser.parse_args(argv)

    started_at = utc_now()
    limit = max(1, min(args.max_sources, 10))
    try:
        results = search(args.base_url, args.query, limit, args.timeout)
    except RequestFailed as error:
        print(f"search failed: {error}", file=sys.stderr)
        return 1
    findings = [source_report(args.base_url, result, args) for result in results[:limit]]

    if args.json:
        print(json.dumps({"query": args.query, "started_at": started_at, "findings": findings}, indent=2))
    else:
        print(render_text(args.query, args.base_url, findings, started_at))
    readable = [finding for finding in findings if finding["status"] == "ok"]
    return 0 if readable else 1


if __name__ == "__main__":
    sys.exit(main())
