#!/usr/bin/env python3
"""Generate typed Python and TypeScript clients from the OpenAPI document.

The document is the contract `tools/test_openapi.py` already holds the server
to, so generated clients are derived from it rather than hand-written: every
documented path appears exactly once, and a spec change shows up as a client
change instead of silent drift.

Output is deterministic (no timestamps, no hash ordering) so `--check` can
gate a regenerated file in CI. Only `yaml` outside the standard library.

Usage:
    python tools/generate_clients.py --lang python --out clients/rustxng.py
    python tools/generate_clients.py --lang typescript --check
    python tools/generate_clients.py --lang python --out clients/rustxng.py --check  # drift gate
"""

from __future__ import annotations

import argparse
import py_compile
import re
import sys
import tempfile
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SPEC = ROOT / "docs" / "openapi.yaml"
HTTP_METHODS = ("get", "post", "put", "patch", "delete")
LANGUAGES = ("python", "typescript")
SCALARS = {"string": "str", "integer": "int", "number": "float", "boolean": "bool", "null": "None"}
TS_SCALARS = {
    "string": "string",
    "integer": "number",
    "number": "number",
    "boolean": "boolean",
    "null": "null",
}
PYTHON_KEYWORDS = frozenset(
    """
    False None True and as assert async await break class continue def del elif
    else except finally for from global if import in is lambda nonlocal not or
    pass raise return try while with yield
    """.split()
)
TS_KEYWORDS = frozenset(
    """
    break case catch class const continue debugger default delete do else enum
    export extends false finally for function if import in instanceof new null
    return super switch this throw true try typeof var void while with yield
    """.split()
)
# Built-in TypeScript type and utility names: an emitted interface must never
# shadow them, or `Record<string, unknown>` inside the same file stops working.
TS_RESERVED_TYPE_NAMES = frozenset(
    """
    Array Awaited Boolean Capitalize Error Exclude Extract Function Lowercase
    NonNullable Number Object Omit Partial Pick Promise Readonly ReadonlyArray
    Record Required ReturnType String Symbol Uncapitalize Uppercase
    """.split()
)
# Media types that answer with a sequence of events instead of one document.
STREAM_MEDIA_TYPES = ("text/event-stream", "application/x-ndjson")
# Request fields that switch such an operation from JSON to events.
STREAM_CONTROLS = ("stream", "stream_format")
_PY_IDENTIFIER = re.compile(r"[A-Za-z_][A-Za-z0-9_]*\Z")
_TS_IDENTIFIER = re.compile(r"[A-Za-z_$][A-Za-z0-9_$]*\Z")


class SpecError(RuntimeError):
    """The document cannot be turned into a client."""


# ---------------------------------------------------------------------------
# Reading the document
# ---------------------------------------------------------------------------


def load_spec(path: Path) -> dict:
    with path.open(encoding="utf-8") as handle:
        spec = yaml.safe_load(handle)
    if not isinstance(spec, dict) or "paths" not in spec:
        raise SpecError(f"{path} is not an OpenAPI document")
    return spec


def deref(node, spec: dict):
    """Follow a local `$ref`; other nodes are returned unchanged."""
    if isinstance(node, dict) and "$ref" in node:
        target = spec
        for part in str(node["$ref"]).lstrip("#/").split("/"):
            if not isinstance(target, dict) or part not in target:
                raise SpecError(f"unresolvable reference {node['$ref']!r}")
            target = target[part]
        return target
    return node


def component_name(node, spec: dict) -> str | None:
    """The component schema name a `$ref` points at, when it points at one."""
    if not isinstance(node, dict) or "$ref" not in node:
        return None
    reference = str(node["$ref"])
    if not reference.startswith("#/components/schemas/"):
        return None
    deref(node, spec)  # A dangling reference is an error, not a name.
    return reference.rsplit("/", 1)[-1]


def schema_type_names(schema: dict) -> list[str]:
    declared = schema.get("type")
    if isinstance(declared, list):
        return [str(item) for item in declared]
    return [declared] if declared else []


def is_nullable(schema: dict) -> bool:
    return "null" in schema_type_names(schema)


def non_null_schema(schema: dict) -> dict:
    """The schema with `null` stripped from its type list before recursing.

    A remaining multi-type union keeps its order (the first type wins when
    mapped); stripping first prevents a nullable union from recursing on
    itself forever.
    """
    names = [name for name in schema_type_names(schema) if name != "null"]
    if not names:
        return {**schema, "type": "null"}
    if len(names) == 1:
        return {**schema, "type": names[0]}
    return {**schema, "type": names}


def operations(spec: dict) -> list[dict]:
    """Every documented operation, in document order."""
    found = []
    for path, item in spec["paths"].items():
        for method in HTTP_METHODS:
            operation = item.get(method)
            if not operation:
                continue
            found.append(
                {
                    "path": path,
                    "method": method,
                    "operation": operation,
                    "name": operation_name(method, path, operation),
                }
            )
    return found


def operation_name(method: str, path: str, operation: dict) -> str:
    """`operationId` when present, else `{method}_{path}` with braces expanded."""
    given = operation.get("operationId")
    if given:
        return to_snake(str(given))
    expanded = re.sub(r"\{([^}]*)\}", r"by_\1", path)
    return to_snake(f"{method}_{expanded}")


