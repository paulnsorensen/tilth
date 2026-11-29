"""Adversarial pass over the benchmark audit: parse sums and prompt placement."""

import json
import sys
from dataclasses import replace
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

import run
from parse import parse_stream_json
from test_preamble_arm import (  # noqa: F401  (results and tree are fixtures)
    PREAMBLE_A, TASK, _argv, _flag, _modes_file, _stock_tilth, _tilth_entry, results, tree,
)

PRICED_MODEL = "claude-sonnet-5"


def _stream(*events: dict) -> str:
    return "\n".join(json.dumps(event) for event in events)


def _assistant(text: str) -> dict:
    usage = {"input_tokens": 1, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
    return {"type": "assistant", "message": {"usage": usage, "content": [{"type": "text", "text": text}]}}


# --- parse.py: several result events ---


def test_a_later_result_event_without_cost_does_not_borrow_the_earlier_native_cost() -> None:
    # Cost is cumulative and read from the last event; an earlier cost must not be silently reused or summed.
    raw = _stream(_assistant("a"), {"type": "result", "total_cost_usd": 0.5, "num_turns": 1},
                  _assistant("b"), {"type": "result", "total_cost_usd": None, "num_turns": 1})

    result = parse_stream_json(raw, model=PRICED_MODEL)

    assert result.cost_source == "pricing"
    assert result.total_cost_usd != 0.5 and result.total_cost_usd != 1.0


def test_cost_is_not_summed_across_result_events() -> None:
    raw = _stream(_assistant("a"), {"type": "result", "total_cost_usd": 0.25, "num_turns": 1},
                  _assistant("b"), {"type": "result", "total_cost_usd": 0.75, "num_turns": 1})

    result = parse_stream_json(raw)

    assert result.total_cost_usd == 0.75 and result.cost_source == "native"


def test_three_result_events_sum_each_segment_and_keep_the_last_cumulative_fields() -> None:
    # total_cost_usd, modelUsage and duration_api_ms are cumulative; a sum of duration_api_ms would be 550.
    def event(turns: int, ms: int, api_ms: int, out: int, cost: float, usage_out: int) -> dict:
        return {"type": "result", "num_turns": turns, "duration_ms": ms, "duration_api_ms": api_ms,
                "total_cost_usd": cost, "usage": {"input_tokens": 1, "output_tokens": out},
                "modelUsage": {"m": {"outputTokens": usage_out}}}

    result = parse_stream_json(_stream(event(1, 100, 50, 10, 0.1, 10), event(2, 200, 150, 20, 0.3, 30),
                                       event(4, 400, 350, 40, 0.6, 70)))

    assert (result.num_turns, result.duration_ms, result.duration_api_ms) == (7, 700, 350)
    assert (result.total_input_tokens, result.total_output_tokens) == (3, 70)
    assert result.total_cost_usd == 0.6
    assert result.model_usage["m"]["outputTokens"] == 70


def test_a_result_event_with_null_numbers_adds_zero_not_a_crash() -> None:
    raw = _stream(_assistant("a"), {"type": "result", "num_turns": 3, "duration_ms": 50, "total_cost_usd": 0.1,
                                    "usage": {"input_tokens": 5, "output_tokens": None}},
                  {"type": "result", "num_turns": None, "duration_ms": None, "total_cost_usd": 0.2,
                   "usage": {"input_tokens": None, "output_tokens": 7}})

    result = parse_stream_json(raw)

    assert (result.num_turns, result.duration_ms) == (3, 50)
    assert (result.total_input_tokens, result.total_output_tokens) == (5, 7)


def test_a_result_event_with_null_usage_adds_zero() -> None:
    raw = _stream(_assistant("a"), {"type": "result", "num_turns": 1, "usage": None, "total_cost_usd": 0.1},
                  {"type": "result", "num_turns": 1, "usage": {"input_tokens": 4}, "total_cost_usd": 0.2})

    assert parse_stream_json(raw).total_input_tokens == 4


def test_only_one_result_event_carries_num_turns_so_the_sum_is_that_one() -> None:
    raw = _stream(_assistant("a"), _assistant("b"), {"type": "result", "total_cost_usd": 0.1},
                  {"type": "result", "num_turns": 4, "total_cost_usd": 0.2})

    assert parse_stream_json(raw).num_turns == 4


def test_a_stream_with_no_result_event_reports_zero_durations_and_the_turn_count() -> None:
    result = parse_stream_json(_stream(_assistant("a"), _assistant("b")), model=PRICED_MODEL)

    assert (result.duration_ms, result.duration_api_ms, result.total_input_tokens) == (0, 0, 0)
    assert result.num_turns == len(result.turns) == 2


# --- run.py: prompt placement ---


def test_a_non_strict_replace_arm_and_a_preamble_arm_carry_no_settings_flag() -> None:
    plain = _argv(run.MODES["tilth_forced"], "sonnet5")
    preamble = _argv(run.preamble_mode(run.MODES["tilth_forced"], PREAMBLE_A), "sonnet5")

    assert "--settings" not in plain and "--settings" not in preamble
    assert "autoMemoryEnabled" not in " ".join(plain + preamble)


def test_a_strict_preamble_arm_does_not_get_memory_off() -> None:
    mode = run.preamble_mode(run.MODES["tilth_forced"], PREAMBLE_A)
    cmd = run._claude_command(TASK, mode, "claude-x", Path("/work/repo"), bare=True, reasoning_effort=None,
                              max_budget_usd=1.0, strict_file_tools=True, strict_hook_binary="/bin/hook")

    assert "autoMemoryEnabled" not in json.loads(_flag(cmd, "--settings"))


def test_a_plain_stock_append_arm_also_turns_memory_off_and_keeps_the_cwd_only_prompt() -> None:
    cmd = _argv(_stock_tilth(), "sonnet5")

    assert json.loads(_flag(cmd, "--settings")) == {"autoMemoryEnabled": False}
    assert _flag(cmd, "--append-system-prompt") == "Your current working directory is: /work/repo"


def test_the_stock_arm_and_the_append_preamble_arm_have_different_cell_keys(monkeypatch: pytest.MonkeyPatch,
                                                                           results) -> None:
    def key(mode: run.ModeConfig) -> str:
        monkeypatch.setitem(run.MODES, "tilth_stock", mode)
        return run.cell_identity("preamble_task", "tilth_stock", "sonnet5", 0, bare=True, reasoning_effort=None,
                                 max_budget_usd=1.0, strict_file_tools=False)["run_key"]

    assert key(_stock_tilth()) != key(run.preamble_mode(_stock_tilth(), PREAMBLE_A))


def test_a_preamble_cannot_be_put_on_a_preamble_or_unknown_prompt_mode() -> None:
    for mode in ("preamble", "append_preamble"):
        carrying = replace(run.MODES["tilth_forced"], prompt_mode=mode, preamble=PREAMBLE_A)
        with pytest.raises(ValueError, match="cannot take a preamble"):
            run.preamble_mode(carrying, PREAMBLE_A)


def test_an_append_preamble_arm_without_text_is_refused() -> None:
    mode = replace(_stock_tilth(), prompt_mode="append_preamble", preamble=None)

    with pytest.raises(ValueError, match="no preamble text"):
        _argv(mode, "sonnet5")


def test_a_modes_file_with_an_unknown_prompt_mode_is_refused(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setattr(run, "MODES", dict(run.MODES))

    with pytest.raises(ValueError, match="prompt_mode must be"):
        run.load_modes_json(_modes_file(tmp_path, _tilth_entry("t_bad", "prepend")))


def test_a_failed_modes_file_registers_no_arm(monkeypatch: pytest.MonkeyPatch, tmp_path: Path, tree) -> None:
    repo, first, _second = tree
    monkeypatch.setattr(run, "REPO_ROOT", repo)
    monkeypatch.setattr(run, "MODES", dict(run.MODES))
    bad = {"name": "b_pre", "tools": ["Read"], "description": "b", "prompt_mode": "preamble"}

    with pytest.raises(ValueError):
        run.load_modes_json(_modes_file(tmp_path, _tilth_entry("t_ok", "append_preamble"), bad), preamble_sha=first)

    assert "b_pre" not in run.MODES


def test_a_modes_file_without_a_preamble_arm_never_reads_the_sha(monkeypatch: pytest.MonkeyPatch,
                                                                 tmp_path: Path) -> None:
    monkeypatch.setattr(run, "MODES", dict(run.MODES))
    monkeypatch.setattr(run, "read_preamble", lambda *_a, **_k: pytest.fail("read_preamble must not run"))

    run.load_modes_json(_modes_file(tmp_path, _tilth_entry("t_stock2", "append")), preamble_sha="deadbeef")


def test_the_cli_flag_refuses_a_codex_run_over_a_stock_arm(monkeypatch: pytest.MonkeyPatch, tree) -> None:
    repo, _first, _second = tree
    monkeypatch.setattr(run, "REPO_ROOT", repo)
    monkeypatch.setitem(run.MODES, "tilth_stock", _stock_tilth())
    run._apply_preamble(["tilth_stock"], ["luna56"], None, None)

    with pytest.raises(ValueError, match="append_preamble"):
        _argv(run.MODES["tilth_stock"], "luna56")
