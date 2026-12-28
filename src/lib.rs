// The tilth_write tool schema is one deeply-nested `serde_json::json!` literal;
// its per-op `oneOf` branches exceed the default 128-frame macro recursion limit.
#![recursion_limit = "256"]
// `clippy::pedantic` and its allow list are configured in `[lints.clippy]` in Cargo.toml, so they
// reach every target rather than just this crate root. See the note there.
pub(crate) mod budget;
pub mod cache;
pub(crate) mod classify;
pub(crate) mod edit;
pub mod error;
pub(crate) mod format;
pub mod hook;
pub mod index;
pub mod install;
pub(crate) mod lang;
pub mod launch;
pub mod mcp;
pub(crate) mod read;
pub(crate) mod search;
pub(crate) mod session;
pub(crate) mod telemetry;
pub(crate) mod timeout;
pub(crate) mod types;
pub(crate) mod util;

/// Re-exports for the fuzz harness. Not stable; do not depend on this.
/// Items here are only `pub` so `fuzz/fuzz_targets/*.rs` can reach them
/// without us widening the rest of the crate's pub(crate) surface.
#[doc(hidden)]
pub mod __fuzz {
    use std::collections::HashSet;
    use std::path::Path;

    pub use crate::read::outline::code::outline;
    pub use crate::types::Lang;

    /// Wrapper: `strip_noise` is `pub(crate)`, so we re-export via a function
    /// rather than `pub use` (which Rust forbids for less-visible items).
    #[must_use]
    pub fn strip_noise(content: &str, path: &Path, def_range: Option<(u32, u32)>) -> HashSet<u32> {
        crate::search::strip::strip_noise(content, path, def_range)
    }
}

use std::path::Path;

use cache::OutlineCache;
use classify::classify;
use error::TilthError;
use types::QueryType;

/// Holds expanded search dependencies, allocated once.
/// Avoids scattered `Option<T>` + `unwrap()` throughout dispatch.
struct ExpandedCtx {
    session: session::Session,
    bloom: index::bloom::BloomFilterCache,
    expand: usize,
    /// Raises the search match cap (10 → 100). Driven by the explicit `--full`
    /// flag, NOT by `full = !is_tty`. Piped invocation must preserve the
    /// concise outline — see the `piped_invocation_does_not_auto_expand`
    /// pin in `main.rs` for the larger design rule this enforces.
    full_search: bool,
    /// Caller's real token budget, threaded into `fit_to_budget` so
    /// value-based match selection engages at the caller's actual cap
    /// instead of only above `DEFAULT_BUDGET`.
    budget: Option<u64>,
}

/// The single public API. Everything flows through here:
/// classify → match on query type → return formatted string.
pub fn run(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        false,
        0,
        glob,
        cache,
        false,
    )
}

/// Full variant — forces full file output, bypassing smart views.
/// `full_file` covers piped-stdout promotion too; search cap bump never
/// applies on this path (no expansion = no `run_query_expanded`).
pub fn run_full(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        true,
        0,
        glob,
        cache,
        false,
    )
}

/// Run with expanded search — inline source for top N matches.
/// `full` controls full-file display for `FilePath` queries (driven by
/// `cli.full || !is_tty`). `cli_full` is the *parsed* `--full` flag and
/// alone gates the search match-cap bump; piped invocation must not raise
/// the cap (see `piped_invocation_does_not_auto_expand` pin).
pub fn run_expanded(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    run_inner(
        query,
        scope,
        section,
        budget_tokens,
        full,
        expand,
        glob,
        cache,
        cli_full,
    )
}

/// Find all callers of a symbol.
pub fn run_callers(
    target: &str,
    scope: &Path,
    expand: usize,
    budget_tokens: Option<u64>,
    glob: Option<&str>,
    full: bool,
) -> Result<String, TilthError> {
    let bloom = index::bloom::BloomFilterCache::new();
    let expand = if expand > 0 { expand } else { 2 };
    let output =
        search::callers::search_callers_expanded(target, scope, &bloom, expand, None, glob, full)?;
    match budget_tokens {
        Some(b) => Ok(budget::apply(&output, b)),
        None => Ok(output),
    }
}

