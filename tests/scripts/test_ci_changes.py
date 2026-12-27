"""scripts/ci-changes.sh reports exactly the CI jobs whose inputs a commit changes."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "ci-changes.sh"
ALL = {"check", "benchmark", "repo_files", "markdown"}

# Changed files, then the jobs that must run.
CASES = [
    (["docs/cli.md", "README.md", "fuzz/Cargo.lock", "skills/a/SKILL.md"], set()),
    ([".hallouminate/wiki/index.md"], {"repo_files"}),
    (["CLAUDE.md"], {"repo_files"}),
    (["src/read/mod.rs"], {"check", "repo_files"}),
    (["tests/hook_cli.rs"], {"check"}),
    (["tests/bdd/README.md"], {"check"}),
    (["npm-nightly/install.js"], {"check"}),
    (["new-top-level/file"], {"check"}),
    (["benchmark/run.py"], {"benchmark"}),
    (["benchmark/hook_corpus.json"], {"check", "benchmark"}),
    (["benchmark/graduation/schema.py"], {"check", "benchmark"}),
    (["prompts/tools/read.md"], {"check", "repo_files", "markdown"}),
    (["AGENTS.md"], {"check", "repo_files", "markdown"}),
    (["scripts/regen-agents-md.sh"], {"check", "benchmark", "markdown"}),
    (["docs/cli.md", "benchmark/run.py", "src/lib.rs"], {"check", "benchmark", "repo_files"}),
    ([".github/workflows/ci.yml"], ALL),
    (["scripts/ci-changes.sh"], ALL),
]


class CiChangesTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.repo = Path(directory.name)
        self.git("init", "-q")
        self.git("commit", "-q", "--allow-empty", "-m", "base")

    def git(self, *arguments):
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
        subprocess.run(["git", *identity, *arguments], cwd=self.repo, check=True, capture_output=True)

    def jobs(self, base="HEAD^1"):
        result = subprocess.run([str(SCRIPT), base], cwd=self.repo, check=True, capture_output=True, text=True)
        report = dict(line.split("=") for line in result.stdout.splitlines())
        self.assertEqual(set(report), ALL)
        self.assertLessEqual(set(report.values()), {"true", "false"})
        return {name for name, value in report.items() if value == "true"}

    def test_each_change_runs_only_the_jobs_that_read_it(self):
        for number, (paths, expected) in enumerate(CASES):
            for path in paths:
                target = self.repo / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(f"case {number}\n")
            self.git("add", "-A")
            self.git("commit", "-q", "-m", "change")
            with self.subTest(paths=paths):
                self.assertEqual(self.jobs(), expected)

    def test_unknown_base_runs_every_job(self):
        self.assertEqual(self.jobs(base="no-such-commit"), ALL)

    def test_workflow_uses_every_output(self):
        workflow = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text()
        self.assertEqual(set(re.findall(r"steps\.changes\.outputs\.(\w+)", workflow)), ALL)
        self.assertEqual(set(re.findall(r"needs\.changes\.outputs\.(\w+)", workflow)), ALL)


if __name__ == "__main__":
    unittest.main()
