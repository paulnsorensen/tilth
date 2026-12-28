"""The interface to the generic harness-climb engine.

The engine is the target-independent part of the dotfiles `harness-climb`
skill: critic, freeze, field gate, and ledger. This module finds it, checks
its interface at startup, and runs each engine command in a child process
that replaces the engine copy of the tilth policy with `policy.py`.
See docs/climb.md, section "Engine interface".
"""

from __future__ import annotations

import contextlib
import json
import os
import signal
import subprocess
import sys
from pathlib import Path
from typing import Any

DEFAULT_DIR = Path("~/.agents/skills/harness-climb/scripts")
ENGINE_ENV = "TILTH_CLIMB_ENGINE"
CHILD = Path(__file__).resolve().parent / "engine_main.py"
ENGINE_TIMEOUT_S = 3 * 3600  # the freeze runs `just check`


def default_dir() -> Path:
    return Path(os.environ.get(ENGINE_ENV) or DEFAULT_DIR).expanduser()


def run_group(cmd: list[str], *, timeout: float, stdin: str | None = None, **popen: Any) -> tuple[int, str, str]:
    """Run a command in its own process group. A timeout or an interrupt kills the whole group."""
    source = subprocess.DEVNULL if stdin is None else subprocess.PIPE
    with subprocess.Popen(cmd, stdin=source, text=True, errors="replace", start_new_session=True, **popen) as proc:
        try:
            stdout, stderr = proc.communicate(stdin, timeout=timeout)
        except BaseException:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            raise
    return proc.returncode, stdout or "", stderr or ""


def _child(engine_dir: Path, *args: str, cwd: Path | None = None) -> tuple[int, str, str]:
    cmd = [sys.executable, str(CHILD), str(engine_dir), *args]
    return run_group(cmd, timeout=ENGINE_TIMEOUT_S, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def _payload(code: int, stdout: str, stderr: str) -> dict[str, Any]:
    try:
        payload = json.loads(stdout)
    except ValueError:
        return {"status": "error", "error": (stdout + stderr).strip()[-2000:] or f"exit {code}"}
    return payload if isinstance(payload, dict) else {"status": "error", "error": "engine output is not an object"}


def check_interface(engine_dir: Path) -> list[str]:
    """The problems that keep the engine at `engine_dir` from serving a round. Empty means usable."""
    if not (engine_dir / "harness_climb.py").is_file():
        return [f"engine not found: {engine_dir}/harness_climb.py"]
    code, stdout, stderr = _child(engine_dir, "check")
    payload = _payload(code, stdout, stderr)
    if code == 0 and payload.get("status") == "ok":
        return []
    return list(payload.get("problems") or [payload.get("error", f"engine check exit {code}")])


class Engine:
    """Runs one engine subcommand with the tilth policy. Returns (exit code, JSON payload)."""

    def __init__(self, engine_dir: Path):
        self.dir = engine_dir

    def __call__(self, args: list[str], repo: Path) -> tuple[int, dict[str, Any]]:
        code, stdout, stderr = _child(self.dir, "run", *args, cwd=repo)
        if stderr.strip():
            print(stderr.rstrip(), file=sys.stderr)
        return code, _payload(code, stdout, stderr)

    def sql(self, query: str) -> list[dict[str, Any]]:
        """Rows of one query on the session database that the engine resolves."""
        code, stdout, stderr = _child(self.dir, "sql", query)
        if code != 0:
            raise RuntimeError(_payload(code, stdout, stderr).get("error") or f"sql exit {code}")
        rows = json.loads(stdout)
        if not isinstance(rows, list):
            raise TypeError("session database rows are not a list")
        return rows
