# Local gate gotchas

Use the current CI workflow for local gate commands.
The August 2026 failure baseline below no longer defines the required checks.[^1]
Cucumber BDD language coverage verifies public behavior; unit tests retain private parser invariants.[^14][^15]

## Current gates

The CI check job runs these commands:[^1]

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
python3 -m unittest discover -s tests/mcp_v2 -t tests/mcp_v2
python3 scripts/tilth-bash-guard --self-test
```

The markdown job checks `prompts/` and `AGENTS.md`.
It also verifies that the regeneration script leaves `AGENTS.md` unchanged.[^1]

CI runs each job only when a change touches its inputs, which `scripts/ci-changes.sh` lists.[^26]
The filter is a job condition, not a workflow `paths` filter, because `check` is a required status check.
GitHub leaves a required check pending when its workflow does not start, but counts a job that its own `if` skips as passed.[^27]
A test that reads a new path outside its area needs that path in the script.
Benchmark tests that read files outside `benchmark/` carry the `repo_files` marker, so a `src/` change runs those tests instead of the whole suite.
The whole suite takes 10 to 17 minutes in CI; the marker selects 29 of its 2,771 tests.[^26]

[^26]: `scripts/ci-changes.sh`; `tests/scripts/test_ci_changes.py`; `.github/workflows/ci.yml`. CI job times from five successful runs on 2026-12-26: `benchmark-tests` 604 to 1,028 seconds, `check` 107 to 155 seconds.
[^27]: https://docs.github.com/en/pull-requests/collaborating-with-pull-requests/collaborating-on-repositories-with-code-quality-features/troubleshooting-required-status-checks

Keep research worktrees outside the checkout under test.
A nested upstream worktree under `.context/` appears in repository-wide search results despite the directory's ignored status.
During the atomic-write fix, `detect_file_type` resolves to both the fork and the nested upstream definition.
This causes six Rust failures and seventeen Python failures/errors unrelated to atomic replacement.
Move the research worktree outside the checkout before rerunning the gates.
After that move, all 1,092 Rust tests, 47 Python tests, and 77 Bash guard checks pass.[^4]

[^4]: P0 verification on 2026-09-12, fork base `4895b4d9f67e9fe70832e1e53745fbe4749bb810`. The actual MCP response names `src/lang/mod.rs` and `.context/upstream-core-review/crates/tilth-core/src/lang/mod.rs`. The same production diff passes after `git worktree move` relocates the research checkout outside the tested tree.

## MCP acceptance harness constraints

The Python harness is a batch client, not an interactive MCP client.
It sends all requests before it collects responses.[^5]
A scenario cannot consume a returned read tag and then construct its write request through this helper.
Starting another process also creates another snapshot store.[^6]
Read-to-write acceptance scenarios therefore need one live process and response-dependent requests.
This is a harness requirement, not a reason to select one Gherkin runner.

The binary existence check does not establish build freshness.[^5]
A local behavior run can exercise an older binary after source changes.
The helper also ignores stdout lines that fail JSON parsing.
Successful response assertions alone therefore do not establish clean protocol output.[^5]

Use isolated fixture repositories when testing repository changes.
Some worktree-named tests only inspect the current repository's coverage field.
They do not perform the branch, revert, rename, delete, or untracked-file actions named by those tests.[^7]
This finding concerns those tests, not the repository's total coverage.

[^5]: `tests/mcp_v2/harness.py:6-7,24-26,55-80`, inspected at `7005d6ab912843456dec498266fc3644fbcd4ea4` on 2026-09-29.
[^6]: `src/mcp/mod.rs:175-178,228-231`; `src/session.rs:125-129,145-156`; `src/mcp/tools/write.rs:306-326`.
[^7]: `tests/mcp_v2/test_ac08_worktree.py:63-73,86-90`, inspected on 2026-09-29.

## MCP release recovery check

The release build must unwind so the existing tool worker can catch a panic and the MCP process can answer the next request. A debug test alone cannot detect a release profile that aborts.

```sh
RUSTFLAGS='--cfg tilth_mcp_panic_probe' cargo test --release --test mcp_recovery
```

The explicit compiler flag adds the panic probe only to this build. Without the flag, the regression target still checks that a malformed UTF-8 line returns one parse error and does not end the real stdio session.

_Source: `Cargo.toml`, `src/mcp/mod.rs`, and `tests/mcp_recovery.rs` · Updated: 2026-12-28_

## Gherkin search and edit scenarios

The Rust BDD harness tests MCP search and tagged edits against isolated example files.
Run `cargo test --test bdd`; the normal Cargo test command also includes this target.[^8]
Cucumber stays in development dependencies and uses Cargo's compiled binary instead of an existence-only binary check.[^8]

Each scenario owns one live MCP process, one temporary project, and one isolated cache.
The driver consumes each response before it sends the next request.
This preserves response-minted read tags and session snapshots across the edit sequence.[^9]
The driver rejects malformed responses and imposes a 15-second request deadline.
It terminates and waits for the child before it joins the I/O thread.[^9]

The prototype checks symbol locations and source text, exact edited bytes, search refresh, independent drift, and conflicting-edit rejection.[^10]
Undefined or skipped steps fail the runner, including steps marked `allow.skipped`.[^11]
Keep this focused driver beside the Gherkin steps; it is not a replacement for the existing Python suite.

[^8]: `Cargo.toml:127-135`; `tests/bdd/README.md:1-22`; `tests/bdd/session.rs:40`.
[^9]: `tests/bdd/session.rs:25-91,103-149`.
[^10]: `tests/bdd/features/edit.feature:1-81`; `tests/bdd/main.rs:97-105,343-395`.
[^11]: `tests/bdd/main.rs:489-503`.

The BDD runner accepts Cargo positional filters as literal scenario-name substrings.
Without this custom CLI field, the documented `cargo test edit` command fails before Cucumber runs scenarios.
Explicit Cucumber `--name` and `--tags` filters retain priority over the positional filter.[^12]

[^12]: `tests/bdd/main.rs:482-503`; `tests/bdd/README.md:10-21`; `CONTRIBUTING.md:13`. Verified on 2026-09-29.

## Cucumber BDD language coverage

Cucumber BDD language coverage follows the existing registry: 19 languages and 39 filename forms.
The matrix contains 29 extension forms and 10 exact filenames.
Seventeen languages provide grammars for 35 forms.
Docker and Make supply the remaining four filename forms without structural grammars.[^13]

Grammar-backed rows require a structural symbol result with an exact name, path, canonical line, and source body.
Docker and Make rows use valid native syntax and require literal-match evidence instead.
Every row reads, applies a tagged edit, checks complete file bytes, and searches the changed source.
Expected values come from test fixtures, not production registry or parser output.[^14]

Move a unit case into BDD only when its public assertions have exact replacements.
Keep private invariants in units, including registry completeness, ranking weights, byte identity, cache keys, and depth limits.
MCP search deduplicates overlapping definition candidates before it returns a unique result.
Retain raw-definition count assertions in units; one public result cannot prove one parser match.[^15]
A successful response alone does not prove matching, ownership, ambiguity, or source-span correctness.
A demonstrated defect requires a failing regression before the smallest production fix.
Do not add parsers or supported aliases as part of test migration.
Use the [language policy registry](language-policy-registry.md) for behavior-preserving LangSpec refactors.

Upstream language matching regressions belong in `upstream.feature`.
Compare exact caller paths, lines, and owners on cold and warm requests.
Compare exact dependency paths and existing reverse call-site edges.
Keep private lexer-token assertions because Bloom false positives can hide omitted identifiers.
Check LF, CRLF, and CR comments without admitting comment tokens.[^16]
C++ qualified queries retain bare canonical names and select the immediate explicit owner before an enclosing namespace.
Use exact declaration byte identity to distinguish same-line classes and methods.
Use canonical-line matching only when byte identity is absent.[^17]
JavaScript source-extension fallback does not add import-only reverse scanning; that scan remains limited to scoped-import languages.[^18]

[^16]: `tests/bdd/features/upstream.feature:6-55,214-249`; `tests/bdd/main.rs:313-406`; `src/index/bloom.rs:421-452`.
[^17]: `src/search/grok.rs:274-385`; `tests/bdd/features/upstream.feature:97-212`; `src/types.rs:124-125`.
[^18]: `src/lang/javascript.rs:79-110`; `src/search/deps.rs:300-307,530-631`.

[^13]: `src/types.rs:20-44`; `src/lang/mod.rs:33-109`; per-language `SPEC` records.
[^14]: `tests/bdd/features/languages.feature:1-69`; `tests/bdd/fixture_catalog.rs:1-151`; PR #283 approved migration scope.

[^15]: `src/mcp/tools/search_v2.rs:506-519`; assertion-preserving migration review for PR #283.

## Fingerprint language ties after benchmark additions

The fingerprint CI test can fail when benchmark files tie the checkout's sampled language counts.
At PR #280 revision `50300a2`, the depth-two sample contains 84 Rust files and 84 Python files.
The fingerprint chooses a maximum from a `HashMap`, so either language can win that tie.
The live-checkout test requires Rust and fails three of five isolated reruns.[^19]

Use a temporary Rust project for the language assertion instead of the changing repository.
The replacement test keeps the manifest, project-name, nonempty-output, and token-budget checks.
It passes 20 consecutive runs without changing runtime language selection.[^20]

[^19]: [Failed PR #280 CI run](https://github.com/paulnsorensen/tilth/actions/runs/36541092921/job/109316414746); `src/overview.rs:35-46,259-354,819-838` at `50300a271a897e88426f5841b948d78639a90e52`. Local reproduction on 2026-09-29 uses five isolated executions of `cargo test -q --lib overview::tests::test_fingerprint_on_tilth -- --exact --nocapture`.
[^20]: [PR #280 fingerprint fixture correction](https://github.com/paulnsorensen/tilth/pull/280); `src/overview.rs::tests::test_fingerprint_detects_rust_project`. Local verification on 2026-09-29: 20/20 focused executions and all three overview tests pass.

## Freshly written stubs and ETXTBSY

A test that writes an executable stub in-process and then executes it can fail with `Text file busy (os error 26)`.
The test harness runs tests on parallel threads, and each thread spawns child processes.
A child that forks while the write handle is open copies that handle and keeps it until its own exec.
An exec of the stub during that interval fails, even after the writer closed its own handle and set mode `0755`.
`O_CLOEXEC` does not prevent this, because the copy exists between fork and exec.[^24]

In `tests/launch_cli.rs`, `tilth` reports the failed exec as ``cannot start `claude` `` and exits 1.
Many tests then fail on a "launch succeeded" check, and some of those checks do not print stderr.
CI run 41989910123 failed this way at `launch_exit_codes_and_signals_propagate` with `left: Some(1)`, `right: Some(126)`.[^25]

`Sandbox::script` now writes each stub from a `/bin/sh` child process.
The test process then never holds a write handle to a stub, so a sibling fork cannot copy one.
`launch_stub_exec_survives_a_concurrent_fork` guards this: it writes and executes 200 stubs while four threads fork without a pause.
Do not change `Sandbox::script` back to `fs::write`.
A retry in the launcher does not fix the cause, because the test process creates the race and the launcher reports the exec error correctly.[^25]

[^24]: The kernel refuses `execve` while any open file description has the file open for writing. A forked child shares the parent's file description until exec closes it.
[^25]: Fix for the PR #440 CI flake on 2026-11-05, base `e6d47cd4`. Running the whole `launch_cli` binary 2,000 times, 24 at once, gives 43 failed runs before the fix and 0 after. In an A/B probe with forking sibling threads, 21 of 900 execs hit ETXTBSY with the in-process writer and 0 of 900 with the child-process writer. The guard fails 20 of 20 runs when `script` uses `fs::write`.

## macOS temporary-path cache keys

On macOS, `tempfile` paths start with `/var`, but `/var` is a symlink to `/private/var`.
The search walker and the test fixture can then key one file under two paths.
Cache lookups miss, and parse-count assertions in `documents_*` MCP tests fail.
At PR #287 head `53a76df`, `documents_reuse_real_parses_across_production_requests` and `documents_python_dependencies_reuse_trees_and_refresh_reexports` fail this way without any code change.[^21]
At main `998f311`, `tool_read_from_line_suffix` and `batch_read_shrink_floor_keeps_not_found_footer` also fail with the default `TMPDIR` and pass with the override.[^22]
Run the local gate with `TMPDIR=/private/var/tmp just check` on macOS.
Linux CI does not have this symlink and is unaffected.

The default macOS `TMPDIR` can also break substring assertions.
`tool_read_from_line_suffix` asserts `!out.contains("l1")`, and the output header contains the temporary file path.
A user temporary directory such as `/var/folders/3g/jl1b…` contains `l1`, so the test fails even though line 1 is absent.
This test passes with `TMPDIR=/tmp/tt`, but `documents_python_dependencies_reuse_trees_and_refresh_reexports` still fails there, because `/tmp` is also a symlink.
Use a canonical path such as `/private/tmp/<dir>` or `/private/var/tmp` for both causes.[^23]

Do not share one `CARGO_TARGET_DIR` between two worktrees of this crate.
Cargo can treat the second tree as fresh when the other tree built later, so new tests do not compile or run.
Compare the test count with the expected count, or `touch` the changed sources before the gate.[^23]

[^21]: PR #287 affinage cure on 2026-10-01. Both tests fail at pristine `53a76df` with the default `TMPDIR`. With `TMPDIR=/private/var/tmp`, `just check` exits 0 (1,216 Rust library tests).
[^22]: PR #293 affinage rebase on 2026-10-01. The same four tests fail at pristine `998f311` and on the rebased PR with the default `TMPDIR`. With `TMPDIR=/private/var/tmp`, `just check` exits 0 (1,258 Rust library tests).
[^23]: PR #300 affinage cure on 2026-10-02 at base `e3344dd`. The failure message shows only `3:l3` and `4:l4` under a `/var/folders/3g/jl1b…/f.txt` header. With `TMPDIR=/private/tmp/tt`, `just check` exits 0 (1,061 Rust library tests). A shared target directory first reported 1,058 tests and omitted the three new ones.

## Historical baseline

The August 2026 review of PR #144 reports a macOS batch-budget test failure.
PR #227 changes that test to remove path dependence.[^2]
Do not classify a current failure as the old baseline without a fresh comparison against `origin/main`.

The former clippy claim covers a workflow that runs without `--all-targets`.
The current workflow includes that flag.[^1]

The original PR #242 description also says the MCP Python suite is outside CI.
That description uses an older base and does not describe current `main`.[^1][^3]

[^1]: `.github/workflows/ci.yml:23-41`, verified at `89ffbcb3a18d199dcbeceda0af4236891394171f`.
[^2]: https://github.com/paulnsorensen/tilth/pull/227
[^3]: https://github.com/paulnsorensen/tilth/pull/242

_Source: PR #242 review, PR #280 CI diagnosis, MCP acceptance harness code, PR #283 language BDD scope and upstream regressions, PR #287, PR #293, and PR #300 macOS gate runs, and the PR #440 `launch_cli` ETXTBSY flake · Updated: 2026-11-05 · Supersedes: August 2026 local-gate baseline guidance._
