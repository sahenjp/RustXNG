"""MCP interoperability tests: JSON-RPC framing, tool schemas and both transports.

Two layers run here:

* an in-process reference implementation of the protocol rules (framing,
  capability negotiation, tool schema shape, tool-call error mapping, and the
  Streamable HTTP request requirements), which needs no build and no network;
* the same assertions against a real `rustxng` binary when `RUSTXNG_BIN`
  points at one (`python tools/test_mcp_interop.py --binary target/debug/rustxng`).
  Those subtests skip otherwise, so `unittest discover` stays green where the
  binary was never built.

The protocol version negotiated and the schema rules are the ones an MCP client
in the wild enforces: `readOnlyHint`, an `outputSchema` for every tool, closed
`inputSchema` objects (`additionalProperties: false`) and no nullable `type`
unions, which several strict clients refuse.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import queue
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

# Loading this file by path does not put its directory on the module path.
sys.path.insert(0, str(Path(__file__).resolve().parent))

from smoke_agent_setup import KNOWN_URL, FakeMwmbl  # noqa: E402

JSONRPC_VERSION = "2.0"
PROTOCOL_VERSION = "2025-06-18"
SUPPORTED_PROTOCOL_VERSIONS = (PROTOCOL_VERSION, "2025-03-26")
MCP_PATH = "/mcp"
LOOPBACK = "127.0.0.1"
TOOL_NAMES = ("search", "read_page", "scrape_page")
AUTH_TOKEN = "interop-token"
STARTUP_TIMEOUT_SECONDS = 60.0
REQUEST_TIMEOUT_SECONDS = 20.0
# Bounded retries for the port-bind race between picking a free port and
# the server binding it.
PORT_BIND_ATTEMPTS = 5
_SSE_TERMINATOR = re.compile(r"\r\n|\n|\r")

# JSON-RPC 2.0 error codes the tests assert on.
PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602


def binary_path() -> str | None:
    """The binary to test live, resolved before any directory changes."""
    given = os.environ.get("RUSTXNG_BIN", "").strip()
    return str(Path(given).resolve()) if given else None


# ---------------------------------------------------------------------------
# JSON-RPC framing
# ---------------------------------------------------------------------------


def request(message_id, method: str, params: dict | None = None) -> dict:
    message = {"jsonrpc": JSONRPC_VERSION, "id": message_id, "method": method}
    if params is not None:
        message["params"] = params
    return message


def notification(method: str, params: dict | None = None) -> dict:
    message = {"jsonrpc": JSONRPC_VERSION, "method": method}
    if params is not None:
        message["params"] = params
    return message


def initialize_request(message_id=1) -> dict:
    return request(
        message_id,
        "initialize",
        {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "rustxng-interop", "version": "1"},
        },
    )


def jsonrpc_problems(message) -> list[str]:
    """Everything wrong with one JSON-RPC 2.0 message, as readable strings."""
    if not isinstance(message, dict):
        return [f"message is {type(message).__name__}, not an object"]
    problems = []
    if message.get("jsonrpc") != JSONRPC_VERSION:
        problems.append(f"jsonrpc is {message.get('jsonrpc')!r}")
    is_response = "result" in message or "error" in message
    if is_response:
        if "result" in message and "error" in message:
            problems.append("carries both result and error")
        if "error" in message:
            error = message["error"]
            if not isinstance(error, dict):
                problems.append("error is not an object")
            else:
                if not isinstance(error.get("code"), int):
                    problems.append("error.code is not an integer")
                if not isinstance(error.get("message"), str) or not error["message"]:
                    problems.append("error.message is empty")
        if "id" not in message:
            problems.append("response has no id")
    else:
        if not isinstance(message.get("method"), str) or not message["method"]:
            problems.append("method is missing")
        if "params" in message and not isinstance(message["params"], dict):
            problems.append("params is not an object")
        if "id" in message and not isinstance(message["id"], (str, int)):
            problems.append("id is neither string nor integer")
    return problems


def declared_types(node) -> list:
    """Every value of a `type` key in a schema, including nested schemas."""
    found = []
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "type":
                found.append(value)
            else:
                found.extend(declared_types(value))
    elif isinstance(node, list):
        for item in node:
            found.extend(declared_types(item))
    return found


def tool_schema_problems(tool: dict) -> list[str]:
    """Schema rules a strict MCP client checks before it will use a tool.

    The input schema is the one a client validates arguments against, so it must
    be closed and free of nullable `type` unions. An output schema describes what
    the server will send, where optional fields legitimately carry a null.
    """
    problems = []
    name = tool.get("name")
    if not isinstance(name, str) or not name:
        return ["tool has no name"]
    if not isinstance(tool.get("description"), str) or not tool["description"].strip():
        problems.append(f"{name}: no description")
    annotations = tool.get("annotations")
    if not isinstance(annotations, dict) or annotations.get("readOnlyHint") is not True:
        problems.append(f"{name}: readOnlyHint is not true")
    input_schema = tool.get("inputSchema")
    if not isinstance(input_schema, dict):
        problems.append(f"{name}: no inputSchema")
    else:
        problems.extend(_object_schema_problems(f"{name}: inputSchema", input_schema, closed=True, allow_null=False))
    output_schema = tool.get("outputSchema")
    if not isinstance(output_schema, dict):
        problems.append(f"{name}: no outputSchema")
    else:
        problems.extend(
            _object_schema_problems(f"{name}: outputSchema", output_schema, closed=False, allow_null=True)
        )
    return problems


def _object_schema_problems(label: str, schema: dict, *, closed: bool, allow_null: bool) -> list[str]:
    problems = []
    if schema.get("type") != "object":
        problems.append(f"{label}.type is {schema.get('type')!r}, not 'object'")
    if closed and schema.get("additionalProperties") is not False:
        problems.append(f"{label} is not closed")
    if not allow_null:
        nullable = [value for value in declared_types(schema) if _mentions_null(value)]
        if nullable:
            problems.append(f"{label} declares a null type {nullable}")
    properties = schema.get("properties")
    if not isinstance(properties, dict):
        problems.append(f"{label}.properties is not an object")
        return problems
    unknown = [field for field in schema.get("required", []) if field not in properties]
    if unknown:
        problems.append(f"{label} requires undefined {unknown}")
    return problems


def _mentions_null(declared) -> bool:
    if isinstance(declared, list):
        return any(str(item) == "null" for item in declared)
    return str(declared) == "null"


def text_object_schema(properties: dict, required: list[str] | None = None) -> dict:
    schema = {
        "type": "object",
        "properties": properties,
        "additionalProperties": False,
    }
    if required:
        schema["required"] = list(required)
    return schema


STRING = {"type": "string"}


def reference_tools() -> list[dict]:
    """The tool list an interoperable server publishes."""
    return [
        {
            "name": "search",
            "description": "Search the web and return ranked results.",
            "annotations": {"readOnlyHint": True, "openWorldHint": True},
            "inputSchema": text_object_schema(
                {
                    "query": {"type": "string", "description": "The query."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 10},
                    "max_payload_chars": {"type": "integer", "minimum": 256, "maximum": 64000},
                },
                ["query"],
            ),
            "outputSchema": text_object_schema(
                {
                    "query": STRING,
                    "results": {"type": "array", "items": {"type": "object"}},
                    "note": STRING,
                },
                ["query", "results"],
            ),
        },
        {
            "name": "read_page",
            "description": "Read the readable text of a page that search returned.",
            "annotations": {"readOnlyHint": True, "openWorldHint": True},
            "inputSchema": text_object_schema(
                {
                    "url": STRING,
                    "offset": {"type": "integer", "minimum": 0},
                    "max_chars": {"type": "integer", "minimum": 1, "maximum": 20000},
                },
                ["url"],
            ),
            "outputSchema": text_object_schema(
                {"url": STRING, "offset": {"type": "integer"}, "text": STRING},
                ["url", "text"],
            ),
        },
        {
            "name": "scrape_page",
            "description": "Scrape a page that search returned into Markdown and metadata.",
            "annotations": {"readOnlyHint": True, "openWorldHint": True},
            "inputSchema": text_object_schema({"url": STRING, "formats": STRING}, ["url"]),
            "outputSchema": text_object_schema({"url": STRING, "markdown": STRING}, ["url"]),
        },
    ]


# ---------------------------------------------------------------------------
# In-process reference server
# ---------------------------------------------------------------------------


class ReferenceMcpServer:
    """The protocol rules without the search engine: one dispatcher, two transports.

    Returning `None` means "notification, send nothing" — the distinction the
    transports have to honour (no body over stdio, 202 over HTTP).
    """

    def __init__(self, tools: list[dict] | None = None) -> None:
        self.tools = tools if tools is not None else reference_tools()
        self.initialized = False

    def dispatch(self, message) -> dict | None:
        problems = jsonrpc_problems(message)
        if problems:
            return self.error(message.get("id") if isinstance(message, dict) else None, INVALID_REQUEST, "; ".join(problems))
        if "id" not in message:
            if message["method"] == "notifications/initialized":
                self.initialized = True
            return None
        handler = {
            "initialize": self.handle_initialize,
            "tools/list": self.handle_tools_list,
            "tools/call": self.handle_tools_call,
            "ping": lambda _params: {},
        }.get(message["method"])
        if handler is None:
            return self.error(message["id"], METHOD_NOT_FOUND, f"unknown method {message['method']!r}")
        return {"jsonrpc": JSONRPC_VERSION, "id": message["id"], "result": handler(message.get("params") or {})}

    def error(self, message_id, code: int, message: str) -> dict:
        return {"jsonrpc": JSONRPC_VERSION, "id": message_id, "error": {"code": code, "message": message}}

    def handle_initialize(self, params: dict) -> dict:
        proposed = params.get("protocolVersion")
        # A server answers with a version it supports, even when the client
        # proposed one it does not know.
        version = proposed if proposed in SUPPORTED_PROTOCOL_VERSIONS else PROTOCOL_VERSION
        return {
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "rustxng", "version": "0.70.0"},
        }

    def handle_tools_list(self, _params: dict) -> dict:
        return {"tools": self.tools}

    def handle_tools_call(self, params: dict) -> dict:
        name = params.get("name")
        if not isinstance(name, str) or name not in TOOL_NAMES:
            raise _ToolError(INVALID_PARAMS, f"unknown tool {name!r}")
        arguments = params.get("arguments") or {}
        tool = next(item for item in self.tools if item["name"] == name)
        missing = [field for field in tool["inputSchema"].get("required", []) if field not in arguments]
        if missing:
            raise _ToolError(INVALID_PARAMS, f"missing arguments {missing}")
        if name == "search":
            results = [{"rank": 1, "url": "https://example.org/", "title": "Example", "snippet": "text"}]
            structured = {"query": arguments["query"], "results": results, "note": "untrusted"}
        elif name == "read_page":
            structured = {"url": arguments["url"], "offset": 0, "text": "page text"}
        else:
            structured = {"url": arguments["url"], "markdown": "# page"}
        return {
            "content": [{"type": "text", "text": json.dumps(structured)}],
            "structuredContent": structured,
            "isError": False,
        }


class _ToolError(Exception):
    """A `tools/call` failure the server reports as a JSON-RPC error."""

    def __init__(self, code: int, message: str) -> None:
        super().__init__(message)
        self.code = code


def _dispatch_safely(server: ReferenceMcpServer, message) -> dict | None:
    try:
        return server.dispatch(message)
    except _ToolError as error:
        return server.error(message.get("id"), error.code, str(error))


# ---------------------------------------------------------------------------
# stdio transport
# ---------------------------------------------------------------------------


class StdioSession:
    """One `rustxng mcp` session: line-delimited JSON-RPC on the child's pipes."""

    def __init__(self, binary: str, settings_path: str, workdir: str) -> None:
        self._lines: queue.Queue = queue.Queue()
        self.process = subprocess.Popen(
            [binary, "mcp", "--config", settings_path],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
            cwd=workdir,
            env=child_environment(),
        )
        # A reader thread rather than select(): select() rejects pipes on Windows.
        threading.Thread(target=self._pump, args=(self.process.stdout,), daemon=True).start()

    def _pump(self, stream) -> None:
        try:
            for line in stream:
                self._lines.put(line)
        finally:
            self._lines.put(None)

    def send(self, message: dict) -> None:
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def read(self, expected_id, timeout: float = REQUEST_TIMEOUT_SECONDS) -> dict | None:
        """The reply with `expected_id`, skipping anything else on the stream."""
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            try:
                line = self._lines.get(timeout=remaining)
            except queue.Empty:
                return None
            if line is None:
                return None
            if not line.strip():
                continue
            message = json.loads(line)
            if message.get("id") == expected_id:
                return message

    def notify(self, message: dict) -> None:
        self.send(message)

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


