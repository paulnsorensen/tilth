# Evolve

GEPA search over tilth commits. A candidate scores each task as `p * base / c` (cost per correct).

## Score and finish rule

`p` is the candidate pass rate on the task. `c` is the candidate mean row cost (`total_cost_usd`, else
`charged_usd`). `base` is the frozen baseline-arm mean `total_cost_usd` for the task. A score of 1.0 means
baseline parity. A task never solved scores 0. The ratio has no cap. Only an absent or null `total_cost_usd`
falls back to `charged_usd`. A negative, non-finite, or malformed cost, or a solved task with a mean cost of 0,
stops the run.

`buy_baselines` buys the cheap, dev and test baselines before any candidate cell. A task with no completed
baseline row, or a baseline cost that is not a number above 0, refuses the run (exit 2).

Finish opens a PR only if both hold: the lower bound of the paired test-split bootstrap interval of the
per-task score delta (winner minus seed) is above 0, and the winner's aggregate test pass rate is at least
the seed's.

## Finish reserve

Preflight holds a finish reserve that no search call may spend. `Evolution.finish_reserve` counts only the
test-split cells that finish buys and that no stored row answers. It looks each cell up by the run key that finish
plans, in the result store.

- `winner`: every candidate-arm test cell of the dev winner. The winner is a new candidate, so no row answers it.
- `seed`: each seed candidate-arm test cell with no completed row. The key uses the seed binary and, in a
  `--preamble` run, the seed preamble, as `run.run_plan` does. When the seed cannot be built, these cells count in
  full.
- `baseline`: each baseline test cell with no completed row, counted once. Finish plans the baseline once for both
  finalists.

Each cell costs the stored mean of its task and arm, else `--cell-estimate-usd`. The log line shows the parts and
the old estimate, `FINISH_CELL_SETS * finalist_test_cost()`. The old estimate counted the seed's stored cells and
the baseline cells twice. For the preamble-r1 run the old estimate held $128, and the new count is $96 (winner $32,
seed $32, baseline $32).

`--finish-reserve-usd USD` holds USD instead. Preflight refuses a value below the `winner` part (exit 2), because
finish buys those cells in any case. A negative or non-finite value is a usage error.

The baseline part holds money that `buy_baselines` spends right after preflight, before any candidate cell. When
`buy_baselines` succeeds, `Evolution._refresh_reserve` computes the reserve again with the same logic and lowers the
ledger reserve. The baseline cells are then stored, so only the winner and unstored seed parts remain, and the log
shows `reserve: $A -> $B after the baselines`. Only a baseline rep that fails there reaches finish, and the refresh
counts it. An explicit `--finish-reserve-usd` is not refreshed. For the preamble-r2 run, this releases the $24.60
baseline share to the search.

## Incomplete cells

A cell that ends with `error_max_budget_usd` spent its own `--cell-budget-usd` cap. Its row gets `budget_capped:
true` and is a completed, incorrect row in search scoring, delta reports, and finish. Its cost counts toward the
score. A cap that the ledger shrank to the unreserved headroom is not the agent's own: that row stays incomplete,
and the plan stops with `ceiling`.

A cell that did not complete (a crash with no budget subtype, an infra failure, or a timeout) is run again up to
`--cell-retries N` more times in the same plan (default 2, at most 5). This applies to every plan: baselines, the
cheap and dev tiers, admission re-runs, and finish. Each attempt is charged to the ledger and stored, and `log.txt`
names each retry. The ledger ceiling still applies, and a stop during a retry keeps the rows so far. `--reruns` is a
different setting: it counts the extra repetitions that admission and finish run, not retries.

The cheap tier, the dev tier, and the admission re-runs are each a whole plan (`run.run_plan(whole_plan=True)`).
Before the first cell, the plan sums the estimate of every cell it must buy, by the same rule as one cell, but
without the run maximum. When the sum crosses the ceiling, the plan buys no cell and stops with `ceiling`: a part
tier gives no score, so its spend would be lost. Retries, baselines, and finish check the ceiling one cell at a time.

If cells are still incomplete after the retries, finish drops each test task with an incomplete cell for the winner,
the seed, or the baseline. It compares the finalists on the remaining tasks, paired. The log names the dropped cells,
and the verdict line and the PR body end with `dropped incomplete: <tasks>`. The dev mean still picks the winner, and
the seed still wins ties. Finish fails only when no test task is left.