def to_snake(name: str) -> str:
    cleaned = re.sub(r"[^0-9A-Za-z]+", "_", name).strip("_")
    cleaned = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", cleaned)
    return cleaned.lower() or "operation"


def to_camel(snake: str) -> str:
    parts = snake.split("_")
    return parts[0] + "".join(part[:1].upper() + part[1:] for part in parts[1:])


def safe_python(name: str) -> str:
    """A valid Python identifier, stable per input name."""
    if name in PYTHON_KEYWORDS or not _PY_IDENTIFIER.match(name):
        cleaned = re.sub(r"\W", "_", name)
        if not cleaned or cleaned[:1].isdigit():
            cleaned = f"_{cleaned}"
        if cleaned in PYTHON_KEYWORDS:
            cleaned = f"{cleaned}_"
        return cleaned
    return name


def typescript_type_name(name: str) -> str:
    """Component names colliding with built-in types get a Rustxng prefix."""
    return f"Rustxng{name}" if name in TS_RESERVED_TYPE_NAMES else name


def typescript_property(name: str) -> str:
    """An interface property, quoted whenever the wire name needs it."""
    if _TS_IDENTIFIER.match(name) and name not in TS_KEYWORDS:
        return name
    return json_string(name)


def parameters(operation: dict, spec: dict) -> list[dict]:
    """Resolved parameters, path parameters first, document order otherwise."""
    resolved = []
    for raw in operation.get("parameters", []):
        parameter = deref(raw, spec)
        resolved.append(
            {
                "name": str(parameter["name"]),
                "location": parameter.get("in", "query"),
                "required": bool(parameter.get("required", False)),
                "schema": deref(parameter.get("schema", {}), spec),
                "description": str(parameter.get("description", "")).strip(),
            }
        )
    resolved.sort(key=lambda item: item["location"] != "path")
    return resolved


def request_body(operation: dict, spec: dict) -> dict | None:
    body = operation.get("requestBody")
    if not body:
        return None
    body = deref(body, spec)
    content = body.get("content", {})
    if "application/json" in content:
        media_type, media = "application/json", content["application/json"]
    elif content:
        media_type, media = next(iter(content.items()))
    else:
        return None
    schema = media.get("schema", {})
    return {
        "schema": deref(schema, spec),
        "media_type": media_type,
        "required": bool(body.get("required", False)),
    }


def success_media(operation: dict, spec: dict) -> tuple[str, dict]:
    """The media type and raw schema of the first documented 2xx answer."""
    for status, response in operation.get("responses", {}).items():
        if not str(status).startswith("2"):
            continue
        response = deref(response, spec)
        content = response.get("content", {})
        if content:
            default = next(iter(content))
            media_type = "application/json" if "application/json" in content else default
            return media_type, content[media_type].get("schema", {})
        return "", {}
    return "", {}


def streams(operation: dict, spec: dict) -> bool:
    """True when the 2xx answer is JSON by default and events on request.

    One method cannot return both shapes, so such an operation gets a JSON
    method without the stream controls and a separate `*_stream` method.
    """
    for status, response in operation.get("responses", {}).items():
        if str(status).startswith("2"):
            content = deref(response, spec).get("content") or {}
            return "application/json" in content and any(
                media_type in content for media_type in STREAM_MEDIA_TYPES
            )
    return False


def body_stream_controls(body: dict | None) -> list[str]:
    """The stream controls a JSON request body declares."""
    properties = (body or {}).get("schema", {}).get("properties") or {}
    return [name for name in STREAM_CONTROLS if name in properties]


def success_schema(operation: dict, spec: dict) -> dict:
    return success_media(operation, spec)[1]


def accepted_error_statuses(operation: dict, spec: dict) -> list[int]:
    """Non-2xx answers documented with the same JSON schema as the 2xx one.

    Those statuses carry a regular answer (e.g. the 503 of /readyz), so the
    generated client decodes them instead of raising.
    """
    success_name = None
    for status, response in operation.get("responses", {}).items():
        if not str(status).startswith("2"):
            continue
        media = (deref(response, spec).get("content") or {}).get("application/json")
        if media and isinstance(media.get("schema"), dict) and "$ref" in media["schema"]:
            success_name = media["schema"]["$ref"].rsplit("/", 1)[-1]
            break
    if success_name is None:
        return []
    statuses = []
    for status, response in operation.get("responses", {}).items():
        if str(status).startswith("2"):
            continue
        media = (deref(response, spec).get("content") or {}).get("application/json")
        if media and isinstance(media.get("schema"), dict):
            name = media["schema"].get("$ref", "").rsplit("/", 1)[-1]
            if name == success_name:
                statuses.append(int(status))
    return statuses


def json_format_default(operation: dict, spec: dict) -> bool:
    """True when a `format` query parameter should default to `json`.

    The operation answers with a documented JSON schema (e.g. GET /search),
    so a client that parses the answer has to ask for JSON explicitly.
    """
    media_type, schema = success_media(operation, spec)
    if media_type != "application/json" or not schema:
        return False
    for param in parameters(operation, spec):
        if param["location"] == "query" and param["name"] == "format":
            values = param["schema"].get("enum")
            return isinstance(values, list) and "json" in values
    return False


def component_schemas(spec: dict) -> dict:
    return (spec.get("components") or {}).get("schemas") or {}


