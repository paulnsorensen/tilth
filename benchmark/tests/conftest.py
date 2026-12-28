"""Shared scaffolding for tests that drive ``run.main`` against a result store."""

import hashlib
import json
import site
import subprocess
import sys
import sysconfig
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

import auth
import baselines
import external
import external.data
import external.proc
import external_support
import run
import tmp_aging
from config import DEFAULT_MAX_BUDGET_USD, ModeConfig
from tasks.base import GroundTruth, Task, TaskSource

STREAMS = Path(__file__).parent / "fixtures" / "streams"

# Fixture projects hold their own test files; they are data, not this suite's tests.
collect_ignore_glob = ["fixtures/*"]


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers", "repo_files: reads files outside benchmark/; CI runs it when they change (scripts/ci-changes.sh)")


# A runner behavior receives the cell's tee path and returns the cell cost, or raises.
Behavior = Callable[[Path], float]


@dataclass
class StoreTask(Task):
    name: str = "store_task"
    repo: str = "synthetic"
    prompt: str = "Name the dispatcher."
    capability: str = "trace"
    hide_git: bool = False
    ground_truth: GroundTruth | None = None
    source: TaskSource = TaskSource(origin="fixture", license="MIT", commit_or_tag="test-pin", transformation="test-only")

    def __post_init__(self) -> None:
        if self.ground_truth is None:
            self.ground_truth = GroundTruth(required_strings=["handler_3"])

    def check_correctness(self, result_text: str, repo_path: str) -> tuple[bool, str]:
        return True, "expected answer"


@dataclass
class Bench:
    """A hermetic ``run.main`` harness with a stubbed runner and identity probes."""

    monkeypatch: pytest.MonkeyPatch
    results_dir: Path
    cli: str = "2.1.0"
    env: str = "env-fingerprint-a"
    calls: list[tuple[str, str, int]] = field(default_factory=list)

    @property
    def store_path(self) -> Path:
        return self.results_dir / baselines.STORE_FILENAME

    def identity(self, task: str, mode: str, repetition: int, model: str = "sonnet5") -> dict:
        return run.cell_identity(
            task, mode, model, repetition,
            bare=False, reasoning_effort=None,
            max_budget_usd=DEFAULT_MAX_BUDGET_USD, strict_file_tools=False,
        )

    def row(self, task: str, mode: str, repetition: int, *, cost: float = 0.1, **fields: object) -> dict:
        return {
            "task": task, "mode": mode, "model": run.MODELS["sonnet5"], "model_alias": "sonnet5",
            "repetition": repetition, "correct": True, "correctness_reason": "stored",
            "num_turns": 1, "context_tokens": 1, "output_tokens": 1, "duration_ms": 1,
            "total_cost_usd": cost, "cost_source": "native", "reused": False,
            **self.identity(task, mode, repetition), **fields,
        }

    def seed(self, row: dict) -> None:
        baselines.store(row, path=self.store_path)

    def runner(self, behavior: Behavior) -> None:
        def fake_run_single(task_name, mode_name, model_name, repetition, **kwargs):
            self.calls.append((task_name, mode_name, repetition))
            cost = behavior(kwargs["stream_log_path"])
            return {
                "task": task_name, "mode": mode_name, "model": run.MODELS[model_name],
                "model_alias": model_name, "repetition": repetition, "correct": True,
                "correctness_reason": "fresh", "num_turns": 1, "context_tokens": 1,
                "output_tokens": 1, "duration_ms": 1, "total_cost_usd": cost,
                "cost_source": "native",
            }

        self.monkeypatch.setattr(run, "run_single", fake_run_single)

    def main(self, *argv: str) -> int:
        """Run `run.main()`; strict file tools default on for Claude, so these store tests opt out unless they choose."""
        if not {"--strict-file-tools", "--no-strict-file-tools"} & set(argv):
            argv = (*argv, "--no-strict-file-tools")
        self.monkeypatch.setattr(sys, "argv", ["run.py", *argv])
        try:
            run.main()
        except SystemExit as error:
            return error.code if isinstance(error.code, int) else 1
        return 0

    def output_rows(self) -> list[dict]:
        newest = max(self.results_dir.glob("benchmark_*.jsonl"), key=lambda path: path.stat().st_mtime_ns)
        return [json.loads(line) for line in newest.read_text().splitlines()]

    def stored_rows(self) -> list[dict]:
        return baselines.load_rows(self.store_path)


