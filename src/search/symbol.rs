use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use super::accept_walk_entry;
use super::file_metadata;
use crate::lang::spec::{spec, DefinitionOps, DEFAULT_DEFS};
use crate::lang::treesitter::{
    extract_definition_name, extract_impl_trait, extract_impl_type, extract_implemented_interfaces,
};

use crate::error::TilthError;
use crate::lang::detect_file_type;
use crate::lang::outline::{heading_text, outline_language, parse_markdown};
use crate::search::rank;
use crate::types::{FacetTotals, FileType, Match, SearchResult};
use grep_regex::RegexMatcher;
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;

const MAX_MATCHES: usize = 10;
/// Stop walking once we have this many raw definition matches.
const EARLY_QUIT_THRESHOLD_DEFINITIONS: usize = 50;
/// Stop walking once we have this many raw usage matches.
const EARLY_QUIT_THRESHOLD_USAGES: usize = MAX_MATCHES * 3;

/// Match-count cap when `--full` is set. Generous but bounded so a `tilth
/// foo --full` on a huge repo can't blow up output.
const FULL_MAX_MATCHES: usize = 100;
/// Walker early-quit threshold when `--full` is set. Proportional to
/// `FULL_MAX_MATCHES` the same way the default thresholds are.
const FULL_EARLY_QUIT_USAGES: usize = FULL_MAX_MATCHES * 3;
const FULL_EARLY_QUIT_DEFINITIONS: usize = FULL_MAX_MATCHES * 3;

/// Display-side stratum: 0 = code def, 1 = doc-heading def, 2 = usage. Used
/// as a stable sort key after `rank::sort` so the `MAX_MATCHES` cap can't drop
/// real code defs in favor of markdown-heading defs of the same query.
fn stratum_for_display(m: &Match) -> u8 {
    if m.is_definition {
        u8::from(m.def_weight < 60)
    } else {
        2
    }
}

/// Symbol search: find definitions via tree-sitter, usages via ripgrep, concurrently.
/// Merge results, deduplicate, definitions first.
///
/// `full` controls the truncation cap and walker early-quit thresholds:
/// `false` (default) uses the tight defaults that keep agent token budgets
/// in check; `true` raises both caps so interactive `--full` callers see
/// every match instead of "... and N more matches."
pub fn search(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<SearchResult, TilthError> {
    search_cached(
        query,
        scope,
        context,
        glob,
        full,
        &crate::cache::OutlineCache::new(),
    )
}

pub(crate) fn search_cached(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
    cache: &crate::cache::OutlineCache,
) -> Result<SearchResult, TilthError> {
    let limits = if full {
        (
            FULL_MAX_MATCHES,
            FULL_EARLY_QUIT_DEFINITIONS,
            FULL_EARLY_QUIT_USAGES,
        )
    } else {
        (
            MAX_MATCHES,
            EARLY_QUIT_THRESHOLD_DEFINITIONS,
            EARLY_QUIT_THRESHOLD_USAGES,
        )
    };
    search_with_limits(query, scope, context, glob, cache, limits, None)
}

/// Like `search_cached`, keeping as many matches as `budget` tokens allow.
pub(crate) fn search_cached_for_budget(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &crate::cache::OutlineCache,
    budget: u64,
) -> Result<SearchResult, TilthError> {
    let max_matches = super::content::match_cap_for_budget(budget);
    // The walk must outrun the hit cap, or an early quit looks like a complete result.
    let limits = (
        max_matches,
        EARLY_QUIT_THRESHOLD_DEFINITIONS.max(max_matches * 2),
        max_matches * 3,
    );
    search_with_limits(query, scope, None, glob, cache, limits, None)
}

/// Like `search_cached`, keeping every definition the walk finds. Usages stay
/// bounded: callers filter definitions after the walk and read no usages.
pub(crate) fn search_cached_all_definitions(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &crate::cache::OutlineCache,
) -> Result<SearchResult, TilthError> {
    let limits = (usize::MAX, usize::MAX, EARLY_QUIT_THRESHOLD_USAGES);
    search_with_limits(query, scope, None, glob, cache, limits, None)
}

/// A definition filter that runs inside the walk. `required_text` must appear
/// in a file for the file to be parsed; `keep` then selects definitions.
/// Pick `required_text` so that every file with a kept definition contains it.
pub(crate) struct DefinitionFilter<'a> {
    pub required_text: &'a str,
    pub keep: &'a (dyn Fn(&Match) -> bool + Sync),
}

/// Like `search_cached_for_budget`, counting only definitions `filter` keeps.
/// The walk stops one kept definition past the budget cap, so
/// `SearchResult::definitions` exceeds the returned definitions exactly when
/// the walk quit early.
pub(crate) fn search_cached_filtered_definitions(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    cache: &crate::cache::OutlineCache,
    budget: u64,
    filter: &DefinitionFilter<'_>,
) -> Result<SearchResult, TilthError> {
    let max_matches = super::content::match_cap_for_budget(budget);
    let limits = (max_matches, max_matches + 1, EARLY_QUIT_THRESHOLD_USAGES);
    search_with_limits(query, scope, None, glob, cache, limits, Some(filter))
}