def base_url(spec: dict) -> str:
    servers = spec.get("servers") or []
    if servers and servers[0].get("url"):
        return str(servers[0]["url"])
    return "http://127.0.0.1:29483"


# ---------------------------------------------------------------------------
# Python rendering
# ---------------------------------------------------------------------------


def python_type(schema: dict, spec: dict) -> str:
    schema = schema or {}
    named = component_name(schema, spec)
    if named:
        return named
    if is_nullable(schema):
        return f"Optional[{python_type(non_null_schema(schema), spec)}]"
    names = schema_type_names(schema)
    kind = names[0] if names else None
    if kind == "array":
        return f"List[{python_type(schema.get('items') or {}, spec)}]"
    if kind == "object" or "properties" in schema or "additionalProperties" in schema:
        extra = schema.get("additionalProperties")
        if not schema.get("properties") and isinstance(extra, dict):
            return f"Dict[str, {python_type(extra, spec)}]"
        return "Dict[str, Any]"
    return SCALARS.get(kind, "Any")


def python_response_type(operation: dict, spec: dict) -> str:
    """The 2xx `$ref` schema name when there is one, else the mapped type."""
    _media_type, schema = success_media(operation, spec)
    named = component_name(schema, spec)
    if named:
        return named
    return python_type(deref(schema, spec), spec)


def python_return_expr(operation: dict, spec: dict) -> str:
    """The expression turning the parsed payload into the annotated type."""
    _media_type, schema = success_media(operation, spec)
    named = component_name(schema, spec)
    if named:
        return f"{named}.from_dict(payload)"
    items = schema.get("items") if schema_type_names(deref(schema, spec)) == ["array"] else None
    item_name = component_name(items, spec) if items else None
    if item_name:
        return f"[{item_name}.from_dict(item) for item in (payload or [])]"
    return "payload"


def python_field_expr(field: str, field_schema: dict, spec: dict) -> str:
    """A `from_dict` keyword argument converting nested component schemas."""
    attr = safe_python(field)
    named = component_name(field_schema, spec)
    if named:
        return (
            f"{attr}={named}.from_dict(data.get({field!r})) "
            f"if data.get({field!r}) is not None else None"
        )
    items = field_schema.get("items")
    item_name = component_name(items, spec) if items else None
    if item_name:
        return f"{attr}=[{item_name}.from_dict(item) for item in (data.get({field!r}) or [])]"
    return f"{attr}=data.get({field!r})"


def enum_note(schema: dict) -> str:
    values = schema.get("enum")
    if not isinstance(values, list) or not values:
        return ""
    return first_line("one of: " + ", ".join(str(value) for value in values))


