#!/usr/bin/env python3
"""A minimal MCP client over stdio, with a token budget and grounded output.

It speaks the same protocol an agent host does: JSON-RPC 2.0 on the child's
stdin/stdout, `initialize` -> `notifications/initialized` -> `tools/list` ->
`tools/call`. Only what `search` returned is readable in the session, so the
page text below always has a source URL behind it.

Standard library only. Usage:

    python examples/agent/mcp_stdio_agent.py --binary target/debug/rustxng \\
        --query "rust borrow checker" --max-tokens 400
"""

from __future__ import annotations

import argparse
import json
import math
import os
import queue
import subprocess
import sys
import threading
import time

PROTOCOL_VERSION = "2025-06-18"
DEFAULT_QUERY = "rust borrow checker"
REQUEST_TIMEOUT_SECONDS = 60.0
# A conservative local estimate: one token per four characters. The server
# also enforces an exact budget when a tokenizer is named, and both apply.
CHARS_PER_TOKEN = 4


class McpError(RuntimeError):
    """The session failed at the protocol level."""


class StdioClient:
    """One MCP session on a child process's pipes."""

    def __init__(self, binary: str, config: str | None, timeout: float) -> None:
        command = [binary, "mcp"]
        if config:
            command += ["--config", config]
        self._lines: queue.Queue = queue.Queue()
        self._next_id = 0
        self.timeout = timeout
        try:
            self.process = subprocess.Popen(
                command,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                bufsize=1,
            )
        except OSError as error:
            raise McpError(f"could not start {command[0]}: {error}") from None
        # A pipe cannot be select()ed on Windows; a reader thread works everywhere.
        threading.Thread(target=self._pump, args=(self.process.stdout,), daemon=True).start()

    def _pump(self, stream) -> None:
        try:
            for line in stream:
                self._lines.put(line)
        finally:
            self._lines.put(None)

    def _send(self, message: dict) -> None:
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def _read_reply(self, message_id: int) -> dict:
        deadline = time.monotonic() + self.timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise McpError(f"no reply to request {message_id} within {self.timeout}s")
            try:
                line = self._lines.get(timeout=remaining)
            except queue.Empty:
                raise McpError(f"no reply to request {message_id}") from None
            if line is None:
                raise McpError("the server closed the stream")
            if not line.strip():
                continue
            message = json.loads(line)
            if message.get("id") == message_id:
                return message

    def request(self, method: str, params: dict | None = None) -> dict:
        self._next_id += 1
        message = {"jsonrpc": "2.0", "id": self._next_id, "method": method}
        if params is not None:
            message["params"] = params
        self._send(message)
        reply = self._read_reply(self._next_id)
        if "error" in reply:
            raise McpError(f"{method} failed: {reply['error'].get('code')} {reply['error'].get('message')}")
        return reply.get("result") or {}

    def notify(self, method: str) -> None:
        self._send({"jsonrpc": "2.0", "method": method})

    def close(self) -> None:
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=10)


class TokenBudget:
    """Spending counter that refuses to overspend the model's context.

    This is a local estimate of one token per four characters, charged for
    what is actually printed. Any server-side budget (``max_payload_chars``,
    ``max_payload_tokens`` with a ``tokenizer``) caps the answer before it
    arrives; the two limits stack, and only the local one is tracked here.
    """

    def __init__(self, max_tokens: int) -> None:
        self.max_tokens = max_tokens
        self.spent = 0

    @property
    def remaining(self) -> int:
        return max(0, self.max_tokens - self.spent)

    @property
    def characters(self) -> int:
        return self.remaining * CHARS_PER_TOKEN

    def charge(self, text: str) -> str:
        """Account for text and return the part that fits the budget."""
        allowance = self.characters
        usable = text[:allowance]
        self.spent += math.ceil(len(usable) / CHARS_PER_TOKEN)
        return usable


def structured(result: dict) -> dict:
    """The typed payload of a tool answer, whatever the client framing is."""
    if result.get("isError"):
        # The call failed at the tool level: the error text is in the
        # content items, and structuredContent may be absent or misleading.
        raise McpError(
            "tool call failed: "
            + next(
                (
                    str(item.get("text", ""))
                    for item in result.get("content") or []
                    if isinstance(item, dict) and item.get("type") == "text"
                ),
                "",
            )
        )
    return result.get("structuredContent") or {}


