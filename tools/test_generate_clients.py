"""Tests for tools/generate_clients.py.

The generated clients are the contract in docs/openapi.yaml turned into code,
so every test here compares against the document rather than a fixture: a new
path in the spec must appear in both clients, the Python client must stay
importable and return typed instances, and the TypeScript client must pass a
real `tsc --noEmit` strict compile whenever a compiler is available.
"""

from __future__ import annotations

import ast
import contextlib
import io
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import ModuleType

import yaml

import generate_clients

ROOT = Path(__file__).resolve().parent.parent
SPEC_PATH = ROOT / "docs" / "openapi.yaml"
SPEC = yaml.safe_load(SPEC_PATH.read_text(encoding="utf-8"))
PATHS = list(SPEC["paths"])
SCHEMAS = list(SPEC["components"]["schemas"])

PYTHON_CLIENT = generate_clients.generate(SPEC_PATH, "python")
TYPESCRIPT_CLIENT = generate_clients.generate(SPEC_PATH, "typescript")

# A spec exercising every sanitization rule: reserved TS names, identifiers
# that are not valid in either language, quotes, `*/` and nullable unions.
HOSTILE_SPEC = {
    "openapi": "3.1.0",
    "info": {"title": "Hostile */ names 'quote' \"end\"", "version": "1"},
    "servers": [{"url": "http://127.0.0.1:29483"}],
    "paths": {
        "/things": {
            "get": {
                "summary": "Things",
                "parameters": [
                    {"name": "x-rate-limit", "in": "query", "schema": {"type": "integer"}},
                    {"name": "123search", "in": "query", "schema": {"type": "string"}},
                    {
                        "name": "format",
                        "in": "query",
                        "schema": {"type": "string", "enum": ["json", "csv"]},
                    },
                ],
                "responses": {
                    "200": {
                        "description": "ok",
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/Record"}
                            }
                        },
                    }
                },
            }
        }
    },
    "components": {
        "schemas": {
            "Record": {
                "type": "object",
                "description": "A record with */ and \"quotes\" inside",
                "required": ["123search"],
                "properties": {
                    "123search": {"type": "string"},
                    "weird-field": {"type": "string", "enum": ['he"llo', "a\\b"]},
                    "sibling": {"type": ["string", "integer", "null"]},
                    "children": {
                        "type": "array",
                        "items": {"$ref": "#/components/schemas/Record"},
                    },
                },
            }
        }
    },
}

HOSTILE_TYPESCRIPT = generate_clients.render(HOSTILE_SPEC, "typescript")
HOSTILE_PYTHON = generate_clients.render(HOSTILE_SPEC, "python")


def find_tsc() -> str | None:
    """The repo-local compiler when installed, else whatever is on PATH."""
    local = ROOT / "sdk" / "typescript" / "node_modules" / ".bin" / "tsc"
    if local.is_file():
        return str(local)
    return shutil.which("tsc")


def tsc_check(code: str) -> subprocess.CompletedProcess[str] | None:
    compiler = find_tsc()
    if compiler is None:
        return None
    with tempfile.TemporaryDirectory() as directory:
        target = Path(directory) / "client.ts"
        target.write_text(code, encoding="utf-8")
        return subprocess.run(
            [
                compiler,
                "--noEmit",
                "--strict",
                "--target",
                "es2022",
                "--module",
                "esnext",
                "--moduleResolution",
                "bundler",
                "--lib",
                "es2022,dom",
                str(target),
            ],
            capture_output=True,
            text=True,
        )


def exec_module(source: str, name: str) -> ModuleType:
    """Execute generated code as a real module: dataclasses resolve their
    string annotations through sys.modules, so it must be registered."""
    module = ModuleType(name)
    sys.modules[name] = module
    try:
        exec(source, module.__dict__)
    finally:
        del sys.modules[name]
    return module