def render_python(spec: dict) -> str:
    info = spec.get("info") or {}
    schemas = component_schemas(spec)
    lines = [
        '"""Typed client for the RustXNG HTTP API.',
        "",
        f"Generated from {info.get('title', 'the OpenAPI document')} version "
        f"{info.get('version', 'unknown')} by tools/generate_clients.py.",
        "Do not edit: regenerate from docs/openapi.yaml.",
        '"""',
        "",
        "from __future__ import annotations",
        "",
        "import json",
        "import urllib.error",
        "import urllib.parse",
        "import urllib.request",
        "from dataclasses import dataclass",
        "from typing import Any, Dict, Iterator, List, Optional",
        "",
        f'DEFAULT_BASE_URL = "{base_url(spec)}"',
        f"STREAM_MEDIA_TYPES = {STREAM_MEDIA_TYPES!r}",
        "",
    ]
    for name, schema in schemas.items():
        schema = deref(schema, spec)
        required = [field for field in schema.get("required", []) if field in schema.get("properties", {})]
        optional = [field for field in schema.get("properties", {}) if field not in required]
        lines += ["", "", "@dataclass", f"class {name}:"]
        description = schema.get("description")
        if description:
            lines.append(f'    """{first_line(description)}"""')
        # Required fields come first: a dataclass cannot default before a
        # required field, and the spec order of each group is preserved.
        for field in required + optional:
            field_schema = schema["properties"][field]
            annotation = python_type(field_schema, spec)
            if field not in required:
                annotation = f"Optional[{annotation}]" if not annotation.startswith("Optional[") else annotation
                lines.append(f"    {safe_python(field)}: {annotation} = None")
            else:
                lines.append(f"    {safe_python(field)}: {annotation}")
        if not required and not optional:
            lines.append("    pass")
        lines += [
            "",
            "    @classmethod",
            f'    def from_dict(cls, data: Dict[str, Any]) -> "{name}":',
        ]
        if not required and not optional:
            lines.append("        return cls()")
        else:
            lines.append("        return cls(")
            for field in required + optional:
                lines.append(f"        {python_field_expr(field, schema['properties'][field], spec)},")
            lines.append("        )")

    lines += [
        "",
        "",
        "class RustxngClient:",
        '    """One method per documented operation."""',
        "",
        "    def __init__(",
        "        self,",
        "        base_url: str = DEFAULT_BASE_URL,",
        "        timeout: float = 30.0,",
        "    ) -> None:",
        "        self.base_url = base_url.rstrip('/')",
        "        self.timeout = timeout",
        "",
        "    def _prepare(",
        "        self,",
        "        method: str,",
        "        path: str,",
        "        query: Optional[Dict[str, Any]],",
        "        body: Any,",
        "        accept: str,",
        "        content_type: str = 'application/json',",
        "    ) -> urllib.request.Request:",
        "        pairs = [(key, value) for key, value in (query or {}).items() if value is not None]",
        "        url = self.base_url + path",
        "        if pairs:",
        "            url += '?' + urllib.parse.urlencode(pairs, doseq=True)",
        "        data = None",
        "        headers = {'accept': accept}",
        "        if body is not None:",
        "            if content_type == 'application/x-www-form-urlencoded':",
        "                data = urllib.parse.urlencode(body, doseq=True).encode('utf-8')",
        "            else:",
        "                data = json.dumps(body).encode('utf-8')",
        "            headers['content-type'] = content_type",
        "        return urllib.request.Request(url, data=data, headers=headers, method=method)",
        "",
        "    def _request(",
        "        self,",
        "        method: str,",
        "        path: str,",
        "        query: Optional[Dict[str, Any]] = None,",
        "        body: Any = None,",
        "        content_type: str = 'application/json',",
        "        accepted: Optional[List[int]] = None,",
        "    ) -> Any:",
        '        """Send one request; non-2xx raises urllib.error.HTTPError.',
        "",
        "        A status in `accepted` answers with the same schema as the 2xx",
        "        one, so its body is decoded like a regular answer instead.",
        '"""',
        "        request = self._prepare(method, path, query, body, 'application/json', content_type)",
        "        try:",
        "            with urllib.request.urlopen(request, timeout=self.timeout) as response:",
        "                payload = response.read()",
        "                response_type = response.headers.get('content-type', '')",
        "        except urllib.error.HTTPError as error:",
        "            if accepted is None or error.code not in accepted:",
        "                raise",
        "            with error:",
        "                payload = error.read()",
        "                response_type = error.headers.get('content-type', '')",
        "        if any(kind in response_type for kind in STREAM_MEDIA_TYPES):",
        "            raise ValueError(f'{method} {path} answered with events; use its *_stream method')",
        "        if payload and 'json' in response_type:",
        "            return json.loads(payload.decode('utf-8'))",
        "        return payload.decode('utf-8', 'replace')",
        "",
        "    def _stream(",
        "        self,",
        "        method: str,",
        "        path: str,",
        "        query: Optional[Dict[str, Any]] = None,",
        "        body: Any = None,",
        "    ) -> Iterator[Dict[str, Any]]:",
        '        """Yield the parsed events of an SSE or NDJSON answer.',
        "",
        "        `timeout` bounds the wait for each read, not the whole stream, and",
        "        closing the iterator closes the connection.",
        '        """',
        "        request = self._prepare(method, path, query, body, ', '.join(STREAM_MEDIA_TYPES))",
        "        with urllib.request.urlopen(request, timeout=self.timeout) as response:",
        "            response_type = response.headers.get('content-type', '')",
        "            if not any(kind in response_type for kind in STREAM_MEDIA_TYPES):",
        "                raise ValueError(f'{method} {path} did not answer with events')",
        "            framed = 'text/event-stream' in response_type",
        "            data_lines: List[str] = []",
        "            for raw in response:",
        "                line = raw.decode('utf-8').rstrip('\\r\\n')",
        "                if not framed:",
        "                    if line.strip():",
        "                        yield json.loads(line)",
        "                elif line.startswith('data:'):",
        "                    data_lines.append(line[len('data:'):])",
        "                elif not line:",
        "                    event = '\\n'.join(data_lines)",
        "                    data_lines = []",
        "                    if event.strip():",
        "                        yield json.loads(event)",
    ]

    for item in operations(spec):
        lines += render_python_operation(item, spec)
        if streams(item["operation"], spec):
            lines += render_python_operation(item, spec, streaming=True)
    return "\n".join(lines) + "\n"


