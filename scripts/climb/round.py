"""One unattended tilth improvement round. See docs/climb.md.

Steps: field gates, comparison check, choose a finding, edit in a worktree,
critic, freeze with the lab, publish. Every step can end the round. The round
never merges, syncs, or reverts; it only opens pull requests.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from string import Template
from typing import Any

from climb import findings as findings_mod
from climb import policy

SCHEMA = "tilth-climb-round/1"
STEPS = ("preflight", "fetch", "field-gates", "comparison", "choose", "edit", "critic", "freeze", "publish")
OUTCOMES = (
    "error",
    "stopped",
    "verdict-recorded",
    "revert-pr",
    "comparison-due",
    "no-candidate",
    "no-change",
    "critic-failed",
    "freeze-refused",
    "lab-failed",
    "pr-opened",
    "dry-run-complete",
)
THREAD = "tilth"
BRANCH_PREFIX = f"harness-climb/{THREAD}/"
REMOTE, MAIN = "origin", "main"
PROMPT = Path(__file__).resolve().parent / "edit_prompt.md"
# GitHub names the branch of a revert proposal `revert-<number>-<branch>`.
_ROUND_BRANCH = re.compile(rf"(revert-\d+-)?{re.escape(BRANCH_PREFIX)}")
REVERT_TITLE = f"revert: harness-climb {THREAD} r"
_TASK = re.compile(r"[A-Za-z0-9_.][A-Za-z0-9_.-]*")
_PROMPT_PATH = re.compile(r"[A-Za-z0-9_./-]+")
PRIVATE_RUN = 6  # words of a finding's title or summary that a change may not repeat


@dataclass
class Options:
    repo: Path
    state_dir: Path
    work_root: Path
    findings: Path | None
    history: Path | None
    dry_run: bool = False
    days: int = 14
    replay_rows: Path | None = None
    replay_task: str | None = None
    replay_base: Path | None = None
    keep_worktree: bool = False


@dataclass
class Deps:
    engine: Callable[[list[str], Path], tuple[int, dict[str, Any]]]
    gh: Callable[[list[str]], str]
    agent: Callable[[str, Path], int]
    sql: Callable[[str], list[dict[str, Any]]]
    build: Callable[[Path], Path] | None  # builds the release binary of a worktree


class End(Exception):
    def __init__(self, step: str, outcome: str, reason: str):
        super().__init__(reason)
        self.step, self.outcome, self.reason = step, outcome, reason


@dataclass
class Run:
    opts: Options
    deps: Deps
    state: Path
    scratch: Path
    step: str = "preflight"
    round: int | None = None
    finding: str | None = None
    component: str | None = None
    branch: str | None = None
    verdicts: list[dict[str, Any]] = field(default_factory=list)
    pr_url: str | None = None
    pr_kind: str | None = None
    lab: str | None = None
    warnings: list[str] = field(default_factory=list)
    worktree: Path | None = None
    base: str = ""
    unmeasured: set[str] = field(default_factory=set)  # components of merged rounds in soak

    def log(self, message: str) -> None:
        print(f"[climb {self.step}] {message}", file=sys.stderr)

    def common(self, repo: Path | None = None) -> list[str]:
        return [
            "--repo",
            str(repo or self.opts.repo),
            "--state-dir",
            str(self.state),
            "--thread",
            THREAD,
            "--target",
            "tilth",
        ]

    def engine(self, args: list[str], repo: Path | None = None) -> tuple[int, dict[str, Any]]:
        code, payload = self.deps.engine(args, repo or self.opts.repo)
        if payload.get("status") == "stopped":
            raise End(self.step, "stopped", str(payload.get("reason", "")))
        if payload.get("status") == "interface-mismatch":
            raise End(self.step, "error", "engine interface mismatch: " + "; ".join(payload.get("problems", [])))
        if code not in (0, 1) or payload.get("status") == "error":
            raise End(self.step, "error", f"{args[0]}: {payload.get('error') or f'engine exit {code}'}")
        return code, payload


def git(cwd: Path, *args: str) -> str:
    proc = subprocess.run(["git", "-C", str(cwd), *args], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args[:3])}: {proc.stderr.strip() or proc.returncode}")
    return proc.stdout.rstrip("\n")


# --- report ------------------------------------------------------------------


def report(run: Run | None, step: str, outcome: str, reason: str, dry_run: bool = False) -> dict[str, Any]:
    """The machine-readable result of a round. Its keys never change within one schema."""
    return {
        "schema": SCHEMA,
        "round": run.round if run else None,
        "end_step": step,
        "outcome": outcome,
        "reason": reason,
        "finding": run.finding if run else None,
        "component": run.component if run else None,
        "branch": run.branch if run else None,
        "verdicts": list(run.verdicts) if run else [],
        "pr_url": run.pr_url if run else None,
        "pr_kind": run.pr_kind if run else None,
        "lab": run.lab if run else None,
        "warnings": list(run.warnings) if run else [],
        "dry_run": run.opts.dry_run if run else dry_run,
    }


def report_line(data: dict[str, Any]) -> str:
    """One line of JSON with sorted keys: the last stdout line of a round."""
    return json.dumps(data, sort_keys=True, separators=(",", ":"))


# --- steps -------------------------------------------------------------------


def _preflight(run: Run) -> None:
    try:
        cargo = (run.opts.repo / "Cargo.toml").read_text()
    except OSError:
        cargo = ""
    if not policy.names_tilth(cargo):
        raise End("preflight", "error", f"{run.opts.repo} is not a tilth checkout")


def _deploy_history(run: Run) -> Path:
    """Give every gate the same validated snapshot, even when the log does not exist yet."""
    source = run.opts.history
    text = source.read_text() if source and source.exists() else ""
    for line in text.splitlines():
        if not re.fullmatch(r"[0-9]+ ([0-9a-f]{7,40}|unknown)", line):
            raise End("field-gates", "error", f"invalid record in {policy.DEPLOY_LOG}")
    snapshot = run.scratch / policy.DEPLOY_LOG
    snapshot.write_text(text)
    return snapshot


def _field_gates(run: Run) -> None:
    code, pending = run.engine(["ledger", "pending", *run.common(), "--main-ref", run.base])
    if code != 0 or pending.get("status") != "ok":
        raise End("field-gates", "error", f"ledger pending: {pending.get('error', pending.get('status'))}")
    history = None
    for row in pending["pending"]:
        if not row.get("merge"):
            continue  # nobody merged its PR yet
        rnd = int(row["round"])
        history = history or _deploy_history(run)
        code, gate = run.engine(
            [
                "field-gate",
                *run.common(),
                "--round",
                str(rnd),
                "--merge",
                row["merge"],
                "--history",
                str(history),
            ]
        )
        if code == 0 and gate.get("status") == "not-due":
            run.verdicts.append({"round": rnd, "candidate": "not-due", "action": "none"})
            run.unmeasured.add((row.get("change") or "").partition("@")[0])
            continue
        if code or gate.get("status") != "ok" or "candidate" not in gate:
            raise End("field-gates", "error", f"field gate r{rnd}: {gate.get('error', gate.get('status'))}")
        candidate, action = gate["candidate"], gate.get("action", "none")
        run.round = rnd
        run.verdicts.append({"round": rnd, "candidate": candidate, "action": action})
        harnesses = gate.get("harnesses", {})
        fields = {
            "round": str(rnd),
            "change": row.get("change") or "unknown",
            "pr": row.get("pr") or "none",
            "lab": row.get("lab") or "n/a",
            "claude": harnesses.get("claude", {}).get("verdict", "n/a"),
            "codex": harnesses.get("codex", {}).get("verdict", "n/a"),
            "candidate": candidate,
            "merge": row["merge"],
        }
        if candidate == "revert":
            # Keep the gate pending if GitHub cannot open the proposal.
            _revert_pr(run, fields["pr"], row["merge"])
        _record(run, fields)
        _stop_check(run)
        if run.pr_url:
            raise End("field-gates", "revert-pr", f"field gate r{rnd} gave revert")
        verb = "would record" if run.opts.dry_run else "recorded"
        split = f"claude {fields['claude']}, codex {fields['codex']}"
        raise End("field-gates", "verdict-recorded", f"{verb} r{rnd} {candidate} ({split})")
    _stop_check(run)


def _stop_check(run: Run) -> None:
    code, result = run.engine(["ledger", "stop-check", *run.common()])
    if code or result.get("status") != "ok":
        raise End("field-gates", "error", "ledger stop-check failed")
    if result["stop"] and run.round is None:
        raise End("field-gates", "stopped", result["reason"])


def _record(run: Run, fields: dict[str, str]) -> None:
    """Append one ledger row. The last row of a round wins."""
    flags = [part for key, value in fields.items() for part in (f"--{key}", value)]
    code, appended = run.engine(["ledger", "append", *run.common(), *flags])
    if code or appended.get("status") != "appended":
        problem = appended.get("error", appended.get("status"))
        raise End(run.step, "error", f"ledger append r{fields['round']}: {problem}")


def _worktree(run: Run, name: str, branch: str) -> Path:
    # The directory is named `tilth`: the leakage check treats the repository name as its own word.
    path = run.opts.work_root / name / "tilth"
    path.parent.mkdir(parents=True, exist_ok=True)
    git(run.opts.repo, "worktree", "add", "-q", "-b", branch, str(path), run.base)
    run.worktree = path
    return path


def _revert_pr(run: Run, pr: str, merge: str) -> None:
    """Ask GitHub to propose the inverse of the verified PR. Never apply a revert."""
    if run.opts.dry_run:
        run.log(f"dry run: would open a revert PR for {pr}")
        return
    title = f"{REVERT_TITLE}{run.round}"
    # An earlier round can fail between the proposal and its ledger row. Adopt that proposal.
    search = f'"harness-climb {THREAD} r{run.round}" in:title'
    found = run.deps.gh(["pr", "list", "--state", "all", "--search", search, "--json", "title,url,isCrossRepository"])
    for proposal in json.loads(found):
        if proposal["title"] == title and not proposal["isCrossRepository"]:
            run.pr_url, run.pr_kind = proposal["url"], "revert"
            return
    # The row has no number when the round failed after its PR opened. The branch also names that PR.
    ref = pr[1:] if re.fullmatch(r"#[1-9][0-9]*", pr) else f"{BRANCH_PREFIX}r{run.round}"
    original = json.loads(run.deps.gh(["pr", "view", ref, "--json", "id,mergeCommit"]))
    if (original.get("mergeCommit") or {}).get("oid") != merge:
        raise End("field-gates", "error", f"pull request {ref} does not match the gate merge")
    mutation = (
        "mutation($id: ID!, $title: String!, $body: String!) { "
        "revertPullRequest(input: {pullRequestId: $id, title: $title, body: $body, draft: false}) "
        "{ revertPullRequest { url } } }"
    )
    response = run.deps.gh(
        [
            "api",
            "graphql",
            "-f",
            f"query={mutation}",
            "-f",
            f"id={original['id']}",
            "-f",
            f"title={title}",
            "-f",
            f"body=The field gate for r{run.round} ({merge}) gave revert. A human decides whether to merge.",
        ]
    )
    run.pr_url = json.loads(response)["data"]["revertPullRequest"]["revertPullRequest"]["url"]
    run.pr_kind = "revert"


def _comparison(run: Run) -> None:
    code, status = run.engine(["ledger", "comparison-check", *run.common(), "--main-ref", run.base])
    if status.get("due") is True:
        raise End("comparison", "comparison-due", str(status.get("reason", "powered comparison due")))
    if code != 0 or status.get("status") != "ok" or status.get("due") is not False:
        raise End("comparison", "error", f"comparison check: {status.get('error', status.get('status'))}")


def _open_pr_files(run: Run) -> set[str]:
    """The files that open climb PRs of this repository change, revert proposals included."""
    fields = "title,headRefName,isCrossRepository,files,changedFiles"
    prs = json.loads(run.deps.gh(["pr", "list", "--state", "open", "--limit", "200", "--json", fields]))
    if len(prs) >= 200:
        raise End(run.step, "error", "open PR list may be incomplete")
    busy = set()
    for pr in prs:
        # Anyone can open a fork PR with this branch name or title.
        climb = _ROUND_BRANCH.match(pr["headRefName"]) or pr["title"].startswith(REVERT_TITLE)
        if climb and not pr["isCrossRepository"]:
            if len(pr["files"]) != pr["changedFiles"]:
                raise End(run.step, "error", "open PR file list is incomplete")
            busy.update(entry["path"] for entry in pr["files"])
    return busy


def _choose(run: Run, busy: set[str]) -> tuple[findings_mod.Finding, str, dict[str, int]]:
    if run.opts.findings is None:
        raise End("choose", "no-candidate", "no findings file; pass --findings")
    found, problems = findings_mod.load(run.opts.findings)
    if problems and not found:
        raise End("choose", "error", "findings file: " + "; ".join(problems))
    skipped = [f"invalid: {p}" for p in problems]
    # Two rounds of one component in the same window confound each other's field gate.
    open_components = {policy.classify(path) for path in busy}
    for finding in found:
        if finding.component in open_components or busy & set(finding.paths):
            skipped.append(f"{finding.id}: an open harness-climb PR changes {finding.component} or its files")
            continue
        if finding.component in run.unmeasured:
            skipped.append(f"{finding.id}: {finding.component} has a merged unmeasured round")
            continue
        if finding.component in policy.REPLAY_COMPONENTS and not _can_replay(run):
            skipped.append(
                f"{finding.id}: {finding.component} needs usable --replay-rows, --replay-task, and --replay-base"
            )
            continue
        tool = finding.tool or policy.COMPONENT_TOOL.get(finding.component)
        if tool is None:
            skipped.append(f"{finding.id}: names no tool to count")
            continue
        query = policy.confirm_query(tool, run.opts.days)
        rows = run.deps.sql(query)
        counts = {key: int(rows[0].get(key) or 0) for key in ("calls", "errors")} if rows else {}
        if counts.get("errors", 0) < 1:
            skipped.append(
                f"{finding.id}: unconfirmed, {counts.get('errors', 0)} {tool} errors in {run.opts.days} days"
            )
            continue
        evidence = run.scratch / "findings.json"
        evidence.write_text(
            json.dumps({"failure_modes": [{"query": query, "counts": counts, "component": finding.component}]})
        )
        code, checked = run.engine(
            ["analyze", *run.common(), "--findings", str(evidence), "--days", str(run.opts.days)]
        )
        if code or checked.get("status") != "ok":
            raise End("choose", "error", f"analyze {checked.get('status')}: {'; '.join(checked.get('errors', []))}")
        if not rows[0].get("codex_calls"):
            run.warnings.append(f"Codex sessions record no direct {tool} call; counts and field gate are Claude only")
        return finding, tool, counts
    raise End("choose", "no-candidate", "; ".join(skipped) or "the findings file has no tilth finding")


def _next_round(run: Run) -> int:
    code, tail = run.engine(["ledger", "tail", *run.common(), "--last", "100000"])
    if code or tail.get("status") != "ok":
        raise End("choose", "error", "ledger tail failed")
    numbers = [int(m) for line in tail.get("lines", []) for m in re.findall(r"(?:^| )round=(\d+)(?= |$)", line)]
    heads = git(run.opts.repo, "ls-remote", "--heads", REMOTE, f"{BRANCH_PREFIX}r*")
    heads += "\n" + git(run.opts.repo, "for-each-ref", "--format=%(refname)", f"refs/heads/{BRANCH_PREFIX}")
    numbers += [int(m) for m in re.findall(rf"refs/heads/{re.escape(BRANCH_PREFIX)}r(\d+)$", heads, re.MULTILINE)]
    gates = git(run.opts.repo, "ls-tree", "-r", "--name-only", run.base, "--", "harness-climb/gates")
    numbers += [int(m) for m in re.findall(rf"/{THREAD}-r(\d+)\.json$", gates, re.MULTILINE)]
    return max(numbers, default=0) + 1


def _prompt(finding: findings_mod.Finding, tool: str, counts: dict[str, int], busy: set[str], days: int) -> str:
    owned = ", ".join(f"`{p}`" for p in policy.CLASSES[finding.component] + policy.SUPPORT.get(finding.component, ()))
    return Template(PROMPT.read_text()).substitute(
        finding_id=finding.id,
        kind=finding.kind,
        component=finding.component,
        tool=tool,
        sentinel_counts=json.dumps(finding.counts, sort_keys=True),
        confirm_counts=json.dumps(counts, sort_keys=True),
        days=days,
        title=finding.title or "(none)",
        summary=finding.summary or "(none)",
        owned=owned + " (regular expressions)",
        busy=", ".join(f"`{p}`" for p in sorted(busy) if _PROMPT_PATH.fullmatch(p)) or "none",
    )


def _changed(path: Path) -> list[str]:
    git(path, "add", "-A")
    names = git(path, "diff", "--cached", "--name-only", "--no-renames", "-z", "HEAD")
    return [name for name in names.split("\0") if name]


def _word_runs(text: str) -> set[tuple[str, ...]]:
    words = re.findall(r"[^\W_]+", text.lower())  # split a snake_case name into its words
    return {tuple(words[i : i + PRIVATE_RUN]) for i in range(len(words) - PRIVATE_RUN + 1)}


def _versions(path: Path, name: str) -> tuple[str, str]:
    """The base text and the staged text of a changed file. An absent file is empty."""
    base = git(path, "show", f"HEAD:{name}") if git(path, "ls-tree", "HEAD", "--", name) else ""
    return base, git(path, "show", f":{name}") if git(path, "ls-files", "--", name) else ""


def _finding_text(path: Path, changed: list[str], finding: findings_mod.Finding) -> list[dict[str, str]]:
    """One violation per changed file that repeats private finding text. It never holds the text."""
    private = _word_runs(finding.title) | _word_runs(finding.summary)
    violations = []
    for name in changed:
        base, staged = _versions(path, name)
        if private & _word_runs(staged) - _word_runs(base):
            violations.append({"check": "leakage", "category": "finding-text", "path": name})
    return violations


def _without_tests(name: str, text: str) -> list[str]:
    lines = text.splitlines()
    span = policy.test_module_span(text) if name.endswith(".rs") else None
    return [line for line in lines[: span[0] - 1] + lines[span[1] :] if line != "#[cfg(test)]"] if span else lines


def _changes_component(path: Path, changed: list[str], component: str) -> bool:
    """True when the change reaches the deployed binary, not only the tests."""
    for name in changed:
        base, staged = _versions(path, name)
        if policy.classify(name) == component and _without_tests(name, base) != _without_tests(name, staged):
            return True
    return False


def _describe(violations: list[dict[str, Any]]) -> str:
    return "; ".join(
        f"{v.get('check')}:{v.get('category')} {v.get('path') or v.get('file') or ''}".strip() for v in violations
    )


def _replay_base(opts: Options) -> Path | None:
    return opts.replay_base or (Path(found) if (found := shutil.which("tilth")) else None)


def _can_replay(run: Run) -> bool:
    files = (run.opts.replay_rows, _replay_base(run.opts))
    usable = all(file and file.is_file() for file in files) and _TASK.fullmatch(run.opts.replay_task or "")
    return bool(usable and run.deps.build)


def _stage_rows(source: Path, target: Path) -> None:
    """Copy the rows. The replay runs in the worktree, so resolve trajectories against the caller's directory."""
    rows = [json.loads(line) for line in source.read_text().splitlines() if line.strip()]
    for row in rows:
        if row.get("trajectory_path"):
            row["trajectory_path"] = os.path.abspath(row["trajectory_path"])
    target.write_text("".join(json.dumps(row) + "\n" for row in rows))