class PythonClientTests(unittest.TestCase):
    def test_every_documented_path_is_in_the_client(self) -> None:
        for path in PATHS:
            self.assertIn(f"'{path}'", PYTHON_CLIENT, path)

    def test_client_parses_and_compiles(self) -> None:
        ast.parse(PYTHON_CLIENT, filename="generated_client.py")
        self.assertEqual(generate_clients.check_python(PYTHON_CLIENT), [])

    def test_client_declares_the_component_schemas_and_operations(self) -> None:
        tree = ast.parse(PYTHON_CLIENT)
        classes = {node.name for node in tree.body if isinstance(node, ast.ClassDef)}
        for name in SCHEMAS:
            self.assertIn(name, classes)
        self.assertIn("RustxngClient", classes)
        methods = {
            node.name
            for node in ast.walk(tree)
            if isinstance(node, ast.ClassDef) and node.name == "RustxngClient"
            for node in node.body
            if isinstance(node, ast.FunctionDef)
        }
        for item in generate_clients.operations(SPEC):
            self.assertIn(item["name"], methods)

    def test_referenced_schemas_keep_their_type_instead_of_any(self) -> None:
        self.assertIn("results: Optional[List[SearchResult]]", PYTHON_CLIENT)
        self.assertIn("records: Optional[List[Record]]", PYTHON_CLIENT)

    def test_declared_limits_survive_into_the_signature(self) -> None:
        self.assertIn("pageno: Optional[int] = None", PYTHON_CLIENT)
        self.assertIn("safesearch: Optional[int] = None", PYTHON_CLIENT)

    def test_client_returns_typed_instances(self) -> None:
        module = exec_module(PYTHON_CLIENT, "generated_client")
        report = module.SearchResponse.from_dict(
            {
                "query": "q",
                "results": [
                    {
                        "url": "u",
                        "title": "t",
                        "score_breakdown": {"position": 1.0},
                    }
                ],
                "suspended_engines": [{"engine": "bing", "seconds_remaining": 30}],
            }
        )
        self.assertIsInstance(report, module.SearchResponse)
        self.assertIsInstance(report.results[0], module.SearchResult)
        self.assertIsInstance(report.results[0].score_breakdown, module.ScoreBreakdown)
        self.assertIsInstance(report.suspended_engines[0], module.SuspendedEngine)
        snapshots = module.RustxngClient().get_stats_errors
        self.assertTrue(snapshots.__doc__ is None or callable(snapshots))

    def test_http_contract_is_respected(self) -> None:
        # GET /search asks for the JSON answer format by default.
        self.assertIn("'format': format if format is not None else 'json'", PYTHON_CLIENT)
        # POST /search sends the documented form encoding, not JSON.
        self.assertIn(
            "self._request('POST', '/search', None, body, 'application/x-www-form-urlencoded')",
            PYTHON_CLIENT,
        )
        # GET /readyz decodes the documented 503 instead of raising.
        self.assertIn("accepted=[503]", PYTHON_CLIENT)
        # Nested answers are typed instances, not lying dict annotations.
        self.assertIn("return SearchResponse.from_dict(payload)", PYTHON_CLIENT)
        self.assertIn(
            "return [EngineSnapshot.from_dict(item) for item in (payload or [])]", PYTHON_CLIENT
        )

    def test_hostile_identifiers_still_compile_and_round_trip(self) -> None:
        self.assertEqual(generate_clients.check_python(HOSTILE_PYTHON), [])
        module = exec_module(HOSTILE_PYTHON, "hostile_client")
        record = module.Record.from_dict(
            {
                "123search": "needle",
                "weird-field": 'he"llo',
                "sibling": None,
                "children": [{"123search": "child"}],
            }
        )
        self.assertEqual(record._123search, "needle")
        self.assertEqual(record.weird_field, 'he"llo')
        self.assertIsInstance(record.children[0], module.Record)


