"""A re-read returns the text; only a caller's `if_modified_since` returns a stub.

One server serves every agent context of a session (a parent and its
subagents), and a call names no context. A stub keyed on what the server
displayed can reach a context that never got the text, so only the caller's
own timestamp can make a read a stub.
"""
import json
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


SOURCE = "".join(f"let value_{i} = {i};\n" for i in range(30))
FUTURE = "2099-01-01T00:00:00Z"


def since_stub(target):
    return re.compile(
        r"^# " + re.escape(target) + r" \(unchanged @ " + re.escape(FUTURE)
        + r"\)\. To re-send, repeat the call without if_modified_since\.$", re.M)


class UnchangedReread(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.cwd = self.directory.name
        self.file = Path(self.cwd) / "a.rs"
        self.file.write_text(SOURCE)

    def reads(self, *calls):
        requests = [harness.initialize_request()]
        for i, args in enumerate(calls, start=2):
            requests.append(harness.tools_call_request(
                i, "tilth_read", {"cwd": self.cwd, **args}))
        result = harness.run_mcp([], requests)
        return [harness.tool_result_text(result.response_by_id(i))
                for i in range(2, 2 + len(calls))]

    # The second call stands for a subagent: it shares the server with the
    # context that made the first call, but it never got that response.
    def test_path_shown_only_to_another_context_is_sent_in_full(self):
        first, second = self.reads({"paths": ["a.rs"]}, {"paths": ["a.rs"]})
        self.assertIn("value_29", first)
        self.assertIn("value_29", second)
        self.assertNotIn("unchanged", second)

    def test_section_shown_only_to_another_context_is_sent_in_full(self):
        _, second = self.reads({"paths": ["a.rs#2-5"]}, {"paths": ["a.rs#3-4"]})
        self.assertIn("value_3 = 3", second)
        self.assertNotIn("unchanged", second)

    def test_batch_shown_only_to_another_context_is_sent_in_full(self):
        _, second = self.reads({"paths": ["a.rs"]}, {"paths": ["a.rs", "a.rs#2-3"]})
        self.assertIn("value_29", second)
        self.assertNotIn("unchanged", second)

    def test_lines_shown_before_a_cut_are_sent_again(self):
        big = Path(self.cwd) / "big.rs"
        big.write_text("".join(f"let value_{i} = {i};\n" for i in range(2500)))
        _, second = self.reads(
            {"paths": ["big.rs"], "mode": "full", "budget": 100000},
            {"paths": ["big.rs#10-20"]})
        self.assertIn("value_15 = 15", second)
        self.assertNotIn("unchanged", second)

    def test_if_modified_since_stub_names_the_original_call(self):
        whole, section = self.reads(
            {"paths": ["a.rs"], "if_modified_since": FUTURE},
            {"paths": ["a.rs#3-4"], "if_modified_since": FUTURE})
        for text in (whole, section):
            self.assertRegex(text, since_stub("a.rs"))
            self.assertNotIn("value_3 = 3", text)
            self.assertNotIn("mode", text)

    def test_batched_if_modified_since_stub_names_the_original_call(self):
        (text,) = self.reads({"paths": ["a.rs", "a.rs#2-3"], "if_modified_since": FUTURE})
        self.assertRegex(text, since_stub("a.rs"))
        self.assertNotIn("value_2 = 2", text)
        self.assertNotIn("mode", text)

    def test_changed_file_sends_the_text(self):
        requests = [
            harness.initialize_request(),
            harness.tools_call_request(2, "tilth_read", {"cwd": self.cwd, "paths": ["a.rs"]}),
        ]
        first = harness.tool_result_text(harness.run_mcp([], requests).response_by_id(2))
        tag = re.search(r"#([0-9A-F]{4})\]", first).group(1)
        edit = {"cwd": self.cwd, "edits": [{"path": "a.rs", "tag": tag, "ops": [
            {"op": "replace_text", "old": "value_3 = 3", "new": "value_3 = 33"}]}]}
        requests.append(harness.tools_call_request(3, "tilth_write", edit))
        requests.append(harness.tools_call_request(
            4, "tilth_read", {"cwd": self.cwd, "paths": ["a.rs"]}))
        responses = harness.run_mcp([], requests)
        third = harness.tool_result_text(responses.response_by_id(4))
        self.assertIn("value_3 = 33", third)
        self.assertNotIn("unchanged", third)

    def test_oversized_read_is_not_a_stub_later(self):
        big = Path(self.cwd) / "big.rs"
        big.write_text("".join(f"let value_{i} = {i};\n" for i in range(2500)))
        first, second = self.reads(
            {"paths": ["big.rs"], "mode": "full", "budget": 100000},
            {"paths": ["big.rs#2400-2410"]})
        self.assertLessEqual(len(json.dumps(first)) - 2, 40000)
        self.assertRegex(first, r'Next: tilth_read\(paths: \["big\.rs#\d+"\]\)')
        self.assertIn("value_2400 = 2400", second)
        self.assertNotIn("unchanged", second)


class ClippedSearchThenRead(unittest.TestCase):
    """A read after a search sends its text, whatever the search showed."""

    NAMES = [f"f{i:02d}" for i in range(30)]

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.cwd = self.directory.name
        body = "".join(f'let value_{i} = "{"x" * 300}";\n' for i in range(70))
        for name in self.NAMES:
            (Path(self.cwd) / f"{name}.rs").write_text(body)

    def run_calls(self, calls):
        requests = [harness.initialize_request()]
        for i, (tool, args) in enumerate(calls, start=2):
            requests.append(harness.tools_call_request(
                i, tool, {"cwd": self.cwd, **args}))
        result = harness.run_mcp([], requests)
        return [harness.tool_result_text(result.response_by_id(i))
                for i in range(2, 2 + len(calls))]

    def test_reads_after_a_search_send_the_text(self):
        search = ("tilth_search", {"queries": [{"query": "value_3"}], "budget": 380})
        reads = [("tilth_read", {"paths": [f"{name}.rs#4-4"]}) for name in self.NAMES]
        first, *texts = self.run_calls([search, *reads])
        preview = json.loads(first)["results"][0]["preview"]
        shown = {name for name in self.NAMES
                 if re.search(rf"### {name}\.rs#[0-9A-F]{{4}}:4 \[usage\]\n-> \[4\]", preview)}
        self.assertTrue(shown, "the search should show some matches")
        for name, text in zip(self.NAMES, texts):
            self.assertIn("4:let value_3 =", text, name)
            self.assertNotIn("unchanged", text, name)

if __name__ == "__main__":
    unittest.main()
