"""The retired evolve benchmark log: its committed entries and their light and dark SVG charts.

Every redraw here writes to a temp log; no test touches the committed ``benchmark/log/``.
"""

import os
import subprocess
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

from evolve import benchlog, chart

ENTRY_KEYS = {
    "schema", "run_id", "recorded_at", "seed_sha", "tilth_version", "panel", "model", "model_id", "preamble",
    "stop_reason", "outcome", "seed_dev_mean", "best_cid", "best_dev_mean", "test_means", "paired_test_delta",
    "pass_rate_delta", "arms", "spend", "pr_url",
}


def parses_as_svg(path: Path) -> bytes:
    data = path.read_bytes()
    assert ElementTree.fromstring(data).tag == "{http://www.w3.org/2000/svg}svg"
    return data


def sample_entry(run_id: str, recorded_at: str, **fields) -> dict:
    entry = dict.fromkeys(ENTRY_KEYS)
    return {**entry, "schema": 2, "run_id": run_id, "recorded_at": recorded_at, **fields}


SAMPLES = [
    sample_entry("b", "2026-11-02T10:00:00Z", seed_dev_mean=0.8, best_dev_mean=1.3, outcome="pr_opened",
                 paired_test_delta={"point": 0.2, "low": 0.05, "high": 0.4, "tasks": 3},
                 pr_url="https://example.invalid/pr/2"),
    sample_entry("a", "2026-11-01T10:00:00Z", seed_dev_mean=0.7, best_dev_mean=0.9, outcome="no_improvement",
                 paired_test_delta={"point": -0.1, "low": -0.3, "high": 0.1, "tasks": 3}),
    sample_entry("c", "2026-11-03T10:00:00Z", outcome="incomplete"),
]


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_the_chart_is_deterministic_and_valid(theme: str) -> None:
    first = chart.render(SAMPLES, theme)
    assert chart.render(list(reversed(SAMPLES)), theme) == first
    root = ElementTree.fromstring(first)
    svg = "{http://www.w3.org/2000/svg}"
    # The per-run elements: one PR ring for the run that opened a PR, and one CI group per run with a test delta.
    rings = [circle.findtext(f"{svg}title") for circle in root.iter(f"{svg}circle") if circle.get("r") == "9"]
    assert rings == ["b: draft PR opened"]
    groups = [group.findtext(f"{svg}title") or "" for group in root.iter(f"{svg}g")]
    ci = sorted(title.split(":")[0] for title in groups if "95% CI" in title)
    assert ci == ["a", "b"]
    assert any(title.startswith("b: paired test delta +0.200, 95% CI [0.050, 0.400]") for title in groups)


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_a_log_without_any_dev_mean_renders(theme: str) -> None:
    """A first run that stops before the seed is scored has no mean; the chart still draws its tick."""
    runs = [sample_entry("x", "2026-11-01T10:00:00Z", outcome="failed"),
            sample_entry("y", "2026-11-02T10:00:00Z", outcome="incomplete")]

    svg = chart.render(runs, theme)

    assert "x: failed" in svg and "y: incomplete" in svg
    assert polylines(svg) == 0


def test_two_runs_at_one_time_get_one_x_and_both_ticks() -> None:
    runs = [sample_entry("p", "2026-11-01T10:00:00Z", seed_dev_mean=0.5, outcome="no_improvement"),
            sample_entry("q", "2026-11-01T10:00:00Z", seed_dev_mean=0.7, outcome="no_improvement")]

    root = ElementTree.fromstring(chart.render(runs, "light"))

    svg = "{http://www.w3.org/2000/svg}"
    dots = {circle.findtext(f"{svg}title").split(":")[0]: circle.get("cx") for circle in root.iter(f"{svg}circle")
            if (circle.findtext(f"{svg}title") or "").endswith(("0.500", "0.700"))}
    assert dots["p"] == dots["q"]
    ticks = [group.findtext(f"{svg}title") for group in root.iter(f"{svg}g")]
    assert "p: no_improvement" in ticks and "q: no_improvement" in ticks