@pytest.fixture(autouse=True)
def hermetic_version_probes(monkeypatch: pytest.MonkeyPatch) -> None:
    """Keep host toolchain and agent CLI probes out of every test's subprocess stubs."""
    monkeypatch.setattr(run, "_probe_version", lambda argv: f"{argv[0]} test-version")
    monkeypatch.setattr(run, "_run_probe", lambda argv: f"{argv[0]} test-version")


REAL_CODEX_CATALOG_FILE = run._codex_catalog_file
HERMETIC_CODEX_CATALOG = Path("/hermetic/codex-catalogs/catalog-hermetic.json")


@pytest.fixture(autouse=True)
def hermetic_codex_catalog(monkeypatch: pytest.MonkeyPatch) -> None:
    """Keep the real ``codex debug models`` out of every test; catalog tests restore ``REAL_CODEX_CATALOG_FILE``."""
    monkeypatch.setattr(run, "_codex_catalog_file", lambda: HERMETIC_CODEX_CATALOG)


@pytest.fixture(autouse=True)
def hooks_without_capture(monkeypatch: pytest.MonkeyPatch) -> None:
    """Start each test with hook calls that do not use ``--allow-capture``; an evolve run turns it on."""
    monkeypatch.setattr(run, "_hook_capture", False)


@pytest.fixture(autouse=True)
def hermetic_claude_pin(monkeypatch: pytest.MonkeyPatch) -> None:
    """Spawn plain ``claude`` and skip the pin check; tests of the pin restore the real functions."""
    monkeypatch.setattr(run, "resolve_claude_binary", lambda: "claude")
    monkeypatch.setattr(run, "require_pinned_cli", lambda *, allow_drift=False: "claude CLI: stub")


@pytest.fixture(autouse=True)
def hermetic_claude_auth(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """Run the real auth guard offline: an OAuth token, empty config and managed roots, a fake status probe.

    Also keep persistent budget files out of the real data directory.
    """
    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "oauth-fixture")
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path / "claude-config"))
    monkeypatch.setenv("TILTH_BENCH_DATA", str(tmp_path / "bench-data"))
    monkeypatch.setattr(auth, "DEFAULT_MANAGED_ROOT", tmp_path / "managed-root")
    monkeypatch.setattr(auth, "_PASSED_STATUS", set())
    monkeypatch.setattr(
        auth, "_run_status",
        lambda argv, **kwargs: subprocess.CompletedProcess(
            argv, 0, '{"authMethod": "oauth_token", "apiProvider": "firstParty"}', ""),
    )


class OfflineLogClient:
    """The default benchmark log client in tests: it refuses the first remote step, so no test fetches, pushes, or
    opens a PR. A test that publishes passes its own client against a local bare ``origin``."""

    def __init__(self, *_args, **_kwargs) -> None:
        pass

    def fetch(self, branch: str) -> str:
        raise OSError("tests reach no remote")


@pytest.fixture(autouse=True)
def hermetic_benchmark_log(monkeypatch: pytest.MonkeyPatch) -> None:
    """An evolve run in a test publishes through ``OfflineLogClient`` unless the test passes a client."""
    from evolve import logpr

    monkeypatch.setattr(logpr, "GitHubLogClient", OfflineLogClient)


def _committed_log_hashes() -> dict[str, str]:
    from evolve import benchlog

    paths = [benchlog.COMMITTED_LOG, *benchlog.chart_paths(benchlog.COMMITTED_LOG)]
    return {str(path): hashlib.sha256(path.read_bytes()).hexdigest() for path in paths}


@pytest.fixture(autouse=True, scope="session")
def committed_log_unchanged():
    """No test writes the committed benchmark/log/: its log and both charts hash the same at session end."""
    before = _committed_log_hashes()
    yield
    assert _committed_log_hashes() == before, "a test changed the committed benchmark/log/"


@pytest.fixture(autouse=True)
def hermetic_tmpfiles(monkeypatch: pytest.MonkeyPatch) -> None:
    """Model a host without systemd-tmpfiles, so the guard skips on every host; guard tests replace it."""
    monkeypatch.setattr(tmp_aging, "_cat_config", lambda: None)