fn run_inner(
    query: &str,
    scope: &Path,
    section: Option<&str>,
    budget_tokens: Option<u64>,
    full: bool,
    expand: usize,
    glob: Option<&str>,
    cache: &OutlineCache,
    cli_full: bool,
) -> Result<String, TilthError> {
    let query_type = classify(query, scope);

    let use_expanded =
        expand > 0 && !matches!(query_type, QueryType::FilePath(_) | QueryType::Glob(_));

    // Multi-symbol: comma-separated identifiers, 2+ items
    // Check before main dispatch. Only activate when all parts look like identifiers
    // to avoid hijacking regex (/foo,bar/) or glob (*.{rs,ts}) queries.
    if query.contains(',')
        && !matches!(
            query_type,
            QueryType::Regex(_) | QueryType::Glob(_) | QueryType::FilePath(_)
        )
    {
        let parts: Vec<&str> = query
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let all_identifiers = parts.iter().all(|p| classify::is_identifier(p));
        if parts.len() >= 2 && all_identifiers {
            let bloom = index::bloom::BloomFilterCache::new();
            let expand = if expand > 0 { expand } else { 2 };
            let output = search::search_multi_symbol_expanded(
                &parts,
                scope,
                cache,
                &bloom,
                expand,
                None,
                glob,
                cli_full,
                budget_tokens,
            )?;
            // fit_to_budget (inside search_multi_symbol_expanded) already applied
            // the real budget_tokens with value-based selection; budget::apply's
            // own fast path is a no-op once output is already under budget.
            return match budget_tokens {
                Some(b) => Ok(budget::apply(&output, b)),
                None => Ok(output),
            };
        }
    }

    // FilePath and Glob are read operations, not search — handle before expanded dispatch
    let output = match query_type {
        QueryType::FilePath(path) => {
            if read::tilthignore_denies(&path) {
                return Err(TilthError::IgnoreDenied { path });
            }
            let completed =
                section.and_then(|s| read::complete::cli_section(&path, s, budget_tokens, cache));
            let range = completed.as_ref().map(|c| c.range.as_str());
            let mut out =
                read::read_file_resolving(&path, range.or(section), full, cache, false, scope)?;
            if let Some(note) = completed.and_then(|c| c.note) {
                out.push('\n');
                out.push_str(&note);
            }
            if section.is_none() && !full && read::would_outline(&path) {
                let related = read::imports::resolve_related_files(&path);
                if !related.is_empty() {
                    let hints: Vec<String> = related
                        .iter()
                        .filter_map(|p| p.strip_prefix(scope).ok().or(Some(p.as_path())))
                        .map(|p| p.display().to_string())
                        .collect();
                    out.push_str("\n\n> Related: ");
                    out.push_str(&hints.join(", "));
                }
            }
            out
        }
        QueryType::Glob(pattern) => search::search_glob(&pattern, scope)?,
        _ if use_expanded => {
            let ctx = ExpandedCtx {
                session: session::Session::new(),
                bloom: index::bloom::BloomFilterCache::new(),
                expand,
                full_search: cli_full,
                budget: budget_tokens,
            };
            run_query_expanded(&query_type, scope, cache, &ctx, glob)?
        }
        _ => run_query_basic(&query_type, scope, cache, glob)?,
    };

    // For the expanded-search branch, fit_to_budget already applied
    // budget_tokens with value-based selection — this pass is then a no-op
    // (already under budget). For FilePath/Glob (no fit_to_budget path),
    // this remains the only enforcement, unchanged from before this fix.
    match budget_tokens {
        Some(b) => Ok(budget::apply(&output, b)),
        None => Ok(output),
    }
}

