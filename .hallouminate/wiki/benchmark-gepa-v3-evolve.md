# gepa-v3 evolve campaign state

> **Superseded (2026-11-07), code retired (2026-11-29).** The [tilth-vs-builtin roadmap](roadmaps/tilth-vs-builtin/index.md) replaced evolve rounds with tool fixes, free offline checks, and the [powered comparison](powered-comparison-plan.md). The last evolve run was tools-sonnet-r1 (2026-11-06). The repository no longer has the loop. Its `benchmark/evolve/` paths point at commit `742b612d`. The diagnosis tools moved to `benchmark/replay.py`, `benchmark/attribution.py`, and `benchmark/deepdiag.py`. The panel files keep their `gepa-v*` names. This page is a dated record.

The gepa-v3 evolve campaign (October 2026) brought tilth to cost-per-correct parity with the built-in-tools baseline, on a long-session panel.
Main at `b2f4412` is within noise of baseline on the dev split, and 2-6% cheaper per correct answer on the held-out test split.
The evolve loop is now hardened end to end, but its dev split is too noisy to rank single candidates that differ by a few percent.
Guards added during the campaign are on [Benchmark GEPA loop invariants and guards](benchmark-gepa-invariants.md); failures it hit are on [Benchmark GEPA overhaul gotchas](benchmark-gepa-gotchas.md).

## Panel: gepa-v3-long-2, superseded by gepa-v3-long-3

The gepa-v3 panel exists because real coding sessions run about 93 API calls, while the old gepa-v2 tasks ran 5-6, so carry cost never showed.
`benchmark/panels/gepa-v3-long-2.json` holds 18 members, 10 dev and 8 test, scored with sonnet at 3 reps.

- **Long single tasks:** metaflow (FeatureBench), caddy-6288, axum-1119, vuejs-11739, and the four local edit tasks (gin, express, fastapi, ripgrep).
- **Chains:** `chain:gin-edit-5`, `chain:fastapi-edit-5`, `chain:rg-edit-7` and `chain:express-edit-6` run several tasks in one resumed `claude -p` session (`benchmark/chains.py`). A chain is correct only when every sub-task is correct.
- **Short controls:** tokio-4867, ripgrep-2209, caddy-6350, terraform-35611, axios-5085 and coreutils-6682, so evolve cannot win long tasks while losing short ones.
- **Dropped:** bat-1892, because bat's pty integration test hangs the agent's full `cargo test`, and the `gin_context_next` and `grok_context_next` chain sub-tasks, because chain answers omit their literal `HandlersChain` grading string.
- The panel loader refuses any task that reaches both dev and test, directly or as a chain sub-task (`_check_no_shared_task`, `benchmark/panels.py`).

`benchmark/panels/gepa-v3-long-3.json` is long-2 with two chains swapped. It keeps the seed, the split (10 dev, 8 test), and all six short controls.
`chain:rg-edit-7` becomes `chain:rg-edit-6` (no `grok_rg_matcher`), and `chain:fastapi-edit-5` becomes `chain:fastapi-edit-4` (no `fastapi_request_validation`).
Do not edit long-2: stored runs carry its name and split digest. Use long-3 for new runs.

## Panel health (October 2026)

`benchmark/panel_health.py` builds the per-task table from result rows; re-run it after each run.
The numbers below count every paid row of gepa-v3-r1 to r6, gepa-v3-baselines and preamble-r1 (sonnet, CLI 2.1.310), skipping reused rows.