@pytest.fixture
def bench(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Bench:
    source = tmp_path / "synthetic"
    source.mkdir()
    harness = Bench(monkeypatch=monkeypatch, results_dir=tmp_path / "results")
    monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)
    monkeypatch.setattr(run, "SYNTHETIC_REPO", source)
    monkeypatch.setattr(run, "RESULTS_DIR", harness.results_dir)
    monkeypatch.setattr(run, "reset_repo", lambda: None)
    monkeypatch.setattr(run, "cli_version", lambda _runner, **_kwargs: harness.cli)
    monkeypatch.setattr(run, "env_fingerprint", lambda _repo: harness.env)
    for name in ("cell_a", "cell_b", "cell_c"):
        monkeypatch.setitem(run.TASKS, name, StoreTask())
    monkeypatch.setitem(run.MODES, "plain", ModeConfig(name="plain", tools=["Read"], mcp_config_path=None, description="test arm"))
    return harness


@dataclass
class ExternalBench:
    """A temporary harness data directory with fixture upstreams and a subprocess recorder.

    ``uv`` is the only command that would reach the network: ``uv venv`` builds a
    stdlib venv that sees the host pytest, and ``uv pip`` is recorded but skipped.
    """

    data: Path
    upstream: Path
    commands: list[list[str]] = field(default_factory=list)
    cwds: list[str | None] = field(default_factory=list)

    def row(self, instance_id: str) -> dict:
        for dataset in (external.data.FEATUREBENCH, external.data.SWEBENCH_ML):
            rows = external_support.rows(dataset)
            if instance_id in rows:
                return dict(rows[instance_id])
        raise KeyError(instance_id)

    def seed(self, *instance_ids: str) -> None:
        for instance_id in instance_ids:
            self.seed_row(self.row(instance_id))

    def seed_row(self, row: dict) -> None:
        """Cache ``row`` under its dataset's pinned revision and mirror its upstream."""
        dataset = external.data.FEATUREBENCH if "repo_settings" in row else external.data.SWEBENCH_ML
        path = external.data.row_path(dataset, external.data.REVISIONS[dataset], row["instance_id"])
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(row))
        mirror = external.data.mirror_path(row["repo"])
        if not mirror.exists():
            subprocess.run(["git", "clone", "-q", "--bare", str(self.upstream / f"{row['repo']}.git"), str(mirror)],
                           check=True, capture_output=True)

    def argv_containing(self, word: str) -> list[list[str]]:
        return [argv for argv in self.commands if any(word in part for part in argv)]


def link_suite_site(venv: str) -> None:
    """Let a stdlib venv import this suite's packages.

    ``--system-site-packages`` exposes the base interpreter only. A suite run from a venv or a layered env
    (uv run --with) keeps pytest outside it, so a .pth file adds this interpreter's site directories.
    """
    purelib = Path(sysconfig.get_path("purelib", vars={"base": venv, "platbase": venv}))
    if purelib.is_dir():
        site_dirs = [*site.getsitepackages(), *([site.getusersitepackages()] if site.ENABLE_USER_SITE else []),
                     *(entry for entry in sys.path if Path(entry).name == "site-packages")]
        (purelib / "_suite_site.pth").write_text("".join(f"{path}\n" for path in dict.fromkeys(site_dirs)))


@pytest.fixture
def external_bench(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> ExternalBench:
    harness = ExternalBench(data=tmp_path / "bench-data", upstream=tmp_path / "upstream")
    monkeypatch.setenv("TILTH_BENCH_DATA", str(harness.data))
    external_support.empty_dependency_caches(monkeypatch, tmp_path)
    for repo, language in external_support.REPO_LANGUAGES.items():
        monkeypatch.setitem(external.data.REPO_LANGUAGES, repo, language)
    monkeypatch.setattr(external.data, "UPSTREAM_URL", f"file://{harness.upstream}/{{repo}}.git")
    for repo, files in external_support.projects().items():
        external_support.build_upstream(repo, files, harness.upstream)
    real_run = external.proc.run

    def recording_run(argv, **kwargs):
        harness.commands.append(list(argv))
        harness.cwds.append(None if kwargs.get("cwd") is None else str(kwargs["cwd"]))
        if list(argv[:2]) == ["uv", "venv"]:
            result = real_run([sys.executable, "-m", "venv", "--without-pip", "--system-site-packages", argv[-1]],
                              **kwargs)
            link_suite_site(argv[-1])
            return result
        if list(argv[:2]) == ["uv", "pip"]:
            return subprocess.CompletedProcess(argv, 0, "" if kwargs.get("text", True) else b"",
                                               "" if kwargs.get("text", True) else b"")
        return real_run(argv, **kwargs)

    monkeypatch.setattr(external.proc, "run", recording_run)
    return harness