/// `limits` is `(max_matches, definition early-quit, usage early-quit)`.
fn search_with_limits(
    query: &str,
    scope: &Path,
    context: Option<&Path>,
    glob: Option<&str>,
    cache: &crate::cache::OutlineCache,
    limits: (usize, usize, usize),
    filter: Option<&DefinitionFilter<'_>>,
) -> Result<SearchResult, TilthError> {
    let (max_matches, def_threshold, usage_threshold) = limits;

    // Compile regex once, share across both arms
    let word_pattern = format!(r"\b{}\b", regex_syntax::escape(query));
    let matcher = RegexMatcher::new(&word_pattern).map_err(|e| TilthError::InvalidQuery {
        query: query.to_string(),
        reason: e.to_string(),
    })?;

    let (defs, usages) = rayon::join(
        || find_definitions(query, scope, glob, def_threshold, cache, filter),
        || find_usages(query, &matcher, scope, glob, usage_threshold),
    );

    let (defs, defs_unreadable) = defs?;
    let (usages, usages_unreadable, secret_hidden) = usages?;

    // Deduplicate: remove usage matches that overlap with definition matches.
    // Linear scan — max ~30 defs from EARLY_QUIT_THRESHOLD, no allocation needed.
    let mut merged: Vec<Match> = defs;
    let def_count = merged.len();

    for m in usages {
        let dominated = merged[..def_count]
            .iter()
            .any(|d| d.path == m.path && d.line == m.line);
        if !dominated {
            merged.push(m);
        }
    }

    let total = merged.len();
    let usage_count = total - def_count;

    rank::sort(&mut merged, query, scope, context);

    // Stratify so the cap can't drop a real code definition in favor of a
    // markdown-heading "definition" of the same query. Stable within each
    // stratum, so the relevance ordering from rank::sort is preserved. Code
    // defs (def_weight >= 60) come first, doc-heading defs (def_weight 30)
    // second, usages last. Display-side only — pre-cap totals below and the
    // underlying ranking semantics for `--json` callers are unchanged.
    merged.sort_by_key(stratum_for_display);

    // Compute per-subfacet totals on the *pre-cap* set so the renderer can
    // print `displayed/total` headings + per-facet hidden-count lines.
    // `merged` is bounded by the early-quit thresholds (~80 entries), so the
    // clone is cheap. Faceting is pure / side-effect-free.
    let totals = {
        let snapshot = merged.clone();
        let f = super::facets::facet_matches(snapshot, scope);
        FacetTotals {
            definitions: f.definitions.len(),
            implementations: f.implementations.len(),
            tests: f.tests.len(),
            usages_local: f.usages_local.len(),
            usages_cross: f.usages_cross.len(),
        }
    };

    merged.truncate(max_matches);

    Ok(SearchResult {
        query: query.to_string(),
        scope: scope.to_path_buf(),
        matches: merged,
        total_found: total,
        definitions: def_count,
        usages: usage_count,
        files_unreadable: defs_unreadable.max(usages_unreadable),
        facet_totals: totals,
        secret_hidden,
        content_scan: None,
    })
}

/// Find definitions using tree-sitter structural detection.
/// For each file containing the query string, parse with tree-sitter and walk
/// definition nodes to see if any declare the queried symbol.
/// Falls back to keyword heuristic for files without grammars.
///
/// Single-read design: reads each file once, checks for symbol via
/// `memchr::memmem` (SIMD), then reuses the buffer for tree-sitter parsing.
/// Early termination: quits the parallel walker once enough defs are found.
fn find_definitions(
    query: &str,
    scope: &Path,
    glob: Option<&str>,
    early_quit_threshold: usize,
    cache: &crate::cache::OutlineCache,
    filter: Option<&DefinitionFilter<'_>>,
) -> Result<(Vec<Match>, usize), TilthError> {
    let files_unreadable = AtomicUsize::new(0);
    let needle = query.as_bytes();
    let required = filter.map(|f| f.required_text.as_bytes());

    let matches = super::ordered_walk::walk_ordered(scope, glob, early_quit_threshold, |entry| {
        let Some((path, file_size, meta)) = accept_walk_entry(Ok(entry)) else {
            return Vec::new();
        };
        let path = path.as_path();

        // Single read: read file once, use buffer for both check and parse
        let Ok(bytes) = fs::read(path) else {
            files_unreadable.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        };
        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(err) => {
                // Undecodable source is a lost result; a binary blob is not.
                if !crate::lang::detection::is_binary(err.as_bytes()) {
                    files_unreadable.fetch_add(1, Ordering::Relaxed);
                }
                return Vec::new();
            }
        };

        // Fast byte check via memchr::memmem (SIMD) — skip files without the symbol
        if memchr::memmem::find(content.as_bytes(), needle).is_none() {
            return Vec::new();
        }
        if let Some(required) = required {
            if memchr::memmem::find(content.as_bytes(), required).is_none() {
                return Vec::new();
            }
        }

        // Catch unmarked minified bundles that slipped past the filename check.
        if file_size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
            && crate::lang::detection::is_minified_by_content(content.as_bytes())
        {
            return Vec::new();
        }

        // Get file metadata once per file
        let (file_lines, mtime) = file_metadata(path);

        // Try tree-sitter structural detection
        let file_type = detect_file_type(path);
        let lang = match file_type {
            FileType::Code(l) => Some(l),
            _ => None,
        };

        let ts_language = lang.and_then(outline_language);

        let mut file_defs = if let Some(ref ts_lang) = ts_language {
            // `meta` predates the read, so a stale publish fails its recheck.
            let revision = meta.as_ref().and_then(|m| {
                crate::util::FileRevision::from_metadata_and_bytes(m, content.as_bytes())
            });
            cache
                .parse_with_revision(path, &content, revision)
                .map_or_else(
                    || {
                        find_defs_treesitter(
                            path, query, ts_lang, lang, &content, file_lines, mtime,
                        )
                    },
                    |parsed| {
                        find_defs_in_document(path, query, lang, file_lines, mtime, parsed.ast())
                    },
                )
        } else {
            Vec::new()
        };

        // Per-file-type fallback dispatch. The semantics of "definition"
        // differ by file kind, so handle them separately:
        //
        // * Code without a tree-sitter grammar: keyword heuristic (looks
        //   for lines starting with `function`/`const`/`class`/etc.).
        // * Markdown / RST: heading-as-definition. A heading whose text
        //   contains the query (`## parseCitations` in a doc) marks that
        //   section AS being about the symbol — that is the documentation
        //   analogue of a code definition. Quoted code blocks inside
        //   docs are NOT treated as definitions; they're usages, because
        //   the keyword heuristic would false-positive on every snippet
        //   that quotes the real source. Heading defs carry a lower
        //   `def_weight` (30) than code definitions (60-80) so the real
        //   source still ranks first.
        // * Structured data / tabular / log / other: no fallback.
        //   Mentions are config values, data, or noise — not definitions.
        //   (A future patch could treat top-level config keys matching
        //   the query as soft definitions, but that's ambiguous enough
        //   to skip for now.)
        if file_defs.is_empty() && ts_language.is_none() {
            file_defs = match file_type {
                FileType::Code(_) => {
                    find_defs_heuristic_buf(path, query, &content, file_lines, mtime)
                }
                FileType::Markdown => {
                    find_defs_markdown_buf(path, query, &content, file_lines, mtime)
                }
                _ => Vec::new(),
            };
        }

        if let Some(filter) = filter {
            file_defs.retain(|m| (filter.keep)(m));
        }
        file_defs
    })?;
    Ok((matches, files_unreadable.load(Ordering::Relaxed)))
}

