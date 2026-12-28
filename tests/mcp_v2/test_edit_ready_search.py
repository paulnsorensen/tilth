"""A search hit is edit-ready: its tag edits any line the search printed.

A small file prints whole, so any line of it is editable straight from the
search tag. A large file prints only the matched line, so an edit on an
unprinted line is rejected.
"""
import json
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


def filler(count):
    return "".join(f"value_{i} = compute_something({i}, 'padding')\n" for i in range(count))


class EditReadySearch(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.cwd = str(self.root)

    def search_then_write(self, name, source, op):
        target = self.root / name
        target.write_text(source)
        search = harness.tools_call_request(
            2, "tilth_search", {"cwd": self.cwd, "queries": [{"query": "marker_call"}]})
        found = harness.run_mcp([], [harness.initialize_request(), search])
        text = harness.tool_result_text(found.response_by_id(2))
        tag = re.search(rf"{re.escape(name)}#([0-9A-F]{{4}})", text).group(1)
        edit = {"cwd": self.cwd, "edits": [{"path": name, "tag": tag, "ops": [op]}]}
        written = harness.run_mcp([], [
            harness.initialize_request(), search,
            harness.tools_call_request(3, "tilth_write", edit),
        ]).response_by_id(3)
        return target, written

    def test_small_file_hit_edits_any_line_without_a_read(self):
        source = f"def host():\n    marker_call(1)\n{filler(20)}    return last_line\n"
        target, written = self.search_then_write(
            "small.py", source,
            {"op": "replace_text", "old": "return last_line", "new": "return done"})
        self.assertFalse(harness.tool_is_error(written), harness.tool_result_text(written))
        self.assertEqual(target.read_text(), source.replace("last_line", "done"))

    def test_large_file_edit_on_an_unprinted_line_is_rejected(self):
        source = f"def host():\n    marker_call(1)\n{filler(80)}    return last_line\n"
        target, written = self.search_then_write(
            "large.py", source,
            {"op": "replace", "start": 83, "end": 83, "content": "    return done"})
        self.assertTrue(harness.tool_is_error(written), harness.tool_result_text(written))
        self.assertEqual(target.read_text(), source, "a rejected edit must not write")

    def test_press_exactly_sixty_line_crlf_file_edits_last_line_and_keeps_crlf(self):
        lines = ["def host():", "    marker_call(1)"] + [f"    v{i} = {i}" for i in range(57)] + ["    return last_line"]
        self.assertEqual(len(lines), 60)
        source = "\r\n".join(lines) + "\r\n"
        target = self.root / "crlf.py"
        target.write_bytes(source.encode())
        search = harness.tools_call_request(
            2, "tilth_search", {"cwd": self.cwd, "queries": [{"query": "marker_call"}]})
        text = harness.tool_result_text(harness.run_mcp([], [harness.initialize_request(), search]).response_by_id(2))
        tag = re.search(r"crlf\.py#([0-9A-F]{4})", text).group(1)
        edit = {"cwd": self.cwd, "edits": [{"path": "crlf.py", "tag": tag, "ops": [
            {"op": "replace", "start": 60, "end": 60, "content": "    return done"}]}]}
        written = harness.run_mcp([], [
            harness.initialize_request(), search,
            harness.tools_call_request(3, "tilth_write", edit),
        ]).response_by_id(3)
        self.assertFalse(harness.tool_is_error(written), harness.tool_result_text(written))
        expected = source.replace("    return last_line", "    return done").encode()
        self.assertEqual(target.read_bytes(), expected)

    def test_bounded_search_finds_large_and_minified_text_through_mcp(self):
        (self.root / "service.log").write_text(
            "header\nrelease marker 42\n" + "ordinary log line\n" * 32_000
        )
        (self.root / "app.min.js").write_text(
            "const pad = '" + "é" * 60_000 + "'; const label = 'release marker 42';",
            encoding="utf-8",
        )
        found = harness.search_call(self.cwd, [
            {"query": "release marker 42"}, {"query": r"release marker \d+"},
        ])
        self.assertFalse(harness.tool_is_error(found))
        entries = json.loads(harness.tool_result_text(found))["results"]
        self.assertEqual([entry["resolved_as"] for entry in entries], ["literal", "regex"])
        for entry in entries:
            self.assertEqual(entry["status"], "ok")
            self.assertEqual(entry["completeness"], "complete")
            self.assertEqual(entry["total_found"], 2)
            self.assertIn("service.log:2", entry["preview"])
            self.assertIn("app.min.js:1", entry["preview"])
            self.assertLess(len(entry["preview"]), 1_000)

    def test_bounded_search_window_does_not_authorize_an_edit_to_its_line(self):
        target = self.root / "wide.txt"
        source = "é" * 650 + " release marker 42 " + "界" * 650 + " hidden suffix\nrelease marker 42\n"
        target.write_text(source, encoding="utf-8")

        server = harness.Server()
        self.addCleanup(server.close)
        found = server.call("tilth_search", {
            "cwd": self.cwd, "queries": [{"query": "release marker 42"}],
        })
        entry = json.loads(harness.tool_result_text(found))["results"][0]
        self.assertEqual(entry["total_found"], 2)
        self.assertEqual(entry["completeness"], "complete")
        preview = entry["preview"]
        self.assertRegex(preview, r"wide\.txt:1 \[usage\]")
        self.assertRegex(preview, r"…é+ release marker 42 界+…")
        self.assertNotIn("hidden suffix", preview)

        tag = re.search(r"wide\.txt#([0-9A-F]{4}):2", preview).group(1)
        written = server.call("tilth_write", {"cwd": self.cwd, "edits": [{
            "path": "wide.txt", "tag": tag, "ops": [
                {"op": "replace", "start": 1, "end": 1, "content": "not authorized"},
            ],
        }]})
        self.assertTrue(harness.tool_is_error(written), harness.tool_result_text(written))
        self.assertIn("1 line was never displayed under this tag", harness.tool_result_text(written))
        self.assertEqual(target.read_text(encoding="utf-8"), source)

        written = server.call("tilth_write", {"cwd": self.cwd, "edits": [{
            "path": "wide.txt", "tag": tag, "ops": [
                {"op": "replace", "start": 2, "end": 2, "content": "updated"},
            ],
        }]})
        self.assertFalse(harness.tool_is_error(written), harness.tool_result_text(written))
        self.assertEqual(target.read_text(encoding="utf-8"), source.removesuffix("release marker 42\n") + "updated\n")

    def test_bounded_search_discloses_truncated_positions_without_leaking_excluded_files(self):
        # The marker is beyond the bound, including a match that crosses it.
        wide_line = "x" * 499_997 + "release marker 42\n"
        (self.root / "wide.txt").write_text("header\n" + wide_line)
        (self.root / ".env").write_text("release marker 42\n" + wide_line)
        (self.root / "binary.dat").write_bytes(b"\x00release marker 42\n" + wide_line.encode())
        (self.root / ".tilthignore").write_text("ignored.js\n")
        (self.root / "ignored.js").write_text("release marker 42\n" + wide_line)
        found = harness.search_call(self.cwd, [
            {"query": "release marker 42"}, {"query": r"release marker \d+"},
            {"query": "header"},
        ])
        self.assertFalse(harness.tool_is_error(found))
        literal, regex, prefix_hit = json.loads(harness.tool_result_text(found))["results"]
        self.assertEqual(prefix_hit["status"], "partial")
        self.assertEqual(prefix_hit["completeness"], "partial")
        self.assertEqual(prefix_hit["total_found"], 1)
        self.assertIn("wide.txt:2", prefix_hit["preview"])
        for entry in (literal, regex):
            self.assertEqual(entry["status"], "no_match")
            self.assertEqual(entry["completeness"], "partial")
            self.assertEqual(entry["total_found"], 0)
            preview = entry["preview"]
            self.assertIn("500,000 bytes", preview)
            self.assertIn("line tails in 1 file(s)", preview)
            self.assertIn("1 matches in secret-denylisted files hidden", preview)
            self.assertIn("wide.txt:2", preview)
            for excluded in (".env", "binary.dat", "ignored.js"):
                self.assertNotIn(excluded, preview)

    def test_top_level_glob_filters_queries_and_other_keys_stay_rejected(self):
        (self.root / "zz_keep.py").write_text("# zebra_token\n")
        (self.root / "zz_drop.txt").write_text("# zebra_token\n")
        glob = harness.tools_call_request(
            2, "tilth_search", {"cwd": self.cwd, "glob": "zz_*.py", "queries": [{"query": "zebra_token"}]})
        other = harness.tools_call_request(
            3, "tilth_search", {"cwd": self.cwd, "scope": "s", "queries": [{"query": "x"}]})
        run = harness.run_mcp([], [harness.initialize_request(), glob, other])
        first = run.response_by_id(2)
        second = run.response_by_id(3)
        self.assertFalse(harness.tool_is_error(first), harness.tool_result_text(first))
        self.assertIn("zz_keep.py", harness.tool_result_text(first))
        self.assertNotIn("zz_drop.txt", harness.tool_result_text(first))
        self.assertTrue(harness.tool_is_error(second))
        self.assertIn("search accepts only", harness.tool_result_text(second))


if __name__ == "__main__":
    unittest.main()