def _replay_cmd(run: Run, path: Path) -> str:
    """The lab replay command, with repository-relative paths only, for the gate file."""
    opts = run.opts
    # The retirement of evolve moves this CLI. Never select a test ending in _replay.py.
    scripts = git(path, "ls-files", "benchmark/replay.py", "benchmark/evolve/replay.py").splitlines()
    if len(scripts) != 1:
        raise End("freeze", "freeze-refused", "expected one replay CLI in the checkout")
    fixture = Path("benchmark/fixtures/repo")
    if (opts.repo / fixture / ".git").exists():
        git(path, "clone", "--quiet", "--local", str(opts.repo / fixture), str(fixture))
    stage = path / "target" / "climb"
    stage.mkdir(parents=True, exist_ok=True)
    _stage_rows(opts.replay_rows, stage / "rows.jsonl")
    # The npm launcher resolves bin/tilth relative to its own directory.
    (stage / "base-tilth").symlink_to(_replay_base(opts).resolve(strict=True))
    candidate = run.deps.build(path).resolve().relative_to(path.resolve())
    return (
        f"python3 {scripts[0]} --rows target/climb/rows.jsonl --task {opts.replay_task} "
        f"--binary target/climb/base-tilth --candidate-binary {candidate}"
    )


def _pr_body(run: Run, finding: findings_mod.Finding, tool: str, counts: dict[str, int], frozen: dict[str, Any]) -> str:
    lab = frozen.get("lab", {})
    checks = "\n".join(
        f"- `{c.get('name')}`: exit {c.get('exit')}" + (f" (`{c.get('command')}`)" if c.get("command") else "")
        for c in lab.get("checks", [])
    )
    lines = [
        "## What changed",
        "",
        f"Harness-climb round `{THREAD}` r{run.round} changes component `{finding.component}`.",
        f"It addresses sentinel finding `{finding.id}` ({finding.kind}) on `{tool}`.",
        "",
        "## Evidence",
        "",
        f"- Sentinel counts: `{json.dumps(finding.counts, sort_keys=True)}`",
        f"- Session counts, claude and codex, last {run.opts.days} days: `{json.dumps(counts, sort_keys=True)}`",
        f"- Field metric: per-session error rate of `{tool}`, direction lower.",
        "",
        "## Lab",
        "",
        f"Verdict: `{lab.get('verdict')}`",
        checks,
        "",
        "## Gate file",
        "",
        f"`{frozen.get('gate_file')}`. The field gate reads it from the merge commit.",
    ]
    if run.warnings:
        lines += ["", "## Warnings", "", "The reviewer must approve each entry.", ""]
        lines += [f"- {warning}" for warning in run.warnings]
    lines += [
        "",
        "The round never merges this PR. A human decides.",
        "",
        "🤖 Generated by the tilth harness-climb round (`just climb`).",
    ]
    return "\n".join(lines)