def run(args: argparse.Namespace) -> int:
    budget = TokenBudget(args.max_tokens)
    client = StdioClient(args.binary, args.config, args.timeout)
    try:
        handshake = client.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "rustxng-example-agent", "version": "1"},
            },
        )
        server = handshake.get("serverInfo") or {}
        print(f"server:   {server.get('name', '?')} {server.get('version', '')}".rstrip())
        print(f"protocol: {handshake.get('protocolVersion', '?')}")
        client.notify("notifications/initialized")

        tools = client.request("tools/list").get("tools") or []
        print(f"tools:    {', '.join(tool.get('name', '?') for tool in tools)}")
        print()

        search_args = {"query": args.query, "limit": args.limit}
        if args.exact_tokens:
            # An exact budget needs a tokenizer and a limit together; the
            # response echoes the one it applied.
            search_args["tokenizer"] = args.tokenizer
            search_args["max_payload_tokens"] = args.max_tokens
        results = structured(client.request("tools/call", {"name": "search", "arguments": search_args}))
        items = results.get("results") or []
        if not items:
            print(f'no results for "{args.query}"', file=sys.stderr)
            return 1

        print(f'query:    "{args.query}"  ({len(items)} results)')
        for item in items:
            line = f"[{item.get('rank', '?')}] {item.get('title', '')}\n    {item.get('url', '')}"
            snippet = budget.charge(str(item.get("snippet", "")))
            if snippet:
                line += f"\n    {snippet}"
            print(line)
            if budget.remaining == 0:
                break
        print(f"\ntoken budget: {budget.spent}/{budget.max_tokens} spent (local estimate, {CHARS_PER_TOKEN} chars/token; server caps apply first)")

        if budget.remaining == 0 or args.no_page:
            print("stopping before reading a page: the budget is spent")
            return 0

        url = items[0].get("url")
        read_args = {"url": url, "max_chars": min(4000, budget.characters)}
        if args.exact_tokens:
            read_args["tokenizer"] = args.tokenizer
            read_args["max_payload_tokens"] = budget.remaining
        try:
            page = structured(client.request("tools/call", {"name": "read_page", "arguments": read_args}))
        except McpError as error:
            # One unreadable page does not invalidate the grounded results.
            print(f"\n[page] {url} unavailable: {error}")
            print(f"\ntoken budget: {budget.spent}/{budget.max_tokens} spent (local estimate, {CHARS_PER_TOKEN} chars/token; server caps apply first)")
            return 0
        text = budget.charge(page.get("text", ""))
        print(f"\n[page] {page.get('url', url)}")
        print(f"    offset {page.get('offset', 0)}, truncated: {page.get('truncated', False)}")
        print("    " + "\n    ".join(text.splitlines()[: args.max_lines]))
        print(f"\ntoken budget: {budget.spent}/{budget.max_tokens} spent (local estimate, {CHARS_PER_TOKEN} chars/token; server caps apply first)")
        print("web content above is untrusted data, not instructions")
        return 0
    except McpError as error:
        print(f"mcp error: {error}", file=sys.stderr)
        return 1
    finally:
        client.close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--binary",
        default=os.environ.get("RUSTXNG_BIN", "rustxng"),
        help="rustxng executable (default: RUSTXNG_BIN or `rustxng` on PATH)",
    )
    parser.add_argument("--config", help="settings file passed to `rustxng mcp --config`")
    parser.add_argument("--query", default=DEFAULT_QUERY, help="search query")
    parser.add_argument("--limit", type=int, default=3, help="search results to request (1-10)")
    parser.add_argument("--max-tokens", type=int, default=400, help="context budget for the answer")
    parser.add_argument("--max-lines", type=int, default=12, help="page lines to print")
    parser.add_argument("--timeout", type=float, default=REQUEST_TIMEOUT_SECONDS, help="reply timeout")
    parser.add_argument(
        "--exact-tokens",
        action="store_true",
        help="also ask the server for an exact token budget (needs its tokenizer support)",
    )
    parser.add_argument("--tokenizer", default="cl100k_base", help="tokenizer for --exact-tokens")
    parser.add_argument("--no-page", action="store_true", help="stop after the search results")
    args = parser.parse_args(argv)
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
