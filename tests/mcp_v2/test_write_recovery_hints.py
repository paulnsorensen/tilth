"""`tilth_write` refusals that name a recovery that works in one call.

The 2026-12-02 tool sentinel (finding C2) traced these refusals in real
sessions. Each one was a correct refusal whose message did not let the agent
recover in one call. Checked through `tilth --mcp`:

1. A line op past the last line names the line count. Before, it asked for a
   re-read that cannot show the line.
2. A line op over a long run of lines that no read displayed shows the whole
   run, so the same call applies on the next try. Before, the refusal showed
   one line at a time and then gave up.
3. A tagless `replace_text` names the `tilth_read` call that shows its match.
4. Two file ops in one section name the JSON op names, not the internal ones.
"""
import json
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


TAG = re.compile(r"\[f\.(?:txt|md)#([0-9A-F]{4})\]")
READ_PATHS = re.compile(r"tilth_read paths (\[[^\]]*\])")
BODY = "".join(f"row-{i:03d}\n" for i in range(1, 101))


class RecoveryHints(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.cwd = str(self.root)
        self.server = harness.Server(cwd=self.cwd)
        self.addCleanup(self.server.close)

    def call(self, name, **arguments):
        return self.server.call(name, {"cwd": self.cwd, **arguments})

    def applied(self, response):
        text = harness.tool_result_text(response)
        self.assertFalse(harness.tool_is_error(response), text)
        return text

    def refused(self, response):
        text = harness.tool_result_text(response)
        self.assertTrue(harness.tool_is_error(response), text)
        return text

    def read_tag(self, *paths):
        return TAG.search(self.applied(self.call("tilth_read", paths=list(paths)))).group(1)

    def test_line_op_past_the_last_line_names_the_line_count(self):
        body = "".join(f"line {i}\n" for i in range(1, 32))
        created = self.applied(self.call("tilth_write", edits=[
            {"path": "f.md", "ops": [{"op": "create_file", "content": body}]}]))
        tag = TAG.search(created).group(1)
        for end in (32, 37):
            with self.subTest(end=end):
                text = self.refused(self.call("tilth_write", edits=[{
                    "path": "f.md", "tag": tag,
                    "ops": [{"op": "replace", "start": 1, "end": end, "content": "new\n"}]}]))
                self.assertIn(f"line {end} is past the end of the file", text)
                self.assertIn("31 lines", text)
                self.assertNotIn("Re-read", text)
                self.assertEqual((self.root / "f.md").read_text(), body)
        # The named recovery applies in one call.
        self.applied(self.call("tilth_write", edits=[{
            "path": "f.md", "tag": tag,
            "ops": [{"op": "replace", "start": 1, "end": 31, "content": "new\n"}]}]))
        self.assertEqual((self.root / "f.md").read_text(), "new\n")

    def test_whole_read_empty_last_row_stays_editable(self):
        # A whole-file read shows and records the empty row after the final
        # newline, so a line op on that row applies, as it did before.
        cases = [
            ({"op": "insert_before", "line": 4, "content": "d\n"}, "a\nb\nc\nd\n"),
            ({"op": "replace", "start": 4, "end": 4, "content": "d\n"}, "a\nb\nc\nd"),
        ]
        for op, want in cases:
            with self.subTest(op=op["op"]):
                (self.root / "f.txt").write_text("a\nb\nc\n")
                tag = self.read_tag("f.txt")
                self.applied(self.call("tilth_write", edits=[
                    {"path": "f.txt", "tag": tag, "ops": [op]}]))
                self.assertEqual((self.root / "f.txt").read_text(), want)

    def test_long_unseen_line_op_applies_on_the_next_call(self):
        (self.root / "f.txt").write_text(BODY)
        tag = self.read_tag("f.txt#1-5")
        section = {"path": "f.txt", "tag": tag,
                   "ops": [{"op": "replace", "start": 20, "end": 45, "content": "x\n"}]}
        text = self.refused(self.call("tilth_write", edits=[section]))
        self.assertIn("lines were never displayed under this tag, so nothing was written", text)
        self.assertIn("\n20:row-020", text)
        self.assertIn("\n45:row-045", text)
        self.assertEqual((self.root / "f.txt").read_text(), BODY)
        self.applied(self.call("tilth_write", edits=[section]))
        lines = BODY.splitlines(keepends=True)
        self.assertEqual((self.root / "f.txt").read_text(),
                         "".join(lines[:19]) + "x\n" + "".join(lines[45:]))

    def test_tagless_replace_text_names_the_read_that_shows_the_match(self):
        (self.root / "f.txt").write_text(BODY)
        section = {"path": "f.txt",
                   "ops": [{"op": "replace_text", "old": "row-015\nrow-016", "new": "X"}]}
        text = self.refused(self.call("tilth_write", edits=[section]))
        paths = json.loads(READ_PATHS.search(text).group(1))
        self.assertEqual(paths, ["f.txt#15-16"])
        self.assertEqual((self.root / "f.txt").read_text(), BODY)
        # The named read, then the section with the tag it returns.
        tag = self.read_tag(*paths)
        self.applied(self.call("tilth_write", edits=[{**section, "tag": tag}]))
        self.assertEqual((self.root / "f.txt").read_text(),
                         BODY.replace("row-015\nrow-016", "X"))

    def test_tagless_replace_text_without_a_match_names_the_whole_file_read(self):
        (self.root / "f.txt").write_text(BODY)
        text = self.refused(self.call("tilth_write", edits=[{
            "path": "f.txt", "ops": [{"op": "replace_text", "old": "absent", "new": "X"}]}]))
        self.assertEqual(json.loads(READ_PATHS.search(text).group(1)), ["f.txt"])

    def test_two_file_ops_in_one_section_name_the_json_ops(self):
        text = self.refused(self.call("tilth_write", edits=[{"path": "f.txt", "ops": [
            {"op": "create_file", "content": "a\n"},
            {"op": "create_file", "content": ""}]}]))
        self.assertIn("create_file", text)
        self.assertNotIn("CREATE/REM", text)
        self.assertFalse((self.root / "f.txt").exists())


if __name__ == "__main__":
    unittest.main()
