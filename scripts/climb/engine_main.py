"""Child process of `engine.py`: check the engine, or run it with the tilth policy.

Usage: engine_main.py <engine dir> check
       engine_main.py <engine dir> sql <query>
       engine_main.py <engine dir> run <harness_climb.py arguments>

Every mode first checks the interface. A mismatch prints
{"status": "interface-mismatch", "problems": [...]} and exits 2.
"""

from __future__ import annotations

import dataclasses
import importlib
import json
import re
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from climb import policy

# The engine names and values that a round depends on. Keep docs/climb.md in step.
TARGET_FIELDS = (
    "name",
    "classes",
    "refused",
    "executable",
    "tests",
    "support",
    "test_module",
    "inline_test",
    "inline_skip",
    "identity",
    "budget_cmd",
    "base_text_exempt",
    "lab",
    "replay_components",
    "deploy_log",
    "build_log",
    "comparison_every",
)
VALUES = {("hc_gate", "GATE_DIR"): "harness-climb/gates", ("hc_lab", "REPLAY"): "replay"}
CALLABLES = (("harness_climb", "main"), ("hc_db", "duck"), ("hc_db", "resolve_db"))
PRESENT = (("hc_ledger", "COMPARISON_VERDICTS"),)
MODULES = ("hc_policy", "hc_gate", "hc_ledger", "hc_lab", "hc_db", "harness_climb")


def check(engine_dir: Path) -> tuple[dict[str, Any], list[str]]:
    """Import the engine and return its modules and every interface problem."""
    sys.path.insert(0, str(engine_dir))
    modules: dict[str, Any] = {}
    problems = []
    for name in MODULES:
        try:
            modules[name] = importlib.import_module(name)
        except Exception as exc:  # noqa: BLE001 - any import failure is a mismatch
            problems.append(f"cannot import {name}: {type(exc).__name__}: {exc}")
    if problems:
        return modules, problems
    target = getattr(modules["hc_policy"], "Target", None)
    if target is None or not dataclasses.is_dataclass(target):
        problems.append("hc_policy.Target is not a dataclass")
    else:
        fields = {f.name for f in dataclasses.fields(target)}
        problems += [f"hc_policy.Target lacks field {name}" for name in TARGET_FIELDS if name not in fields]
    if not isinstance(getattr(modules["hc_policy"], "TARGETS", None), dict):
        problems.append("hc_policy.TARGETS is not a dict")
    for (module, name), value in VALUES.items():
        if getattr(modules[module], name, None) != value:
            problems.append(f"{module}.{name} is not {value!r}")
    for module, name in CALLABLES:
        if not callable(getattr(modules[module], name, None)):
            problems.append(f"{module}.{name} is not callable")
    for module, name in PRESENT:
        if not hasattr(modules[module], name):
            problems.append(f"{module}.{name} is missing")
    if not problems:
        try:
            modules["hc_policy"].TARGETS["tilth"] = tilth_target(target)
        except (TypeError, ValueError) as exc:
            problems.append(f"cannot construct hc_policy.Target: {exc}")
    return modules, problems


def tilth_target(target_class: Any) -> Any:
    """The engine Target object built from `policy.py`."""
    compiled = {tag: tuple(map(re.compile, patterns)) for tag, patterns in policy.CLASSES.items()}
    return target_class(
        name="tilth",
        classes=compiled,
        refused=tuple(("scope", category, re.compile(pattern).match) for category, pattern in policy.REFUSED),
        executable=policy.EXECUTABLE,
        tests=tuple(map(re.compile, policy.TESTS)),
        support={tag: tuple(map(re.compile, patterns)) for tag, patterns in policy.SUPPORT.items()},
        test_module=policy.test_module_span,
        inline_test=re.compile(policy.INLINE_TEST),
        inline_skip=re.compile(policy.INLINE_SKIP),
        identity=("Cargo.toml", policy.names_tilth),
        budget_cmd=None,
        # A tool description is one long line, so an edit adds the whole text again.
        base_text_exempt=True,
        lab=policy.LAB,
        replay_components=policy.REPLAY_COMPONENTS,
        deploy_log=policy.DEPLOY_LOG,
        build_log=True,
        comparison_every=policy.COMPARISON_EVERY,
    )


def main(argv: list[str]) -> int:
    if len(argv) < 2 or argv[1] not in ("check", "sql", "run"):
        print(__doc__, file=sys.stderr)
        return 2
    modules, problems = check(Path(argv[0]).expanduser().resolve())
    if problems:
        print(json.dumps({"status": "interface-mismatch", "problems": problems}))
        return 2
    mode, rest = argv[1], argv[2:]
    if mode == "check":
        print(json.dumps({"status": "ok"}))
        return 0
    if mode == "sql":
        db = modules["hc_db"]
        try:
            rows = db.duck(db.resolve_db(), rest[0])
        except Exception as exc:  # noqa: BLE001 - report every database failure as data
            print(json.dumps({"status": "error", "error": f"{type(exc).__name__}: {exc}"}))
            return 1
        print(json.dumps(rows))
        return 0
    return int(modules["harness_climb"].main(rest) or 0)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