def _change(run: Run) -> None:
    run.step = "choose"
    busy = _open_pr_files(run)
    finding, tool, counts = _choose(run, busy)
    run.finding, run.component = finding.id, finding.component
    run.round = _next_round(run)
    run.branch = f"{BRANCH_PREFIX}r{run.round}"
    run.log(f"round {run.round}: finding {finding.id} on {finding.component}, counts {counts}")

    run.step = "edit"
    path = _worktree(run, f"r{run.round}", run.branch)
    code = run.deps.agent(_prompt(finding, tool, counts, busy, run.opts.days), path)
    if code != 0:
        raise End("edit", "error", f"edit agent exit {code}")
    if git(path, "rev-parse", "HEAD") != run.base or git(path, "branch", "--show-current") != run.branch:
        raise End("critic", "critic-failed", "the editor committed or changed branches")
    changed = _changed(path)
    if not changed:
        raise End("edit", "no-change", "the edit agent changed no file")

    run.step = "critic"
    violations = policy.check_paths(changed, finding.component)
    violations += [{"check": "scope", "category": "open-pr", "path": p} for p in changed if p in busy]
    violations += _finding_text(path, changed, finding)
    if not _changes_component(path, changed, finding.component):
        violations.append({"check": "scope", "category": "no-component-change"})
    if violations:
        raise End("critic", "critic-failed", _describe(violations))
    git(path, "commit", "-q", "-m", f"fix({finding.component}): harness-climb {THREAD} r{run.round} ({finding.id})")
    tags = run.scratch / "tags.json"
    tags.write_text(json.dumps(dict.fromkeys(changed, finding.component)))
    edit = git(path, "rev-parse", "HEAD")
    common = [*run.common(path), "--round", str(run.round), "--base", run.base]
    code, critic = run.engine(["critic", *common, "--tags", str(tags)], path)
    if code != 0 or critic.get("status") != "pass":
        raise End("critic", "critic-failed", f"{critic.get('status')}: {_describe(critic.get('violations', []))}")
    run.warnings += critic.get("warnings", [])

    run.step = "freeze"
    query = run.scratch / "targeted.sql"
    query.write_text(policy.targeted_query(tool))
    args = [
        "freeze",
        *common,
        "--component",
        finding.component,
        "--targeted-query-file",
        str(query),
        "--direction",
        "lower",
    ]
    required = list(policy.LAB)
    if finding.component in policy.REPLAY_COMPONENTS:
        replay = _replay_cmd(run, path)
        args += ["--replay-cmd", replay]
        required.append(("replay", replay))
    code, frozen = run.engine(args, path)
    lab = frozen.get("lab") or {}
    run.lab = lab.get("verdict")
    if frozen.get("status") != "frozen":
        reason = str(frozen.get("reason") or frozen.get("error") or frozen.get("status"))
        raise End("freeze", "lab-failed" if run.lab == "fail" else "freeze-refused", reason)
    checks = [(c["name"], c["command"]) for c in lab.get("checks", []) if c["exit"] == 0 and not c.get("problem")]
    if code or run.lab != "pass" or checks != required or lab.get("override"):
        raise End("freeze", "error", "freeze did not pass every required lab check")
    gate = f"harness-climb/gates/{THREAD}-r{run.round}.json"
    if (
        frozen.get("gate_file") != gate
        or frozen.get("commit") != git(path, "rev-parse", "HEAD")
        or git(path, "rev-parse", "HEAD^") != edit
        or git(path, "diff", "--name-only", edit, "HEAD") != gate
        or git(path, "branch", "--show-current") != run.branch
    ):
        raise End("freeze", "error", "freeze did not commit only the expected gate")

    run.step = "publish"
    if _open_pr_files(run).intersection(changed):
        raise End("publish", "critic-failed", "an open harness-climb PR now changes a candidate file")
    if run.opts.dry_run:
        raise End("publish", "dry-run-complete", f"frozen {frozen.get('gate_file')}; stopped before push and PR")
    fields = {
        "round": str(run.round),
        "change": f"{finding.component}@{git(path, 'rev-parse', '--short=12', 'HEAD')}",
        "pr": "none",
        "lab": run.lab or "n/a",
        "claude": "pending",
        "codex": "pending",
        "candidate": "pending",
        "merge": "none",
    }
    # Record first: a later round then measures the change even if this one fails after the PR opens.
    _record(run, fields)
    git(path, "push", "-q", "-u", REMOTE, run.branch)
    title = f"fix({finding.component}): harness-climb {THREAD} r{run.round}"
    body = _pr_body(run, finding, tool, counts, frozen)
    try:
        url = run.deps.gh(["pr", "create", "--base", MAIN, "--head", run.branch, "--title", title, "--body", body])
    except RuntimeError as exc:
        raise End("publish", "error", f"pushed {run.branch} but opened no pull request: {exc}") from exc
    run.pr_url, run.pr_kind = url.strip(), "change"
    _record(run, {**fields, "pr": "#" + run.pr_url.rstrip("/").rsplit("/", 1)[-1]})
    raise End("publish", "pr-opened", run.pr_url)