| Task | Split | Baseline | Tilth | Failure class | Max wall / timeout | Verdict |
|---|---|---|---|---|---|---|
| `chain:rg-edit-7` | test | 5/13 | 9/20 | `grok_rg_matcher` sub-task in all 19 failures | 400 s turn / 600 | Replaced by `rg-edit-6` |
| `chain:fastapi-edit-5` | dev | 14/16 | 65/71 | `fastapi_request_validation` sub-task in all 8 failures | 348 s turn / 600 | Replaced by `fastapi-edit-4` |
| tokio-4867 | dev | 11/11 | 60/77 | F2P, tilth arm only | 74 s / 1800 | Kept |
| ripgrep-2209 | test | 6/8 | 17/20 | F2P `regression::r2208`, both arms | 78 s / 1800 | Kept, watch |
| `rg_edit_flow_migration` | test | 10/10 | 19/20 | One `$1` budget cap | 307 s / 600 | Kept, timeout 900 s |
| `fastapi_edit_security_raise_on_missing` | dev | 16/16 | 77/78 | One timeout, before the #407 venv fix | 241 s / 600 | Kept, timeout 900 s |
| vuejs-11739 | test | 10/10 | 18/20 | F2P | 824 s / 1200 | Kept |
| metaflow | dev | 13/13 | 77/78 | One contaminated row | 732 s / 1200 | Kept |

The other ten members pass at least 92% of cells in both arms and use at most 40% of their timeout.

- **Grading false negatives.** `grok_rg_matcher` requires the literal `impl Matcher for RegexMatcher`; chain answers write "`Matcher` impl (line 409)". `fastapi_request_validation` requires an `async def app` form; chain answers write "an async closure, `app(request)`".
- Without these sub-tasks, rg-edit-7 passes 13/13 and 20/20, and fastapi-edit-5 passes 15/16 and 71/71.
- The fix drops the sub-tasks from new chains, as for `gin_context_next`. A grader edit would change the task digests and move the stored long-2 chain keys.
- **tokio-4867** fails only in the tilth arm: 24 of 97 tilth cells fail against 0 of 17 baseline cells (Fisher p = 0.013). Every failure is a quick `recv_ref` edit that the hidden test rejects. Tilth picks `recv_ref` in 43 of 97 cells against 2 of 17; why is not proven (the grouped `[3 usages in function recv_ref]` search output is a suspect). The grade builds in 9 s, so it is not flaky.
- **ripgrep-2209** fails 3 of 14 baseline and 3 of 28 tilth cells (no arm effect, p = 0.31). All 6 failures make the same naive `replace_all` edit, so they are real wrong answers. It stays as a short control, but it adds noise to the test split.
- **Background-task wake-ups.** When an agent backgrounds a test run, each notification starts a new result event in the same stream. Before the November audit the row kept only the last one, so `num_turns`, `duration_ms` and the usage token fields described the last segment only (9 unique streams; rows said 1-3 turns for 10-38 real turns).
- `total_cost_usd`, `duration_api_ms` and `modelUsage` are cumulative across result events; `num_turns`, `duration_ms` and `usage` are per segment. `parse_stream_json` now sums the per-segment fields and keeps the cumulative ones from the last event. Grading was never affected: `result_text` joins every assistant message.

## Cell timeouts and budget

- `timeout_s` and the per-cell `--max-budget-usd` are both run-key inputs (`cell_identity`, `benchmark/run.py`). `_task_source_files` also hashes the source file of each task.
- `rg_edit_flow_migration` and `fastapi_edit_security_raise_on_missing` now set `timeout_s = 900`. That keeps 2x headroom over the slowest stored turn (400 s and 348 s) for a loaded host.
- Only metaflow (732 s) and vuejs (824 s, a wake-up row) used more than 40% of a timeout among the other tasks, both against 1200 s. Their timeouts are per language in `benchmark/external/task.py`; a change would move every Python or JavaScript external key, so they stay.
- Re-buy for a long-3 run: the baselines of the two edit tasks and of the two new chains. Stored baseline means at `$3` are $1.04 (rg edit), $0.48 (fastapi edit), about $2.63 (rg-edit-6) and about $1.10 (fastapi-edit-4).
- That is about $5.25 per repetition, or $15.75 at 3 reps; the timeout changes are $1.52 of each repetition. The other 14 members keep their keys.
- Long-2 also loses the stored keys of those two tasks and of its `chain:rg-edit-7` and `chain:fastapi-edit-5` cells.
- The budget cannot vary per task: `--cell-budget-usd` sets one budget for every cell, and a chain gets that budget times its size.
- At `$1`, `rg_edit_flow_migration` sits at the cap in both arms (baseline mean $0.94, max $0.99; one tilth cell capped after 57 turns). At `$3`, r1-r6 never hit a cap; the costliest single cell was $1.09 and the costliest chain $4.09 of $21.
- Run long-3 with `--cell-budget-usd 3`. That matches r1-r6, so their stored `$3` baselines (the `long-pool-screen` result store) answer the 14 unchanged members.