def child_environment() -> dict:
    """The parent environment without inherited settings overrides or proxies."""
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.upper().startswith(("SEARXNG_", "RUSTXNG_"))
        and key.upper() not in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"}
    }
    env["NO_PROXY"] = env["no_proxy"] = f"{LOOPBACK},localhost"
    # A leaked child must not outlive the test run.
    env["RUSTXNG_IDLE_TIMEOUT"] = "60"
    return env


# ---------------------------------------------------------------------------
# Streamable HTTP
# ---------------------------------------------------------------------------


class HttpClient:
    """Minimal Streamable HTTP MCP client with full control of the headers.

    `http.client` is used rather than `urllib` so a test can send a `Host` the
    server does not own, which is how DNS rebinding is refused. The session id
    the server issues during `initialize` is kept and replayed, as the
    transport requires for every later request.
    """

    def __init__(self, host: str, port: int, path: str = MCP_PATH, token: str | None = None) -> None:
        self.host = host
        self.port = port
        self.path = path
        self.token = token
        self.session_id: str | None = None
        self.host_header = f"{host}:{port}"

    def post(
        self,
        message,
        *,
        accept: str = "application/json, text/event-stream",
        content_type: str = "application/json",
        host: str | None = None,
        token: str | None = None,
        session_id: str | None = None,
        body: str | None = None,
        method: str = "POST",
    ) -> tuple[int, dict, str]:
        connection = http.client.HTTPConnection(self.host, self.port, timeout=REQUEST_TIMEOUT_SECONDS)
        try:
            connection.putrequest(method, self.path, skip_host=True, skip_accept_encoding=True)
            connection.putheader("Host", host if host is not None else self.host_header)
            connection.putheader("Accept", accept)
            if method == "POST":
                connection.putheader("Content-Type", content_type)
            credential = self.token if token is None else token
            if credential:
                connection.putheader("Authorization", f"Bearer {credential}")
            session = self.session_id if session_id is None else session_id
            if session:
                connection.putheader("Mcp-Session-Id", session)
            payload = body if body is not None else json.dumps(message)
            encoded = payload.encode("utf-8")
            connection.putheader("Content-Length", str(len(encoded)))
            connection.endheaders(encoded)
            response = connection.getresponse()
            text = response.read().decode("utf-8", "replace")
            headers = {key.lower(): value for key, value in response.getheaders()}
            if headers.get("mcp-session-id"):
                self.session_id = headers["mcp-session-id"]
            return response.status, headers, text
        finally:
            connection.close()

    def call(self, message) -> tuple[int, dict, str]:
        return self.post(message)

    def call_streaming(
        self, message, expected_id, timeout: float = REQUEST_TIMEOUT_SECONDS
    ) -> tuple[int, dict, object]:
        """POST and consume the answer incrementally until `expected_id` replies.

        An event-stream answer is read in small chunks and only complete
        frames are parsed, so a reply split across network reads (and across
        several `data:` lines) still arrives intact. A JSON answer is
        returned parsed as well, so both framings are usable the same way.
        """
        connection = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        try:
            connection.putrequest("POST", self.path, skip_host=True, skip_accept_encoding=True)
            connection.putheader("Host", self.host_header)
            connection.putheader("Accept", "application/json, text/event-stream")
            connection.putheader("Content-Type", "application/json")
            if self.token:
                connection.putheader("Authorization", f"Bearer {self.token}")
            if self.session_id:
                connection.putheader("Mcp-Session-Id", self.session_id)
            encoded = json.dumps(message).encode("utf-8")
            connection.putheader("Content-Length", str(len(encoded)))
            connection.endheaders(encoded)
            response = connection.getresponse()
            headers = {key.lower(): value for key, value in response.getheaders()}
            if headers.get("mcp-session-id"):
                self.session_id = headers["mcp-session-id"]
            if "text/event-stream" in headers.get("content-type", ""):
                reader = SseReplyReader(expected_id)
                while True:
                    chunk = response.read(256)
                    if not chunk:
                        break
                    reply = reader.feed(chunk.decode("utf-8", "replace"))
                    if reply is not None:
                        return response.status, headers, reply
                reply = reader.close()
                if reply is not None:
                    return response.status, headers, reply
                raise AssertionError("the event stream ended without the expected reply")
            text = response.read().decode("utf-8", "replace")
            if "application/json" in headers.get("content-type", ""):
                return response.status, headers, json.loads(text)
            return response.status, headers, text
        finally:
            connection.close()