def render_python_operation(item: dict, spec: dict, streaming: bool = False) -> list[str]:
    """One client method, or with `streaming` its variant that yields events."""
    path = item["path"]
    params = parameters(item["operation"], spec)
    body = request_body(item["operation"], spec)
    path_params = [param for param in params if param["location"] == "path"]
    query_params = [param for param in params if param["location"] != "path"]
    splits = streams(item["operation"], spec)
    query_controls = [param["name"] for param in query_params if param["name"] in STREAM_CONTROLS]
    if splits:
        hidden = ("stream",) if streaming else STREAM_CONTROLS
        query_params = [param for param in query_params if param["name"] not in hidden]
    format_default = json_format_default(item["operation"], spec)
    accepted = accepted_error_statuses(item["operation"], spec)
    summary = first_line(item["operation"].get("summary", ""))
    name = f"{item['name']}_stream" if streaming else item["name"]
    signature = [f"    def {name}(", "        self,"]
    for param in path_params:
        signature.append(f"        {safe_python(param['name'])}: {python_type(param['schema'], spec)},")
    if body is not None:
        required = "" if body["required"] else " = None"
        body_type = python_type(body["schema"], spec) if body["schema"] else "Dict[str, Any]"
        if not body["required"]:
            body_type = f"Optional[{body_type}]"
        signature.append(f"        body: {body_type}{required},")
    if query_params:
        signature.append("        *,")
    for param in query_params:
        annotation = python_type(param["schema"], spec)
        if param["required"]:
            signature.append(f"        {safe_python(param['name'])}: {annotation},")
        else:
            if not annotation.startswith("Optional["):
                annotation = f"Optional[{annotation}]"
            signature.append(f"        {safe_python(param['name'])}: {annotation} = None,")
    returned = "Iterator[Dict[str, Any]]" if streaming else python_response_type(item["operation"], spec)
    signature.append(f"    ) -> {returned}:")
    lines = [""] + signature
    doc = f"{summary} ({item['method'].upper()} {path})." if summary else f"{item['method'].upper()} {path}."
    lines.append(f'        """{doc}')
    if streaming:
        lines.append("        Yields each event as a dict whose `type` names its kind.")
    elif splits:
        lines.append(f"        Answers once, as JSON; {name}_stream yields events instead.")
    for param in query_params:
        note = enum_note(param["schema"]) or first_line(param["description"])
        if note:
            lines.append(f"        {param['name']}: {note}")
    if format_default:
        lines.append("        format: defaults to json, the documented answer format")
    lines.append('        """')
    body_controls = body_stream_controls(body) if splits else []
    if body_controls and not streaming:
        lines += [
            f"        if body and any(body.get(name) for name in {tuple(body_controls)!r}):",
            f"            raise ValueError('{name} answers with JSON; use {name}_stream for events')",
        ]

    if path_params:
        pieces: list[str] = []
        cursor = 0
        for match in re.finditer(r"\{([^}]*)\}", path):
            pieces.append(repr(path[cursor : match.start()]))
            pieces.append(f"urllib.parse.quote(str({safe_python(match.group(1))}), safe='')")
            cursor = match.end()
        pieces.append(repr(path[cursor:]))
        lines.append("        path = " + " + ".join(pieces))
        path_expression = "path"
    else:
        path_expression = repr(path)
    forced = streaming and "stream" in query_controls
    if query_params or forced:
        lines.append("        query = {")
        for param in query_params:
            if param["name"] == "format" and format_default:
                lines.append("            'format': format if format is not None else 'json',")
            else:
                lines.append(f"            {param['name']!r}: {safe_python(param['name'])},")
        if forced:
            lines.append("            'stream': '1',")
        lines.append("        }")
        query_expression = "query"
    else:
        query_expression = "None"
    arguments = [repr(item["method"].upper()), path_expression, query_expression]
    if streaming:
        if body is not None:
            arguments.append("{**(body or {}), 'stream': True}" if "stream" in body_controls else "body")
        lines.append(f"        return self._stream({', '.join(arguments)})")
        return lines
    if body is not None:
        arguments.append("body")
        if body["media_type"] != "application/json":
            arguments.append(repr(body["media_type"]))
    elif accepted:
        arguments.append("None")
    if accepted:
        arguments.append(f"accepted={accepted}")
    lines.append(f"        payload = self._request({', '.join(arguments)})")
    lines.append(f"        return {python_return_expr(item['operation'], spec)}")
    return lines


def first_line(text: str) -> str:
    """A docstring-safe single line: quotes removed, whitespace collapsed."""
    line = " ".join(str(text).split())
    return line.replace('"""', "'''").replace("\\", "/")


# ---------------------------------------------------------------------------
# TypeScript rendering
# ---------------------------------------------------------------------------


def typescript_type(schema: dict, spec: dict) -> str:
    schema = schema or {}
    named = component_name(schema, spec)
    if named:
        return typescript_type_name(named)
    if is_nullable(schema):
        return f"{typescript_type(non_null_schema(schema), spec)} | null"
    names = schema_type_names(schema)
    kind = names[0] if names else None
    values = schema.get("enum")
    if kind == "array":
        return f"Array<{typescript_type(schema.get('items') or {}, spec)}>"
    if kind == "object" or "properties" in schema or "additionalProperties" in schema:
        extra = schema.get("additionalProperties")
        if not schema.get("properties") and isinstance(extra, dict):
            return f"Record<string, {typescript_type(extra, spec)}>"
        return "Record<string, unknown>"
    if isinstance(values, list) and values and kind in ("string", "integer", "number"):
        return " | ".join(json_string(str(value)) if kind == "string" else str(value) for value in values)
    return TS_SCALARS.get(kind, "unknown")


def typescript_response_type(operation: dict, spec: dict) -> str:
    _media_type, schema = success_media(operation, spec)
    named = component_name(schema, spec)
    if named:
        return typescript_type_name(named)
    return typescript_type(deref(schema, spec), spec)


def typescript_body_type(operation: dict, spec: dict) -> str:
    """The request body type: its component interface when it names one."""
    body = request_body(operation, spec)
    if body is None or not body["schema"]:
        return "unknown"
    if not body_stream_controls(body):
        return typescript_type(body["schema"], spec)
    content = deref(operation["requestBody"], spec)["content"]
    return typescript_type(content[body["media_type"]]["schema"], spec)


