# tilth

Rust MCP server + CLI for AST-aware code intelligence. Tree-sitter outlines, symbol search, callers/callees. Replaces grep/cat/find for AI agents with structured, token-efficient output.

## Project structure

```
src/
  main.rs              CLI entry (clap). Dispatches to install, the `hook` shell guard, the `claude`/`codex` launchers (before clap parses argv), `preamble`, MCP, or single-query mode.
  lib.rs               Public API: classify query → read/search/glob → formatted output.
  mcp/mod.rs           MCP server (JSON-RPC on stdio). Embeds SERVER_INSTRUCTIONS via include_str! from prompts/mcp.md. Always serves the edit surface.
  classify.rs          Query type detection (file path, glob, symbol, content, fallthrough).
  lang/
    mod.rs             Shared language infrastructure: detect_file_type(), package_root().
    outline.rs         Tree-sitter outline extraction: outline_language(), walk_top_level(), get_outline_entries().
    treesitter.rs      Shared AST constants: DEFINITION_KINDS, extract_definition_name(), definition_weight(). Cached query runners: visit_query_captures(), query_captures().
    detection.rs       Generated file detection (lockfiles, .min.js) and binary detection.
  read/
    mod.rs             File reading with smart view (full vs outline based on token count).
    outline/
      code.rs          Outline string formatting for code files. Uses lang/outline for extraction.
      markdown.rs      Markdown heading-based outlines.
      structured.rs    JSON/YAML/TOML structured outlines.
      test_file.rs     Test file detection (suppresses outline noise).
    imports.rs         Import extraction for caller and sibling resolution.
  search/
    mod.rs             Search orchestration. Symbol, content, regex, callers search types.
    symbol.rs          AST-based symbol search (definitions first, then usages).
    content.rs         Literal text / regex search via ripgrep internals.
    callers.rs         Structural call-site detection (tree-sitter + memchr pre-filter).
    callees.rs         Callee extraction and resolution for expanded definitions.
    siblings.rs        Sibling symbol surfacing in search results.
    target.rs          Definition-target resolution (path:line, occurrence, candidate) and sibling collection for search continuations.
    rank.rs            Result ranking (definition weight, basename boost, context proximity).
    facets.rs          Faceted result grouping (definitions, usages, implementations).
    strip.rs           Cognitive load stripping (comments, blank lines in expanded code).
    truncate.rs        Smart truncation to fit budget constraints.
    glob.rs            File glob search.
    structural.rs      ast-grep structural pattern search over cached trees; language mapping via `spec(lang).policy.structural`.
  index/
    bloom.rs           Bloom filter cache for fast "file contains symbol?" pre-check.
  cache.rs             OutlineCache — bounded LRU (clru) of path → (revision, outline, parsed document). Shared across tools.
  session.rs           MCP session state — tracks previously expanded definitions for dedup.
  edit/
    mod.rs             Path-key normalization; re-exports the whole-file-tag edit modules below.
    tag.rs             Whole-file content tag (`[path#TAG]`) mint/verify + numbered-line rendering.
    parser.rs          Op-grammar parser: `[path#TAG]` sections into ops.
    block.rs           Resolves a `#symbol`/line block anchor to a concrete line span (wires to `lang/outline`).
    apply.rs           Applies parsed ops to file content (line-op splicing).
    recovery.rs        3-way-merge recovery when the live file drifted since the tagged read.
    snapshots.rs       Per-session file snapshots keyed by tag for edit verification.
    mismatch.rs        Tag-mismatch classification (drift vs fabricated).
  launch.rs            `tilth claude` / `tilth codex`: write the bundled preamble to the cache dir and exec the harness with it. `tilth preamble`: print the preamble or its cache path. Embeds prompts/preamble.md via include_str!.
  install.rs           `tilth install <host>` — writes MCP config for 6 hosts.
  format.rs            Output formatting helpers.
  budget.rs            Token budget enforcement.
  types.rs             Shared types (QueryType, Lang, OutlineEntry, etc.).
  error.rs             Error types with exit codes.
build.rs               Sets TILTH_VERSION: the package version plus the short git commit, so `tilth --version` names the build.
docs/                  User docs: cli.md (CLI flags), hosts.md (`tilth install` hosts and hooks), mcp.md (edit model and structural search), climb.md (the harness-climb round).
scripts/climb/         The harness-climb round behind `just climb` (entry `scripts/climb_round.py`): round steps, the tilth policy of a round, the findings schema, and the check of the dotfiles harness-climb engine. See docs/climb.md.
npm/                   Upstream's npm wrapper. The fork does not publish it; it stays for upstream syncs.
npm-nightly/           The fork's published npm wrapper (@paulnsorensen/tilth-nightly): postinstall downloads the binary, run.js proxies to it.
benchmark/             Evaluation harness (see Benchmarks section below).
benchmark/log/         Committed append-only evolve run log (evolve.jsonl) and its light/dark SVG charts.
prompts/               MCP server instruction source (mcp.md), tool descriptions (tools/*.md), and the launcher preamble (preamble.md). Embedded into the binary at compile time; mcp.md is regenerated into AGENTS.md.
AGENTS.md              User-facing copy of the MCP instructions. Generated from prompts/mcp.md via scripts/regen-agents-md.sh — do not edit directly.
harness-climb/gates/   Gate files that a round's freeze commits in its own PR; the field gate reads them from the merge commit.
```

## Languages supported

Rust, TypeScript, TSX, JavaScript, Python, Go, Java, C, C++, Ruby, PHP, C#, Swift, Kotlin, Scala, Elixir, Bash.
Dockerfile, Make detected but have no tree-sitter grammar (outline returns None).

## Build, test, install

```bash
just check                   # full CI gate via scripts/verify.py (auto-enables sccache when on PATH)
just verify cargo test edit  # one command with the same sccache setup
TEST_WORKERS_MAX=4 just check  # cap cargo -j and test threads; default: free cores at start, at least 2
just jobs=8 check            # pin them instead (or TILTH_JOBS=8); a pin ignores load
cargo build --release        # release build
cargo test                   # unit tests (in-source #[cfg(test)] modules)
python3 -m unittest discover -s tests/mcp_v2 -t tests/mcp_v2  # MCP end-to-end tests (needs target/debug/tilth)
python3 -m unittest discover -s tests/scripts -t tests/scripts  # scripts/verify.py tests
cargo clippy --all-targets -- -D warnings  # lint
cargo fmt --check            # format check
cargo install --path .       # install to ~/.cargo/bin/tilth
```

CI runs `fmt --check`, `clippy -D warnings`, `cargo test`, the `tests/mcp_v2` and `tests/scripts` unittest suites, and the bash-guard self-test, with sccache. `just check` runs the same list. A separate `benchmark-tests` job runs the benchmark pytest suite (`pip install -r benchmark/requirements-dev.txt`; locally `just check-benchmark`). Keep `GATE_COMMANDS` in `scripts/verify.py` in step with the jobs in `.github/workflows/ci.yml`.

Each CI job runs only when a push or PR changes its inputs. `scripts/ci-changes.sh` lists the inputs. When a test starts to read a file outside its own area, add that file there, or CI skips the test when only that file changes. Mark a benchmark test that reads files outside `benchmark/` with `@pytest.mark.repo_files`: CI runs only the marked tests when such a file changes, and the whole suite when `benchmark/` changes.

## Fork law

This is a **fork**. Some divergence from upstream is permanent and intentional; do not "fix" it toward upstream on a sync.

**Fork version is `0.0.0-experimental`.** The fork has its own version identity. It never tracks upstream's number. `version` in `Cargo.toml` and `npm/package.json` is `0.0.0-experimental`. `build.rs` adds the short git commit, so `tilth --version` prints `tilth 0.0.0-experimental+<sha>`. Do not tag releases. `tests/mcp_v2/test_version_identity.py` reads `Cargo.toml` and `npm/package.json` and fails when a sync brings back upstream's number in either file. It does not read the lockfiles.

**Keep-ours fork features** (take the fork side on any sync conflict):

- The fork version. On a sync, the `version` lines in `Cargo.toml`, `npm/package.json`, `Cargo.lock`, and `fuzz/Cargo.lock` resolve to `0.0.0-experimental`. Upstream's `.github/workflows/release.yml` stays deleted.
- The whole-file-tag edit model — JSON `edits` array of `{path, tag?, ops}` sections lowered onto the tag/seen-lines-gate/3-way-merge-recovery machinery (per #116) — the fork's `tilth_write` surface, not upstream's.
- cwd anchoring and the trust-absolute posture: every path-taking MCP tool takes a required `cwd` (renamed from upstream's optional `root`); relative paths anchor under `cwd` with `..` refused, absolute paths are trusted as-is. The MCP roots one-shot handshake is removed. The `root`→`cwd` rename and the trust-absolute posture are permanent fork patches — expect them to conflict on every upstream sync and always resolve to the fork side.
- Edit-only MCP. The server has no read-only mode: `tilth_write` is always registered and `prompts/mcp.md` is the only instruction file. Upstream's `prompts/mcp-base.md`, `prompts/mcp-edit.md`, and `edit_mode` branches resolve to the fork side on a sync.
- `tilth diff`, `tilth overview`, and `tilth --map` are removed with `src/diff/`, `src/overview.rs`, and `src/map.rs`. Drop upstream changes to them on a sync.
- `tilth_grok` is retired. The fork has no `tilth_grok` MCP tool, no `tilth grok` CLI command, and no `src/search/grok.rs`, `src/mcp/tools/grok.rs`, or `src/search/fuzzy_symbol.rs`. Search continuations use the trimmed resolver in `src/search/target.rs`. On a sync, drop upstream grok changes; move any resolver fix that search needs into `target.rs`.

**Never-merge upstream commits:** `399721c9` and `10bec56a` must never land on this fork. Skip them when syncing.

**Sync mechanics:** pull upstream onto a `sync/upstream-<date>` branch (never straight onto the working branch), resolve the known conflicts to the fork side per the rules above, and verify the gates before merging.

**Upstream contribution (contribute-back).** A weekly Claude Code cloud routine sends fork changes *out* to `jahala/tilth` and opens a sync-back PR when the fork falls behind. The routine — prompt, manifest, and scanner alike — lives in the **`paulnsorensen/routines`** repo under `routines/tilth-upstream/`; none of it is committed here any more. What remains here is the fork law it depends on:

- **Detection.** `bin/tilth-upstream-scan` and `routines/tilth-upstream/sources.yaml`, both in the routines repo, compute the ahead/behind/clean-apply math and emit the candidate JSON; edit them there to change *how* changes are detected and pushed up. The scanner takes this checkout as an argument (`bin/tilth-upstream-scan <path-to-tilth>`) because it now runs from a different tree than the one it measures. The routine acts only on that JSON, never on guesses.
- **Sync-back mechanics.** How upstream is pulled back down is the fork-law keep-ours rules above — see the **Fork law** / **Sync mechanics** blocks and `.hallouminate/wiki/`.
- **Roadmap.** Contribute-back state is a wiki roadmap at `.hallouminate/wiki/roadmaps/upstream-contrib/` (ground or read it to see status); the routine owns advancing it.

The fork publishes one npm package: `@paulnsorensen/tilth-nightly`. `.github/workflows/nightly.yml` builds it from `npm-nightly/` on every push to `main` and stamps the version `0.0.0-experimental.<run>.<attempt>`. Nothing publishes to crates.io, the unscoped `tilth` npm name, or `@plotplot/tilth`. A `v*` tag publishes nothing.

## Benchmarks

58 tasks across a synthetic repo and 4 real repos (Express/JS, FastAPI/Python, Gin/Go, ripgrep/Rust), spanning code navigation, multi-file edits, diff comprehension, and symbol "grok" understanding. Navigation/grok tasks run headless `claude -p` and check the answer against ground-truth strings; edit/diff tasks inject mutations and pass only when the task's `test_command` goes green.

**Setup** (one-time — clones repos at pinned commits):

```bash
python benchmark/fixtures/setup.py
```

**Run** (from project root — works inside Conductor/Claude Code sessions, `run.py` strips `CLAUDECODE` env var):

```bash
# Full suite: all tasks, baseline + tilth, 3 reps per task
python benchmark/run.py --models sonnet --reps 3 --tasks all --modes all --max-usd 150

# Specific tasks
python benchmark/run.py --models haiku --reps 3 --tasks rg_search_dispatch,rg_trait_implementors --modes tilth_forced --max-usd 5

# Models: sonnet, opus, haiku (claude CLI aliases), sonnet46, sonnet5, opus5, haiku45 (pinned IDs), gpt5, luna56, o3, gpt5mini
# Modes: baseline (built-in tools), tilth_forced (tilth MCP only; Claude runs strict by default, --no-strict-file-tools opts out)
# --allow-capture: every hook call uses `tilth hook --allow-capture`, so a command can write its own output to a file;
#   off by default in run.py, on by default in evolve (--no-allow-capture opts out)
# --preamble: tilth arms run with prompts/preamble.md as their system prompt (Claude and Codex models only);
#   evolve's --preamble also evolves that file as a text component
# Tasks: all, or comma-separated names from benchmark/tasks/*.py
# --max-usd is required whenever any cell is not already in the result store; matching completed cells are reused, not re-run
```

Hard tasks take 2-5 min each. Run in background for multi-task suites. Do NOT pipe output through `head` or similar — it breaks the pipe and causes timeouts.

**Analyze**:

```bash
python benchmark/analyze.py benchmark/results/benchmark_<timestamp>_<model>.jsonl
python benchmark/paired.py benchmark/results/benchmark_<timestamp>_<model>.jsonl

# Quick check of a results file:
jq -r '[.task, (.correct|tostring), (.total_cost_usd|tostring), (.tool_calls.tilth_search // 0 | tostring)] | join("\t")' benchmark/results/<file>.jsonl
```

Results written to `benchmark/results/benchmark_<timestamp>_<model>.jsonl`. Each line is JSON with: `task`, `mode`, `model`, `correct`, `total_cost_usd`, `run_key`, `cost_source`, `charged_usd`, `reused`, `num_turns`, `tool_calls` (map of tool name → count), `tool_sequence`, `batch_sizes` (map of batchable tool → per-call item counts), `op_kinds` (map of tilth_write op kind → count), `tilth_version`, `duration_ms`, token counts; `benchmark/README.md` lists the full set.

Key metric: **cost per correct answer** = total_spend / correct_count. This is the expected cost under retry (geometric model: `avg_cost / accuracy`).

Task definitions are in `benchmark/tasks/*.py`. Each has `name`, `prompt`, `ground_truth` (required strings), `repo`, and difficulty tier. Hard tasks for testing instruction changes: `rg_search_dispatch`, `rg_trait_implementors`, `gin_servehttp_flow`.

## MCP tool surface

Do not register an MCP tool, alias, or dispatch arm only to redirect callers.
Agents do not remember removed or renamed tools, so a retirement shim or "did you mean" hint adds code without value.
When you remove or rename a tool, delete it fully. An unregistered name gets the plain `unknown tool: <name>` error.
Keep a registry-absence test (`tests/mcp_v2/test_retired_tools.py`) so a removed tool does not return by accident.

## Launcher preamble

`prompts/preamble.md` covers only how to use tilth. Do not add general agent policy to it, such as communication, safety, or verification rules.

`tilth claude` and `tilth codex` hand the harness a bundled system prompt. `tilth preamble` prints the same text, and `tilth preamble --path` prints its cache file, so other harnesses can use it. `tilth preamble --append <FILE>` adds one empty line and the caller's file after the bundled text; `src/launch.rs` owns that join and its cache rules. The text lives in `prompts/preamble.md` and `src/launch.rs` embeds it with `include_str!`. `tests/launch_preamble.rs` allows only the `## Tools` section, requires the names of the harness's own file tools, bans personal-policy terms, and pins line 1 (`# tilth agent preamble`) and the single final newline, because callers and the join depend on them. `scripts/regen-agents-md.sh` does not read it, so `AGENTS.md` does not carry it; the script's header repeats the rule above in `AGENTS.md`.

## MCP instructions

Server instructions sent via MCP protocol live in `prompts/`:

- `prompts/mcp.md` — the one instruction file (wired in as `SERVER_INSTRUCTIONS`)
- `prompts/tools/read.md`, `prompts/tools/search.md`, `prompts/tools/write.md` — the `tilth_read`, `tilth_search`, and `tilth_write` descriptions, loaded via `include_str!` in `src/mcp/tools/definitions.rs`. Each file holds the exact served bytes with no trailing newline. `tests/mcp_v2/test_tool_descriptions_stable.py` checks that `tools/list` serves each file byte for byte. `regen-agents-md.sh` does not read them.

The server has one mode: it always registers `tilth_write` and serves tagged `tilth_read` output. `--edit` and `tilth install <host> --edit` are accepted for backwards compatibility and ignored.

`src/mcp/mod.rs` embeds the file at compile time via `include_str!`. `AGENTS.md` is the user-facing copy; regenerate it via `./scripts/regen-agents-md.sh` after any change so both surfaces stay in lockstep. The byte-lock test in `src/mcp/mod.rs` (`server_instructions_byte_lock`) flags accidental drift and must be updated alongside intentional prompt edits.

Changes to MCP instructions must be surgical — no bloat. Haiku is sensitive to:

- Instruction positioning (top-weighted — put important guidance first)
- Framing ("DO NOT" works better than "IMPORTANT:" for weaker models)
- Concrete examples (tool call patterns, not abstract descriptions)

Test hand-written instruction changes with haiku benchmarks on hard tasks (`rg_search_dispatch`, `rg_trait_implementors`, `gin_servehttp_flow`). Instruction changes that come from an evolve run (`benchmark/evolve/`) are exempt: the evolve panel score is their evidence.
