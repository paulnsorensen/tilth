"""The engine interface: the startup check and the injection of the tilth policy."""

import json
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))

from climb import engine, policy

CLI = Path(__file__).resolve().parents[2] / "scripts" / "climb_round.py"

FAKE_POLICY = """
from dataclasses import dataclass, field
from typing import Any

@dataclass(frozen=True)
class Target:
    name: str
    classes: dict
    refused: tuple
    executable: tuple = ()
    tests: tuple = ()
    support: dict = field(default_factory=dict)
    test_module: Any = None
    inline_test: Any = None
    inline_skip: Any = None
    identity: Any = None
    budget_cmd: Any = None
    base_text_exempt: bool = False
    lab: tuple = ()
    replay_components: tuple = ()
    deploy_log: str = "sync-history.log"
    build_log: bool = False
    comparison_every: Any = None

    @property
    def components(self):
        return tuple(self.classes)

DOTFILES = Target(name="dotfiles", classes={"skill": ()}, refused=())
TARGETS = {"dotfiles": DOTFILES, "tilth": Target(name="tilth", classes={"stale": ()}, refused=())}
"""

FAKE_MAIN = """
import json, sys
import hc_policy

def main(argv=None):
    target = hc_policy.TARGETS["tilth"]
    print(json.dumps({"argv": argv, "components": list(target.components), "lab": [list(c) for c in target.lab],
                      "deploy_log": target.deploy_log, "span": target.test_module("#[cfg(test)]\\nmod tests {\\n}\\n")}))
    return 0
"""

OTHER_MODULES = {
    "hc_gate.py": 'GATE_DIR = "harness-climb/gates"\n',
    "hc_ledger.py": 'COMPARISON_VERDICTS = ("costs-less", "parity", "costs-more", "inconclusive", "blocked")\n',
    "hc_lab.py": 'REPLAY = "replay"\n',
    "hc_db.py": textwrap.dedent("""
        from pathlib import Path
        def resolve_db():
            return Path("/nonexistent/sessions.duckdb")
        def duck(db, sql):
            return [{"db": str(db), "sql": sql}]
    """),
}


class EngineTest(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix="climb-engine-"))
        (self.dir / "hc_policy.py").write_text(FAKE_POLICY)
        (self.dir / "harness_climb.py").write_text(FAKE_MAIN)
        for name, text in OTHER_MODULES.items():
            (self.dir / name).write_text(text)

    def tearDown(self):
        for path in sorted(self.dir.rglob("*"), reverse=True):
            path.unlink() if path.is_file() else path.rmdir()
        self.dir.rmdir()

    def test_complete_engine_passes_the_check(self):
        self.assertEqual(engine.check_interface(self.dir), [])

    def test_missing_engine_directory_fails_the_check(self):
        problems = engine.check_interface(self.dir / "absent")
        self.assertEqual(len(problems), 1)
        self.assertIn("not found", problems[0])

    def test_missing_target_field_fails_the_check(self):
        (self.dir / "hc_policy.py").write_text(FAKE_POLICY.replace("    build_log: bool = False\n", ""))
        self.assertIn("hc_policy.Target lacks field build_log", engine.check_interface(self.dir))

    def test_changed_gate_directory_fails_the_check(self):
        (self.dir / "hc_gate.py").write_text('GATE_DIR = "gates"\n')
        problems = engine.check_interface(self.dir)
        self.assertTrue(any("GATE_DIR" in p for p in problems), problems)

    def test_run_replaces_the_engine_copy_of_the_tilth_policy(self):
        code, payload = engine.Engine(self.dir)(["ledger", "tail", "--thread", "tilth"], Path("."))
        self.assertEqual(code, 0)
        self.assertEqual(payload["argv"], ["ledger", "tail", "--thread", "tilth"])
        self.assertEqual(tuple(payload["components"]), policy.COMPONENTS)
        self.assertEqual([tuple(c) for c in payload["lab"]], list(policy.LAB))
        self.assertEqual(payload["deploy_log"], policy.DEPLOY_LOG)
        self.assertEqual(payload["span"], [2, 3])

    def test_engine_needs_no_builtin_tilth_target(self):
        (self.dir / "hc_policy.py").write_text(FAKE_POLICY + '\nTARGETS.pop("tilth")\n')
        code, payload = engine.Engine(self.dir)(["ledger", "pending"], Path("."))
        self.assertEqual(code, 0)
        self.assertEqual(tuple(payload["components"]), policy.COMPONENTS)

    def test_incompatible_constructor_fails_at_startup(self):
        (self.dir / "hc_policy.py").write_text(
            FAKE_POLICY.replace("    refused: tuple", "    refused: tuple\n    new_field: str").replace(
                "Target(name=", 'Target(new_field="", name='
            )
        )
        self.assertTrue(engine.check_interface(self.dir))

    def test_sql_uses_the_engine_session_database(self):
        rows = engine.Engine(self.dir).sql("SELECT 1 AS n")
        self.assertEqual(rows, [{"db": "/nonexistent/sessions.duckdb", "sql": "SELECT 1 AS n"}])

    def test_run_refuses_an_engine_that_fails_the_check(self):
        (self.dir / "hc_lab.py").write_text("")
        code, payload = engine.Engine(self.dir)(["ledger", "tail"], Path("."))
        self.assertEqual(code, 2)
        self.assertEqual(payload["status"], "interface-mismatch")
        self.assertIn("hc_lab.REPLAY", json.dumps(payload["problems"]))


class CliTest(unittest.TestCase):
    def test_missing_engine_ends_at_preflight_with_a_report_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.run(
                [
                    sys.executable,
                    str(CLI),
                    "--dry-run",
                    "--engine-dir",
                    str(Path(tmp) / "absent"),
                    "--state-dir",
                    str(Path(tmp) / "state"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(proc.returncode, 2)
        report = json.loads(proc.stdout.splitlines()[-1])
        self.assertEqual((report["end_step"], report["outcome"]), ("preflight", "error"))
        self.assertIn("engine not found", report["reason"])
        self.assertTrue(report["dry_run"])


if __name__ == "__main__":
    unittest.main()
