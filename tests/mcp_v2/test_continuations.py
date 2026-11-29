"""Copy emitted hints through the real MCP request boundary."""
import json
import unittest

import harness

KINDS = ["fetch_callers", "fetch_callees", "fetch_siblings", "fetch_tests"]


class Continuations(unittest.TestCase):
    def setUp(self):
        self.cwd = harness.git_fixture(self, {
            "fixture.ts": (
                "import { leaf } from './helper';\n"
                "export function root() { leaf(); }\n"
                "function production_caller() { root(); }\n"
                "function sibling() {}\n"
            ),
            "helper.ts": "export function leaf() {}\n",
            "fixture.test.ts": (
                "import { root } from './fixture';\nfunction test_root() { root(); }\n"
            ),
            "other.ts": "function root() {}\nfunction wrong_caller() { root(); }\n",
        })

    def run_entries(self, entries, budget=4000):
        result = harness.search_call(self.cwd, entries, budget)
        self.assertFalse(harness.tool_is_error(result), result)
        return json.loads(harness.tool_result_text(result))

    def follow_hints(self):
        first = self.run_entries([{
            "query": "root", "glob": "{fixture.ts,fixture.test.ts,helper.ts}",
        }])
        self.assertNotIn("hints", first)
        target = first["results"][0]["target"]
        return [{"kind": kind, "target": target} for kind in KINDS]

    def follow_response(self, hints):
        response = harness.search_call(self.cwd, [{"follow": hint} for hint in hints])
        self.assertFalse(harness.tool_is_error(response), response)
        return response

    def test_every_kind_follows_a_result_target_and_preserves_scope(self):
        hints = self.follow_hints()
        expected = ["production_caller", "leaf", "sibling", "test_root"]
        text = harness.tool_result_text(self.follow_response(hints))
        payload = json.loads(text)
        self.assertNotIn("TIP:", text)
        self.assertNotIn("hints", payload)
        self.assertEqual(len(payload["results"]), 4)
        for result, needle, hint in zip(payload["results"], expected, hints):
            self.assertEqual(result["resolved_as"], hint["kind"])
            echoed = {k: v for k, v in hint["target"].items() if k != "tag"}
            self.assertEqual(
                {k: v for k, v in result["target"].items() if k != "tag"}, echoed
            )
            self.assertEqual(result["status"], "ok")
            # The duplicate preview payload is dropped for every follow
            # kind; canonical arrays carry the identities (#238).
            self.assertNotIn("preview", result)
            items = result["items"]
            self.assertEqual(result["total_found"], len(items))
            identities = [
                value
                for item in items
                for value in (item.get("name"), item.get("path"))
                if value is not None
            ]
            self.assertIn(needle, identities)
            self.assertNotIn("wrong_caller", identities)

    def test_repeated_follow_batch_in_one_session_is_idempotent(self):
        # Session state (seen lines, expansion dedup) must not change a
        # stateless follow: the same batch sent three times in one server
        # returns the same payload each time.
        hints = self.follow_hints()
        request = {"cwd": str(self.cwd), "queries": [{"follow": hint} for hint in hints]}
        ids = range(2, 5)
        run = harness.run_mcp([], [harness.initialize_request(1)] + [
            harness.tools_call_request(req_id, "tilth_search", request) for req_id in ids
        ])
        texts = []
        for req_id in ids:
            response = run.response_by_id(req_id)
            self.assertFalse(harness.tool_is_error(response), response)
            texts.append(harness.tool_result_text(response))
        self.assertEqual(texts, [texts[0]] * len(texts))
        self.assertEqual(len(json.loads(texts[0])["results"]), len(KINDS))

    def test_noncode_filename_searches_references(self):
        (self.cwd / "uv.lock").write_text("not a reference\n")
        (self.cwd / "notes.md").write_text("Use uv.lock to pin versions.\n")
        result = self.run_entries([{"query": "uv.lock"}])["results"][0]
        self.assertEqual(result["status"], "ok")
        self.assertIn("Use uv.lock to pin versions.", result["preview"])
        self.assertNotIn("not a reference", result["preview"])

    def test_legacy_selectors_are_rejected(self):
        for selector in ("kind", "expand", "context"):
            with self.subTest(selector=selector):
                response = harness.search_call(
                    self.cwd, [{"query": "root", selector: "symbol"}]
                )
                self.assertTrue(harness.tool_is_error(response), response)
                self.assertIn(
                    "query entries accept only query and glob",
                    harness.tool_result_text(response),
                )

    def test_budget_bounds_response(self):
        payload = self.run_entries([{"query": "^absent$"}], budget=100)
        self.assertEqual(len(payload["results"]), 1)
        self.assertEqual(payload["results"][0]["status"], "no_match")
        self.assertLessEqual(harness.estimate_tokens(payload), 100)


if __name__ == "__main__":
    unittest.main()