class TypeScriptClientTests(unittest.TestCase):
    def test_every_documented_path_is_in_the_client(self) -> None:
        for path in PATHS:
            self.assertIn(f'"{path}"', TYPESCRIPT_CLIENT, path)

    def test_structural_checks_pass(self) -> None:
        self.assertEqual(generate_clients.check_typescript(TYPESCRIPT_CLIENT, SPEC), [])

    def test_interfaces_cover_the_component_schemas(self) -> None:
        for name in SCHEMAS:
            mapped = generate_clients.typescript_type_name(name)
            self.assertIn(f"export interface {mapped} ", TYPESCRIPT_CLIENT)

    def test_built_in_type_names_are_never_shadowed(self) -> None:
        # `interface Record` would break every `Record<string, ...>` in the
        # file, so the component name is reserved instead.
        self.assertIn("export interface RustxngRecord ", TYPESCRIPT_CLIENT)
        self.assertNotIn("export interface Record ", TYPESCRIPT_CLIENT)
        self.assertIn("records?: Array<RustxngRecord>", TYPESCRIPT_CLIENT)

    def test_client_exposes_one_method_per_operation(self) -> None:
        for item in generate_clients.operations(SPEC):
            self.assertIn(f"async {generate_clients.to_camel(item['name'])}(", TYPESCRIPT_CLIENT)

    def test_required_parameter_objects_have_no_default(self) -> None:
        # GetMapParams has a required `url`; a `= {}` default would let a
        # call without it compile and fail only at runtime.
        self.assertIn("params: GetMapParams", TYPESCRIPT_CLIENT)
        self.assertNotIn("params: GetMapParams = {}", TYPESCRIPT_CLIENT)
        self.assertIn("params: GetSearchParams = {}", TYPESCRIPT_CLIENT)

    def test_http_contract_is_respected(self) -> None:
        self.assertIn('format: params.format ?? "json"', TYPESCRIPT_CLIENT)
        self.assertIn(
            'contentType: "application/x-www-form-urlencoded"', TYPESCRIPT_CLIENT
        )
        self.assertIn("accepted: [503]", TYPESCRIPT_CLIENT)
        self.assertIn('return this.request<string>("GET", "/healthz"', TYPESCRIPT_CLIENT)

    def test_generated_typescript_passes_strict_tsc(self) -> None:
        result = tsc_check(TYPESCRIPT_CLIENT)
        if result is None:
            self.skipTest("tsc is not available")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_hostile_spec_passes_strict_tsc(self) -> None:
        result = tsc_check(HOSTILE_TYPESCRIPT)
        if result is None:
            self.skipTest("tsc is not available")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_hostile_spec_is_sanitized(self) -> None:
        # Reserved names, dash/digit-leading fields and `*/` in doc comments.
        self.assertIn("export interface RustxngRecord {", HOSTILE_TYPESCRIPT)
        self.assertIn("* /", HOSTILE_TYPESCRIPT)
        self.assertIn('"x-rate-limit"?: number;', HOSTILE_TYPESCRIPT)
        self.assertIn('"123search": string;', HOSTILE_TYPESCRIPT)
        self.assertIn('"weird-field"?: "he\\"llo" | "a\\\\b";', HOSTILE_TYPESCRIPT)
        self.assertIn("sibling?: string | null;", HOSTILE_TYPESCRIPT)
        self.assertEqual(
            generate_clients.check_typescript(HOSTILE_TYPESCRIPT, HOSTILE_SPEC), []
        )


class SchemaMappingTests(unittest.TestCase):
    def test_nullable_multi_type_unions_do_not_recurse(self) -> None:
        # ["string", "integer", "null"] must strip null before recursing.
        schema = {"type": ["string", "integer", "null"]}
        self.assertEqual(
            generate_clients.python_type(schema, {"components": {"schemas": {}}}),
            "Optional[str]",
        )
        self.assertEqual(
            generate_clients.typescript_type(schema, {"components": {"schemas": {}}}),
            "string | null",
        )

    def test_reserved_type_names_get_a_prefix(self) -> None:
        self.assertEqual(generate_clients.typescript_type_name("Record"), "RustxngRecord")
        self.assertEqual(generate_clients.typescript_type_name("Error"), "RustxngError")
        self.assertEqual(generate_clients.typescript_type_name("ScrapeResult"), "ScrapeResult")

    def test_python_identifiers_are_sanitized(self) -> None:
        self.assertEqual(generate_clients.safe_python("class"), "class_")
        self.assertEqual(generate_clients.safe_python("x-rate-limit"), "x_rate_limit")
        self.assertEqual(generate_clients.safe_python("123search"), "_123search")

    def test_typescript_properties_are_quoted_when_needed(self) -> None:
        self.assertEqual(generate_clients.typescript_property("url"), "url")
        self.assertEqual(generate_clients.typescript_property("x-rate-limit"), '"x-rate-limit"')
        self.assertEqual(generate_clients.typescript_property("123search"), '"123search"')