/// Dispatch search queries in expanded mode (inline source for top N matches).
/// Only called for search query types — FilePath/Glob are handled before this.
fn run_query_expanded(
    query_type: &QueryType,
    scope: &Path,
    cache: &OutlineCache,
    ctx: &ExpandedCtx,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    match query_type {
        QueryType::Symbol(name) => search::search_symbol_expanded(
            name,
            scope,
            cache,
            &ctx.session,
            &ctx.bloom,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Concept(text) if text.contains(' ') => search::search_content_expanded(
            text,
            scope,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        // Single-word Concept and Fallthrough share the same expanded path:
        // both go straight to symbol_expanded, intentionally bypassing the
        // definitions>0 / content fallback cascade in single_query_search.
        // The expanded variant already provides richer results with inline source.
        QueryType::Concept(text) | QueryType::Fallthrough(text) => search::search_symbol_expanded(
            text,
            scope,
            cache,
            &ctx.session,
            &ctx.bloom,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Content(text) => search::search_content_expanded(
            text,
            scope,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        QueryType::Regex(pattern) => search::search_regex_expanded(
            pattern,
            scope,
            cache,
            &ctx.session,
            ctx.expand,
            None,
            glob,
            ctx.full_search,
            ctx.budget,
        ),
        // FilePath/Glob never reach here (gated by use_expanded)
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in expanded path")
        }
    }
}

/// Dispatch search queries in basic mode (no expansion).
/// Only called for search query types — FilePath/Glob are handled before this.
fn run_query_basic(
    query_type: &QueryType,
    scope: &Path,
    cache: &OutlineCache,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    match query_type {
        QueryType::Symbol(name) => search::search_symbol(name, scope, cache, glob),
        QueryType::Concept(text) if text.contains(' ') => {
            multi_word_concept_search(text, scope, cache, glob)
        }
        QueryType::Concept(text) => {
            // Single-word concept: prefer definitions, then content, then any match.
            single_query_search(text, scope, cache, true, glob)
        }
        QueryType::Content(text) => search::search_content(text, scope, cache, glob),
        QueryType::Regex(pattern) => search::search_regex(pattern, scope, cache, glob),
        QueryType::Fallthrough(text) => {
            // Accept any symbol match immediately (no definitions preference).
            single_query_search(text, scope, cache, false, glob)
        }
        // FilePath/Glob never reach here
        QueryType::FilePath(_) | QueryType::Glob(_) => {
            unreachable!("non-search query type in basic path")
        }
    }
}

/// Shared cascade for single-word queries: symbol → content → not found.
///
/// When `prefer_definitions` is true (Concept path), only accept symbol results
/// that contain actual definitions; fall back to content otherwise.
/// When false (Fallthrough path), accept any symbol match immediately.
fn single_query_search(
    text: &str,
    scope: &Path,
    cache: &cache::OutlineCache,
    prefer_definitions: bool,
    glob: Option<&str>,
) -> Result<String, error::TilthError> {
    let sym_result = search::search_symbol_raw(text, scope, glob)?;
    let accept_sym = if prefer_definitions {
        sym_result.definitions > 0
    } else {
        sym_result.total_found > 0
    };

    if accept_sym {
        return search::format_raw_result(&sym_result, cache);
    }

    let content_result = search::search_content_raw(text, scope, glob)?;
    if content_result.total_found > 0
        || content_result.secret_hidden > 0
        || content_result.has_unsearched_line_tails()
    {
        return search::format_raw_result(&content_result, cache);
    }

    // For concept queries: if symbol had usages but no definitions, show those
    if prefer_definitions && sym_result.total_found > 0 {
        return search::format_raw_result(&sym_result, cache);
    }

    fuzzy_path_fallback(scope, text, text, cache)
}

/// Cold-path fuzzy fallback shared by the search `NotFound` sites. Never
/// auto-opens a different file than was asked for — enriches the `NotFound`
/// with ranked "did you mean" suggestions when a path-like miss has
/// subsequence candidates, falling back to today's basename suggestion
/// (`legacy_suggest_query`) when nothing subsequence-matches.
fn fuzzy_path_fallback(
    scope: &Path,
    query: &str,
    legacy_suggest_query: &str,
    _cache: &cache::OutlineCache,
) -> Result<String, error::TilthError> {
    use read::fuzzy_path::{resolve_fuzzy_path, FuzzyResolution, GateProfile};
    match resolve_fuzzy_path(scope, query, GateProfile::Search) {
        FuzzyResolution::Suggestions(s) => Err(error::TilthError::NotFound {
            path: scope.join(query),
            suggestion: Some(s.join(", ")),
        }),
        FuzzyResolution::None => Err(error::TilthError::NotFound {
            path: scope.join(query),
            suggestion: read::suggest_similar_file(scope, legacy_suggest_query),
        }),
    }
}

/// Multi-word concept search: exact phrase first, then relaxed word proximity.
fn multi_word_concept_search(
    text: &str,
    scope: &Path,
    cache: &cache::OutlineCache,
    glob: Option<&str>,
) -> Result<String, error::TilthError> {
    // Try exact phrase match first. Hidden secret-file hits alone do not stop
    // here: the relaxed pass below matches them too and reports their count.
    let mut content_result = search::search_content_raw(text, scope, glob)?;
    content_result.query = text.to_string();
    if content_result.total_found > 0 {
        return search::format_raw_result(&content_result, cache);
    }

    // Relaxed: match all words in any order
    let words: Vec<&str> = text.split_whitespace().collect();
    let relaxed = if words.len() == 2 {
        format!(
            "{}.*{}|{}.*{}",
            regex_syntax::escape(words[0]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[1]),
            regex_syntax::escape(words[0]),
        )
    } else {
        // 3+ words: match any word (OR), rely on multi_word_boost in ranking
        words
            .iter()
            .map(|w| regex_syntax::escape(w))
            .collect::<Vec<_>>()
            .join("|")
    };

    let mut relaxed_result = search::search_regex_raw(&relaxed, scope, glob)?;
    relaxed_result.query = text.to_string();
    if relaxed_result.total_found > 0
        || relaxed_result.secret_hidden > 0
        || relaxed_result.has_unsearched_line_tails()
    {
        return search::format_raw_result(&relaxed_result, cache);
    }

    let first_word = words.first().copied().unwrap_or(text);
    fuzzy_path_fallback(scope, text, first_word, cache)
}

#[cfg(test)]
mod fuzzy_search_tests {
    use super::*;

    /// A path-like Fallthrough miss with no search hits errors with the closest
    /// real file surfaced as the top-ranked "did you mean" suggestion — never
    /// auto-opening a file the agent didn't name.
    #[test]
    fn search_fallthrough_path_like_miss_suggests_real_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/search")).unwrap();
        std::fs::write(
            dir.path().join("src/search/symbol.rs"),
            "pub fn find() {}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub mod search;\n").unwrap();

        let cache = cache::OutlineCache::new();
        // `serch/symbol.rs` — deletion typo, path-like, single winner.
        let err = single_query_search("serch/symbol.rs", dir.path(), &cache, false, None)
            .expect_err("path-like miss must not auto-open — suggest-only");
        let error::TilthError::NotFound { suggestion, .. } = err else {
            panic!("expected NotFound, got: {err:?}");
        };
        let suggestion = suggestion.expect("path-like miss must carry a suggestion");
        assert!(
            suggestion.contains("src/search/symbol.rs"),
            "real file must be surfaced as a suggestion: {suggestion}"
        );
    }

    /// A non-path-like concept miss stays a `NotFound` (optionally with
    /// suggestions), never a resolved file body.
    #[test]
    fn search_non_path_like_query_stays_not_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/search")).unwrap();
        std::fs::write(
            dir.path().join("src/search/symbol.rs"),
            "pub fn find() {}\n",
        )
        .unwrap();

        let cache = cache::OutlineCache::new();
        // `symbol` is a subsequence of the file path but is not path-like.
        let err = single_query_search("symbol", dir.path(), &cache, false, None)
            .expect_err("non-path-like miss must stay NotFound");
        assert!(
            matches!(err, error::TilthError::NotFound { .. }),
            "expected NotFound, got: {err:?}"
        );
    }

    /// A phrase whose exact hits are all in secret files still runs the
    /// relaxed pass, so visible files with the words in another order appear.
    #[test]
    fn hidden_exact_phrase_hits_do_not_block_relaxed_results() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "database timeout=5\n").unwrap();
        std::fs::write(
            dir.path().join("config.rs"),
            "// database connection timeout\n",
        )
        .unwrap();

        let cache = cache::OutlineCache::new();
        let out = multi_word_concept_search("database timeout", dir.path(), &cache, None)
            .expect("relaxed pass must find config.rs");
        assert!(out.contains("config.rs"), "visible hit missing: {out}");
        assert!(!out.contains(".env"), "secret path leaked: {out}");
        assert!(
            out.contains(&search::secret_hidden_note(1)),
            "hidden hit must still be summarized: {out}"
        );
    }
}

