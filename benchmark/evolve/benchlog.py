#!/usr/bin/env python3
"""The retired evolve benchmark log: one JSON entry per finished run, and its light and dark SVG charts.

    python3 benchmark/evolve/benchlog.py redraw [--log PATH]

The GEPA evolve loop that wrote these entries is retired; the last run was 2026-11-06.
The log is read-only history, and ``redraw`` redraws its charts.
"""

import argparse
import json
import sys
from pathlib import Path

if not __package__:
    # Run as a script: import ``evolve`` from benchmark/ without the harness modules.
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

SCHEMA = 2
# The committed log; the README embeds the two charts next to it.
COMMITTED_LOG = Path(__file__).resolve().parent.parent / "log" / "evolve.jsonl"


def chart_paths(log: Path) -> tuple[Path, Path]:
    """The light and dark chart paths next to ``log``: ``<stem>.svg`` and ``<stem>-dark.svg``.

    A log that ends in ``.svg`` raises ``ValueError``: a chart would take its path and replace its lines.
    """
    log = Path(log)
    if log.suffix.lower() == ".svg":
        raise ValueError(f"the benchmark log {log} must not end in .svg: a chart takes that path")
    return log.with_suffix(".svg"), log.with_name(f"{log.stem}-dark.svg")


def load(log: Path) -> list[dict]:
    """Every entry in ``log``; an absent log has none. A malformed line raises ``ValueError`` with its number."""
    log = Path(log)
    if not log.is_file():
        return []
    entries = []
    for number, line in enumerate(log.read_text().splitlines(), start=1):
        if not line.strip():
            continue
        try:
            entries.append(json.loads(line))
        except json.JSONDecodeError as error:
            raise ValueError(f"{log}:{number}: {error}") from None
    return entries


def latest(entries: list[dict]) -> list[dict]:
    """``entries`` with only the last entry of each run id: a resumed run appends a second entry for its run id."""
    last = {entry.get("run_id"): index for index, entry in enumerate(entries)}
    return [entry for index, entry in enumerate(entries) if last[entry.get("run_id")] == index]


def redraw(log: Path) -> tuple[Path, Path]:
    """Draw both charts from ``log`` and write them next to it; an absent log becomes an empty file.

    The charts show the last entry of each run id; the log keeps every line.
    """
    from evolve import chart

    log = Path(log)
    light, dark = chart_paths(log)  # before any write: a log path that a chart would replace is refused
    log.parent.mkdir(parents=True, exist_ok=True)
    log.touch()
    entries = latest(load(log))
    light.write_text(chart.render(entries, "light"))
    dark.write_text(chart.render(entries, "dark"))
    return light, dark


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    commands = parser.add_subparsers(dest="command", required=True)
    redraw_parser = commands.add_parser("redraw", help="draw both charts from the log")
    redraw_parser.add_argument("--log", type=Path, default=COMMITTED_LOG, help=f"the log file (default {COMMITTED_LOG})")
    args = parser.parse_args(argv)
    try:
        charts = redraw(args.log)
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    for path in charts:
        print(f"wrote {path}")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())