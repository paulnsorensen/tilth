"""The real dependencies of a round: the editor process and the repository that `gh` uses."""

import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))

import climb_round as cli
from climb import findings, policy


def script(path: Path, text: str) -> Path:
    path.write_text(text)
    path.chmod(0o755)
    return path


class DepsTest(unittest.TestCase):
    def setUp(self):
        env = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        patched = mock.patch.dict(os.environ, env, clear=True)
        patched.start()
        self.addCleanup(patched.stop)
        tmp = tempfile.TemporaryDirectory(prefix="climb-cli-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def deps(self, *argv):
        return cli.make_deps(cli.parse_args(list(argv)), self.tmp)

    def test_editor_timeout_kills_its_children(self):
        marker = self.tmp / "late"
        editor = script(self.tmp / "editor", f"#!/bin/sh\n(sleep 1; touch {marker}) &\nsleep 30\n")
        with mock.patch.object(cli, "AGENT_TIMEOUT_S", 0.3), self.assertRaises(subprocess.TimeoutExpired):
            self.deps("--agent-cmd", str(editor)).agent("prompt", self.tmp)
        time.sleep(1.2)
        self.assertFalse(marker.exists(), "a child of the editor outlived the round")

    def test_editor_reads_the_prompt_and_returns_its_exit_code(self):
        editor = script(self.tmp / "editor", "#!/bin/sh\ncat > prompt.txt\nexit 3\n")
        self.assertEqual(self.deps("--agent-cmd", str(editor)).agent("fix it", self.tmp), 3)
        self.assertEqual((self.tmp / "prompt.txt").read_text(), "fix it")

    def test_gh_uses_the_origin_repository(self):
        # Without a default repository, gh prefers a remote named `upstream`: the parent of this fork.
        for args in (["init", "-q"], ["remote", "add", "origin", "https://github.com/example/fork"]):
            subprocess.run(["git", "-C", str(self.tmp), *args], check=True)
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        script(bin_dir / "gh", '#!/bin/sh\nprintf %s "$GH_REPO"\n')
        with mock.patch.dict(os.environ, {"PATH": f"{bin_dir}:{os.environ['PATH']}", "GH_REPO": "example/parent"}):
            self.assertEqual(self.deps().gh(["pr", "list"]), "https://github.com/example/fork")


class FindingsTest(unittest.TestCase):
    def test_component_without_an_editable_file_is_refused(self):
        for component in ("tilth-hook", "tilth-instructions"):
            raw = {
                "id": "x",
                "repository": "tilth",
                "component": component,
                "tool": policy.TOOLS[0],
                "counts": {"n": 1},
            }
            finding, problem = findings._finding(0, raw)
            self.assertIsNone(finding)
            self.assertIn("outside the unattended scope", problem)


if __name__ == "__main__":
    unittest.main()