A resume with the same `--run-id` reuses every completed row, budget-capped rows included, and runs only the
incomplete cells again.

Paid-tier side info for reflection carries `cost_pairs` for the task: the candidate's rows and the frozen
baseline rows, each cut to cost, turns, tokens, tool calls, tool sequence, and batch sizes. Reflection can
so see why a candidate costs more than stock Claude. The pairs carry no trajectory and no grader output.
The dispatcher sends reflection and the `src/` proposer one `scores` record per candidate (task scores, pass
rates, mean costs, baseline costs) and one `cost_pairs` record per task. Both prompts state the score
(`candidate.OBJECTIVE`) and ask for lower cost without lost correctness.

## Preamble mode

`--preamble` (default off) runs the candidate arm with the launcher preamble, `prompts/preamble.md`, as its whole
system prompt. This is the prompt that `tilth claude` gives the agent. The baseline arm keeps the harness prompt.
`run.run_plan(preamble=True)` reads the preamble at the commit of each candidate, so each cell sees the text of its
own candidate. The preamble text is part of the run key.

In this mode the preamble is a sixth text component. The seed reads it at `--seed-sha`; a seed without the file
refuses the run (exit 2). The selector, reflection, the proposer export, and the materializer handle it like the
four MCP texts. Its cap is 4096 bytes (`candidate.MAX_BYTES`); the seed file is under 1 KB. Reflection on the
preamble gets `engine.PREAMBLE_NOTE`: the file is the system prompt, it covers only how to use tilth in place of the
host's file tools, and it must keep its title line, `## Tools` as its only section, and the names of those tools.
Attribution maps two causes to the preamble (`attribution.PREAMBLE_HINTS`): `read_breadth`, because the system prompt
steers how the agent reads, and `hook_denials`, because it tells the agent not to read files with shell.
`hook_denials` prices each strict-hook denial (`PreToolUse:<tool> hook error`) above the baseline's rate per cell at
the candidate's mean denial size. A run without `--preamble` has no `hook_denials` cause; the other causes keep their
hints. The error class of a denial is `hook_denied` in both modes.

The selector proposes the preamble within the first 3 proposals (`diagnosis.PREAMBLE_BY_PROPOSAL`), after the
`src_patch` slot. A directive that names the preamble replaces this slot. Without the slot, the preamble had no
dominant cause in preamble-r1 and got about one pick in ten. `directives/preamble-r2.json` holds two preamble
directives that aim at the strict-hook denials.

The preamble has no byte lock and no phrase pin. `tests/launch_preamble.rs` guards its headings and refuses
personal-policy terms. `just check` runs that test through `cargo test`, so a candidate that breaks the guard
fails at stage `just check`. A candidate cannot edit the test, because `tests/` is outside the allowlist.

Without `--preamble`, the seed and every candidate hold only the four MCP texts. The materializer refuses a
candidate that carries the preamble then, and a candidate that drops a seed component in either mode (stage
`apply`). A key that names no component is not written, as before.
## Diagnosis records

After a candidate's paid dev tier, `attribution.summarize` runs once per content id on the candidate's dev
rows and the frozen baseline dev rows. It never reads test-split rows or grader text. A failure is logged and
skipped. The side info for the candidate carries a compact `attribution` view under its own key (never under
`scores`), at most about 4k characters: coverage, the leading causes with evidence, `call_shapes` and `errors`.
The dispatcher sends it, with a `source_map` record for the leading causes, to reflection and the proposer.

`diagnosis.WeightedSelector` is the gepa `module_selector`. It weights each component by the parent's
`dominant` hints (with five components the hinted component takes about 31% of the picks, against 20% for a
uniform choice), picks `src_patch` within the first 2 proposals (`--src-patch-by N`), and leaves no component out
for more than 6 proposals in a row (`--max-unselected N`, at least the component count minus 1). The bound was 10:
preamble-r1 made 4 proposals, so a component waited past the run. A component whose last 2 proposals each left a
child that failed `apply`, `just check`, or `integrity` rests for 3 proposals, and its deadline moves past the rest.
In preamble-r1 both `src_patch` proposals failed `just check` and cost $7.45 of proposer spend. A directive still
picks a resting component. Each pick and each rest goes to `log.txt` with its evidence and reason. A reflection or
proposer call receives a `replay` record only from its own candidate, never from another one.