class ModeTests(unittest.TestCase):
    def test_generation_is_deterministic(self) -> None:
        self.assertEqual(generate_clients.generate(SPEC_PATH, "python"), PYTHON_CLIENT)
        self.assertEqual(generate_clients.generate(SPEC_PATH, "typescript"), TYPESCRIPT_CLIENT)

    def test_operation_names_fall_back_to_method_and_path(self) -> None:
        self.assertEqual(generate_clients.operation_name("get", "/stats/errors", {}), "get_stats_errors")
        self.assertEqual(
            generate_clients.operation_name("get", "/items/{item_id}", {}), "get_items_by_item_id"
        )
        self.assertEqual(
            generate_clients.operation_name("get", "/search", {"operationId": "searchWeb"}),
            "search_web",
        )

    def test_unbalanced_typescript_is_reported(self) -> None:
        broken = TYPESCRIPT_CLIENT + "\nexport interface Broken {\n"
        self.assertTrue(generate_clients.check_typescript(broken, SPEC))

    def test_invalid_python_is_reported(self) -> None:
        self.assertTrue(generate_clients.check_python("def broken(:\n"))


class CommandLineTests(unittest.TestCase):
    def run_cli(self, argv: list[str]) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = generate_clients.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_check_mode_passes_for_both_languages(self) -> None:
        for language in generate_clients.LANGUAGES:
            code, out, err = self.run_cli(["--spec", str(SPEC_PATH), "--lang", language, "--check"])
            self.assertEqual((code, err), (0, ""), language)
            self.assertIn(f"{language} client check ok", out)

    def test_out_writes_the_client(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "nested" / "rustxng.py"
            code, out, err = self.run_cli(
                ["--spec", str(SPEC_PATH), "--lang", "python", "--out", str(target)]
            )
            self.assertEqual(code, 0)
            self.assertIn("written to", err)
            self.assertEqual(target.read_text(encoding="utf-8"), PYTHON_CLIENT)

    def test_check_with_out_is_a_drift_gate_that_never_writes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "client.py"
            arguments = ["--spec", str(SPEC_PATH), "--lang", "python", "--out", str(target), "--check"]
            # A missing file is drift, not a fresh write.
            code, _out, err = self.run_cli(arguments)
            self.assertEqual(code, 1)
            self.assertIn("does not exist", err)
            self.assertFalse(target.exists())
            self.run_cli(["--spec", str(SPEC_PATH), "--lang", "python", "--out", str(target)])
            fresh = target.read_text(encoding="utf-8")
            # An up-to-date file passes and is left untouched.
            code, out, err = self.run_cli(arguments)
            self.assertEqual((code, err), (0, ""))
            self.assertIn("python client check ok", out)
            self.assertEqual(target.read_text(encoding="utf-8"), fresh)
            # A stale file fails the gate and is never overwritten.
            target.write_text("# stale\n", encoding="utf-8")
            code, _out, err = self.run_cli(arguments)
            self.assertEqual(code, 1)
            self.assertIn("out of date", err)
            self.assertEqual(target.read_text(encoding="utf-8"), "# stale\n")

    def test_stdout_is_the_client_without_check_or_out(self) -> None:
        code, out, _err = self.run_cli(["--spec", str(SPEC_PATH), "--lang", "python"])
        self.assertEqual(code, 0)
        self.assertEqual(out, PYTHON_CLIENT)

    def test_unknown_language_is_refused(self) -> None:
        with self.assertRaises(SystemExit) as refused:
            with contextlib.redirect_stderr(io.StringIO()):
                generate_clients.main(["--lang", "ruby"])
        self.assertEqual(refused.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