def sse_frame_message(lines: list[str]):
    """The JSON-RPC message of one SSE frame; None when it carries none.

    Streamable HTTP servers may prime a stream with an event whose `data:` is
    empty, so that a client can resume before the first message.
    """
    payloads = [line[len("data:") :].strip() for line in lines if line.startswith("data:")]
    data = "\n".join(payloads)
    return json.loads(data) if data.strip() else None


def parse_rpc_body(headers: dict, text: str):
    """The JSON-RPC message in a response, from either framing the spec allows."""
    content_type = headers.get("content-type", "")
    if "text/event-stream" in content_type:
        frames = re.split(r"\n{2,}", _SSE_TERMINATOR.sub("\n", text))
        messages = [sse_frame_message(frame.split("\n")) for frame in frames]
        messages = [message for message in messages if message is not None]
        if not messages:
            raise AssertionError(f"event stream carried no message: {text!r}")
        return messages[-1]
    return json.loads(text)


class SseReplyReader:
    """Incremental JSON-RPC reader for an MCP event stream.

    Only complete frames (blank-line terminated) are parsed, lines may use
    any of the SSE terminators and a reply payload may span several
    `data:` lines and network reads.
    """

    def __init__(self, expected_id) -> None:
        self.expected_id = expected_id
        self.buffer = ""
        self.frame_lines: list[str] = []

    def feed(self, chunk: str):
        """The reply with the expected id once its whole frame arrived."""
        self.buffer += chunk
        while True:
            match = _SSE_TERMINATOR.search(self.buffer)
            if match is None:
                break
            if match.group(0) == "\r" and match.end() == len(self.buffer):
                # May be the first half of a CRLF arriving in the next read.
                break
            line = self.buffer[: match.start()]
            self.buffer = self.buffer[match.end() :]
            reply = self._consume_line(line)
            if reply is not None:
                return reply
        return None

    def close(self):
        """Flush a final unterminated frame at end of stream."""
        if self.buffer:
            line = self.buffer[:-1] if self.buffer.endswith("\r") else self.buffer
            self.buffer = ""
            return self._consume_line(line)
        return None

    def _consume_line(self, line: str):
        if line == "":
            lines, self.frame_lines = self.frame_lines, []
            message = sse_frame_message(lines)
            if message is not None and message.get("id") == self.expected_id:
                return message
            return None
        self.frame_lines.append(line)
        return None