The cheap tier (`panel.cheap`) is the cheap dev subsample before the paid dev tier. The preamble-r1 panel has no
cheap members, so every candidate there went straight to the full dev split.

Reflection and the proposer end a reply with one `<hypothesis>` block (`metric`, `scope`, `direction`,
`tolerance`, `invariants`). `hypotheses.jsonl` in the run directory holds it, keyed by parent and child content
id, and then the outcome (`met`, `unmet`, `unmeasurable`) after the child's paid dev tier. Later calls get the
last outcomes as a `hypothesis_feedback` record. A hypothesis is soft: it never rejects a candidate.

`--replay-diagnostic N` (default 0, off) replays the first N seed dev cells (by task, then repetition) against
the seed binary and the candidate binary when the candidate changes `src_patch`. The `replay.compare` result goes
to `log.txt` and to later calls as a `replay` record. It reuses the loop's build directory, writes no result
rows, and never rejects a candidate.

## Strict file tools (default)

Every cell runs with Bash guarded by the tilth hook (`tilth hook`). The tilth arm runs the candidate
binary's own hook with `--hint tilth`. The baseline runs the seed's hook with `--hint native`.
Every cell uses `hook_sha` = the seed sha, so baseline run keys depend on the seed hook source.

The strict hooks run with `--allow-capture` by default. A command can then write its own output to a file
(`go test ./... > out.txt`, `cmd | tee log`), and `echo`, `printf`, `cat`, and here-document writes still deny.
The cell hook, the seed replay, and the probes all use the flag, so the audit and the cell agree.
The flag is in the argv of each strict cell, so it is in the run key.

Pass `--no-allow-capture` to run the strict hooks without the flag. The two modes never share a stored cell.
Pass `--no-strict-file-tools` to run cells without the hook. Stored non-strict baselines are not
reused by a strict run, and the reverse. The first strict run buys a full strict baseline.

## Seed-hook preflight

Before any paid call, a strict run builds the seed hook and replays every row of the frozen corpus
(`benchmark/hook_corpus.json`) through it in both hint modes. A `must_deny` row that the hook allows,
or a `must_allow` row that it denies, refuses the run (exit 2). The log names the failing rows.

The replay uses the mode of the cells. With `--allow-capture` (the default), the hook runs with the flag and
the `allow_capture` section of the corpus holds. Each default row holds too, with one exception: a default
`must_deny` row that `allow_capture.must_allow` lists must pass. With `--no-allow-capture`, only the two
default lists hold. A seed binary that does not have the flag exits 2 on it, so a capture run refuses that seed.

## Hook gate

A candidate may edit `src/hook/**`. After its build and before its first cell, the cascade replays the same
corpus through the candidate binary in both hint modes. Any wrong verdict fails the candidate at stage
`hook gate` with score 0 and runs no cells. The failing commands go to reflection in the stage tail.
A candidate that cannot allow `go test ./...` or deny `cat src/lib.rs` with the right hint text
also fails at `hook gate`, through the harness probe. The corpus file itself stays outside the
candidate allowlist (`src/`, `prompts/`). The gate uses the mode of the cells, as the preflight does.
`just check` runs before the gate and holds each candidate to the corpus in both capture modes.

## Proposer repair

The proposer has no Bash, so it cannot compile. When a `src_patch` proposal's child fails `apply` or
`just check`, the dispatcher calls the proposer once more on the same parent, with the failed patch applied and a
`repair` record: `stage`, `error` (the failure tail), and the instruction to fix only that failure. The repaired
patch replaces the first one, so the content id names the final patch and GEPA never sees the broken child. The
check is the cascade's own memoized apply and `just check` stage, so a passing child is not checked twice. A
repair that also fails is a failed candidate, with one exception: when the repair's own `just check` failure is
lint-only or fmt-only (every error block is a clippy lint with its `-D clippy::...` note or a rustfmt `Diff in`,
with no test failure and no `error[E...]`), the dispatcher makes one more repair with the new tail. That is at most
three proposer calls per proposal, and the log shows each attempt. The extra repair keeps the test grants of the
repair before it. `--no-repair` turns off both. The directive is claimed once and the
hypothesis stays on the final child. Each repair call is billed as `proposer` spend. Text components are never
repaired. `--no-repair` turns the repair off.

