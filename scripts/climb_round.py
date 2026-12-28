#!/usr/bin/env python3
"""Run one unattended tilth improvement round. See docs/climb.md.

Progress goes to stderr. The last stdout line is the JSON report.
Exit 0: the round ended at a planned step (a PR, a stop, or no change).
Exit 2: preflight or an unexpected error; the report names the step.
"""

from __future__ import annotations

import argparse
import os
import shlex
import signal
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from climb import engine as engine_mod
from climb import policy
from climb import round as climb_round

AGENT_ENV = "TILTH_CLIMB_AGENT"
AGENT_TIMEOUT_S = 45 * 60


def _state_home() -> Path:
    return Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")


def _cache_home() -> Path:
    return Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")


def _default_history() -> Path:
    dotfiles = os.environ.get("DOTFILES_STATE_DIR") or _state_home() / "dotfiles"
    return Path(dotfiles) / policy.DEPLOY_LOG


def _repo_root() -> Path:
    out = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=False)
    return Path(out.stdout.strip() or ".").resolve()


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        prog="climb_round.py", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--dry-run", action="store_true", help="run every step on a state copy; no push, PR, or revert PR")
    p.add_argument(
        "--findings",
        type=Path,
        default=os.environ.get("TILTH_CLIMB_FINDINGS"),
        help="sentinel findings JSON (env TILTH_CLIMB_FINDINGS); without it the round ends at choose",
    )
    p.add_argument("--repo", type=Path, default=None, help="tilth checkout (default: git toplevel of the cwd)")
    p.add_argument(
        "--state-dir",
        type=Path,
        default=_state_home() / "tilth/harness-climb",
        help="round state, outside git (default: $XDG_STATE_HOME/tilth/harness-climb)",
    )
    p.add_argument(
        "--work-root",
        type=Path,
        default=None,
        help="parent of round worktrees (default: $XDG_CACHE_HOME/tilth/climb-worktrees)",
    )
    p.add_argument(
        "--history",
        type=Path,
        default=_default_history(),
        help="tilth deploy log (default: $DOTFILES_STATE_DIR/tilth-history.log)",
    )
    p.add_argument("--days", type=int, default=14, help="session window of the count query (default: 14)")
    p.add_argument(
        "--engine-dir",
        type=Path,
        default=engine_mod.default_dir(),
        help=f"harness-climb engine scripts (env {engine_mod.ENGINE_ENV})",
    )
    p.add_argument(
        "--agent-cmd",
        default=os.environ.get(AGENT_ENV),
        help=f"trusted unmetered editor; reads stdin in the worktree (env {AGENT_ENV})",
    )
    p.add_argument("--replay-rows", type=Path, help="stored benchmark rows for the replay lab check")
    p.add_argument("--replay-task", help="task of the replay rows")
    p.add_argument("--replay-base", type=Path, help="base tilth binary for replay (default: tilth on PATH)")
    p.add_argument("--keep-worktree", action="store_true", help="keep the round worktree and branch for inspection")
    return p.parse_args(argv)


def make_deps(args: argparse.Namespace, repo: Path) -> climb_round.Deps:
    engine = engine_mod.Engine(args.engine_dir)

    def gh(gh_args: list[str]) -> str:
        # Without a default repository, gh prefers a remote named `upstream`: the parent of this fork.
        env = {**os.environ, "GH_REPO": climb_round.git(repo, "remote", "get-url", climb_round.REMOTE)}
        proc = subprocess.run(["gh", *gh_args], cwd=repo, env=env, capture_output=True, text=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"gh {' '.join(gh_args[:2])}: {proc.stderr.strip()[-500:]}")
        return proc.stdout

    def agent(prompt: str, cwd: Path) -> int:
        if not args.agent_cmd:
            raise ValueError(f"configure an unmetered editor with --agent-cmd or {AGENT_ENV}")
        env = {k: v for k, v in os.environ.items() if k != "CLAUDECODE"}
        cmd = shlex.split(args.agent_cmd)
        return engine_mod.run_group(cmd, timeout=AGENT_TIMEOUT_S, stdin=prompt, cwd=cwd, env=env, stdout=sys.stderr)[0]

    def build(cwd: Path) -> Path:
        subprocess.run(
            ["cargo", "build", "--release", "--target-dir", "target"], cwd=cwd, stdout=sys.stderr, check=True
        )
        return cwd / "target" / "release" / "tilth"

    return climb_round.Deps(engine=engine, gh=gh, agent=agent, sql=engine.sql, build=build)


def execute(args: argparse.Namespace) -> dict:
    repo = (args.repo or _repo_root()).resolve()
    args.engine_dir = args.engine_dir.expanduser().resolve()
    problems = engine_mod.check_interface(args.engine_dir)
    if problems:
        return climb_round.report(None, "preflight", "error", "engine: " + "; ".join(problems), args.dry_run)
    opts = climb_round.Options(
        repo=repo,
        state_dir=args.state_dir.expanduser().resolve(),
        work_root=(args.work_root or _cache_home() / "tilth/climb-worktrees").expanduser().resolve(),
        findings=args.findings,
        history=args.history.expanduser().resolve(),
        dry_run=args.dry_run,
        days=args.days,
        replay_rows=args.replay_rows,
        replay_task=args.replay_task,
        replay_base=args.replay_base,
        keep_worktree=args.keep_worktree,
    )
    return climb_round.run_round(opts, make_deps(args, repo))


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    # The children have their own process groups, so an unhandled signal would leave them running.
    for number in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, lambda caught, _: sys.exit(128 + caught))
    try:
        data = execute(args)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        data = climb_round.report(None, "preflight", "error", str(exc), args.dry_run)
    print(climb_round.report_line(data))
    return 2 if data["outcome"] == "error" else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