## Cost per correct: where tilth stands

Cost per correct is total spend divided by correct cells; below 1.0 means tilth is cheaper than baseline.
The evolve score `p * base / c` is stricter: its parity line is the baseline pass rate, so on the test split (baseline 21/24) parity sits near 0.875, not 1.0.

| Run | Seed | Dev cost per correct vs baseline | Test cost per correct vs baseline |
|---|---|---|---|
| r1 | `202027d` (old seed) | +9% | not run |
| r2 | not accepted | no score | no score |
| r3 | `eab2279` + #409 candidate | +8% | -2% |
| r4 | `25e48dd` | +2% | not run |
| r5 | `58d4a75` | +4% | not run |
| r6 | `b2f4412` | +11% | -6% (22 of 24 cells) |

r2 has no score: its seed was not accepted, because a fastapi cell timed out before the venv fix.
The same tilth code (content id `4c56a06`) scored dev means of 0.952, 0.945 and 0.876 in r4, r5 and r6.
So the dev split moves about 8 points between runs of identical code; trust the test split and paired intervals, not single dev means.

## Why tilth cost more: trajectory diagnosis

The cost gap is driven by extra dependent turns, not by more tool calls.
A turn-by-turn diagnosis by Codex `gpt-6-astra` over the seed's trajectories counted 308 API calls for tilth against 196 for baseline. Tilth made 334 tool calls and baseline made 356.
The report is in the corpus at [Seed API-call gap: tilth versus built-in tools](sources/gepa-v3-call-gap.md).