A `just check` timeout whose output has libtest's `test NAME has been running for over N seconds` line is a verdict:
the candidate fails at `just check`, and the tail ends with an `error:` line that names the hung tests. The verdict
is memoized and repaired like any `just check` failure. A hung test is not a failing test, so it grants no test
edit. A timeout without that line fails at `just check infra`. A cargo timeout in the integrity stage is always an
infrastructure fault.

A long failure tail keeps the compiler, clippy, test, or fmt error blocks that cargo printed before its closing
`build failed` lines, plus the last ten lines.

### Failed-patch memory

A candidate that failed a deterministic gate (`apply`, `just check`, `integrity`, `build`, or `hook gate`) is a known
failure, kept in `Evolution.failed` (`evolve/failures.py`) by the first 12 characters of its content id. A
cheap-tier or paid-tier loss is a score, not a known failure. A build that cannot run (a timeout, a full disk, a
cache or network fault, the seed's hook build) fails at `build infra`, not `build`, and a `just check` timeout fails
at `just check infra` (a hang is the exception, see Proposer repair): neither says anything about the patch, so the
memory skips them and `--avoid-failures-from` does not read them. A log from before `just check infra` existed
records a `just check` timeout at `just check`, with `just check timed out after N s` as its whole tail; the log
reader skips that entry too. Only a nonzero
`cargo build` exit at the candidate's own commit is `build`. A `build infra` fault also keeps nothing in the run's
own memo, so a later evaluation of the same patch builds it again.

- A known failure gets no repair call, no `just check`, no build, and no cell. The cascade fails it at the stage it
  failed before, and the log shows `candidate <id>: skipped, it already failed at <stage>`.
- Every `src_patch` proposal receives one `failed_patches` record: the latest five known failures, each as `id`,
  `stage`, and the first error line (a failed test name, else the first compiler error). The proposer header tells
  the model not to propose them again. The list is not filtered by directive.
- `--avoid-failures-from RUN_DIR` (repeatable) seeds the memory from the `log.txt` of a prior run. A directory
  without `log.txt` is refused (exit 2). The memory also reads this run's own `log.txt`, so a resume keeps it. No
  state file exists: `Evolution._fail` already writes each gate failure to the log. The prior run must use the same
  `--seed-sha`: the content id does not include the seed commit, and a gate verdict holds only on its own seed.

### Pinned-test updates in repair

Adding tests needs no repair. A `src_patch` may add whole new `#[test]` fns inside an existing `#[cfg(test)]`
module or in a `#[cfg(test)] mod x;` module file. The materializer checks only cheap rules on an added fn: it needs
a test attribute and no `ignore`. Existing test fns change only under a repair grant (below). Added and changed tests
count as `tests_changed`, appear in the log, and appear under "Test changes for review" in the draft PR. A new
`#[test]` fn outside `#[cfg(test)]` code is listed there too. The materializer also refuses a candidate that edits
a `#[cfg(not(test))]`, `#[cfg(any(..test..))]`, `cfg_attr` or `#[cfg(debug_assertions)]` item, or that adds
an inner `#![cfg(..test..)]` attribute.

### Integrity stage

The test text is not the safe thing to check. A candidate can add a `macro_rules! assert_eq` on a test attribute line,
or put `#[cfg(any())]` above the test module. Then `just check` is green while the seed's tests no longer run as the
seed wrote them. So the cascade has a behavioral stage, `integrity`, after `just check` passes and before `build`.
The rule: the seed's tests must keep running and passing against the candidate's production code, exactly as the seed
wrote them. The one exception is a test with a repair grant, which may assert new behavior.

The stage applies to every `src_patch` candidate whose patch differs from the seed. It builds the tree in the
candidate worktree: the candidate's production code stays, and each outermost `#[cfg(test)]` item is replaced by the
seed's item with the same header. The header includes the run of attributes stacked above the item, so a candidate
that adds `#[cfg(any())]` or `#[cfg_attr(.., path = ..)]` there gets no seed twin, and its item is dropped. Granted
test fns keep the SEED's version in this tree, and the run skips them (`-- --skip <name> --exact`). The candidate's
granted version is already checked by `just check`, and here it cannot change how the other tests resolve. A granted
fn whose body defines an item (`impl`, `trait`, `macro_rules!`, `mod`, `use`, `struct`, `enum`, `fn`, `static`,
`const`, `type`, `union`, `extern`) is still refused, as defence in depth. A candidate `#[test]` fn outside any test
`cfg` item with the name of a seed test is refused. Seed `#[cfg(test)] mod x;` files are restored byte for byte,
and test modules or files the candidate added are dropped.

Each restored seed test region also holds a canary, `#[test] fn __tilth_canary_<nonce>() {}`: right after the opening
brace of an inline test `mod`, or at the end of a test file. The nonce is random per run and no proposer sees it. The
stage lists the tests of each cargo target apart (`cargo test --lib -- --list`, and `cargo test --bin <name> --
--list` per bin) and requires every seed test name in the list of the same target as in the seed, and every canary
under the exact module path of its region. A region that the candidate compiled out, wrapped in a fn, swallowed with a
macro, or moved lists no canary, so the stage fails with "Unsound or missing seed region <path>". A listed name under
a seed test's module that the source does not define as often as it is listed (a macro made it) fails too. The seed
names are listed once per run in a scratch worktree. Last, the stage runs `cargo test --lib --bins`, and all tests
must pass. A granted test whose seed version no longer compiles against the new production code fails the stage;
the repair has to keep the old signature.

A failure is a cascade failure at stage `integrity`, and it is repairable like `just check`. The tail names the
missing or failing seed tests. A repair after an integrity failure never gets test scope. Where a replacement cannot
be made sound (a production macro that shadows a seed macro, an inner test `cfg` in a production file, a granted fn
that is gone or defines an item), the candidate fails at this stage with the reason. It is never
accepted.

A cargo timeout, or a cargo failure that is not a compile error, is an infrastructure fault. The stage then reports
that cause in its headline instead of blaming the candidate's tests, and the result is not memoized.

The materializer backs the stage with these refusals: an added or changed `cfg` or `cfg_attr` attribute stacked on a
test item; a `cfg_attr(.., path = ..)`; a test name defined twice in one file; and added code that names
`current_exe`, `/deps/`, `RUST_TEST_`, or `--test-threads`. The last is a heuristic. Production code can still tell a
test run from a real run in a way it does not catch, so the winner PR note asks the reviewer to read the production
diff for that.

Cost per candidate: one incremental test build per listed target and one test run in the shared candidate target dir,
and one extra seed list build per run. Cargo trusts file mtimes and the trees share a target dir, so the stage touches
the sources before each cargo call; `just check` gets the same touch.

The stage is on whenever cargo is wired: `build(..., cargo=...)` sets it, and a custom `just_check` without `cargo` turns
it off with a warning on stderr. The stage is skipped for the seed, for an unchanged patch, and for a text-only child
(the result is memoized by patch and grant).

Limits: a granted fn that needs a test helper the candidate added fails integrity (repairable). Edits to non-test lines
in plain `#[cfg(test)]` code pass the materializer, because this stage restores the seed's version.

### Repair grants for existing tests

A proposer cannot change existing `#[cfg(test)]` code, so an intended behavior change used to die on the test that pinned the
old behavior. When the failed stage is `just check` and cargo's `failures:` list names Rust tests, the repair record
also carries `failing_tests` and `may_update_tests: true`. The repaired child may then change exactly those `#[test]`
fns (matched by module path), plus any test its parent already changed. The grant is keyed by the candidate's
`src_patch`. A child that is not a repair inherits the parent's changed tests read-only, so their text must stay
byte-equal to the parent's. A text-only child keeps the grant. The prompt allows a change only when the intended change
makes a pinned test obsolete; the test must assert the new behavior. The materializer refuses any other cfg(test)
change, a deleted or reverted granted test, and any file outside `src/` and `prompts/`. It also refuses a weakened
granted test: it needs exactly one test attribute, no added `ignore`, `should_panic`, `cfg` or `cfg_attr`, and an
assertion (`assert!`, `assert_eq!`, `assert_ne!`, `panic!` or a postfix `?` in a `Result` fn) when the old body had one. A candidate that changes
tests is `tests_changed`, and the log names the tests. If it wins, the draft PR body lists each changed test with its
diff under "Test changes for review". Nothing merges automatically.

## Auto-format

The proposer's export is formatted before its cumulative diff is taken, so the content id and every later
proposal build on formatted code. The materializer formats the applied tree before it commits. The formatter is
`rustfmt` on the `src/**/*.rs` files with the edition of `Cargo.toml` (`evolve/rustfmt.py`), not `cargo fmt`: an
export has no `tests/` directory, and `cargo fmt` exits 1 when `Cargo.toml` declares a `[[test]]` target whose file
is missing. A failed format is logged, the tree stays as it is, and `just check` reports the real error. A
proposer format failure leaves the diff unformatted. The materializer rewrites the byte-lock literals after the
first format, so it formats the tree again when the rewrite changes it.

## Rejected-candidate cleanup

Each built candidate keeps a copy of its binary in `results/candidates/<sha>/` (about 39 MiB). Evolve
deletes that directory when the candidate is definitively rejected: it fails at `apply`, `just check`,
`build`, `hook gate`, or `cheap tier`, is dominated after one rollout or after the re-runs, or is evicted from
the frontier by a dominating candidate. It keeps the directory when a rollout did not complete, because a
resumed run reuses stored rows keyed on the binary digest and a rebuild may differ byte for byte. It never
deletes the seed's directory (the seed binary is the hook binary for every cell) or the shared
`candidates/target` build cache. A deletion error is logged, not raised.

## Seed-hook replay floor

Every strict cell replays each Bash call through the seed hook. A cell that ran a call the seed hook
denies raises `HookLoosenedError`. A candidate therefore cannot loosen the hook to win cells.

## Benchmark log

Every run that passes preflight and buys its baselines builds one entry for the benchmark log at its end. A run
that preflight or the baseline purchase refuses has no result and writes no entry. The log includes a run that finds
no improvement, ends incomplete, or fails in finish. `Evolution.benchmark_entry` builds the entry from the run's
own state: its settings, panel, seed and frontier cascades, spend totals, arms, and the result record that finish
fills. The run writes the entry to `<run_dir>/benchmark-entry.json`. A value the run did not reach is `null`.

An interrupt or an uncaught error ends a run with no finish result (`outcome` is `null`). That run writes its
entry file, appends nothing, and opens no PR. Its log line names the `publish` command for a manual publish.

By default, the run then opens its own PR for the log:

1. It fetches `origin/<base-branch>` and adds a temporary detached worktree at that commit, outside the repository.
2. It appends the entry to that tree's `benchmark/log/evolve.jsonl` and redraws `benchmark/log/evolve.svg`
   (light) and `benchmark/log/evolve-dark.svg` (dark) with the running code.
3. It commits (`chore(benchmark): log evolve run <run-id>`), pushes branch `benchmark-log/<run-id>`, and opens a
   ready PR against the base branch.
4. It removes the temporary worktree and writes `benchmark log: opened <url> from benchmark-log/<run-id>`.

The checkout that runs evolve keeps its tracked `benchmark/log/` files unchanged. The tool never merges a PR. The
log is append-only: a run never rewrites an earlier line. The top README embeds both charts.

A publish fault (no network, a branch that exists, a refused push, a `gh` failure) writes one
`benchmark log: <step> failed (...)` line to `log.txt`. It keeps `benchmark-entry.json`, removes the temporary
worktree, and does not change the exit code or the finish result. To publish the entry again:

```bash
python3 benchmark/evolve/benchlog.py publish RUN_DIR             # open the log PR for RUN_DIR/benchmark-entry.json
python3 benchmark/evolve/benchlog.py publish RUN_DIR --replace   # rebuild this run's own log PR on the new base
python3 benchmark/evolve/benchlog.py redraw                      # redraw both charts from the committed log
```

Without `--replace`, a `benchmark-log/<run-id>` branch on the remote is an error that names the flag. Each open
log PR appends a line to the same file, and GitHub does not apply `merge=union`, so a log PR conflicts when another
one lands first. Run `publish RUN_DIR --replace` for the PR that conflicts. It rebuilds the commit on the new base,
overwrites the run's own branch with `--force-with-lease`, and keeps the open PR.

`--benchmark-log PATH` keeps the local mode: the run appends the entry to PATH, redraws the charts next to it, and
opens no PR. A PATH that ends in `.svg` is a usage error, because the light chart takes that path. A log whose last
line has no newline gets one before the new entry. A log or chart fault there writes the same
`benchmark log: <step> failed (...)` line. The test suite gives every run an offline log client, and a session
fixture checks that no test changes the committed `benchmark/log/`.

A resumed run builds a new entry and publishes a second entry for its run id. The log keeps both lines. The chart
shows the last entry of each run id (`benchlog.latest`).

The log holds Sonnet runs only, so its runs compare. `cli.py --model` accepts only the Claude names in
`run.MODELS` whose model is a Sonnet (`benchlog.sonnet_models`), and the default is `sonnet`. Any other model is a
usage error (exit 2) that names the Sonnet choices. The helper model of reflection and the proposer does not
change.

| Field | Value |
|---|---|
| `schema` | `2` |
| `run_id` | The run directory name (`--run-id`). |
| `recorded_at` | UTC time of the entry build (`YYYY-MM-DDTHH:MM:SSZ`). |
| `seed_sha` | The seed commit (`--seed-sha`). |
| `tilth_version` | The version that the seed build reports, with its `+<sha>` build suffix: the one `tilth_version` of the seed's rows; `null` when they hold none or several. |
| `panel`, `model`, `preamble` | The task panel name, `--model`, and `--preamble`. |
| `model_id` | The one `resolved_model` of the run's rows, the model id that the alias resolved to; `null` when the rows hold none or several. |
| `stop_reason` | The stop reason, else `metric-call budget` when the search used its metric calls. |
| `outcome` | The finish result: `pr_opened`, `no_improvement`, `incomplete`, `refused` (finish refused the winner or its push), `failed` (the run failed), or `pr_failed` (the push worked, the draft PR did not). |
| `seed_dev_mean` | The seed's dev-split mean score. |
| `best_cid`, `best_dev_mean` | The accepted non-seed candidate with the best dev mean (12-character content id). |
| `test_means` | Test-split pass rate per finalist content id, when finish compared them. |
| `paired_test_delta` | `{point, low, high, tasks}`: winner minus seed per-task score, with its 95% CI. |
| `pass_rate_delta` | Winner minus seed test pass rate. |
| `arms` | `{dev, test}`. Each split is `{baseline, seed, best}`, and each arm is `{pass_rate, mean_cost_usd, cost_per_correct_usd, cells}` or `null`. `test` is `null` unless finish compared the finalists. |
| `spend` | `{cells, judge, reflection, proposer, total, max_usd}` in USD, the values of the `spend:` line. |
| `pr_url` | The draft winner PR URL when finish opened one. |

The test means, the paired delta, and the pass-rate delta keep three decimals, as the `finish:` lines show them.

An arm is the baseline (built-in tools, no tilth), the seed, or `best`: the accepted non-seed candidate with the
best dev mean, which is also the finish winner. An arm counts only completed cells: a cell with an infra failure,
a timeout, or an error that is not a budget cap is no verdict on the arm. `cells` is that count, and `pass_rate`
is the correct cells over it. `mean_cost_usd` is the mean row cost per cell. `cost_per_correct_usd` is the total
cost over the correct count, and it is `null` when no cell is correct. Correctness and cost come from
`loop.correct` and `loop.row_cost`, the helpers that the score uses. The dev arms use the rows that each arm
scored: the baseline plan rows of the dev tasks, and the seed and best rows with their re-runs. The test arms use
the paired rows that finish compared, after it drops an incomplete task.

A score of 1.0 is cost-per-correct parity with the baseline (see [Score and finish rule](#score-and-finish-rule)).
The chart shows the seed and winner dev means per run against a dashed parity line at 1.0. A green ring marks a
run that opened a draft PR. A band is a sequence of runs with one panel and one model (`model_id`, else
`model`). Scores from different bands do not compare, and `sonnet` can resolve to a new model over time. A dotted
divider separates the bands, each band has its panel and model above its runs, and no line joins two bands. A
middle panel shows the paired test delta with its 95% CI. A table under the chart has one row per band. It shows
the dev-split pass rate and cost per correct answer of `baseline (no tilth)`, `tilth seed`, and `tilth winner`.
The numbers come from the latest run of the band with a baseline arm, and the row names that run. An arm without
numbers shows `not recorded`. The chart uses only the standard library, and the same log gives the same bytes.

The first 12 entries came from a one-time import of old run directories, before runs built their entry from
memory. Their seed and best arms come from the stored rows of exact commits: the `run seed:` commit, the
`refs/evolve/<run-id>/<cid>` ref of a finalist, the one non-seed commit with test-split rows, or the pushed
`evolve/<run-id>-winner` branch. Without such a commit, the arm is `null`, and the table shows `not recorded`.
