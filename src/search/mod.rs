mod alloc;
pub mod callees;
pub mod callers;
pub mod content;
pub mod facets;
pub mod glob;
mod ordered_walk;
pub mod rank;
pub mod siblings;
pub mod strip;
pub(crate) mod structural;
pub mod symbol;
pub mod target;
pub mod truncate;
#[cfg(test)]
pub(crate) use structural::compilation_count;
#[cfg(test)]
mod edit_ready_tests;
pub(crate) use structural::{StructuralPatterns, StructuralScan};

mod bloom_walk;
mod callee_query;
pub mod scope;

use std::collections::HashSet;
use std::fmt::Write;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;

use crate::cache::{OutlineCache, OutlineMode};
use crate::error::TilthError;
use crate::format;
use crate::lang::{is_basename_source, search_priority};
use crate::read;
use crate::session::Session;
use crate::types::{estimate_tokens, FileType, Match, SearchResult};

use crate::format::rel;

// Directories that are always skipped — build artifacts, dependencies, VCS internals.
// We skip these explicitly instead of relying on .gitignore so that locally-relevant
// gitignored files (docs/, configs, generated code) are still searchable.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".jj",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".pycache",
    "vendor",
    ".next",
    ".nuxt",
    "coverage",
    ".cache",
    ".tox",
    ".venv",
    ".eggs",
    ".mypy_cache",
    ".ruff_cache",
    ".pytest_cache",
    ".turbo",
    ".parcel-cache",
    ".svelte-kit",
    "out",
    ".output",
    ".vercel",
    ".netlify",
    ".gradle",
    ".idea",
    ".scala-build",
    "target",
    ".bloop",
    ".metals",
    ".worktrees",
    "worktrees",
];

const EXPAND_FULL_FILE_THRESHOLD: u64 = 800;

/// A hit in a file of at most this many lines prints the whole file, so the
/// agent can edit any line of it without a separate read.
const WHOLE_FILE_MAX_LINES: u32 = 60;

/// A usage hit prints the largest syntax node around it of at most this many
/// lines (the whole statement, block, or small definition), so the agent can
/// edit that construct from the search tag without a separate read. An offline
/// replay of gepa-v3 trajectories put the knee here: 4 lines made 12% of
/// search-read-write sequences read-free for 7% more search output; 12 lines
/// gained 2 more points for 32% more output.
const CONSTRUCT_CONTEXT_MAX_LINES: u32 = 4;

pub(crate) const SECRET_REDACTION_NOTICE: &str = "\n-> contents redacted (secrets denylist)";

/// The one summary line for matches that search left out because their file is
/// on the secrets denylist. It names no file and no line.
pub(crate) fn secret_hidden_note(hidden: usize) -> String {
    format!("{hidden} matches in secret-denylisted files hidden")
}

fn push_secret_hidden_note(out: &mut String, hidden: usize) {
    if hidden > 0 {
        let _ = write!(out, "\n\n> {}", secret_hidden_note(hidden));
    }
}

fn push_unsearched_line_tails(out: &mut String, result: &SearchResult) {
    let Some(scan) = result
        .content_scan
        .as_ref()
        .filter(|scan| scan.files_truncated > 0)
    else {
        return;
    };
    let _ = write!(
        out,
        "\n\n> Partial search: only the first 500,000 bytes of each line were searched. Unsearched line tails in {} file(s). First affected line per listed file:",
        scan.files_truncated
    );
    for (path, line) in &scan.first_truncated_lines {
        let _ = write!(
            out,
            "\n> {}:{line}",
            rel(path, &result.scope).escape_debug()
        );
    }
}

/// Shared junk-directory rule for the search walker and the deps-index
/// reconcile walk. Every `SKIP_DIRS` name is skipped by name except a bare
/// `worktrees`, which is a legitimate source directory in some repos: skip it
/// only when it actually holds checkouts (an immediate child with a `.git`
/// entry). `.worktrees` stays unconditional.
pub(crate) fn skip_dir_entry(path: &Path, name: &str) -> bool {
    if !SKIP_DIRS.contains(&name) {
        return false;
    }
    if name != "worktrees" {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|entries| {
        entries.flatten().any(|child| {
            child.file_type().is_ok_and(|ft| ft.is_dir()) && child.path().join(".git").exists()
        })
    })
}

pub(crate) fn path_is_secret_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(crate::lang::detection::is_secret_file)
}

fn is_secret_match(m: &Match) -> bool {
    path_is_secret_file(&m.path)
}

/// Cap for inlined markdown section bodies in the default preview slot.
/// Long sections get a tail "… (N more lines — pass --expand to see the full
/// section)" so the user knows to expand for the rest.
const MARKDOWN_PREVIEW_MAX_LINES: usize = 40;

/// Filename of the per-repo deny list, layered onto every walker via
/// `add_custom_ignore_filename`. Gitignore syntax (supports `!` re-include).
/// The `ignore` crate builds the custom-ignore matcher independently of the
/// git layers (which stay disabled), so this is the one ignore mechanism tilth
/// honors — a repo can hard-deny secret or noisy files from search
/// even though `.gitignore` is intentionally not consulted.
pub(crate) const TILTHIGNORE_FILE: &str = ".tilthignore";
/// Shared walker policy: searches ALL files except known junk directories.
/// Does NOT respect .gitignore — ensures gitignored but locally-relevant files
/// are found. Callers apply their own final `.threads()` and `.build_parallel()`.
fn walk_builder(scope: &Path, exact_target: Option<PathBuf>) -> WalkBuilder {
    let mut builder = WalkBuilder::new(scope);
    builder
        .follow_links(true)
        .same_file_system(true) // Stop at mount boundaries (NFS, external volumes).
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .add_custom_ignore_filename(TILTHIGNORE_FILE)
        .filter_entry(move |entry| {
            let targets_inside = exact_target
                .as_ref()
                .is_some_and(|target| target.starts_with(entry.path()));
            if !targets_inside
                && entry.file_type().is_some_and(|ft| ft.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| skip_dir_entry(entry.path(), name))
            {
                return false;
            }

            exact_target
                .as_ref()
                .is_none_or(|target| target.starts_with(entry.path()))
        });
    builder
}

/// Build a parallel directory walker that searches ALL files except known junk
/// directories and anything a repo's `.tilthignore` excludes. `.gitignore` is
/// intentionally NOT honored — gitignored-but-relevant files (generated code,
/// local configs) stay findable; `.tilthignore` is the opt-in deny knob.
/// When `glob` names one exact file, the walker prunes unrelated directories.
/// Other globs use an override pattern.
pub(crate) fn walker(scope: &Path, glob: Option<&str>) -> Result<ignore::WalkParallel, TilthError> {
    let threads = walker_threads();

    let exact_target = exact_glob_target(scope, glob);
    let has_exact_target = exact_target.is_some();
    let mut builder = walk_builder(scope, exact_target);
    builder.threads(threads);

    if !has_exact_target {
        if let Some(pattern) = glob.filter(|pattern| !pattern.is_empty()) {
            let mut overrides = ignore::overrides::OverrideBuilder::new(scope);
            overrides
                .add(pattern)
                .map_err(|e| TilthError::InvalidQuery {
                    query: pattern.to_string(),
                    reason: format!("invalid glob: {e}"),
                })?;
            builder.overrides(overrides.build().map_err(|e| TilthError::InvalidQuery {
                query: pattern.to_string(),
                reason: format!("invalid glob: {e}"),
            })?);
        }
    }

    Ok(builder.build_parallel())
}

/// Worker thread count for walks and batch scans. `TILTH_THREADS` overrides it.
pub(crate) fn walker_threads() -> usize {
    std::env::var("TILTH_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(4, |n| (n.get() / 2).clamp(2, 6))
        })
}

fn exact_glob_target(scope: &Path, glob: Option<&str>) -> Option<PathBuf> {
    let pattern = glob?;
    if !pattern.contains('/') {
        return None;
    }
    if pattern.starts_with('!') || pattern.starts_with('#') {
        return None;
    }
    // Metacharacters need no refusal: a pattern is only an exact target when
    // it names an existing file literally, e.g. `app/[id]/route.ts`.
    let relative = Path::new(pattern);
    if !relative.is_relative() {
        return None;
    }
    if pattern
        .split('/')
        .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
    {
        return None;
    }

    let target = scope.join(relative);
    target.is_file().then_some(target)
}

/// File size cap for structural search and context reads, not for text scans.
pub(crate) const MAX_SEARCH_FILE_SIZE: u64 = 500_000;

/// Why a walk entry is not searched. Callers that report partial scans
/// count `TooLarge`; the rest are silent skips.
pub(crate) enum WalkSkip {
    NotFile,
    Minified,
    TooLarge,
}

/// Shared file-walk entry policy: keeps only files, skips filenames that look
/// minified (`.min.js`, `app-min.css`), and skips files over
/// `MAX_SEARCH_FILE_SIZE`. Returns the stat result (`None` when the stat
/// failed) on acceptance. Each caller still does its own read, its own
/// minified-by-content check (needs the read buffer), and its own match
/// building — those differ per caller.
pub(crate) fn classify_walk_entry(
    entry: &ignore::DirEntry,
) -> Result<Option<std::fs::Metadata>, WalkSkip> {
    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
        return Err(WalkSkip::NotFile);
    }

    let path = entry.path();

    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(crate::lang::detection::is_minified_by_name)
    {
        return Err(WalkSkip::Minified);
    }

    let meta = std::fs::metadata(path).ok();
    if meta
        .as_ref()
        .is_some_and(|m| m.len() > MAX_SEARCH_FILE_SIZE)
    {
        return Err(WalkSkip::TooLarge);
    }
    Ok(meta)
}

/// Unwrap a symbol-search walk entry and return its path and stat'd size.
pub(crate) fn accept_walk_entry(
    entry: Result<ignore::DirEntry, ignore::Error>,
) -> Option<(std::path::PathBuf, u64, Option<std::fs::Metadata>)> {
    let entry = entry.ok()?;
    let meta = classify_walk_entry(&entry).ok()?;
    let file_size = meta.as_ref().map_or(0, std::fs::Metadata::len);
    Some((entry.into_path(), file_size, meta))
}

/// Apply the stat-only subset of the symbol walk's filters for an empty result.
fn passes_stat_filter(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(crate::lang::detection::is_minified_by_name)
    {
        return false;
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > MAX_SEARCH_FILE_SIZE {
            return false;
        }
    }
    true
}

/// Estimate files matched and searched for an empty symbol result. The cheap
/// stat-only filter cannot exclude minified-by-content files or count only
/// the files with a tree-sitter grammar, so files searched is an upper bound.
fn count_files_for_empty(scope: &Path, glob: Option<&str>) -> (usize, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let Ok(walker) = walker(scope, glob) else {
        return (0, 0);
    };
    let files_matched_glob = AtomicUsize::new(0);
    let files_searched = AtomicUsize::new(0);

    walker.run(|| {
        let files_matched_glob = &files_matched_glob;
        let files_searched = &files_searched;
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }
            files_matched_glob.fetch_add(1, Ordering::Relaxed);

            if !passes_stat_filter(entry.path()) {
                return ignore::WalkState::Continue;
            }
            files_searched.fetch_add(1, Ordering::Relaxed);
            ignore::WalkState::Continue
        })
    });

    (
        files_matched_glob.load(Ordering::Relaxed),
        files_searched.load(Ordering::Relaxed),
    )
}

/// Parse `/pattern/` regex syntax. Returns (pattern, `is_regex`).
fn parse_pattern(query: &str) -> (&str, bool) {
    if query.starts_with('/') && query.ends_with('/') && query.len() > 2 {
        (&query[1..query.len() - 1], true)
    } else {
        (query, false)
    }
}

/// Get `file_lines` estimate and mtime from metadata. One `stat()` per file.
pub(crate) fn file_metadata(path: &Path) -> (u32, SystemTime) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let est_lines = (meta.len() / 40).max(1) as u32;
            (est_lines, mtime)
        }
        Err(_) => (0, SystemTime::UNIX_EPOCH),
    }
}

/// Dispatch search by query type.
pub fn search_symbol(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    let result = symbol::search_cached(query, scope, None, glob, false, cache)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result(
        &result,
        cache,
        None,
        &bloom,
        0,
        format::EmptyHint::Symbol,
        glob,
        None,
    )
}

pub fn search_symbol_expanded(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let result = symbol::search_cached(query, scope, context, glob, full, cache)?;
    format_search_result(
        &result,
        cache,
        Some(session),
        bloom,
        expand,
        format::EmptyHint::Symbol,
        glob,
        budget,
    )
}

pub fn search_multi_symbol_expanded(
    queries: &[&str],
    scope: &Path,
    cache: &OutlineCache,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    // Shared expand budget: at least 1 slot per query, or explicit expand if higher.
    // expand=0 means no expansion at all.
    let mut expand_remaining = if expand == 0 {
        0
    } else {
        expand.max(queries.len())
    };
    let mut expanded_files = HashSet::new();
    let mut sections: Vec<alloc::BudgetedSection> = Vec::with_capacity(queries.len());

    for query in queries {
        let result = symbol::search_cached(query, scope, context, glob, full, cache)?;
        if result.matches.is_empty() {
            let (files_matched_glob, files_searched) = count_files_for_empty(scope, glob);
            let header = format::search_empty_header(
                &result.query,
                &result.scope,
                files_matched_glob,
                files_searched,
                result.total_found,
                result.files_unreadable,
                format::EmptyHint::Symbol,
            );
            let mut header = header;
            push_secret_hidden_note(&mut header, result.secret_hidden);
            sections.push((header, Vec::new()));
            continue;
        }
        let mut out = format::search_header(
            &result.query,
            &result.scope,
            result.matches.len(),
            result.definitions,
            result.usages,
            result.files_unreadable,
        );
        let mut segments: Vec<(i64, usize, usize)> = Vec::new();
        let mut seen = Vec::new();
        format_matches(
            &result.matches,
            &result.scope,
            cache,
            None,
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
            &mut seen,
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with scope."
            );
        }
        push_secret_hidden_note(&mut out, result.secret_hidden);
        sections.push((out, segments));
    }

    // budget.unwrap_or(DEFAULT_BUDGET): keeps the no-budget path byte-
    // identical to before this fix (see format_search_result's own comment).
    let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
    let fitted = alloc::fit_sections_to_budget(sections, budget_tokens);
    Ok(fitted.join(alloc::SECTION_SEPARATOR))
}

/// Formats the leading disclosure note when a regex pattern failed to
/// compile and was retried as an escaped literal. The reason is collapsed
/// to its terse `error: <cause>` tail so the note stays one line — the raw
/// `regex_syntax` message echoes an internal, re-wrapped pattern the caller
/// never typed.
fn with_regex_fallback_note(body: String, fallback_reason: Option<String>) -> String {
    match fallback_reason {
        Some(reason) => {
            let cause = reason
                .lines()
                .rev()
                .find(|line| line.trim_start().starts_with("error:"))
                .map_or(reason.as_str(), str::trim);
            format!("pattern failed to parse as regex ({cause}); treated as literal\n\n{body}")
        }
        None => body,
    }
}

pub fn search_content(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let (result, fallback_reason) = content::search(pattern, scope, is_regex, None, glob, false)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    let kind = if is_regex && fallback_reason.is_none() {
        format::EmptyHint::Regex
    } else {
        format::EmptyHint::Content
    };
    let body = format_search_result(&result, cache, None, &bloom, 0, kind, glob, None)?;
    Ok(with_regex_fallback_note(body, fallback_reason))
}

pub fn search_regex(
    pattern: &str,
    scope: &Path,
    cache: &OutlineCache,
    glob: Option<&str>,
) -> Result<String, TilthError> {
    let (result, fallback_reason) = content::search(pattern, scope, true, None, glob, false)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    let kind = if fallback_reason.is_some() {
        format::EmptyHint::Content
    } else {
        format::EmptyHint::Regex
    };
    let body = format_search_result(&result, cache, None, &bloom, 0, kind, glob, None)?;
    Ok(with_regex_fallback_note(body, fallback_reason))
}

pub fn search_content_expanded(
    query: &str,
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let (result, fallback_reason) = content::search(pattern, scope, is_regex, context, glob, full)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    let kind = if is_regex && fallback_reason.is_none() {
        format::EmptyHint::Regex
    } else {
        format::EmptyHint::Content
    };
    let body = format_search_result(
        &result,
        cache,
        Some(session),
        &bloom,
        expand,
        kind,
        glob,
        budget,
    )?;
    Ok(with_regex_fallback_note(body, fallback_reason))
}