- Go receiver-signature searches missed, and unique hits stopped at 60 lines, so caddy-6288 took 27 calls against baseline's 8. Fixed by #404.
- The 10-hit search cap and untagged test hits forced narrowing and re-reads before edits. Fixed by #404.
- Strict Bash hook denials cost turns (38 for tilth against 20 for baseline). Fixed by #403 with an operation map in `prompts/mcp.md` and the denial hints.
- A read error or a host-clipped read marked unseen lines as seen, so later reads got false "unchanged" stubs. Fixed by #405 (displayed-lines-only records and a 40 KB response cap).
- `create_file` on existing files. Fixed by #403 in `prompts/tools/write.md`.
- Harness artifacts: a fastapi phrase-check false negative (#402), a fastapi agent without pytest or argon2 that timed out (#407), and shared fixed `/tmp` scratch paths (not fixed).

After the fixes, tilth makes fewer calls than baseline on 7 of 10 dev tasks; for example, the fastapi chain fell from 44 to 31 calls.

This diagnosis is for the seed `4c56a06`. At `aec0efd4` the API-call gap is 2–8%, and larger conversation content is the main cause; see [Stock A/B trajectory diagnosis](stock-ab-trajectory-diagnosis.md).

## What evolve found

Across r1-r6, evolve's best winner was a prompt edit, not a source patch.

- r3 found a two-call multi-file edit pattern for `prompts/mcp.md` (dev 0.977 against 0.932, test 0.958 against 0.833). Its paired test interval included 0, so it shipped by hand as #409.
- Source-patch directives mostly failed on clippy, rustfmt, or pinned tests until #408, #410 and #412 gave the proposer repair, auto-format, and test-update paths.
- The r6 `budget.rs` numbered-line cut led the dev split (0.973) but cost 14% more per correct than baseline on test, so it was noise.
- A hypothesis that a change cuts one tool's calls was often met while the score fell, so per-tool metrics do not predict cost per correct.

## Preamble rounds (`--preamble`)

Both rounds ran the tilth arm with `prompts/preamble.md` as its whole system prompt (#422, #425 for `/login` auth). Neither found a change that beats the seed on the test split.

| Run | Panel, cell budget | Seed dev mean | Candidates | Verdict | Spend |
|---|---|---|---|---|---|
| preamble-r1 | long-2, `$1` | 0.860 | `read.md` `next_view` directive (dev 0.862), 2 src_patch (failed `just check`), `write.md` (unscored) | finish incomplete: one budget-capped cell voided it | $128 of $200 |
| preamble-r2 | long-3, `$3` | 0.858 | preamble `preamble-tilth-not-bash` (dev 0.893), preamble + `preamble-script-files` (0.840), src_patch repair (dev accuracy -0.05), `write.md` (cut at ceiling) | no improvement: paired test delta +0.005, 95% CI [-0.064, 0.062], 8 tasks; test pass rate -3.1% | $178 of $200 |

- preamble-r1 never proposed the preamble: the selector weighted it about 10% per pick, and the $128 reserve left 4 proposals. #427 gives the preamble a slot by proposal 3 and cuts the reserve to the cells finish buys ($75.63 in r2).
- preamble-r1's `$1` budget re-bought every baseline and capped one long cell. #428 counts a budget-capped cell as a completed failure and retries incomplete cells (r2 retried one `chain:gin-edit-5` cell).
- The preamble directives met their tool hypotheses (error rate 0.119 to 0.100 to 0.083) while dev accuracy fell; this repeats the per-tool-metric lesson above.
- The src_patch proposer re-proposed the same failing patch (`b6f01ab8`, pinned test `batch_records_only_emitted_source_lines`) in both rounds, and logged `cargo fmt failed on the export` on every src_patch proposal. Cause: the export holds only src, prompts, Cargo.toml and Cargo.lock, and Cargo.toml declares the `[[test]]` target `tests/bdd/main.rs`, so `cargo fmt` exited 1. The export now runs `rustfmt --edition` on its files; failed patches are remembered and shown to later proposals, and `--avoid-failures-from <run dir>` carries them into the next round. The prior run must use the same seed: its `log.txt` must record a `run seed: <sha>` line for `--seed-sha`, so a log from before that line (gepa-v3-r*, preamble-r1, preamble-r2) is refused until the line is added by hand.
- The finish reserve kept the baseline share after `buy_baselines` bought those cells ($24.60 locked in preamble-r2, enough for about one more proposal). The loop now refreshes the reserve after the baselines.
- Stored baselines from another checkout do not transfer: harness digest, CLI version, and env fingerprint are part of the key, so a run there needs `--refreeze-baselines` (about $45 on long-3).

## November 2026 audit: what the arms receive

A logging proxy (`ANTHROPIC_BASE_URL` at a local server that saves each request body and refuses it) captured the exact requests of live cells, with no model spend.

- Both arms use `prompt_mode` `replace`: `--system-prompt` holds `SYSTEM_PROMPT` plus the cwd line and the strict guidance. Neither arm sees Claude Code's stock system prompt or its `gitStatus` context block. The baseline is not "stock Claude".
- `--preamble` swaps only the tilth arm's text for `prompts/preamble.md`. That equals `tilth claude` (`--system-prompt-file`) except the cwd and strict lines, so the preamble is applied correctly.
- Tool rules reach the tilth arm three ways: the preamble, the MCP server instructions (`prompts/mcp.md`, in the environment block), and the tool descriptions. The preamble's `## Tools` repeats six rules of `prompts/mcp.md`; seeded as directive `preamble-drop-duplicate-tool-rules` in `benchmark/evolve/directives/audit-r1.json`.
- Claude Code's stock `-p` prompt (CLI 2.1.316, about 6.1k characters) has a `# Memory` section that points the agent at the host's `~/.claude/projects/<cwd>/memory` directory, because `/login` cells keep the host config dir. `--settings '{"autoMemoryEnabled": false}'` removes it, also with `--setting-sources ""`.
- Stock arms now exist: a `--modes-json` arm with `prompt_mode: append` keeps the stock prompt (memory off), and `append_preamble` appends the preamble to it. A modes file can mix `append`, `append_preamble` and `preamble` arms in one run.
- Every cell also carries two host-account reminders (user email and commit attribution) in its first user message; they are equal across arms.

## November 2026 audit: noise causes

- **Dev split spread is sampling noise.** The r4, r5 and r6 seed cells use the same binary and the same 30 reused baseline cells. A bootstrap over the 9 seed cells per task gives a 3-rep dev-mean SD of 0.042; P(range of three means >= 0.075) = 0.40. Pass flips on metaflow, tokio-4867 and terraform carry 56% of the variance, caddy-6288 cost 23%.
- The ratio score turns one failed cell on a cheap task into -0.03 of the dev mean; chains add about 1% each.
- **Power.** At 8 test tasks and 3 reps, a paired test detects about a 20% cost-per-correct effect, not 5% (power 0.12 for 5%). Adding tasks is cheaper than adding reps: about 15 reps at 24 tasks reach 80% power for 5%.
- The 27 rows at CLI 2.1.311 in r5 came from an aborted first attempt; no score used them.
- **Strict-hook denials.** About 73% of tilth-arm denials are compound commands with one read or search segment (`git status && grep ...`); the rest are single reads or writes. No pipe-filter false positives. The hook source is identical across runs, so the preamble seed's higher rate (1.30 against 0.90 per cell) is behavior. Seeded as directive `hook-compound-nothing-ran`.
- **Preamble side effects.** No preamble-r2 tilth cell ended by asking a question, and no chain read sub-task ran a test or lint gate.
- Cost swings on express and vuejs track call count and test runs; tilth responses on express average 69K characters against 37K for baseline.

## November 2026 stock-prompt A/B

The stock-prompt A/B measured tilth against Claude Code's stock system prompt on 2026-11-02.
It ran the 18 `gepa-v3-long-3` tasks with `claude-sonnet-5-5`, CLI 2.1.310, 3 reps, `--strict-file-tools --bare --max-budget-usd 3`, and candidate `aec0efd4`.
The run read its arms from `benchmark/results/stock-ab/modes.json`.
That file and the `rows.jsonl`, `rows_streams/`, and `run.log` beside it are local artifacts on the run host. The repo does not track them, so the tables below cannot be reproduced from a checkout.
The arms are:

- `baseline_stock`: built-in tools and the stock prompt (`prompt_mode` `append`, memory off).
- `tilth_stock`: tilth MCP plus Bash, and the stock prompt.
- `tilth_steer`: `tilth_stock` with the preamble appended (`append_preamble`).
- `tilth_pre`: the preamble replaces the system prompt (`preamble`), as in `tilth claude`.

| arm | correct | $/cell | $/correct | API calls/cell | tool calls/cell | context tokens/cell |
|---|---|---|---|---|---|---|
| baseline_stock | 54/54 | 0.547 | 0.547 | 18.5 | 56.3 | 791,654 |
| tilth_stock | 52/54 | 0.605 | 0.628 | 18.9 | 21.6 | 994,020 |
| tilth_steer | 53/54 | 0.621 | 0.633 | 19.3 | 21.9 | 1,044,164 |
| tilth_pre | 53/54 | 0.599 | 0.611 | 20.1 | 22.6 | 1,042,344 |

API calls are distinct assistant `message.id` values in `rows_streams/`, counted once per cell (see the dedup rules in [Stock A/B trajectory diagnosis](stock-ab-trajectory-diagnosis.md)). The row field `num_turns` (58.3 against 23.5–24.6) follows the tool-call count, not API calls, because baseline sends many parallel `Edit` calls in one response. Do not read `num_turns` as round trips.

The paired deltas come from `benchmark/paired.py`. The task is the sampling unit (18 tasks), with a 95% task bootstrap CI.

| comparison | cost/correct Δ | accuracy Δ |
|---|---|---|
| tilth_stock vs baseline_stock | +14.7% [+2.1, +33.8] | −3.7pp [−9.3, +0.0] |
| tilth_steer vs baseline_stock | +15.6% [+8.9, +34.7] | −1.9pp [−5.6, +0.0] |
| tilth_pre vs baseline_stock | +11.6% [+3.6, +24.1] | −1.9pp [−5.6, +0.0] |
| tilth_steer vs tilth_stock | +0.8% [−1.6, +15.0] | +1.9pp [−3.7, +7.4] |
| tilth_pre vs tilth_stock | −2.8% [−10.1, +15.0] | +1.9pp [−3.7, +7.4] |
| tilth_steer vs tilth_pre | +3.6% [−0.4, +19.0] | +0.0pp [−5.6, +5.6] |

- Against the stock prompt, every tilth arm costs more per correct answer. All three cost CIs exclude 0. All accuracy CIs include 0.
- The preamble has no detectable effect inside the tilth arms, as an appended text or as the replacement prompt.
- Power: 18 tasks × 3 reps give paired cost CIs 17–25 points wide. A difference below about 10% between tilth arms stays inside these CIs, so this A/B cannot rank the preamble placements.
- The tilth arms make about 60% fewer tool calls and 2–8% more API calls. Each call carries more context: a mean of 49–52k tokens against 40k. Nearly all of the extra context is cache reads.
- Split of the extra cache reads against baseline (prefix: first-call context delta × API calls; extra calls: delta calls × baseline mean context; content: the rest):

  | arm | larger fixed prefix | extra API calls | larger conversation content |
  |---|---|---|---|
  | tilth_stock | 18% | 8% | 74% |
  | tilth_steer | 23% | 12% | 65% |
  | tilth_pre | 10% | 26% | 64% |

- Single tasks cost the same ($0.27 per cell for baseline and tilth_stock). The whole gap is in the four chains ($1.48 against $1.76 per cell). The causes are in [Stock A/B trajectory diagnosis](stock-ab-trajectory-diagnosis.md).
- Fixed prefix per call against baseline: tilth_stock +1.9k tokens, tilth_steer +2.95k, tilth_pre +1.25k. Under `--bare` the stock prompt is 4.5k characters and the preamble 3.0k, so the replace arm saves about 0.7k tokens per call. About half of the preamble's Tools section repeats `prompts/mcp.md`. The `tilth_write` schema (5.2k characters) is the largest tool schema; `Edit` is 1.0k.
- The largest per-task gaps are `chain:rg-edit-6` (+22–30% per cell) and `chain:express-edit-6` (+13–23%).
- `benchmark/analyze.py` stops with `no pricing entry for model 'claude-sonnet-5-5'`. The tables come from `jq` over the local `rows.jsonl` and from `paired.py`.
- The run resumed after four stops: a CLI version change, a full disk, the first $130 cap, and 12 `chain:rg-edit-6` cells that a corrupt grader cache failed. See [Benchmark harness gotchas](benchmark-harness-gotchas.md).

## tools-sonnet-r1 evolve round (`tools-r1.json` directives)

The tools-sonnet-r1 evolve run tested four tool directives on sonnet from 2026-11-05 to 2026-11-06.
Its winner was a `prompts/tools/write.md` rewrite, not a directive. The paired test interval includes 0, so no PR shipped.
The harness gaps and monitoring gotchas from this run are on [Benchmark GEPA overhaul gotchas](benchmark-gepa-gotchas.md#tools-sonnet-r1-harness-gaps-and-monitoring).

### tools-sonnet-r1 setup

The tools-sonnet-r1 run started from seed main `e6d47cd4`, which holds the #433-#436 tool fixes.

- Panel `benchmark/panels/gepa-v3-long-3.json`, model sonnet.
- Flags: `--max-usd 200 --max-metric-calls 60 --cell-budget-usd 3 --cell-estimate-usd 1.1 --directives benchmark/evolve/directives/tools-r1.json --deep-diagnosis --replay-diagnostic 2 --budget-id evolve-tools-r1`.
- Deep diagnosis ran with the isolation of PR #440: no host `CLAUDE.md`, hooks, or skills.
- A first launch did not pass `--model`, so it ran haiku, which was then the evolve default. It stopped after $0.19. Evolve now runs Sonnet only: `--model` accepts only Sonnet names and defaults to `sonnet` (see [Evolve benchmark log](evolve-benchmark-log.md)).
- #431 added `autoMemoryEnabled: false` to the append-mode settings. That changed `harness_digest`, so the run bought every baseline cell again.
- The run exited 0 at 2026-11-06T00:32:56Z. Ledger spend was $174.88 of $200.

### tools-sonnet-r1 directive outcomes

The tools-sonnet-r1 run seeded the four directives in `benchmark/evolve/directives/tools-r1.json`. Two src_patch directives were never measured.

| Directive | Component | Outcome | Cause |
|---|---|---|---|
| `search-qualified-and-declaration-queries` | src_patch | never measured | The proposer changed the signature of `route_identifier`, which seed `#[test]` fns call. `just check` failed at compile, with no test grant. The repair edited the seed test, and the materializer refused that edit at apply. |
| `search-compact-usage-hits` | src_patch | accepted, dev mean 0.914 against seed 0.905 | Search result characters fell only 6%. The gain is noise. |
| `rewrite-refusal-shows-unseen-matches` | src_patch | never measured | The patch deadlocked. See the next list. |
| `prompt-earlier-lines-stay-editable` | `prompts/mcp.md` | accepted, dev mean 0.898 | No effect. Reads rose 5%. |

- The `rewrite-refusal-shows-unseen-matches` patch took the session snapshots mutex twice and deadlocked.
- libtest printed "has been running for over 60 seconds" for 3 `mcp::tools::write` tests.
- At the 1800 s `just check` timeout, the stage raised `InfrastructureFailure`. The stage "just check infra" memoizes nothing, so `just check` ran again for each dev task.
- The operator killed the hung test binary. That turned the result into a memoized `just check` failure, and no repair followed.

### tools-sonnet-r1 winner and finish verdict

The tools-sonnet-r1 winner is candidate `389b6e02d7ac` (commit `508c1471`). The selector picked a rewrite of `prompts/tools/write.md`; no directive asked for it.
The rewrite tells the agent these rules:

- Read small files whole once, and make all edits in one `tilth_write` call.
- Prefer `replace_text` or block ops over counted line ranges.
- Ops on lines that no result displayed are rejected, so read the range first.
- The shell blocks grep, cat, sed, wc, and inline python, so create scripts with `tilth_write` in a `mktemp -d` dir.

The winner's dev mean was 0.964, and its calls per cell fell 15% on dev.
Proposal 6 (`prompts/tools/search.md`) ran 39 of 40 dev cells. Then the run stopped at the spend ceiling, so the proposal got no score and its spend gave no result.

The finish ran the test split with 8 tasks and 4 reps:

- Means: winner 0.938, seed 0.812. Paired delta +0.081, 95% CI [-0.057, 0.220].
- Pass rate: winner 30/32, seed 26/32, baseline 32/32.
- No PR, because the interval includes 0.

| Test task | Baseline | Winner | Seed |
|---|---|---|---|
| ripgrep-2209 | 4/4 $0.083 | 3/4 $0.090 | 1/4 $0.065 |
| coreutils-6682 | 4/4 $0.045 | 3/4 $0.045 | 2/4 $0.039 |
| vuejs-11739 | 4/4 $0.407 | 4/4 $0.367 | 3/4 $0.400 |
| chain:rg-edit-6 | 4/4 $2.51 | 4/4 $2.42 | 4/4 $2.45 |
| chain:express-edit-6 | 4/4 $1.24 | 4/4 $1.44 | 4/4 $1.40 |
| rg_edit_flow_migration | 4/4 $1.05 | 4/4 $0.95 | 4/4 $1.01 |
| express_edit_example_start | 4/4 $0.31 | 4/4 $0.39 | 4/4 $0.29 |
| caddy-6350 | 4/4 $0.08 | 4/4 $0.08 | 4/4 $0.08 |

- The seed misses on ripgrep-2209 and coreutils-6682 were wrong 2-7 line patches that failed F2P. They were not harness faults.
- The other inspected misses (tokio-4867, axios, terraform, caddy, vuejs) were also wrong agent patches.
- Follow-up: a $100 A/B (budget id `ab-write-md`) adds reps 4-11 for the winner and the seed on the test split. Its run keys match the finish cells, so it reuses reps 0-3.

## Spend

Evolve spend totals about $487: r1 $99, baseline buy $32, r2 $45, r3 $161, r4 $12, r5 $48, r6 $89.
The preamble rounds add $306: preamble-r1 $128 and preamble-r2 $178.
The stock-prompt A/B adds $168.39 of its $170 cap (budget `stock-ab-1`). That includes about $35 for the 12 `chain:rg-edit-6` cells that the corrupt grader cache failed, and about $35 to re-run them.
The tools-sonnet-r1 round adds $174.88 of its $200 cap (budget `evolve-tools-r1`).
The finish reserve is about $40 whenever the seed commit changes, because `git_sha` is in every tilth cell's run key.

## Ideas to push cost per correct lower

Ideas 1–7 cut dependent turns, the cause measured on the seed `4c56a06` before #404–#416.
They are untested; the call savings are the deep-diagnosis estimates for that seed, and the ranges overlap, so do not add them.

The stock-prompt A/B at `aec0efd4` changes the priority. There tilth made only 2–8% more API calls than baseline, and larger conversation content was 64–74% of the extra context. Extra dependent turns are now the minor cause. The ranked levers for that finding are in [Stock A/B trajectory diagnosis](stock-ab-trajectory-diagnosis.md#levers-to-beat-the-stock-arm); do them before ideas 1–7.

1. Explicit search modes (literal, regex, symbol), so auto-resolution stops narrowing or changing the agent's intent. This is the largest remaining cause, about 0.45 calls per cell.
2. Edit from search: let `tilth_write` edit lines that a search hit displayed, now that #404 tags test hits, to skip a read turn.
   Measured on the gepa-v3 streams: after #404, 85% of search-read-write sequences read because the write touched lines the search did not display (imports, the rest of a multi-line statement, other hunks); only 8% re-read lines the search had shown.
   A usage hit now prints its enclosing syntax node of at most 4 lines (`CONSTRUCT_CONTEXT_MAX_LINES`, `src/search/mod.rs`). An offline replay made 12% of sequences read-free for 7% more search output; 12 lines gave 14% for 32% more.
   Import edits remain the largest unserved group.
3. Structural or exact-text edits instead of line-range edits, to cut repair loops such as a leftover brace after a partial replace (about 0.35 calls per cell).
4. Coalesce adjacent read sections and return complete enclosing constructs, to cut fragmented reads (about 0.30 calls per cell).
5. Prevent malformed `tilth_write` JSON: the seed had 5 rejected write calls against none for baseline. Smaller structural payloads or a schema-first example would help (about 0.17 calls per cell).
6. Batch independent discovery: baseline searches two entry points in its first turn, while tilth spends two turns (about 0.13 calls per cell).
7. Smaller tool schemas and instructions, since they ride every API call; in the August 2026 Sonnet 5 gin/fastapi workload, [MCP cost model](mcp-cost-model-sonnet5.md) found the fixed MCP prefix, not per-call output, was where cost went. In the stock-prompt A/B, the prefix was 10–23% of the extra context and larger conversation content was 64–74%.
- A per-cell `TMPDIR` for scratch isolation, which does not change run keys.
- Measurement: more reps or more test tasks, so evolve can see 5% effects; about $100 or more per comparison.

_Source: gepa-v3 evolve session, runs gepa-v3-r1 through gepa-v3-r6 and PRs #396-#412; PR #413 review fixes (r2 note, call-count labels, call-gap source copy); panel-health pass over r1-r6, gepa-v3-baselines and preamble-r1 with `benchmark/panel_health.py`; preamble-r1 and preamble-r2 run logs (`benchmark/results/evolve/preamble-r{1,2}/log.txt`); stock-prompt A/B rows and streams (`benchmark/results/stock-ab/`, local and untracked, budget `stock-ab-1`); tools-sonnet-r1 run notes (2026-11-06, budget `evolve-tools-r1`) · Updated: 2026-11-06 · Supersedes: the 2026-11-02 A/B note that read `num_turns` as API calls and its conflict note on the Ideas section_