def test_narrow_adjacent_bands_put_their_names_on_distinct_rows() -> None:
    runs = [sample_entry(name, f"2026-11-01T10:0{index}:00Z", panel=f"panel-{name}", model="sonnet",
                         seed_dev_mean=0.5)
            for index, name in enumerate(("a", "b", "c"))] + [
        sample_entry("z", "2026-11-20T10:00:00Z", panel="panel-z", model="sonnet", seed_dev_mean=0.5)]

    root = ElementTree.fromstring(chart.render(runs, "light"))

    names = {node.text: float(node.get("y")) for node in root.iter("{http://www.w3.org/2000/svg}text")
             if (node.text or "").startswith("panel-")}
    assert len({names[f"panel-{name} · sonnet"] for name in ("a", "b", "c")}) == 3


def test_a_pushed_series_label_stays_inside_the_score_panel() -> None:
    labels = [(700.0, chart.SCORE_BOTTOM, "seed", "#000"), (700.0, chart.SCORE_BOTTOM, "winner", "#111")]

    ys = sorted(float(ElementTree.fromstring(part).get("y")) - 4 for part in chart._direct_labels(labels))

    assert ys[-1] <= chart.SCORE_BOTTOM and ys[1] - ys[0] >= 14


def test_the_themes_use_their_own_surface() -> None:
    assert chart.THEMES["light"]["surface"] in chart.render(SAMPLES, "light")
    assert chart.THEMES["dark"]["surface"] in chart.render(SAMPLES, "dark")


def polylines(svg: str) -> int:
    return len(ElementTree.fromstring(svg).findall(".//{http://www.w3.org/2000/svg}polyline"))


def test_no_line_joins_runs_of_different_panels() -> None:
    """Scores from different panels do not compare: a panel change breaks both series, and each panel is named."""
    runs = [sample_entry("a", "2026-11-01T10:00:00Z", seed_dev_mean=0.3, best_dev_mean=0.4, model="sonnet"),
            sample_entry("b", "2026-11-02T10:00:00Z", seed_dev_mean=0.8, best_dev_mean=0.9, model="sonnet")]
    one_panel = chart.render([{**entry, "panel": "gepa-v1"} for entry in runs], "light")
    two_panels = chart.render([{**runs[0], "panel": "gepa-v1"}, {**runs[1], "panel": "gepa-v3"}], "light")

    assert polylines(one_panel) == 2
    assert polylines(two_panels) == 0
    assert ">gepa-v1 · sonnet<" in two_panels and ">gepa-v3 · sonnet<" in two_panels
    assert f">{chart.PANEL_UNKNOWN} · sonnet<" in chart.render(runs, "light")
    assert f" · {chart.MODEL_UNKNOWN}<" in chart.render([{**entry, "model": None} for entry in runs], "light")


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_an_empty_log_renders_a_valid_no_runs_chart(tmp_path: Path, theme: str) -> None:
    svg = chart.render([], theme)
    root = ElementTree.fromstring(svg)
    assert "No evolve runs yet" in "".join(root.itertext())

    log = tmp_path / "evolve.jsonl"
    assert benchlog.main(["redraw", "--log", str(log)]) == 0
    assert log.exists() and log.read_text() == ""
    parses_as_svg(log.with_suffix(".svg"))
    parses_as_svg(log.with_name("evolve-dark.svg"))


def test_the_committed_charts_match_the_committed_log(tmp_path: Path) -> None:
    """A redraw of the committed log gives the committed charts, so the README never shows a stale chart."""
    light, dark = benchlog.chart_paths(benchlog.COMMITTED_LOG)
    rows = benchlog.latest(benchlog.load(benchlog.COMMITTED_LOG))
    assert light.read_text() == chart.render(rows, "light")
    assert dark.read_text() == chart.render(rows, "dark")


def test_the_redraw_script_runs_without_the_harness(tmp_path: Path) -> None:
    log = tmp_path / "evolve.jsonl"
    script = Path(benchlog.__file__)
    done = subprocess.run([sys.executable, str(script), "redraw", "--log", str(log)], capture_output=True,
                          text=True, env={**os.environ, "PYTHONPATH": ""})
    assert done.returncode == 0, done.stderr
    parses_as_svg(log.with_suffix(".svg"))


def arm(pass_rate: float, cost_per_correct: float | None) -> dict:
    return {"pass_rate": pass_rate, "mean_cost_usd": 0.25, "cost_per_correct_usd": cost_per_correct, "cells": 4}