class MockStreamableHttp:
    """A spec-shaped Streamable HTTP endpoint around `ReferenceMcpServer`."""

    def __init__(self) -> None:
        self.server = ReferenceMcpServer()
        self.sse_tools = True
        # When on, tools/list answers on a multi-line SSE frame written in
        # two network chunks: the client has to reassemble it incrementally.
        self.sse_multiline_tools = False
        self.sessions: set[str] = set()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:  # noqa: N802 (stdlib API)
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(length) if length else b""
                status, headers, body = owner.handle_post(self.headers, raw)
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                if isinstance(body, list):
                    # Chunked writes exercise clients that must parse
                    # incrementally instead of waiting for the stream to end.
                    encoded = [chunk.encode("utf-8") for chunk in body]
                    self.send_header("Content-Length", str(sum(map(len, encoded))))
                    self.end_headers()
                    for chunk in encoded:
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    return
                payload = body.encode("utf-8")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self) -> None:  # noqa: N802 (stdlib API)
                self.send_response(405)
                self.send_header("Allow", "POST")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *_args) -> None:
                pass

        self.httpd = http.server.ThreadingHTTPServer((LOOPBACK, 0), Handler)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def handle_post(self, headers, raw: bytes) -> tuple[int, dict, str]:
        record = {key.lower(): value for key, value in headers.items()}
        if record.get("host") not in (f"{LOOPBACK}:{self.port}", f"localhost:{self.port}"):
            return 403, {"Content-Type": "text/plain"}, "host header is not allowed\n"
        if record.get("authorization") != f"Bearer {AUTH_TOKEN}":
            return 401, {"Content-Type": "text/plain"}, "Authorization: Bearer <token> is required\n"
        if "application/json" not in (record.get("content-type") or ""):
            return 415, {"Content-Type": "text/plain"}, "content-type must be application/json\n"
        accept = record.get("accept") or ""
        if "application/json" not in accept or "text/event-stream" not in accept:
            return 406, {"Content-Type": "text/plain"}, "accept must list json and text/event-stream\n"
        try:
            message = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            return (
                400,
                {"Content-Type": "application/json"},
                json.dumps(
                    {
                        "jsonrpc": JSONRPC_VERSION,
                        "id": None,
                        "error": {"code": PARSE_ERROR, "message": f"parse error: {error}"},
                    }
                ),
            )
        is_initialize = isinstance(message, dict) and message.get("method") == "initialize"
        if not is_initialize and record.get("mcp-session-id") not in self.sessions:
            return 400, {"Content-Type": "text/plain"}, "Bad Request: Session ID is required\n"
        reply = _dispatch_safely(self.server, message)
        extra = {}
        if is_initialize:
            session = f"mock-session-{len(self.sessions) + 1}"
            self.sessions.add(session)
            extra["Mcp-Session-Id"] = session
        if reply is None:
            return 202, extra, ""
        if self.sse_multiline_tools and isinstance(message, dict) and message.get("method") == "tools/list":
            # The payload splits across two `data:` lines and the frame
            # across two writes; only a complete frame parses as JSON.
            reply_text = json.dumps(reply)
            split = reply_text.index('"tools"')
            return (
                200,
                {"Content-Type": "text/event-stream", "Cache-Control": "no-cache", **extra},
                [
                    "event: message\ndata: " + reply_text[:split] + "\n",
                    "data: " + reply_text[split:] + "\n\n",
                ],
            )
        if self.sse_tools and isinstance(message, dict) and message.get("method") == "tools/call":
            # A server may answer on an event stream at any time; the client
            # has to read both framings.
            return (
                200,
                {"Content-Type": "text/event-stream", "Cache-Control": "no-cache", **extra},
                "event: message\ndata: " + json.dumps(reply) + "\n\n",
            )
        return 200, {"Content-Type": "application/json", **extra}, json.dumps(reply)

    def __enter__(self) -> MockStreamableHttp:
        self.thread.start()
        return self

    def __exit__(self, *_exc) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