/// Tree-sitter structural definition detection.
/// Accepts pre-read content — no redundant file read.
fn find_defs_treesitter(
    path: &Path,
    query: &str,
    ts_lang: &tree_sitter::Language,
    lang: Option<crate::types::Lang>,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    let Some(document) = crate::lang::treesitter::parse_document(content, ts_lang) else {
        return Vec::new();
    };
    find_defs_in_document(path, query, lang, file_lines, mtime, &document)
}

/// Find definitions of `query` in one parsed document, in source order.
/// ast-grep's `dfs()` is iterative, so nesting depth needs no recursion guard.
fn find_defs_in_document(
    path: &Path,
    query: &str,
    lang: Option<crate::types::Lang>,
    file_lines: u32,
    mtime: SystemTime,
    document: &crate::lang::treesitter::ParsedDocument,
) -> Vec<Match> {
    let root = document.root();
    let lines: Vec<&str> = root.get_doc().src.lines().collect();
    let def_ops: &DefinitionOps =
        lang.map_or(&DEFAULT_DEFS, |language| &spec(language).definitions);
    let start_line = |node: tree_sitter::Node| node.start_position().row as u32 + 1;
    let line_text = |line: u32| {
        lines
            .get(line.saturating_sub(1) as usize)
            .unwrap_or(&"")
            .trim_end()
            .to_string()
    };
    let definition = |node: tree_sitter::Node, line: u32, name: String, weight, target| Match {
        path: path.to_path_buf(),
        line,
        text: line_text(line),
        is_definition: true,
        exact: true,
        file_lines,
        mtime,
        def_range: Some((start_line(node), node.end_position().row as u32 + 1)),
        def_byte_range: Some((node.start_byte(), node.end_byte())),
        def_name: Some(name),
        def_weight: weight,
        impl_target: target,
    };

    let mut defs = Vec::new();
    for node in root.dfs().map(|node| node.get_inner_node()) {
        if !(def_ops.is_definition)(node, &lines) {
            continue;
        }
        let name_line = (def_ops.name_line)(node, &lines, query);
        if name_line.is_some() || (def_ops.extract_name)(node, &lines).as_deref() == Some(query) {
            let line = name_line.unwrap_or_else(|| start_line(node));
            let weight = (def_ops.weight)(node, &lines);
            defs.push(definition(node, line, query.to_string(), weight, None));
        }
        if let Some(name) = implementation_name(node, &lines, query) {
            defs.push(definition(
                node,
                start_line(node),
                name,
                80,
                Some(query.to_string()),
            ));
        }
    }

    if let (false, Some(lang)) = (defs.is_empty(), lang) {
        let deep_entries =
            crate::lang::outline::deep_outline_entries(root.get_inner_node(), &lines, lang);
        for definition in &mut defs {
            let Some(raw_range) = definition.def_range else {
                continue;
            };
            let entry = crate::lang::outline::find_entry_for_definition(
                &deep_entries,
                definition.def_name.as_deref(),
                definition.line,
                raw_range,
                definition.impl_target.as_deref(),
            );
            if let Some(entry) = entry {
                definition.line = entry.start_line;
                definition.text = line_text(entry.start_line);
                definition.def_range = Some((entry.span_start_line, entry.end_line));
            }
        }
    }

    defs
}

/// Name an `impl Trait for Type` or `class X implements Interface` block when
/// `query` is the trait or interface it implements.
fn implementation_name(node: tree_sitter::Node, lines: &[&str], query: &str) -> Option<String> {
    match node.kind() {
        "impl_item" => (extract_impl_trait(node, lines)? == query).then(|| {
            let impl_type =
                extract_impl_type(node, lines).unwrap_or_else(|| "<unknown>".to_string());
            format!("impl {query} for {impl_type}")
        }),
        "class_declaration" | "class_definition" => extract_implemented_interfaces(node, lines)
            .iter()
            .any(|interface| interface == query)
            .then(|| {
                let class_name = extract_definition_name(node, lines)
                    .unwrap_or_else(|| "<anonymous>".to_string());
                format!("{class_name} implements {query}")
            }),
        _ => None,
    }
}

/// Keyword heuristic fallback for files without tree-sitter grammars.
/// Operates on pre-read buffer — no redundant file read.
fn find_defs_heuristic_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    let mut defs = Vec::new();

    for (i, line) in content.lines().enumerate() {
        if line.contains(query) && is_definition_line(line) {
            defs.push(Match {
                path: path.to_path_buf(),
                line: (i + 1) as u32,
                text: line.trim_end().to_string(),
                is_definition: true,
                exact: true,
                file_lines,
                mtime,
                def_range: None,
                def_byte_range: None,
                def_name: Some(query.to_string()),
                def_weight: 60,
                impl_target: None,
            });
        }
    }

    defs
}

/// Find all usages via ripgrep (word-boundary matching).
/// Collects per-file, locks once per file (not per line).
/// Early termination once enough usages found.
fn find_usages(
    query: &str,
    matcher: &RegexMatcher,
    scope: &Path,
    glob: Option<&str>,
    early_quit_threshold: usize,
) -> Result<(Vec<Match>, usize, usize), TilthError> {
    let files_unreadable = AtomicUsize::new(0);
    let secret_hidden = AtomicUsize::new(0);

    let matches = super::ordered_walk::walk_ordered(scope, glob, early_quit_threshold, |entry| {
        let Some((path, file_size, _)) = accept_walk_entry(Ok(entry)) else {
            return Vec::new();
        };
        let path = path.as_path();

        // Read once and dispatch via `search_slice` so the minified
        // heuristic and the search share a single kernel read.
        let Ok(bytes) = std::fs::read(path) else {
            files_unreadable.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        };

        // Catch unmarked minified bundles between 100KB and 500KB — they
        // were not skipped by the filename check or the size cap above.
        if file_size >= crate::lang::detection::MINIFIED_CHECK_THRESHOLD
            && crate::lang::detection::is_minified_by_content(&bytes)
        {
            return Vec::new();
        }

        let (file_lines, mtime) = file_metadata(path);

        let mut file_matches = Vec::new();
        let mut searcher = Searcher::new();

        // A matching line with invalid UTF-8 makes the `UTF8` sink error
        // and drops the match. Count the file as unreadable (unless it is a
        // binary blob) so the completeness signal stays honest.
        let search_ok = searcher
            .search_slice(
                matcher,
                &bytes,
                UTF8(|line_num, line| {
                    file_matches.push(Match {
                        path: path.to_path_buf(),
                        line: line_num as u32,
                        text: line.trim_end().to_string(),
                        is_definition: false,
                        exact: line.contains(query),
                        file_lines,
                        mtime,
                        def_range: None,
                        def_byte_range: None,
                        def_name: None,
                        def_weight: 0,
                        impl_target: None,
                    });
                    Ok(true)
                }),
            )
            .is_ok();
        if !search_ok && !crate::lang::detection::is_binary(&bytes) {
            files_unreadable.fetch_add(1, Ordering::Relaxed);
        }
        if super::path_is_secret_file(path) {
            secret_hidden.fetch_add(file_matches.len(), Ordering::Relaxed);
            return Vec::new();
        }

        file_matches
    })?;
    Ok((
        matches,
        files_unreadable.load(Ordering::Relaxed),
        secret_hidden.load(Ordering::Relaxed),
    ))
}

