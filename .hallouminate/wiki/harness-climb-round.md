# Harness-climb round in tilth

The tilth improvement round (`just climb`, docs/climb.md) lives in this repository and replaces the retired GEPA evolve loop. PR #480 removes the evolve code; until it merges, `benchmark/evolve/` still exists and supplies the replay command. The round steps and every tilth rule are tilth code in `scripts/climb/`. Only the generic harness-climb engine (critic, freeze, field gate, ledger) comes from the dotfiles skill, through an interface that `scripts/climb/engine_main.py` checks at startup.[^1]

## Decisions (2026-12-20)

- **Split.** Tilth owns the round steps, components, refused paths, lab checks, replay command, count queries, findings schema, and the Rust test-module scan (ported from dotfiles `hc_rust.py`). Before each engine command, a child process replaces `hc_policy.TARGETS["tilth"]` with a Target built from `scripts/climb/policy.py`. Vendoring the engine (about 4,100 lines) was rejected as the larger path.[^1]
- **Findings input.** The weekly tool sentinel keeps findings in a private T3 report. The morning brief relays only fixed outcome codes. Neither provides a stable findings file, so the caller supplies the latest ranked findings as JSON (`--findings`).[^2]
- **State.** Round state lives in `$XDG_STATE_HOME/tilth/harness-climb`, not in the dotfiles clone. No tilth state existed before this round.
- **Privacy.** Finding titles and summaries go to the edit agent only. The driver refuses a change that repeats six words in a row from them. The round worktree directory is named `tilth`, because the engine leakage check treats the repository directory name as its own word.
- **One open round for each component.** `choose` skips a component with an open climb PR or a merged round in soak. The engine calls two rounds of one component in the same window confounded, and the freeze refuses the second one only after the editor and critic ran.[^3]
- **Ledger before GitHub.** `publish` appends the `pending` row before the push, then appends the PR number. Before it asks for a revert, a round searches for the proposal by its exact title. A failure between the two systems then repairs itself.
- **Accepted risk.** The lab runs candidate Rust code with the account of the job, also in a dry run. There is no sandbox. To limit it, run the whole command in a container or under a separate account.

## Gotchas

- Codex sessions are not counted. Codex code mode runs MCP tools inside `exec`, so the session database has no Codex row with a tilth tool name (checked 2026-12-28: 0 rows, and 35,887 `exec` rows). The Codex half of a field gate stays `inconclusive`, and Claude alone decides the verdict. Per-call results inside `exec` are not recorded, so a query cannot correct this.
- `gh` prefers a remote named `upstream` when a clone has no default repository. In this fork that is `jahala/tilth`. The driver sets `GH_REPO` from `origin`.
- Anyone can open a fork PR from a branch named `harness-climb/tilth/...`. The driver ignores fork PRs, because their file names would enter the prompt of an editor without a sandbox.
- Configure a trusted, unmetered editor with `TILTH_CLIMB_AGENT` or `--agent-cmd`. There is no default paid model call. Even a dry run executes this command in the new worktree.
- A dry run copies round state. The ledger, critic, and freeze write only to the copy. The privacy check still compares new text and metric SQL with real session history. Reusing a previous prompt verbatim can stop the round.

[^1]: scripts/climb/engine_main.py, docs/climb.md "Engine interface".
[^3]: dotfiles `skills/harness-climb/scripts/hc_field_gate.py` (`_deploy_verdict`) and `hc_freeze.py` (`in_flight`).
[^2]: routines repo `t3/operations/briefs.mjs` (sentinel brief) and `t3/local/morning-reports.mjs` (fixed outcome codes).