# ---------------------------------------------------------------------------
# Live binary harness
# ---------------------------------------------------------------------------


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((LOOPBACK, 0))
        return sock.getsockname()[1]


def write_settings(path: str, port: int, http_enabled: bool, api_url: str | None = None) -> None:
    """An isolated settings file: at most one loopback engine and no limiter."""
    lines = [
        "use_default_settings = false",
        "",
        "[server]",
        f'bind_address = "{LOOPBACK}"',
        'secret_key = "mcp-interop-test"',
        "limiter = false",
        "image_proxy = false",
        "",
        "[search]",
        'autocomplete = ""',
        'formats = ["html", "json"]',
        'embedding_url = ""',
        'local_index_path = ""',
        "",
        "[mcp]",
        f"http = {'true' if http_enabled else 'false'}",
        f'allowed_hosts = ["{LOOPBACK}:{port}"]',
        f'auth_token = "{AUTH_TOKEN}"',
        "",
    ]
    if api_url is not None:
        lines += [
            "[[engines]]",
            'name = "mwmbl"',
            'engine = "mwmbl"',
            'shortcut = "mwm"',
            f'base_url = "{api_url}"',
            "disabled = false",
            "",
        ]
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines))


class LiveServer:
    """A `rustxng` HTTP listener on a free port, stopped on exit."""

    def __init__(self, binary: str, workdir: str, port: int, api_url: str) -> None:
        self.binary = binary
        self.port = port
        self.workdir = workdir
        self.settings = os.path.join(workdir, f"settings-{port}.toml")
        write_settings(self.settings, port, http_enabled=True, api_url=api_url)
        self.log = open(os.path.join(workdir, f"server-{port}.log"), "wb")
        try:
            self.process = subprocess.Popen(
                [binary, "--config", self.settings, "--bind", LOOPBACK, "--port", str(port)],
                stdout=self.log,
                stderr=subprocess.STDOUT,
                env=child_environment(),
                cwd=workdir,
            )
        except OSError:
            # Never leak the log handle when the process never started.
            self.log.close()
            raise

    def tail(self) -> str:
        """The last of the server log, so a startup failure explains itself."""
        self.log.flush()
        with open(self.log.name, "rb") as handle:
            return handle.read()[-2000:].decode("utf-8", "replace")

    def wait_until_ready(self) -> None:
        deadline = time.monotonic() + STARTUP_TIMEOUT_SECONDS
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError(
                    f"rustxng exited with {self.process.returncode}: {self.tail()}"
                )
            try:
                with socket.create_connection((LOOPBACK, self.port), timeout=1.0):
                    pass
            except OSError:
                time.sleep(0.1)
                continue
            connection = http.client.HTTPConnection(LOOPBACK, self.port, timeout=2.0)
            try:
                connection.request("GET", "/healthz")
                if connection.getresponse().status == 200:
                    return
            finally:
                connection.close()
            time.sleep(0.1)
        raise AssertionError(f"rustxng did not answer /healthz within {STARTUP_TIMEOUT_SECONDS}s")

    def __enter__(self) -> LiveServer:
        self.wait_until_ready()
        return self

    def __exit__(self, *_exc) -> None:
        self.process.terminate()
        try:
            self.process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=10)
        self.log.close()


def start_live_server(
    binary: str, workdir: str, api_url: str, attempts: int = PORT_BIND_ATTEMPTS
) -> LiveServer:
    """Start a listener, retrying only fast port-bind conflicts.

    A startup death (usually the race between picking a free port and binding
    it) is retried with a fresh port; anything else raises immediately so a
    broken binary does not burn the full startup timeout per attempt.
    """
    for _attempt in range(attempts):
        server = LiveServer(binary, workdir, free_port(), api_url)
        try:
            server.wait_until_ready()
        except AssertionError as error:
            server.__exit__(None, None, None)
            if str(error).startswith("rustxng exited"):
                continue
            raise
        return server
    raise AssertionError(f"rustxng could not bind a free port within {attempts} attempts")


# ---------------------------------------------------------------------------
# Tests: framing
# ---------------------------------------------------------------------------


class JsonRpcFramingTests(unittest.TestCase):
    def setUp(self) -> None:
        self.server = ReferenceMcpServer()

    def test_well_formed_messages_have_no_problems(self) -> None:
        for message in (
            request(1, "tools/list"),
            notification("notifications/initialized"),
            {"jsonrpc": JSONRPC_VERSION, "id": 1, "result": {"tools": []}},
            {"jsonrpc": JSONRPC_VERSION, "id": "a", "error": {"code": METHOD_NOT_FOUND, "message": "no"}},
        ):
            self.assertEqual(jsonrpc_problems(message), [], message)

    def test_framing_violations_are_detected(self) -> None:
        cases = [
            {"id": 1, "method": "tools/list"},
            {"jsonrpc": "1.0", "id": 1, "method": "tools/list"},
            {"jsonrpc": JSONRPC_VERSION, "id": 1, "num": "tools/list"},
            {"jsonrpc": JSONRPC_VERSION, "id": None, "method": "tools/list"},
            {"jsonrpc": JSONRPC_VERSION, "id": 1, "result": {}, "error": {"code": 1, "message": "x"}},
            {"jsonrpc": JSONRPC_VERSION, "id": 1, "error": {"code": "1", "message": ""}},
            {"jsonrpc": JSONRPC_VERSION, "id": 1, "method": ""},
        ]
        for message in cases:
            self.assertTrue(jsonrpc_problems(message), message)

    def test_a_reply_carries_the_request_id_and_one_outcome(self) -> None:
        reply = self.server.dispatch(request(7, "tools/list"))
        self.assertEqual(jsonrpc_problems(reply), [])
        self.assertEqual(reply["id"], 7)
        self.assertIn("result", reply)

    def test_an_unknown_method_is_method_not_found(self) -> None:
        reply = self.server.dispatch(request(8, "resources/list"))
        self.assertEqual(reply["error"]["code"], METHOD_NOT_FOUND)

    def test_a_notification_has_no_reply(self) -> None:
        self.assertIsNone(self.server.dispatch(notification("notifications/initialized")))

    def test_initialize_is_not_a_notification(self) -> None:
        self.assertIsNotNone(self.server.dispatch(initialize_request()))