def _cleanup(run: Run) -> None:
    """Remove only the worktree and local branch created by this invocation."""
    if run.opts.keep_worktree or not run.worktree or not run.branch:
        return
    try:
        git(run.opts.repo, "worktree", "remove", "--force", str(run.worktree))
        git(run.opts.repo, "branch", "-D", run.branch)
    except RuntimeError as exc:
        run.log(f"cleanup failed: {exc}")


def run_round(opts: Options, deps: Deps) -> dict[str, Any]:
    """Run one round and return its report. A dry run writes no real state and publishes nothing."""
    scratch = Path(tempfile.mkdtemp(prefix="tilth-climb-"))
    state = scratch / "state" if opts.dry_run else opts.state_dir
    run = Run(opts=opts, deps=deps, state=state, scratch=scratch)
    try:
        _preflight(run)
        if opts.dry_run and opts.state_dir.is_dir():
            shutil.copytree(opts.state_dir, state)
        run.step = "fetch"
        git(opts.repo, "fetch", "-q", REMOTE, f"refs/heads/{MAIN}:refs/remotes/{REMOTE}/{MAIN}")
        run.base = git(opts.repo, "rev-parse", f"{REMOTE}/{MAIN}")
        run.step = "field-gates"
        _field_gates(run)
        run.step = "comparison"
        _comparison(run)
        _change(run)
        raise End(run.step, "error", "the round ended without an outcome")
    except End as end:
        return report(run, end.step, end.outcome, end.reason)
    except Exception as exc:  # noqa: BLE001 - every failure becomes a report
        return report(run, run.step, "error", f"{type(exc).__name__}: {exc}")
    finally:
        _cleanup(run)
        shutil.rmtree(scratch, ignore_errors=True)
