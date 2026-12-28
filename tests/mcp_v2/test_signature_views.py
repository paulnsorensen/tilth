"""The live MCP views share declaration headers, not numbered source."""
import os
import re
import tempfile
import unittest
from pathlib import Path

import harness


def setUpModule():
    harness.build_if_needed()


SOURCE = """\
export function App({ title }) { return appBody(title); }
function options(
    input: Options = {},
    set = { ready: true },
): { ok: boolean } { return optionsBody(input, set); }
class Panel { render({title}: Props): string { return methodBody(title); } }
"""


class SignatureViews(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cwd = directory.name
        self.file = Path(self.cwd) / "view.ts"
        self.file.write_text(SOURCE)
        (Path(self.cwd) / "other.ts").write_text("function other() {}\n")

    def request(self, rid, mode, paths=None):
        return harness.tools_call_request(rid, "tilth_read", {
            "cwd": self.cwd, "paths": paths or ["view.ts"], "mode": mode,
        })

    def run_requests(self, *requests, **env):
        result = harness.run_mcp(
            [], [harness.initialize_request(), *requests], env={**os.environ, **env},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def check_view(self, response, mode):
        self.assertFalse(harness.tool_is_error(response), response)
        text = harness.tool_result_text(response)
        self.assertIn(f"[{mode}]", text)
        self.assertIn("export function App({ title })", text)
        self.assertIn(
            "function options(input: Options = {}, set = { ready: true }): { ok: boolean }", text,
        )
        self.assertIn("render({title}: Props): string", text)
        for marker in ("appBody", "optionsBody", "methodBody"):
            self.assertNotIn(marker, text)
        self.assertNotRegex(text, r"\[view\.ts#[0-9A-F]{4}\]")
        return text

    def test_explicit_signature(self):
        result = self.run_requests(self.request(2, "signature"))
        text = self.check_view(result.response_by_id(2), "signature")
        self.assertIn("\n1:export function App({ title })\n", text)
        self.assertIn("\n2:function options(", text)
        self.assertIn("\n6:class Panel\n", text)
        self.assertTrue(text.endswith("\n6:render({title}: Props): string"), text)

    def test_signature_of_callable_initializers(self):
        self.file.write_text(
            "export const App = ({title}: Props): string => { return arrowBody(title); };\n"
            "export default function () { return functionBody(); }\n",
        )
        result = self.run_requests(self.request(2, "signature"))
        response = result.response_by_id(2)
        self.assertFalse(harness.tool_is_error(response), response)
        text = harness.tool_result_text(response)
        self.assertEqual(text.splitlines()[-2:], [
            "1:export const App = ({title}: Props): string =>",
            "2:export default function ()",
        ])

    def test_code_outline_when_full_read_hits_cap(self):
        result = self.run_requests(self.request(2, "full"), TILTH_FULL_SIZE_CAP="100")
        text = self.check_view(result.response_by_id(2), "outline")
        self.assertRegex(text, r"(?m)^\[2-5\]\s+fn options")

    def test_batch_signature(self):
        request = self.request(2, "signature", ["view.ts", "other.ts"])
        result = self.run_requests(request)
        text = self.check_view(result.response_by_id(2), "signature")
        self.assertIn("\n1:function other()", text)

    def assert_summary_not_seen(self, mode, paths):
        initial = self.run_requests(self.request(2, "full", ["view.ts#1-1"]))
        text = harness.tool_result_text(initial.response_by_id(2))
        tag = re.search(r"\[view\.ts#([0-9A-F]{4})\]", text).group(1)
        write = harness.tools_call_request(5, "tilth_write", {
            "cwd": self.cwd, "edits": [{"path": "view.ts", "tag": tag, "ops": [
                {"op": "replace", "start": 2, "end": 2, "content": "not_seen()"},
            ]}],
        })
        # Establish a valid session tag, but do not read line 2 as source.
        result = self.run_requests(
            self.request(2, "full", ["view.ts#1-1"]), self.request(3, mode, paths), write,
            TILTH_FULL_SIZE_CAP="100",
        )
        outcome = result.response_by_id(5)
        self.assertTrue(harness.tool_is_error(outcome), outcome)
        refusal = harness.tool_result_text(outcome)
        self.assertIn("was never displayed under this tag", refusal)
        self.assertIn("\n2:function options(", refusal)
        self.assertEqual(self.file.read_text(), SOURCE)

    def test_signature_does_not_mark_its_anchor_seen(self):
        self.assert_summary_not_seen("signature", ["view.ts"])

    def test_batch_signature_does_not_mark_its_anchor_seen(self):
        self.assert_summary_not_seen("signature", ["view.ts", "other.ts"])

    def test_code_outline_does_not_mark_its_anchor_seen(self):
        self.assert_summary_not_seen("full", ["view.ts"])
