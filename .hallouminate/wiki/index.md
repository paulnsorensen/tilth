# tilth wiki — index

This wiki is what an LLM working in the `tilth` repo writes to and reads from
when it wants to remember things across sessions. It lives at
`.hallouminate/wiki/` and is indexed as the `repo:tilth:wiki` corpus, separate
from the source-code corpus (`repo:tilth:corpus`) and the per-session reports
under `.cheese/`.

## Topics

The [September benchmark source](sources/tilth-versus-wozcode-2026-09.md) links the preserved reports and updated topic pages.
The cost and batching glosses below summarize August measurements, not universal behavior.
September results document instructed batching and workload-specific cost differences.

_Source: PR #278 benchmark ingestion · Updated: 2026-09-29_


- [Benchmark cost planning](benchmark-cost-planning.md) — Sonnet model identity, paired-run budget scenarios, and unmeasured costs.
- [Benchmark GEPA loop invariants and guards](benchmark-gepa-invariants.md) — retired loop, dated record (2026-11-29); run keys and `--refreeze-baselines` drift refusal, the spend ledger and finish-reserve headroom caps, native admission and grading guards (private venv copy, JUnit/`go test -json` reports, parquet sha256 pin), the contamination scan, the panel split lock, the judge's Cohen's-kappa gate and call isolation, GEPA candidate guards, finish rules (dev-mean winner, strict test win, two-set reserve), the before-first-paid-run checklist, and open risks linked to #320, #322, #325. Decisions in [ADR: benchmark GEPA overhaul](adr/benchmark-gepa-overhaul.md); research in [subscription-auth source](sources/benchmark-subscription-auth-2026-10.md).

- [Benchmark accuracy gap diagnosis](accuracy-gap-diagnosis.md) — why tilth agents failed ripgrep-2209 and coreutils-6682: no wrong tool output; a function-scoped search hit hides the caller or callee code the bug lives in, and agents stop at a green existing suite. A 20-rep run at main (2026-11-08) finds no significant gap but cannot rule one out.
- [Benchmark powered comparison plan](powered-comparison-plan.md) — the approved ship gate: stock-prompt arms, 24 tasks × 3 reps, paired cost per cell, the power estimate behind its size, and its 2026-11-09 verdict: parity within 15% (+5.1%, CI −3.3% to +14.9%).
- [Benchmark roadmap: close tilth's gap to the built-in tools](roadmaps/tilth-vs-builtin/index.md) — the November 2026 plan that replaces evolve rounds and 8-task A/Bs: where the 0.875 score gap is, six goals, and the paid-run rules.
- [Benchmark GEPA overhaul gotchas](benchmark-gepa-gotchas.md) — retired loop, dated record (2026-11-29); the October 2026 silent failures: `bare` means `--setting-sources ""` not `--bare`, quota rejections with no `result` event, pytest-pretty and JUnit grading, five gepa 0.1.4 integration traps, and external-task data traps (gin fixture holds the gold fix, FeatureBench mask edits a FAIL_TO_PASS file).
- [Benchmark GEPA v3 evolve campaign state](benchmark-gepa-v3-evolve.md) — superseded by the tilth-vs-builtin roadmap, dated record; the October 2026 gepa-v3 campaign: the long-session panel, cost per correct at parity with baseline, the trajectory diagnosis of the API-call gap ([source](sources/gepa-v3-call-gap.md)), spend, and ideas to cut dependent turns.
- [Benchmark Gin render-context task](benchmark-gin-render-context.md) — Migration contract, protected grading, recorded controls, and comparison limits.
- [Benchmark harness gotchas (Sonnet 5 investigation)](benchmark-harness-gotchas.md) — `--safe-mode` silently strips all MCP servers including `--mcp-config` ones (invalidated a full sonnet5 run); the PR #168 guards (available_tools/mcp_servers/model_usage recording, McpUnavailableError abort); pricing.yaml drift vs native billing; the stale `~/.local/bin/tilth` binary that made byte-size, not `--version`, the only trustworthy staleness check; September Codex isolation, strict arms, and invalid attempts.
- [Benchmark research sources](sources/index.md) — Dated primary evidence for the benchmark investigation.
- [Benchmark selection and rigor](benchmark-selection-and-rigor.md) — Small external panels, Pro variant distinctions, trusted grading, and statistical limits.
- [Benchmark stock A/B trajectory diagnosis](stock-ab-trajectory-diagnosis.md) — why tilth cost 12–16% more than the stock arm in November 2026: the gap is only in chains; ambiguous search fallback, a seen-line record that resets between chain sub-tasks and misses signature-mode lines, `mode=full` drift; ranked tool levers and stream dedup rules.
- [Benchmark task inventory](benchmark-task-inventory.md) — The built-in task registry counts at a stated main SHA, the original 57-task snapshot, and grader notes.

- [Diff: git ref resolution and exit-code handling](diff-git-ref-resolution.md) — retired code, kept as history: why the root commit needs git's empty-tree hash rather than `{hash}^..{hash}`, why `^!` looks right and is not (it degrades to a working-tree diff and breaks `overlay.rs`'s `..`-splitting), git diff's 0-or-1 success convention, and the three constraints on default-branch teaching hints.
- [Diff: symbol output order is not deterministic](diff-symbol-order-nondeterminism.md) — retired code, kept as history; the bug was `match_symbols` iterates a `HashMap`, so formatted symbol line order varies between `diff()` calls; how to write tests around it and what the workaround costs.


