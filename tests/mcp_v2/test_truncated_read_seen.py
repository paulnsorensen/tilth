"""Attack: a truncated tilth_read marks as seen only the lines it displayed (#305).

Each case reads a long section that the budget or the host limit cuts, then
sends a line op on a line past the cut. The seen-lines gate must refuse it,
because the response never showed that line. When the cut response shows
lines, a line op on a shown line must still apply.
"""
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


WIDE = "y" * 120
# 400 lines of about 130 bytes: over the 40,000-byte host limit.
SOURCE = "".join(f"v{i} = '{WIDE}'\n" for i in range(1, 401))
UNSEEN = 300
SMALL_BUDGET = 2000
LOOSE_BUDGET = 100000


class TruncatedReadSeen(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.cwd = str(self.root)
        self.target = self.root / "wide.py"
        self.target.write_text(SOURCE)
        (self.root / "small.py").write_text("a = 1\nb = 2\n")
        self.server = harness.Server()
        self.addCleanup(self.server.close)

    def read(self, paths, budget):
        """Return the wide.py tag and text of a cut read that hides line UNSEEN."""
        response = self.server.call(
            "tilth_read", {"cwd": self.cwd, "paths": paths, "budget": budget})
        text = harness.tool_result_text(response)
        self.assertIn("truncated" if budget == SMALL_BUDGET else "Next:", text)
        self.assertNotIn(f"\n{UNSEEN}:", text, "the read must not display the target line")
        return re.search(r"\[wide\.py#([0-9A-F]{4})\]", text).group(1), text

    def replace_line(self, tag, line):
        edit = {"cwd": self.cwd, "edits": [{"path": "wide.py", "tag": tag, "ops": [
            {"op": "replace", "start": line, "end": line, "content": f"v{line} = 0"}]}]}
        return self.server.call("tilth_write", edit)

    def assert_unseen_refused(self, tag):
        refused = self.replace_line(tag, UNSEEN)
        message = harness.tool_result_text(refused)
        self.assertTrue(harness.tool_is_error(refused),
                        f"an edit to an undisplayed line applied:\n{message}")
        self.assertEqual(self.target.read_text(), SOURCE, "a refused edit must not write")

    def assert_shown_applies(self, tag, text):
        self.assertIn("\n2:v2 = ", text)
        written = self.replace_line(tag, 2)
        self.assertFalse(harness.tool_is_error(written), harness.tool_result_text(written))
        self.assertIn("\nv2 = 0\n", self.target.read_text())

    def test_single_path_budget_cut(self):
        tag, _ = self.read(["wide.py#1-400"], SMALL_BUDGET)
        self.assert_unseen_refused(tag)

    def test_batch_path_budget_cut_first_section(self):
        tag, _ = self.read(["wide.py#1-400", "small.py"], SMALL_BUDGET)
        self.assert_unseen_refused(tag)

    def test_batch_path_budget_cut_last_section(self):
        tag, _ = self.read(["small.py", "wide.py#1-400"], SMALL_BUDGET)
        self.assert_unseen_refused(tag)

    def test_single_path_host_limit_cut(self):
        tag, text = self.read(["wide.py#1-400"], LOOSE_BUDGET)
        self.assert_unseen_refused(tag)
        self.assert_shown_applies(tag, text)

    def test_batch_path_host_limit_cut(self):
        tag, text = self.read(["wide.py#1-400", "small.py"], LOOSE_BUDGET)
        self.assert_unseen_refused(tag)
        self.assert_shown_applies(tag, text)


if __name__ == "__main__":
    unittest.main()