# ---------------------------------------------------------------------------
# Tests: capability negotiation
# ---------------------------------------------------------------------------


class CapabilityNegotiationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.server = ReferenceMcpServer()

    def test_initialize_answers_with_a_version_and_server_identity(self) -> None:
        result = self.server.dispatch(initialize_request())["result"]
        self.assertIn(result["protocolVersion"], SUPPORTED_PROTOCOL_VERSIONS)
        self.assertIn("tools", result["capabilities"])
        self.assertEqual(result["serverInfo"]["name"], "rustxng")
        self.assertIsInstance(result["serverInfo"]["version"], str)

    def test_an_unknown_proposed_version_still_gets_a_supported_one(self) -> None:
        message = initialize_request()
        message["params"]["protocolVersion"] = "1999-01-01"
        result = self.server.dispatch(message)["result"]
        self.assertIn(result["protocolVersion"], SUPPORTED_PROTOCOL_VERSIONS)

    def test_initialized_notification_is_acknowledged_silently(self) -> None:
        self.server.dispatch(initialize_request())
        self.assertIsNone(self.server.dispatch(notification("notifications/initialized")))
        self.assertTrue(self.server.initialized)


# ---------------------------------------------------------------------------
# Tests: tools/list schema compliance
# ---------------------------------------------------------------------------


class ToolSchemaTests(unittest.TestCase):
    def test_the_reference_tool_list_is_compliant(self) -> None:
        for tool in reference_tools():
            self.assertEqual(tool_schema_problems(tool), [], tool["name"])

    def test_the_rules_reject_an_open_or_nullable_schema(self) -> None:
        tool = reference_tools()[0]
        open_tool = json.loads(json.dumps(tool))
        open_tool["inputSchema"].pop("additionalProperties")
        self.assertTrue(tool_schema_problems(open_tool))

        nullable_tool = json.loads(json.dumps(tool))
        nullable_tool["inputSchema"]["properties"]["query"] = {"type": ["string", "null"]}
        self.assertTrue(tool_schema_problems(nullable_tool))

        hintless_tool = json.loads(json.dumps(tool))
        hintless_tool["annotations"] = {}
        self.assertTrue(tool_schema_problems(hintless_tool))

        no_output_tool = json.loads(json.dumps(tool))
        no_output_tool.pop("outputSchema")
        self.assertTrue(tool_schema_problems(no_output_tool))

    def test_every_tool_name_is_unique(self) -> None:
        names = [tool["name"] for tool in reference_tools()]
        self.assertEqual(len(names), len(set(names)))
        self.assertEqual(set(names), set(TOOL_NAMES))


# ---------------------------------------------------------------------------
# Tests: tools/call error mapping
# ---------------------------------------------------------------------------


class ToolCallErrorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.server = ReferenceMcpServer()

    def call(self, params: dict) -> dict:
        return _dispatch_safely(self.server, request(1, "tools/call", params))

    def test_an_unknown_tool_is_invalid_params(self) -> None:
        reply = self.call({"name": "download_everything", "arguments": {}})
        self.assertEqual(reply["error"]["code"], INVALID_PARAMS)
        self.assertEqual(jsonrpc_problems(reply), [])

    def test_a_missing_required_argument_is_invalid_params(self) -> None:
        reply = self.call({"name": "read_page", "arguments": {}})
        self.assertEqual(reply["error"]["code"], INVALID_PARAMS)

    def test_a_successful_call_returns_structured_content(self) -> None:
        reply = self.call({"name": "search", "arguments": {"query": "rust"}})
        result = reply["result"]
        self.assertFalse(result["isError"])
        self.assertEqual(result["structuredContent"]["query"], "rust")
        self.assertTrue(result["structuredContent"]["results"])
        self.assertEqual(result["content"][0]["type"], "text")


# ---------------------------------------------------------------------------
# Tests: Streamable HTTP compliance
# ---------------------------------------------------------------------------


class StreamableHttpTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mock = MockStreamableHttp().__enter__()
        cls.client = HttpClient(LOOPBACK, cls.mock.port, token=AUTH_TOKEN)
        cls.init_reply = None

    @classmethod
    def tearDownClass(cls) -> None:
        cls.mock.__exit__(None, None, None)

    def handshake(self) -> dict:
        """Initialize once: the order tests run in must not matter."""
        cls = type(self)
        if cls.init_reply is None:
            status, headers, text = cls.client.call(initialize_request())
            self.assertEqual(status, 200, text[:400])
            cls.init_reply = parse_rpc_body(headers, text)
            # Complete the handshake the transport requires before requests.
            status, _headers, text = cls.client.call(notification("notifications/initialized"))
            self.assertEqual(status, 202, text[:400])
        return cls.init_reply

    def test_initialize_round_trip(self) -> None:
        reply = self.handshake()
        self.assertEqual(jsonrpc_problems(reply), [])
        self.assertEqual(reply["id"], 1)
        self.assertIn("tools", reply["result"]["capabilities"])

    def test_initialize_issues_a_session_id(self) -> None:
        self.handshake()
        self.assertTrue(self.client.session_id)

    def test_a_request_without_the_session_id_is_refused(self) -> None:
        self.handshake()
        status, _headers, _text = self.client.post(request(9, "tools/list"), session_id="")
        self.assertEqual(status, 400)

    def test_a_foreign_host_header_is_refused(self) -> None:
        status, _headers, _text = self.client.post(initialize_request(), host="evil.example")
        self.assertEqual(status, 403)

    def test_a_missing_or_wrong_bearer_token_is_refused(self) -> None:
        self.assertEqual(self.client.post(initialize_request(), token="")[0], 401)
        self.assertEqual(self.client.post(initialize_request(), token="wrong")[0], 401)
        self.assertEqual(self.client.post(initialize_request(), token=AUTH_TOKEN)[0], 200)

    def test_accept_must_list_both_json_and_event_stream(self) -> None:
        self.assertEqual(self.client.post(initialize_request(), accept="application/json")[0], 406)
        self.assertEqual(self.client.post(initialize_request(), accept="text/event-stream")[0], 406)
        self.assertEqual(
            self.client.post(initialize_request(), accept="application/json, text/event-stream")[0], 200
        )

    def test_json_content_type_is_required(self) -> None:
        self.assertEqual(self.client.post(initialize_request(), content_type="text/plain")[0], 415)

    def test_a_notification_answers_202_with_no_body(self) -> None:
        self.handshake()
        status, _headers, text = self.client.call(notification("notifications/initialized"))
        self.assertEqual(status, 202)
        self.assertEqual(text.strip(), "")

    def test_get_is_not_allowed(self) -> None:
        status, headers, _text = self.client.post(None, method="GET", body="")
        self.assertEqual(status, 405)
        self.assertEqual(headers.get("allow"), "POST")

    def test_malformed_json_is_a_parse_error(self) -> None:
        status, headers, text = self.client.post(None, body="{not json")
        self.assertEqual(status, 400)
        self.assertEqual(parse_rpc_body(headers, text)["error"]["code"], PARSE_ERROR)

    def test_a_tools_call_answered_on_the_event_stream_is_readable(self) -> None:
        self.handshake()
        status, headers, text = self.client.call(
            request(4, "tools/call", {"name": "search", "arguments": {"query": "rust"}})
        )
        self.assertEqual(status, 200)
        self.assertIn("text/event-stream", headers.get("content-type", ""))
        reply = parse_rpc_body(headers, text)
        self.assertEqual(reply["id"], 4)
        self.assertEqual(reply["result"]["structuredContent"]["query"], "rust")

    def test_tools_list_over_http_is_schema_compliant(self) -> None:
        self.handshake()
        status, headers, text = self.client.call(request(5, "tools/list"))
        self.assertEqual(status, 200)
        reply = parse_rpc_body(headers, text)
        names = [tool["name"] for tool in reply["result"]["tools"]]
        self.assertEqual(set(names), set(TOOL_NAMES))
        for tool in reply["result"]["tools"]:
            self.assertEqual(tool_schema_problems(tool), [], tool["name"])

    def test_multiline_sse_frames_are_parsed_incrementally(self) -> None:
        self.handshake()
        self.mock.sse_multiline_tools = True
        try:
            status, _headers, reply = self.client.call_streaming(request(6, "tools/list"), 6)
        finally:
            self.mock.sse_multiline_tools = False
        self.assertEqual(status, 200)
        names = [tool["name"] for tool in reply["result"]["tools"]]
        self.assertEqual(set(names), set(TOOL_NAMES))

    def test_sse_reply_reader_reassembles_terminators_and_splits(self) -> None:
        reader = SseReplyReader(7)
        # CRLF, bare CR and CRLF-split-across-chunks frames in one stream.
        self.assertIsNone(reader.feed('event: message\ndata: {"id": 6, "res'))
        self.assertIsNone(reader.feed('ult": {}}\r\n\r\n'))
        self.assertIsNone(reader.feed('data: {"id": 8}\r\r'))
        reply = reader.feed('\ndata: {"id": 7, "result": {}}\n\n')
        self.assertEqual(reply, {"id": 7, "result": {}})

    def test_empty_priming_and_keepalive_frames_are_skipped(self) -> None:
        stream = (
            "data:\nid: 0/0\nretry: 3000\n\n"
            ": keep-alive\n\n"
            "data: \n\n"
            'id: 1/0\ndata: {"id": 7, "result": {}}\n\n'
        )
        reader = SseReplyReader(7)
        replies = [reply for char in stream if (reply := reader.feed(char)) is not None]
        self.assertEqual(replies, [{"id": 7, "result": {}}])
        headers = {"content-type": "text/event-stream"}
        self.assertEqual(parse_rpc_body(headers, stream), {"id": 7, "result": {}})
        with self.assertRaises(AssertionError):
            parse_rpc_body(headers, "data:\n\n")


# ---------------------------------------------------------------------------
# Tests: the same assertions against a live binary
# ---------------------------------------------------------------------------