def render_typescript(spec: dict) -> str:
    info = spec.get("info") or {}
    schemas = component_schemas(spec)
    lines = [
        "/**",
        " * Typed client for the RustXNG HTTP API.",
        " *",
        f" * Generated from {ts_comment(str(info.get('title', 'the OpenAPI document')))}",
        f" * version {ts_comment(str(info.get('version', 'unknown')))} by tools/generate_clients.py.",
        " * Do not edit: regenerate from docs/openapi.yaml.",
        " */",
        "",
        f'export const DEFAULT_BASE_URL = "{base_url(spec)}";',
        f"const STREAM_MEDIA_TYPES = [{', '.join(map(json_string, STREAM_MEDIA_TYPES))}];",
        "",
        "/** One event of a streamed answer; `type` names its kind. */",
        "export interface RustxngStreamEvent {",
        "  type: string;",
        "  [key: string]: unknown;",
        "}",
        "",
        "export interface HttpClientOptions {",
        "  baseUrl?: string;",
        "  timeoutMs?: number;",
        "  headers?: Record<string, string>;",
        "  fetch?: typeof globalThis.fetch;",
        "}",
        "",
    ]
    for name, schema in schemas.items():
        schema = deref(schema, spec)
        required = set(schema.get("required", []))
        lines.append(f"export interface {typescript_type_name(name)} {{")
        if schema.get("description"):
            lines.append(f"  /** {ts_comment(schema['description'])} */")
        for field, field_schema in (schema.get("properties") or {}).items():
            marker = "" if field in required else "?"
            lines.append(
                f"  {typescript_property(field)}{marker}: {typescript_type(field_schema, spec)};"
            )
        if not schema.get("properties"):
            lines.append("  [key: string]: unknown;")
        lines += ["}", ""]

    for item in operations(spec):
        params = [param for param in parameters(item["operation"], spec) if param["location"] != "path"]
        path_params = [param for param in parameters(item["operation"], spec) if param["location"] == "path"]
        body = request_body(item["operation"], spec)
        if path_params:
            lines.append(f"export interface {pascal(item['name'])}PathParams {{")
            for param in path_params:
                lines.append(
                    f"  {typescript_property(param['name'])}: {typescript_type(param['schema'], spec)};"
                )
            lines += ["}", ""]
        splits = streams(item["operation"], spec)
        variants = [("", STREAM_CONTROLS if splits else ())]
        if splits:
            variants.append(("Stream", ("stream",)))
        for suffix, hidden in variants:
            if params:
                lines.append(f"export interface {pascal(item['name'])}{suffix}Params {{")
                for param in params:
                    if param["name"] in hidden:
                        continue
                    marker = "" if param["required"] else "?"
                    lines.append(
                        f"  {typescript_property(param['name'])}{marker}: {typescript_type(param['schema'], spec)};"
                    )
                lines += ["}", ""]
            if body is not None:
                body_type = typescript_body_type(item["operation"], spec)
                omitted = [name for name in body_stream_controls(body) if name in hidden]
                if omitted:
                    body_type = f"Omit<{body_type}, {' | '.join(map(json_string, omitted))}>"
                lines += [f"export type {pascal(item['name'])}{suffix}Body = {body_type};", ""]

    lines += [
        "export class RustxngClient {",
        "  private readonly baseUrl: string;",
        "  private readonly options: HttpClientOptions;",
        "",
        "  constructor(options: HttpClientOptions = {}) {",
        "    this.options = options;",
        '    this.baseUrl = (options.baseUrl ?? DEFAULT_BASE_URL).replace(/\\/$/, "");',
        "  }",
        "",
        "  private async send(",
        "    method: string,",
        "    path: string,",
        "    params: object,",
        "    body: unknown,",
        "    signal: AbortSignal,",
        "    options: { contentType?: string; accepted?: number[]; accept?: string } = {},",
        "  ): Promise<Response> {",
        "    const url = new URL(this.baseUrl + path);",
        "    for (const [key, value] of Object.entries(params)) {",
        "      if (value === undefined || value === null) continue;",
        "      if (Array.isArray(value)) {",
        '        for (const item of value) url.searchParams.append(key, String(item));',
        "      } else {",
        "        url.searchParams.set(key, String(value));",
        "      }",
        "    }",
        "    const headers: Record<string, string> = {",
        '      accept: "application/json",',
        "      ...(body === undefined",
        "        ? {}",
        '        : { "content-type": options.contentType ?? "application/json" }),',
        "      ...(this.options.headers ?? {}),",
        "      ...(options.accept ? { accept: options.accept } : {}),",
        "    };",
        "    let encodedBody: string | undefined;",
        "    if (body !== undefined) {",
        '      if (options.contentType === "application/x-www-form-urlencoded") {',
        "        const form = new URLSearchParams();",
        "        for (const [key, value] of Object.entries(body as Record<string, unknown>)) {",
        "          if (value !== undefined && value !== null) form.append(key, String(value));",
        "        }",
        "        encodedBody = form.toString();",
        "      } else {",
        "        encodedBody = JSON.stringify(body);",
        "      }",
        "    }",
        "    const send = this.options.fetch ?? globalThis.fetch;",
        "    const response = await send(url, {",
        "      method,",
        "      headers,",
        "      body: encodedBody,",
        "      signal,",
        "    });",
        "    if (!response.ok && !(options.accepted?.includes(response.status) ?? false)) {",
        "      throw new Error(`RustXNG ${method} ${path} failed with ${response.status}`);",
        "    }",
        "    return response;",
        "  }",
        "",
        "  private async request<T>(",
        "    method: string,",
        "    path: string,",
        "    params: object = {},",
        "    body?: unknown,",
        "    options: { contentType?: string; accepted?: number[] } = {},",
        "  ): Promise<T> {",
        "    const signal = AbortSignal.timeout(this.options.timeoutMs ?? 30000);",
        "    const response = await this.send(method, path, params, body, signal, options);",
        '    const contentType = response.headers.get("content-type") ?? "";',
        "    if (STREAM_MEDIA_TYPES.some((type) => contentType.includes(type))) {",
        "      await response.body?.cancel();",
        "      throw new Error(`${method} ${path} answered with events; use its Stream method`);",
        "    }",
        '    if (contentType.includes("application/json")) {',
        "      return (await response.json()) as T;",
        "    }",
        "    return (await response.text()) as unknown as T;",
        "  }",
        "",
        "  /**",
        "   * Yields the parsed events of an SSE or NDJSON answer. The timeout covers",
        "   * the response headers only; leaving the loop closes the connection.",
        "   */",
        "  private async *stream(",
        "    method: string,",
        "    path: string,",
        "    params: object,",
        "    body?: unknown,",
        "  ): AsyncGenerator<RustxngStreamEvent, void, undefined> {",
        "    const abort = new AbortController();",
        "    const timer = setTimeout(() => abort.abort(), this.options.timeoutMs ?? 30000);",
        "    try {",
        "      const response = await this.send(method, path, params, body, abort.signal, {",
        '        accept: STREAM_MEDIA_TYPES.join(", "),',
        "      });",
        "      clearTimeout(timer);",
        '      const contentType = response.headers.get("content-type") ?? "";',
        "      if (!response.body || !STREAM_MEDIA_TYPES.some((type) => contentType.includes(type))) {",
        "        throw new Error(`${method} ${path} did not answer with events`);",
        "      }",
        '      const framed = contentType.includes("text/event-stream");',
        "      const reader = response.body.getReader();",
        "      const decoder = new TextDecoder();",
        '      let buffer = "";',
        "      let data: string[] = [];",
        "      for (;;) {",
        "        const { done, value } = await reader.read();",
        '        buffer += done ? decoder.decode() + "\\n" : decoder.decode(value, { stream: true });',
        '        const lines = buffer.split("\\n");',
        '        buffer = lines.pop() ?? "";',
        "        for (const raw of lines) {",
        '          const line = raw.endsWith("\\r") ? raw.slice(0, -1) : raw;',
        "          if (!framed) {",
        "            if (line.trim()) yield JSON.parse(line) as RustxngStreamEvent;",
        '          } else if (line.startsWith("data:")) {',
        "            data.push(line.slice(5));",
        '          } else if (line === "") {',
        '            const event = data.join("\\n");',
        "            data = [];",
        "            if (event.trim()) yield JSON.parse(event) as RustxngStreamEvent;",
        "          }",
        "        }",
        "        if (done) return;",
        "      }",
        "    } finally {",
        "      clearTimeout(timer);",
        "      abort.abort();",
        "    }",
        "  }",
    ]
    for item in operations(spec):
        lines += render_typescript_operation(item, spec)
        if streams(item["operation"], spec):
            lines += render_typescript_operation(item, spec, streaming=True)
    lines += ["}", ""]
    return "\n".join(lines) + "\n"