- [Evolve benchmark log](evolve-benchmark-log.md) — retired log, dated record (2026-11-29); three November 2026 owner decisions (PR #471): evolve runs Sonnet only, the run builds its log entry from memory instead of parsing `log.txt`, and why the first 12 entries came from the removed importer.
- [Edit-anchor design: per-line hash vs whole-file tag](edit-anchor-design.md) — why tilth originally anchored edits with a per-line content hash, the FNV low-bit-mask bug, the measured ~25% per-read token tax vs oh-my-pi's O(1) whole-file tag, and the analysis behind the since-shipped switch to the whole-file-tag model.
- [FeatureBench integration](featurebench-integration.md) — The native FeatureBench Lite Level 1 runner on main, its pinned data revision, native admission, and rejected alternatives.
- [Go grouped declaration resolution](go-declaration-resolution.md) — why definition search uses each matched identifier line while keeping the enclosing declaration range, and why grok replaces the outline's first-name label for later const and var members.
- [Language policy registry](language-policy-registry.md) — LangSpec owns shared language decisions; source ranking remains separate from language detection.
- [Local gate gotchas (macOS)](local-gate-gotchas.md) — current CI commands and historical failure guidance that no longer defines the baseline.
- [MCP cost model: why tilth costs more per correct answer on Sonnet 5](mcp-cost-model-sonnet5.md) — valid three-way benchmark result (+18-21% cost per correct, no accuracy gain at a 97.5% ceiling); the cost is a ~5,350-token fixed MCP prefix cache-written per cell, not per-call output volume; why mixed tool adoption (28 tilth→native fallbacks) is the worst posture.
- [MCP cwd / workspace-root binding](mcp-cwd-root-binding.md) — why tilth uses a required per-call `cwd` param (renamed from `root` in PR #113, hook removed in #144; not the MCP `roots` capability) to resolve paths to the right git-worktree checkout; the silent worktree gotcha; 8-harness client survey.
- [MCP instructions & tool descriptions — host limits and format recipe](mcp-instructions-limits-and-format.md) — Claude Code's 2KB-per-field truncation (the root cause behind the July-2026 claude-side adoption gaps), spec semantics of `instructions`/`description`, the examples-beat-prose format recipe, the schema-property channel for parameter docs, and how tilth applies them to `prompts/mcp.md` and its tool descriptions.
- [Model-tool fumble taxonomy (Sonnet 5)](model-tool-fumble-taxonomy.md) — ranked catalogue of Sonnet 5 tool-call failure classes: missing cwd on relative paths (30 errors, biggest class), grep-style queries breaking tilth_search's grammar (29 empty results), literal tab bytes killing tilth_write JSON, upstream line:hash anchor mangling (fork immune), and the now-fixed tilth_grok Go type_declaration resolution gap (commit 9b17e8e).
- [Multi-agent workflow notes (fan-out builds)](multi-agent-workflow-notes.md) — worktree workers can't commit (gitdir points outside sandbox); adversarial opus review caught real defects on every fanned-out PR (#169/#170/#171); byte-lock tests on prompt files; `rebase --onto` needed after a stacked PR's base gets squash-merged; self-review is not independent review (benchmark overhaul, 2026-10).


- [`tilth_search` timeouts: the serial basename-fallback walk](search-timeout-basename-fallback-walk.md) — why 90 s timeouts came from `find_basename_fallback` walking `node_modules` and nested worktrees without the skip list (issue #244), with timing evidence.
- [Upstream core extraction CI assessment](upstream-core-extraction-ci.md) — measured CI evidence from upstream PR #210: more crate boundaries do not speed up CI; the extraction serves the Weeder consumer.
- [Upstream library reuse assessment](upstream-library-reuse.md) — September 2026 candidates for replacing hand-written code, including ast-grep outline; possible replacements, not approved migrations.
- [Architecture decision records](adr/index.md) — decisions on search v2, `tilth_write` ops, the preamble launcher, fork version identity, and the benchmark GEPA overhaul.
- [Roadmaps](roadmaps/index.md) — the benchmark gap roadmap and the upstream contribution roadmap.
- [`tilth_write` text-anchored and file-creation ops](write-text-and-file-ops.md) — the invariants behind `replace_text` and `create_file` (PR #177/#179): why uniqueness is counted over *overlapping* occurrences and stops at two (187s O(n·m) worst case), why same-line swaps coalesce, why a failed text anchor must not surface as tag drift, and why `create_file` commits by `hard_link` rather than rename.
- [Search and dependency discovery domain model](domain-model.md) — ubiquitous-language entities for the search-v2 roadmap (search v2 request/envelope, client profile, worktree key, dependency index, verified-only partial, graduation manifest, search continuation); all marked NEW ENTITY — none landed in code yet. Decisions live in `adr/tilth-search-v2-roadmap-001..005`.
- [Spec history](specs/index.md) — decision records for completed or retired implementation specs: fuzzy path suggestions, grok qualifier disambiguation, the post-edit parse check, search revival, API adoption, and the MCP surface overhaul; the shipped code is authoritative.
- [tilth MCP usage analytics — July 2026](usage-analytics-2026-07.md) — one month of real-session error/usage data across claude/codex/omp, the tilth_write error taxonomy (74% op-shape guessing), the cross-harness tilth_diff directory-as-file signal, and the oh-my-pi built-in comparison showing ~5–6% is the write-tool floor; evidence base + ranked fixes for the per-tool spec sessions.
- [Tool-call batching: Sonnet 5 essentially never batches unprompted](tool-batching-behavior.md) — 1-2% batch rate, zero parallel tool-use turns across 1,781 turns; singleton-call examples as the likely cause; countermeasures shipped in PR #171 (batch-first examples), #170 (JIT nudge), #169 (batch-rate metric) pending A/B validation.
- [`tilth_read` budget accounting and vacuous budget guards](read-budget-accounting.md) — `finalize_response` is the only budget gate and `record_savings` has two easily-conflated call sites; why a `<= budget` assertion is vacuous on Linux CI (50-token flat header reserve) while failing on macOS, why the obvious token-count differential is also wrong (`estimate_tokens` is subadditive), and the exact-equality assertion that works. Also the known macOS-only `batch_budget_represents_every_query` failure.
- [`tilth_read` read coalescing and construct completion](read-coalesce-and-construct-completion.md) — how `tilth_read` merges close same-file sections and grows or stops `#n-m` ranges at construct edges (PR #415); why the gap is 3, when a range keeps its request, and the planner gotchas.

## How to use this index

`index.md` is a table of contents, not a topic. Add new pages to the list
above (alphabetical), keeping a one-line gloss per entry. Anything substantive
belongs in a topic file — one topic per file.

If you read this index and don't see the topic you need, run `list_files`
against the `repo:tilth:wiki` corpus first — the index may be out of date
relative to the directory.

_Source: Repository wiki topic inventory · Updated: 2026-10-13._
