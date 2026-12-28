"""The sentinel findings file: its schema and its validation.

The weekly tool sentinel keeps its findings in a private T3 report, not in a
file that a program can read. So a round takes them as an explicit JSON file.
See docs/climb.md, section "Findings file".
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from climb import policy

_ID = re.compile(r"^[a-z0-9][a-z0-9-]{0,63}$")
MAX_TEXT = 2000
# Every file of these components is refused: the guard, and `prompts/mcp.md` with its generated copy.
_REFUSED_COMPONENTS = ("tilth-hook", "tilth-instructions")


@dataclass(frozen=True)
class Finding:
    id: str
    component: str
    tool: str | None
    kind: str
    title: str
    summary: str
    counts: dict[str, int]
    paths: tuple[str, ...] = field(default_factory=tuple)


def _text(value: Any) -> str:
    """Free text from the file, without control characters and bounded in length."""
    if not isinstance(value, str):
        return ""
    return re.sub(r"[\x00-\x08\x0b-\x1f\x7f]", " ", value)[:MAX_TEXT]


def _finding(i: int, raw: Any) -> tuple[Finding | None, str | None]:
    """One tilth finding, or None with a problem. A finding of another repository is skipped silently."""
    if not isinstance(raw, dict):
        return None, f"findings[{i}] is not an object"
    if raw.get("repository") != "tilth":
        return None, None
    fid = raw.get("id")
    if not isinstance(fid, str) or not _ID.fullmatch(fid):
        return None, f"findings[{i}].id must match {_ID.pattern}"
    component = raw.get("component")
    if component not in policy.COMPONENTS:
        return None, f"{fid}: component must be one of {', '.join(policy.COMPONENTS)}"
    tool = raw.get("tool")
    if tool is not None and tool not in policy.TOOLS:
        return None, f"{fid}: tool must be one of {', '.join(policy.TOOLS)}"
    if component in policy.COMPONENT_TOOL and tool not in (None, policy.COMPONENT_TOOL[component]):
        return None, f"{fid}: tool does not match {component}"
    counts = raw.get("counts")
    if (
        not isinstance(counts, dict)
        or not counts
        or not all(re.fullmatch(r"[a-z][a-z0-9_-]{0,39}", k) and type(v) is int and v >= 0 for k, v in counts.items())
    ):
        return None, f"{fid}: counts must map names to non-negative integers"
    paths = raw.get("paths", [])
    if not isinstance(paths, list) or not all(isinstance(p, str) for p in paths):
        return None, f"{fid}: paths must be a list of repository paths"
    if policy.check_paths(paths, component) or component in _REFUSED_COMPONENTS:
        return None, f"{fid}: proposed paths or component outside the unattended scope"
    kind = raw.get("kind", "correctness")
    if kind not in ("correctness", "waste"):
        return None, f"{fid}: kind must be correctness or waste"
    return (
        Finding(
            id=fid,
            component=component,
            tool=tool,
            kind=kind,
            title=_text(raw.get("title")),
            summary=_text(raw.get("summary")),
            counts=dict(counts),
            paths=tuple(paths),
        ),
        None,
    )


def load(path: Path) -> tuple[list[Finding], list[str]]:
    """The tilth findings of a file in sentinel rank order, and the problems of the file."""
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError) as exc:
        return [], [f"cannot read findings file: {type(exc).__name__}"]
    rows = data.get("findings") if isinstance(data, dict) else None
    if not isinstance(rows, list):
        return [], ["findings file needs a top-level object with a findings list"]
    found, problems = [], []
    for i, raw in enumerate(rows):
        finding, problem = _finding(i, raw)
        if finding:
            found.append(finding)
        if problem:
            problems.append(problem)
    return found, problems