#[cfg(test)]
mod multi_symbol_tests {
    use super::*;

    const NAMES: [&str; 8] = [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
    ];

    fn write_source(dir: &Path, body_lines: usize) {
        use std::fmt::Write as _;
        let mut src = String::new();
        for name in NAMES {
            let _ = writeln!(src, "fn {name}() {{");
            for i in 0..body_lines {
                let _ = writeln!(src, "    line_{i}();");
            }
            src.push_str("}\n");
        }
        std::fs::write(dir.join("demo.rs"), src).unwrap();
    }

    fn search_all(dir: &Path, budget: Option<u64>) -> String {
        run_expanded(
            &NAMES.join(","),
            dir,
            None,
            budget,
            false,
            1,
            None,
            &cache::OutlineCache::new(),
            false,
        )
        .unwrap()
    }

    /// Every comma-separated identifier is searched: the CLI path used to
    /// hard-error above five symbols.
    #[test]
    fn multi_symbol_search_runs_every_identifier_past_five() {
        let dir = tempfile::tempdir().unwrap();
        write_source(dir.path(), 0);

        let output = search_all(dir.path(), None);

        for name in NAMES {
            assert!(
                output.contains(&format!("# Search: \"{name}\" in ")),
                "missing a section for {name}: {output}"
            );
        }
        assert_eq!(
            output.matches("— 1 matches").count(),
            NAMES.len(),
            "every symbol must report its real hit: {output}"
        );
    }

    /// The CLI has no edit session, so multi-symbol output carries no
    /// `[path#TAG]` read tags.
    #[test]
    fn multi_symbol_cli_output_has_no_read_tags() {
        let dir = tempfile::tempdir().unwrap();
        write_source(dir.path(), 0);

        let output = search_all(dir.path(), None);

        assert!(
            !output.contains(".rs#"),
            "CLI output leaked a tag: {output}"
        );
    }

    /// Many symbols under a tight budget still render one section per
    /// symbol, and the whole output stays inside the budget.
    #[test]
    fn multi_symbol_search_many_identifiers_respect_budget() {
        let dir = tempfile::tempdir().unwrap();
        write_source(dir.path(), 60);
        let budget = 1500;

        let output = search_all(dir.path(), Some(budget));

        for name in NAMES {
            assert!(
                output.contains(&format!("# Search: \"{name}\" in ")),
                "missing a section for {name} under budget: {output}"
            );
        }
        assert!(
            output.contains("omitted to fit budget"),
            "fixture must exceed the budget so trimming is exercised: {output}"
        );
        let tokens = types::estimate_tokens(output.len() as u64);
        assert!(
            tokens <= budget,
            "output is {tokens} tokens, budget {budget}: {output}"
        );
    }
}
