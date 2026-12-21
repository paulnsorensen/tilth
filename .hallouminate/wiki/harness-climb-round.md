# Harness-climb round in tilth

The tilth improvement round (`just climb`, docs/climb.md) lives in this repository and replaces the GEPA evolve loop. The round steps and every tilth rule are tilth code in `scripts/climb/`. Only the generic harness-climb engine (critic, freeze, field gate, ledger) comes from the dotfiles skill, through an interface that `scripts/climb/engine_main.py` checks at startup.[^1]

## Decisions (2026-12-20)

- **Split.** Tilth owns the round steps, components, refused paths, lab checks, replay command, count queries, findings schema, and the Rust test-module scan (ported from dotfiles `hc_rust.py`). Before each engine command, a child process replaces `hc_policy.TARGETS["tilth"]` with a Target built from `scripts/climb/policy.py`. Vendoring the engine (about 4,100 lines) was rejected as the larger path.[^1]
- **Findings input.** The weekly tool sentinel keeps findings in a private T3 report. The morning brief relays only fixed outcome codes. Neither provides a stable findings file, so the caller supplies the latest ranked findings as JSON (`--findings`).[^2]
- **State.** Round state lives in `$XDG_STATE_HOME/tilth/harness-climb`, not in the dotfiles clone. No tilth state existed before this round.
- **Privacy.** Finding titles and summaries go to the edit agent only, never into the pull request. The round worktree directory is named `tilth`, because the engine leakage check treats the repository directory name as its own word.

## Gotchas

- Configure a trusted, unmetered editor with `TILTH_CLIMB_AGENT` or `--agent-cmd`. There is no default paid model call. Even a dry run executes this command in the new worktree.
- A dry run copies round state. The ledger, critic, and freeze write only to the copy. The privacy check still compares new text and metric SQL with real session history. Reusing a previous prompt verbatim can stop the round.

[^1]: scripts/climb/engine_main.py, docs/climb.md "Engine interface".
[^2]: routines repo `t3/operations/briefs.mjs` (sentinel brief) and `t3/local/morning-reports.mjs` (fixed outcome codes).
