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
        self.assertIn('with mode "full"', text)
        # A new tag cannot make the text match, so the hint asks for a fix.
        self.assertIn("fix", text)
        self.assertNotIn("resend this section", text)

    def test_whole_file_hint_on_a_large_code_file_reads_a_tag(self):
        # A bare read of a large code file returns an untagged outline, so the
        # whole-file hint asks for mode "full", which prints a tag.
        body = "".join(f"fn f{i}() -> u32 {{\n    {i}\n}}\n\n" for i in range(2000))
        (self.root / "f.rs").write_text(body)
        text = self.refused(self.call("tilth_write", edits=[{
            "path": "f.rs", "ops": [{"op": "replace_text", "old": "absent", "new": "X"}]}]))
        self.assertEqual(json.loads(READ_PATHS.search(text).group(1)), ["f.rs"])
        self.assertIn('with mode "full"', text)
        read = self.applied(self.call("tilth_read", paths=["f.rs"], mode="full"))
        self.assertRegex(read, r"\[f\.rs#[0-9A-F]{4}\]")

    def test_tagless_replace_text_with_a_wrong_count_shows_the_matches(self):
        (self.root / "f.txt").write_text(BODY)
        section = {"path": "f.txt", "ops": [
            {"op": "replace_text", "old": "row-01", "new": "X", "count": 3}]}
        text = self.refused(self.call("tilth_write", edits=[section]))
        paths = json.loads(READ_PATHS.search(text).group(1))
        self.assertEqual(paths, ["f.txt#10-19"])
        self.assertIn("fix", text)
        self.assertNotIn("resend this section", text)
        # The named read, then the fixed op with the tag it returns.
        tag = self.read_tag(*paths)
        fixed = {"op": "replace_text", "old": "row-01", "new": "X", "count": 10}
        self.applied(self.call("tilth_write", edits=[
            {"path": "f.txt", "tag": tag, "ops": [fixed]}]))
        self.assertEqual((self.root / "f.txt").read_text(), BODY.replace("row-01", "X"))

    def test_tagless_mixed_section_names_the_line_op_lines_too(self):
        (self.root / "f.txt").write_text(BODY)
        section = {"path": "f.txt", "ops": [
            {"op": "replace_text", "old": "row-010", "new": "X"},
            {"op": "replace", "start": 80, "end": 81, "content": "Y\n"}]}
        text = self.refused(self.call("tilth_write", edits=[section]))
        paths = json.loads(READ_PATHS.search(text).group(1))
        self.assertEqual(paths, ["f.txt#10-10", "f.txt#80-81"])
        tag = self.read_tag(*paths)
        self.applied(self.call("tilth_write", edits=[{**section, "tag": tag}]))
        lines = BODY.replace("row-010", "X").splitlines(keepends=True)
        self.assertEqual((self.root / "f.txt").read_text(),
                         "".join(lines[:79]) + "Y\n" + "".join(lines[81:]))

    def test_tagless_mixed_section_on_the_empty_last_row_names_a_whole_read(self):
        # A range read cannot show the empty row after the final newline, but a
        # whole-file read can, so the hint names the whole file.
        (self.root / "f.txt").write_text(BODY)
        section = {"path": "f.txt", "ops": [
            {"op": "replace_text", "old": "row-010", "new": "X"},
            {"op": "insert_before", "line": 101, "content": "Y\n"}]}
        text = self.refused(self.call("tilth_write", edits=[section]))
        self.assertEqual(json.loads(READ_PATHS.search(text).group(1)), ["f.txt"])
        tag = TAG.search(self.applied(self.call(
            "tilth_read", paths=["f.txt"], mode="full"))).group(1)
        self.applied(self.call("tilth_write", edits=[{**section, "tag": tag}]))
        self.assertEqual((self.root / "f.txt").read_text(),
                         BODY.replace("row-010", "X") + "Y\n")

    def test_tagless_mixed_section_with_a_huge_range_answers(self):
        (self.root / "f.txt").write_text(BODY)
        text = self.refused(self.call("tilth_write", edits=[{"path": "f.txt", "ops": [
            {"op": "replace_text", "old": "row-010", "new": "X"},
            {"op": "replace", "start": 20, "end": 4000000000, "content": "Y\n"}]}]))
        self.assertEqual(json.loads(READ_PATHS.search(text).group(1)), ["f.txt"])
        self.assertEqual((self.root / "f.txt").read_text(), BODY)

    def test_tagless_refusal_does_not_locate_text_in_a_denied_file(self):
        (self.root / "f.txt").write_text(BODY)
        (self.root / ".tilthignore").write_text("f.txt\n")
        texts = [self.refused(self.call("tilth_write", edits=[{"path": "f.txt", "ops": [
            {"op": "replace_text", "old": old, "new": "X"}]}]))
            for old in ("row-015", "absent")]
        # A match and a miss get the same refusal, so it reveals nothing.
        self.assertEqual(texts[0], texts[1])
        self.assertEqual(json.loads(READ_PATHS.search(texts[0]).group(1)), ["f.txt"])

    def test_two_file_ops_in_one_section_name_the_json_ops(self):
        text = self.refused(self.call("tilth_write", edits=[{"path": "f.txt", "ops": [
            {"op": "create_file", "content": "a\n"},
            {"op": "create_file", "content": ""}]}]))
        self.assertIn("create_file", text)
        self.assertNotIn("CREATE/REM", text)
        # Splitting delete_file then move_file into two calls would delete the
        # move source, so the hint asks for one intended file op.
        self.assertNotIn("later call", text)
        self.assertFalse((self.root / "f.txt").exists())


if __name__ == "__main__":
    unittest.main()