def render_typescript_operation(item: dict, spec: dict, streaming: bool = False) -> list[str]:
    """One client method, or with `streaming` its variant that yields events."""
    path = item["path"]
    params = [param for param in parameters(item["operation"], spec) if param["location"] != "path"]
    path_params = [param for param in parameters(item["operation"], spec) if param["location"] == "path"]
    body = request_body(item["operation"], spec)
    format_default = json_format_default(item["operation"], spec)
    accepted = accepted_error_statuses(item["operation"], spec)
    body_controls = body_stream_controls(body) if streams(item["operation"], spec) else []
    suffix = "Stream" if streaming else ""
    name = to_camel(item["name"]) + suffix
    args = []
    if path_params:
        args.append(f"path: {pascal(item['name'])}PathParams")
    if params:
        # A parameter object with required fields has no default: the
        # caller must supply it, or tsc rightly rejects the call.
        has_required = any(param["required"] for param in params)
        args.append(f"params: {pascal(item['name'])}{suffix}Params{'' if has_required else ' = {}'}")
    if body is not None:
        marker = "" if body["required"] else "?"
        args.append(f"body{marker}: {pascal(item['name'])}{suffix}Body")
    returned = typescript_response_type(item["operation"], spec)
    target = path
    for param in path_params:
        target = target.replace("{" + param["name"] + "}", "${encodeURIComponent(path." + param["name"] + ")}")
    path_expression = "`" + target + "`" if path_params else json_string(path)
    method = item["method"].upper()
    if streaming:
        forced = any(param["name"] == "stream" for param in params)
        query = '{ ...params, stream: "1" }' if forced else "params" if params else "{}"
        sent = "{ ...body, stream: true }" if "stream" in body_controls else "body"
        return [
            "",
            "  /** Like the method without the suffix, yielding events as they arrive. */",
            f"  {name}({', '.join(args)}): AsyncGenerator<RustxngStreamEvent, void, undefined> {{",
            f'    return this.stream("{method}", {path_expression}, {query}'
            + (f", {sent});" if body is not None else ");"),
            "  }",
        ]
    lines = ["", f"  async {name}({', '.join(args)}): Promise<{returned}> {{"]
    if body_controls:
        # Omit<> does not stop a wider object from carrying the fields.
        lines += [
            f"    const controls = (body ?? {{}}) as {{ {'; '.join(f'{field}?: unknown' for field in body_controls)} }};",
            f"    if ({' || '.join(f'controls.{field}' for field in body_controls)}) {{",
            f'      throw new Error("{name} answers with JSON; use {name}Stream for events");',
            "    }",
        ]
    if format_default:
        query_expression = '{ ...params, format: params.format ?? "json" }'
    elif params:
        query_expression = "params"
    else:
        query_expression = "{}"
    call_options = []
    if body is not None and body["media_type"] != "application/json":
        call_options.append(f'contentType: "{body["media_type"]}"')
    if accepted:
        call_options.append(f"accepted: {accepted}")
    options_expression = f"{{ {', '.join(call_options)} }}" if call_options else "{}"
    body_expression = "body" if body is not None else "undefined"
    lines.append(
        f'    return this.request<{returned}>("{method}", {path_expression}, '
        f"{query_expression}, {body_expression}, {options_expression});"
    )
    lines.append("  }")
    return lines


