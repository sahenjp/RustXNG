from __future__ import annotations

import re
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
SPEC = yaml.safe_load((ROOT / "docs" / "openapi.yaml").read_text(encoding="utf-8"))
HANDLERS = (ROOT / "src" / "web" / "handlers.rs").read_text(encoding="utf-8")
ROUTER = (ROOT / "src" / "web" / "mod.rs").read_text(encoding="utf-8")

METHODS = ("get", "post", "put", "patch", "delete")
SCHEMAS = SPEC["components"]["schemas"]

REQUIRED_PARAMS = {
    "q",
    "format",
    "engines",
    "pageno",
    "timeout_limit",
    "strict_engines",
    "max_results",
    "include_raw_content",
    "include_evidence",
    "tokenizer",
    "max_tokens",
    "mode",
}


def struct_fields(name: str, source: str) -> dict[str, str]:
    """The fields of a Rust struct with the attributes above each."""
    code = (ROOT / "src" / source).read_text(encoding="utf-8")
    struct = re.search(rf"pub struct {name} \{{(.*?)\n\}}", code, re.S)
    if struct is None:
        raise AssertionError(f"no struct {name} in {source}")
    fields: dict[str, str] = {}
    attributes = ""
    for line in struct.group(1).splitlines():
        line = line.strip()
        if line.startswith("#["):
            attributes += line
        elif field := re.match(r"pub (\w+):", line):
            fields[field.group(1)] = attributes
            attributes = ""
    return fields


def constant(name: str, source: str) -> int:
    code = (ROOT / "src" / source).read_text(encoding="utf-8")
    value = re.search(rf"const {name}: \w+ = ([\d_]+);", code)
    if value is None:
        raise AssertionError(f"no constant {name} in {source}")
    return int(value.group(1))


def json_body(path: str) -> dict:
    content = SPEC["paths"][path]["post"]["requestBody"]["content"]
    return content["application/json"]["schema"]


def documented_params(path: str, method: str = "get") -> dict:
    operation = SPEC["paths"][path][method]
    found = {}
    for parameter in operation.get("parameters", []):
        if "$ref" in parameter:
            name = parameter["$ref"].rsplit("/", 1)[-1]
            found[SPEC["components"]["parameters"][name]["name"]] = parameter
        else:
            found[parameter["name"]] = parameter
    return found