/// Markdown heading definition detector.
///
/// An ATX heading (`^#{1,6}\s+<text>`) in a `.md`/`.mdx`/`.rst` file is
/// treated as a soft definition of the section about <query> when <query>
/// appears in <text> as a whole identifier (flanked by non-word chars).
/// Setext headings, indented code blocks, and lines inside fenced code
/// blocks are filtered out by the tree-sitter-md parser before we see them.
///
/// Section span (`def_range`) covers the heading line through the last
/// non-blank line before the next same-or-higher-level heading, and is
/// computed from the enclosing `section` node's end position. Sub-headings
/// nest as child sections of the parent and don't terminate the parent.
///
/// Whole-identifier match (not substring-anywhere) prevents false positives
/// like query `func` matching heading `## refactoring guidelines`.
fn find_defs_markdown_buf(
    path: &Path,
    query: &str,
    content: &str,
    file_lines: u32,
    mtime: SystemTime,
) -> Vec<Match> {
    let Some(tree) = parse_markdown(content) else {
        return Vec::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut defs = Vec::new();
    walk_md_sections(
        tree.root_node(),
        &lines,
        query,
        path,
        file_lines,
        mtime,
        &mut defs,
    );
    defs
}

#[allow(clippy::too_many_arguments)]
fn walk_md_sections(
    node: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Match>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "section" => {
                emit_md_section_match(child, lines, query, path, file_lines, mtime, defs);
                walk_md_sections(child, lines, query, path, file_lines, mtime, defs);
            }
            // The parser owns these — no headings hide inside.
            "fenced_code_block" | "indented_code_block" | "html_block" => {}
            _ => walk_md_sections(child, lines, query, path, file_lines, mtime, defs),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_md_section_match(
    section: tree_sitter::Node,
    lines: &[&str],
    query: &str,
    path: &Path,
    file_lines: u32,
    mtime: SystemTime,
    defs: &mut Vec<Match>,
) {
    let mut cursor = section.walk();
    let Some(heading) = section
        .children(&mut cursor)
        .find(|c| c.kind() == "atx_heading")
    else {
        return;
    };
    let text = heading_text(heading, lines);
    if !contains_identifier(&text, query) {
        return;
    }
    let heading_line = (heading.start_position().row + 1) as u32;
    let raw_end = md_section_end_line(section);
    let section_end = trim_trailing_blank_lines(lines, heading_line, raw_end);
    let line_text = lines
        .get(heading.start_position().row)
        .copied()
        .unwrap_or("");
    defs.push(Match {
        path: path.to_path_buf(),
        line: heading_line,
        text: line_text.trim_end().to_string(),
        is_definition: true,
        exact: true,
        file_lines,
        mtime,
        // Populating def_range lets the renderer expand to the section
        // body — the markdown analogue of a code definition's body.
        def_range: Some((heading_line, section_end)),
        def_byte_range: Some((heading.start_byte(), heading.end_byte())),
        def_name: Some(query.to_string()),
        // Soft definition — code definitions are 60-80, usages 0. Sits
        // between them so docs headings outrank passing mentions but
        // never outrank the real source.
        def_weight: 30,
        impl_target: None,
    });
}

/// 1-indexed inclusive last line of a tree-sitter section node.
fn md_section_end_line(section: tree_sitter::Node) -> u32 {
    let end = section.end_position();
    if end.column == 0 {
        end.row as u32
    } else {
        (end.row + 1) as u32
    }
}

fn trim_trailing_blank_lines(lines: &[&str], start: u32, end: u32) -> u32 {
    let mut e = end;
    while e > start
        && lines
            .get((e - 1) as usize)
            .is_some_and(|l| l.trim().is_empty())
    {
        e -= 1;
    }
    e
}

/// True if `query` appears in `text` as a whole identifier — flanked by
/// non-word characters (anything outside `[A-Za-z0-9_]`) or string ends.
fn contains_identifier(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    text.match_indices(query).any(|(abs, _)| {
        let bytes = text.as_bytes();
        let before_ok = abs == 0 || !is_word_byte(bytes[abs - 1]);
        let end_pos = abs + query.len();
        let after_ok = end_pos == bytes.len() || !is_word_byte(bytes[end_pos]);
        before_ok && after_ok
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Keyword heuristic fallback — only used when tree-sitter grammar unavailable.
fn is_definition_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("export function ")
        || trimmed.starts_with("export default function ")
        || trimmed.starts_with("export async function ")
        || trimmed.starts_with("async function ")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("export const ")
        || trimmed.starts_with("let ")
        || trimmed.starts_with("export let ")
        || trimmed.starts_with("var ")
        || trimmed.starts_with("export var ")
        || trimmed.starts_with("class ")
        || trimmed.starts_with("export class ")
        || trimmed.starts_with("interface ")
        || trimmed.starts_with("export interface ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("export type ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("trait ")
        || trimmed.starts_with("pub trait ")
        || trimmed.starts_with("impl ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("async def ")
        || trimmed.starts_with("func ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn definitions_of(lang: crate::types::Lang, file: &str, code: &str, query: &str) -> usize {
        let ts_lang = crate::lang::outline::outline_language(lang).unwrap();
        find_defs_treesitter(
            std::path::Path::new(file),
            query,
            &ts_lang,
            Some(lang),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        )
        .iter()
        .filter(|found| found.is_definition)
        .count()
    }

    #[test]
    fn budget_walk_does_not_quit_before_its_hit_cap() {
        let tmp = tempfile::tempdir().unwrap();
        // The ordered walk checks the quit threshold per 128-file batch: the
        // first batch holds 55 definitions, a later batch holds 20 more.
        for (prefix, count, body) in [
            ("a", 55, "fn root() {}\n"),
            ("b", 200, "fn other() {}\n"),
            ("z", 20, "fn root() {}\n"),
        ] {
            for index in 0..count {
                std::fs::write(tmp.path().join(format!("{prefix}{index:03}.rs")), body).unwrap();
            }
        }
        let cache = crate::cache::OutlineCache::new();
        let result = search_cached_for_budget("root", tmp.path(), None, &cache, 24_000).unwrap();
        let shown = result.matches.iter().filter(|m| m.is_definition).count();
        assert_eq!(shown, 60);
        assert_eq!(result.definitions, 75);
    }

    #[test]
    fn php_template_definitions_survive_inline_html() {
        use crate::types::Lang::Php;
        let closing = concat!(
            "<?php\nfunction before_close() {}\n?>\n",
            "<div class=\"x\">\n  <p>It's {here} \"quoted\" text; with (parens)</p>\n</div>\n",
            "<?php\nfunction after_html() {}\nclass Late { function m() {} }\n"
        );
        let leading = concat!(
            "<!DOCTYPE html>\n<html lang=\"en\">\n",
            "<script>var x = {a: 1}; function js() { return \"}\"; }</script>\n",
            "<?php\nfunction first_fn2() { return 1; }\n"
        );
        for name in ["before_close", "after_html", "Late"] {
            assert_eq!(
                definitions_of(Php, "closing.php", closing, name),
                1,
                "{name}"
            );
        }
        assert_eq!(definitions_of(Php, "lead2.phtml", leading, "first_fn2"), 1);
    }

    #[test]
    fn kotlin_property_initializer_is_not_a_definition() {
        use crate::types::Lang::Kotlin;
        let code = "fun size() = 1\nval target = 2\nval total = size\nval alias = target\nval (a, b) = pair\n";
        assert_eq!(definitions_of(Kotlin, "a.kt", code, "total"), 1);
        assert_eq!(definitions_of(Kotlin, "a.kt", code, "alias"), 1);
        assert_eq!(
            definitions_of(Kotlin, "a.kt", code, "size"),
            1,
            "only the fun"
        );
        assert_eq!(
            definitions_of(Kotlin, "a.kt", code, "target"),
            1,
            "only the val"
        );
        assert_eq!(definitions_of(Kotlin, "a.kt", code, "pair"), 0);
    }

    #[test]
    fn rust_definitions_detected() {
        let code = r#"pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

pub struct Foo {
    bar: i32,
}

pub(crate) fn dispatch_tool(tool: &str) -> Result<String, String> {
    match tool {
        "read" => Ok("read".to_string()),
        _ => Err("unknown".to_string()),
    }
}
"#;
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "hello",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'hello' definition");
        assert!(defs[0].is_definition);
        assert!(defs[0].def_range.is_some());

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "Foo",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'Foo' definition");

        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "dispatch_tool",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            15,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'dispatch_tool' definition");
    }

    #[test]
    fn go_const_and_var_declarations_detected_as_definitions() {
        let code = "package x\n\nvar GlobalVar = 1\nconst MaxRetries = 3\nconst (\n\tStatusActive = 1\n\tStatusInactive = 2\n)\nvar CounterA, CounterB int\nfunc UseIt() int { return GlobalVar + MaxRetries + StatusInactive + CounterB }\n";
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Go).unwrap();
        let file_lines = code.lines().count() as u32;

        for (query, line, range) in [
            ("GlobalVar", 3, (3, 3)),
            ("MaxRetries", 4, (4, 4)),
            ("StatusInactive", 7, (5, 8)),
            ("CounterB", 9, (9, 9)),
        ] {
            let defs = find_defs_treesitter(
                std::path::Path::new("x.go"),
                query,
                &ts_lang,
                Some(crate::types::Lang::Go),
                code,
                file_lines,
                SystemTime::now(),
            );

            assert_eq!(defs.len(), 1, "{query}: expected one definition");
            let def = &defs[0];
            assert!(
                def.is_definition,
                "{query}: declaration line is a definition"
            );
            assert_eq!(def.line, line, "{query}: definition line");
            assert_eq!(def.def_range, Some(range), "{query}: definition range");
            assert_eq!(
                def.def_name.as_deref(),
                Some(query),
                "{query}: definition name"
            );
            assert_eq!(def.def_weight, 80, "{query}: const/var weight");
        }
    }

    #[test]
    fn python_continued_header_reconciles_canonical_line_and_semantic_range() {
        let code = "@logged\nasync \\\ndef blocked():\n    return True\n";
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Python).unwrap();
        let defs = find_defs_treesitter(
            std::path::Path::new("test.py"),
            "blocked",
            &ts_lang,
            Some(crate::types::Lang::Python),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );
        let definition = defs
            .first()
            .expect("continued Python definition should match");
        assert_eq!(definition.line, 3);
        assert_eq!(definition.text, "def blocked():");
        assert_eq!(definition.def_range, Some((1, 4)));
    }

    #[test]
    fn deep_attributed_definition_reconciles_semantic_range() {
        let code = "pub mod a {\n    pub mod b {\n        #[inline]\n        pub fn method() {}\n    }\n}\n";
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();
        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "method",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );

        let definition = defs.first().expect("nested method should match");
        assert_eq!(definition.line, 4);
        assert_eq!(definition.text.trim(), "pub fn method() {}");
        assert_eq!(definition.def_range, Some((3, 4)));
    }

    #[test]
    fn rust_trait_impl_is_named_and_weighted() {
        let code = "trait T {}\nstruct S;\nimpl T for S {}\n";
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();
        let defs = find_defs_treesitter(
            std::path::Path::new("lib.rs"),
            "T",
            &ts_lang,
            Some(crate::types::Lang::Rust),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );

        let implementations: Vec<_> = defs.iter().filter(|d| d.impl_target.is_some()).collect();
        assert_eq!(implementations.len(), 1);
        let implementation = implementations[0];
        assert_eq!(implementation.def_name.as_deref(), Some("impl T for S"));
        assert_eq!(implementation.impl_target.as_deref(), Some("T"));
        assert_eq!(implementation.def_weight, 80);
        assert_eq!(implementation.line, 3);
    }

    #[test]
    fn annotated_interface_implementation_reconciles_canonical_line() {
        let code = "@Deprecated\nclass Runner implements Task {}\n";
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Java).unwrap();
        let defs = find_defs_treesitter(
            std::path::Path::new("Runner.java"),
            "Task",
            &ts_lang,
            Some(crate::types::Lang::Java),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );

        let implementation = defs.first().expect("interface implementation should match");
        assert_eq!(implementation.line, 2);
        assert_eq!(
            implementation.def_name.as_deref(),
            Some("Runner implements Task")
        );
        assert_eq!(implementation.impl_target.as_deref(), Some("Task"));
        assert_eq!(
            implementation.text.trim(),
            "class Runner implements Task {}"
        );
        assert_eq!(implementation.def_range, Some((1, 2)));
    }

    #[test]
    fn generic_arguments_are_not_implemented_interfaces() {
        let cases = [
            (
                crate::types::Lang::Java,
                "Worker.java",
                "class Worker implements Handler<Request> {}\n",
            ),
            (
                crate::types::Lang::TypeScript,
                "worker.ts",
                "class Worker implements Handler<Request> {}\n",
            ),
        ];
        for (lang, path, code) in cases {
            let ts_lang = crate::lang::outline::outline_language(lang).unwrap();
            let find = |query| {
                find_defs_treesitter(
                    std::path::Path::new(path),
                    query,
                    &ts_lang,
                    Some(lang),
                    code,
                    code.lines().count() as u32,
                    SystemTime::now(),
                )
            };
            assert_eq!(find("Handler").len(), 1, "{lang:?} base interface");
            assert!(find("Request").is_empty(), "{lang:?} generic argument");
        }
    }

    #[test]
    fn same_name_declarations_on_one_line_keep_distinct_ranges() {
        let code = "function run() { function run() {}\n  return 1;\n}\n";
        let lang = crate::types::Lang::JavaScript;
        let ts_lang = crate::lang::outline::outline_language(lang).unwrap();
        let matches = find_defs_treesitter(
            std::path::Path::new("nested.js"),
            "run",
            &ts_lang,
            Some(lang),
            code,
            code.lines().count() as u32,
            SystemTime::now(),
        );
        let mut ranges: Vec<_> = matches
            .into_iter()
            .map(|definition| definition.def_range.unwrap())
            .collect();
        ranges.sort_unstable();
        assert_eq!(ranges, vec![(1, 1), (1, 3)]);
    }

    #[test]
    fn typescript_export_const_detected_as_definition() {
        let code = r#"export const UNTAGGED_REQUESTS_SQL = `SELECT foo FROM bar`;

export const anotherConst = 42;

const unexported = "hello";
"#;
        let ts_lang =
            crate::lang::outline::outline_language(crate::types::Lang::TypeScript).unwrap();
        let lines = code.lines().count() as u32;

        let defs = find_defs_treesitter(
            std::path::Path::new("test.ts"),
            "UNTAGGED_REQUESTS_SQL",
            &ts_lang,
            Some(crate::types::Lang::TypeScript),
            code,
            lines,
            SystemTime::now(),
        );
        assert!(
            !defs.is_empty(),
            "should find 'UNTAGGED_REQUESTS_SQL' definition"
        );
        assert!(defs[0].is_definition);
        assert!(defs[0].def_range.is_some());

        // Non-exported const also detected
        let defs = find_defs_treesitter(
            std::path::Path::new("test.ts"),
            "unexported",
            &ts_lang,
            Some(crate::types::Lang::TypeScript),
            code,
            lines,
            SystemTime::now(),
        );
        assert!(!defs.is_empty(), "should find 'unexported' definition");
        assert!(defs[0].is_definition);
    }

    #[test]
    fn deeply_nested_definitions_keep_raw_uniqueness() {
        for (lang, path, query, expected_line, code) in [
            (
                crate::types::Lang::TypeScript,
                "test.ts",
                "dispatch",
                2,
                "export class Alpha {\n  dispatch(): number {\n    return 1;\n  }\n}\n",
            ),
            (
                crate::types::Lang::Rust,
                "test.rs",
                "method",
                3,
                "pub mod a {\n    pub mod b {\n        pub fn method() {}\n    }\n}\n",
            ),
        ] {
            let ts_lang = crate::lang::outline::outline_language(lang).unwrap();
            let defs = find_defs_treesitter(
                std::path::Path::new(path),
                query,
                &ts_lang,
                Some(lang),
                code,
                code.lines().count() as u32,
                SystemTime::now(),
            );
            assert_eq!(defs.len(), 1, "{query}: expected one raw definition");
            assert_eq!(defs[0].line, expected_line);
            assert!(defs[0].is_definition);
        }
    }

    #[test]
    fn ruby_method_survives_the_default_display_cap() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("marker.rb"),
            "def language_marker\n  1\nend\n",
        )
        .unwrap();
        for index in 1..=25 {
            let docs = tmp.path().join(format!("docs{index}"));
            std::fs::create_dir(&docs).unwrap();
            std::fs::write(
                docs.join("language_marker.md"),
                "# language_marker\n\ntext\n",
            )
            .unwrap();
        }

        let result = search("language_marker", tmp.path(), None, None, false).unwrap();
        assert_eq!(result.definitions, 26);
        assert!(
            result
                .matches
                .iter()
                .any(|m| m.is_definition && m.path.ends_with("marker.rb")),
            "Ruby method was dropped from the capped results: {:?}",
            result.matches
        );
    }

    #[test]
    fn deeply_nested_call_site_is_not_a_definition() {
        // Cap removal must descend without reclassifying usages: a deeply-nested
        // *call* to `helper` (no definition of that name in scope) must yield no
        // definition matches. Guards against the walk turning call sites into
        // false-positive defs now that it recurses past the old depth-3 fence.
        let rust_code = "\
pub mod a {
    pub mod b {
        pub fn caller() {
            helper();
        }
    }
}
";
        let rust_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();
        let defs = find_defs_treesitter(
            std::path::Path::new("test.rs"),
            "helper",
            &rust_lang,
            Some(crate::types::Lang::Rust),
            rust_code,
            rust_code.lines().count() as u32,
            SystemTime::now(),
        );
        assert!(
            defs.is_empty(),
            "a deeply-nested call site is not a definition, got {defs:?}"
        );
    }

    #[test]
    fn pathological_nesting_finds_definitions_without_a_depth_cap() {
        // Each Rust module level adds two AST levels (mod_item → declaration_list),
        // so a fn under N modules sits at AST depth 2N+1. The iterative ast-grep
        // walk has no recursion guard, so depth 401 still finds the definition.
        let rust_lang = crate::lang::outline::outline_language(crate::types::Lang::Rust).unwrap();

        let deep = format!(
            "{}pub fn target() {{}}\n{}",
            "pub mod m {\n".repeat(200),
            "}\n".repeat(200)
        );

        let defs = find_defs_treesitter(
            std::path::Path::new("deep.rs"),
            "target",
            &rust_lang,
            Some(crate::types::Lang::Rust),
            &deep,
            deep.lines().count() as u32,
            SystemTime::now(),
        );
        assert_eq!(
            defs.iter()
                .filter(|d| d.is_definition)
                .map(|d| d.line)
                .collect::<Vec<_>>(),
            vec![201],
            "fn nested 200 modules deep must be found once at its line, got {defs:?}"
        );
    }

    /// Helper: search for an Elixir definition by name in a code snippet.
    fn elixir_find(code: &str, name: &str) -> Vec<Match> {
        let ts_lang = crate::lang::outline::outline_language(crate::types::Lang::Elixir).unwrap();
        let lines = code.lines().count() as u32;
        find_defs_treesitter(
            std::path::Path::new("test.ex"),
            name,
            &ts_lang,
            Some(crate::types::Lang::Elixir),
            code,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn elixir_multi_clause_and_no_arg() {
        let code = r#"defmodule Dispatch do
  def handle(:ok), do: :success
  def handle(:error), do: :failure

  def version, do: "1.0"
end
"#;
        // Multi-clause: both clauses should be found
        let defs = elixir_find(code, "handle");
        assert!(
            defs.len() >= 2,
            "should find both 'handle' clauses, got {}: {defs:?}",
            defs.len()
        );

        // No-arg function (bare identifier, no parens)
        assert!(
            !elixir_find(code, "version").is_empty(),
            "should find no-arg 'version'"
        );
    }

    #[test]
    fn elixir_protocol_impl_exception() {
        let code = r"defprotocol Printable do
  @callback format(t) :: String.t()
  def to_string(data)
end

defimpl Printable, for: User do
  def to_string(user), do: user.name
end

defmodule MyError do
  defexception [:message, :code]
end
";
        // Protocol + defimpl: both indexed under the protocol name "Printable"
        let defs = elixir_find(code, "Printable");
        assert!(
            defs.len() >= 2,
            "should find both defprotocol and defimpl for 'Printable', got {}",
            defs.len()
        );

        // defexception
        assert!(
            !elixir_find(code, "defexception").is_empty(),
            "should find 'defexception'"
        );

        // Module containing exception
        assert!(
            !elixir_find(code, "MyError").is_empty(),
            "should find 'MyError' module"
        );
    }

    fn md_find(content: &str, query: &str) -> Vec<Match> {
        let lines = content.lines().count() as u32;
        find_defs_markdown_buf(
            std::path::Path::new("test.md"),
            query,
            content,
            lines,
            SystemTime::now(),
        )
    }

    #[test]
    fn markdown_heading_named_for_query_matches() {
        let content = "# Intro\n\n## parseCitations\n\nProse.\n";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert!(defs[0].is_definition);
        assert_eq!(defs[0].def_weight, 30);
    }

    #[test]
    fn markdown_heading_levels_one_through_six() {
        for level in 1..=6 {
            let hashes = "#".repeat(level);
            let content = format!("{hashes} parseCitations\n");
            assert_eq!(md_find(&content, "parseCitations").len(), 1, "h{level}");
        }
        // h7 is not a heading
        assert!(md_find("####### parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_heading_without_query_does_not_match() {
        let content = "## Other section\n\n## Another heading\n";
        assert!(md_find(content, "parseCitations").is_empty());
    }

    #[test]
    fn markdown_substring_inside_word_does_not_match() {
        // query "func" must not match "function" — that's the maintainer's
        // word-boundary concern. Same for "factor" inside "refactoring".
        assert!(md_find("## function pointers\n", "func").is_empty());
        assert!(md_find("## refactoring guidelines\n", "factor").is_empty());
        assert!(md_find("## getCitationsBatch\n", "Citations").is_empty());
    }

    #[test]
    fn markdown_whole_word_in_phrase_matches() {
        // Whole-word match anywhere in the heading text is a definition —
        // a heading like `## How parseCitations works` IS naming the symbol.
        let defs = md_find("## How parseCitations works\n", "parseCitations");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_query_with_hyphen_matches() {
        // Tracking-doc identifiers like `GUM-1732` must match. The hyphen
        // is part of the query; word-boundary check applies only at the ends.
        let defs = md_find("## GUM-1732: Cost attribution\n", "GUM-1732");
        assert_eq!(defs.len(), 1);
    }

    #[test]
    fn markdown_code_block_lines_do_not_match() {
        // Fenced code block — line is not an ATX heading, even though
        // the text contains `function parseCitations`.
        let content = "## Real heading\n\n```ts\nfunction parseCitations() {}\n```\n";
        let defs = md_find(content, "parseCitations");
        assert!(defs.is_empty(), "fenced-code mention is not a definition");

        // Indented code block (4+ space indent) — a `## ...` line indented
        // 4 spaces is a code block per CommonMark, not a heading.
        let content = "Intro.\n\n    ## parseCitations\n";
        assert!(
            md_find(content, "parseCitations").is_empty(),
            "4-space-indented `## foo` is a code block, not a heading"
        );
    }

    #[test]
    fn markdown_heading_with_up_to_three_space_indent_matches() {
        // 0-3 space indents are valid ATX headings per CommonMark.
        for indent in 0..=3 {
            let content = format!("{}## parseCitations\n", " ".repeat(indent));
            assert_eq!(
                md_find(&content, "parseCitations").len(),
                1,
                "indent {indent} should be a heading"
            );
        }
    }

    #[test]
    fn markdown_heading_with_trailing_hashes_matches() {
        // ATX allows optional trailing `#`s — strip them before matching.
        assert_eq!(md_find("## parseCitations ##\n", "parseCitations").len(), 1);
        assert_eq!(
            md_find("### parseCitations ###\n", "parseCitations").len(),
            1
        );
    }

    #[test]
    fn markdown_hashes_without_space_are_not_headings() {
        // `##foo` (no space after `#`s) is not a heading.
        assert!(md_find("##parseCitations\n", "parseCitations").is_empty());
    }

    #[test]
    fn markdown_section_span_runs_to_next_same_level_heading() {
        // `## parseCitations` body ends at the next `## ...` (same level).
        // The blank line on line 4 (between body and next heading) is
        // trimmed, so the span ends at line 3.
        let content = "\
## parseCitations

Body line.

## Other section

Unrelated.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_runs_to_higher_level_heading() {
        // A `## ...` ends a sub-section under `### parseCitations` because
        // the outer heading is higher level (smaller hash count). The blank
        // line preceding `## Outer two` is trimmed.
        let content = "\
## Outer

### parseCitations

Body.

## Outer two
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 3);
        assert_eq!(defs[0].def_range, Some((3, 5)));
    }

    #[test]
    fn markdown_section_span_skips_deeper_subheadings() {
        // A `### ...` does NOT end the enclosing `## parseCitations`
        // section — only same-or-higher-level headings do.
        let content = "\
## parseCitations

Lead-in.

### Detail

Subprose.

## Next
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 7)));
    }

    #[test]
    fn markdown_section_span_runs_to_eof_when_no_following_heading() {
        let content = "\
## parseCitations

Body to end.
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        // Three content lines; trailing newline does not produce a 4th.
        assert_eq!(defs[0].def_range, Some((1, 3)));
    }

    #[test]
    fn markdown_section_span_handles_heading_with_no_body() {
        // Adjacent headings: span is just the heading line itself.
        let content = "\
## parseCitations
## Other
";
        let defs = md_find(content, "parseCitations");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[0].def_range, Some((1, 1)));
    }

    #[test]
    fn stratify_for_display_keeps_code_defs_above_doc_defs() {
        // When the cap drops matches, real code defs must keep their slots
        // and doc-heading defs slide below them. Rank order within each
        // stratum is preserved by the stable sort.
        let mk = |line: u32, weight: u16, is_definition: bool| Match {
            path: PathBuf::from("test.rs"),
            line,
            text: String::new(),
            is_definition,
            exact: false,
            file_lines: 100,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: weight,
            impl_target: None,
        };

        // Pre-cap order (after rank::sort): doc def, code def, doc def, code def, usage.
        let mut matches = vec![
            mk(1, 30, true), // doc def — high relevance
            mk(2, 70, true), // code def
            mk(3, 30, true), // doc def
            mk(4, 70, true), // code def
            mk(5, 0, false), // usage
        ];
        matches.sort_by_key(stratum_for_display);

        // Code defs first (stable order: line 2 before line 4),
        // then doc defs (line 1 before line 3), then the usage.
        let lines: Vec<u32> = matches.iter().map(|m| m.line).collect();
        assert_eq!(lines, vec![2, 4, 1, 3, 5]);

        // Truncate-to-2 should keep both code defs, drop both doc defs.
        matches.truncate(2);
        assert!(
            matches.iter().all(|m| m.def_weight >= 60),
            "displayed slice after cap must be all code defs, got {:?}",
            matches.iter().map(|m| m.def_weight).collect::<Vec<_>>()
        );
    }

    #[test]
    fn full_flag_raises_match_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scope = dir.path();

        // Create 15 Rust files each defining WidelyUsedThing.
        for i in 0..15 {
            let path = scope.join(format!("file_{i:02}.rs"));
            std::fs::write(&path, "pub fn WidelyUsedThing() {}\n").expect("write");
        }

        let result_default =
            search("WidelyUsedThing", scope, None, None, false).expect("search default");
        let result_full = search("WidelyUsedThing", scope, None, None, true).expect("search full");

        // Default cap is 10 — should not exceed it.
        assert!(
            result_default.matches.len() <= 10,
            "default: expected ≤10 matches, got {}",
            result_default.matches.len()
        );
        // Full cap is 100 — all 15 definitions should be visible.
        assert!(
            result_full.matches.len() > 10,
            "full: expected >10 matches, got {}",
            result_full.matches.len()
        );
        // total_found is measured pre-truncation and should be equal.
        assert_eq!(
            result_default.total_found, result_full.total_found,
            "total_found must be the same regardless of full flag"
        );
    }

    #[test]
    fn filtered_definitions_skip_files_without_the_required_text_and_quit_at_the_cap() {
        let root = tempfile::tempdir().expect("tempdir");
        for index in 0..40 {
            std::fs::write(
                root.path().join(format!("other{index:02}.go")),
                format!(
                    "package p\n\nfunc (a *Other{index}) Validate() error {{\n\treturn nil\n}}\n"
                ),
            )
            .expect("write");
        }
        for index in 0..30 {
            std::fs::write(
                root.path().join(format!("opt{index:02}.go")),
                "package p\n\nfunc (o *Options) Validate() error {\n\treturn nil\n}\n",
            )
            .expect("write");
        }
        let inspected = AtomicUsize::new(0);
        let keep = |m: &Match| {
            inspected.fetch_add(1, Ordering::Relaxed);
            m.text.contains("*Options)")
        };
        let filter = DefinitionFilter {
            required_text: "Options",
            keep: &keep,
        };
        let cache = crate::cache::OutlineCache::new();
        let result =
            search_cached_filtered_definitions("Validate", root.path(), None, &cache, 1, &filter)
                .expect("search");
        let returned = result.matches.iter().filter(|m| m.is_definition).count();
        assert_eq!(returned, 10, "cap is 10 at the smallest budget");
        assert!(
            result.definitions > returned,
            "early quit must show as partial"
        );
        assert!(result
            .matches
            .iter()
            .all(|m| m.text.contains("*Options)") || !m.is_definition));
        assert!(
            inspected.load(Ordering::Relaxed) <= 30,
            "files without the receiver type must not be parsed"
        );

        let complete = search_cached_filtered_definitions(
            "Validate",
            root.path(),
            None,
            &cache,
            40_000,
            &filter,
        )
        .expect("search");
        assert_eq!(complete.definitions, 30);
        assert_eq!(
            complete.matches.iter().filter(|m| m.is_definition).count(),
            30
        );
    }
}
