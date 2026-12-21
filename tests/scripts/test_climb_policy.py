"""The tilth round policy: owned paths, refused paths, component tags, and the Rust test module."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))

from climb import policy


class ClassifyTest(unittest.TestCase):
    def test_each_surface_has_one_component(self):
        cases = {
            "prompts/preamble.md": "tilth-preamble",
            "prompts/tools/write.md": "tilth-tool-desc",
            "prompts/mcp.md": "tilth-instructions",
            "src/hook/mod.rs": "tilth-hook",
            "src/read/mod.rs": "tilth-read",
            "src/mcp/tools/read.rs": "tilth-read",
            "src/search/symbol.rs": "tilth-search",
            "src/edit/apply.rs": "tilth-write",
            "src/mcp/tools/write.rs": "tilth-write",
            "src/cache.rs": "tilth-core",
        }
        for path, component in cases.items():
            self.assertEqual(policy.classify(path), component, path)

    def test_rust_test_file_is_a_test_not_a_surface(self):
        self.assertIsNone(policy.classify("src/edit/apply_tests.rs"))
        self.assertTrue(policy.is_test("src/edit/apply_tests.rs"))


class CheckPathsTest(unittest.TestCase):
    def categories(self, paths, component="tilth-tool-desc"):
        return [v["category"] for v in policy.check_paths(paths, component)]

    def test_owned_path_of_the_component_passes(self):
        self.assertEqual(self.categories(["prompts/tools/search.md"]), [])

    def test_only_rust_tests_under_src_are_allowed(self):
        self.assertEqual(self.categories(["prompts/tools/search.md", "src/search/tests.rs"]), [])
        self.assertEqual(self.categories(["tests/mcp_v2/test_new.py"]), ["outside-allowlist"])

    def test_refused_paths_name_their_category(self):
        cases = {
            "benchmark/config.py": "benchmark",
            "perf/ratchet/read.json": "ratchet",
            ".github/workflows/ci.yml": "ci",
            "Cargo.toml": "version-line",
            "Cargo.lock": "version-line",
            "build.rs": "version-line",
            "npm-nightly/package.json": "version-line",
            "CLAUDE.md": "fork-law",
            "scripts/climb/round.py": "self-edit",
            "tests/scripts/test_climb_round.py": "self-edit",
        }
        for path, category in cases.items():
            self.assertEqual(self.categories([path]), [category], path)

    def test_path_outside_prompts_and_src_is_outside_the_allowlist(self):
        self.assertEqual(self.categories(["docs/mcp.md"]), ["outside-allowlist"])

    def test_path_of_another_component_is_a_tag_mismatch(self):
        self.assertEqual(self.categories(["src/edit/apply.rs"]), ["tag-mismatch"])

    def test_escaping_path_is_invalid(self):
        self.assertEqual(self.categories(["../dotfiles/x"]), ["invalid-path"])

    def test_generated_copy_and_guard_require_a_human(self):
        self.assertEqual(self.categories(["AGENTS.md"], "tilth-instructions"), ["outside-allowlist"])
        self.assertEqual(self.categories(["prompts/mcp.md"], "tilth-instructions"), ["generated-copy"])
        self.assertEqual(self.categories(["src/hook/mod.rs"], "tilth-hook"), ["guard"])


class QueryTest(unittest.TestCase):
    def test_targeted_query_has_the_freeze_columns_and_no_semicolon(self):
        query = policy.targeted_query("tilth_write")
        for word in ("harness", "sessionId", "value", "harness IN ('claude','codex')"):
            self.assertIn(word, query)
        self.assertNotIn(";", query)

    def test_unknown_tool_is_refused(self):
        with self.assertRaises(ValueError):
            policy.targeted_query("tilth_grok'; DROP")


class TestModuleSpanTest(unittest.TestCase):
    def test_span_covers_the_guarded_module(self):
        text = 'fn a() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { let s = "}"; }\n}\n'
        self.assertEqual(policy.test_module_span(text), (4, 7))

    def test_guard_inside_a_string_does_not_count(self):
        self.assertIsNone(policy.test_module_span('const S: &str = "\n#[cfg(test)]\nmod tests {}\n";\n'))


if __name__ == "__main__":
    unittest.main()