def arm(pass_rate: float, cost_per_correct: float | None) -> dict:
    return {"pass_rate": pass_rate, "mean_cost_usd": 0.25, "cost_per_correct_usd": cost_per_correct, "cells": 4}


def svg_texts(svg: str) -> list[str]:
    root = ElementTree.fromstring(svg)
    return ["".join(node.itertext()) for node in root.iter("{http://www.w3.org/2000/svg}text")]


@pytest.mark.parametrize("theme", ["light", "dark"])
def test_the_chart_shows_the_model_and_the_baseline_next_to_tilth(theme: str) -> None:
    dev = {"baseline": arm(0.75, 0.4667), "seed": arm(0.5, 1.2), "best": arm(1.0, 0.35)}
    runs = [sample_entry("old", "2026-11-01T10:00:00Z", panel="gepa-v1", model="sonnet",
                         model_id="claude-sonnet-5-5", seed_dev_mean=0.3,
                         arms={"dev": {"baseline": arm(0.2, 9.0), "seed": None, "best": None}, "test": None}),
            sample_entry("new", "2026-11-02T10:00:00Z", panel="gepa-v1", model="sonnet",
                         model_id="claude-sonnet-5-5", seed_dev_mean=0.4, arms={"dev": dev, "test": None}),
            sample_entry("none", "2026-11-03T10:00:00Z", panel="gepa-v1", model="sonnet",
                         model_id="claude-sonnet-5-5", seed_dev_mean=0.5)]

    texts = svg_texts(chart.render(runs, theme))

    assert any("claude-sonnet-5-5" in text for text in texts)
    assert "baseline (no tilth)" in texts
    # The band's latest run with arms gives the row: its baseline, seed, and winner, each pass rate and cost per correct.
    assert "75% pass · $0.47/correct" in texts
    assert "50% pass · $1.20/correct" in texts and "100% pass · $0.35/correct" in texts
    assert "20% pass · $9.00/correct" not in texts
    assert any("run new" in text for text in texts)


def test_the_chart_says_when_an_arm_has_no_numbers() -> None:
    runs = [sample_entry("old", "2026-11-01T10:00:00Z", panel="gepa-v1", model="sonnet", model_id=None,
                         arms={"dev": {"baseline": arm(0.0, None), "seed": None, "best": None}, "test": None})]

    texts = svg_texts(chart.render(runs, "light"))

    assert "0% pass · no correct cell" in texts and chart.ARM_UNKNOWN in texts
    assert any("gepa-v1 · sonnet" in text for text in texts)


def test_a_model_change_breaks_the_series_and_labels_its_band() -> None:
    """``sonnet`` can resolve to a new model, and scores from different models do not compare."""
    runs = [sample_entry("a", "2026-11-01T10:00:00Z", panel="gepa-v1", model="sonnet", model_id="claude-sonnet-5-5",
                         seed_dev_mean=0.3, best_dev_mean=0.4),
            sample_entry("b", "2026-11-02T10:00:00Z", panel="gepa-v1", model="sonnet", model_id="claude-sonnet-5-5",
                         seed_dev_mean=0.5, best_dev_mean=0.6),
            sample_entry("c", "2026-11-03T10:00:00Z", panel="gepa-v1", model="sonnet", model_id="claude-sonnet-6",
                         seed_dev_mean=0.8, best_dev_mean=0.9)]

    svg = chart.render(runs, "light")

    # In each series a line joins a and b; c stands alone, so no line has three points.
    lines = ElementTree.fromstring(svg).findall(".//{http://www.w3.org/2000/svg}polyline")
    assert [len(line.get("points").split()) for line in lines] == [2, 2]
    same_model = [{**entry, "model_id": "claude-sonnet-5-5"} for entry in runs]
    same = ElementTree.fromstring(chart.render(same_model, "light")).findall(".//{http://www.w3.org/2000/svg}polyline")
    assert [len(line.get("points").split()) for line in same] == [3, 3]
    texts = svg_texts(svg)
    assert "gepa-v1 · claude-sonnet-5-5" in texts and "gepa-v1 · claude-sonnet-6" in texts
