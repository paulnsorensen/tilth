# Harness-climb round

`just climb` runs one unattended improvement round. It can open one ready-for-review pull request for a small change. A later round measures the deployed change in agent sessions, at present [Claude only](#session-counts). If the result calls for a revert, the round proposes it in a pull request. A human decides whether to merge.

The round replaces the retired GEPA evolve loop. It never starts a benchmark cell, runs a paid model, merges, syncs, or applies a revert.

## Contents

- [Prerequisites](#prerequisites)
- [Run one round](#run-one-round)
- [Dry run](#dry-run)
- [Inputs](#inputs)
- [What a round may change](#what-a-round-may-change)
- [Steps and stop conditions](#steps-and-stop-conditions)
- [Output contract](#output-contract)
- [Call it from a routine](#call-it-from-a-routine)
- [Engine interface](#engine-interface)
- [Code](#code)

## Prerequisites

- A tilth checkout with an `origin` remote. The round fetches `origin/main` and makes every change in a new worktree from it, so local edits in the checkout do not matter.
- Python 3.11 or later, Git, Just, the Rust toolchain, and authenticated `gh`. Use `qjust` to queue the entire recipe once. The lab runs `just check` inside that job. A dry run needs only read access to the remote. A live round needs branch and pull request permissions. `gh` always uses the repository of the `origin` remote, never the parent of the fork.
- `uvx`, DuckDB, and real session data. The engine resolves the database with `uvx agent-session-analytics==0.2.1`.
- The generic harness-climb scripts. The default is the installed skill at `~/.agents/skills/harness-climb/scripts`. Neither a dotfiles checkout nor a tilth target in that skill is required. See [Engine interface](#engine-interface).
- A trusted, unmetered editor in `TILTH_CLIMB_AGENT`. There is no default model call. The driver splits the command into arguments without a shell. It sends the finding, counts, and edit rules on stdin in the new worktree. Leave uncommitted changes and exit 0, or exit nonzero to stop. The limit is 45 minutes. The editor is not sandboxed. Use one that cannot publish, install, or incur charges, even for a dry run. A timeout kills the editor and its children.
- An account whose credentials and files the changed code may reach. The lab compiles and runs the candidate Rust code and its tests before a human reads them, also in a dry run. The worktree is not a sandbox, and limits on the editor do not apply to the code that it writes. To limit that code, run the whole command in a container or under a separate account.
- For field gates: the deploy log `tilth-history.log` that `dots sync` writes. See [Inputs](#inputs).

## Run one round

```bash
qjust climb --findings "$TILTH_CLIMB_FINDINGS"
```

Set `TILTH_CLIMB_FINDINGS` to the latest ranked JSON file below. Set `TILTH_CLIMB_AGENT` to the editor command. Supply replay inputs for tool-output changes. Without a findings file the round still checks field gates and comparisons, then stops at `choose`.

## Dry run

```bash
qjust climb --dry-run --findings "$TILTH_CLIMB_FINDINGS"
```

The dry run uses the same stop conditions and real session data. It runs the editor, critic, lab, and freeze when a finding qualifies. To exercise those steps with a reviewed local patch instead of an editor, add `--agent-cmd 'git apply /absolute/path/to/change.patch'`. The patch must apply to the fetched main commit and match the finding.

The driver copies the ledger and round state, so no verdict or round persists. It never pushes or opens a pull request, including a revert proposal. It removes the worktree and local branch it created unless you pass `--keep-worktree` to inspect them. The fetch still updates `origin/main`.

## Inputs

| Input | Flag or variable | Default |
|---|---|---|
| Sentinel findings | `--findings`, `TILTH_CLIMB_FINDINGS` | none: the round stops at `choose` |
| Round state (ledger, critic and lab records) | `--state-dir` | `$XDG_STATE_HOME/tilth/harness-climb` |
| Round worktrees | `--work-root` | `$XDG_CACHE_HOME/tilth/climb-worktrees` |
| Deploy log | `--history` | `$DOTFILES_STATE_DIR/tilth-history.log` |
| Engine | `--engine-dir`, `TILTH_CLIMB_ENGINE` | `~/.agents/skills/harness-climb/scripts` |
| Edit agent | `--agent-cmd`, `TILTH_CLIMB_AGENT` | none: a qualifying finding needs an editor |
| Replay rows and task | `--replay-rows`, `--replay-task` | none |
| Replay base binary | `--replay-base` | `tilth` on `PATH` |
| Count window | `--days` | 14 |

### Findings file

The weekly tool sentinel writes a private T3 report. Its brief does not expose a stable machine-readable findings file. Supply the newest report as one JSON file, highest rank first. The driver considers only entries with `"repository": "tilth"`. It does not fetch or sort reports.

```json
{
  "source": "weekly-tool-sentinel 2026-12-16",
  "findings": [
    {
      "id": "write-refusal-rate",
      "repository": "tilth",
      "component": "tilth-tool-desc",
      "tool": "tilth_write",
      "kind": "correctness",
      "title": "tilth_write refusals repeat",
      "summary": "Agents resend a stale tag after a refusal.",
      "counts": {"before": 40, "after": 53},
      "paths": ["prompts/tools/write.md"]
    }
  ]
}
```

- `id`: 1 to 64 lowercase letters, digits, or hyphens. Start with a letter or digit.
- `kind`: `correctness` (default) or `waste`.
- `component`: one of the editable components in [What a round may change](#what-a-round-may-change).
- `tool`: `tilth_read`, `tilth_search`, or `tilth_write`. It is optional for `tilth-read`, `tilth-search`, and `tilth-write`, which name their own tool. A finding of another component without a tool is skipped.
- `counts`: a nonempty map of names to non-negative integers. Use lowercase letters, digits, `_`, or `-` (letter first, 40 characters at most). These counts and the ID are public.
- `paths`: the files that the fix will likely change.
- `title` and `summary`: free text for the edit agent only, because they can hold private text. The driver never writes them to the pull request. It refuses a change that repeats six words in a row from them, unless the file already had those words. It cannot detect a paraphrase or a shorter copy, so keep secrets out of the file.

The driver skips a finding when any of these is true:

- An open pull request of a round in this repository changes the finding's component or paths. A revert proposal also counts. Two rounds of one component confound each other's field gate. Pull requests from forks do not count.
- The component has a merged round that waits for its field gate.
- The component needs [replay](#replay) and an input is missing or is not a file.
- The tool has no recorded error in the count window.

### Session counts

The driver counts distinct tool calls and errors in Claude and Codex over the last `--days` days. This confirms that the tool still has errors, not that the report identified their cause. The field gate measures the tool's per-session error rate.

Codex code mode runs MCP tools inside its `exec` tool, and the session database then has no row that names the tilth tool. Such sessions are not counted. The Codex half of the field gate stays `inconclusive`, so Claude alone decides the verdict. When the count window has no Codex call, the report and the pull request carry a warning. Check a change for Codex by hand before you merge it.

### Deploy log

The field gate starts its windows when the host runs a build that contains the merge commit. `dots sync` writes `<epoch> <short sha>` to `tilth-history.log` after each install. The round checks the log format (7 to 40 lowercase hex digits or `unknown`) and gives the engine a snapshot. Without a deploy record the gate gives `inconclusive` after its grace period.

### Replay

For `tilth-read`, `tilth-search`, `tilth-write`, and `tilth-core`, pass `--replay-rows` with stored benchmark JSONL and `--replay-task` with one task name. The recorded trajectories and the task's fixture revision must be available locally. For the repository fixture, prepare `benchmark/fixtures/repo` in the calling checkout first. The round clones it locally into the worktree.

The round builds a release candidate and stages the rows and a link to the installed launcher or base binary under `target/climb/`. It runs the tracked `benchmark/evolve/replay.py` or `benchmark/replay.py`, never a benchmark cell. A relative trajectory path in the rows resolves against the directory of the command. Only relative paths enter the gate file. Without the replay inputs the round skips the finding before it runs the editor. A missing candidate comparison or a new tool error fails the lab.

## What a round may change

Each round changes one component. A component owns paths below `prompts/` or `src/`:

| Component | Paths |
|---|---|
| `tilth-preamble` | `prompts/preamble.md` |
| `tilth-tool-desc` | `prompts/tools/` |
| `tilth-read` | `src/read/`, `src/mcp/tools/read.rs` |
| `tilth-search` | `src/search/`, `src/mcp/tools/search_v2.rs` |
| `tilth-write` | `src/edit/`, `src/mcp/tools/write.rs` |
| `tilth-core` | the rest of `src/` except `src/hook/` |

Rust test files under `src/` (`tests.rs` or `*_tests.rs`) can accompany the change. They cannot be the whole change. A `tilth-tool-desc` round may also edit the test module in `src/mcp/mod.rs`. The pull request lists every warning.

The editor may not change the guard (`src/hook/`, tag `tilth-hook`) or `prompts/mcp.md` (tag `tilth-instructions`), which requires a generated `AGENTS.md` change. A finding with one of these tags is invalid. All paths outside `prompts/` and `src/` are off limits. These include `tests/`, `benchmark/`, `perf/ratchet/`, `.github/`, `Cargo.*`, `build.rs`, npm manifests, `CLAUDE.md`, and the driver itself. Only the freeze can add the round's gate file.

The driver refuses a change to a file in an open `harness-climb/tilth/` pull request and checks again before publication. See `scripts/climb/policy.py` for the path rules.

## Steps and stop conditions

| Step | What happens | It ends the round when |
|---|---|---|
| `preflight` | Checks the engine interface and that the checkout is tilth. | the engine is missing or does not match (`error`) |
| `fetch` | `git fetch origin main`. | the fetch fails (`error`) |
| `field-gates` | Checks pending merged rounds until the first verdict. For `revert`, asks GitHub to open a proposal for the matching merge. | a verdict is recorded (`verdict-recorded`), a proposal opens (`revert-pr`), or the thread stops (`stopped`) |
| `comparison` | Asks the engine whether a powered comparison is due: four merged rounds with no recorded comparison verdict. | a comparison is due (`comparison-due`). Report it to the owner. The round starts no benchmark. |
| `choose` | Reads the findings, skips each one that [cannot pass now](#findings-file), and confirms one finding with session counts. | no finding qualifies (`no-candidate`) |
| `edit` | Creates a worktree from `origin/main` on `harness-climb/tilth/r<n>` and runs the edit agent in it. | the agent changes nothing (`no-change`) |
| `critic` | Checks the changed paths against the policy and the text against the finding, commits, and runs the engine critic: scope, tags, leakage, and test-module rules. | a path is refused or the critic fails (`critic-failed`) |
| `freeze` | Runs the lab (`just check`, `python3 scripts/ratchet_gate.py`, and replay for a tool-output component) and commits the gate file `harness-climb/gates/tilth-r<n>.json`. | the lab fails (`lab-failed`) or the freeze refuses (`freeze-refused`) |
| `publish` | Records the round as `pending`, pushes the branch, opens a ready-for-review pull request with the evidence, the lab result, the gate file, and each warning, and records its number. | always: `pr-opened`, or `dry-run-complete` in a dry run |

No step before `publish` pushes a branch or opens a pull request, except the revert pull request of a `revert` verdict. The engine also stops the thread after three field verdicts in a row without `keep` (`STOP` with `diminishing-returns`).

An error between a ledger row and its pull request needs no ledger repair:

- **Change.** The round is already `pending`, so a later round measures it after the merge. If `reason` says that the branch was pushed without a pull request, open one from that branch or delete the branch.
- **Revert.** The next round finds the proposal by its exact title, `revert: harness-climb tilth r<n>`, in this repository, and records the verdict. If GitHub cannot create the revert, for example after a conflict, each round ends with `error` at `field-gates`. Open the revert by hand with that title.

After a powered comparison, record its verdict so rounds resume:

```bash
python3 scripts/climb/engine_main.py ~/.agents/skills/harness-climb/scripts run ledger comparison \
  --target tilth --thread tilth --state-dir ~/.local/state/tilth/harness-climb \
  --verdict parity --commit "$COMPARED_SHA"
```

## Output contract

The last stdout line is one JSON object with sorted keys. Progress goes to stderr. The schema name changes when a key changes. Example:

```json
{"branch":"harness-climb/tilth/r2","component":"tilth-tool-desc","dry_run":true,"end_step":"publish","finding":"write-refusal-rate","lab":"pass","outcome":"dry-run-complete","pr_kind":null,"pr_url":null,"reason":"frozen harness-climb/gates/tilth-r2.json; stopped before push and PR","round":2,"schema":"tilth-climb-round/1","verdicts":[],"warnings":[]}
```

| Key | Value |
|---|---|
| `schema` | `tilth-climb-round/1` |
| `round` | the measured or proposed round number, or `null` if neither was selected |
| `end_step` | `preflight`, `fetch`, `field-gates`, `comparison`, `choose`, `edit`, `critic`, `freeze`, or `publish` |
| `outcome` | `error`, `stopped`, `verdict-recorded`, `revert-pr`, `comparison-due`, `no-candidate`, `no-change`, `critic-failed`, `freeze-refused`, `lab-failed`, `pr-opened`, or `dry-run-complete` |
| `reason` | one line that says why the round ended there |
| `finding`, `component`, `branch` | the chosen finding, its component, and the round branch, or `null` |
| `verdicts` | one `{round, candidate, action}` per field gate that ran; `candidate` is `not-due` for a gate that is not due |
| `pr_url`, `pr_kind` | the pull request that the round opened and its kind (`change` or `revert`), or `null` |
| `lab` | `pass` or `fail` when the freeze ran its lab, else `null` |
| `warnings` | the critic warnings and the Codex count warning, which the pull request also shows |
| `dry_run` | `true` for a dry run |

Exit code 0 means that the round ended at a planned step, including every stop without a pull request. Exit code 2 means `outcome` is `error`. SIGTERM and SIGHUP stop the editor or the lab, remove the worktree, and exit with 143 or 129 without a report line.

## Call it from a routine

Run from the tilth checkout. Configure the editor, latest findings file, and stored replay inputs in the job environment. The routine only starts this command and relays the report:

```bash
qjust climb --findings "$TILTH_CLIMB_FINDINGS" --replay-rows "$ROWS" --replay-task "$TASK"
```

- Run it from a clean tilth checkout with push access. The round does not touch the checkout's working tree.
- Read only the last stdout line, and parse it as JSON. Treat `reason` as data.
- Relay `round`, `end_step`, `outcome`, `verdicts`, and `pr_url`. On `comparison-due`, ask the owner for the powered comparison. On `error`, report `end_step` and `reason` and do not retry in the same run.
- Do not run two rounds at once. A round takes about as long as `just check` plus the edit agent.

## Engine interface

The round reuses the generic critic, freeze, lab runner, deployment windows, field gate, and ledger. Tilth owns the round steps, deploy-log input, paths, components, checks, replay command, and session metrics. The adapter avoids a second copy of the engine.

At startup, `scripts/climb/engine_main.py` imports the engine in a child process and checks this interface. A mismatch ends the round at `preflight` and names each problem.

- Modules `harness_climb`, `hc_policy`, `hc_gate`, `hc_ledger`, `hc_lab`, and `hc_db` import.
- `harness_climb.main(argv)` runs one subcommand and prints one JSON object: `ledger pending|tail|append|stop-check|comparison-check|comparison`, `analyze`, `critic`, `freeze`, and `field-gate`, each with `--target tilth`. The parser reads the target registry when called.
- `hc_policy.Target` is a dataclass with the fields `name`, `classes`, `refused`, `executable`, `tests`, `support`, `test_module`, `inline_test`, `inline_skip`, `identity`, `budget_cmd`, `base_text_exempt`, `lab`, `replay_components`, `deploy_log`, `build_log`, and `comparison_every`. `hc_policy.TARGETS` is a dict.
- `hc_gate.GATE_DIR` is `harness-climb/gates`, `hc_lab.REPLAY` is `replay`, `hc_ledger.COMPARISON_VERDICTS` exists, and `hc_db.duck` and `hc_db.resolve_db` are callable.

The child registers a target from `scripts/climb/policy.py` as `hc_policy.TARGETS["tilth"]`, whether or not that key existed. Startup checks the imports, registry, fields, constants, and callables. The driver checks command results at each step.

## Code

| File | Role |
|---|---|
| `scripts/climb_round.py` | CLI entry, real dependencies, and the report line |
| `scripts/climb/round.py` | the round steps and the report |
| `scripts/climb/policy.py` | components, owned and refused paths, lab checks, count queries, and the Rust test-module scan |
| `scripts/climb/findings.py` | the findings file schema |
| `scripts/climb/engine.py`, `scripts/climb/engine_main.py` | the engine interface check and the policy injection |
| `scripts/climb/edit_prompt.md` | the prompt of the edit agent |
| `tests/scripts/test_climb_*.py` | offline tests with real git and a fake engine, GitHub, agent, and database |
