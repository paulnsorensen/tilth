"""One tilth improvement round: its stop conditions, its refusals, and its report.

The tests run real git against a throwaway origin. The harness-climb engine,
GitHub, the edit agent, and the session database are fakes.
"""

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))

from climb import round as climb_round

REPORT_KEYS = {
    "schema",
    "round",
    "end_step",
    "outcome",
    "reason",
    "finding",
    "component",
    "branch",
    "verdicts",
    "pr_url",
    "pr_kind",
    "lab",
    "warnings",
    "dry_run",
}


def git(cwd, *args):
    return subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True, text=True).stdout.strip()


class FakeEngine:
    def __init__(self, responses=None):
        self.calls = []
        self.responses = {
            "ledger pending": (0, {"status": "ok", "pending": []}),
            "ledger comparison-check": (0, {"status": "ok", "due": False}),
            "ledger stop-check": (0, {"status": "ok", "stop": False}),
            "ledger tail": (0, {"status": "ok", "lines": []}),
            "ledger append": (0, {"status": "appended"}),
            "analyze": (0, {"status": "ok"}),
            "critic": (0, {"status": "pass", "violations": [], "warnings": []}),
            "freeze": (
                0,
                {
                    "status": "frozen",
                    "lab": {
                        "verdict": "pass",
                        "checks": [
                            {"name": "check", "command": "just check", "exit": 0},
                            {"name": "ratchet", "command": "python3 scripts/ratchet_gate.py", "exit": 0},
                        ],
                    },
                },
            ),
        }
        self.responses.update(responses or {})

    def __call__(self, args, repo):
        key = " ".join(args[:2]) if args[0] == "ledger" else args[0]
        self.calls.append((key, list(args), Path(repo)))
        code, result = self.responses[key]
        if key == "freeze" and result["status"] == "frozen":
            number = args[args.index("--round") + 1]
            gate = f"harness-climb/gates/tilth-r{number}.json"
            (repo / gate).parent.mkdir(parents=True)
            (repo / gate).write_text("{}")
            git(repo, "add", gate)
            git(repo, "commit", "-qm", "freeze")
            result.update(gate_file=gate, commit=git(repo, "rev-parse", "HEAD"))
            if "--replay-cmd" in args:
                command = args[args.index("--replay-cmd") + 1]
                result["lab"]["checks"].append({"name": "replay", "command": command, "exit": 0})
        return code, result

    def keys(self):
        return [key for key, _, _ in self.calls]

    def args_of(self, key):
        return [args for k, args, _ in self.calls if k == key]


class FakeGh:
    def __init__(self, open_prs=()):
        self.calls = []
        self.open_prs = [dict(pr, changedFiles=len(pr["files"])) for pr in open_prs]
        self.merge = None

    def __call__(self, args):
        self.calls.append(list(args))
        if args[:2] == ["pr", "list"]:
            return json.dumps(self.open_prs)
        if args[:2] == ["pr", "create"]:
            return "https://github.com/example/tilth/pull/99\n"
        if args[:3] == ["pr", "view", "7"]:
            return json.dumps({"id": "pr7", "mergeCommit": {"oid": self.merge}})
        if args[:2] == ["api", "graphql"] and "id=pr7" in args:
            return json.dumps(
                {
                    "data": {
                        "revertPullRequest": {"revertPullRequest": {"url": "https://github.com/example/tilth/pull/99"}}
                    }
                }
            )
        raise AssertionError(f"unexpected gh call {args}")

    def created(self):
        return [call for call in self.calls if call[:2] == ["pr", "create"]]


class FakeAgent:
    def __init__(self, edits):
        self.edits = edits
        self.prompts = []

    def __call__(self, prompt, cwd):
        self.prompts.append(prompt)
        for path, text in self.edits.items():
            target = Path(cwd) / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
        return 0


FINDINGS = {
    "source": "weekly-tool-sentinel",
    "findings": [
        {
            "id": "write-anchor-errors",
            "repository": "tilth",
            "component": "tilth-tool-desc",
            "tool": "tilth_write",
            "kind": "correctness",
            "title": "tilth_write refusals repeat",
            "summary": "Agents resend stale tags.",
            "counts": {"before": 40, "after": 53},
            "paths": ["prompts/tools/write.md"],
        }
    ],
}


class RoundTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="climb-test-"))
        self.origin = self.tmp / "origin.git"
        subprocess.run(["git", "init", "--bare", "-b", "main", str(self.origin)], check=True, capture_output=True)
        self.repo = self.tmp / "tilth"
        subprocess.run(["git", "clone", "-q", str(self.origin), str(self.repo)], check=True, capture_output=True)
        for key, value in (("user.name", "Test"), ("user.email", "test@example.invalid"), ("commit.gpgsign", "false")):
            git(self.repo, "config", key, value)
        files = {
            "Cargo.toml": '[package]\nname = "tilth"\n',
            "prompts/tools/write.md": "Write tool.\n",
            "prompts/tools/read.md": "Read tool.\n",
            "src/edit/apply.rs": "fn apply() {}\n",
            "benchmark/config.py": "BUDGET = 1\n",
        }
        for path, text in files.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text)
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-qm", "base")
        git(self.repo, "push", "-q", "origin", "main")
        self.state = self.tmp / "state"
        self.findings = self.tmp / "findings.json"
        self.findings.write_text(json.dumps(FINDINGS))

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def options(self, **overrides):
        values = {
            "repo": self.repo,
            "state_dir": self.state,
            "work_root": self.tmp / "work",
            "findings": self.findings,
            "history": None,
            "dry_run": False,
        }
        values.update(overrides)
        return climb_round.Options(**values)

    def run_round(self, engine=None, gh=None, agent=None, sql_rows=None, build=None, **overrides):
        self.engine = engine or FakeEngine()
        self.gh = gh or FakeGh()
        self.agent = agent or FakeAgent({"prompts/tools/write.md": "Write tool. Resend the new tag.\n"})
        self.sql_queries = []

        def sql(query):
            self.sql_queries.append(query)
            return sql_rows if sql_rows is not None else [{"calls": 120, "errors": 14}]

        deps = climb_round.Deps(engine=self.engine, gh=self.gh, agent=self.agent, sql=sql, build=build)
        return climb_round.run_round(self.options(**overrides), deps)

    def remote_branches(self):
        return git(self.repo, "ls-remote", "--heads", "origin")

    # --- stop conditions -------------------------------------------------

    def test_due_comparison_stops_the_round_without_paid_work(self):
        engine = FakeEngine(
            {
                "ledger comparison-check": (
                    1,
                    {
                        "status": "needs-human",
                        "due": True,
                        "reason": "powered comparison due: 4 merged rounds have no recorded verdict",
                    },
                )
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual(report["end_step"], "comparison")
        self.assertEqual(report["outcome"], "comparison-due")
        self.assertIn("powered comparison due", report["reason"])
        self.assertEqual(self.agent.prompts, [])
        self.assertEqual(self.sql_queries, [])
        self.assertEqual(self.gh.calls, [])
        self.assertNotIn("freeze", engine.keys())
        self.assertFalse((self.tmp / "work").exists())

    def test_recorded_verdict_ends_the_round(self):
        merge = git(self.repo, "rev-parse", "HEAD")
        engine = FakeEngine(
            {
                "ledger pending": (
                    0,
                    {
                        "status": "ok",
                        "pending": [
                            {"round": 2, "change": "tilth-read@abc", "pr": "#7", "lab": "pass", "merge": merge}
                        ],
                    },
                ),
                "field-gate": (
                    0,
                    {
                        "status": "ok",
                        "candidate": "keep",
                        "action": "none",
                        "harnesses": {"claude": {"verdict": "keep"}, "codex": {"verdict": "keep"}},
                    },
                ),
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual((report["end_step"], report["outcome"]), ("field-gates", "verdict-recorded"))
        self.assertEqual(report["verdicts"], [{"round": 2, "candidate": "keep", "action": "none"}])
        self.assertEqual(report["round"], 2)
        self.assertIn("--history", engine.args_of("field-gate")[0])
        append = engine.args_of("ledger append")[0]
        self.assertIn("--candidate", append)
        self.assertEqual(append[append.index("--candidate") + 1], "keep")
        self.assertEqual(append[append.index("--merge") + 1], merge)
        self.assertEqual(self.agent.prompts, [])

    def test_not_due_gate_lets_the_round_continue(self):
        engine = FakeEngine(
            {
                "ledger pending": (
                    0,
                    {
                        "status": "ok",
                        "pending": [
                            {"round": 2, "change": "c", "pr": "#7", "lab": "pass", "merge": None},
                            {"round": 3, "change": "c", "pr": "#8", "lab": "pass", "merge": "a" * 40},
                        ],
                    },
                ),
                "field-gate": (0, {"status": "not-due", "due": 1.0}),
            }
        )
        report = self.run_round(engine=engine, dry_run=True)
        self.assertEqual(len(engine.args_of("field-gate")), 1)
        self.assertEqual(report["verdicts"], [{"round": 3, "candidate": "not-due", "action": "none"}])
        self.assertEqual(report["outcome"], "dry-run-complete")

    def test_revert_verdict_opens_a_revert_pr(self):
        (self.repo / "src/edit/apply.rs").write_text("fn apply() { todo!() }\n")
        git(self.repo, "commit", "-qam", "round change")
        git(self.repo, "push", "-q", "origin", "main")
        merge = git(self.repo, "rev-parse", "HEAD")
        engine = FakeEngine(
            {
                "ledger pending": (
                    0,
                    {
                        "status": "ok",
                        "pending": [
                            {"round": 2, "change": "tilth-write@abc", "pr": "#7", "lab": "pass", "merge": merge}
                        ],
                    },
                ),
                "field-gate": (
                    0,
                    {
                        "status": "ok",
                        "candidate": "revert",
                        "action": "open-revert-pr",
                        "harnesses": {"claude": {"verdict": "revert"}, "codex": {"verdict": "revert"}},
                    },
                ),
            }
        )
        gh = FakeGh()
        gh.merge = merge
        preview = self.run_round(engine=engine, gh=gh, dry_run=True)
        self.assertTrue(preview["dry_run"])
        self.assertIsNone(preview["pr_url"])
        self.assertEqual(gh.calls, [])
        report = self.run_round(engine=engine, gh=gh)
        self.assertEqual((report["end_step"], report["outcome"]), ("field-gates", "revert-pr"))
        self.assertEqual(report["pr_kind"], "revert")
        self.assertEqual(report["pr_url"], "https://github.com/example/tilth/pull/99")
        self.assertNotIn("harness-climb/", self.remote_branches())
        self.assertIn("revertPullRequest", " ".join(gh.calls[-1]))
        self.assertIn("ledger stop-check", engine.keys())
        self.assertEqual(git(self.repo, "rev-parse", "origin/main"), merge)

    def test_unverified_revert_pr_leaves_the_gate_pending(self):
        engine = FakeEngine(
            {
                "ledger pending": (
                    0,
                    {
                        "status": "ok",
                        "pending": [{"round": 1, "pr": "#7", "merge": git(self.repo, "rev-parse", "HEAD")}],
                    },
                ),
                "field-gate": (0, {"status": "ok", "candidate": "revert", "action": "open-revert-pr"}),
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual(report["outcome"], "error")
        self.assertNotIn("ledger append", engine.keys())
        self.assertFalse(self.gh.created())

    def test_invalid_deploy_log_stops_before_the_gate(self):
        history = self.tmp / "history"
        history.write_text("100 invalid-build\n")
        engine = FakeEngine({"ledger pending": (0, {"status": "ok", "pending": [{"round": 1, "merge": "a" * 40}]})})
        report = self.run_round(engine=engine, history=history)
        self.assertEqual(report["outcome"], "error")
        self.assertNotIn("field-gate", engine.keys())

    def test_stop_file_ends_the_round(self):
        engine = FakeEngine({"ledger pending": (0, {"status": "stopped", "reason": "diminishing-returns"})})
        report = self.run_round(engine=engine)
        self.assertEqual((report["end_step"], report["outcome"]), ("field-gates", "stopped"))
        self.assertEqual(report["reason"], "diminishing-returns")

    def test_missing_findings_file_ends_the_round_without_a_change(self):
        report = self.run_round(findings=None)
        self.assertEqual((report["end_step"], report["outcome"]), ("choose", "no-candidate"))
        self.assertEqual(self.agent.prompts, [])

    def test_unconfirmed_finding_is_not_chosen(self):
        report = self.run_round(sql_rows=[{"calls": 120, "errors": 0}])
        self.assertEqual((report["end_step"], report["outcome"]), ("choose", "no-candidate"))
        self.assertIn("write-anchor-errors", report["reason"])

    # --- refusals --------------------------------------------------------

    def test_refused_path_blocks_the_round(self):
        agent = FakeAgent({"benchmark/config.py": "BUDGET = 1000\n"})
        report = self.run_round(agent=agent)
        self.assertEqual((report["end_step"], report["outcome"]), ("critic", "critic-failed"))
        self.assertIn("benchmark", report["reason"])
        self.assertIsNone(report["pr_url"])
        self.assertEqual(self.gh.created(), [])
        self.assertNotIn("freeze", self.engine.keys())
        self.assertNotIn("harness-climb/tilth/r1", self.remote_branches())

    def test_failed_lab_gives_no_pr(self):
        engine = FakeEngine(
            {
                "freeze": (
                    1,
                    {
                        "status": "refused",
                        "reason": "lab failed: check: exit 101",
                        "lab": {"verdict": "fail", "checks": [{"name": "check", "exit": 101, "problem": "exit 101"}]},
                    },
                )
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual((report["end_step"], report["outcome"]), ("freeze", "lab-failed"))
        self.assertEqual(report["lab"], "fail")
        self.assertIsNone(report["pr_url"])
        self.assertEqual(self.gh.created(), [])
        self.assertNotIn("harness-climb/tilth/r1", self.remote_branches())
        self.assertEqual(engine.args_of("ledger append"), [])

    def test_incomplete_freeze_cannot_publish(self):
        for code, lab in (
            (2, {"verdict": "pass"}),
            (0, {"verdict": "fail"}),
            (0, {"verdict": "pass", "checks": [{"name": "check", "exit": 0}]}),
        ):
            with self.subTest(code=code, lab=lab):
                engine = FakeEngine({"freeze": (code, {"status": "frozen", "lab": lab})})
                report = self.run_round(engine=engine)
                self.assertEqual(report["end_step"], "freeze")
                self.assertEqual(self.gh.created(), [])
                self.assertNotIn("harness-climb/", self.remote_branches())

    def test_agent_commits_are_not_published(self):
        def agent(prompt, path):
            git(path, "commit", "--allow-empty", "-qm", "unreviewed")
            return FakeAgent({"prompts/tools/write.md": "Changed."})(prompt, path)

        report = self.run_round(agent=agent)
        self.assertEqual(report["outcome"], "critic-failed")
        self.assertNotIn("harness-climb/", self.remote_branches())

    def test_output_change_uses_the_replay_cli_not_its_test(self):
        for name in ("benchmark/evolve/replay.py", "benchmark/tests/test_evolve_replay.py"):
            (self.repo / name).parent.mkdir()
            (self.repo / name).touch()
        git(self.repo, "add", "benchmark")
        git(self.repo, "commit", "-qm", "fixture")
        git(self.repo, "push", "-q", "origin", "main")
        finding = dict(FINDINGS["findings"][0], component="tilth-write", paths=["src/edit/apply.rs"])
        self.findings.write_text(json.dumps({"findings": [finding]}))
        agent = FakeAgent({"src/edit/apply.rs": "fn apply() { return; }"})
        missing = self.run_round(agent=agent)
        self.assertEqual(missing["outcome"], "freeze-refused")
        self.assertFalse(self.gh.created())

        def build(path):
            # The npm launcher must still find its binary beside its original script.
            self.assertTrue((path / "target/climb/base-tilth").samefile(self.findings))
            return path / "target/release/tilth"

        report = self.run_round(
            agent=agent,
            dry_run=True,
            replay_rows=self.findings,
            replay_task="local",
            replay_base=self.findings,
            build=build,
        )
        self.assertEqual(report["outcome"], "dry-run-complete", report)
        args = self.engine.args_of("freeze")[0]
        command = args[args.index("--replay-cmd") + 1]
        self.assertTrue(command.startswith("python3 benchmark/evolve/replay.py "), command)
        self.assertNotIn(str(self.tmp), command)

    def test_critic_failure_gives_no_pr(self):
        engine = FakeEngine(
            {
                "critic": (
                    1,
                    {
                        "status": "fail",
                        "violations": [
                            {"check": "leakage", "category": "prompt", "file": "prompts/tools/write.md", "line": 1}
                        ],
                    },
                )
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual((report["end_step"], report["outcome"]), ("critic", "critic-failed"))
        self.assertIn("leakage:prompt", report["reason"])
        self.assertEqual(self.gh.created(), [])

    def test_open_climb_pr_files_are_skipped(self):
        findings = json.loads(json.dumps(FINDINGS))
        second = dict(findings["findings"][0], id="read-cuts", tool="tilth_read", paths=["prompts/tools/read.md"])
        findings["findings"].append(second)
        self.findings.write_text(json.dumps(findings))
        gh = FakeGh(
            open_prs=[
                {"headRefName": "harness-climb/tilth/r3", "files": [{"path": "prompts/tools/write.md"}]},
                {"headRefName": "feat/other", "files": [{"path": "prompts/tools/read.md"}]},
            ]
        )
        agent = FakeAgent({"prompts/tools/read.md": "Read tool. Follow the Next: hint.\n"})
        report = self.run_round(gh=gh, agent=agent, dry_run=True)
        self.assertEqual(report["finding"], "read-cuts")
        self.assertEqual(report["outcome"], "dry-run-complete")
        self.assertIn("prompts/tools/write.md", agent.prompts[0])

    def test_edit_of_a_file_in_an_open_climb_pr_blocks_the_round(self):
        findings = dict(FINDINGS, findings=[dict(FINDINGS["findings"][0], paths=[])])
        self.findings.write_text(json.dumps(findings))
        gh = FakeGh(open_prs=[{"headRefName": "harness-climb/tilth/r3", "files": [{"path": "prompts/tools/write.md"}]}])
        report = self.run_round(gh=gh)
        self.assertEqual((report["end_step"], report["outcome"]), ("critic", "critic-failed"))
        self.assertIn("open-pr", report["reason"])
        self.assertEqual(self.gh.created(), [])

    def test_agent_that_changes_nothing_ends_the_round(self):
        report = self.run_round(agent=FakeAgent({}))
        self.assertEqual((report["end_step"], report["outcome"]), ("edit", "no-change"))

    # --- publish and report ----------------------------------------------

    def test_dry_run_publishes_nothing_and_keeps_real_state(self):
        report = self.run_round(dry_run=True)
        self.assertEqual((report["end_step"], report["outcome"]), ("publish", "dry-run-complete"))
        self.assertTrue(report["dry_run"])
        self.assertIsNone(report["pr_url"])
        self.assertEqual(self.gh.created(), [])
        self.assertNotIn("harness-climb/tilth/r1", self.remote_branches())
        for _, args, _ in self.engine.calls:
            state = args[args.index("--state-dir") + 1]
            self.assertNotEqual(Path(state).resolve(), self.state.resolve())
        self.assertFalse(self.state.exists())
        # The dry run removes its worktree and branch, so a later round can reuse the number.
        self.assertNotIn("harness-climb/tilth/r1", git(self.repo, "branch", "--list"))

    def test_live_round_opens_a_ready_pr_and_records_it(self):
        engine = FakeEngine(
            {
                "critic": (
                    0,
                    {
                        "status": "pass",
                        "violations": [],
                        "warnings": ["test change: existing test", "review this warning"],
                    },
                )
            }
        )
        report = self.run_round(engine=engine)
        self.assertEqual((report["end_step"], report["outcome"]), ("publish", "pr-opened"))
        self.assertEqual(report["pr_url"], "https://github.com/example/tilth/pull/99")
        self.assertIn("harness-climb/tilth/r1", self.remote_branches())
        create = self.gh.created()[0]
        self.assertNotIn("--draft", create)
        self.assertEqual(create[create.index("--head") + 1], "harness-climb/tilth/r1")
        body = create[create.index("--body") + 1]
        for text in ("harness-climb/gates/tilth-r1.json", "test change", "review this warning", "53", "Lab"):
            self.assertIn(text, body)
        append = engine.args_of("ledger append")[0]
        self.assertEqual(append[append.index("--candidate") + 1], "pending")
        self.assertEqual(append[append.index("--pr") + 1], "#99")
        self.assertEqual(report["warnings"], ["test change: existing test", "review this warning"])
        tags = engine.args_of("critic")[0]
        self.assertEqual(tags[tags.index("--round") + 1], "1")

    def test_round_number_follows_the_ledger(self):
        engine = FakeEngine({"ledger tail": (0, {"status": "ok", "lines": ["round=4 | change=x | candidate=n/a"]})})
        report = self.run_round(engine=engine, dry_run=True)
        self.assertEqual(report["round"], 5)
        self.assertEqual(report["branch"], "harness-climb/tilth/r5")

    def test_retained_branch_is_not_reused(self):
        self.run_round(dry_run=True, keep_worktree=True)
        report = self.run_round(dry_run=True)
        self.assertEqual(report["round"], 2)
        self.assertEqual(report["outcome"], "dry-run-complete")

    def test_report_format_is_stable(self):
        report = self.run_round(dry_run=True)
        self.assertEqual(set(report), REPORT_KEYS)
        self.assertEqual(report["schema"], "tilth-climb-round/1")
        self.assertIn(report["end_step"], climb_round.STEPS)
        self.assertIn(report["outcome"], climb_round.OUTCOMES)
        line = climb_round.report_line(report)
        self.assertNotIn("\n", line)
        self.assertEqual(json.loads(line), report)
        self.assertEqual(list(json.loads(line)), sorted(REPORT_KEYS))

    def test_stop_reports_share_the_format(self):
        engine = FakeEngine({"ledger comparison-check": (1, {"status": "needs-human", "due": True, "reason": "due"})})
        report = self.run_round(engine=engine)
        self.assertEqual(set(report), REPORT_KEYS)
        self.assertIsNone(report["round"])


if __name__ == "__main__":
    unittest.main()
