"""Exercise line-addressable data outlines through a live MCP session."""
import re
import unittest

import harness


class StructuredOutlines(unittest.TestCase):
    def setUp(self):
        padding = "# " + "fixture padding\n# ".join(["x" * 85] * 320) + "\n"
        self.workflow = (
            "jobs:\n  test:\n    steps:\n"
            "      - name: Build\n        run: make\n"
            "      - name: Test\n        run: make test\n"
            + padding
        )
        self.cwd = harness.git_fixture(self, {
            "workflow.yml": self.workflow,
            "config.json": (
                '{\n  "steps": [\n    {\n      "name": "Build"\n    },\n'
                '    {"name": "Test"}\n  ],\n  "padding": "'
                + "x" * 25_000 + '"\n}\n'
            ),
            "config.toml": (
                "[tool]\nname = 'demo'\nsteps = [\n  'Build',\n  'Test',\n]\n"
                "[[jobs]]\nname = 'Build'\n\n[[jobs]]\nname = 'Test'\n" + padding
            ),
            "broken.yml": "before: yes\nbroken: [nope\nafter: yes\n" + padding,
            "broken.json": '{"oops": [\n' + '  "' + "x" * 25_000 + '"\n',
            "broken.toml": "before = 1\nbroken = @\nafter = 2\n" + padding,
            "flat.json": "{\n" + ",\n".join(f'  "key{i}": {i}' for i in range(4000)) + "\n}\n",
        })
        self.server = harness.Server(cwd=self.cwd)
        self.addCleanup(self.server.close)

    def read(self, path, budget=450):
        reply = self.server.call("tilth_read", {
            "paths": [path], "cwd": str(self.cwd), "budget": budget,
        })
        self.assertFalse(harness.tool_is_error(reply), reply)
        text = harness.tool_result_text(reply)
        self.assertLessEqual(len(text.encode()), budget * 4, text)
        return text

    def test_workflow_items_have_exact_ranges_and_require_a_source_read(self):
        outline = self.read("workflow.yml")
        self.assertIn("[keys]", outline)
        self.assertRegex(outline, r"(?m)^\[4-5\].*name: Build$")
        self.assertRegex(outline, r"(?m)^\[6-7\].*name: Test$")
        self.assertNotIn("4:      - name: Build", outline)

        source = self.read("workflow.yml#4-5")
        self.assertIn("4:      - name: Build\n5:        run: make", source)
        self.assertNotIn("name: Test", source)
        tag = re.search(r"\[workflow\.yml#([0-9A-Fa-f]{4})\]", source).group(1)
        reply = self.server.call("tilth_write", {
            "cwd": str(self.cwd),
            "edits": [{
                "path": "workflow.yml", "tag": tag,
                "ops": [{"op": "replace", "start": 6, "end": 6, "content": "      - name: Changed"}],
            }],
        })
        self.assertTrue(harness.tool_is_error(reply), reply)
        self.assertIn("never displayed", harness.tool_result_text(reply))
        self.assertEqual((self.cwd / "workflow.yml").read_text(), self.workflow)

        sibling = self.read("workflow.yml#6-7")
        self.assertIn("6:      - name: Test\n7:        run: make test", sibling)
        self.assertNotIn("name: Build", sibling)

    def test_json_items_and_keys_reread(self):
        outline = self.read("config.json")
        self.assertIn("[keys]", outline)
        self.assertRegex(outline, r"(?m)^\[2-7\].*steps")
        self.assertRegex(outline, r"(?m)^\[3-5\].*0")
        self.assertRegex(outline, r"(?m)^\[4\].*name: \"Build\"$")
        self.assertRegex(outline, r"(?m)^\[6\].*1")
        source = self.read("config.json#3-5")
        self.assertIn('4:      "name": "Build"', source)
        self.assertNotIn('"Test"', source)

    def test_toml_tables_and_items_reread(self):
        outline = self.read("config.toml")
        self.assertIn("[keys]", outline)
        self.assertRegex(outline, r"(?m)^\[1-6\].*tool")
        self.assertRegex(outline, r"(?m)^\[3-6\].*steps")
        self.assertRegex(outline, r"(?m)^\[4\].*0.*Build")
        self.assertRegex(outline, r"(?m)^\[5\].*1.*Test")
        self.assertRegex(outline, r"(?m)^\[7-8\].*jobs")
        self.assertRegex(outline, r"(?m)^\[10-11\].*jobs")
        source = self.read("config.toml#7-8")
        self.assertIn("7:[[jobs]]\n8:name = 'Build'", source)
        self.assertNotIn("'Test'", source)

    def test_malformed_files_return_a_bounded_diagnostic(self):
        for path in ("broken.yml", "broken.json", "broken.toml"):
            with self.subTest(path=path):
                outline = self.read(path)
                self.assertIn("parse error", outline.lower())
                self.assertNotIn("x" * 100, outline)

    def test_flat_outline_fits_budget_without_cutting_a_row(self):
        outline = self.read("flat.json", budget=180)
        self.assertIn("[keys]", outline)
        keys = [line for line in outline.splitlines() if re.match(r"^\[\d+\] key", line)]
        self.assertGreater(len(keys), 1, outline)
        for line in keys:
            self.assertRegex(line, r"^\[\d+\] key\d+: \d+$")
        self.assertRegex(outline, r"(?i)truncated|omitted")


if __name__ == "__main__":
    unittest.main()