def pascal(name: str) -> str:
    return "".join(part[:1].upper() + part[1:] for part in name.split("_"))


def json_string(value: str) -> str:
    """A double-quoted literal, so generated TypeScript keeps one quote style."""
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def ts_comment(text: str) -> str:
    """A single line safe inside a `/** ... */` doc comment."""
    return first_line(text).replace("*/", "* /")


# ---------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------


def check_python(code: str) -> list[str]:
    """Byte-compile the stub: it has to import as written, not just parse."""
    with tempfile.TemporaryDirectory() as directory:
        target = Path(directory) / "generated_client.py"
        target.write_text(code, encoding="utf-8")
        try:
            py_compile.compile(str(target), cfile=str(target) + "c", doraise=True)
        except py_compile.PyCompileError as error:
            return [f"python does not compile: {error.msg.strip()}"]
    return []


def check_typescript(code: str, spec: dict) -> list[str]:
    """Structural checks only: no TypeScript compiler is assumed present."""
    problems = []
    if not code.endswith("\n"):
        problems.append("typescript does not end with a newline")
    balance = _delimiter_balance(code)
    if balance:
        problems.append(f"typescript has unbalanced delimiters: {balance}")
    for name in component_schemas(spec):
        if f"export interface {typescript_type_name(name)} " not in code:
            problems.append(f"typescript lacks interface {typescript_type_name(name)}")
    for item in operations(spec):
        if f"async {to_camel(item['name'])}(" not in code:
            problems.append(f"typescript lacks method {to_camel(item['name'])}")
        if item["path"] not in code:
            problems.append(f"typescript lacks path {item['path']}")
    return problems


def _delimiter_balance(code: str) -> str | None:
    """The first unmatched delimiter in code outside string literals."""
    pairs = {")": "(", "]": "[", "}": "{"}
    stack: list[str] = []
    quote: str | None = None
    index = 0
    while index < len(code):
        char = code[index]
        if quote:
            if char == "\\":
                index += 2
                continue
            if char == quote:
                quote = None
        elif char in "\"'`":
            quote = char
        elif char in "([{":
            stack.append(char)
        elif char in ")]}":
            if not stack or stack.pop() != pairs[char]:
                return f"unexpected {char} at offset {index}"
        index += 1
    return f"unclosed {stack[-1]}" if stack else None


def check_output(code: str, language: str, spec: dict) -> list[str]:
    return check_python(code) if language == "python" else check_typescript(code, spec)


def render(spec: dict, language: str) -> str:
    return render_python(spec) if language == "python" else render_typescript(spec)


def generate(spec_path: Path, language: str) -> str:
    return render(load_spec(spec_path), language)


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate typed clients from an OpenAPI 3.1 document."
    )
    parser.add_argument("--spec", default=str(DEFAULT_SPEC), help="OpenAPI document (YAML)")
    parser.add_argument("--lang", choices=LANGUAGES, default="python", help="target language")
    parser.add_argument("--out", help="write the client here instead of stdout")
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify the generated code only; with --out, compare instead of writing",
    )
    args = parser.parse_args(argv)

    try:
        spec = load_spec(Path(args.spec))
        code = render(spec, args.lang)
    except (OSError, SpecError, yaml.YAMLError) as error:
        print(f"generate_clients: {error}", file=sys.stderr)
        return 2
    problems = check_output(code, args.lang, spec)
    if problems:
        for problem in problems:
            print(f"generate_clients: {problem}", file=sys.stderr)
        return 1

    if args.check:
        if args.out:
            # Drift gate: never overwrite; a mismatched file is a failure.
            target = Path(args.out)
            if not target.is_file():
                print(f"generate_clients: {target} does not exist", file=sys.stderr)
                return 1
            if target.read_text(encoding="utf-8") != code:
                print(
                    f"generate_clients: {target} is out of date; regenerate without --check",
                    file=sys.stderr,
                )
                return 1
        print(
            f"{args.lang} client check ok: {len(operations(spec))} operations, "
            f"{len(component_schemas(spec))} schemas"
        )
        return 0

    if args.out:
        target = Path(args.out)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(code, encoding="utf-8", newline="\n")
        print(f"{args.lang} client written to {target}", file=sys.stderr)
    else:
        sys.stdout.write(code)
    return 0


if __name__ == "__main__":
    sys.exit(main())