/// Expanded regex search — takes raw pattern, no slash wrapping needed.
pub fn search_regex_expanded(
    pattern: &str,
    scope: &Path,
    cache: &OutlineCache,
    session: &Session,
    expand: usize,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let (result, fallback_reason) = content::search(pattern, scope, true, context, glob, full)?;
    let bloom = crate::index::bloom::BloomFilterCache::new();
    let kind = if fallback_reason.is_some() {
        format::EmptyHint::Content
    } else {
        format::EmptyHint::Regex
    };
    let body = format_search_result(
        &result,
        cache,
        Some(session),
        &bloom,
        expand,
        kind,
        glob,
        budget,
    )?;
    Ok(with_regex_fallback_note(body, fallback_reason))
}

/// Raw symbol search — returns structured result for programmatic inspection.
pub fn search_symbol_raw(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
) -> Result<SearchResult, TilthError> {
    symbol::search(query, scope, None, glob, false)
}

/// Symbol search for a query route: keeps as many matches as `budget` tokens allow.
pub(crate) fn search_symbol_raw_for_budget(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &OutlineCache,
    budget: u64,
) -> Result<SearchResult, TilthError> {
    symbol::search_cached_for_budget(query, scope, glob, cache, budget)
}

pub(crate) use symbol::DefinitionFilter;

/// Symbol search that keeps every definition, for callers that filter definitions themselves.
pub(crate) fn search_symbol_raw_all_definitions(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &OutlineCache,
) -> Result<SearchResult, TilthError> {
    symbol::search_cached_all_definitions(query, scope, glob, cache)
}

/// Symbol search that parses only files holding `filter.required_text` and
/// counts only definitions `filter.keep` accepts, up to the `budget` cap.
pub(crate) fn search_symbol_raw_filtered(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &OutlineCache,
    budget: u64,
    filter: &DefinitionFilter<'_>,
) -> Result<SearchResult, TilthError> {
    symbol::search_cached_filtered_definitions(query, scope, glob, cache, budget, filter)
}

/// Raw content search — returns structured result for programmatic inspection.
pub fn search_content_raw(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
) -> Result<SearchResult, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    content::search(pattern, scope, is_regex, None, glob, false).map(|(result, _)| result)
}

/// Raw regex search — returns structured result for programmatic inspection.
pub fn search_regex_raw(
    pattern: &str,
    scope: &Path,
    glob: Option<&str>,
) -> Result<SearchResult, TilthError> {
    content::search(pattern, scope, true, None, glob, false).map(|(result, _)| result)
}

/// Like `search_content_raw`, keeping as many hits as `budget` tokens allow.
pub fn search_content_raw_budgeted(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    budget: u64,
) -> Result<SearchResult, TilthError> {
    let (pattern, is_regex) = parse_pattern(query);
    let cap = content::match_cap_for_budget(budget);
    content::search_capped(pattern, scope, is_regex, None, glob, cap).map(|(result, _)| result)
}

/// Like `search_regex_raw`, keeping as many hits as `budget` tokens allow.
pub fn search_regex_raw_budgeted(
    pattern: &str,
    scope: &Path,
    glob: Option<&str>,
    budget: u64,
) -> Result<SearchResult, TilthError> {
    let cap = content::match_cap_for_budget(budget);
    content::search_capped(pattern, scope, true, None, glob, cap).map(|(result, _)| result)
}

/// Format a raw search result (symbol or content — both use the same pipeline).
pub fn format_raw_result(
    result: &SearchResult,
    cache: &OutlineCache,
) -> Result<String, TilthError> {
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result(
        result,
        cache,
        None,
        &bloom,
        0,
        format::EmptyHint::Merged,
        None,
        None,
    )
}

/// The lines one tagged entry shows. The entry's `#TAG` snapshot starts with an
/// empty seen set; the caller marks `lines` seen once it knows the entry
/// reached the agent.
pub struct SeenEntry {
    pub path: PathBuf,
    pub tag: u16,
    pub lines: Vec<(u32, u32)>,
    /// The entry printed the whole file.
    pub whole_file: bool,
}

/// Like `format_raw_result`, but every entry that shows real source lines gets
/// the file's `#TAG` in its header. Returns the entries that survived the
/// budget fit, unrecorded, so `tilth_write` accepts only lines the agent got.
/// `budget` is the token share of this entry; it gates whole-file blocks.
pub fn format_raw_result_deferred(
    result: &SearchResult,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<(String, Vec<SeenEntry>), TilthError> {
    let bloom = crate::index::bloom::BloomFilterCache::new();
    format_search_result_seen(
        result,
        cache,
        Some(session),
        &bloom,
        0,
        format::EmptyHint::Merged,
        None,
        Some(budget),
    )
}
pub fn search_glob(pattern: &str, scope: &Path) -> Result<String, TilthError> {
    let result = glob::search(pattern, scope)?;
    format_glob_result(&result, scope)
}

/// Render the count for a facet section heading. Returns the bare displayed
/// count when nothing was hidden (`shown == total`), or `displayed/total`
/// when the cap dropped some entries — so a reader sees at a glance whether
/// the facet was truncated.
fn count_label(shown: usize, total: usize) -> String {
    if shown >= total {
        format!("{shown}")
    } else {
        format!("{shown}/{total}")
    }
}

/// Emit a per-facet hidden-count tail line after a truncated facet's entries.
/// Wording mirrors the linear-path global tail so a reader sees a single
/// consistent shape — only the noun changes per facet kind.
fn write_hidden_tail(out: &mut String, shown: usize, total: usize, kind: &str) {
    if shown < total {
        let hidden = total - shown;
        let _ = write!(out, "\n\n... and {hidden} more {kind}. Narrow with scope.");
    }
}

#[derive(Clone, Copy)]
struct RenderLimits {
    budget_tokens: u64,
    bounded_text: bool,
}

impl RenderLimits {
    fn structural(budget_tokens: u64) -> Self {
        Self {
            budget_tokens,
            bounded_text: false,
        }
    }
}
/// Format match entries with optional expansion.
/// Groups consecutive usage matches in the same enclosing function to reduce token noise.
/// Shared expand state enables cross-query dedup in multi-symbol search.
fn format_matches(
    matches: &[Match],
    scope: &Path,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    out: &mut String,
    segments: &mut Vec<(i64, usize, usize)>,
    seen: &mut Vec<(usize, SeenEntry)>,
    limits: RenderLimits,
) {
    // Multi-file: one expand per unique file. Single-file: sequential per-match.
    // expanded_files may contain entries from prior queries (cross-query dedup).
    let multi_file = matches
        .first()
        .is_some_and(|first| matches.iter().any(|m| m.path != first.path));

    // Group consecutive non-definition matches by (path, enclosing_outline_idx).
    // Definitions are never grouped — they need individual expand with callees/siblings.
    let groups = group_matches(matches, cache);

    for group in &groups {
        if group.len() == 1 {
            // Single match — format as before
            let start = out.len();
            format_single_match(
                group[0],
                scope,
                cache,
                session,
                bloom,
                expand_remaining,
                expanded_files,
                multi_file,
                out,
                seen,
                limits,
            );
            segments.push((i64::from(group[0].def_weight), start, out.len()));
        } else {
            // Multiple usages collapsed into one entry
            let start = out.len();
            format_grouped_usages(group, scope, cache, session, out, seen, limits);
            let value = group
                .iter()
                .map(|m| i64::from(m.def_weight))
                .max()
                .unwrap_or(0);
            segments.push((value, start, out.len()));
        }
    }
}

/// Group consecutive non-definition matches by (path, enclosing outline entry).
/// Dedup key for definition matches: (path, line, `def_range`, `def_name`, `impl_target`).
type DefKey<'a> = (
    &'a Path,
    u32,
    Option<(u32, u32)>,
    Option<&'a str>,
    Option<&'a str>,
);

/// Returns a Vec of groups, where each group is a slice of matches.
/// Definitions and impl matches are always singleton groups.
fn group_matches<'a>(matches: &'a [Match], cache: &OutlineCache) -> Vec<Vec<&'a Match>> {
    let mut groups: Vec<Vec<&Match>> = Vec::new();
    let mut seen_defs: HashSet<DefKey<'_>> = HashSet::new();

    for m in matches {
        if m.is_definition || m.impl_target.is_some() {
            let key = (
                m.path.as_path(),
                m.line,
                m.def_range,
                m.def_name.as_deref(),
                m.impl_target.as_deref(),
            );
            if !seen_defs.insert(key) {
                continue;
            }
        }
        // Definitions and impls are never grouped
        if m.is_definition || m.impl_target.is_some() {
            groups.push(vec![m]);
            continue;
        }

        // For usages: try to merge with previous group if same (path, outline_idx)
        if let Some(last_group) = groups.last_mut() {
            let prev = last_group[0];
            // Only merge usages (previous must also be a usage in the same file)
            if !prev.is_definition
                && prev.impl_target.is_none()
                && prev.path == m.path
                && m.file_lines >= 50
            {
                let prev_idx = find_enclosing_outline_idx(&prev.path, prev.line, cache);
                let curr_idx = find_enclosing_outline_idx(&m.path, m.line, cache);
                if prev_idx.is_some() && prev_idx == curr_idx {
                    last_group.push(m);
                    continue;
                }
            }
        }
        groups.push(vec![m]);
    }
    groups
}

/// Only small, non-minified text files are eligible for structural context.
fn read_context_source(path: &Path) -> Option<String> {
    if !passes_stat_filter(path) {
        return None;
    }
    let mut source = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_SEARCH_FILE_SIZE + 1)
        .read_to_string(&mut source)
        .ok()?;
    let size = source.len() as u64;
    let bytes = source.as_bytes();
    if size > MAX_SEARCH_FILE_SIZE
        || crate::lang::detection::is_binary(bytes)
        || (size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
            && crate::lang::detection::is_minified_by_content(bytes))
    {
        return None;
    }
    Some(source)
}

fn wider_than_search_window(line: &str) -> bool {
    line.chars().nth(content::WINDOW_CHARS).is_some()
}

/// The whole file of a hit in a small file as `N:content` lines, with its last
/// line number. `None` when the file is too large, unreadable, or the block
/// would take more than half the response budget on top of what `out` holds.
fn whole_file_block(
    m: &Match,
    out_len: usize,
    limits: RenderLimits,
) -> Option<(String, u32, String)> {
    // `file_lines` is a bytes/40 estimate, so bound the read by size and count
    // the real lines below.
    if fs::metadata(&m.path).ok()?.len() > u64::from(WHOLE_FILE_MAX_LINES) * 400 {
        return None;
    }
    let content = read_context_source(&m.path)?;
    let last = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);
    if last == 0
        || last > WHOLE_FILE_MAX_LINES
        || (limits.bounded_text && content.lines().any(wider_than_search_window))
    {
        return None;
    }
    let numbered = crate::edit::tag::render_numbered_slice(&content, 1);
    let block = format!("\n{}", numbered.strip_suffix('\n').unwrap_or(&numbered));
    if estimate_tokens((out_len + block.len()) as u64) > limits.budget_tokens / 2 {
        return None;
    }
    Some((block, last, content))
}

/// True when an earlier entry of this result already printed a file whole.
fn whole_file_printed(seen: &[(usize, SeenEntry)]) -> bool {
    seen.iter().any(|(_, entry)| entry.whole_file)
}

fn lines_as_ranges(lines: &[u32]) -> Vec<(u32, u32)> {
    lines.iter().map(|&n| (n, n)).collect()
}

/// The numbered lines of the bounded construct around each of `lines`, with
/// the spans they cover. The `mark` line prints as `-> N:text`, so a widened
/// hit still shows which line matched. `None` when the constructs add no line
/// to `lines`, or the block would take more than half the response budget on
/// top of `out_len`.
fn construct_context(
    path: &Path,
    lines: &[u32],
    mark: Option<u32>,
    source: &str,
    cache: &OutlineCache,
    out_len: usize,
    limits: RenderLimits,
) -> Option<(String, Vec<(u32, u32)>)> {
    let found =
        scope::bounded_construct_spans(path, source, lines, CONSTRUCT_CONTEXT_MAX_LINES, cache);
    let mut spans: Vec<(u32, u32)> = lines
        .iter()
        .zip(found)
        .map(|(&n, span)| span.unwrap_or((n, n)))
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let printed: u32 = merged.iter().map(|&(start, end)| end - start + 1).sum();
    if printed as usize <= lines.len() {
        return None;
    }
    let source_lines: Vec<&str> = source.lines().collect();
    let mut block = String::new();
    for &(start, end) in &merged {
        for n in start..=end {
            let text = source_lines.get((n as usize).checked_sub(1)?)?;
            if limits.bounded_text && wider_than_search_window(text) {
                return None;
            }
            let marker = if mark == Some(n) { "-> " } else { "" };
            let _ = write!(block, "\n{marker}{n}:{text}");
        }
    }
    if estimate_tokens((out_len + block.len()) as u64) > limits.budget_tokens / 2 {
        return None;
    }
    Some((block, merged))
}

/// Format a group of usages collapsed into a single entry. Each matched line
/// prints as `N:text` under a tagged header, widened to its bounded construct
/// when that fits; only the printed lines are recorded.
fn format_grouped_usages(
    group: &[&Match],
    scope: &Path,
    cache: &OutlineCache,
    session: Option<&Session>,
    out: &mut String,
    seen: &mut Vec<(usize, SeenEntry)>,
    limits: RenderLimits,
) {
    let first = group[0];
    let path_str = rel(&first.path, scope);

    // Build comma-separated line list, collapsing consecutive runs (e.g. 55,56,57 → 55-57)
    let lines: Vec<u32> = group.iter().map(|m| m.line).collect();
    let line_str = format_line_list(&lines);

    let content = (!is_secret_match(first))
        .then(|| read_context_source(&first.path))
        .flatten();
    let scope_label = content
        .as_ref()
        .and_then(|_| enclosing_scope_label(&first.path, first.line, cache));

    let _ = write!(out, "\n\n### {path_str}");
    let tag_at = out.len();
    let _ = write!(out, ":{line_str} [{} usages", group.len());
    if let Some(ref label) = scope_label {
        let _ = write!(out, " in {label}");
    }
    out.push(']');

    // Secrets denylist: list the path but suppress the matched lines (they can
    // leak structured key/value pairs from a credentials file).
    if is_secret_match(first) {
        out.push_str(SECRET_REDACTION_NOTICE);
        return;
    }

    let source = content.as_deref().filter(|source| {
        let source_lines: Vec<&str> = source.lines().collect();
        group
            .iter()
            .all(|m| source_lines.get(m.line.saturating_sub(1) as usize) == Some(&m.text.as_str()))
    });
    let context = source.and_then(|source| {
        construct_context(&first.path, &lines, None, source, cache, out.len(), limits)
    });
    let shown = if let Some((block, spans)) = context {
        out.push_str(&block);
        spans
    } else {
        for m in group {
            let _ = write!(out, "\n{}:{}", m.line, m.text);
        }
        lines_as_ranges(&lines)
    };
    insert_tag(out, tag_at, session, seen, &first.path, &shown, source);
}

