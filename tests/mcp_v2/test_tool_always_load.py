"""Every served tool asks Claude Code to load its schema up front.

Claude Code defers MCP tool schemas behind a tool search. An agent that calls
tilth before the schema loads gets an error. `_meta["anthropic/alwaysLoad"]`
on each tool object tells Claude Code to skip the deferral.
"""
import unittest

import harness

ALWAYS_LOAD = "anthropic/alwaysLoad"


def setUpModule():
    harness.build_if_needed()


class ToolAlwaysLoad(unittest.TestCase):
    def test_every_tool_sets_always_load_true(self):
        result = harness.run_mcp([], [
            harness.initialize_request(),
            harness.tools_list_request(),
        ])
        self.assertEqual(result.returncode, 0)
        response = result.response_by_id(2)
        self.assertIsNotNone(response)
        tools = response["result"]["tools"]
        self.assertEqual(
            sorted(t["name"] for t in tools),
            ["tilth_read", "tilth_search", "tilth_write"],
        )
        for tool in tools:
            with self.subTest(tool=tool["name"]):
                # `is True`: the docs define a boolean; a string "true" does not count.
                self.assertIs(tool.get("_meta", {}).get(ALWAYS_LOAD), True)


if __name__ == "__main__":
    unittest.main()
