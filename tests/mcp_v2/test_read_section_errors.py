"""A single-path section read that shows no source is an MCP error.

Each case printed an error but returned `isError: false`, so a caller could
take the diagnostic for file content. A batch keeps its contract: failing
sections stay inline and the call succeeds.
"""
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


SOURCE = "".join(f"fn value_{i}() {{}}\n" for i in range(30))


class SingleSectionErrors(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cwd = directory.name
        self.file = Path(self.cwd) / "a.rs"
        self.file.write_text(SOURCE)
        (Path(self.cwd) / "README.md").write_text("# Title\nbody\n")
        self.server = harness.Server(cwd=self.cwd)
        self.addCleanup(self.server.close)

    def read(self, *paths):
        response = self.server.call("tilth_read", {"cwd": self.cwd, "paths": list(paths)})
        return harness.tool_is_error(response), harness.tool_result_text(response)

    def assert_error(self, path, needle):
        is_error, text = self.read(path)
        self.assertTrue(is_error, f"{path} must set isError: {text}")
        self.assertIn(needle, text)
        return text

    def test_missing_symbol(self):
        self.assert_error("a.rs#no_such_symbol", "symbol 'no_such_symbol' not found")

    def test_range_past_end_of_file(self):
        self.assert_error("a.rs#900-950", "range out of bounds")

    def test_range_just_past_the_last_line(self):
        for path in ("a.rs#31-35", "a.rs#31"):
            self.assert_error(path, "range out of bounds (file has 30 lines)")

    def test_range_on_missing_file(self):
        self.assert_error("nope.rs#10-20", "not found")

    def test_heading_on_missing_file(self):
        self.assert_error("nope.md## Heading", "not found")

    def test_mistyped_name_keeps_its_suggestion_with_a_selector(self):
        bare = self.assert_error("READMEE.md", "README.md")
        for path in ("READMEE.md#1-5", "READMEE.md## Title"):
            self.assertEqual(self.assert_error(path, "README.md"), bare, path)

    def test_overlapping_range_past_end_still_succeeds(self):
        is_error, text = self.read("a.rs#28-50")
        self.assertFalse(is_error, text)
        self.assertIn("30:fn value_29()", text)

    def test_batch_keeps_failing_sections_inline(self):
        is_error, text = self.read("a.rs#1-3", "a.rs#900-950", "a.rs#nope", "nope.rs#1-2")
        self.assertFalse(is_error, text)
        self.assertIn("3:fn value_2()", text)
        self.assertIn("range out of bounds", text)
        self.assertIn("── not found ──", text)

    # Catches only a failed read that records the whole file as seen. The
    # unit test `failed_single_section_reads_signal_is_error` checks that each
    # failed read records no lines at all.
    def test_failed_reads_do_not_record_the_whole_file(self):
        _, shown = self.read("a.rs#1-5")
        tag = re.search(r"\[a\.rs#([0-9A-F]{4})\]", shown).group(1)
        for path in ("a.rs#no_such_symbol", "a.rs#900-950"):
            self.assertTrue(self.read(path)[0], path)
        response = self.server.call("tilth_write", {"cwd": self.cwd, "edits": [
            {"path": "a.rs", "tag": tag, "ops": [
                {"op": "replace", "start": 20, "end": 20, "content": "fn x() {}"}]}]})
        self.assertTrue(harness.tool_is_error(response))
        self.assertIn("never displayed", harness.tool_result_text(response))
        self.assertEqual(self.file.read_text(), SOURCE)


if __name__ == "__main__":
    unittest.main()