class OpenApiContractTests(unittest.TestCase):
    def test_spec_parses_and_covers_the_json_api(self) -> None:
        self.assertTrue(SPEC["openapi"].startswith("3."))
        for path in ("/search", "/autocompleter", "/research", "/healthz", "/readyz"):
            self.assertIn(path, SPEC["paths"])

    def test_documented_search_parameters_exist_in_the_handler(self) -> None:
        struct = re.search(r"pub struct SearchParams \{(.*?)\n\}", HANDLERS, re.S)
        self.assertIsNotNone(struct)
        fields = set(re.findall(r"pub ([a-z_]+):", struct.group(1)))
        documented = documented_params("/search")
        self.assertTrue(REQUIRED_PARAMS <= set(documented), REQUIRED_PARAMS - set(documented))
        for name in documented:
            self.assertIn(name, fields, f"documented parameter {name} is not a SearchParams field")

    def test_limits_in_the_spec_match_the_code(self) -> None:
        settings_source = (ROOT / "src" / "settings.rs").read_text(encoding="utf-8")
        page_limit = re.search(r"pub const MAX_PAGENO: u32 = (\d+);", settings_source)
        self.assertIsNotNone(page_limit)
        self.assertEqual(
            documented_params("/search")["pageno"]["schema"]["maximum"], int(page_limit.group(1))
        )

        query_source = (ROOT / "src" / "query.rs").read_text(encoding="utf-8")
        query_limit = re.search(r"const MAX_QUERY_CHARS: usize = (\d+);", query_source)
        self.assertIsNotNone(query_limit)
        self.assertEqual(
            SPEC["components"]["parameters"]["Q"]["schema"]["maxLength"], int(query_limit.group(1))
        )

        research = re.search(
            r"max_queries\s*\.unwrap_or\(settings\.research\.max_queries\)\s*\.clamp\(1, (\d+)\)",
            HANDLERS,
            re.S,
        )
        self.assertIsNotNone(research)
        max_queries = documented_params("/research")["max_queries"]["schema"]["maximum"]
        self.assertEqual(max_queries, int(research.group(1)))

    def test_search_modes_match_the_settings_enum(self) -> None:
        source = (ROOT / "src" / "settings.rs").read_text(encoding="utf-8")
        enum = re.search(r"pub enum SearchMode \{(.*?)\n\}", source, re.S)
        self.assertIsNotNone(enum)
        variants = re.findall(r"^    ([A-Z]\w+),", enum.group(1), re.M)
        modes = [re.sub(r"(?<!^)(?=[A-Z])", "_", variant).lower() for variant in variants]
        self.assertEqual(SPEC["components"]["schemas"]["SearchMode"]["enum"], modes)
        reference = {"$ref": "#/components/schemas/SearchMode"}
        mode = documented_params("/search")["mode"]
        self.assertTrue(mode["allowEmptyValue"])
        self.assertEqual(mode["schema"]["anyOf"], [reference, {"type": "string", "enum": [""]}])
        self.assertIn("`mode=`", mode["description"])
        response = SPEC["components"]["schemas"]["SearchResponse"]["properties"]
        self.assertEqual(response["search_mode"]["$ref"], reference["$ref"])
        self.assertEqual(response["fallback_used"]["type"], "boolean")

    def test_source_families_match_the_code(self) -> None:
        source = (ROOT / "src" / "results" / "mod.rs").read_text(encoding="utf-8")
        body = re.search(r"fn source_family\(.*?\n\}", source, re.S)
        self.assertIsNotNone(body)
        families = set(re.findall(r'"([a-z]+)"', body.group(0)))
        schema = SPEC["components"]["schemas"]["SearchResult"]["properties"]["source_family"]
        self.assertEqual(set(schema["enum"]), families)

    def test_explanation_schemas_match_the_serialized_structs(self) -> None:
        for name, source in (
            ("ScoreBreakdown", "results/rank.rs"),
            ("QueryUnderstanding", "query.rs"),
            ("QueryTerm", "query.rs"),
            ("EngineStats", "engine/state.rs"),
        ):
            code = (ROOT / "src" / source).read_text(encoding="utf-8")
            struct = re.search(rf"pub struct {name} \{{(.*?)\n\}}", code, re.S)
            self.assertIsNotNone(struct, name)
            fields = set(re.findall(r"^    pub ([a-z_]+):", struct.group(1), re.M))
            self.assertEqual(set(SPEC["components"]["schemas"][name]["properties"]), fields, name)

    def test_every_operation_has_a_unique_id(self) -> None:
        ids = [
            operation.get("operationId")
            for item in SPEC["paths"].values()
            for method, operation in item.items()
            if method in METHODS
        ]
        self.assertNotIn(None, ids)
        self.assertEqual(len(ids), len(set(ids)))
        for identifier in ids:
            self.assertRegex(identifier, r"^[a-z][A-Za-z]+$")

    def test_parameters_match_the_handler_structs(self) -> None:
        for path, name, source in (
            ("/scrape", "ScrapeParams", "web/scrape_api.rs"),
            ("/crawl", "CrawlParams", "web/crawl_api.rs"),
            ("/research", "ResearchParams", "web/handlers.rs"),
        ):
            self.assertEqual(set(documented_params(path)), set(struct_fields(name, source)), path)
        batch = struct_fields("BatchRequest", "web/scrape_api.rs")
        self.assertEqual(set(json_body("/scrape")["properties"]), set(batch))

    def test_response_schemas_match_the_serialized_structs(self) -> None:
        for source, names in (
            ("web/scrape_api.rs", ("ScrapeResult", "BatchReport")),
            ("web/crawl_api.rs", ("CrawledPage", "CrawlReport")),
            ("content/chunker.rs", ("ContentChunk",)),
            ("evidence/mod.rs", ("SourceTimestamps", "GroundedSource", "EvidenceBundle")),
            ("evidence/quote.rs", ("LocatedQuote", "CitationCheck")),
            ("evidence/independence.rs", ("SourceCluster", "IndependenceReport")),
            ("evidence/compare.rs", ("ClaimExcerpt", "TopicComparison", "EvidenceConflict")),
            (
                "research/mod.rs",
                ("ResearchRequest", "ResearchSource", "BudgetUsage", "ResearchReport"),
            ),
        ):
            for name in names:
                fields = struct_fields(name, source)
                schema = SCHEMAS["ScrapeBatchReport" if name == "BatchReport" else name]
                self.assertEqual(set(schema["properties"]), set(fields), name)
                for field in schema["required"]:
                    self.assertNotIn("skip_serializing_if", fields[field], f"{name}.{field}")

    def test_documented_enums_match_the_code(self) -> None:
        for schema, field, name, source in (
            ("ContentChunk", "kind", "ChunkKind", "content/chunker.rs"),
            ("SourceCluster", "reason", "ClusterReason", "evidence/independence.rs"),
            ("TopicComparison", "consensus", "ConsensusLevel", "evidence/compare.rs"),
            ("EvidenceConflict", "conflict_kind", "ConflictKind", "evidence/compare.rs"),
            ("ResearchReport", "status", "ResearchStatus", "research/mod.rs"),
            ("ResearchRequest", "stream_format", "StreamFormat", "research/mod.rs"),
        ):
            code = (ROOT / "src" / source).read_text(encoding="utf-8")
            body = re.search(rf"pub enum {name} \{{(.*?)\n\}}", code, re.S)
            self.assertIsNotNone(body, name)
            variants = re.findall(r"^    ([A-Z]\w+),", body.group(1), re.M)
            if name != "ChunkKind":
                variants = [re.sub(r"(?<!^)(?=[A-Z])", "_", item).lower() for item in variants]
            self.assertEqual(SCHEMAS[schema]["properties"][field]["enum"], variants, name)

    def test_budget_bounds_match_the_code(self) -> None:
        bounds = {
            "minimum": constant("MIN_TOKENS", "research/mod.rs"),
            "maximum": constant("MAX_TOKENS", "research/mod.rs"),
        }
        for schema in (
            SPEC["components"]["parameters"]["MaxTokens"]["schema"],
            SCHEMAS["ResearchRequest"]["properties"]["max_tokens"],
            json_body("/scrape")["properties"]["max_tokens"],
        ):
            self.assertEqual({name: schema[name] for name in bounds}, bounds)
        for path in ("/search", "/scrape", "/crawl", "/research"):
            documented = documented_params(path)
            for name, shared in (("max_tokens", "MaxTokens"), ("tokenizer", "Tokenizer")):
                reference = {"$ref": f"#/components/parameters/{shared}"}
                self.assertEqual(documented[name], reference, path)

    def test_research_answers_are_typed_for_both_methods(self) -> None:
        self.assertEqual(json_body("/research"), {"$ref": "#/components/schemas/ResearchRequest"})
        for method in ("get", "post"):
            content = SPEC["paths"]["/research"][method]["responses"]["200"]["content"]
            self.assertEqual(
                content["application/json"]["schema"],
                {"$ref": "#/components/schemas/ResearchReport"},
            )
            self.assertIn("text/event-stream", content)
            self.assertIn("application/x-ndjson", content)

    def test_error_bodies_are_json_on_the_json_endpoints(self) -> None:
        for path, statuses in (("/search", ("400", "429")), ("/research", ("400", "429", "504"))):
            for status in statuses:
                body = SPEC["paths"][path]["get"]["responses"][status]["content"]["application/json"]["schema"]
                self.assertEqual(body, {"$ref": "#/components/schemas/Error"}, f"{path} {status}")

    def test_documented_paths_are_routes_of_the_router(self) -> None:
        routes = set(re.findall(r'\.route\(\s*"(/[^"]*)"', ROUTER))
        for path in SPEC["paths"]:
            self.assertIn(path, routes, f"{path} is documented but not routed")


if __name__ == "__main__":
    unittest.main()