class LiveStdioTests(unittest.TestCase):
    """stdio session with the real binary; skipped when RUSTXNG_BIN is unset."""

    session = None
    init_reply = None

    @classmethod
    def setUpClass(cls) -> None:
        cls.binary = binary_path()
        if not cls.binary:
            raise unittest.SkipTest("RUSTXNG_BIN is not set; build with `cargo build --bin rustxng`")
        cls.workdir = tempfile.mkdtemp(prefix="rustxng-mcp-interop-")
        # Each cleanup is registered the moment its resource exists, so a
        # failure part-way through setUpClass leaks nothing.
        cls.addClassCleanup(shutil.rmtree, cls.workdir, ignore_errors=True)
        cls.settings = os.path.join(cls.workdir, "settings.toml")
        write_settings(cls.settings, free_port(), http_enabled=False)
        cls.session = StdioSession(cls.binary, cls.settings, cls.workdir)
        cls.addClassCleanup(cls.session.close)

    def handshake(self) -> dict:
        """Initialize once per session: the order tests run in must not matter."""
        cls = type(self)
        if cls.init_reply is None:
            cls.session.send(initialize_request(1))
            cls.init_reply = cls.session.read(1)
            self.assertIsNotNone(cls.init_reply, "no initialize reply")
            cls.session.notify(notification("notifications/initialized"))
        return cls.init_reply

    def test_initialize_negotiates_the_protocol(self) -> None:
        reply = self.handshake()
        self.assertEqual(jsonrpc_problems(reply), [])
        self.assertEqual(reply["result"]["serverInfo"]["name"], "rustxng")
        self.assertIn("tools", reply["result"]["capabilities"])

    def test_tools_list_is_schema_compliant(self) -> None:
        self.handshake()
        self.session.send(request(2, "tools/list"))
        reply = self.session.read(2)
        self.assertIsNotNone(reply, "no tools/list reply")
        tools = reply["result"]["tools"]
        names = [tool["name"] for tool in tools]
        for expected in TOOL_NAMES:
            self.assertIn(expected, names)
        for tool in tools:
            self.assertEqual(tool_schema_problems(tool), [], tool["name"])

    def test_an_unknown_tool_is_a_json_rpc_error(self) -> None:
        self.handshake()
        self.session.send(request(3, "tools/call", {"name": "download_everything", "arguments": {}}))
        reply = self.session.read(3)
        self.assertIsNotNone(reply, "no tools/call reply")
        self.assertEqual(jsonrpc_problems(reply), [])
        self.assertEqual(reply["error"]["code"], INVALID_PARAMS)


class LiveStreamableHttpTests(unittest.TestCase):
    """Streamable HTTP against the real binary; skipped when RUSTXNG_BIN is unset."""

    server = None
    client = None
    init_reply = None
    negotiated_version = None

    @classmethod
    def setUpClass(cls) -> None:
        cls.binary = binary_path()
        if not cls.binary:
            raise unittest.SkipTest("RUSTXNG_BIN is not set; build with `cargo build --bin rustxng`")
        cls.workdir = tempfile.mkdtemp(prefix="rustxng-mcp-http-")
        cls.addClassCleanup(shutil.rmtree, cls.workdir, ignore_errors=True)
        engine = cls.enterClassContext(FakeMwmbl())
        cls.server = start_live_server(cls.binary, cls.workdir, engine.api_url)
        # Registered immediately: even a later failure in setUpClass stops
        # the process and closes the log handle.
        cls.addClassCleanup(cls.server.__exit__, None, None, None)
        cls.client = HttpClient(LOOPBACK, cls.server.port, token=AUTH_TOKEN)

    @classmethod
    def initialize_message(cls) -> dict:
        """A fresh initialize that replays the version the server chose."""
        message = initialize_request()
        if cls.negotiated_version is not None:
            message["params"]["protocolVersion"] = cls.negotiated_version
        return message

    def handshake(self) -> dict:
        cls = type(self)
        if cls.init_reply is None:
            status, headers, text = cls.client.call(initialize_request())
            self.assertEqual(status, 200, text[:400])
            cls.init_reply = parse_rpc_body(headers, text)
            cls.negotiated_version = cls.init_reply["result"]["protocolVersion"]
            # Complete the handshake before any request, as the transport
            # requires; the server answers 202 with no body.
            status, _headers, text = cls.client.call(notification("notifications/initialized"))
            self.assertEqual(status, 202, text[:400])
        return cls.init_reply

    def test_initialize_round_trip(self) -> None:
        reply = self.handshake()
        self.assertEqual(jsonrpc_problems(reply), [])
        self.assertEqual(reply["id"], 1)

    def test_initialize_issues_a_session_id(self) -> None:
        self.handshake()
        self.assertTrue(self.client.session_id)

    def test_the_handshake_replays_the_negotiated_version(self) -> None:
        self.handshake()
        # A second initialize with the negotiated version still works, which
        # is what a client must do when the server downgrades the protocol.
        status, _headers, text = self.client.post(self.initialize_message())
        self.assertEqual(status, 200, text[:400])

    def test_a_request_without_the_session_id_is_refused(self) -> None:
        self.handshake()
        self.assertEqual(self.client.post(request(9, "tools/list"), session_id="")[0], 400)

    def test_a_foreign_host_header_is_refused(self) -> None:
        self.assertEqual(self.client.post(self.initialize_message(), host="evil.example")[0], 403)

    def test_the_endpoint_requires_the_bearer_token(self) -> None:
        self.assertEqual(self.client.post(self.initialize_message(), token="")[0], 401)
        self.assertEqual(self.client.post(self.initialize_message(), token="wrong")[0], 401)

    def test_accept_must_list_both_json_and_event_stream(self) -> None:
        self.assertEqual(self.client.post(self.initialize_message(), accept="application/json")[0], 406)

    def test_tools_list_over_http_is_schema_compliant(self) -> None:
        self.handshake()
        status, headers, text = self.client.call(request(2, "tools/list"))
        self.assertEqual(status, 200, text[:400])
        tools = parse_rpc_body(headers, text)["result"]["tools"]
        for tool in tools:
            self.assertEqual(tool_schema_problems(tool), [], tool["name"])

    def test_a_tools_call_reply_arrives_incrementally(self) -> None:
        """The answer may be an event stream parsed frame by frame."""
        self.handshake()
        status, _headers, reply = self.client.call_streaming(
            request(3, "tools/call", {"name": "search", "arguments": {"query": "rust"}}), 3
        )
        self.assertEqual(status, 200)
        self.assertEqual(reply["result"]["structuredContent"]["query"], "rust")
        urls = [item["url"] for item in reply["result"]["structuredContent"]["results"]]
        self.assertIn(KNOWN_URL, urls)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="MCP interoperability tests.")
    parser.add_argument("--binary", help="run the live tests against this rustxng build")
    args, remaining = parser.parse_known_args(argv)
    if args.binary:
        # Resolve before any directory the tests change into.
        os.environ["RUSTXNG_BIN"] = str(Path(args.binary).resolve())
    program = unittest.main(argv=[sys.argv[0], *remaining], exit=False)
    return 0 if program.result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main())