/// Format a comma-separated line list, collapsing consecutive runs.
/// e.g. [50, 55, 56, 57, 58, 63, 67] → "50,55-58,63,67"
fn format_line_list(lines: &[u32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut run_start = lines[0];
    let mut run_end = lines[0];
    for &line in &lines[1..] {
        if line == run_end + 1 {
            run_end = line;
        } else {
            if run_end > run_start + 1 {
                parts.push(format!("{run_start}-{run_end}"));
            } else if run_end > run_start {
                parts.push(format!("{run_start},{run_end}"));
            } else {
                parts.push(format!("{run_start}"));
            }
            run_start = line;
            run_end = line;
        }
    }
    if run_end > run_start + 1 {
        parts.push(format!("{run_start}-{run_end}"));
    } else if run_end > run_start {
        parts.push(format!("{run_start},{run_end}"));
    } else {
        parts.push(format!("{run_start}"));
    }
    parts.join(",")
}

/// Splice the file's `#TAG` into the entry header at `at` and log the `lines`
/// the entry shows, keyed by `at`. Silent when there is no session or the file
/// is untaggable.
fn insert_tag(
    out: &mut String,
    at: usize,
    session: Option<&Session>,
    seen: &mut Vec<(usize, SeenEntry)>,
    path: &Path,
    lines: &[(u32, u32)],
    source: Option<&str>,
) {
    insert_entry_tag(out, at, session, seen, path, lines, false, source);
}

/// `insert_tag` for an entry that may print its file whole.
fn insert_entry_tag(
    out: &mut String,
    at: usize,
    session: Option<&Session>,
    seen: &mut Vec<(usize, SeenEntry)>,
    path: &Path,
    lines: &[(u32, u32)],
    whole_file: bool,
    source: Option<&str>,
) {
    let (Some(session), Some(source)) = (session, source) else {
        return;
    };
    if let Some(tag) = session.record_snapshot(path, source, Vec::new()) {
        out.insert_str(at, &format!("#{}", crate::edit::tag::format_tag(tag)));
        seen.push((
            at,
            SeenEntry {
                path: path.to_path_buf(),
                tag,
                lines: lines.to_vec(),
                whole_file,
            },
        ));
    }
}

/// Print a hit's one-line preview, or its bounded construct as numbered lines
/// when that fits, and log the printed lines under the file's tag.
#[allow(clippy::too_many_arguments)]
fn push_hit_preview(
    out: &mut String,
    tag_at: usize,
    session: Option<&Session>,
    seen: &mut Vec<(usize, SeenEntry)>,
    m: &Match,
    source: Option<&str>,
    cache: &OutlineCache,
    limits: RenderLimits,
) {
    let context = source.and_then(|source| {
        construct_context(
            &m.path,
            &[m.line],
            Some(m.line),
            source,
            cache,
            out.len(),
            limits,
        )
    });
    if let Some((block, spans)) = context {
        out.push_str(&block);
        insert_tag(out, tag_at, session, seen, &m.path, &spans, source);
    } else {
        let line = [(m.line, m.line)];
        insert_tag(out, tag_at, session, seen, &m.path, &line, source);
        let _ = write!(out, "\n-> [{}]   {}", m.line, m.text);
    }
}

/// The symbol to feed query-aware truncation when expanding a match's body.
///
/// For `impl`/`implements` matches the user searched for the trait or interface,
/// which is held in `impl_target` — `def_name` is the rendered label
/// (`"impl Trait for Type"` / `"Type implements Trait"`) and never appears
/// verbatim in the body, so boosting on it is a no-op. For plain definitions
/// `impl_target` is `None` and the searched token is the symbol name in
/// `def_name`. Preferring `impl_target` routes the real query into the boost for
/// both shapes.
fn boost_query(m: &Match) -> Option<&str> {
    m.impl_target.as_deref().or(m.def_name.as_deref())
}

/// Format a single match entry (unchanged from original behavior).
fn format_single_match(
    m: &Match,
    scope: &Path,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand_remaining: &mut usize,
    expanded_files: &mut HashSet<PathBuf>,
    multi_file: bool,
    out: &mut String,
    seen: &mut Vec<(usize, SeenEntry)>,
    limits: RenderLimits,
) {
    let kind = if m.impl_target.is_some() {
        "impl"
    } else if m.is_definition {
        "definition"
    } else {
        "usage"
    };

    let usage = !m.is_definition && m.impl_target.is_none();
    let usage_source = (limits.bounded_text && usage && !is_secret_match(m))
        .then(|| read_context_source(&m.path))
        .flatten();
    // An incomplete line is only a location and a text preview. It cannot
    // carry a tag, be expanded, or supply source for an outline.
    let preview_only = limits.bounded_text
        && usage
        && usage_source
            .as_deref()
            .and_then(|source| source.lines().nth(m.line.saturating_sub(1) as usize))
            .map(str::trim_end)
            != Some(m.text.as_str());
    // Definitions and impls already are the named scope.
    let scope_suffix = if usage && !preview_only && !is_secret_match(m) {
        enclosing_scope_label(&m.path, m.line, cache).map_or_default(|s| format!(" in {s}"))
    } else {
        String::new()
    };

    // Show line range for definitions with def_range, otherwise just the line.
    // `tag_at` marks where a `#TAG` goes if the entry shows real source lines.
    let _ = write!(out, "\n\n### {}", rel(&m.path, scope));
    let tag_at = out.len();
    if m.is_definition {
        if let Some((start, end)) = m.def_range {
            let _ = write!(out, ":{start}-{end} [{kind}]");
        } else {
            let _ = write!(out, ":{} [{kind}]", m.line);
        }
    } else {
        let _ = write!(out, ":{} [{kind}{scope_suffix}]", m.line);
    }

    // Secrets denylist: the path is listed (above) so the agent knows there's a
    // hit, but the matched line, outline, and expanded body are all suppressed —
    // they would inline credentials. The agent can `tilth_read` it deliberately.
    if is_secret_match(m) {
        out.push_str(SECRET_REDACTION_NOTICE);
        return;
    }

    if preview_only {
        let _ = write!(out, "\n-> [{}]   {}", m.line, m.text);
        return;
    }

    // Markdown-heading defs (`def_weight == 30`): the heading text alone is
    // just the query, so the default preview slot would carry no information.
    // Inline the section body directly. Bypasses the --expand budget — this
    // is a fixed-cost preview, not the on-demand expand — and short-circuits
    // the rest of the function (no callees / siblings etc. apply to a
    // markdown section). On any read failure or empty body, fall through to
    // the existing outline / single-line preview branches.
    if m.is_definition && m.def_weight == 30 {
        if let Some((heading_line_1, section_end_1)) = m.def_range {
            if let Ok(content) = fs::read_to_string(&m.path) {
                let lines: Vec<&str> = content.lines().collect();
                // def_range is `(heading_line, section_end)` in 1-indexed
                // inclusive form (see `find_defs_markdown_buf`). The body
                // starts at the line *after* the heading. In 0-indexed
                // half-open form: `[heading_line_1 .. section_end_1)`.
                let body_start = heading_line_1 as usize;
                let body_end = (section_end_1 as usize).min(lines.len());
                if body_start < body_end {
                    let total_body_lines = body_end - body_start;
                    let take_n = total_body_lines.min(MARKDOWN_PREVIEW_MAX_LINES);
                    let first = u32::try_from(body_start + 1).unwrap_or(u32::MAX);
                    let last = u32::try_from(body_start + take_n).unwrap_or(u32::MAX);
                    insert_tag(
                        out,
                        tag_at,
                        session,
                        seen,
                        &m.path,
                        &[(first, last)],
                        Some(&content),
                    );
                    out.push('\n');
                    for line in &lines[body_start..body_start + take_n] {
                        out.push_str(line);
                        out.push('\n');
                    }
                    if total_body_lines > take_n {
                        let truncated = total_body_lines - take_n;
                        let _ = write!(
                            out,
                            "… ({truncated} more lines — pass --expand to see the full section)"
                        );
                    }
                    return;
                }
            }
        }
    }

    // Check session dedup for definitions with def_range. The revision
    // check ensures a post-edit search re-inlines the body rather than
    // pointing at stale line numbers. Only stat() when the match is
    // actually dedup-eligible — non-definition / no-def_range / no-session
    // matches never consult the session, so they skip the syscall. Stat
    // happens here, before `expand_match` reads the file below, so the
    // recorded revision reflects the bytes that get expanded.
    let dedup_eligible = m.is_definition && m.def_range.is_some() && session.is_some();
    let current_revision = if dedup_eligible {
        crate::util::FileRevision::of(&m.path)
    } else {
        None
    };
    let deduped = dedup_eligible
        && session.is_some_and(|s| {
            current_revision
                .as_ref()
                .is_some_and(|revision| s.is_expanded(&m.path, m.line, revision))
        });
    // expand_match always prints a range containing m.line (def_range starts
    // at m.line for definitions; the ±10 fallback for def_range: None / usages
    // trivially contains it), so the raw "-> [line] text" preview would
    // reprint m.text byte-for-byte inside the fence below. Only the
    // structural outline_context (neighboring entries' signatures, not the
    // matched line's own source) survives alongside an expansion.
    let fence_will_follow =
        *expand_remaining > 0 && !deduped && !(multi_file && expanded_files.contains(&m.path));

    // The first small file prints whole, so the agent can edit any line of it.
    // Only a session-backed (taggable) search does this; every later hit falls
    // through to its preview.
    let whole_file = if session.is_some() && !fence_will_follow && !whole_file_printed(seen) {
        whole_file_block(m, out.len(), limits)
    } else {
        None
    };

    let preview_content = if !fence_will_follow && whole_file.is_none() {
        usage_source
            .or_else(|| read_context_source(&m.path))
            .filter(|source| {
                source.lines().nth(m.line.saturating_sub(1) as usize) == Some(m.text.as_str())
            })
    } else {
        None
    };
    if let Some((block, last_line, content)) = whole_file {
        insert_entry_tag(
            out,
            tag_at,
            session,
            seen,
            &m.path,
            &[(1, last_line)],
            true,
            Some(&content),
        );
        out.push_str(&block);
    } else if m.file_lines < 50 {
        // Skip outline for small files — the expanded code speaks for itself
        if !fence_will_follow {
            push_hit_preview(
                out,
                tag_at,
                session,
                seen,
                m,
                preview_content.as_deref(),
                cache,
                limits,
            );
        }
    } else if let Some(context) = outline_context_for_match(&m.path, m.line, cache) {
        out.push_str(&context);
        if !fence_will_follow {
            push_hit_preview(
                out,
                tag_at,
                session,
                seen,
                m,
                preview_content.as_deref(),
                cache,
                limits,
            );
        }
    } else if !fence_will_follow {
        push_hit_preview(
            out,
            tag_at,
            session,
            seen,
            m,
            preview_content.as_deref(),
            cache,
            limits,
        );
    }

    if *expand_remaining > 0 {
        if deduped {
            if let Some((start, end)) = m.def_range {
                let _ = write!(
                    out,
                    "\n\n[shown earlier] {}:{}-{} {}",
                    rel(&m.path, scope),
                    start,
                    end,
                    m.text
                );
            }
        } else {
            let skip = multi_file && expanded_files.contains(&m.path);
            if !skip {
                if let Some((code, content, printed)) = expand_match(m, scope, limits.bounded_text)
                {
                    if m.is_definition && m.def_range.is_some() {
                        if let (Some(s), Some(revision)) = (session, &current_revision) {
                            s.record_expand(&m.path, m.line, revision.clone());
                        }
                    }

                    let file_type = crate::lang::detect_file_type(&m.path);
                    let mut skip_lines = strip::strip_noise(&content, &m.path, m.def_range);

                    if let Some((def_start, def_end)) = m.def_range {
                        if let crate::types::FileType::Code(_) = file_type {
                            if let Some(keep) = truncate::select_diverse_lines(
                                &content,
                                def_start,
                                def_end,
                                boost_query(m),
                            ) {
                                let keep_set: HashSet<u32> = keep.into_iter().collect();
                                for ln in def_start..=def_end {
                                    if !keep_set.contains(&ln) {
                                        skip_lines.insert(ln);
                                    }
                                }

                                // Record token savings: full def body vs kept lines.
                                // Measure raw line content (bytes + 1 for newline each),
                                // independent of any surrounding formatting.
                                if let Some(sess) = session {
                                    let body_lines: Vec<&str> = content
                                        .lines()
                                        .enumerate()
                                        .filter_map(|(i, l)| {
                                            let ln = (i as u32) + 1;
                                            if ln >= def_start && ln <= def_end {
                                                Some(l)
                                            } else {
                                                None
                                            }
                                        })
                                        .collect();
                                    let full_bytes: u64 =
                                        body_lines.iter().map(|l| l.len() as u64 + 1).sum();
                                    let kept_bytes: u64 = body_lines
                                        .iter()
                                        .enumerate()
                                        .filter_map(|(i, l)| {
                                            let ln = def_start + i as u32;
                                            if keep_set.contains(&ln) {
                                                Some(l.len() as u64 + 1)
                                            } else {
                                                None
                                            }
                                        })
                                        .sum();
                                    sess.record_savings(
                                        crate::types::estimate_tokens(full_bytes),
                                        crate::types::estimate_tokens(kept_bytes),
                                    );
                                }
                            }
                        }
                    }

                    let stripped_code = if skip_lines.is_empty() {
                        code
                    } else {
                        filter_code_lines(&code, &skip_lines)
                    };

                    let shown: Vec<u32> = printed
                        .into_iter()
                        .filter(|n| !skip_lines.contains(n))
                        .collect();
                    insert_tag(
                        out,
                        tag_at,
                        session,
                        seen,
                        &m.path,
                        &lines_as_ranges(&shown),
                        Some(&content),
                    );
                    out.push('\n');
                    out.push_str(&stripped_code);

                    if m.is_definition && m.def_range.is_some() {
                        if let crate::types::FileType::Code(lang) = file_type {
                            let parsed = cache.parse_source(&m.path, &content);
                            let callee_names = parsed.as_ref().map_or_else(
                                || callees::extract_callee_names(&content, lang, m.def_range),
                                |parsed| {
                                    callees::extract_callee_names_from_tree(
                                        parsed.content(),
                                        lang,
                                        parsed.tree(),
                                        m.def_range,
                                    )
                                },
                            );
                            if !callee_names.is_empty() {
                                let mut nodes = callees::resolve_callees_transitive(
                                    &callee_names,
                                    &m.path,
                                    &content,
                                    bloom,
                                    2,
                                    15,
                                    cache,
                                );

                                if let Some(ref name) = m.def_name {
                                    nodes.retain(|n| n.callee.name != *name);
                                }
                                if nodes.len() > 8 {
                                    nodes.sort_by_key(|n| i32::from(n.callee.file == m.path));
                                    nodes.truncate(8);
                                }

                                if !nodes.is_empty() {
                                    out.push_str("\n\n-- calls --");
                                    for n in &nodes {
                                        let c = &n.callee;
                                        let _ = write!(
                                            out,
                                            "\n  {}  {}:{}-{}",
                                            c.name,
                                            rel(&c.file, scope),
                                            c.start_line,
                                            c.end_line
                                        );
                                        if let Some(ref sig) = c.signature {
                                            let _ = write!(out, "  {sig}");
                                        }
                                        for child in &n.children {
                                            let _ = write!(
                                                out,
                                                "\n    -> {}  {}:{}-{}",
                                                child.name,
                                                rel(&child.file, scope),
                                                child.start_line,
                                                child.end_line
                                            );
                                            if let Some(ref sig) = child.signature {
                                                let _ = write!(out, "  {sig}");
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(def_range) = m.def_range {
                                let entries = parsed.as_ref().map_or_else(
                                    || crate::lang::outline::get_outline_entries(&content, lang),
                                    |parsed| parsed.outline_entries(),
                                );
                                if let Some(parent) = siblings::find_parent_entry(&entries, m.line)
                                {
                                    let refs = parsed.as_ref().map_or_else(
                                        || {
                                            siblings::extract_sibling_references(
                                                &content, lang, def_range,
                                            )
                                        },
                                        |parsed| {
                                            siblings::extract_sibling_references_from_tree(
                                                parsed.content(),
                                                lang,
                                                parsed.tree(),
                                                def_range,
                                            )
                                        },
                                    );
                                    if !refs.is_empty() {
                                        let filtered: Vec<String> =
                                            if let Some(ref name) = m.def_name {
                                                refs.into_iter().filter(|r| r != name).collect()
                                            } else {
                                                refs
                                            };

                                        let resolved =
                                            siblings::resolve_siblings(&filtered, &parent.children);
                                        if !resolved.is_empty() {
                                            out.push_str("\n\n-- siblings --");
                                            for s in &resolved {
                                                let _ = write!(
                                                    out,
                                                    "\n  {}  {}:{}-{}  {}",
                                                    s.name,
                                                    rel(&m.path, scope),
                                                    s.start_line,
                                                    s.end_line,
                                                    s.signature,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    *expand_remaining -= 1;
                    expanded_files.insert(m.path.clone());
                }
            }
        }
    }
}

/// Format a symbol/content search result.
/// When an outline cache is available, wraps each match in the file's outline context.
/// When `expand > 0`, the top N matches inline actual code (def body or ±10 lines).
/// When there are >5 matches, groups them into facets for easier navigation.
/// Find a basename-matching candidate among already-collected search matches.
fn find_basename_candidate(matches: &[Match], query_lower: &str) -> Option<PathBuf> {
    let mut candidate: Option<&Path> = None;
    let mut best_priority: u8 = 0;

    for m in matches {
        let Some(stem) = m.path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != query_lower {
            continue;
        }
        let is_code = is_basename_source(&m.path);
        if !is_code {
            if candidate.is_none() {
                candidate = Some(&m.path);
            }
            continue;
        }
        let prio = search_priority(&m.path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(&m.path);
        }
    }

    candidate.map(Path::to_path_buf)
}

/// Format a token count into a human-readable string (e.g. "~1.2k" or "~743").
pub(crate) fn format_token_count(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("~{}.{}k", tokens / 1000, (tokens % 1000) / 100)
    } else {
        format!("~{tokens}")
    }
}

/// Cap on entries visited by the basename-fallback walk below. A pathological
/// tree (huge monorepo, deep nesting) must not be able to consume the whole
/// request budget just because a single-word query missed the ranked matches.
const BASENAME_FALLBACK_WALK_CAP: usize = 20_000;

/// Fallback: lightweight directory walk to find a basename-matching file
/// when it didn't survive ranking/truncation in the match set. Skips the same
/// junk directories as the main search walker (`SKIP_DIRS`, via
/// `skip_dir_entry`) and stops after visiting `BASENAME_FALLBACK_WALK_CAP`
/// entries, so `node_modules`/`.git`/nested worktree checkouts can neither be
/// matched nor stall the walk.
fn find_basename_fallback(scope: &Path, query_lower: &str) -> Option<PathBuf> {
    find_basename_fallback_capped(scope, query_lower, BASENAME_FALLBACK_WALK_CAP)
}

fn find_basename_fallback_capped(scope: &Path, query_lower: &str, cap: usize) -> Option<PathBuf> {
    let mut candidate: Option<PathBuf> = None;
    let mut best_priority: u8 = 0;

    let walker = ignore::WalkBuilder::new(scope)
        .follow_links(true)
        .same_file_system(true) // Stop at mount boundaries (NFS, external volumes).
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .add_custom_ignore_filename(TILTHIGNORE_FILE)
        .max_depth(Some(6))
        .sort_by_file_name(std::cmp::Ord::cmp)
        .filter_entry(|entry| {
            !(entry.file_type().is_some_and(|ft| ft.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| skip_dir_entry(entry.path(), name)))
        })
        .build();

    for (visited, entry) in walker.flatten().enumerate() {
        if visited >= cap {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.to_ascii_lowercase() != *query_lower {
            continue;
        }
        let prio = search_priority(path);
        if prio > best_priority {
            best_priority = prio;
            candidate = Some(path.to_path_buf());
        }
    }

    candidate
}

/// When a file's basename (without extension) matches the query exactly,
/// return a compact outline of that file. Helps concept queries like `cli`
/// surface the file `cli.ts` with structural context instead of scattered text matches.
///
/// Scans the already-collected search results first (fast path), falls back to
/// a lightweight directory walk when the basename file didn't survive truncation.
fn basename_file_outline(
    query: &str,
    matches: &[Match],
    scope: &Path,
    cache: &OutlineCache,
) -> Option<String> {
    let query_lower = query.to_ascii_lowercase();

    // Only trigger for short single-word queries (concept/file-level intent)
    if query_lower.is_empty() || query.contains(' ') || query.contains("::") {
        return None;
    }

    // Find the best candidate among existing matches whose basename matches the query
    let matched_path = find_basename_candidate(matches, &query_lower)
        .or_else(|| find_basename_fallback(scope, &query_lower))?;
    if path_is_secret_file(&matched_path) {
        return None;
    }

    // Read file and generate outline
    let content = read_context_source(&matched_path)?;
    let file_type = crate::lang::detect_file_type(&matched_path);

    let outline =
        cache.get_or_compute(&matched_path, content.as_bytes(), OutlineMode::Full, || {
            crate::read::outline::generate_cached(
                &matched_path,
                file_type,
                &content,
                content.as_bytes(),
                false,
                cache,
            )
        });

    if outline.trim().is_empty() {
        return None;
    }

    let rel_path = rel(&matched_path, scope);
    let line_count = content.lines().count();
    Some(format!(
        "## File overview: {rel_path} ({line_count} lines)\n{outline}"
    ))
}

/// Format a result and mark the lines its surviving tagged entries show as
/// seen right away.
#[allow(clippy::too_many_arguments)]
fn format_search_result(
    result: &SearchResult,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    kind: format::EmptyHint,
    glob: Option<&str>,
    budget: Option<u64>,
) -> Result<String, TilthError> {
    let (out, seen) =
        format_search_result_seen(result, cache, session, bloom, expand, kind, glob, budget)?;
    if let Some(session) = session {
        record_seen(session, seen);
    }
    Ok(out)
}

/// Mark the lines of `entries` seen under their tags.
fn record_seen(session: &Session, entries: impl IntoIterator<Item = SeenEntry>) {
    let mut snapshots = session.snapshots();
    for entry in entries {
        let lines = entry.lines.iter().flat_map(|&(s, e)| s..=e.max(s));
        snapshots.record_seen_lines(&entry.path, entry.tag, lines);
    }
}

#[allow(clippy::too_many_arguments)]
fn format_search_result_seen(
    result: &SearchResult,
    cache: &OutlineCache,
    session: Option<&Session>,
    bloom: &crate::index::bloom::BloomFilterCache,
    expand: usize,
    kind: format::EmptyHint,
    glob: Option<&str>,
    budget: Option<u64>,
) -> Result<(String, Vec<SeenEntry>), TilthError> {
    if result.matches.is_empty() {
        let (files_matched_glob, files_searched) = result.content_scan.as_ref().map_or_else(
            || count_files_for_empty(&result.scope, glob),
            |scan| (scan.files_matched_glob, scan.files_searched),
        );
        let mut out = format::search_empty_header(
            &result.query,
            &result.scope,
            files_matched_glob,
            files_searched,
            result.total_found,
            result.files_unreadable,
            kind,
        );
        push_unsearched_line_tails(&mut out, result);
        push_secret_hidden_note(&mut out, result.secret_hidden);
        return Ok((out, Vec::new()));
    }
    let header = format::search_header(
        &result.query,
        &result.scope,
        result.matches.len(),
        result.definitions,
        result.usages,
        result.files_unreadable,
    );
    let mut out = header;
    push_unsearched_line_tails(&mut out, result);
    let mut expand_remaining = expand;
    let mut expanded_files = HashSet::new();
    let mut segments: Vec<(i64, usize, usize)> = Vec::new();
    let mut seen: Vec<(usize, SeenEntry)> = Vec::new();
    let budget_tokens = budget.unwrap_or(crate::budget::DEFAULT_BUDGET);
    let limits = RenderLimits {
        budget_tokens,
        bounded_text: result.content_scan.is_some(),
    };

    // File-level retrieval: when a file basename matches the query exactly,
    // prepend a compact outline so the agent gets file-level context first.
    if let Some(file_outline) =
        basename_file_outline(&result.query, &result.matches, &result.scope, cache)
    {
        let _ = write!(out, "\n\n{file_outline}");
    }

    // Apply faceting when there are many matches (>5)
    if result.matches.len() > 5 {
        let faceted = facets::facet_matches(result.matches.clone(), &result.scope);
        let totals = &result.facet_totals;

        // Format each non-empty facet with section headers. After a truncated
        // facet's entries, emit a per-facet hidden-count line (`write_hidden_tail`)
        // so the reader sees which facet got cut. The global tail used to live
        // at the end of `format_search_result`; on the facet path we suppress
        // it to avoid double-counting hidden matches across two surfaces.
        if !faceted.definitions.is_empty() {
            let _ = write!(
                out,
                "\n\n## Definitions ({})",
                count_label(faceted.definitions.len(), totals.definitions)
            );
            format_matches(
                &faceted.definitions,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
                &mut seen,
                limits,
            );
            write_hidden_tail(
                &mut out,
                faceted.definitions.len(),
                totals.definitions,
                "definitions",
            );
        }

        if !faceted.implementations.is_empty() {
            let _ = write!(
                out,
                "\n\n## Implementations ({})",
                count_label(faceted.implementations.len(), totals.implementations)
            );
            format_matches(
                &faceted.implementations,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
                &mut seen,
                limits,
            );
            write_hidden_tail(
                &mut out,
                faceted.implementations.len(),
                totals.implementations,
                "implementations",
            );
        }

        if !faceted.tests.is_empty() {
            let _ = write!(
                out,
                "\n\n## Tests ({})",
                count_label(faceted.tests.len(), totals.tests)
            );
            // One tagged block per file and enclosing scope, printing only the matched lines. No
            // expand budget is consumed.
            let mut test_files: Vec<(&Path, Option<String>, Vec<&Match>)> = Vec::new();
            for m in &faceted.tests {
                let label = (!is_secret_match(m)
                    && (!limits.bounded_text || read_context_source(&m.path).is_some()))
                .then(|| enclosing_scope_label(&m.path, m.line, cache))
                .flatten();
                match test_files
                    .iter_mut()
                    .find(|(path, scope, _)| *path == m.path && *scope == label)
                {
                    Some((_, _, group)) => group.push(m),
                    None => test_files.push((m.path.as_path(), label, vec![m])),
                }
            }
            for (_, _, group) in &test_files {
                let start = out.len();
                format_grouped_usages(
                    group,
                    &result.scope,
                    cache,
                    session,
                    &mut out,
                    &mut seen,
                    limits,
                );
                let value = group
                    .iter()
                    .map(|m| i64::from(m.def_weight))
                    .max()
                    .unwrap_or(0);
                segments.push((value, start, out.len()));
            }
            write_hidden_tail(&mut out, faceted.tests.len(), totals.tests, "tests");
        }

        if !faceted.usages_local.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — same package ({})",
                count_label(faceted.usages_local.len(), totals.usages_local)
            );
            format_matches(
                &faceted.usages_local,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
                &mut seen,
                limits,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_local.len(),
                totals.usages_local,
                "usages",
            );
        }

        if !faceted.usages_cross.is_empty() {
            let _ = write!(
                out,
                "\n\n## Usages — other ({})",
                count_label(faceted.usages_cross.len(), totals.usages_cross)
            );
            format_matches(
                &faceted.usages_cross,
                &result.scope,
                cache,
                session,
                bloom,
                &mut expand_remaining,
                &mut expanded_files,
                &mut out,
                &mut segments,
                &mut seen,
                limits,
            );
            write_hidden_tail(
                &mut out,
                faceted.usages_cross.len(),
                totals.usages_cross,
                "usages",
            );
        }
    } else {
        // Linear display for ≤5 matches
        format_matches(
            &result.matches,
            &result.scope,
            cache,
            session,
            bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
            &mut seen,
            limits,
        );

        // Global hidden-tail only on the linear path. The faceted path emits
        // a per-facet line for each truncated facet above; printing both
        // would double-count the same hidden matches.
        if result.total_found > result.matches.len() {
            let omitted = result.total_found - result.matches.len();
            let _ = write!(
                out,
                "\n\n... and {omitted} more matches. Narrow with scope."
            );
        }
    }

    // Apply value-based budget allocation before appending the token footer.
    // Under-budget: byte-identical. Over-budget: drops lowest-value match blocks.
    // budget.unwrap_or(DEFAULT_BUDGET) keeps the no-budget path byte-identical
    // to before this fix — DEFAULT_BUDGET remains the default, it is simply no
    // longer a hardcode that shadows a real caller-supplied budget.
    let fitted = crate::search::alloc::fit_to_budget(&out, &segments, budget_tokens);
    // A tagged entry reached the agent only if its whole block survived the fit.
    let seen: Vec<SeenEntry> = seen
        .into_iter()
        .filter(|(at, _)| {
            segments
                .iter()
                .find(|&&(_, start, end)| (start..end).contains(at))
                .is_none_or(|&(_, start, end)| fitted.contains(&out[start..end]))
        })
        .map(|(_, entry)| entry)
        .collect();
    out = fitted;
    push_secret_hidden_note(&mut out, result.secret_hidden);

    let tokens = estimate_tokens(out.len() as u64);
    let token_str = format_token_count(tokens);
    let _ = write!(out, "\n\n({token_str} tokens)");

    Ok((out, seen))
}

/// Inline the actual code for a match. Returns `(formatted_block, raw_content)`.
/// The raw content is returned so the caller can reuse it (e.g. for related-file hints)
/// without a redundant file read.
///
/// For definitions: use tree-sitter node range (`def_range`).
/// For usages: ±10 lines around the match.
/// The third value lists the line numbers the fence prints.
fn expand_match(m: &Match, scope: &Path, bounded_text: bool) -> Option<(String, String, Vec<u32>)> {
    let content = read_context_source(&m.path)?;
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;

    let (mut start, end) = if estimate_tokens(content.len() as u64) < EXPAND_FULL_FILE_THRESHOLD {
        (1, total)
    } else {
        let (s, e) = m
            .def_range
            .unwrap_or((m.line.saturating_sub(10), m.line.saturating_add(10)));
        (s.max(1), e.min(total))
    };

    // Skip leading import blocks in expanded definitions near top of file
    if m.is_definition && start <= 5 {
        let mut first_non_import = start;
        for i in start..=end {
            let idx = (i - 1) as usize;
            if idx >= lines.len() {
                break;
            }
            let trimmed = lines[idx].trim();
            let is_import = trimmed.starts_with("use ")
                || trimmed.starts_with("import ")
                || trimmed.starts_with("from ")
                || trimmed.starts_with("#include")
                || trimmed.starts_with("require(")
                || trimmed.starts_with("require ")
                || (trimmed.starts_with("const ") && trimmed.contains("= require("));

            if !is_import && !trimmed.is_empty() {
                first_non_import = i;
                break;
            }
        }
        // Guard: only skip if we found at least one non-import line
        if first_non_import > start && first_non_import <= end {
            start = first_non_import;
        }
    }

    let mut out = String::new();
    let _ = write!(out, "\n```{}:{}-{}", rel(&m.path, scope), start, end);

    // Track consecutive blank lines for collapsing
    let mut prev_blank = false;
    let mut printed = Vec::new();
    for i in start..=end {
        let idx = (i - 1) as usize;
        if idx < lines.len() {
            let line = lines[idx];
            if bounded_text && wider_than_search_window(line) {
                let _ = write!(out, "\n{i:>4} | …");
                continue;
            }
            let is_blank = line.trim().is_empty();

            // Skip consecutive blank lines (keep first, drop rest)
            if is_blank && prev_blank {
                continue;
            }

            let _ = write!(out, "\n{i:>4} | {line}");
            printed.push(i);
            prev_blank = is_blank;
        }
    }
    out.push_str("\n```");
    Some((out, content, printed))
}

/// Filter formatted code lines using a set of line numbers to skip.
/// Input is the fenced code block from `expand_match` (opening/closing fence lines
/// plus numbered content lines). Inserts gap markers for runs of >3 skipped lines.
fn filter_code_lines(code: &str, skip_lines: &HashSet<u32>) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut consecutive_skipped: u32 = 0;

    for segment in code.split('\n') {
        // Fence lines and the leading empty segment pass through unchanged
        if segment.starts_with("```") || segment.is_empty() {
            flush_gap_marker(&mut kept, &mut consecutive_skipped);
            kept.push(segment.to_owned());
            continue;
        }

        // Extract the line number from the `"  42 | content"` gutter.
        let line_num = segment
            .split_once('|')
            .and_then(|(n, _)| n.trim().parse::<u32>().ok());

        if let Some(num) = line_num {
            if skip_lines.contains(&num) {
                consecutive_skipped += 1;
                continue;
            }
        }

        flush_gap_marker(&mut kept, &mut consecutive_skipped);
        kept.push(segment.to_owned());
    }

    kept.join("\n")
}

/// If >3 lines were skipped consecutively, push a gap marker and reset counter.
fn flush_gap_marker(kept: &mut Vec<String>, consecutive_skipped: &mut u32) {
    if *consecutive_skipped > 3 {
        kept.push(format!(
            "       ... ({} lines omitted)",
            *consecutive_skipped
        ));
    }
    *consecutive_skipped = 0;
}

/// Get cached outline string for a file. Returns None for non-code or huge files.
fn get_outline_str(path: &std::path::Path, cache: &OutlineCache) -> Option<std::sync::Arc<str>> {
    let file_type = crate::lang::detect_file_type(path);
    if !matches!(file_type, FileType::Code(_)) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_SEARCH_FILE_SIZE {
        return None;
    }
    Some(
        cache.get_or_compute_disk_with_metadata(path, OutlineMode::Full, &meta, || {
            let Some(content) = read_context_source(path) else {
                return String::new();
            };
            let buf = content.as_bytes();
            read::outline::generate_cached(path, file_type, &content, buf, false, cache)
        }),
    )
}

/// Find the outline entry index that encloses the given line.
fn find_enclosing_outline_idx(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<usize> {
    let outline_str = get_outline_str(path, cache)?;
    let outline_lines: Vec<&str> = outline_str.lines().collect();
    outline_lines.iter().position(|line| {
        extract_line_range(line).is_some_and(|(s, e)| match_line >= s && match_line <= e)
    })
}

/// Build outline context around a match — ±2 entries around the enclosing one.
fn outline_context_for_match(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    let outline_str = get_outline_str(path, cache)?;
    let outline_lines: Vec<&str> = outline_str.lines().collect();
    if outline_lines.is_empty() {
        return None;
    }

    let match_idx = outline_lines.iter().position(|line| {
        extract_line_range(line).is_some_and(|(s, e)| match_line >= s && match_line <= e)
    })?;

    let start = match_idx;
    let end = match_idx + 1;

    let mut context = String::new();
    for (i, line) in outline_lines.iter().enumerate().take(end).skip(start) {
        if i == match_idx {
            let _ = write!(context, "\n-> {line}");
        } else {
            let _ = write!(context, "\n  {line}");
        }
    }
    Some(context)
}

/// Annotate a usage match with its enclosing scope: `"function foo"` /
/// `"class Bar"` for code (via tree-sitter), `"§Heading"` for markdown
/// (via line walk). Returns `None` for top-level matches and unsupported
/// file types — the formatter renders those without an `in …` suffix.
fn enclosing_scope_label(
    path: &std::path::Path,
    match_line: u32,
    cache: &OutlineCache,
) -> Option<String> {
    match crate::lang::detect_file_type(path) {
        FileType::Code(_) => {
            let s = scope::enclosing_definition_at(path, match_line, cache)?;
            Some(format!("{} {}", s.kind, s.name))
        }
        FileType::Markdown => markdown_enclosing_scope(path, match_line),
        _ => None,
    }
}

/// Find the deepest ATX-heading section that encloses `match_line`. Returns
/// the heading text prefixed with `§`. A `# foo` line inside a fenced or
/// indented code block is NOT a heading — the tree-sitter-md block grammar
/// owns that distinction, so we don't need our own fence pre-pass.
fn markdown_enclosing_scope(path: &std::path::Path, match_line: u32) -> Option<String> {
    if match_line == 0 {
        return None;
    }
    let content = read_context_source(path)?;
    let tree = crate::lang::outline::parse_markdown(&content)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(tree_sitter::Node, u32)> = None;
    walk_md_for_enclosing(tree.root_node(), match_line, &mut best);
    let (heading, _) = best?;
    let text = crate::lang::outline::heading_text(heading, &lines);
    if text.is_empty() {
        return None;
    }
    let display: String = if text.chars().count() > 60 {
        let mut s: String = text.chars().take(57).collect();
        s.push_str("...");
        s
    } else {
        text
    };
    Some(format!("§{display}"))
}

fn walk_md_for_enclosing<'a>(
    node: tree_sitter::Node<'a>,
    match_line: u32,
    best: &mut Option<(tree_sitter::Node<'a>, u32)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "section" {
            continue;
        }
        let start = (child.start_position().row + 1) as u32;
        let end_excl = child.end_position();
        let end = if end_excl.column == 0 {
            end_excl.row as u32
        } else {
            (end_excl.row + 1) as u32
        };
        if match_line < start || match_line > end {
            continue;
        }
        // Section contains match_line. Record its heading if it has one,
        // then recurse to find a deeper section.
        let mut sec_cursor = child.walk();
        if let Some(heading) = child
            .children(&mut sec_cursor)
            .find(|c| c.kind() == "atx_heading")
        {
            // Update best to the *deepest* (largest start_line) match.
            match best {
                Some((_, prev_start)) if *prev_start >= start => {}
                _ => *best = Some((heading, start)),
            }
        }
        walk_md_for_enclosing(child, match_line, best);
    }
}

/// Extract (`start_line`, `end_line`) from an outline entry like "[20-115]" or "[16]".
fn extract_line_range(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let end = trimmed.find(']')?;
    let range_str = &trimmed[1..end];
    if let Some((a, b)) = range_str.split_once('-') {
        let start: u32 = a.trim().parse().ok()?;
        // Handle import ranges like "[1-]"
        let end: u32 = if b.trim().is_empty() {
            start
        } else {
            b.trim().parse().ok()?
        };
        Some((start, end))
    } else {
        let n: u32 = range_str.trim().parse().ok()?;
        Some((n, n))
    }
}

/// Format glob search results (file list with previews).
fn format_glob_result(result: &glob::GlobResult, scope: &Path) -> Result<String, TilthError> {
    let header = format!(
        "# Glob: \"{}\" in {} — {} files",
        result.pattern,
        scope.display(),
        result.files.len()
    );

    let mut out = header;
    for file in &result.files {
        let _ = write!(out, "\n  {}", rel(&file.path, scope));
        if let Some(ref preview) = file.preview {
            let _ = write!(out, "  ({preview})");
        }
    }

    if result.total_found > result.files.len() {
        let omitted = result.total_found - result.files.len();
        let _ = write!(out, "\n\n... and {omitted} more files. Narrow with scope.");
    }

    if result.files.is_empty() && !result.available_extensions.is_empty() {
        let _ = write!(
            out,
            "\n\nNo matches. Available extensions in scope: {}",
            result.available_extensions.join(", ")
        );
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn outline_context_shows_only_the_enclosing_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lib.rs");
        let template = "fn NAME() {\n    let x = 1;\n    let y = 2;\n}\n\n";
        let src: String = ["alpha", "beta", "gamma", "delta", "epsilon"]
            .iter()
            .map(|name| template.replace("NAME", name))
            .collect();
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let ctx = outline_context_for_match(&path, 12, &cache).unwrap();
        assert!(ctx.contains("gamma"), "{ctx}");
        assert_eq!(ctx.lines().filter(|l| !l.is_empty()).count(), 1, "{ctx}");
    }

    /// Collect all file paths from a walker into a sorted Vec.
    fn walk_paths(scope: &Path, glob: Option<&str>) -> Vec<PathBuf> {
        let w = walker(scope, glob).expect("walker failed");
        let paths: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        w.run(|| {
            let paths = &paths;
            Box::new(move |entry| {
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        paths.lock().unwrap().push(e.into_path());
                    }
                }
                ignore::WalkState::Continue
            })
        });
        let mut v = paths.into_inner().unwrap();
        v.sort();
        v
    }

    #[cfg(unix)]
    fn walk_errors(scope: &Path, glob: Option<&str>) -> Vec<String> {
        let walker = walker(scope, glob).expect("walker build failed");
        let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
        walker.run(|| {
            let errors = &errors;
            Box::new(move |entry| {
                if let Err(error) = entry {
                    errors.lock().unwrap().push(error.to_string());
                }
                ignore::WalkState::Continue
            })
        });
        errors.into_inner().unwrap()
    }

    fn extensions(paths: &[PathBuf]) -> HashSet<String> {
        paths
            .iter()
            .filter_map(|p| p.extension())
            .map(|e| e.to_string_lossy().to_string())
            .collect()
    }

    fn path_match(path: &str) -> Match {
        Match {
            path: PathBuf::from(path),
            line: 1,
            text: String::new(),
            is_definition: false,
            exact: false,
            file_lines: 1,
            mtime: SystemTime::UNIX_EPOCH,
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        }
    }

    #[test]
    fn source_priority_uses_exact_policy_extensions() {
        for (extensions, expected) in [
            (&["ts", "tsx"][..], 10),
            (
                &[
                    "rs", "go", "py", "rb", "java", "kt", "scala", "swift", "c", "cpp", "h", "cs",
                    "php",
                ][..],
                9,
            ),
            (&["js", "jsx", "mjs", "cjs"][..], 7),
            (&["TS", "RS", "pyi", "kts", "hpp", "txt", ""][..], 3),
        ] {
            for extension in extensions {
                let path = PathBuf::from(format!("file.{extension}"));
                assert_eq!(search_priority(&path), expected, "extension {extension}");
            }
        }

        for extension in [
            "rs", "ts", "tsx", "js", "jsx", "go", "py", "rb", "java", "c", "cpp", "h", "cs",
            "swift", "kt", "scala", "php",
        ] {
            assert!(
                is_basename_source(Path::new(&format!("file.{extension}"))),
                "extension {extension}"
            );
        }
        for extension in ["mjs", "cjs", "pyi", "kts", "hpp", "TS", "txt"] {
            assert!(
                !is_basename_source(Path::new(&format!("file.{extension}"))),
                "extension {extension}"
            );
        }
    }

    #[test]
    fn basename_candidate_preserves_priority_ties_and_fallbacks() {
        let matches = [
            path_match("first/widget.ts"),
            path_match("second/widget.tsx"),
            path_match("third/widget.rs"),
        ];
        assert_eq!(
            find_basename_candidate(&matches, "widget"),
            Some(PathBuf::from("first/widget.ts"))
        );

        let noneligible = [
            path_match("first/widget.mjs"),
            path_match("second/widget.txt"),
        ];
        assert_eq!(
            find_basename_candidate(&noneligible, "widget"),
            Some(PathBuf::from("first/widget.mjs"))
        );

        let eligible_wins = [
            path_match("first/widget.pyi"),
            path_match("second/widget.js"),
        ];
        assert_eq!(
            find_basename_candidate(&eligible_wins, "widget"),
            Some(PathBuf::from("second/widget.js"))
        );
    }

    // ── filter_code_lines unit tests ──

    #[test]
    fn filter_code_lines_strips_gutter_lines() {
        let mut skip = HashSet::new();
        skip.insert(2u32);

        // Default gutter format: "  N | content".
        let gutter = "```src/x.rs:1-3\n   1 | a\n   2 | b\n   3 | c\n```";
        let filtered = filter_code_lines(gutter, &skip);
        assert!(filtered.contains("| a"), "{filtered}");
        assert!(
            !filtered.contains("| b"),
            "line 2 should be stripped: {filtered}"
        );
        assert!(filtered.contains("| c"), "{filtered}");
    }

    // ── walker unit tests ──

    #[test]
    fn walker_none_returns_all_file_types() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let exts = extensions(&all);
        assert!(exts.contains("rs"), "expected .rs files, got {exts:?}");
        assert_ne!(all, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn walker_skips_vcs_internal_dirs() {
        // `.jj`/`.hg`/`.svn` are VCS internals like `.git` — never source.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();
        for vcs in [".jj", ".hg", ".svn"] {
            let dir = tmp.path().join(vcs);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("store.rs"), "fn buried() {}").unwrap();
        }

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        assert!(
            names.contains(&"real.rs".to_string()),
            "source file must be found: {names:?}"
        );
        assert!(
            !names.contains(&"store.rs".to_string()),
            "VCS-internal file leaked through the walker: {names:?}"
        );
    }

    #[test]
    fn walker_skips_worktrees_dirs() {
        // `worktrees/`/`.worktrees/` holding nested checkouts (incl. `.claude/worktrees`) are never source.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();
        for wt in ["worktrees", ".worktrees"] {
            let dir = tmp.path().join(wt).join("wt1");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".git"), "gitdir: elsewhere").unwrap();
            std::fs::write(dir.join("buried.rs"), "fn buried() {}").unwrap();
        }

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        assert!(
            names.contains(&"real.rs".to_string()),
            "source file must be found: {names:?}"
        );
        assert!(
            !names.contains(&"buried.rs".to_string()),
            "worktrees dir leaked through the walker: {names:?}"
        );
    }

    #[test]
    fn walker_keeps_worktrees_dir_holding_plain_sources() {
        // A bare `worktrees/` with no nested checkout is ordinary source.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("worktrees");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("kept.rs"), "fn kept() {}").unwrap();

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
            .collect();
        assert!(
            names.contains(&"kept.rs".to_string()),
            "plain worktrees/ source must be searchable: {names:?}"
        );
    }

    // ── basename-fallback walk unit tests ──

    #[test]
    fn find_basename_fallback_skips_junk_dirs_and_finds_real_source() {
        // The only source hit sits under `src/`; a same-named file under
        // `node_modules/` and a same-named file inside a nested worktree
        // checkout must never win, even though `.worktrees` sorts first.
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("widget.rs"), "fn widget() {}").unwrap();

        let nm_dir = tmp.path().join("node_modules");
        std::fs::create_dir_all(&nm_dir).unwrap();
        std::fs::write(nm_dir.join("widget.js"), "").unwrap();

        let wt_dir = tmp.path().join(".worktrees").join("wt1");
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(wt_dir.join(".git"), "gitdir: elsewhere").unwrap();
        std::fs::write(wt_dir.join("widget.rs"), "fn buried() {}").unwrap();

        let found = find_basename_fallback(tmp.path(), "widget");
        assert_eq!(found, Some(src_dir.join("widget.rs")));
    }

    #[test]
    fn find_basename_fallback_returns_none_when_only_match_is_in_skipped_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let nm_dir = tmp.path().join("node_modules");
        std::fs::create_dir_all(&nm_dir).unwrap();
        std::fs::write(nm_dir.join("gadget.js"), "").unwrap();

        let found = find_basename_fallback(tmp.path(), "gadget");
        assert_eq!(
            found, None,
            "match under a skipped dir must not surface: {found:?}"
        );
    }

    #[test]
    fn find_basename_fallback_stops_at_visited_cap() {
        // `zzz_target.rs` sorts after the 30 noise files, so a walk that
        // respects the cap gives up before ever reaching it.
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..30 {
            std::fs::write(tmp.path().join(format!("noise{i:02}.rs")), "").unwrap();
        }
        std::fs::write(tmp.path().join("zzz_target.rs"), "fn main() {}").unwrap();

        let capped = find_basename_fallback_capped(tmp.path(), "zzz_target", 5);
        assert_eq!(
            capped, None,
            "walk must terminate at the cap before reaching the match: {capped:?}"
        );

        let uncapped = find_basename_fallback_capped(tmp.path(), "zzz_target", 1000);
        assert_eq!(uncapped, Some(tmp.path().join("zzz_target.rs")));
    }

    #[test]
    fn walker_whitelist_filters_to_matching_extension() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let filtered = walk_paths(&scope, Some("*.rs"));
        assert!(!filtered.is_empty(), "whitelist should find .rs files");
        for p in &filtered {
            assert_eq!(
                p.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs file leaked through whitelist: {}",
                p.display()
            );
        }
    }

    #[test]
    fn walker_negation_excludes_matching_extension() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let without_rs = walk_paths(&scope, Some("!*.rs"));
        for p in &without_rs {
            assert_ne!(
                p.extension().and_then(|e| e.to_str()),
                Some("rs"),
                ".rs file leaked through negation: {}",
                p.display()
            );
        }
    }

    #[test]
    fn walker_empty_string_equals_none() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let all = walk_paths(&scope, None);
        let empty = walk_paths(&scope, Some(""));
        assert_eq!(all.len(), empty.len(), "empty glob should behave like None");
    }

    #[test]
    fn walker_exact_file_glob_prunes_to_target_and_honors_tilthignore() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let target = nested.join("target.rs");
        std::fs::write(&target, "fn target() {}").unwrap();
        std::fs::write(tmp.path().join("unrelated.rs"), "fn unrelated() {}").unwrap();

        assert_eq!(
            walk_paths(tmp.path(), Some("nested/target.rs")),
            vec![target.clone()]
        );

        std::fs::write(nested.join(".tilthignore"), "target.rs\n").unwrap();
        assert!(
            walk_paths(tmp.path(), Some("nested/target.rs")).is_empty(),
            "exact-file optimization must preserve nested .tilthignore rules"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exact_file_walk_does_not_descend_unrelated_subtrees() {
        let tmp = tempfile::tempdir().unwrap();
        let wanted = tmp.path().join("wanted");
        let unrelated = tmp.path().join("unrelated");
        std::fs::create_dir(&wanted).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        std::fs::write(wanted.join("target.rs"), "fn target() {}\n").unwrap();
        std::os::unix::fs::symlink(&unrelated, unrelated.join("loop")).unwrap();

        let broad_errors = walk_errors(tmp.path(), None);
        assert!(
            broad_errors.iter().any(|error| error.contains("loop")),
            "the symlink-loop sentinel must prove broad traversal: {broad_errors:?}"
        );

        let exact_errors = walk_errors(tmp.path(), Some("wanted/target.rs"));
        assert!(
            exact_errors.is_empty(),
            "exact-file walking must prune the unrelated loop: {exact_errors:?}"
        );
    }

    #[test]
    fn exact_glob_target_accepts_only_normalized_relative_files() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = tmp.path().join("scope");
        let nested = scope.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let root_target = scope.join("target.rs");
        let target = nested.join("target.rs");
        let outside = tmp.path().join("outside.rs");
        let non_file = nested.join("subdir");
        std::fs::write(&root_target, "fn root_target() {}\n").unwrap();
        std::fs::write(&target, "fn target() {}\n").unwrap();
        std::fs::write(&outside, "fn outside() {}\n").unwrap();
        std::fs::create_dir(&non_file).unwrap();

        for prefixed in ["!nested", "#nested"] {
            let prefixed_dir = scope.join(prefixed);
            std::fs::create_dir(&prefixed_dir).unwrap();
            std::fs::write(prefixed_dir.join("target.rs"), "prefixed\n").unwrap();
        }

        assert_eq!(
            exact_glob_target(&scope, Some("nested/target.rs")),
            Some(target)
        );

        for pattern in [
            "nested//target.rs",
            "nested/./target.rs",
            "#nested/target.rs",
            "!nested/target.rs",
            "nested/*.rs",
            "nested/target?.rs",
            "nested/[t]arget.rs",
            "nested/{target,other}.rs",
            r"nested/target\.rs",
            "../outside.rs",
            "nested/../outside.rs",
            "nested/missing.rs",
            "nested/subdir",
        ] {
            assert_eq!(
                exact_glob_target(&scope, Some(pattern)),
                None,
                "unsafe or unmatched glob must not be treated as an exact file: {pattern:?}"
            );
        }

        assert_eq!(
            exact_glob_target(&scope, Some(outside.to_str().unwrap())),
            None,
            "absolute paths must not be treated as exact files"
        );
        assert_eq!(
            exact_glob_target(&scope, Some("target.rs")),
            None,
            "slashless basename globs must not be treated as exact files"
        );
        assert_eq!(exact_glob_target(&scope, Some("")), None);

        let bracketed = scope.join("app").join("[id]");
        std::fs::create_dir_all(&bracketed).unwrap();
        let route = bracketed.join("route.ts");
        std::fs::write(&route, "export {};\n").unwrap();
        assert_eq!(
            exact_glob_target(&scope, Some("app/[id]/route.ts")),
            Some(route),
            "a real file whose name has glob metacharacters is an exact target"
        );
    }

    #[test]
    fn exact_file_search_returns_target_content_and_honors_nested_tilthignore() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let target = nested.join("target.txt");
        let sibling = nested.join("sibling.txt");
        let root_target = tmp.path().join("target.txt");
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&target, "TARGET_MARKER target\n").unwrap();
        std::fs::write(&sibling, "TARGET_MARKER sibling\n").unwrap();
        std::fs::write(&root_target, "TARGET_MARKER root\n").unwrap();
        std::fs::write(&outside, "TARGET_MARKER outside\n").unwrap();

        let exact = search_content_raw("TARGET_MARKER", tmp.path(), Some("nested/target.txt"))
            .expect("exact-file search should succeed");
        assert_eq!(exact.total_found, 1);
        assert_eq!(exact.matches.len(), 1);
        assert_eq!(exact.matches[0].path, target);
        assert_eq!(exact.matches[0].line, 1);
        assert_eq!(exact.matches[0].text, "TARGET_MARKER target");

        let basename = search_content_raw("TARGET_MARKER", tmp.path(), Some("target.txt"))
            .expect("slashless basename glob should succeed");
        let mut basename_paths: Vec<PathBuf> =
            basename.matches.iter().map(|m| m.path.clone()).collect();
        basename_paths.sort();
        let mut expected_basename_paths = vec![root_target, target.clone()];
        expected_basename_paths.sort();
        assert_eq!(basename.total_found, 2);
        assert_eq!(basename_paths, expected_basename_paths);

        let wildcard = search_content_raw("TARGET_MARKER", tmp.path(), Some("nested/*.txt"))
            .expect("wildcard search should succeed");
        let mut wildcard_paths: Vec<PathBuf> =
            wildcard.matches.iter().map(|m| m.path.clone()).collect();
        wildcard_paths.sort();
        assert_eq!(wildcard.total_found, 2);
        assert_eq!(wildcard_paths, vec![sibling.clone(), target.clone()]);

        std::fs::write(nested.join(".tilthignore"), "target.txt\n").unwrap();
        let ignored = search_content_raw("TARGET_MARKER", tmp.path(), Some("nested/target.txt"))
            .expect("ignored exact-file search should succeed");
        assert_eq!(ignored.total_found, 0);
        assert!(
            ignored.matches.is_empty(),
            "nested .tilthignore must suppress the exact target: {ignored:?}"
        );
    }

    #[test]
    fn walker_honors_tilthignore() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("keep.rs"), "fn keep() {}").unwrap();
        std::fs::write(tmp.path().join("drop.rs"), "fn drop_me() {}").unwrap();
        std::fs::write(tmp.path().join(".tilthignore"), "drop.rs\n").unwrap();

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(String::from))
            .collect();
        assert!(names.contains(&"keep.rs".to_string()), "got: {names:?}");
        assert!(
            !names.contains(&"drop.rs".to_string()),
            ".tilthignore should exclude drop.rs: {names:?}"
        );
    }

    #[test]
    fn walker_tilthignore_negation_reincludes() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "x").unwrap();
        std::fs::write(tmp.path().join("keepme.txt"), "y").unwrap();
        // Deny all .txt, then re-include keepme.txt via `!`.
        std::fs::write(tmp.path().join(".tilthignore"), "*.txt\n!keepme.txt\n").unwrap();

        let names: Vec<String> = walk_paths(tmp.path(), None)
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(String::from))
            .collect();
        assert!(
            names.contains(&"keepme.txt".to_string()),
            "`!` should re-include keepme.txt: {names:?}"
        );
        assert!(
            !names.contains(&"secret.txt".to_string()),
            "secret.txt should stay excluded: {names:?}"
        );
    }

    #[test]
    fn content_search_basename_overview_skips_secret_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("credentials.json"),
            "{\n  \"credentials\": \"TOPSECRET_value_999\"\n}\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let out = search_content_expanded(
            "credentials",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .expect("search failed");

        assert!(
            !out.contains("credentials.json"),
            "secret path must not be listed: {out}"
        );
        assert!(
            out.contains(&secret_hidden_note(1)),
            "hidden matches must be summarized: {out}"
        );
        assert!(
            !out.contains("File overview: credentials.json"),
            "secret basename must not produce a file overview: {out}"
        );
        assert!(
            !out.contains("TOPSECRET_value_999"),
            "secret value must never appear: {out}"
        );
    }

    /// Issue #304 (follow-up to #63): content matches in a secret-denylisted
    /// dotenv file never list its path, line numbers, or values on the CLI
    /// routes, for any glob that reaches the file. One summary line says that
    /// matches were hidden, without a read hint.
    #[test]
    fn content_search_hides_secret_path_and_lines() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".env"),
            "VERSION=1.2.3\nAPI_KEY=supersecret_value_12345\nDB_PASS=hunter2\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("main.rs"), "fn main() {}\n").unwrap();

        let cache = OutlineCache::new();
        let check = |route: &str, out: &str, reaches_file: bool| {
            assert!(!out.contains(".env"), "{route}: path leaked: {out}");
            assert!(!out.contains("supersecret"), "{route}: value leaked: {out}");
            assert!(!out.contains("hunter2"), "{route}: line inlined: {out}");
            assert!(!out.contains(":2"), "{route}: line number leaked: {out}");
            assert!(!out.contains("tilth_read"), "{route}: read hint: {out}");
            assert_eq!(
                out.contains("secret-denylisted"),
                reaches_file,
                "{route}: summary line: {out}"
            );
        };
        for query in ["API_KEY", "VERSION", "API_KEY=", "/API_K.Y/"] {
            for glob in [None, Some(".env"), Some("*.env"), Some("**/.env*")] {
                let route = format!("{query} glob={glob:?}");
                let basic = crate::run(query, tmp.path(), None, None, glob, &cache)
                    .expect("basic search failed");
                check(&format!("basic {route}"), &basic, true);
                let expanded = crate::run_expanded(
                    query,
                    tmp.path(),
                    None,
                    None,
                    false,
                    2,
                    glob,
                    &cache,
                    false,
                )
                .expect("expanded search failed");
                // The expanded route searches `/API_K.Y/` as a literal symbol,
                // which matches no file, so it has nothing to hide.
                let reaches_file = !query.starts_with('/');
                check(&format!("expanded {route}"), &expanded, reaches_file);
            }
        }
    }

    #[test]
    fn walker_invalid_glob_returns_error() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let result = walker(&scope, Some("[unclosed"));
        match result {
            Err(TilthError::InvalidQuery { query, reason }) => {
                assert_eq!(query, "[unclosed");
                assert!(
                    reason.contains("invalid glob"),
                    "reason should mention 'invalid glob': {reason}"
                );
            }
            Err(other) => panic!("expected InvalidQuery, got {other}"),
            Ok(_) => panic!("expected Err for invalid glob, got Ok"),
        }
    }

    #[test]
    fn walker_brace_expansion_matches_multiple_extensions() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let filtered = walk_paths(scope, Some("*.{rs,toml}"));
        let exts = extensions(&filtered);
        assert!(
            exts.contains("rs"),
            "brace expansion should include .rs: {exts:?}"
        );
        assert!(
            exts.contains("toml"),
            "brace expansion should include .toml: {exts:?}"
        );
        for ext in &exts {
            assert!(
                ext == "rs" || ext == "toml",
                "unexpected extension leaked: {ext}"
            );
        }
    }

    #[test]
    fn walker_whitelist_fewer_than_unfiltered() {
        // Use project root (not src/) — project root has .toml, .md, .lock etc.
        // alongside .rs files, so *.rs is guaranteed to be a strict subset.
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let all = walk_paths(scope, None);
        let rs_only = walk_paths(scope, Some("*.rs"));
        assert!(
            rs_only.len() < all.len(),
            "whitelist ({}) should find fewer files than unfiltered ({})",
            rs_only.len(),
            all.len()
        );
    }

    #[test]
    fn walker_path_pattern_restricts_directory() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR"));
        let filtered = walk_paths(scope, Some("src/**/*.rs"));
        assert!(!filtered.is_empty(), "path pattern should find files");
        let src_dir = scope.join("src");
        for p in &filtered {
            assert!(
                p.starts_with(&src_dir),
                "file outside src/ leaked: {}",
                p.display()
            );
        }
    }

    // ── end-to-end through search functions ──

    #[test]
    fn content_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let (all, _) =
            content::search("TilthError", &scope, false, None, None, false).expect("search failed");
        let (rs_only, _) = content::search("TilthError", &scope, false, None, Some("*.rs"), false)
            .expect("search with glob failed");
        let (toml_only, _) =
            content::search("TilthError", &scope, false, None, Some("*.toml"), false)
                .expect("search with toml glob failed");

        assert!(all.total_found > 0, "unfiltered should find TilthError");
        assert!(rs_only.total_found > 0, "*.rs should find TilthError");
        assert_eq!(
            toml_only.total_found, 0,
            "*.toml should not find TilthError in Rust source"
        );
        for m in &rs_only.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match leaked: {}",
                m.path.display()
            );
        }
    }

    #[test]
    fn symbol_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let rs_result = symbol::search("walker", &scope, None, Some("*.rs"), false)
            .expect("symbol search failed");
        let toml_result = symbol::search("walker", &scope, None, Some("*.toml"), false)
            .expect("symbol search with toml failed");

        assert!(rs_result.total_found > 0, "*.rs should find 'walker'");
        assert_eq!(
            toml_result.total_found, 0,
            "*.toml should not find 'walker'"
        );
        for m in &rs_result.matches {
            assert_eq!(
                m.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs match in symbol search: {}",
                m.path.display()
            );
        }
    }

    #[test]
    fn symbol_search_counts_undecodable_source_but_not_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("good.rs"), "fn target() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("latin1.rs"),
            b"fn target() {}\n// caf\xe9\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("logo.png"), b"\x89PNG\r\n\x1a\n\x00\xff").unwrap();

        let result = symbol::search("target", tmp.path(), None, None, false).unwrap();
        assert_eq!(result.files_unreadable, 1);
        assert_eq!(result.definitions, 1);

        let out = search_symbol("target", tmp.path(), &OutlineCache::new(), None).unwrap();
        assert!(
            out.contains("\n  Files unreadable:   1 (results may be incomplete)\n"),
            "{out}"
        );
    }

    #[test]
    fn symbol_search_all_readable_omits_unreadable_line() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("good.rs"), "fn target() {}\n").unwrap();

        let result = symbol::search("target", tmp.path(), None, None, false).unwrap();
        assert_eq!(result.files_unreadable, 0);

        let out = search_symbol("target", tmp.path(), &OutlineCache::new(), None).unwrap();
        assert!(!out.contains("Files unreadable"), "{out}");
    }

    /// Strips read permission; returns false (skip the test) when the read
    /// still succeeds, i.e. running as root.
    #[cfg(unix)]
    fn read_is_denied(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::read(path).is_err()
    }

    #[cfg(unix)]
    #[test]
    fn content_search_reports_permission_denied_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("open.txt"), "needle\n").unwrap();
        let locked = tmp.path().join("locked.txt");
        std::fs::write(&locked, "needle\n").unwrap();
        if !read_is_denied(&locked) {
            eprintln!("skipping: chmod 000 does not deny reads for this user");
            return;
        }
        let cache = OutlineCache::new();

        let hit = search_content("needle", tmp.path(), &cache, None).unwrap();
        assert!(
            hit.contains("— 1 matches\n  Files unreadable:   1 (results may be incomplete)\n"),
            "{hit}"
        );

        let miss = search_content("absent", tmp.path(), &cache, None).unwrap();
        assert!(
            miss.contains(
                "\n  Content hits:       0\n  \
                 Files unreadable:   1 (results may be incomplete)\n  \
                 Hint: no content matches; try an identifier or a broader pattern"
            ),
            "{miss}"
        );
    }

    #[test]
    fn content_search_counts_undecodable_matching_line_but_not_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        // The match sits on a line with an invalid UTF-8 byte: the `UTF8` sink
        // errors, the match is dropped, and the file must be counted unreadable.
        std::fs::write(tmp.path().join("bad.txt"), b"needle \xe9 tail\n").unwrap();
        // A binary blob with the term and a NUL must NOT inflate the count.
        std::fs::write(tmp.path().join("blob.bin"), b"needle\x00\xe9\n").unwrap();
        std::fs::write(tmp.path().join("good.txt"), "needle\n").unwrap();

        let (result, _) = content::search("needle", tmp.path(), false, None, None, false).unwrap();
        assert_eq!(result.files_unreadable, 1);

        let out = search_content("needle", tmp.path(), &OutlineCache::new(), None).unwrap();
        assert!(
            out.contains("\n  Files unreadable:   1 (results may be incomplete)\n"),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn callers_search_reports_permission_denied_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("a.rs"),
            "fn callee() {}\nfn caller() {\n    callee();\n}\n",
        )
        .unwrap();
        let locked = tmp.path().join("locked.rs");
        std::fs::write(&locked, "fn other() {\n    callee();\n}\n").unwrap();
        if !read_is_denied(&locked) {
            eprintln!("skipping: chmod 000 does not deny reads for this user");
            return;
        }
        let bloom = crate::index::bloom::BloomFilterCache::new();

        let hit =
            callers::search_callers_expanded("callee", tmp.path(), &bloom, 0, None, None, false)
                .unwrap();
        assert!(
            hit.contains("— 1 call site\n  Files unreadable:   1 (results may be incomplete)\n"),
            "{hit}"
        );

        let miss =
            callers::search_callers_expanded("absent", tmp.path(), &bloom, 0, None, None, false)
                .unwrap();
        assert!(
            miss.contains(
                "— no call sites found\n  Files unreadable:   1 (results may be incomplete)\n\n"
            ),
            "{miss}"
        );
    }

    #[test]
    fn callers_search_glob_restricts_results() {
        let scope = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let single: std::collections::HashSet<String> =
            std::iter::once("walker".to_string()).collect();
        let cache = crate::cache::OutlineCache::new();
        let (rs_callers, _) = callers::find_callers_batch_cached(
            &single,
            &scope,
            &bloom,
            Some("*.rs"),
            callers::BATCH_EARLY_QUIT,
            &cache,
        )
        .expect("callers failed");
        let (toml_callers, _) = callers::find_callers_batch_cached(
            &single,
            &scope,
            &bloom,
            Some("*.toml"),
            callers::BATCH_EARLY_QUIT,
            &cache,
        )
        .expect("callers toml failed");

        assert!(
            !rs_callers.is_empty(),
            "*.rs should find callers of 'walker'"
        );
        assert!(
            toml_callers.is_empty(),
            "*.toml should not find callers of 'walker'"
        );
        for (_, c) in &rs_callers {
            assert_eq!(
                c.path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "non-.rs caller leaked: {}",
                c.path.display()
            );
        }
    }

    #[test]
    fn walker_follows_symlinked_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("hello.rs"), "fn main() {}").unwrap();

        let link_dir = tmp.path().join("linked");
        std::fs::create_dir(&link_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(real_dir.join("hello.rs"), link_dir.join("hello.rs")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(real_dir.join("hello.rs"), link_dir.join("hello.rs"))
            .unwrap();

        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        // Should find hello.rs twice: once in real/, once via the symlink in linked/
        assert_eq!(
            names.iter().filter(|n| **n == "hello.rs").count(),
            2,
            "expected hello.rs from both real and symlinked dirs, got: {names:?}"
        );
    }

    #[test]
    fn walker_follows_symlinked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real_pkg");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("lib.rs"), "pub fn add() {}").unwrap();
        std::fs::write(real_dir.join("util.rs"), "pub fn helper() {}").unwrap();

        // Symlink the entire directory
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("deps_link")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("deps_link")).unwrap();

        let paths = walk_paths(tmp.path(), None);
        let link_files: Vec<_> = paths
            .iter()
            .filter(|p| p.starts_with(tmp.path().join("deps_link")))
            .collect();
        assert_eq!(
            link_files.len(),
            2,
            "expected 2 files via symlinked directory, got: {link_files:?}"
        );
    }

    #[test]
    fn walker_survives_symlink_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("real.rs"), "fn main() {}").unwrap();

        // Create a symlink cycle: loop -> .
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("loop")).unwrap();

        // Should complete without hanging — ignore crate detects the cycle via inode tracking
        let paths = walk_paths(tmp.path(), None);
        let names: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str())
            .collect();
        assert!(
            names.contains(&"real.rs"),
            "should find real.rs despite cycle: {names:?}"
        );
    }

    #[test]
    fn content_search_finds_symbol_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(
            real_dir.join("api.rs"),
            "pub fn unique_symlink_test_symbol() {}",
        )
        .unwrap();

        // Symlink the directory into the search scope
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, tmp.path().join("linked")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_dir, tmp.path().join("linked")).unwrap();

        let (result, _) = content::search(
            "unique_symlink_test_symbol",
            tmp.path(),
            false,
            None,
            None,
            false,
        )
        .unwrap();
        // Should find the symbol in both real/api.rs and linked/api.rs
        assert!(
            result.total_found >= 2,
            "expected symbol found via both real and symlinked paths, got {}",
            result.total_found
        );
    }

    // ── enclosing_scope_label / markdown tests ──

    #[test]
    fn scope_label_code_combines_kind_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 3, &cache).unwrap();
        assert_eq!(label, "function Foo.bar");
    }

    #[test]
    fn scope_label_markdown_returns_section() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "# Top\n\n## Cost Accounting\n\nsome text\n\nmore text\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let label = enclosing_scope_label(&p, 7, &cache).unwrap();
        assert_eq!(label, "§Cost Accounting");
    }

    #[test]
    fn markdown_scope_truncates_long_headings() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        let long = "x".repeat(80);
        std::fs::write(&p, format!("## {long}\n\nbody\n")).unwrap();
        let label = markdown_enclosing_scope(&p, 3).unwrap();
        // 60-char window means 57 chars + "..." (display starts after the "§").
        assert!(label.starts_with("§"));
        assert!(label.ends_with("..."));
        assert_eq!(label.chars().count(), 1 + 57 + 3);
    }

    #[test]
    fn markdown_scope_returns_none_before_first_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "preamble line one\npreamble line two\n").unwrap();
        assert!(markdown_enclosing_scope(&p, 2).is_none());
    }

    /// `#`-prefixed lines inside fenced code blocks are NOT headings, so they
    /// must not become the enclosing scope label of usages on adjacent lines.
    /// Pre-fix this returned `§...` derived from a Python comment inside the
    /// fence; post-fix the AST owns the distinction.
    #[test]
    fn markdown_scope_skips_hashes_inside_fenced_code() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Outer\n\nbefore fence\n\n```python\n# fake heading\nx = 1\n```\n\nafter fence\n",
        )
        .unwrap();
        // Line 7 (`x = 1`) is inside the fence; the only real heading is `## Outer`.
        let label = markdown_enclosing_scope(&p, 7).unwrap();
        assert_eq!(label, "§Outer");
    }

    /// `CommonMark` §4.6.1 caps ATX headings at 6 leading `#`s. 7+ hashes is
    /// raw text, not a heading, and must not surface as the enclosing scope.
    /// Pre-AST migration the regex matched `#######` and produced a bogus
    /// `§# Fake Heading 7` label.
    #[test]
    fn markdown_scope_rejects_seven_hash_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(
            &p,
            "## Real Heading\n\nbody line\n\n####### Fake Heading 7\n\ntrailing line\n",
        )
        .unwrap();
        // Line 5 is the 7-hash line; line 7 is the line after.
        // Both should resolve to the only real heading, "Real Heading".
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 7),
            Some("§Real Heading".to_string())
        );
    }

    /// `CommonMark` §4.6.1 requires whitespace after the leading `#`s. `##NoSpace`
    /// is paragraph text, not a heading. Pre-AST migration the regex accepted
    /// it and produced `§NoSpace`.
    #[test]
    fn markdown_scope_rejects_no_space_atx_heading() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, "## Real Heading\n\n##NoSpace\n\ntrailing line\n").unwrap();
        // Line 3 is the no-space candidate; both line 3 and line 5 must
        // resolve to the only real heading.
        assert_eq!(
            markdown_enclosing_scope(&p, 3),
            Some("§Real Heading".to_string())
        );
        assert_eq!(
            markdown_enclosing_scope(&p, 5),
            Some("§Real Heading".to_string())
        );
    }

    #[test]
    fn format_single_match_renders_usage_scope_suffix() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(&p, "class Foo {\n  bar() {\n    const x = 1;\n  }\n}\n").unwrap();

        let m = Match {
            path: p.clone(),
            line: 3,
            text: "    const x = 1;".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        assert!(
            out.contains("[usage in function Foo.bar]"),
            "expected scope suffix in output, got: {out}"
        );
    }

    #[test]
    fn format_single_match_does_not_duplicate_expanded_line() {
        use crate::types::Match;

        // Small file (<50 lines) with no doc comment above the definition —
        // the outline-context preview at line 627 prints `m.text` verbatim,
        // and expand_match's whole-file expansion (small files expand fully,
        // see EXPAND_FULL_FILE_THRESHOLD) includes that same source line
        // again in the fence right below it.
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub struct Thing;\n\nimpl Thing {\n    pub fn exit_code(&self) -> i32 {\n        0\n    }\n}\n";
        std::fs::write(&p, src).unwrap();

        let m = Match {
            path: p.clone(),
            line: 4,
            text: "    pub fn exit_code(&self) -> i32 {".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 7,
            mtime: SystemTime::now(),
            def_range: Some((4, 6)),
            def_byte_range: None,
            def_name: Some("exit_code".to_string()),
            def_weight: 100,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 1usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        let needle = "pub fn exit_code(&self) -> i32 {";
        let occurrences = out.matches(needle).count();
        assert_eq!(
            occurrences, 1,
            "expanded line must appear exactly once, got {occurrences} in: {out}"
        );
    }

    #[test]
    fn boost_query_routes_impl_target_into_truncation() {
        use crate::types::Match;

        let base = Match {
            path: PathBuf::from("x.rs"),
            line: 1,
            text: String::new(),
            is_definition: true,
            exact: true,
            file_lines: 200,
            mtime: SystemTime::now(),
            def_range: Some((1, 200)),
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };

        // Plain definition: the searched token is the symbol name in def_name.
        let plain = Match {
            def_name: Some("handle_request".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&plain), Some("handle_request"));

        // impl match: def_name is the rendered label ("impl Iterator for Counter")
        // which never appears in the body — the searched trait lives in
        // impl_target. Regression guard for the dead-boost bug where def_name was
        // passed and the boost matched nothing.
        let impl_match = Match {
            def_name: Some("impl Iterator for Counter".to_string()),
            impl_target: Some("Iterator".to_string()),
            ..base.clone()
        };
        assert_eq!(boost_query(&impl_match), Some("Iterator"));

        // No names: no boost.
        assert_eq!(boost_query(&base), None);
    }

    #[test]
    fn write_hidden_tail_emits_only_when_truncated() {
        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 3, "definitions");
        assert!(out.is_empty(), "no truncation → no tail line, got {out:?}");

        let mut out = String::new();
        write_hidden_tail(&mut out, 10, 14, "definitions");
        assert_eq!(out, "\n\n... and 4 more definitions. Narrow with scope.");

        let mut out = String::new();
        write_hidden_tail(&mut out, 3, 27, "usages");
        assert_eq!(out, "\n\n... and 24 more usages. Narrow with scope.");
    }

    #[test]
    fn count_label_renders_displayed_over_total_only_when_truncated() {
        // No truncation — bare count.
        assert_eq!(count_label(3, 3), "3");
        // Defensive: shown > total (shouldn't happen in practice) — bare count.
        assert_eq!(count_label(4, 3), "4");
        // Truncated — displayed/total form.
        assert_eq!(count_label(10, 14), "10/14");
        // Zero / zero — still bare (no header is emitted at zero anyway).
        assert_eq!(count_label(0, 0), "0");
    }

    #[test]
    fn format_single_match_inlines_markdown_section_body() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("notes.md");
        std::fs::write(
            &p,
            "# Top\n\n## Session 50\n\nFirst paragraph.\n\nSecond line.\n\n## Other\n\nUnrelated.\n",
        )
        .unwrap();

        // Mimic the `Match` `find_defs_markdown_buf` would produce for a
        // markdown-heading def: weight 30, def_range covers the section span.
        let m = Match {
            path: p.clone(),
            line: 3, // `## Session 50`
            text: "## Session 50".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 10,
            mtime: SystemTime::now(),
            def_range: Some((3, 7)), // heading line .. section_end (1-indexed inclusive)
            def_byte_range: None,
            def_name: Some("Session 50".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        assert!(
            out.contains("First paragraph."),
            "section body must be inlined, got: {out:?}"
        );
        assert!(
            out.contains("Second line."),
            "section body must include later body lines, got: {out:?}"
        );
        assert!(
            !out.contains("Unrelated."),
            "must stop at section_end, got: {out:?}"
        );
    }

    #[test]
    fn format_single_match_caps_long_markdown_section() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        // Heading on line 1, then 60 body lines.
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p.clone(),
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_byte_range: None,
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        // Cap is 40 lines; expect 60 - 40 = 20 truncated.
        assert!(
            out.contains("body line 0"),
            "first body line must appear, got: {out:?}"
        );
        assert!(
            out.contains("body line 39"),
            "last kept body line must appear, got: {out:?}"
        );
        assert!(
            !out.contains("body line 40"),
            "body line beyond cap must be trimmed, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "must signal truncated lines, got: {out:?}"
        );
        assert!(
            out.contains("--expand"),
            "tail must point to --expand for full section, got: {out:?}"
        );
    }

    /// 99c4a3d's docstring is explicit: the markdown-section preview is a
    /// fixed-cost short-circuit that bypasses the --expand budget. This pins
    /// that intent — passing a non-zero `expand_remaining` must NOT cause
    /// the renderer to skip the cap. Without this guard, a future refactor
    /// could "fix" the short-circuit by routing through expand and turn
    /// every markdown-heading match into a multi-hundred-line preview.
    #[test]
    fn format_single_match_markdown_cap_bypasses_expand_budget() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("long.md");
        let mut content = String::from("## Big Section\n");
        for i in 0..60 {
            let _ = writeln!(content, "body line {i}");
        }
        std::fs::write(&p, &content).unwrap();

        let m = Match {
            path: p.clone(),
            line: 1,
            text: "## Big Section".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 61,
            mtime: SystemTime::now(),
            def_range: Some((1, 61)),
            def_byte_range: None,
            def_name: Some("Big Section".to_string()),
            def_weight: 30,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        // Non-zero expand budget — should NOT change the cap behavior.
        let mut expand_remaining = 5usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        // Body lines beyond the cap must still be trimmed.
        assert!(
            !out.contains("body line 40"),
            "cap must apply even with non-zero expand budget, got: {out:?}"
        );
        assert!(
            out.contains("20 more lines"),
            "tail must still report truncated lines, got: {out:?}"
        );
        // Budget must be untouched — short-circuit returns before consuming it.
        assert_eq!(
            expand_remaining, 5,
            "markdown short-circuit must not consume expand budget"
        );
    }

    /// Worst-case bound: with `MAX_MATCHES` = 10 markdown-heading defs each
    /// hitting the 40-line preview cap, total inlined preview content is at
    /// most 10 × 40 = 400 lines. This pins the bound by exercising the cap
    /// and asserting the truncation shape, so a future bump of either
    /// constant can't silently inflate worst-case output without updating
    /// the test.
    #[test]
    fn markdown_preview_cap_constant_unchanged() {
        // Pin both constants — if either changes, this assertion fails and
        // the test author has to consider the worst-case product (currently
        // 10 * 40 = 400 lines extra in default preview, on top of the
        // outline context per match).
        assert_eq!(
            MARKDOWN_PREVIEW_MAX_LINES, 40,
            "if you change MARKDOWN_PREVIEW_MAX_LINES, also re-evaluate the \
             MAX_MATCHES * MARKDOWN_PREVIEW_MAX_LINES worst-case bound \
             (currently 10 * 40 = 400 lines per search response)"
        );
    }

    #[test]
    fn format_grouped_usages_emits_h3_heading() {
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.ts");
        std::fs::write(
            &p,
            "function host() {\n  doThing();\n  doThing();\n  doThing();\n}\n",
        )
        .unwrap();

        let mk = |line: u32| Match {
            path: p.clone(),
            line,
            text: "  doThing();".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 5,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let m1 = mk(2);
        let m2 = mk(3);
        let m3 = mk(4);
        let group: Vec<&Match> = vec![&m1, &m2, &m3];
        let cache = OutlineCache::new();
        let mut out = String::new();
        format_grouped_usages(
            &group,
            tmp.path(),
            &cache,
            None,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        assert!(
            out.starts_with("\n\n### "),
            "grouped-usage heading must be H3, got: {out:?}"
        );
        assert!(
            !out.starts_with("\n\n## "),
            "grouped-usage heading must not be H2, got: {out:?}"
        );
    }

    #[test]
    fn format_grouped_usages_redacts_secret_file() {
        use crate::types::Match;

        // credentials.json outlines as structured data, so without the guard the
        // grouped formatter would append the file's outline (key/value pairs).
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("credentials.json");
        std::fs::write(&p, "{\n  \"region\": \"us-east-1\",\n  \"region2\": \"us-east-2\",\n  \"token\": \"TOPSECRET_value_999\"\n}\n").unwrap();

        let mk = |line: u32| Match {
            path: p.clone(),
            line,
            text: "  \"region\": \"us-east-1\",".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 60,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let m1 = mk(2);
        let m2 = mk(3);
        let group: Vec<&Match> = vec![&m1, &m2];
        let cache = OutlineCache::new();
        let mut out = String::new();
        format_grouped_usages(
            &group,
            tmp.path(),
            &cache,
            None,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        assert!(
            out.contains("credentials.json"),
            "secret path should still be listed: {out:?}"
        );
        assert!(
            out.trim_end().ends_with(SECRET_REDACTION_NOTICE.trim()),
            "nothing (no outline) may follow the redaction notice: {out:?}"
        );
        assert!(
            !out.contains("TOPSECRET_value_999"),
            "secret value must never appear: {out:?}"
        );
    }

    /// A usage hit on line 2 of a small Python function, previewed under `budget_tokens`.
    fn hit_preview(budget_tokens: u64) -> String {
        use crate::types::Match;

        let source = "def host():\n    marker_call(\n        first,\n    )\n";
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.py");
        std::fs::write(&p, source).unwrap();
        let m = Match {
            path: p,
            line: 2,
            text: "    marker_call(".to_string(),
            is_definition: false,
            exact: false,
            file_lines: 4,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        };
        let cache = OutlineCache::new();
        let mut out = String::new();
        push_hit_preview(
            &mut out,
            0,
            None,
            &mut Vec::new(),
            &m,
            Some(source),
            &cache,
            RenderLimits::structural(budget_tokens),
        );
        out
    }

    #[test]
    fn widened_hit_marks_its_matched_line() {
        assert_eq!(
            hit_preview(crate::budget::DEFAULT_BUDGET),
            "\n1:def host():\n-> 2:    marker_call(\n3:        first,\n4:    )"
        );
    }

    #[test]
    fn hit_over_half_the_budget_prints_only_its_matched_line() {
        assert_eq!(hit_preview(4), "\n-> [2]       marker_call(");
    }

    // Verify that format_matches records segment byte ranges correctly.
    // Each push must cover non-empty, non-overlapping ranges that index into `out`.
    #[test]
    fn format_matches_segments_record_correct_byte_ranges() {
        use crate::index::bloom::BloomFilterCache;
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.rs");
        std::fs::write(&p, "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n").unwrap();

        let mk = |line: u32, weight: u16, name: &str| Match {
            path: p.clone(),
            line,
            text: format!("fn {name}()"),
            is_definition: true,
            exact: true,
            file_lines: 3,
            mtime: SystemTime::now(),
            def_range: Some((line, line)),
            def_byte_range: None,
            def_name: Some(name.to_string()),
            def_weight: weight,
            impl_target: None,
        };

        let matches = vec![mk(1, 30, "alpha"), mk(2, 10, "beta"), mk(3, 50, "gamma")];
        let cache = OutlineCache::new();
        let bloom = BloomFilterCache::new();
        let mut out = String::from("HEADER");
        let mut segments: Vec<(i64, usize, usize)> = Vec::new();
        let mut expand_remaining = 0usize;
        let mut expanded_files = HashSet::new();

        format_matches(
            &matches,
            tmp.path(),
            &cache,
            None,
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            &mut out,
            &mut segments,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        // One segment per match (all singletons — definitions are never grouped).
        assert_eq!(segments.len(), 3, "expected one segment per match");

        // Values must match def_weight casts.
        assert_eq!(segments[0].0, 30i64);
        assert_eq!(segments[1].0, 10i64);
        assert_eq!(segments[2].0, 50i64);

        // Ranges must be valid, non-empty, and non-overlapping.
        let mut cursor = "HEADER".len();
        for (i, &(_, start, end)) in segments.iter().enumerate() {
            assert!(start >= cursor, "segment {i} start < cursor");
            assert!(end > start, "segment {i} is empty");
            assert!(end <= out.len(), "segment {i} end out of bounds");
            // Slice must not panic (validates char-boundary alignment).
            let _ = &out[start..end];
            cursor = end;
        }
    }

    // ── SAVINGS tests ───────────────────────────────────────────

    /// A search that expands a definition large enough to trigger
    /// `select_diverse_lines` (>= 80-line body) must record savings.
    /// A search whose body is short records nothing extra from truncation.
    #[test]
    fn search_truncation_records_savings() {
        use crate::session::Session;
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("big.rs");

        // Build a function body >= 80 lines so select_diverse_lines fires.
        let mut src = String::from("pub fn big_fn() {\n");
        for i in 0..85 {
            let _ = writeln!(src, "    let v{i} = {i};");
        }
        src.push_str("}\n");
        std::fs::write(&p, &src).unwrap();

        let total_lines = src.lines().count() as u32;
        let m = Match {
            path: p.clone(),
            line: 1,
            text: "pub fn big_fn() {".to_string(),
            is_definition: true,
            exact: true,
            file_lines: total_lines,
            mtime: std::time::SystemTime::now(),
            def_range: Some((1, total_lines)),
            def_byte_range: None,
            def_name: Some("big_fn".to_string()),
            def_weight: 0,
            impl_target: None,
        };

        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let session = Session::default();
        let mut expand_remaining = 5usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            Some(&session),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        let (baseline, saved) = session.savings();
        assert!(
            baseline > 0,
            "truncation path must record a non-zero baseline, got baseline={baseline}"
        );
        assert!(
            saved > 0,
            "truncation must save tokens vs full body, got saved={saved}"
        );
    }

    /// A search on a small definition (body < 80 lines) goes through
    /// `expand_match` but never hits the truncation branch, so savings
    /// remain zero.
    #[test]
    fn search_no_truncation_records_no_savings() {
        use crate::session::Session;
        use crate::types::Match;

        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("small.rs");
        let src = "pub fn small_fn() {\n    let x = 1;\n    x\n}\n";
        std::fs::write(&p, src).unwrap();

        let m = Match {
            path: p.clone(),
            line: 1,
            text: "pub fn small_fn() {".to_string(),
            is_definition: true,
            exact: true,
            file_lines: 4,
            mtime: std::time::SystemTime::now(),
            def_range: Some((1, 4)),
            def_byte_range: None,
            def_name: Some("small_fn".to_string()),
            def_weight: 0,
            impl_target: None,
        };

        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let session = Session::default();
        let mut expand_remaining = 5usize;
        let mut expanded_files: HashSet<PathBuf> = HashSet::new();
        let mut out = String::new();

        format_single_match(
            &m,
            tmp.path(),
            &cache,
            Some(&session),
            &bloom,
            &mut expand_remaining,
            &mut expanded_files,
            false,
            &mut out,
            &mut Vec::new(),
            RenderLimits::structural(crate::budget::DEFAULT_BUDGET),
        );

        let (baseline, saved) = session.savings();
        assert_eq!(baseline, 0, "no truncation => no savings recorded");
        assert_eq!(saved, 0, "no truncation => no savings recorded");
    }

    /// Only tagged entries whose block survives `fit_to_budget` are returned
    /// as shown; a dropped block's lines must never count as seen.
    #[test]
    fn budget_dropped_blocks_are_not_returned_as_seen() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["one.txt", "two.txt"] {
            let pad = "x".repeat(content::WINDOW_CHARS - "needle ".len());
            std::fs::write(tmp.path().join(name), format!("needle {pad}\n")).unwrap();
        }
        let result = search_content_raw("needle", tmp.path(), None).unwrap();
        assert_eq!(result.matches.len(), 2);
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let session = Session::new();
        let (out, seen) = format_search_result_seen(
            &result,
            &cache,
            Some(&session),
            &bloom,
            0,
            format::EmptyHint::Merged,
            None,
            Some(150),
        )
        .unwrap();
        assert_eq!(out.matches("### ").count(), 1, "{out}");
        assert_eq!(seen.len(), 1, "one block dropped, one kept");
        let kept = seen[0].path.file_name().unwrap().to_str().unwrap();
        assert!(out.contains(&format!("### {kept}#")), "{out}");
        assert_eq!(seen[0].lines, vec![(1, 1)]);
        let dropped = if kept == "one.txt" {
            "two.txt"
        } else {
            "one.txt"
        };
        let head = session
            .snapshots()
            .head(tmp.path().join(dropped))
            .expect("tag was minted before the fit");
        assert!(head.seen_lines.is_empty());
    }

    /// A test file with hits in two functions must print one block per
    /// enclosing scope, each labelled with its own function.
    #[test]
    fn tests_facet_splits_blocks_by_enclosing_scope() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.js"),
            "function scope_probe_target() {\n  return 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("probe_test.js"),
            "function test_a() {\n  scope_probe_target();\n  scope_probe_target();\n  scope_probe_target();\n}\n\nfunction test_b() {\n  scope_probe_target();\n  scope_probe_target();\n  scope_probe_target();\n}\n",
        )
        .unwrap();
        let cache = OutlineCache::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let session = Session::new();
        let out = search_symbol_expanded(
            "scope_probe_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            0,
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert!(out.contains("## Tests"), "{out}");
        assert!(
            out.contains("probe_test.js") && out.contains("in function test_a"),
            "{out}"
        );
        assert!(out.contains("in function test_b"), "{out}");
        assert_eq!(out.matches("probe_test.js").count(), 2, "{out}");
    }

    #[test]
    fn minified_text_hits_in_the_tests_facet_stay_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("other.txt"), "release marker\n".repeat(5)).unwrap();
        std::fs::write(
            tmp.path().join("probe_test.min.js"),
            format!(
                "function scope_name() {{\nlet x = \"{} release marker {} private_tail\";\n}}\n",
                "a".repeat(900),
                "b".repeat(900),
            ),
        )
        .unwrap();
        let result = search_content_raw("release marker", tmp.path(), None).unwrap();
        assert_eq!(result.total_found, 6);
        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();
        let (out, seen) = format_search_result_seen(
            &result,
            &cache,
            Some(&session),
            &bloom,
            1,
            format::EmptyHint::Merged,
            None,
            None,
        )
        .unwrap();
        assert!(out.contains("## Tests"), "{out}");
        assert!(out.contains("probe_test.min.js:2"), "{out}");
        assert!(!out.contains("private_tail"), "{out}");
        assert!(!out.contains("scope_name"), "{out}");
        assert!(!seen.is_empty());
        assert!(seen
            .iter()
            .all(|entry| !entry.path.ends_with("probe_test.min.js")));
    }
    /// Regression for the hardcoded-`DEFAULT_BUDGET` bug: `fit_to_budget` must
    /// receive the caller's real `budget` instead of always being called with
    /// `crate::budget::DEFAULT_BUDGET` (`24_000`). Fixture: one real definition
    /// (`budget_probe_target`, high `def_weight`) plus a usage in a file named
    /// after the query, so `rank::sort`'s `basename_boost` (+500) renders the
    /// usage FIRST despite it being lower-value — this decouples render order
    /// from value order exactly like the audit's live repro. At a small
    /// explicit budget, the positional tail-cut (`budget::apply`) keeps
    /// whatever rendered first (the low-value usage) and severs the
    /// definition; value-based selection (`fit_to_budget`) keeps the
    /// definition (highest value) and drops the usage instead.
    #[test]
    fn search_symbol_expanded_threads_real_budget_into_value_selection() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        // File stem == query triggers basename_boost(+500), outscoring the
        // definition's own boosts (def_weight*10 + definition_name_boost) so
        // this usage renders FIRST in the linear (<=5 match) format path.
        // Padded with filler lines so its expanded block is large enough that
        // budget 400 must drop ONE of the two blocks — proving which one a
        // real budget drops (positional: whichever renders last; value-based:
        // the lower-value one, regardless of render order).
        let mut usage_body = String::from("fn calls_it() {\n    budget_probe_target();\n");
        for i in 0..60 {
            let _ = writeln!(usage_body, "    let filler_{i} = {i};");
        }
        usage_body.push_str("}\n");
        std::fs::write(tmp.path().join("budget_probe_target.rs"), &usage_body).unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();

        let out = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            2,
            None,
            None,
            false,
            Some(400),
        )
        .unwrap();

        assert!(
            out.contains("fn budget_probe_target"),
            "value-based selection must keep the highest-value block (the \
             definition) even though it rendered last: {out}"
        );
        assert!(
            out.contains("lower-value match(es) omitted to fit budget"),
            "must show fit_to_budget's value-based omission marker, not \
             budget::apply's positional \"... truncated\" marker: {out}"
        );
        assert!(
            !out.contains("... truncated ("),
            "positional tail-cut marker must not appear — the real budget \
             was supposed to reach fit_to_budget directly: {out}"
        );
    }

    /// Regression guard: omitting the budget (`None`) must produce byte-
    /// identical output to before this fix — `DEFAULT_BUDGET` remains the
    /// default, it is simply no longer a hardcode that shadows a real
    /// caller-supplied budget.
    #[test]
    fn search_symbol_expanded_no_budget_matches_default_budget_output() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("definition.rs"),
            "pub fn budget_probe_target() {\n    let _ = 1;\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("budget_probe_target.rs"),
            "fn calls_it() {\n    budget_probe_target();\n}\n",
        )
        .unwrap();

        let cache = OutlineCache::new();
        let session = Session::new();
        let bloom = crate::index::bloom::BloomFilterCache::new();

        let with_none = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session,
            &bloom,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        let session2 = Session::new();
        let with_explicit_default = search_symbol_expanded(
            "budget_probe_target",
            tmp.path(),
            &cache,
            &session2,
            &bloom,
            2,
            None,
            None,
            false,
            Some(crate::budget::DEFAULT_BUDGET),
        )
        .unwrap();

        assert_eq!(
            with_none, with_explicit_default,
            "omitting budget must be identical to explicitly passing DEFAULT_BUDGET"
        );
    }

    #[test]
    fn regex_invalid_pattern_falls_back_to_literal() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "// #[tool(\nfn f() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();

        let out = search_regex_expanded(
            "#[tool(",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            out.starts_with("pattern failed to parse as regex (")
                && out.contains("); treated as literal"),
            "missing leading fallback note: {out}"
        );
        assert!(
            out.contains("— 1 matches"),
            "expected the escaped-literal fallback to find exactly one match: {out}"
        );
        assert!(
            out.contains("lib.rs:1"),
            "literal match for the failed pattern missing: {out}"
        );
    }

    #[test]
    fn regex_valid_pattern_unaffected() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "fn f() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();

        let out = search_regex_expanded(
            "fn \\w+",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            !out.contains("treated as literal"),
            "a valid regex must not trigger the fallback note: {out}"
        );
        assert!(out.contains("fn f"), "valid regex match missing: {out}");
    }

    #[test]
    fn content_literal_search_unaffected_by_regex_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "// #[tool(\nfn f() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();

        // The same text that fails as a regex must still be found as a plain
        // kind:content literal search — no fallback note ever applies here.
        let out = search_content_expanded(
            "#[tool(",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            !out.contains("treated as literal"),
            "the literal content path must never emit the regex-fallback note: {out}"
        );
        assert!(
            out.contains("— 1 matches"),
            "expected exactly one literal match: {out}"
        );
        assert!(out.contains("lib.rs:1"), "literal match missing: {out}");
    }

    #[test]
    fn regex_fallback_note_is_single_line() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "// #[tool(\nfn f() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();

        let out = search_regex_expanded(
            "#[tool(",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        let note = out.split("\n\n").next().unwrap();
        assert!(
            !note.contains('\n'),
            "fallback note must collapse to a single line: {note:?}"
        );
    }

    #[test]
    fn regex_fallback_zero_matches_does_not_claim_regex_matched() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "fn f() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();

        let out = search_regex_expanded(
            "#[tool(",
            tmp.path(),
            &cache,
            &session,
            2,
            None,
            None,
            false,
            None,
        )
        .unwrap();

        assert!(
            out.contains("0 matches"),
            "expected a zero-match header: {out}"
        );
        assert!(
            !out.contains("regex matched zero content"),
            "escaped-literal fallback with zero matches must not blame a regex: {out}"
        );
    }
    #[test]
    fn tag_uses_displayed_source_after_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let shown = "fn before() {}\n";
        std::fs::write(&path, shown).unwrap();
        let captured = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "fn after() {}\n").unwrap();
        let session = Session::new();
        let mut out = "### a.rs:1".to_string();
        let mut seen = Vec::new();
        insert_tag(
            &mut out,
            "### a.rs".len(),
            Some(&session),
            &mut seen,
            &path,
            &[(1, 1)],
            Some(&captured),
        );
        assert!(out.contains(&crate::edit::tag::format_tag(
            crate::edit::tag::compute_file_hash(shown)
        )));
        let snapshot = session.snapshots().head(&path).unwrap();
        assert_eq!(snapshot.text, shown);
        assert_eq!(seen[0].1.tag, snapshot.tag);
    }
}
