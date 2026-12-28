//! The canonical `tilth_search` engine: deterministic query routing (path ->
//! Go signature -> declaration shape (`pub fn run(&self)`, `Owner::name`) ->
//! regex -> signature-prefix normalization -> filename-shaped miss ->
//! symbol/ambiguous -> literal -> miss) with bounded definition enrichment on
//! unique hits, plus a `follow` branch that executes the continuation hints a
//! prior result handed back (see
//! `.hallouminate/wiki/adr/tilth-search-v2-roadmap-006.md`).

use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use crate::cache::OutlineCache;
use crate::index::bloom::BloomFilterCache;
use crate::session::Session;
use crate::telemetry::{SearchTelemetryRecord, TelemetrySink};
use crate::types::Match;

use super::require_cwd;

/// Characters that mark a query as a regex pattern. `.` and `/` are
/// deliberately excluded so ordinary paths (`src/mcp/mod.rs`) never trip
/// this before the path route gets first look.
const REGEX_METACHARS: &[char] = &[
    '\\', '+', '*', '?', '(', ')', '[', ']', '|', '^', '$', '{', '}',
];

/// The inner pattern of a `/pattern/` regex query, as in the CLI's `classify`.
/// A wrapper with no regex metacharacter inside stays for the literal route.
fn slash_regex(query: &str) -> Option<&str> {
    let inner = query.strip_prefix('/')?.strip_suffix('/')?;
    inner
        .chars()
        .any(|c| REGEX_METACHARS.contains(&c))
        .then_some(inner)
}

mod continuations;
use continuations::{Follow, Target};

struct SearchFailure {
    message: String,
    class: &'static str,
}

impl SearchFailure {
    fn new(message: impl Into<String>, class: &'static str) -> Self {
        Self {
            message: message.into(),
            class,
        }
    }
}

struct SearchRun {
    response: String,
    route: String,
    routes_tried: Vec<String>,
    partial: bool,
    budget_limited: bool,
}

pub(in crate::mcp) fn tool_search_v2(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    bloom: &BloomFilterCache,
    telemetry: &TelemetrySink,
    client: &str,
    worktree: &str,
) -> Result<String, String> {
    let start = Instant::now();
    let first_call = session.search_count() == 0;
    let run = run_search_v2(args, cache, session, bloom);
    let mut record = SearchTelemetryRecord {
        verb: "tilth_search".into(),
        version: crate::telemetry::SCHEMA_VERSION,
        route: "error".into(),
        routes_tried: Vec::new(),
        first_call,
        latency_ms: 0,
        result_tokens: 0,
        partial: false,
        budget_limited: false,
        client: client.into(),
        worktree: worktree.into(),
        outcome: "ok".into(),
        error_class: None,
    };
    let result = match run {
        Ok(success) => {
            record.route = success.route;
            record.routes_tried = success.routes_tried;
            record.result_tokens = crate::types::estimate_tokens(success.response.len() as u64);
            record.partial = success.partial;
            record.budget_limited = success.budget_limited;
            Ok(success.response)
        }
        Err(failure) => {
            record.route = failure.class.into();
            record.outcome = "error".into();
            record.error_class = Some(failure.class.into());
            Err(failure.message)
        }
    };
    record.latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let _ = telemetry.record(&record);
    result
}

fn run_search_v2(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    bloom: &BloomFilterCache,
) -> Result<SearchRun, SearchFailure> {
    let object = args
        .as_object()
        .ok_or_else(|| SearchFailure::new("search arguments must be an object", "bad_object"))?;
    // Keep dispatch error precedence while recording rejected budgets here.
    let budget = match args.get("budget") {
        None => crate::budget::DEFAULT_BUDGET,
        Some(value) => value
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| SearchFailure::new("budget must be a positive integer", "bad_budget"))?,
    };
    let cwd = require_cwd(args).map_err(|e| SearchFailure::new(e, "bad_cwd"))?;
    if object
        .keys()
        .any(|k| !matches!(k.as_str(), "queries" | "cwd" | "budget" | "glob"))
    {
        return Err(SearchFailure::new(
            "search accepts only queries, cwd, and budget",
            "unknown_keys",
        ));
    }
    let top_glob = match object.get("glob") {
        None => None,
        Some(Value::String(glob)) => Some(glob.as_str()),
        Some(_) => return Err(SearchFailure::new("glob must be a string", "bad_glob")),
    };
    if top_glob.is_some() {
        validate_entry_glob(object, cwd, "bad_glob")?;
    }
    let entries = args
        .get("queries")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchFailure::new("missing queries", "missing_queries"))?;
    if entries.is_empty() {
        return Err(SearchFailure::new(
            format!("queries must contain 1-10 entries; got {}", entries.len()),
            "empty_queries",
        ));
    }
    if entries.len() > 10 {
        return Err(SearchFailure::new(
            format!("queries must contain 1-10 entries; got {}", entries.len()),
            "oversized_queries",
        ));
    }
    let mut follows: Vec<Option<Follow>> = Vec::with_capacity(entries.len());
    // A pattern that does not compile fails only its own entry.
    let mut pattern_errors: Vec<Option<String>> = Vec::with_capacity(entries.len());
    let mut structural = crate::search::StructuralPatterns::default();
    for entry in entries {
        let object = entry
            .as_object()
            .ok_or_else(|| SearchFailure::new("each entry must be an object", "bad_query_entry"))?;
        if ["query", "follow", "pattern"]
            .iter()
            .filter(|key| object.contains_key(**key))
            .count()
            != 1
        {
            return Err(SearchFailure::new(
                "each entry requires exactly one of query, follow, or pattern",
                "bad_query_entry",
            ));
        }
        if let Some(hint) = object.get("follow") {
            if object.len() != 1 {
                return Err(SearchFailure::new(
                    "follow entries accept only follow",
                    "bad_follow",
                ));
            }
            follows.push(Some(
                Follow::parse_shape(hint).map_err(|e| SearchFailure::new(e, "bad_follow"))?,
            ));
            pattern_errors.push(None);
        } else if object.contains_key("pattern") {
            pattern_errors.push(parse_structural_entry(object, cwd, &mut structural)?);
            follows.push(None);
        } else {
            if object.keys().any(|k| k != "query" && k != "glob") {
                return Err(SearchFailure::new(
                    "query entries accept only query and glob",
                    "bad_query_entry",
                ));
            }
            if !entry["query"].is_string() {
                return Err(SearchFailure::new(
                    "query must be a string",
                    "bad_query_entry",
                ));
            }
            validate_entry_glob(object, cwd, "bad_query_entry")?;
            follows.push(None);
            pattern_errors.push(None);
        }
    }
    let mut results: Vec<(Value, Option<FileCounts>)> = Vec::with_capacity(entries.len());
    let mut pending_seen = Vec::new();
    let mut routes_tried = Vec::with_capacity(entries.len());
    let mut normalizations = Vec::new();
    let mut failed = 0;
    let mut first_failure: Option<SearchFailure> = None;
    let entry_budget = budget / entries.len().max(1) as u64;
    for ((entry, follow), pattern_error) in entries.iter().zip(&follows).zip(&pattern_errors) {
        let mut counts = None;
        let (mut result, route, diagnostic) = if let Some(follow) = follow {
            session.record_follow();
            match follow.execute(cwd, bloom, cache) {
                Ok(result) => (result, follow.kind.clone(), None),
                Err(message) => {
                    let mut result = base_result(follow.query(), "error", "error");
                    result["error"] = json!(message);
                    result["completeness"] = json!("partial");
                    failed += 1;
                    first_failure.get_or_insert(SearchFailure::new(message, "route_error"));
                    (result, "error".to_string(), None)
                }
            }
        } else if let Some(pattern) = entry.get("pattern").and_then(Value::as_str) {
            let language = entry["language"].as_str().unwrap();
            session.record_structural_search();
            let (result, route, file_counts, failure) = match pattern_error {
                Some(message) => structural_error(pattern, message.clone()),
                None => execute_structural_entry(
                    &structural,
                    language,
                    pattern,
                    cwd,
                    entry.get("glob").and_then(Value::as_str).or(top_glob),
                    cache,
                ),
            };
            counts = file_counts;
            if let Some(message) = failure {
                failed += 1;
                let class = if pattern_error.is_some() {
                    "bad_structural"
                } else {
                    "route_error"
                };
                first_failure.get_or_insert(SearchFailure::new(message, class));
            }
            (result, route, None)
        } else {
            let query = entry["query"].as_str().unwrap();
            match route_query(
                query,
                entry.get("glob").and_then(Value::as_str).or(top_glob),
                cwd,
                cache,
                session,
                entry_budget,
            ) {
                Ok(routed) => routed,
                Err(error) => {
                    let message = error.to_string();
                    let mut result = base_result(query, "error", "error");
                    result["error"] = json!(message);
                    result["completeness"] = json!("partial");
                    failed += 1;
                    first_failure.get_or_insert(SearchFailure::new(message, "route_error"));
                    (result, "error".to_string(), None)
                }
            }
        };
        routes_tried.push(route);
        pending_seen.extend(take_pending_seen(&mut result, results.len()));
        results.push((result, counts));
        if let Some(diagnostic) = diagnostic {
            normalizations.push(diagnostic);
        }
    }
    if failed == entries.len() {
        return Err(first_failure.unwrap_or_else(|| SearchFailure::new("", "route_error")));
    }
    let partial = results.iter().any(|(r, _)| r["completeness"] == "partial");
    let route = if routes_tried.len() > 1 {
        "batch".to_string()
    } else {
        routes_tried[0].clone()
    };
    let diagnostics = if normalizations.is_empty() {
        json!({})
    } else {
        json!({"normalizations": normalizations})
    };
    let (mut output, budget_limited) = reduce_response(results, &diagnostics, budget)
        .map_err(|e| SearchFailure::new(e, "budget_error"))?;
    if !pending_seen.is_empty() && output.len() <= super::read::HOST_VISIBLE_MAX {
        let response: Value = serde_json::from_str(&output)
            .map_err(|e| SearchFailure::new(e.to_string(), "budget_error"))?;
        record_returned_seen(&response, &pending_seen, session);
        output = serde_json::to_string(&response)
            .map_err(|e| SearchFailure::new(e.to_string(), "budget_error"))?;
    }
    debug_assert!(budget_limited || crate::types::estimate_tokens(output.len() as u64) <= budget);
    Ok(SearchRun {
        response: output,
        route,
        routes_tried,
        partial,
        budget_limited,
    })
}

/// Check that an entry's optional `glob` is a string and builds a walker.
fn validate_entry_glob(
    object: &serde_json::Map<String, Value>,
    cwd: &Path,
    class: &'static str,
) -> Result<(), SearchFailure> {
    let glob = match object.get("glob") {
        None => None,
        Some(Value::String(glob)) => Some(glob.as_str()),
        Some(_) => return Err(SearchFailure::new("glob must be a string", class)),
    };
    crate::search::walker(cwd, glob)
        .map(|_| ())
        .map_err(|error| SearchFailure::new(error.to_string(), class))
}

/// Validate one structural entry and compile its pattern into `structural`.
/// A malformed entry fails the request; a pattern or language that does not
/// compile returns its message so only that entry fails.
fn parse_structural_entry(
    object: &serde_json::Map<String, Value>,
    cwd: &Path,
    structural: &mut crate::search::StructuralPatterns,
) -> Result<Option<String>, SearchFailure> {
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "pattern" | "language" | "glob"))
    {
        return Err(SearchFailure::new(
            "structural entries accept only pattern, language, and glob",
            "bad_structural",
        ));
    }
    let pattern = object
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| SearchFailure::new("pattern must be a string", "bad_structural"))?;
    let language = object
        .get("language")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            SearchFailure::new(
                format!(
                    "language must be {}",
                    crate::lang::spec::structural_language_list()
                ),
                "bad_structural",
            )
        })?;
    validate_entry_glob(object, cwd, "bad_structural")?;
    Ok(structural.prepare(language, pattern).err())
}

/// Build the result record for one structural scan, returning it with the
/// per-file match counts the budget trim needs.
fn structural_result(
    scan: crate::search::StructuralScan,
    pattern: &str,
    language: &str,
) -> (Value, FileCounts) {
    let mut result = base_result(
        pattern,
        "structural",
        if scan.retained == 0 { "no_match" } else { "ok" },
    );
    result["language"] = json!(language);
    result["view"] = json!("matches");
    let total: usize = scan.file_counts.values().sum();
    result["total_matches"] = json!(total);
    result["files_matched"] = json!(scan.file_counts.len());
    result["items"] = json!(scan.groups);
    if scan.limited {
        result["note"] = json!(format!(
            "Showing the first {} of {total} matches. Narrow with glob.",
            scan.retained
        ));
        result["match_limited"] = json!(true);
    }
    if scan.skipped_files > 0 {
        result["skipped_files"] = json!(scan.skipped_files);
    }
    if scan.limited || scan.skipped_files > 0 {
        mark_partial(&mut result);
    }
    (result, scan.file_counts)
}

/// Execute one prepared structural entry without aborting sibling entries.
fn execute_structural_entry(
    structural: &crate::search::StructuralPatterns,
    language: &str,
    pattern: &str,
    cwd: &Path,
    glob: Option<&str>,
    cache: &OutlineCache,
) -> (Value, String, Option<FileCounts>, Option<String>) {
    match structural.search(language, pattern, cwd, glob, cache) {
        Ok(scan) => {
            let (result, counts) = structural_result(scan, pattern, language);
            (result, "structural".into(), Some(counts), None)
        }
        Err(error) => structural_error(pattern, error.to_string()),
    }
}

/// The error record for one structural entry that cannot run.
fn structural_error(
    pattern: &str,
    message: String,
) -> (Value, String, Option<FileCounts>, Option<String>) {
    let mut result = base_result(pattern, "error", "error");
    result["error"] = json!(&message);
    result["completeness"] = json!("partial");
    (result, "error".into(), None, Some(message))
}

/// Mark a result incomplete. Only an `ok` status degrades to `partial`; an
/// `ambiguous` or `no_match` verdict keeps its own meaning and carries the
/// incompleteness in `completeness`.
fn mark_partial(result: &mut Value) {
    if result["status"] == "ok" {
        result["status"] = json!("partial");
    }
    result["completeness"] = json!("partial");
}

/// Optional payloads a budget trim may drop, as `(owner, field)`. A `None`
/// owner addresses the result record itself, `Some(key)` a nested object.
const REMOVABLE: [(Option<&str>, &str); 4] = [
    (None, "core"),
    (None, "preview"),
    (None, "items"),
    (None, "candidates"),
];

/// Serialize the response, dropping optional payloads until the token estimate
/// fits `budget`. Each result carries the per-file match counts that let a
/// structural result narrow instead of vanish. Plain payloads go first,
/// largest-first and sized once up front (dropping one never changes another's
/// size). Structural `items` are narrowed last by `narrow_structural` against
/// the length the other drops left, and re-serialized per narrowed result.
/// Length is tracked by exact deltas, so the whole response is serialized once
/// more at the end. Entries are never removed, so a budget too small
/// for the required metadata returns them over budget, every result flagged
/// `budget_limited`. Returns the output and whether any result was budget-limited.
fn reduce_response(
    results: Vec<(Value, Option<FileCounts>)>,
    diagnostics: &Value,
    budget: u64,
) -> Result<(String, bool), String> {
    let (results, counts): (Vec<Value>, Vec<Option<FileCounts>>) = results.into_iter().unzip();
    let mut response = json!({"results": results, "diagnostics": diagnostics});
    let output = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    let mut len = output.len();
    if crate::types::estimate_tokens(len as u64) <= budget {
        return Ok((output, false));
    }
    let Some(results) = response["results"].as_array() else {
        return Err("search response must carry a results array".into());
    };
    let mut candidates: Vec<(usize, Option<&str>, &str, usize)> = Vec::new();
    for (index, result) in results.iter().enumerate() {
        for (owner, field) in REMOVABLE {
            let parent = match owner {
                None => result.as_object(),
                Some(key) => result.get(key).and_then(Value::as_object),
            };
            let Some(parent) = parent else { continue };
            let Some(value) = parent.get(field) else {
                continue;
            };
            // Dropping the field removes `"field":<value>` plus its separating
            // comma, which is there whenever the owner keeps another member.
            let size = field.len() + 3 + usize::from(parent.len() > 1) + value.to_string().len();
            candidates.push((index, owner, field, size));
        }
    }
    // Stable sort: equally sized payloads keep result order, then `REMOVABLE` order.
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.3));
    let (structural, plain): (Vec<_>, Vec<_>) =
        candidates
            .into_iter()
            .partition(|&(index, owner, field, _)| {
                owner.is_none()
                    && field == "items"
                    && counts[index].as_ref().is_some_and(|c| !c.is_empty())
            });

    for (index, owner, field, _) in plain {
        if crate::types::estimate_tokens(len as u64) <= budget {
            break;
        }
        let result = &mut response["results"][index];
        let before = result.to_string().len();
        let removed = match owner {
            None => result.as_object_mut().and_then(|o| o.remove(field)),
            Some(key) => result[key].as_object_mut().and_then(|o| o.remove(field)),
        };
        if removed.is_none() {
            continue;
        }
        // `continue` and `core_end` point past the dropped lines; without
        // `core` they would hide the lines before them.
        if owner.is_none() && field == "core" {
            if let Some(object) = result.as_object_mut() {
                object.remove("continue");
                object.remove("core_end");
            }
        }
        if let Some(key) = owner {
            result[key]["coverage"] = json!("partial");
        }
        mark_partial(result);
        result["budget_limited"] = json!(true);
        len = len + result.to_string().len() - before;
    }
    let mut narrowed_originals: Vec<(usize, Value)> = Vec::new();
    for (index, ..) in structural {
        if crate::types::estimate_tokens(len as u64) <= budget {
            break;
        }
        let Some(counts) = counts[index].as_ref() else {
            continue;
        };
        let result = &mut response["results"][index];
        let rest = len - result.to_string().len();
        let narrowed = narrow_structural(result, counts, &|bytes| {
            crate::types::estimate_tokens((rest + bytes) as u64) <= budget
        });
        len = rest + narrowed.to_string().len();
        narrowed_originals.push((index, std::mem::replace(result, narrowed)));
    }
    // Early narrows were sized against the later results' full `items`; once
    // those shrink, re-narrow each against the final length and keep any
    // richer view that now fits.
    for (index, original) in &narrowed_originals {
        let Some(counts) = counts[*index].as_ref() else {
            continue;
        };
        let result = &mut response["results"][*index];
        let current = result.to_string().len();
        let rest = len - current;
        let renarrowed = narrow_structural(original, counts, &|bytes| {
            crate::types::estimate_tokens((rest + bytes) as u64) <= budget
        });
        let renarrowed_len = renarrowed.to_string().len();
        if renarrowed_len > current {
            len = rest + renarrowed_len;
            *result = renarrowed;
        }
    }
    if crate::types::estimate_tokens(len as u64) > budget {
        // Entries are required metadata, so a budget below their size
        // cannot be honored. Return them, flagged, instead of failing the call.
        for result in response["results"].as_array_mut().into_iter().flatten() {
            result["budget_limited"] = json!(true);
        }
    }
    let output = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    let budget_limited = response["results"]
        .as_array()
        .is_some_and(|results| results.iter().any(|r| r["budget_limited"] == true));
    Ok((output, budget_limited))
}

/// A longer file list is not actionable for an agent, so it skips to directory counts.
const MAX_LISTED_FILES: usize = 100;

/// Matches per file for one structural result, counted before the retention cap.
type FileCounts = std::collections::BTreeMap<String, usize>;

/// Directory-count groups keyed by `(directory, direct)`. A `direct` group holds
/// only that directory's own files and matches the glob `<dir>/*`; any other
/// group holds its whole subtree and matches `<dir>/**`. Picks the smallest
/// depth (at least 1) that yields two groups, else the deepest. Root-level
/// files group as `.`. Values are `(matches, files)`.
fn directory_groups(
    counts: &FileCounts,
) -> std::collections::BTreeMap<(String, bool), (usize, usize)> {
    let max_depth = counts
        .keys()
        .map(|path| path.matches('/').count())
        .max()
        .unwrap_or(0)
        .max(1);
    let group = |depth: usize| {
        let mut groups = std::collections::BTreeMap::<(String, bool), (usize, usize)>::new();
        for (path, count) in counts {
            let key = match path.rsplit_once('/') {
                None => (".".to_string(), false),
                Some((parent, _)) => {
                    let parts: Vec<&str> = parent.split('/').collect();
                    if parts.len() < depth {
                        (parent.to_string(), true)
                    } else {
                        (parts[..depth].join("/"), false)
                    }
                }
            };
            let entry = groups.entry(key).or_default();
            entry.0 += count;
            entry.1 += 1;
        }
        groups
    };
    let mut groups = group(1);
    for depth in 2..=max_depth {
        if groups.len() >= 2 {
            break;
        }
        groups = group(depth);
    }
    groups
}

const GLOB_METACHARS: [char; 7] = ['[', ']', '{', '}', '*', '?', '\\'];

/// Escape glob metacharacters so a literal path can be a `glob` value.
fn escape_glob(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if GLOB_METACHARS.contains(&c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Replace a structural result's `items` that no longer fit the budget with the
/// richest view that does: a prefix of the single matched file, per-file
/// counts, per-directory counts, or nothing. `fits` takes the candidate
/// result's serialized length. When no view fits, returns the plain
/// `items`-removed result, which is never larger than any view.
fn narrow_structural(result: &Value, counts: &FileCounts, fits: &dyn Fn(usize) -> bool) -> Value {
    let mut base = result.clone();
    if let Some(object) = base.as_object_mut() {
        object.remove("items");
    }
    mark_partial(&mut base);
    base["budget_limited"] = json!(true);
    let fitting = |candidate: &Value| fits(candidate.to_string().len());
    prefix_tier(result, &base, counts, fits)
        .or_else(|| files_tier(&base, counts).filter(fitting))
        .or_else(|| directories_tier(&base, counts).filter(fitting))
        .or_else(|| none_tier(&base, counts).filter(fitting))
        .unwrap_or(base)
}

/// Longest prefix of a single file's matches that fits. Each match is
/// serialized once; a prefix's length is the empty candidate's length plus the
/// match lengths, their commas, and the extra digits of the repeated count.
fn prefix_tier(
    result: &Value,
    base: &Value,
    counts: &FileCounts,
    fits: &dyn Fn(usize) -> bool,
) -> Option<Value> {
    if counts.len() != 1 {
        return None;
    }
    let total: usize = counts.values().sum();
    let path = counts.keys().next()?;
    let matches = result["items"][0]["matches"].as_array()?;
    let tag = result["items"][0].get("tag");
    let build = |keep: usize| {
        let mut candidate = base.clone();
        let mut item = json!({"path": path, "matches": matches[..keep]});
        if let Some(tag) = tag {
            item["tag"] = tag.clone();
        }
        candidate["items"] = json!([item]);
        candidate["shown"] = json!(keep);
        candidate["note"] = json!(format!(
            "Showing the first {keep} of {total} matches in {path}. Raise budget to see more."
        ));
        candidate
    };
    let mut prefix_sums = Vec::with_capacity(matches.len() + 1);
    prefix_sums.push(0);
    for item in matches {
        prefix_sums.push(prefix_sums.last().unwrap() + item.to_string().len());
    }
    let empty = build(0).to_string().len();
    let len_for = |keep: usize| {
        let digits = keep.checked_ilog10().map_or(1, |log| log as usize + 1);
        empty + prefix_sums[keep] + keep.saturating_sub(1) + 2 * (digits - 1)
    };
    let (mut low, mut high) = (0, matches.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(len_for(middle)) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 {
        return None;
    }
    let candidate = build(low);
    debug_assert_eq!(candidate.to_string().len(), len_for(low));
    Some(candidate)
}

fn files_tier(base: &Value, counts: &FileCounts) -> Option<Value> {
    if counts.len() > MAX_LISTED_FILES {
        return None;
    }
    let total: usize = counts.values().sum();
    let mut files = base.clone();
    files["view"] = json!("files");
    files["files"] = Value::Array(
        counts
            .iter()
            .map(|(path, count)| json!([path, count]))
            .collect(),
    );
    let mut note = format!(
        "Too many matches ({total} in {} files) for the budget. Rerun this entry with glob set to a listed path.",
        counts.len()
    );
    if counts.keys().any(|path| !path.contains('/')) {
        note.push_str(" Prefix a top-level file with / to match only that file.");
    }
    files["note"] = json!(note);
    Some(files)
}

fn directories_tier(base: &Value, counts: &FileCounts) -> Option<Value> {
    let total: usize = counts.values().sum();
    let file_total = counts.len();
    let groups = directory_groups(counts);
    let mut top: Vec<(&String, &usize)> = counts.iter().collect();
    top.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let example = groups
        .keys()
        .find(|(dir, _)| dir != ".")
        .map(|(dir, direct)| format!("{}/{}", escape_glob(dir), if *direct { "*" } else { "**" }));
    let escapes = groups.keys().any(|(dir, _)| dir.contains(GLOB_METACHARS));
    let mut note = match &example {
        Some(example) => format!(
            "Too many matches ({total} in {file_total} files across {} {}) for the budget. Rerun this entry with glob set to a directory, e.g. \"{example}\".",
            groups.len(),
            if groups.len() == 1 { "directory" } else { "directories" },
        ),
        None => format!(
            "Too many matches ({total} in {file_total} top-level files) for the budget. Rerun this entry with glob set to / plus a file name, e.g. \"/{}\".",
            escape_glob(top[0].0)
        ),
    };
    if escapes {
        note.push_str(r" Escape [ ] { } * ? \ in a path with a backslash.");
    }
    let mut directories = base.clone();
    directories["view"] = json!("directories");
    directories["directories"] = Value::Array(
        groups
            .iter()
            .map(|((dir, direct), (count, files))| {
                let label = if *direct {
                    format!("{dir}/*")
                } else {
                    dir.clone()
                };
                json!([label, count, files])
            })
            .collect(),
    );
    directories["top_files"] = Value::Array(
        top.into_iter()
            .take(10)
            .map(|(path, count)| json!([path, count]))
            .collect(),
    );
    directories["note"] = json!(note);
    Some(directories)
}

fn none_tier(base: &Value, counts: &FileCounts) -> Option<Value> {
    let total: usize = counts.values().sum();
    let mut none = base.clone();
    none["view"] = json!("none");
    none["note"] = json!(format!(
        "Too many matches ({total} in {} files) for the budget. Raise budget or narrow with glob.",
        counts.len()
    ));
    Some(none)
}

/// One routed query: the result record, the resolved route name (for
/// telemetry), and an optional normalization diagnostic when the query was
/// rewritten before routing.
type Routed = (Value, String, Option<Value>);

/// Route one query through the deterministic precedence: path -> Go
/// signature -> declaration shape -> regex -> signature-prefix normalization
/// -> filename-shaped miss -> symbol/ambiguous -> literal -> miss.
fn route_query(
    query: &str,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<Routed, crate::error::TilthError> {
    session.record_search(query);

    // 1. path — existing file or dir, resolved relative to cwd (or as-is if absolute).
    let candidate = cwd.join(query);
    if candidate.exists() {
        if candidate.is_file() {
            if matches!(
                crate::lang::detect_file_type(&candidate),
                crate::types::FileType::Code(_)
            ) {
                let target_spec = format!("{query}:1");
                let mut result = unique_hit(
                    &target_spec,
                    "path",
                    &candidate,
                    1,
                    None,
                    None,
                    cwd,
                    glob,
                    cache,
                    session,
                    budget,
                )?;
                result["query"] = json!(query);
                return Ok((result, "path".to_string(), None));
            }
            let (result, route) =
                content_route(query, glob, cwd, cache, session, Some("path"), budget)?;
            return Ok((result, route, None));
        }
        let result = base_result(query, "path", "ok");
        return Ok((result, "path".to_string(), None));
    }

    // 1b. Go declaration signature — `func (r *T) Name(...)` carries `(`, `*`
    // and `)`, which would route to regex and miss. Resolve it to the symbol
    // and report the rewrite in the diagnostics.
    // A receiver narrows the symbol to that type's methods; when it leaves
    // none, the signature text is searched literally instead.
    if let Some(signature) = go_signature(query) {
        let receiver_scope = signature
            .receiver
            .map(|receiver| (go_receiver_type(receiver), query));
        let (mut result, route) = route_identifier(
            signature.name,
            receiver_scope,
            None,
            glob,
            cwd,
            cache,
            session,
            budget,
        )?;
        result["query"] = json!(query);
        let mut diag = json!({
            "query": query,
            "normalized_to": signature.name,
            "stripped_keyword": "func",
        });
        if let Some(receiver) = signature.receiver {
            diag["receiver"] = json!(receiver);
        }
        return Ok((result, route, Some(diag)));
    }

    // 1c. declaration shape — a pasted declaration line (`pub fn run(&self)`,
    // `def get(self, key):`) or a qualified name (`Owner::name`, `Owner.name`).
    // Parentheses would route it to regex and miss; a qualifier would miss
    // the identifier route. A dotted file name waits for the file-name route.
    let declaration = declaration_shape(query);
    if let Some(shape) = declaration
        .as_ref()
        .filter(|shape| !is_file_name_shape(query, shape))
    {
        let routed = route_declaration(query, shape, false, glob, cwd, cache, session, budget)?;
        if let Some(routed) = routed {
            return Ok(routed);
        }
    }

    // 2. regex — contains a regex metacharacter (`.` and `/` don't count).
    // A `/pattern/` wrapper is the CLI's regex syntax, so search its inner text.
    // A glob naming one exact existing file is single-file-bounded by
    // `search::exact_glob_target` inside the walker — no separate short-circuit needed here.
    let pattern = slash_regex(query).unwrap_or(query);
    if pattern.chars().any(|c| REGEX_METACHARS.contains(&c)) {
        let search_result = crate::search::search_regex_raw_budgeted(pattern, cwd, glob, budget)?;
        let mut result = raw_result(query, "regex", &search_result);
        set_preview(
            &mut result,
            crate::search::format_raw_result_deferred(&search_result, cache, session, budget)?,
        );
        return Ok((result, "regex".to_string(), None));
    }

    // 3. signature-prefix normalization — strip a leading declaration keyword
    // (`fn foo` -> `foo`) before identifier/path routing, so a pasted
    // signature-shaped phrase still hits the underlying symbol. The keyword
    // narrows the definitions to that kind.
    if let Some((kw, ident)) = strip_signature_prefix(query) {
        if is_identifier(ident) {
            let (mut result, route) =
                route_identifier(ident, None, Some(kw), glob, cwd, cache, session, budget)?;
            result["query"] = json!(query);
            let diag = json!({
                "query": query,
                "normalized_to": ident,
                "stripped_keyword": kw,
            });
            return Ok((result, route, Some(diag)));
        }
    }

    // 4. filename-shaped miss — a bare basename with an extension that doesn't
    // exist verbatim: suggest fuzzy-matched real paths instead of falling
    // through to identifier/literal routing.
    if Path::new(query).extension().is_some() && !query.contains('/') {
        if let crate::read::fuzzy_path::FuzzyResolution::Suggestions(suggestions) =
            crate::read::fuzzy_path::resolve_fuzzy_path(
                cwd,
                query,
                crate::read::fuzzy_path::GateProfile::Search,
            )
        {
            if !suggestions.is_empty() {
                let mut result = base_result(query, "path", "ambiguous");
                result["candidates"] = json!(suggestions
                    .iter()
                    .map(|p| json!({"path": p}))
                    .collect::<Vec<_>>());
                return Ok((result, "path".to_string(), None));
            }
        }
    }

    // 4b. a dotted file name that names no file (`Logger.log`) resolves only
    // to the definitions its owner holds.
    if let Some(shape) = declaration
        .as_ref()
        .filter(|shape| is_file_name_shape(query, shape))
    {
        let routed = route_declaration(query, shape, true, glob, cwd, cache, session, budget)?;
        if let Some(routed) = routed {
            return Ok(routed);
        }
    }

    // 5. symbol / ambiguous — bare identifier: prefer definitions, then reuse
    // usage matches or search literal content when no symbols were found.
    if is_identifier(query) {
        let (result, route) =
            route_identifier(query, None, None, glob, cwd, cache, session, budget)?;
        return Ok((result, route, None));
    }

    // 6. literal — content search (non-identifier phrases only).
    let (result, route) = content_route(query, glob, cwd, cache, session, None, budget)?;
    Ok((result, route, None))
}

/// Route a bare identifier through the definitions-first symbol cascade:
/// unique code definition -> ambiguous multi-definition -> usage/literal
/// fallback -> miss. Shared by the plain identifier route and the
/// signature-prefix-normalized route. `receiver_scope` is a Go receiver type
/// plus the full signature text: only that type's methods count as
/// definitions; with none left the signature text is searched literally.
/// `keyword` is a stripped declaration keyword: definitions of that kind win
/// when at least one exists. A trait or interface implementation counts as a
/// definition only for the `impl` keyword.
fn route_identifier(
    query: &str,
    receiver_scope: Option<(&str, &str)>,
    keyword: Option<&str>,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<(Value, String), crate::error::TilthError> {
    // The receiver filter runs inside the walk, so the hit cap counts only the
    // scoped methods. A file defining the method on that receiver names the
    // receiver type, so files without it are never parsed.
    let keep =
        |m: &Match| receiver_scope.is_some_and(|(receiver_type, _)| is_method_on(m, receiver_type));
    let filter = receiver_scope.map(|(receiver_type, _)| crate::search::DefinitionFilter {
        required_text: receiver_type,
        keep: &keep,
    });
    let found = code_definitions(query, filter.as_ref(), keyword, glob, cwd, cache, budget)?;
    if let Some((_, signature_text)) = receiver_scope {
        if found.defs.is_empty() {
            let (mut result, route) =
                content_route(signature_text, glob, cwd, cache, session, None, budget)?;
            if found.partial {
                mark_partial(&mut result);
            }
            return Ok((result, route));
        }
    }
    if let Some(hit) = definitions_result(query, &found, glob, cwd, cache, session, budget)? {
        return Ok(hit);
    }
    if found.walk.total_found > 0 {
        let mut result = raw_result(query, "literal", &found.walk);
        set_preview(
            &mut result,
            crate::search::format_raw_result_deferred(&found.walk, cache, session, budget)?,
        );
        return Ok((result, "literal".to_string()));
    }
    let (mut result, route) = content_route(query, glob, cwd, cache, session, None, budget)?;
    if found.walk.files_unreadable > 0 {
        mark_partial(&mut result);
    }
    Ok((result, route))
}

/// The code definitions one symbol walk finds, and the walk itself.
struct CodeDefinitions {
    walk: crate::types::SearchResult,
    /// Code definitions in source order, narrowed by the declaration keyword.
    defs: Vec<Match>,
    /// The walk missed a file or stopped before it saw every definition.
    partial: bool,
}

/// Walk for definitions of `query`, keep the code ones, and narrow them to
/// `keyword` when at least one has that kind. `filter` runs inside the walk.
fn code_definitions(
    query: &str,
    filter: Option<&crate::search::DefinitionFilter<'_>>,
    keyword: Option<&str>,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    budget: u64,
) -> Result<CodeDefinitions, crate::error::TilthError> {
    let walk = match filter {
        Some(filter) => {
            crate::search::search_symbol_raw_filtered(query, cwd, glob, cache, budget, filter)?
        }
        None => crate::search::search_symbol_raw_for_budget(query, cwd, glob, cache, budget)?,
    };
    let partial = walk.files_unreadable > 0
        || walk.definitions > walk.matches.iter().filter(|m| m.is_definition).count();
    let all_code_defs: Vec<&Match> = walk
        .matches
        .iter()
        .filter(|m| {
            m.is_definition
                && matches!(
                    crate::lang::detect_file_type(&m.path),
                    crate::types::FileType::Code(_)
                )
        })
        .collect();
    let mut defs: Vec<Match> = keyword
        .map(|keyword| declared_as(&all_code_defs, keyword))
        .filter(|kept| !kept.is_empty())
        .unwrap_or_else(|| {
            all_code_defs
                .iter()
                .filter(|m| m.impl_target.is_none())
                .map(|m| (*m).clone())
                .collect()
        });
    defs.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.line.cmp(&b.line))
            .then(a.def_range.cmp(&b.def_range))
            // Prefer the innermost declaration when a wrapper and its body share a span.
            .then(b.def_byte_range.cmp(&a.def_byte_range))
    });
    defs.dedup_by(|a, b| {
        let overlapping_occurrence = match (a.def_byte_range, b.def_byte_range) {
            (Some((a_start, a_end)), Some((b_start, b_end))) => a_start < b_end && b_start < a_end,
            _ => a.def_byte_range == b.def_byte_range,
        };
        let same_declaration = a.path == b.path && a.line == b.line && a.def_range == b.def_range;
        if same_declaration && overlapping_occurrence {
            // Wrapper and body entries describe one declaration; retain legacy path:line hints.
            a.def_byte_range = None;
            true
        } else {
            false
        }
    });
    Ok(CodeDefinitions {
        walk,
        defs,
        partial,
    })
}

/// The unique hit or the ambiguous candidate list for found definitions, or
/// `None` when there are none.
fn definitions_result(
    query: &str,
    found: &CodeDefinitions,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<Option<(Value, String)>, crate::error::TilthError> {
    let (mut result, route) = match found.defs.as_slice() {
        [] => return Ok(None),
        [target] => {
            let result = unique_hit(
                query,
                "symbol",
                &target.path,
                target.line,
                target.def_range.map(|(_, end)| end),
                target.def_byte_range,
                cwd,
                glob,
                cache,
                session,
                budget,
            )?;
            (result, "symbol")
        }
        defs => {
            // The candidates are the answer. A content search of the bare name
            // would preview unrelated lines and skew completeness.
            let mut result = base_result(query, "ambiguous", "ambiguous");
            result["candidates"] = json!(candidates(defs, cwd));
            (result, "ambiguous")
        }
    };
    if found.partial {
        mark_partial(&mut result);
    }
    Ok(Some((result, route.to_string())))
}

/// Resolve a pasted declaration line or a qualified name to the definitions
/// of its last path segment. A qualifier keeps the definitions its owner
/// holds. When it keeps none, every definition of the name returns, and the
/// diagnostic names the owners found. `strict` drops that fallback. `None`
/// hands the query back to the later routes: a bare qualified name with no
/// definition (`os.path.join`), or a strict query whose owner holds none.
fn route_declaration(
    query: &str,
    shape: &DeclarationShape<'_>,
    strict: bool,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<Option<Routed>, crate::error::TilthError> {
    let mut diag = json!({"query": query, "normalized_to": shape.name});
    if let Some(keyword) = shape.keyword {
        diag["stripped_keyword"] = json!(keyword);
    }
    if let Some(owner) = shape.owner {
        diag["owner"] = json!(owner);
        // The owner's name is in every file that holds one of its definitions.
        let keep = |m: &Match| is_owned_by(m, owner, cache);
        let filter = crate::search::DefinitionFilter {
            required_text: owner,
            keep: &keep,
        };
        let found = code_definitions(
            shape.name,
            Some(&filter),
            shape.keyword,
            glob,
            cwd,
            cache,
            budget,
        )?;
        if let Some((mut result, route)) =
            definitions_result(shape.name, &found, glob, cwd, cache, session, budget)?
        {
            result["query"] = json!(query);
            return Ok(Some((result, route, Some(diag))));
        }
        if strict {
            return Ok(None);
        }
    }
    let found = code_definitions(shape.name, None, shape.keyword, glob, cwd, cache, budget)?;
    let Some((mut result, route)) =
        definitions_result(shape.name, &found, glob, cwd, cache, session, budget)?
    else {
        if shape.bare || strict {
            return Ok(None);
        }
        let (mut result, route) = content_route(query, glob, cwd, cache, session, None, budget)?;
        if found.walk.files_unreadable > 0 {
            mark_partial(&mut result);
        }
        return Ok(Some((result, route, Some(diag))));
    };
    if shape.owner.is_some() {
        let mut owners: Vec<String> = found
            .defs
            .iter()
            .filter_map(|m| definition_owner(m, cache))
            .collect();
        owners.sort_unstable();
        owners.dedup();
        diag["owner_matched"] = json!(false);
        diag["owners_found"] = json!(owners);
    }
    result["query"] = json!(query);
    Ok(Some((result, route, Some(diag))))
}

/// The literal-content tail shared by every route that ends in a content
/// search. `route_name` pins the recorded route (the non-code path route);
/// `None` derives `literal` on a hit and `miss` on none. Attach a preview
/// for hits or when there are unsearched line tails to disclose.
fn content_route(
    query: &str,
    glob: Option<&str>,
    cwd: &Path,
    cache: &OutlineCache,
    session: &Session,
    route_name: Option<&str>,
    budget: u64,
) -> Result<(Value, String), crate::error::TilthError> {
    let content_result = crate::search::search_content_raw_budgeted(query, cwd, glob, budget)?;
    let route = route_name.unwrap_or(if content_result.total_found > 0 {
        "literal"
    } else {
        "miss"
    });
    let mut result = raw_result(query, route, &content_result);
    if content_result.total_found > 0
        || content_result.secret_hidden > 0
        || content_result.has_unsearched_line_tails()
    {
        set_preview(
            &mut result,
            crate::search::format_raw_result_deferred(&content_result, cache, session, budget)?,
        );
    }
    Ok((result, route.to_string()))
}

/// The definitions a stripped declaration keyword names. `impl` keeps trait
/// and interface implementations. Any other keyword keeps the definitions
/// whose declaration line holds that word; a function keyword accepts every
/// language's function keyword.
fn declared_as(defs: &[&Match], keyword: &str) -> Vec<Match> {
    const FUNCTION_WORDS: &[&str] = &["fn", "function", "def", "defp", "fun", "func"];
    let words = if FUNCTION_WORDS.contains(&keyword) {
        FUNCTION_WORDS
    } else {
        std::slice::from_ref(&keyword)
    };
    let keep = |m: &Match| {
        if keyword == "impl" {
            return m.impl_target.is_some();
        }
        m.impl_target.is_none()
            && m.text
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| words.contains(&word))
    };
    defs.iter()
        .filter(|m| keep(m))
        .map(|m| (*m).clone())
        .collect()
}

/// Split `query` into `(keyword, identifier)` when it is exactly a
/// declaration keyword followed by a single identifier token (e.g.
/// `"fn detect_file_type"` -> `("fn", "detect_file_type")`).
fn strip_signature_prefix(query: &str) -> Option<(&str, &str)> {
    const KEYWORDS: &[&str] = &[
        "fn",
        "function",
        "def",
        "class",
        "struct",
        "enum",
        "trait",
        "interface",
        "impl",
        "type",
    ];
    let mut parts = query.split_whitespace();
    let kw = parts.next()?;
    let ident = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if KEYWORDS.contains(&kw) {
        Some((kw, ident))
    } else {
        None
    }
}

/// A pasted declaration line or a qualified name, reduced to the name to
/// resolve: `pub fn run(&self) -> Guard`, `def get(self, key):`,
/// `public void close()`, `Owner::name`, `Owner.name`.
#[derive(Debug, PartialEq, Eq)]
struct DeclarationShape<'a> {
    keyword: Option<&'a str>,
    /// The path segment before the name: `Owner` in `a::Owner::name`.
    owner: Option<&'a str>,
    name: &'a str,
    /// A qualified name alone, with no modifier, keyword, or parameter list.
    bare: bool,
}

const DECLARATION_MODIFIERS: &[&str] = &[
    "pub",
    "pub(crate)",
    "pub(super)",
    "pub(self)",
    "async",
    "static",
    "export",
    "public",
    "private",
    "protected",
    "final",
    "abstract",
    "unsafe",
    "const",
];

const DECLARATION_KEYWORDS: &[&str] = &[
    "fn",
    "def",
    "function",
    "func",
    "class",
    "struct",
    "enum",
    "trait",
    "interface",
    "type",
];

/// Parse `query` as modifier words, an optional keyword, a name or qualified
/// name, and an optional balanced parameter list with an optional return
/// type. Type words may precede a parameter list (`public void close()`).
/// Regex syntax (`\`, `[`, `|`, `+`, `?`, `^`, `$`, `.*`) or a brace other than
/// a final body opener means the query is a pattern. A bare identifier and
/// `keyword name` stay with the identifier and signature-prefix routes.
fn declaration_shape(query: &str) -> Option<DeclarationShape<'_>> {
    let text = query.trim();
    if text.contains(['\\', '[', ']', '|', '+', '?', '^', '$']) || text.contains(".*") {
        return None;
    }
    let text = text.strip_suffix('{').map_or(text, str::trim_end);
    if text.contains(['{', '}']) {
        return None;
    }
    let (head, has_params) = match parameter_list_start(text) {
        Some(open) => {
            let after = &text[open + 1..];
            let close = matching_close(after, '(', ')')?;
            if !is_declaration_tail(&after[close + 1..]) {
                return None;
            }
            // The name touches its parameter list or its generic parameters.
            (without_trailing_generics(&text[..open])?, true)
        }
        None => (text, false),
    };
    if head.ends_with(char::is_whitespace) || head.matches('<').count() != head.matches('>').count()
    {
        return None;
    }
    let mut words: Vec<&str> = head.split_whitespace().collect();
    let name_word = words.pop()?;
    // A C pointer or reference return type touches the name.
    let path = if has_params {
        name_word.trim_start_matches(['*', '&'])
    } else {
        name_word
    };
    let segments: Vec<&str> = path.split("::").flat_map(|part| part.split('.')).collect();
    if !segments.iter().all(|segment| is_identifier(segment)) {
        return None;
    }
    let name = *segments.last()?;
    let owner = segments.len().checked_sub(2).map(|index| segments[index]);
    let mut keyword = None;
    let mut modifiers = 0usize;
    for word in words {
        if DECLARATION_MODIFIERS.contains(&word) {
            modifiers += 1;
        } else if DECLARATION_KEYWORDS.contains(&word) {
            keyword = Some(word);
        } else if !(has_params && is_type_word(word)) {
            return None;
        }
    }
    if !(has_params || owner.is_some() || (keyword.is_some() && modifiers > 0)) {
        return None;
    }
    Some(DeclarationShape {
        keyword,
        owner,
        name,
        bare: !has_params && keyword.is_none() && modifiers == 0,
    })
}

/// Byte index of the `(` that opens a parameter list. The group of a
/// `pub(crate)`, `pub(super)`, or `pub(self)` visibility does not count.
fn parameter_list_start(text: &str) -> Option<usize> {
    text.match_indices('(')
        .map(|(index, _)| index)
        .find(|&index| {
            let after_pub = text[..index]
                .strip_suffix("pub")
                .is_some_and(|before| before.is_empty() || before.ends_with(char::is_whitespace));
            let visibility = after_pub
                && ["(crate)", "(super)", "(self)"]
                    .iter()
                    .any(|group| text[index..].starts_with(group));
            !visibility
        })
}

/// What may follow a parameter list: nothing, a return type (`-> T`, `: T`,
/// ` T`), a Python colon, or a semicolon. Text that touches the `)` is a regex group.
fn is_declaration_tail(tail: &str) -> bool {
    let balanced = tail.matches('(').count() == tail.matches(')').count();
    balanced && (tail.is_empty() || tail.starts_with([' ', '\t', ':', '-', ';']))
}

/// `parse<T: Into<U>>` -> `parse`; text without trailing generics is unchanged.
fn without_trailing_generics(head: &str) -> Option<&str> {
    let Some(body) = head.strip_suffix('>') else {
        return Some(head);
    };
    let mut depth = 1usize;
    for (index, c) in body.char_indices().rev() {
        if c == '>' {
            depth += 1;
        } else if c == '<' {
            depth -= 1;
            if depth == 0 {
                return Some(&body[..index]);
            }
        }
    }
    None
}

/// A type before a C-family name: `void`, `List<T>`, `std::string`, `*const`.
fn is_type_word(word: &str) -> bool {
    word.chars().any(char::is_alphanumeric)
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "_<>,:&*.'".contains(c))
}

/// A bare dotted name that is also a file name with a known type
/// (`config.json`, `main.rs`). The file-name route sees it first.
fn is_file_name_shape(query: &str, shape: &DeclarationShape<'_>) -> bool {
    let path = Path::new(query);
    shape.bare
        && path.extension().is_some()
        && !matches!(
            crate::lang::detect_file_type(path),
            crate::types::FileType::Other
        )
}

/// Whether `owner` holds the definition `m`: see `definition_owner`.
fn is_owned_by(m: &Match, owner: &str, cache: &OutlineCache) -> bool {
    definition_owner(m, cache).as_deref() == Some(owner)
}

/// The owner of the definition `m`: its Go receiver type, the class an
/// out-of-line C++ method spells (`void Widget::draw()`), or the name of the
/// nearest class, struct, interface, enum, trait, impl block, or module in
/// its file outline. Generic parameters are removed: `impl<T> Foo<T>` -> `Foo`.
fn definition_owner(m: &Match, cache: &OutlineCache) -> Option<String> {
    if let Some((Some(receiver), _)) = go_func_head(m.text.trim()) {
        return Some(go_receiver_type(receiver).to_string());
    }
    let name = m.def_name.as_deref()?;
    if let Some(owner) = declarator_owner(&m.text, name) {
        return Some(owner);
    }
    let entries = if let Some(parsed) = cache.get_or_parse(&m.path) {
        crate::lang::outline::deep_outline_for_path(&m.path, parsed.content(), Some(parsed.tree()))?
    } else {
        let content = std::fs::read_to_string(&m.path).ok()?;
        crate::lang::outline::deep_outline_for_path(&m.path, &content, None)?
    };
    enclosing_owner(&entries, name, m.line)
}

/// The qualifier of a declarator that spells `Owner::name` before its
/// parameter list: `void Widget<T>::draw() {` -> `Widget`.
fn declarator_owner(line: &str, name: &str) -> Option<String> {
    let head = line.split('(').next()?.trim_end();
    let qualifier = head.strip_suffix(name)?.strip_suffix("::")?;
    let qualifier = without_trailing_generics(qualifier)?;
    let start = qualifier
        .char_indices()
        .rev()
        .find(|&(_, c)| c != '_' && !c.is_ascii_alphanumeric())
        .map_or(0, |(index, c)| index + c.len_utf8());
    let owner = &qualifier[start..];
    is_identifier(owner).then(|| owner.to_string())
}

/// The owner name of the nearest container around the entry `name` that
/// starts at `line`.
fn enclosing_owner(
    entries: &[crate::types::OutlineEntry],
    name: &str,
    line: u32,
) -> Option<String> {
    use crate::types::OutlineKind;
    let mut pending: Vec<(&crate::types::OutlineEntry, Option<&str>)> =
        entries.iter().map(|entry| (entry, None)).collect();
    while let Some((entry, owner)) = pending.pop() {
        if !(entry.span_start_line..=entry.end_line).contains(&line) {
            continue;
        }
        if entry.start_line == line && entry.name == name {
            return owner.and_then(owner_name);
        }
        let container = matches!(
            entry.kind,
            OutlineKind::Class
                | OutlineKind::Struct
                | OutlineKind::Interface
                | OutlineKind::Enum
                | OutlineKind::Module
        );
        let owner = if container {
            Some(entry.name.as_str())
        } else {
            owner
        };
        pending.extend(entry.children.iter().map(|child| (child, owner)));
    }
    None
}

/// The type name in an outline container name: `impl Foo<T>` -> `Foo`,
/// `impl &'a mut Foo` -> `Foo`, `MyApp.Store` -> `Store`. A synthetic name
/// such as `<module>` has none.
fn owner_name(entry_name: &str) -> Option<String> {
    let name = entry_name.strip_prefix("impl ").unwrap_or(entry_name);
    let name = name.split('<').next()?.split_whitespace().last()?;
    let name = name
        .trim_start_matches(['&', '*'])
        .rsplit(['.', ':'])
        .next()?;
    is_identifier(name).then(|| name.to_string())
}

struct GoSignature<'a> {
    receiver: Option<&'a str>,
    name: &'a str,
}

/// Parse a pasted Go declaration: `func Name`, `func Name(args) ret`,
/// `func (T) Name` or `func (m *T) Name(args) ret`. Anything with regex
/// escapes or wildcards in the receiver or parameter list stays a regex.
fn go_signature(query: &str) -> Option<GoSignature<'_>> {
    let (receiver, rest) = go_func_head(query)?;
    let name_end = rest
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(name_end);
    if !is_identifier(name) {
        return None;
    }
    if !is_go_signature_tail(tail) {
        return None;
    }
    Some(GoSignature { receiver, name })
}

/// Split `func`, an optional receiver, and the rest of a Go declaration.
fn go_func_head(query: &str) -> Option<(Option<&str>, &str)> {
    let rest = query.trim().strip_prefix("func")?;
    let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
    match rest.strip_prefix('(') {
        Some(inner) => {
            let close = matching_close(inner, '(', ')')?;
            let receiver = inner[..close].trim();
            if !is_go_receiver(receiver) {
                return None;
            }
            Some((Some(receiver), inner[close + 1..].trim_start()))
        }
        None => Some((None, rest)),
    }
}

/// What follows the declared name: nothing, a parameter list, or a type
/// parameter list (`[T any]`). Regex operators or a character class mean the
/// query is a pattern. A final `{` is the body opener of a pasted declaration.
fn is_go_signature_tail(tail: &str) -> bool {
    let tail = tail.trim_end();
    let tail = match tail.strip_suffix('{') {
        Some(before) => before.trim_end(),
        None => tail,
    };
    if tail.is_empty() {
        return true;
    }
    let probe = without_type_braces(tail);
    for marker in ['\\', '?', '+', '^', '$', '{'] {
        if probe.contains(marker) {
            return false;
        }
    }
    // `...` is variadic, so `...*T` is not a wildcard.
    if tail.replace("...", "").contains(".*") {
        return false;
    }
    // `|` joins constraint terms in a type parameter list; elsewhere it is alternation.
    match tail.strip_prefix('[') {
        Some(inner) => {
            let Some(close) = matching_close(inner, '[', ']') else {
                return false;
            };
            let after = inner[close + 1..].trim_start();
            is_go_type_params(&inner[..close])
                && (after.is_empty() || after.starts_with('('))
                && !without_type_braces(after).contains('|')
        }
        None => tail.starts_with('(') && !probe.contains('|'),
    }
}

/// A Go method declaration whose receiver type is `receiver_type`.
fn is_method_on(m: &Match, receiver_type: &str) -> bool {
    let Some((Some(receiver), _)) = go_func_head(m.text.trim()) else {
        return false;
    };
    go_receiver_type(receiver) == receiver_type
}

/// Index of the delimiter that closes a group whose opener precedes `s`.
fn matching_close(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 1usize;
    for (index, c) in s.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// Drop balanced `{...}` groups, which are struct or interface types. A group
/// holding only digits and commas is a regex repetition (`a{2,3}`) and stays.
fn without_type_braces(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let inner = &rest[open + 1..];
        let Some(close) = matching_close(inner, '{', '}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let body = &inner[..close];
        if !body.is_empty() && body.chars().all(|c| c.is_ascii_digit() || c == ',') {
            out.push_str(&rest[open..open + close + 2]);
        }
        rest = &inner[close + 1..];
    }
    out.push_str(rest);
    out
}

/// `T any`, `K comparable, V any`, `K, V any`: each part starts with an
/// identifier, and the last part carries the constraint.
fn is_go_type_params(params: &str) -> bool {
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (index, c) in params.char_indices() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&params[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&params[start..]);
    let last = parts.len() - 1;
    for (index, part) in parts.into_iter().enumerate() {
        let mut tokens = part.split_whitespace();
        let Some(name) = tokens.next() else {
            return false;
        };
        if !is_identifier(name) {
            return false;
        }
        if index == last && tokens.next().is_none() {
            return false;
        }
    }
    true
}

/// A receiver without its trailing type-parameter list: `m *Map[K, V]` -> `m *Map`.
fn strip_type_params(receiver: &str) -> Option<&str> {
    let Some(body) = receiver.strip_suffix(']') else {
        return Some(receiver);
    };
    let mut depth = 1usize;
    for (index, c) in body.char_indices().rev() {
        if c == ']' {
            depth += 1;
        } else if c == '[' {
            depth -= 1;
            if depth == 0 {
                return Some(body[..index].trim_end());
            }
        }
    }
    None
}

/// The type name of a Go receiver: `m *T[K]` -> `T`.
fn go_receiver_type(receiver: &str) -> &str {
    let head = strip_type_params(receiver).unwrap_or(receiver);
    let type_token = head.split_whitespace().last().unwrap_or(head);
    type_token.trim_start_matches('*')
}

/// `T`, `*T`, `m T`, `m *T`, optionally with type parameters (`T[K]`, `Map[K, V]`).
fn is_go_receiver(receiver: &str) -> bool {
    let Some(head) = strip_type_params(receiver) else {
        return false;
    };
    let mut tokens = head.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let type_token = match tokens.next() {
        Some(second) => {
            if !is_identifier(first) {
                return false;
            }
            second
        }
        None => first,
    };
    if tokens.next().is_some() {
        return false;
    }
    is_identifier(type_token.trim_start_matches('*'))
}

fn raw_result(query: &str, route: &str, raw: &crate::types::SearchResult) -> Value {
    let mut result = base_result(
        query,
        route,
        if raw.total_found == 0 {
            "no_match"
        } else {
            "ok"
        },
    );
    result["total_found"] = json!(raw.total_found);
    if raw.files_unreadable > 0
        || raw.total_found > raw.matches.len()
        || raw.has_unsearched_line_tails()
    {
        mark_partial(&mut result);
    }
    result
}

fn base_result(query: &str, resolved_as: &str, status: &str) -> Value {
    json!({
        "query": query,
        "resolved_as": resolved_as,
        "status": status,
        "completeness": "complete",
    })
}

/// Build a candidates array from ranked matches (already ranked/deduped by
/// `symbol::search`).
fn candidates(matches: &[Match], cwd: &Path) -> Vec<Value> {
    matches
        .iter()
        .map(|m| {
            json!({
                "path": display_rel(&m.path, cwd),
                "line": m.line,
                "is_definition": m.is_definition,
                "def_name": m.def_name,
                "occurrence": m.def_byte_range,
            })
        })
        .collect()
}

/// Bodies and signatures from files on the secrets denylist are never emitted;
/// v1's formatters suppressed the same content through `SECRET_REDACTION_NOTICE`.
fn redact_secret_text(path: &Path, text: String) -> String {
    if crate::search::path_is_secret_file(path) {
        crate::search::SECRET_REDACTION_NOTICE
            .trim_start()
            .to_string()
    } else {
        text
    }
}

fn unique_hit(
    query: &str,
    resolved_as: &str,
    target_path: &Path,
    target_line: u32,
    semantic_end: Option<u32>,
    occurrence: Option<(usize, usize)>,
    cwd: &Path,
    glob: Option<&str>,
    cache: &OutlineCache,
    session: &Session,
    budget: u64,
) -> Result<Value, crate::error::TilthError> {
    let (source_path, line, name, body, core_partial, shown, content, construct_end) =
        if resolved_as == "path" {
            let content = std::fs::read_to_string(target_path).map_err(|source| {
                crate::error::TilthError::IoError {
                    path: target_path.to_path_buf(),
                    source,
                }
            })?;
            let body = content.lines().take(60).collect::<Vec<_>>().join("\n");
            let total_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);
            let core_partial = total_lines > 60;
            let shown_count = u32::try_from(content.lines().take(60).count()).unwrap_or(60);
            (
                target_path.to_path_buf(),
                None,
                None,
                body,
                core_partial,
                (1, shown_count),
                content,
                total_lines,
            )
        } else {
            let (target, content, _) = match occurrence {
                Some(occurrence) => crate::search::target::resolve_candidate_with_source_exact(
                    target_path,
                    target_line,
                    semantic_end,
                    query,
                    occurrence,
                    cache,
                )?,
                None => crate::search::target::resolve_candidate_with_source(
                    target_path,
                    target_line,
                    semantic_end,
                    query,
                    cache,
                )?,
            };
            let span_start = target.span_start_line;
            let end = target.end_line;
            let shown_lines = if target.kind == crate::types::OutlineKind::Function {
                construct_line_cap(&content, span_start, end, budget)
            } else {
                MIN_CORE_LINES.min(end - span_start + 1)
            };
            let body = content
                .lines()
                .skip(span_start.saturating_sub(1) as usize)
                .take(shown_lines as usize)
                .collect::<Vec<_>>()
                .join("\n");
            (
                target.path,
                Some(target.start_line),
                Some(target.name),
                body,
                end - span_start + 1 > shown_lines,
                (span_start, span_start + shown_lines.saturating_sub(1)),
                content.to_string(),
                end,
            )
        };
    let target = Target {
        path: display_rel(&source_path, cwd),
        line,
        name,
        scope: display_scope(cwd, cwd),
        occurrence,
        glob: glob.map(str::to_string),
    };
    if glob.is_some() && !target.allows(&source_path, cwd) {
        return Ok(base_result(query, resolved_as, "no_match"));
    }
    let mut result = base_result(query, resolved_as, "ok");
    result["core"] = json!(redact_secret_text(&source_path, body));
    result["target"] = json!(target);
    if shown.1 >= shown.0 && !crate::search::path_is_secret_file(&source_path) {
        if let Some(tag) = session.record_snapshot(&source_path, &content, Vec::new()) {
            result["target"]["tag"] = json!(crate::edit::tag::format_tag(tag));
            stage_seen(&mut result, "core", &source_path, tag, &[shown]);
        }
    }
    if core_partial {
        mark_partial(&mut result);
        result["core_end"] = json!(construct_end);
        result["continue"] = json!(format!("{}#{}-{}", target.path, shown.1 + 1, construct_end));
    }
    Ok(result)
}

/// Lines of a function or method printed even when the budget is tiny; every
/// other kind (class, struct, module, interface, ...) is cut here with a
/// continuation, so a container query never returns a whole file.
const MIN_CORE_LINES: u32 = 60;

/// Lines of a `span_start..=end` function to print: all of them when it fits
/// half the response budget, else the longest prefix that fits. Never fewer
/// than `MIN_CORE_LINES`, so a tiny budget keeps the old preview.
fn construct_line_cap(content: &str, span_start: u32, end: u32, budget: u64) -> u32 {
    let allowed_bytes = budget.saturating_mul(2);
    let total = end - span_start + 1;
    let mut used: u64 = 0;
    let mut fitting: u32 = 0;
    for line in content
        .lines()
        .skip(span_start.saturating_sub(1) as usize)
        .take(total as usize)
    {
        used += line.len() as u64 + 1;
        if used > allowed_bytes {
            break;
        }
        fitting += 1;
    }
    fitting.max(MIN_CORE_LINES).min(total)
}

fn is_identifier(query: &str) -> bool {
    let mut chars = query.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Lines shown by `field` of a result, under a snapshot minted with an empty
/// seen set. They count as seen only if `field` survives budget trimming.
struct PendingSeen {
    result: usize,
    field: String,
    path: std::path::PathBuf,
    tag: u16,
    lines: Vec<(u32, u32)>,
}

/// Park the lines `field` shows on the result until trimming settles.
fn stage_seen(result: &mut Value, field: &str, path: &Path, tag: u16, lines: &[(u32, u32)]) {
    let staged =
        json!({"field": field, "path": path.to_string_lossy(), "tag": tag, "lines": lines});
    match result["seen_pending"].as_array_mut() {
        Some(list) => list.push(staged),
        None => result["seen_pending"] = json!([staged]),
    }
}

fn set_preview(result: &mut Value, rendered: (String, Vec<crate::search::SeenEntry>)) {
    let (preview, entries) = rendered;
    result["preview"] = json!(preview);
    for entry in entries {
        stage_seen(result, "preview", &entry.path, entry.tag, &entry.lines);
    }
}

/// Detach what `stage_seen` parked on a result.
fn take_pending_seen(result: &mut Value, index: usize) -> Vec<PendingSeen> {
    let Some(Value::Array(staged)) = result
        .as_object_mut()
        .and_then(|o| o.remove("seen_pending"))
    else {
        return Vec::new();
    };
    let bound = |v: &Value| u32::try_from(v.as_u64()?).ok();
    staged
        .iter()
        .filter_map(|s| {
            let lines = s["lines"]
                .as_array()?
                .iter()
                .map(|r| Some((bound(&r[0])?, bound(&r[1])?)))
                .collect::<Option<Vec<_>>>()?;
            Some(PendingSeen {
                result: index,
                field: s["field"].as_str()?.to_string(),
                path: s["path"].as_str()?.into(),
                tag: u16::try_from(s["tag"].as_u64()?).ok()?,
                lines,
            })
        })
        .collect()
}

/// Mark seen only lines in a surviving `core` or `preview`.
fn record_returned_seen(response: &Value, pending: &[PendingSeen], session: &Session) {
    let Some(results) = response["results"].as_array() else {
        return;
    };
    let mut snapshots = session.snapshots();
    for p in pending {
        if results
            .get(p.result)
            .is_some_and(|r| r.get(p.field.as_str()).is_some())
        {
            let lines = p.lines.iter().flat_map(|&(s, e)| s..=e.max(s));
            snapshots.record_seen_lines(&p.path, p.tag, lines);
        }
    }
}

/// Render a scope relative to `cwd`: `.` for cwd itself, a relative path
/// inside it, and the absolute path only when it lies outside.
fn display_scope(scope: &Path, cwd: &Path) -> String {
    match scope.strip_prefix(cwd) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => scope.display().to_string(),
    }
}

fn display_rel(path: &Path, cwd: &Path) -> String {
    let canonical_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    path.strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(&canonical_cwd))
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Reduce a plain response whose results carry no structural counts.
    fn reduce(response: &Value, budget: u64) -> Result<(String, bool), String> {
        let results = response["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| (result.clone(), None))
            .collect();
        reduce_response(results, &response["diagnostics"], budget)
    }

    const FOLLOW_KINDS: [&str; 4] = [
        "fetch_callers",
        "fetch_callees",
        "fetch_siblings",
        "fetch_tests",
    ];

    /// A follow query built from a result's own `target`, as an agent sends it.
    fn follow_of(result: &Value, kind: &str) -> Value {
        json!({"kind": kind, "target": result["target"]})
    }

    fn structural_record(items: &Value) -> Value {
        json!({"query": "wrap($A)", "resolved_as": "structural", "status": "ok",
            "completeness": "complete", "view": "matches", "items": items})
    }

    #[test]
    fn narrowed_structural_is_never_larger_than_plain_item_removal() {
        let counts: FileCounts = (0..60)
            .map(|i| (format!("dir{}/f{i}.py", i % 3), 2))
            .collect();
        let result = structural_record(&json!([]));
        let mut plain = result.clone();
        plain.as_object_mut().unwrap().remove("items");
        mark_partial(&mut plain);
        plain["budget_limited"] = json!(true);
        let plain_len = plain.to_string().len();
        for limit in [
            plain_len,
            plain_len + 10,
            plain_len + 60,
            plain_len + 200,
            plain_len + 800,
            100_000,
        ] {
            let narrowed = narrow_structural(&result, &counts, &|bytes| bytes <= limit);
            assert!(
                narrowed.to_string().len() <= limit,
                "limit {limit}: {narrowed}"
            );
        }
    }

    #[test]
    fn prefix_tier_keeps_the_longest_prefix_that_fits() {
        let matches: Vec<Value> = (1..=120)
            .map(|i| json!([i, i, i * 7, i * 7 + 5, {"A": [[i, i, 1, 2]]}]))
            .collect();
        let counts: FileCounts = [("a.py".to_string(), 120)].into();
        let result = structural_record(&json!([{"path": "a.py", "matches": matches}]));
        let shown = |limit: usize| {
            let narrowed = narrow_structural(&result, &counts, &|bytes| bytes <= limit);
            assert!(narrowed.to_string().len() <= limit || narrowed.get("shown").is_none());
            narrowed["shown"].as_u64()
        };
        let mut seen = std::collections::BTreeSet::new();
        for limit in (500..6000).step_by(53) {
            let Some(keep) = shown(limit) else { continue };
            seen.insert(keep);
            let exact = narrow_structural(&result, &counts, &|bytes| bytes <= limit)
                .to_string()
                .len();
            assert_eq!(shown(exact), Some(keep));
            assert!(shown(exact - 1).is_none_or(|smaller| smaller < keep));
        }
        assert!(seen.len() > 10, "{seen:?}");
    }

    #[test]
    fn structural_narrowing_runs_after_plain_payloads_are_dropped() {
        let counts: FileCounts = (0..30).map(|i| (format!("d/f{i:02}.py"), 20)).collect();
        let groups: Vec<Value> = counts
            .keys()
            .map(|path| json!({"path": path, "matches": vec![json!([1, 1, 0, 11, {}]); 20]}))
            .collect();
        let plain = json!({"query": "x y", "resolved_as": "literal", "status": "ok",
            "completeness": "complete", "preview": "x".repeat(3000)});
        let results = vec![
            (plain, None),
            (structural_record(&json!(groups)), Some(counts)),
        ];
        let (output, limited) = reduce_response(results, &json!({}), 300).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert!(limited);
        assert!(parsed["results"][0].get("preview").is_none());
        assert_eq!(parsed["results"][1]["view"], "files");
    }

    #[test]
    fn unreadable_unique_discovery_reports_partial() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn root() {}\n").unwrap();
        std::fs::write(tmp.path().join("unreadable.rs"), [0xff, 0xfe]).unwrap();
        let (cache, session, _bloom) = components();
        let (result, route) = route_identifier(
            "root",
            None,
            None,
            None,
            tmp.path(),
            &cache,
            &session,
            24_000,
        )
        .unwrap();
        assert_eq!(route, "symbol");
        assert_eq!(result["status"], "partial");
        assert_eq!(result["completeness"], "partial");
        assert_eq!(result["core"], "fn root() {}");
    }

    #[test]
    fn unique_symbol_hit_recovers_from_stale_candidate_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.rs");
        std::fs::write(&path, "fn root() {}\n\nfn decoy() {}\n").unwrap();

        let result = unique_hit(
            "root",
            "symbol",
            &path,
            3,
            None,
            None,
            tmp.path(),
            None,
            &OutlineCache::new(),
            &Session::new(),
            crate::budget::DEFAULT_BUDGET,
        )
        .expect("fresh symbol resolution must replace the stale candidate line");

        assert_eq!(result["core"], "fn root() {}");
        assert_eq!(result["target"]["line"], 1);
        assert_eq!(result["target"]["name"], "root");
    }

    #[test]
    fn unreadable_ambiguous_discovery_reports_partial() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs"] {
            std::fs::write(tmp.path().join(name), "fn root() {}\n").unwrap();
        }
        std::fs::write(tmp.path().join("unreadable.rs"), [0xff, 0xfe]).unwrap();
        let result = call(&json!({"cwd": tmp.path(), "queries": [{"query": "root"}]})).unwrap();
        assert_eq!(result["results"][0]["resolved_as"], "ambiguous");
        assert_eq!(result["results"][0]["status"], "ambiguous");
        assert_eq!(result["results"][0]["completeness"], "partial");
        assert_eq!(
            result["results"][0]["candidates"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn capped_ambiguous_candidates_report_partial() {
        // Only the candidate cap makes an ambiguous result partial; references
        // elsewhere are not part of the answer.
        for (definitions, references, partial) in [(200, 0, true), (2, 400, false)] {
            let tmp = tempfile::tempdir().unwrap();
            for index in 0..definitions {
                std::fs::write(
                    tmp.path().join(format!("definition_{index}.rs")),
                    "fn root() {}\n",
                )
                .unwrap();
            }
            std::fs::write(
                tmp.path().join("references.md"),
                "Call root here.\n".repeat(references),
            )
            .unwrap();
            let (result, telemetry_dir) =
                call_with_telemetry(&json!({"cwd": tmp.path(), "queries": [{"query": "root"}]}))
                    .unwrap();
            assert_eq!(result["results"][0]["resolved_as"], "ambiguous");
            assert_eq!(result["results"][0]["status"], "ambiguous");
            assert_eq!(
                result["results"][0]["completeness"],
                if partial { "partial" } else { "complete" }
            );
            assert!(result["results"][0].get("preview").is_none());
            let shown = result["results"][0]["candidates"].as_array().unwrap().len();
            assert_eq!(
                shown,
                definitions.min(crate::search::content::match_cap_for_budget(
                    crate::budget::DEFAULT_BUDGET
                ))
            );
            let record: Value = serde_json::from_str(
                std::fs::read_to_string(telemetry_dir.path().join("current.jsonl"))
                    .unwrap()
                    .trim(),
            )
            .unwrap();
            assert_eq!(record["partial"], partial);
        }
    }

    #[test]
    fn mixed_batch_error_entry_marks_telemetry_partial() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn root() {}\n").unwrap();
        std::fs::write(tmp.path().join("invalid_utf8.rs"), [0xff, 0xfe, 0xfd]).unwrap();
        let (result, telemetry_dir) = call_with_telemetry(&json!({
            "cwd": tmp.path(),
            "queries": [{"query": "root"}, {"query": "invalid_utf8.rs"}]
        }))
        .unwrap();
        assert_eq!(result["results"][1]["status"], "error", "{result}");
        assert_eq!(result["results"][1]["completeness"], "partial");
        let record: Value = serde_json::from_str(
            std::fs::read_to_string(telemetry_dir.path().join("current.jsonl"))
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert_eq!(record["partial"], true);
    }

    #[test]
    fn bounded_sections_and_budget_preserve_partial_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let mut content = "fn root() {}\n".to_string();
        for index in 0..40 {
            use std::fmt::Write as _;
            writeln!(content, "fn sibling_{index}() {{}}").unwrap();
        }
        std::fs::write(tmp.path().join("a.rs"), &content).unwrap();
        let initial = call(&json!({"cwd": tmp.path(), "queries": [{"query": "root"}]})).unwrap();
        let hint = follow_of(&initial["results"][0], "fetch_siblings");
        let result = call(&json!({"cwd": tmp.path(), "queries": [{"follow": hint}]})).unwrap();
        assert_eq!(result["results"][0]["status"], "partial");
        assert_eq!(result["results"][0]["completeness"], "partial");
        assert_eq!(result["results"][0]["items"].as_array().unwrap().len(), 30);
        assert!(result.get("hints").is_none());
        let response = json!({"results": [
            {"query": "one", "resolved_as": "literal", "status": "ok", "completeness": "complete", "preview": "\\\"".repeat(100_000)},
            {"query": "two", "resolved_as": "literal", "status": "ok", "completeness": "complete", "preview": "second"}
        ], "diagnostics": {}});
        for budget in [crate::budget::DEFAULT_BUDGET, 150] {
            let (output, _) = reduce(&response, budget).unwrap();
            assert!(crate::types::estimate_tokens(output.len() as u64) <= budget);
            let parsed: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(parsed["results"].as_array().unwrap().len(), 2);
            assert_eq!(parsed["results"][0]["status"], "partial");
            assert_eq!(parsed["results"][0]["budget_limited"], true);
        }
    }

    #[test]
    fn budget_trim_keeps_ambiguous_status() {
        let response = json!({"results": [{"query": "root", "resolved_as": "ambiguous",
            "status": "ambiguous", "completeness": "complete",
            "candidates": [{"path": "x".repeat(5000)}]}], "diagnostics": {}});
        let (output, _) = reduce(&response, 100).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["results"][0]["status"], "ambiguous");
        assert_eq!(parsed["results"][0]["completeness"], "partial");
        assert_eq!(parsed["results"][0]["budget_limited"], true);
    }

    #[test]
    fn structural_requests_reuse_documents_and_compile_once_per_language() {
        let tmp = tempfile::tempdir().unwrap();
        let source = "structural_witness_unique(value)\n";
        let witness = crate::lang::treesitter::ParseWitness::new(source);
        let first = tmp.path().join("first.py");
        std::fs::write(&first, source).unwrap();
        std::fs::write(tmp.path().join("second.py"), source).unwrap();
        std::fs::write(
            tmp.path().join("source.ts"),
            "structural_witness_unique(value);\n",
        )
        .unwrap();
        let (cache, session, bloom) = components();
        let (telemetry, telemetry_dir) = telemetry();
        let args = json!({"cwd": tmp.path(), "budget": 10000, "queries": [
            {"pattern": "structural_witness_unique($A)", "language": "python"},
            {"pattern": "structural_witness_unique($A)", "language": "python"},
            {"pattern": "structural_witness_unique($A)", "language": "typescript"}
        ]});
        let before = crate::search::compilation_count();
        for request in 1..=2 {
            let response =
                tool_search_v2(&args, &cache, &session, &bloom, &telemetry, "test", "test")
                    .unwrap();
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["results"][0]["items"].as_array().unwrap().len(), 2);
            assert_eq!(response["results"][0], response["results"][1]);
            assert_eq!(response["results"][2]["items"].as_array().unwrap().len(), 1);
            assert_eq!(
                witness.count(),
                2,
                "candidate files parse once across requests"
            );
            assert_eq!(crate::search::compilation_count() - before, request * 2);
        }
        assert_eq!(session.search_count(), 6);
        assert!(
            !session.summary().contains("structural_witness_unique($A)"),
            "structural patterns must not leak into the session summary"
        );
        let records: Vec<Value> =
            std::fs::read_to_string(telemetry_dir.path().join("current.jsonl"))
                .expect("telemetry file written")
                .lines()
                .map(|line| serde_json::from_str(line).expect("valid telemetry record"))
                .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["first_call"], true);
        assert_eq!(records[1]["first_call"], false);

        let retained = cache.get_or_parse(&first).unwrap();
        let again = cache.get_or_parse(&first).unwrap();
        assert!(std::sync::Arc::ptr_eq(&retained, &again));
    }

    #[test]
    fn structural_requests_retain_one_real_candidate_root() {
        let tmp = tempfile::tempdir().unwrap();
        let source = String::from("owned_document_unique(value)\n");
        let input_allocation = (source.as_ptr(), source.len(), source.capacity());
        let witness = crate::lang::treesitter::ParseWitness::new(&source);
        let path = tmp.path().join("owned.py");
        std::fs::write(&path, &source).unwrap();
        let (cache, session, bloom) = components();
        let (telemetry, _telemetry_dir) = telemetry();
        let args = json!({"cwd": tmp.path(), "queries": [{
            "pattern": "owned_document_unique($A)", "language": "python"
        }]});

        let response =
            tool_search_v2(&args, &cache, &session, &bloom, &telemetry, "test", "test").unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["results"][0]["items"].as_array().unwrap().len(), 1);
        let retained = cache.get_or_parse(&path).unwrap();
        let retained_allocation = (
            retained.content().as_ptr(),
            retained.content().len(),
            retained.content().capacity(),
        );
        let tree_identity = retained.tree().root_node().id();
        assert_eq!(retained_allocation.1, input_allocation.1);
        assert!(retained_allocation.2 >= retained_allocation.1);

        let response =
            tool_search_v2(&args, &cache, &session, &bloom, &telemetry, "test", "test").unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["results"][0]["items"].as_array().unwrap().len(), 1);
        let warm = cache.get_or_parse(&path).unwrap();

        assert_eq!(witness.count(), 1, "the candidate source parses once");
        assert_eq!(
            witness.scanned_pointers(),
            vec![warm.content().as_ptr() as usize; 2],
            "both scans must match on the cached snapshot's document"
        );
        assert!(std::sync::Arc::ptr_eq(&retained, &warm));
        assert_eq!(
            (
                warm.content().as_ptr(),
                warm.content().len(),
                warm.content().capacity(),
            ),
            retained_allocation,
            "warm cache and structural requests must retain the source allocation"
        );
        assert_eq!(warm.tree().root_node().id(), tree_identity);
    }

    #[test]
    fn secret_files_never_emit_source_in_core() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("credentials.py"),
            "def token():\n    return \"hunter2\"\n",
        )
        .unwrap();
        assert!(crate::lang::detection::is_secret_file("credentials.py"));
        let notice = crate::search::SECRET_REDACTION_NOTICE.trim_start();
        for query in ["credentials.py", "token"] {
            let response =
                call(&json!({"cwd": tmp.path(), "queries": [{"query": query}]})).unwrap();
            assert_eq!(
                response["results"][0]["core"], notice,
                "{query}: {response}"
            );
            assert!(!response.to_string().contains("hunter2"), "{response}");
        }
    }

    /// Issue #304: matches in a secret-denylisted dotenv file never surface its
    /// path, line numbers, or values on the MCP route, for any glob that
    /// reaches the file. One summary line reports that matches were hidden.
    #[test]
    fn dotenv_matches_never_list_path_or_line() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".env"),
            "VERSION=1.2.3\nAPI_KEY=supersecret_value_12345\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("main.rs"), "fn main() {}\n").unwrap();
        for query in ["API_KEY", "API_KEY=", "/API_K.Y/"] {
            for glob in [None, Some(".env"), Some("*.env"), Some("**/.env*")] {
                let mut entry = json!({"query": query});
                if let Some(glob) = glob {
                    entry["glob"] = json!(glob);
                }
                let response = call(&json!({"cwd": tmp.path(), "queries": [entry]})).unwrap();
                let mut text = response.to_string();
                if let Some(glob) = glob {
                    text = text.replace(&format!("\"glob\":\"{glob}\""), "");
                }
                let context = format!("{query} glob={glob:?}: {response}");
                assert!(!text.contains(".env"), "path leaked: {context}");
                assert!(!text.contains("supersecret"), "value leaked: {context}");
                assert!(!text.contains("\"line\""), "line leaked: {context}");
                assert!(!text.contains(":2"), "line number leaked: {context}");
                assert!(!text.contains("tilth_read"), "read hint: {context}");
                assert!(
                    text.contains("secret-denylisted"),
                    "summary line missing: {context}"
                );
            }
        }
    }

    #[test]
    fn file_query_emits_no_hints() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("a.rs"),
            format!("fn root() {{\n{}}}\n", " // line\n".repeat(80)),
        )
        .unwrap();
        let excluded =
            call(&json!({"cwd": tmp.path(), "queries": [{"query": "a.rs", "glob": "*.ts"}]}))
                .unwrap();
        assert_eq!(excluded["results"][0]["status"], "no_match");
        assert!(excluded.get("hints").is_none());
        let initial = call(&json!({"cwd": tmp.path(), "queries": [{"query": "a.rs"}]})).unwrap();
        assert!(initial.get("hints").is_none());
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn telemetry() -> (TelemetrySink, tempfile::TempDir) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sink = TelemetrySink::for_test(tmp.path());
        (sink, tmp)
    }

    fn components() -> (OutlineCache, Session, BloomFilterCache) {
        (OutlineCache::new(), Session::new(), BloomFilterCache::new())
    }

    fn call_with_telemetry(args: &Value) -> Result<(Value, tempfile::TempDir), String> {
        let (cache, session, bloom) = components();
        let (telemetry, tmp) = telemetry();
        let out = tool_search_v2(
            args,
            &cache,
            &session,
            &bloom,
            &telemetry,
            "test-client",
            "test-worktree",
        )?;
        Ok((
            serde_json::from_str(&out).expect("valid json response"),
            tmp,
        ))
    }

    fn call(args: &Value) -> Result<Value, String> {
        call_with_telemetry(args).map(|(response, _tmp)| response)
    }

    fn single_query(query: &str) -> Result<Value, String> {
        call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{"query": query}],
        }))
    }

    #[test]
    fn search_tag_lets_replace_text_apply_without_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        std::fs::write(&path, GO_SRC).unwrap();
        let h = Harness::new();
        let found = h.search(dir.path(), json!({"query": "Render"}));
        let preview = found["results"][0]["preview"].as_str().unwrap();
        let tag = header_tag(preview, "r.go");
        let out = h
            .write(
                dir.path(),
                json!({"path": "r.go", "tag": tag, "ops": [
                    {"op": "replace_text", "old": "w.Render(", "new": "w.Draw("}]}),
            )
            .expect("search-shown lines are editable without a read");
        assert!(!out.contains("rejected"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            GO_SRC.replace("w.Render(", "w.Draw(")
        );

        let again = h.search(dir.path(), json!({"query": "Draw"}));
        let preview = again["results"][0]["preview"].as_str().unwrap();
        assert_ne!(header_tag(preview, "r.go"), tag, "new content, new tag");
    }

    struct Harness {
        cache: OutlineCache,
        session: Session,
        bloom: std::sync::Arc<BloomFilterCache>,
        telemetry: TelemetrySink,
        _tmp: tempfile::TempDir,
    }

    impl Harness {
        fn new() -> Self {
            let (telemetry, tmp) = telemetry();
            Self {
                cache: OutlineCache::new(),
                session: Session::new(),
                bloom: std::sync::Arc::new(BloomFilterCache::new()),
                telemetry,
                _tmp: tmp,
            }
        }

        #[allow(clippy::needless_pass_by_value)]
        fn search(&self, cwd: &Path, entry: Value) -> Value {
            let args = json!({"cwd": cwd.to_str().unwrap(), "queries": [entry]});
            let out = tool_search_v2(
                &args,
                &self.cache,
                &self.session,
                &self.bloom,
                &self.telemetry,
                "test-client",
                "test-worktree",
            )
            .expect("search succeeds");
            serde_json::from_str(&out).expect("valid json response")
        }

        #[allow(clippy::needless_pass_by_value)]
        fn write(&self, cwd: &Path, section: Value) -> Result<String, String> {
            let args = json!({"cwd": cwd.to_str().unwrap(), "edits": [section]});
            crate::mcp::tools::write::tool_write(&args, &self.session, &self.bloom, &self.cache)
        }
    }

    fn header_tag(preview: &str, file: &str) -> String {
        preview
            .split(&format!("{file}#"))
            .nth(1)
            .and_then(|s| s.get(..4))
            .unwrap_or_else(|| panic!("no tag after {file}# in {preview}"))
            .to_string()
    }

    const GO_SRC: &str =
        "package main\n\nfunc a() {\n\tx := w.Render(p)\n}\n\nfunc b() {\n\ty := t.Render(q)\n}\n";

    #[test]
    fn search_tag_lets_replace_text_all_apply_without_a_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        std::fs::write(&path, GO_SRC).unwrap();
        let h = Harness::new();
        let found = h.search(dir.path(), json!({"query": "Render"}));
        let preview = found["results"][0]["preview"].as_str().unwrap();
        let tag = header_tag(preview, "r.go");
        let out = h
            .write(
                dir.path(),
                json!({"path": "r.go", "tag": tag, "ops": [
                    {"op": "replace_text", "old": ".Render(", "new": ".Draw(", "all": true}]}),
            )
            .expect("search-shown lines are editable without a read");
        assert!(!out.contains("rejected"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            GO_SRC.replace(".Render(", ".Draw(")
        );

        let again = h.search(dir.path(), json!({"query": "Draw"}));
        let preview = again["results"][0]["preview"].as_str().unwrap();
        assert_ne!(header_tag(preview, "r.go"), tag, "new content, new tag");
    }

    #[test]
    fn search_tag_rejects_edit_on_a_line_search_did_not_show() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.txt");
        // Over the whole-file print threshold, so the last line stays unprinted.
        let source = format!("alpha\nneedle\ngamma\n{}delta\n", "filler\n".repeat(70));
        std::fs::write(&path, &source).unwrap();
        let h = Harness::new();
        let found = h.search(dir.path(), json!({"query": "needle"}));
        let tag = header_tag(found["results"][0]["preview"].as_str().unwrap(), "n.txt");
        let outcome = h.write(
            dir.path(),
            json!({"path": "n.txt", "tag": tag, "ops": [
                {"op": "replace", "start": 74, "end": 74, "content": "omega"}]}),
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        let message = outcome.unwrap_or_else(|e| e);
        assert!(
            message.contains("seen") || message.contains("read"),
            "{message}"
        );
    }

    #[test]
    fn structural_coordinates_require_a_tagged_read_before_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        std::fs::write(&path, GO_SRC).unwrap();
        let h = Harness::new();
        let found = h.search(
            dir.path(),
            json!({"pattern": "$R.Render($W)", "language": "go"}),
        );
        assert!(found["results"][0]["items"][0].get("tag").is_none());
        assert!(h.session.snapshots().head(&path).is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), GO_SRC);
    }

    #[test]
    fn unique_symbol_hit_tag_covers_the_core_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "fn root() {\n    let v = 1;\n}\n\nfn other() {}\n").unwrap();
        let h = Harness::new();
        let found = h.search(dir.path(), json!({"query": "root"}));
        let tag = found["results"][0]["target"]["tag"]
            .as_str()
            .expect("unique hit target carries a tag")
            .to_string();
        h.write(
            dir.path(),
            json!({"path": "a.rs", "tag": tag, "ops": [
                {"op": "replace_text", "old": "let v = 1;", "new": "let v = 2;"}]}),
        )
        .expect("core lines are editable without a read");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("let v = 2;"));
    }

    /// Run a search at `budget` tokens. A budget below the required metadata
    /// still returns the entries, flagged `budget_limited`.
    fn search_at(h: &Harness, session: &Session, cwd: &Path, entry: &Value, budget: u64) -> Value {
        let args = json!({"cwd": cwd.to_str().unwrap(), "queries": [entry], "budget": budget});
        let out = tool_search_v2(
            &args,
            &h.cache,
            session,
            &h.bloom,
            &h.telemetry,
            "test-client",
            "test-worktree",
        )
        .expect("search succeeds at any budget");
        let response: Value = serde_json::from_str(&out).expect("valid json response");
        let limited = response["results"]
            .as_array()
            .is_some_and(|results| results.iter().any(|r| r["budget_limited"] == true));
        assert!(limited || crate::types::estimate_tokens(out.len() as u64) <= budget);
        response
    }

    /// Return the response at `ceiling`, which must not be budget-limited, and a
    /// budget bound just above its size. A budget above the bound returns that
    /// same response, so scans and sweeps stop at the bound. The probe one step
    /// above the bound checks this premise.
    fn untrimmed_bound(h: &Harness, cwd: &Path, entry: &Value, ceiling: u64) -> (Value, u64) {
        let full = search_at(h, &Session::new(), cwd, entry, ceiling);
        assert!(full["results"][0]["budget_limited"] != true, "{full}");
        let size = crate::types::estimate_tokens(full.to_string().len() as u64);
        let bound = ceiling.min((size + 64).next_multiple_of(4));
        let above = search_at(h, &Session::new(), cwd, entry, bound + 4);
        assert_eq!(
            above["results"][0], full["results"][0],
            "budgets above the bound must return the untrimmed response"
        );
        (full, bound)
    }

    /// Search `h.session` at the loosest budget where `trimmed` holds. Probes
    /// use throwaway sessions so only the returned search records seen lines.
    fn trimmed_search(
        h: &Harness,
        cwd: &Path,
        entry: &Value,
        trimmed: impl Fn(&Value) -> bool,
    ) -> Value {
        let (_, bound) = untrimmed_bound(h, cwd, entry, 1499 * 4);
        let budget = (1..=bound / 4)
            .rev()
            .map(|step| step * 4)
            .find(|&budget| {
                trimmed(&search_at(h, &Session::new(), cwd, entry, budget)["results"][0])
            })
            .expect("some budget trims the response");
        search_at(h, &h.session, cwd, entry, budget)
    }

    fn head_seen(h: &Harness, path: &Path) -> std::collections::BTreeSet<u32> {
        let head = h.session.snapshots().head(path).expect("snapshot exists");
        head.seen_lines.iter().copied().collect()
    }

    #[test]
    fn budget_trimmed_preview_marks_no_lines_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n.txt");
        let source = (1..=10)
            .map(|i| format!("needle line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, &source).unwrap();
        let h = Harness::new();
        let entry = json!({"query": "needle"});
        let found = trimmed_search(&h, dir.path(), &entry, |r| r.get("preview").is_none());
        assert_eq!(found["results"][0]["budget_limited"], true, "{found}");
        assert!(head_seen(&h, &path).is_empty());

        let tag = crate::edit::tag::format_tag(h.session.snapshots().head_tag(&path).unwrap());
        let outcome = h.write(
            dir.path(),
            json!({"path": "n.txt", "tag": tag, "ops": [
                {"op": "replace", "start": 1, "end": 1, "content": "edited"}]}),
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        let message = outcome.unwrap_or_else(|e| e);
        assert!(
            message.contains("seen") || message.contains("read"),
            "{message}"
        );

        let full = h.search(dir.path(), entry);
        let tag = header_tag(full["results"][0]["preview"].as_str().unwrap(), "n.txt");
        h.write(
            dir.path(),
            json!({"path": "n.txt", "tag": tag, "ops": [
                {"op": "replace", "start": 1, "end": 1, "content": "edited"}]}),
        )
        .expect("untrimmed preview lines stay editable");
    }

    #[test]
    fn budget_trimmed_core_marks_no_lines_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let body = (0..40)
            .map(|i| format!("    let v{i} = {i};\n"))
            .collect::<Vec<_>>()
            .concat();
        let source = format!("fn root() {{\n{body}}}\n");
        std::fs::write(&path, &source).unwrap();
        let h = Harness::new();
        let entry = json!({"query": "root"});
        let found = trimmed_search(&h, dir.path(), &entry, |r| r.get("core").is_none());
        let tag = found["results"][0]["target"]["tag"].as_str().unwrap();
        assert!(head_seen(&h, &path).is_empty());
        let outcome = h.write(
            dir.path(),
            json!({"path": "a.rs", "tag": tag, "ops": [
                {"op": "replace", "start": 3, "end": 3, "content": "    let v1 = 9;"}]}),
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        assert!(outcome.is_err() || outcome.unwrap().contains("seen"));
    }

    #[test]
    fn structural_coordinates_never_record_source_lines() {
        let mut saw_counts = false;
        let mut saw_no_items = false;
        let mut saw_matches = false;
        for file_count in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let source = "wrap(value)\n".repeat(30);
            for index in 0..file_count {
                std::fs::write(dir.path().join(format!("{index}.py")), &source).unwrap();
            }
            let h = Harness::new();
            let entry = json!({"pattern": "wrap($A)", "language": "python"});
            let (_, bound) = untrimmed_bound(&h, dir.path(), &entry, 1200);
            for budget in (1..1200).step_by(4).take_while(|&b| b <= bound) {
                let session = Session::new();
                let response = search_at(&h, &session, dir.path(), &entry, budget);
                for index in 0..file_count {
                    let path = format!("{index}.py");
                    let result = &response["results"][0];
                    saw_counts |= result["view"] == "files";
                    saw_no_items |= result.get("items").is_none();
                    assert!(
                        result.get("items").is_none_or(Value::is_array),
                        "budget={budget}: items must be absent or an array: {result}"
                    );
                    if let Some(items) = result["items"].as_array() {
                        for item in items {
                            if item["path"] != path {
                                continue;
                            }
                            saw_matches = true;
                            assert_eq!(result["view"], "matches");
                            assert!(item.get("tag").is_none());
                        }
                    }
                    assert!(
                        session.snapshots().head(dir.path().join(path)).is_none(),
                        "budget={budget}, response={response}"
                    );
                }
            }
        }
        assert!(saw_counts && saw_no_items && saw_matches);
    }

    #[test]
    fn small_budget_keeps_a_preview_per_small_file_hit() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..5 {
            use std::fmt::Write as _;
            let mut body = String::new();
            for i in 0..40 {
                let _ = writeln!(body, "filler line {i} of file {n} padding padding");
            }
            std::fs::write(
                dir.path().join(format!("f{n}.txt")),
                format!("{body}needle here\n"),
            )
            .unwrap();
        }
        let h = Harness::new();
        let found = search_at(&h, &h.session, dir.path(), &json!({"query": "needle"}), 700);
        let preview = found["results"][0]["preview"]
            .as_str()
            .unwrap_or_else(|| panic!("preview survives the budget: {found}"));
        for n in 0..5 {
            assert!(preview.contains(&format!("f{n}.txt")), "{preview}");
        }
    }

    #[test]
    fn structural_prefix_authorizes_no_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        let calls = (0..30)
            .map(|i| format!("\tx{i} := w.Render(p{i})\n"))
            .collect::<Vec<_>>()
            .concat();
        std::fs::write(&path, format!("package main\n\nfunc a() {{\n{calls}}}\n")).unwrap();
        let h = Harness::new();
        let entry = json!({"pattern": "$R.Render($W)", "language": "go"});
        let found = trimmed_search(&h, dir.path(), &entry, |r| {
            r["view"] == "matches" && r["shown"].is_number()
        });
        let item = &found["results"][0]["items"][0];
        let matches = item["matches"].as_array().unwrap();
        assert!(!matches.is_empty() && matches.len() < 30, "{found}");
        assert!(item.get("tag").is_none());
        assert!(h.session.snapshots().head(&path).is_none());
    }

    #[test]
    fn target_scope_is_dot_and_echoes_round_trip() {
        let (tmp, initial) = continuation_fixture();
        let cwd = tmp.path().to_str().unwrap();
        assert!(initial.get("hints").is_none(), "{initial}");
        for kind in [
            "fetch_callers",
            "fetch_callees",
            "fetch_siblings",
            "fetch_tests",
        ] {
            let hint = follow_of(&initial["results"][0], kind);
            let target = hint["target"].as_object().unwrap();
            assert_eq!(target["scope"], ".", "{hint}");
            assert!(target.values().all(|v| !v.is_null()), "{hint}");
            assert!(target.contains_key("tag"), "{hint}");
            let followed = call(&json!({"cwd": cwd, "queries": [{"follow": hint}]})).unwrap();
            assert_eq!(followed["results"][0]["status"], "ok", "{followed}");
        }
    }

    #[test]
    fn display_scope_is_relative_inside_cwd_and_absolute_outside() {
        let cwd = Path::new("/work/repo");
        assert_eq!(display_scope(cwd, cwd), ".");
        assert_eq!(display_scope(&cwd.join("src/a"), cwd), "src/a");
        assert_eq!(display_scope(Path::new("/elsewhere"), cwd), "/elsewhere");
    }

    #[test]
    fn outline_search_records_only_the_printed_lines() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.rs");
        let mut source = String::new();
        for i in 0..600 {
            let _ = writeln!(source, "fn pad{i}() {{\n    let _ = {i};\n}}\n");
        }
        source.push_str("fn host() {\n    marker_call();\n    marker_call();\n}\n");
        std::fs::write(&path, &source).unwrap();
        let h = Harness::new();
        let found = h.search(dir.path(), json!({"query": "marker_call"}));
        let preview = found["results"][0]["preview"].as_str().unwrap();
        // host() spans 2401-2404 and fits the construct bound, so the hits print it whole.
        let tag = u16::from_str_radix(&header_tag(preview, "big.rs"), 16).unwrap();
        assert!(preview.contains("\n2404:}"), "{preview}");
        let snapshot = h.session.snapshots().by_tag(&path, tag).expect("snapshot");
        assert_eq!(snapshot.first_unseen_anchor([2401, 2402, 2403, 2404]), None);
        assert_eq!(snapshot.first_unseen_anchor([2400]), Some(2400));
        assert_eq!(snapshot.first_unseen_anchor([2405]), Some(2405));
    }

    #[test]
    fn route_path_resolves_existing_file() {
        let resp = single_query("src/mcp/mod.rs").expect("path query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "path");
    }

    #[test]
    fn route_non_code_path_reports_bounded_content_results() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("notes.json"), "{}\n").unwrap();
        for index in 0..120 {
            std::fs::write(
                tmp.path().join(format!("reference-{index}.txt")),
                "load notes.json\n",
            )
            .unwrap();
        }

        let resp = call(&json!({
            "cwd": tmp.path(),
            "queries": [{"query": "notes.json"}],
        }))
        .expect("path query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "path");
        assert_eq!(result["status"], "partial");
        assert_eq!(result["completeness"], "partial");
        let preview = result["preview"].as_str().unwrap();
        let shown = (0..120)
            .filter(|index| preview.contains(&format!("reference-{index}.txt")))
            .count();
        assert!(shown > 0, "{preview}");
        assert!(result["total_found"].as_u64().unwrap() > shown as u64);
    }

    #[test]
    fn route_filename_shaped_miss_suggests_fuzzy_path_candidates() {
        let resp = single_query("harness.py").expect("filename-shaped query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "path");
        assert_eq!(result["status"], "ambiguous");
        let candidates = result["candidates"].as_array().expect("candidates array");
        assert!(
            candidates
                .iter()
                .any(|c| c["path"] == "tests/mcp_v2/harness.py"),
            "candidates must include tests/mcp_v2/harness.py: {candidates:?}"
        );
    }

    #[test]
    fn route_symbol_resolves_unique_definition() {
        let resp = single_query("detect_file_type").expect("symbol query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "symbol");
    }

    #[test]
    fn usage_only_identifier_in_exact_file_falls_back_to_literal() {
        let (resp, tmp) = call_with_telemetry(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{
                "query": "SearchTelemetryRecord",
                "glob": "src/mcp/tools/search_v2.rs",
            }],
        }))
        .expect("usage query succeeds");
        let result = &resp["results"][0];

        assert_eq!(result["resolved_as"], "literal");
        assert_eq!(result["status"], "ok");
        let preview = result["preview"].as_str().expect("literal preview");
        assert!(
            preview.contains("src/mcp/tools/search_v2.rs#"),
            "literal fallback must stay within the exact file: {preview}"
        );
        assert!(
            preview.contains("use crate::telemetry::{SearchTelemetryRecord, TelemetrySink};"),
            "literal fallback must return the exact source usage: {preview}"
        );
        assert!(
            !preview.contains("src/telemetry.rs"),
            "literal fallback must exclude the external definition: {preview}"
        );

        let telemetry_log = std::fs::read_to_string(tmp.path().join("current.jsonl"))
            .expect("literal route telemetry should be persisted");
        let record_line = telemetry_log
            .lines()
            .next()
            .expect("telemetry log should contain one record");
        let record: Value = serde_json::from_str(record_line).expect("valid telemetry record");
        assert_eq!(record["route"], "literal");
        assert_eq!(record["routes_tried"], json!(["literal"]));
    }

    #[test]
    fn embedded_identifier_in_larger_token_falls_back_to_literal() {
        let query = ["Telemetry", "Record"].concat();
        let resp = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{
                "query": query,
                "glob": "src/mcp/tools/search_v2.rs",
            }],
        }))
        .expect("embedded identifier query succeeds");
        let result = &resp["results"][0];

        assert_eq!(result["resolved_as"], "literal");
        assert_eq!(result["status"], "ok");
        let preview = result["preview"].as_str().expect("literal preview");
        assert!(
            preview.contains("src/mcp/tools/search_v2.rs#"),
            "literal fallback must return the exact file: {preview}"
        );
        assert!(
            preview.contains("use crate::telemetry::{SearchTelemetryRecord, TelemetrySink};"),
            "literal fallback must return embedded content: {preview}"
        );
        assert!(
            !preview.contains("src/telemetry.rs"),
            "exact-file literal fallback must exclude external content: {preview}"
        );
    }

    #[test]
    fn route_literal_resolves_multi_word_content() {
        let resp =
            single_query("DO NOT re-read expanded search content").expect("literal query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "literal");
    }

    #[test]
    fn route_regex_resolves_metachar_pattern() {
        let resp = single_query(r"fn\s+detect_file_type").expect("regex query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "regex");
    }

    /// `/pattern/` searches the inner pattern, as the CLI does. The slashes
    /// used to stay in the regex, so the query could never match.
    #[test]
    fn route_regex_searches_inside_a_slash_wrapper() {
        let resp = single_query(r"/fn\s+detect_file_type\(/").expect("regex query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "regex", "{resp}");
        assert_eq!(result["status"], "ok", "{resp}");
        assert!(result["total_found"].as_u64() >= Some(1), "{resp}");
    }

    #[test]
    fn regex_with_exact_file_glob_is_bounded_to_that_file() {
        // Do not assert wall-clock time here. Under heavy load it exceeds any
        // fixed limit. `exact_file_walk_does_not_descend_unrelated_subtrees`
        // in `search/mod.rs` checks the single-file walk deterministically.
        let target = repo_root().join("src/mcp/tools/search_v2.rs");
        let expected = std::fs::read_to_string(&target)
            .expect("read exact-glob target")
            .lines()
            .filter(|line| line.contains("SearchTelemetryRecord"))
            .count();
        let resp = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{
                "query": r"SearchTelemetryRecord.*",
                "glob": "src/mcp/tools/search_v2.rs",
            }],
        }))
        .expect("bounded regex query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "regex");
        assert_eq!(
            result["total_found"],
            json!(expected),
            "regex must count only matches in the exact-glob file"
        );
        let preview = result["preview"].as_str().expect("regex preview");
        assert!(
            preview.contains("src/mcp/tools/search_v2.rs#"),
            "regex preview must include the exact-glob file: {preview}"
        );
        assert!(
            !preview.contains("src/telemetry.rs"),
            "regex preview must exclude files outside the exact glob: {preview}"
        );
    }

    #[test]
    fn route_ambiguous_resolves_multi_definition_identifier() {
        let resp = single_query("run").expect("ambiguous query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "ambiguous");
    }

    #[test]
    fn same_line_same_name_definitions_remain_ambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("nested.js"),
            "function run() { function run() {}\n  return 1;\n}\n",
        )
        .unwrap();

        let response = call(&json!({"cwd": tmp.path(), "queries": [{"query": "run"}]})).unwrap();
        let result = &response["results"][0];
        assert_eq!(result["resolved_as"], "ambiguous");
        assert_eq!(result["status"], "ambiguous");
        let candidates = result["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(candidates
            .iter()
            .all(|candidate| candidate["occurrence"].is_array()));
        assert_ne!(candidates[0]["occurrence"], candidates[1]["occurrence"]);
    }

    /// Built at runtime (not a single source literal) so the query itself
    /// never appears as a contiguous match in this very test file.
    fn absent_query() -> String {
        ["tilth_absent_probe_", "91c6a4"].concat()
    }

    #[test]
    fn route_miss_resolves_absent_query() {
        let resp = single_query(&absent_query()).expect("miss query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "miss");
        assert_eq!(resp["results"][0]["status"], "no_match");
    }

    #[test]
    fn batch_of_three_preserves_order_and_yields_one_record_each() {
        let resp = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [
                {"query": "src/mcp/mod.rs"},
                {"query": "detect_file_type"},
                {"query": absent_query()},
            ],
        }))
        .expect("batch query succeeds");
        let results = resp["results"].as_array().expect("results array");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["query"], "src/mcp/mod.rs");
        assert_eq!(results[0]["resolved_as"], "path");
        assert_eq!(results[1]["query"], "detect_file_type");
        assert_eq!(results[1]["resolved_as"], "symbol");
        assert_eq!(results[2]["query"], absent_query());
        assert_eq!(results[2]["resolved_as"], "miss");
        assert_eq!(results[2]["status"], "no_match");
    }

    #[test]
    fn empty_batch_is_refused() {
        let err = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [],
        }))
        .unwrap_err();
        assert!(err.contains("1-10"), "empty batch must be refused: {err}");
    }

    #[test]
    fn oversized_batch_is_refused() {
        let queries: Vec<Value> = (0..11).map(|i| json!({"query": format!("q{i}")})).collect();
        let err = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": queries,
        }))
        .unwrap_err();
        assert!(
            err.contains("1-10"),
            "11-entry batch must be refused: {err}"
        );
    }

    #[test]
    fn unique_symbol_hit_carries_core_and_target_without_hints() {
        let resp = single_query("detect_file_type").expect("symbol query succeeds");
        let result = &resp["results"][0];
        assert!(result["core"].is_string(), "unique hit must carry core");

        assert!(result["target"].is_object(), "{result}");
        assert!(resp.get("hints").is_none(), "{resp}");
    }

    #[test]
    fn ambiguous_hit_carries_multiple_candidates_and_no_core() {
        let resp = single_query("run").expect("ambiguous query succeeds");
        let result = &resp["results"][0];
        assert!(
            result["core"].is_null(),
            "ambiguous hit must not carry core"
        );
        let candidates = result["candidates"].as_array().expect("candidates array");
        assert!(candidates.len() > 1, "ambiguous must have >1 candidates");

        assert!(resp.get("hints").is_none(), "{resp}");
    }

    #[test]
    fn markdown_heading_collision_still_resolves_unique_code_symbol() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("notes.md"),
            "# tilth_probe_widget\n\nSome docs.\n",
        )
        .expect("write markdown");
        std::fs::write(tmp.path().join("widget.rs"), "fn tilth_probe_widget() {}\n")
            .expect("write rust");

        let resp = call(&json!({
            "cwd": tmp.path().to_str().unwrap(),
            "queries": [{"query": "tilth_probe_widget"}],
        }))
        .expect("symbol query succeeds");
        assert_eq!(resp["results"][0]["resolved_as"], "symbol");
    }

    #[test]
    fn two_code_definitions_yield_ambiguous_candidates_without_a_preview() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("a.rs"), "fn tilth_probe_dupe() {}\n").expect("write a.rs");
        std::fs::write(tmp.path().join("b.rs"), "fn tilth_probe_dupe() {}\n").expect("write b.rs");
        std::fs::write(tmp.path().join("c.rs"), "// calls tilth_probe_dupe here\n")
            .expect("write c.rs");

        let resp = call(&json!({
            "cwd": tmp.path().to_str().unwrap(),
            "queries": [{"query": "tilth_probe_dupe"}],
        }))
        .expect("ambiguous query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "ambiguous");
        let candidates = result["candidates"].as_array().expect("candidates array");
        assert_eq!(candidates.len(), 2, "candidates: {candidates:?}");
        assert_eq!(result["completeness"], "complete");
        assert!(result.get("preview").is_none(), "{result}");
    }

    fn trait_fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("matcher.rs"),
            "pub trait Matcher {\n    fn is_match(&self) -> bool;\n}\n",
        )
        .unwrap();
        for name in ["Regex", "Literal", "Glob"] {
            std::fs::write(
                tmp.path().join(format!("{}.rs", name.to_lowercase())),
                format!(
                    "pub struct {name};\n\nimpl Matcher for {name} {{\n    \
                     fn is_match(&self) -> bool {{\n        true\n    }}\n}}\n"
                ),
            )
            .unwrap();
        }
        tmp
    }

    #[test]
    fn trait_resolves_uniquely_past_its_impl_blocks() {
        let tmp = trait_fixture();
        // `struct Matcher` names no definition, so the keyword falls back to the bare name.
        for query in ["trait Matcher", "Matcher", "struct Matcher"] {
            let response =
                call(&json!({"cwd": tmp.path(), "queries": [{"query": query}]})).unwrap();
            let result = &response["results"][0];
            assert_eq!(result["resolved_as"], "symbol", "{query}: {result}");
            assert_eq!(result["status"], "ok", "{query}: {result}");
            assert_eq!(result["target"]["path"], "matcher.rs", "{query}");
            assert!(
                result["core"]
                    .as_str()
                    .unwrap()
                    .contains("pub trait Matcher"),
                "{query}: {result}"
            );
        }
    }

    #[test]
    fn impl_keyword_lists_the_impl_blocks_as_candidates() {
        let tmp = trait_fixture();
        let response =
            call(&json!({"cwd": tmp.path(), "queries": [{"query": "impl Matcher"}]})).unwrap();
        let result = &response["results"][0];
        assert_eq!(result["resolved_as"], "ambiguous", "{result}");
        assert_eq!(result["status"], "ambiguous");
        assert_eq!(result["completeness"], "complete");
        assert!(result.get("preview").is_none(), "{result}");
        let mut paths: Vec<&str> = result["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| candidate["path"].as_str().unwrap())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["glob.rs", "literal.rs", "regex.rs"]);
    }

    #[test]
    fn inherent_impl_does_not_compete_with_its_type() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("widget.rs"),
            "pub struct Widget;\n\nimpl Widget {\n    pub fn new() -> Self {\n        Widget\n    }\n}\n",
        )
        .unwrap();
        for query in ["Widget", "struct Widget", "impl Widget"] {
            let response =
                call(&json!({"cwd": tmp.path(), "queries": [{"query": query}]})).unwrap();
            let result = &response["results"][0];
            assert_eq!(result["resolved_as"], "symbol", "{query}: {result}");
            assert_eq!(result["target"]["line"], 1, "{query}: {result}");
        }
    }

    #[test]
    fn kind_keyword_selects_one_of_mixed_definitions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("options.ts"),
            "export interface Options {\n  verbose: boolean;\n}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("build.py"),
            "def Options():\n    return {}\n",
        )
        .unwrap();
        let resolve = |query: &str| {
            let response =
                call(&json!({"cwd": tmp.path(), "queries": [{"query": query}]})).unwrap();
            response["results"][0].clone()
        };
        // `fn` also accepts Python's `def`; `class` names no definition and falls back.
        for (query, path) in [
            ("interface Options", "options.ts"),
            ("fn Options", "build.py"),
        ] {
            let result = resolve(query);
            assert_eq!(result["resolved_as"], "symbol", "{query}: {result}");
            assert_eq!(result["target"]["path"], path, "{query}: {result}");
        }
        for query in ["Options", "class Options"] {
            let result = resolve(query);
            assert_eq!(result["resolved_as"], "ambiguous", "{query}: {result}");
            assert_eq!(result["candidates"].as_array().unwrap().len(), 2, "{query}");
        }
    }

    #[test]
    fn response_never_contains_routes_tried() {
        let (cache, session, bloom) = components();
        let (telemetry, _tmp) = telemetry();
        let args = json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{"query": "detect_file_type"}, {"query": "run"}],
        });
        let out = tool_search_v2(
            &args,
            &cache,
            &session,
            &bloom,
            &telemetry,
            "test-client",
            "test-worktree",
        )
        .expect("batch query succeeds");
        assert!(
            !out.contains("routes_tried"),
            "response must never carry routes_tried: {out}"
        );
    }

    #[test]
    fn signature_prefix_normalizes_to_symbol_and_emits_diagnostic() {
        let resp = single_query("fn detect_file_type").expect("signature-prefix query succeeds");
        let result = &resp["results"][0];
        assert_eq!(result["resolved_as"], "symbol");
        assert_eq!(result["query"], "fn detect_file_type");

        let normalizations = resp["diagnostics"]["normalizations"]
            .as_array()
            .expect("normalizations array");
        assert!(
            normalizations.iter().any(|n| {
                n["query"] == "fn detect_file_type"
                    && n["normalized_to"] == "detect_file_type"
                    && n["stripped_keyword"] == "fn"
            }),
            "missing normalization diagnostic: {normalizations:?}"
        );
    }

    #[test]
    fn caller_selected_kind_is_rejected() {
        let err = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{"query": "detect_file_type", "kind": "callers"}],
        }))
        .expect_err("caller-selected kind must be rejected");
        assert!(err.contains("query and glob"), "unexpected error: {err}");
    }
    /// Build the shared fixture: a git-init tempdir with `fixture.ts` (root,
    /// `production_caller`, sibling), `helper.ts` (leaf), `fixture.test.ts`
    /// (`test_root`), and `other.ts` (a same-named root whose caller must
    /// never surface), then run the initial `root` query. Returns the
    /// tempdir (kept alive for later calls) and the initial response with
    /// its 5 hints.
    fn continuation_fixture() -> (tempfile::TempDir, Value) {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .unwrap()
            .success());
        std::fs::write(tmp.path().join("fixture.ts"),
            "import { leaf } from './helper';\nexport function root() { leaf(); }\nfunction production_caller() { root(); }\nfunction sibling() {}\n").unwrap();
        std::fs::write(tmp.path().join("helper.ts"), "export function leaf() {}\n").unwrap();
        std::fs::write(
            tmp.path().join("fixture.test.ts"),
            "import { root } from './fixture';\nfunction test_root() { root(); }\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("other.ts"),
            "function root() {}\nfunction wrong_caller() { root(); }\n",
        )
        .unwrap();
        let cwd = tmp.path().to_str().unwrap();
        let initial = call(&json!({"cwd": cwd, "queries": [{"query": "root",
            "glob": "{fixture.ts,fixture.test.ts,helper.ts}"}]}))
        .unwrap();
        (tmp, initial)
    }

    /// The identity each hint kind must surface when followed.
    fn expected_identity_for_kind(kind: &str) -> &'static str {
        match kind {
            "fetch_callers" => "production_caller",
            "fetch_callees" => "leaf",
            "fetch_siblings" => "sibling",
            "fetch_tests" => "test_root",
            _ => unreachable!(),
        }
    }

    /// Flatten a followed result's `items[].name`/`items[].path` identities.
    fn identities_from_result(result: &Value) -> Vec<String> {
        result["items"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|item| [item.get("name"), item.get("path")])
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn target_echo_round_trip_returns_expected_identity_for_every_kind() {
        let (tmp, initial) = continuation_fixture();
        let cwd = tmp.path().to_str().unwrap();
        for kind in FOLLOW_KINDS {
            let hint = follow_of(&initial["results"][0], kind);
            let followed = call(&json!({"cwd": cwd, "queries": [{"follow": hint}]})).unwrap();
            let result = &followed["results"][0];
            let expected = expected_identity_for_kind(kind);
            assert_eq!(result["status"], "ok", "{followed}");
            let identities = identities_from_result(result);
            assert!(identities.iter().any(|s| s == expected), "{followed}");
            assert!(
                !identities.iter().any(|s| s == "wrong_caller"),
                "{followed}"
            );
            assert!(followed.get("hints").is_none(), "{followed}");
        }
        assert_eq!(initial["results"][0]["target"]["line"], 2);
        assert_eq!(initial["results"][0]["target"]["path"], "fixture.ts");
    }

    #[test]
    fn followed_result_has_canonical_payload_without_preview() {
        let (tmp, initial) = continuation_fixture();
        let cwd = tmp.path().to_str().unwrap();
        for kind in FOLLOW_KINDS {
            let hint = follow_of(&initial["results"][0], kind);
            let followed = call(&json!({"cwd": cwd, "queries": [{"follow": hint}]})).unwrap();
            let result = &followed["results"][0];
            // The duplicate preview payload is gone; identities live only in
            // the canonical `items` array (#238).
            assert!(
                result.get("preview").is_none(),
                "follow result must not carry preview: {followed}"
            );
            let items = result["items"].as_array().unwrap();
            assert_eq!(
                result["total_found"].as_u64().unwrap() as usize,
                items.len(),
                "{followed}"
            );
        }
    }

    #[test]
    fn mixed_query_and_follow_entries_preserve_order() {
        let (tmp, initial) = continuation_fixture();
        let cwd = tmp.path().to_str().unwrap();
        let hint = follow_of(&initial["results"][0], "fetch_callers");
        let mixed = call(&json!({"cwd": cwd, "queries": [
            {"query": "^absent$"}, {"follow": hint}, {"query": "root"}
        ]}))
        .unwrap();
        assert_eq!(mixed["results"][0]["status"], "no_match");
        assert_eq!(mixed["results"][1]["resolved_as"], "fetch_callers");
        assert_eq!(mixed["results"][2]["status"], "ambiguous");
    }

    #[test]
    fn stale_follow_does_not_abort_valid_query() {
        let (tmp, initial) = continuation_fixture();
        let hint = follow_of(&initial["results"][0], "fetch_callers");
        std::fs::remove_file(tmp.path().join("fixture.ts")).unwrap();
        std::fs::write(tmp.path().join("valid.rs"), "fn alive() {}\n").unwrap();
        let args = json!({"cwd": tmp.path(), "queries": [
            {"follow": hint}, {"query": "alive"}
        ]});
        let result = call(&args).expect("a stale follow must not abort a valid query");
        assert_eq!(result["results"][0]["status"], "error");
        assert!(result["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("existing file"));
        assert_eq!(result["results"][1]["resolved_as"], "symbol");
        assert_eq!(result["results"][1]["status"], "ok");
        assert!(call(&json!({"cwd": tmp.path(), "queries": [{"follow": hint}]})).is_err());
    }

    #[test]
    fn malformed_follow_target_is_rejected() {
        let (tmp, initial) = continuation_fixture();
        let cwd = tmp.path().to_str().unwrap();
        let hint = follow_of(&initial["results"][0], "fetch_callers");
        for (key, value) in [
            ("name", json!("wrong")),
            ("line", json!(0)),
            ("line", json!(3)),
            ("scope", json!("/")),
            ("glob", json!(7)),
            ("glob", json!("other.rs")),
            ("path", json!("../fixture.rs")),
        ] {
            let mut bad = hint.clone();
            bad["target"][key] = value;
            assert!(
                call(&json!({"cwd": cwd, "queries": [{"follow": bad}]})).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn continuation_rejects_mixed_entries_and_unknown_kinds() {
        let root = repo_root();
        let cwd = root.to_str().unwrap();
        let mixed = call(&json!({
            "cwd": cwd,
            "queries": [{"query": "detect_file_type", "follow": {}}],
        }))
        .expect_err("mixed query/follow must fail");
        assert!(mixed.contains("exactly one"), "{mixed}");
        let unknown = call(&json!({
            "cwd": cwd,
            "queries": [{"follow": {"kind": "fetch_unknown", "target": {}}}],
        }))
        .expect_err("unknown continuation must fail");
        assert!(unknown.contains("unknown continuation"), "{unknown}");
    }

    #[test]
    fn no_match_is_explicit_and_responses_carry_no_hints() {
        let miss = single_query(&absent_query()).expect("miss query");
        assert_eq!(miss["results"][0]["status"], "no_match");
        let ambiguous = single_query("run").expect("ambiguous query");
        assert!(ambiguous.get("hints").is_none());
        assert!(miss.get("hints").is_none());
    }

    #[test]
    fn budget_limited_search_remains_valid_json() {
        let response = call(&json!({
            "cwd": repo_root().to_str().unwrap(),
            "queries": [{"query": "detect_file_type"}],
            "budget": 1,
        }))
        .expect("required metadata over budget degrades instead of failing");
        assert_eq!(response["results"][0]["budget_limited"], true);
    }

    #[test]
    fn budget_never_claims_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let body = "    let _value = 1;\n".repeat(3000);
        std::fs::write(
            tmp.path().join("root.rs"),
            format!("fn root() {{\n{body}}}\n"),
        )
        .unwrap();
        let args = json!({"cwd": tmp.path(), "queries": [{"query": "root"}]});
        let response = call(&args).unwrap();
        assert_eq!(response["results"][0]["status"], "partial");
        let mut small_args = args.clone();
        small_args["budget"] = json!(250);
        let small = call(&small_args).unwrap();
        assert!(crate::types::estimate_tokens(small.to_string().len() as u64) <= 250);
        assert_eq!(small["results"][0]["status"], "partial");
        assert!(small["results"][0].get("core").is_none());
        assert!(small["results"][0].get("continue").is_none());
        assert!(small["results"][0].get("core_end").is_none());
    }

    #[test]
    fn dropping_core_drops_its_continuation_hints() {
        let response = json!({"results": [{
            "query": "root", "resolved_as": "symbol", "status": "partial",
            "completeness": "partial", "core": "let _value = 1;\n".repeat(400),
            "core_end": 3002, "continue": "root.rs#61-3002",
        }], "diagnostics": {}});
        let (output, limited) = reduce(&response, 100).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert!(limited);
        let result = &parsed["results"][0];
        assert!(result.get("core").is_none());
        assert!(result.get("continue").is_none(), "{result}");
        assert!(result.get("core_end").is_none(), "{result}");
    }

    #[test]
    fn go_signature_tail_rejects_regex_operators() {
        for query in [
            "func Get(User|Order)",
            "func New[A-Z]",
            "func New[A-Z](x int)",
            "func Get(a)?",
            "func Get(a+)",
            "func Get(^a)",
            "func Get(a$)",
            "func Get(a{2})",
        ] {
            assert!(go_signature(query).is_none(), "{query}");
        }
        for query in [
            "func Get(a int) int",
            "func Map[T any, U any](a T) U",
            "func (m *M) Name(d *D) error {",
            "func Do(a interface{}) {",
            "func Name",
        ] {
            assert!(go_signature(query).is_some(), "{query}");
        }
    }

    #[test]
    fn go_regex_lookalike_queries_stay_regex() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("a.go"),
            "package a\n\nfunc NewA() {}\nfunc GetUser() {}\n",
        )
        .unwrap();
        for query in ["func New[A-Z]", "func Get(User|Order)"] {
            let response =
                call(&json!({"cwd": tmp.path(), "queries": [{"query": query}]})).unwrap();
            assert_eq!(response["results"][0]["resolved_as"], "regex", "{query}");
        }
    }

    fn shape<'a>(
        keyword: Option<&'a str>,
        owner: Option<&'a str>,
        name: &'a str,
        bare: bool,
    ) -> Option<DeclarationShape<'a>> {
        Some(DeclarationShape {
            keyword,
            owner,
            name,
            bare,
        })
    }

    #[test]
    fn declaration_shape_parses_declaration_lines_and_qualified_names() {
        for (query, expected) in [
            (
                "pub fn snapshots(&self) -> Guard",
                shape(Some("fn"), None, "snapshots", false),
            ),
            (
                "async fn run(&mut self)",
                shape(Some("fn"), None, "run", false),
            ),
            (
                "pub(crate) unsafe fn run(&mut self) {",
                shape(Some("fn"), None, "run", false),
            ),
            (
                "pub fn parse<T: Into<String>>(value: T) -> Option<T>",
                shape(Some("fn"), None, "parse", false),
            ),
            (
                "def get(self, key):",
                shape(Some("def"), None, "get", false),
            ),
            (
                "function render(a, b)",
                shape(Some("function"), None, "render", false),
            ),
            (
                "export async function render<T>(a: T): Promise<void>",
                shape(Some("function"), None, "render", false),
            ),
            ("public void close()", shape(None, None, "close", false)),
            (
                "public static <T> List<T> of(T... items);",
                shape(None, None, "of", false),
            ),
            (
                "char *strdup(const char *s)",
                shape(None, None, "strdup", false),
            ),
            (
                "pub struct Snapshot",
                shape(Some("struct"), None, "Snapshot", false),
            ),
            ("Beta::run", shape(None, Some("Beta"), "run", true)),
            (
                "crate::store::Store::get",
                shape(None, Some("Store"), "get", true),
            ),
            ("Store.get", shape(None, Some("Store"), "get", true)),
            (
                "fn Beta::run(&self)",
                shape(Some("fn"), Some("Beta"), "run", false),
            ),
            (
                "void Widget::draw(int x) const",
                shape(None, Some("Widget"), "draw", false),
            ),
        ] {
            assert_eq!(declaration_shape(query), expected, "{query}");
        }
    }

    #[test]
    fn declaration_shape_leaves_patterns_phrases_and_bare_names_alone() {
        for query in [
            "run",
            "fn run",
            "static analysis",
            "see Beta::run",
            "foo|bar",
            r"fn\s+run",
            "run(a)+",
            "Store.get?",
            "^run",
            "run$",
            "items[0]",
            "impl.* Matcher for",
            "foo(bar)baz",
            "get (self)",
            "a{2}(x)",
            "fn foo<F: Fn() -> T>(f: F)",
            "DO NOT re-read expanded search content",
            "v1.2",
        ] {
            assert!(declaration_shape(query).is_none(), "{query}");
        }
    }

    #[test]
    fn owner_name_drops_impl_generics_references_and_paths() {
        for (entry, owner) in [
            ("impl Alpha", Some("Alpha")),
            ("impl Holder<T>", Some("Holder")),
            ("impl &'a mut Holder<T>", Some("Holder")),
            ("impl crate::store::Store", Some("Store")),
            ("MyApp.Store", Some("Store")),
            ("Store", Some("Store")),
            ("<module>", None),
        ] {
            assert_eq!(owner_name(entry).as_deref(), owner, "{entry}");
        }
    }

    #[test]
    fn declarator_owner_reads_an_out_of_line_qualifier() {
        for (line, owner) in [
            ("void Widget::draw() {", Some("Widget")),
            ("void ns::Widget<T>::draw(int x) const {", Some("Widget")),
            ("void éWidget::draw()", Some("Widget")),
            ("pub fn draw(&self) {", None),
            ("void draw() { Widget::draw(); }", None),
        ] {
            assert_eq!(declarator_owner(line, "draw").as_deref(), owner, "{line}");
        }
    }

    #[test]
    fn cpp_qualifier_picks_in_class_and_out_of_line_methods() {
        let tmp = source_dir(&[(
            "w.cpp",
            "class Widget {\npublic:\n    void draw();\n    int size() { return 1; }\n};\n\n\
             class Panel {\npublic:\n    void draw();\n    int size() { return 2; }\n};\n\n\
             void Widget::draw() {\n}\n\nvoid Panel::draw() {\n}\n",
        )]);
        assert_resolves_to(tmp.path(), "Widget::size", "w.cpp", 4);
        assert_resolves_to(tmp.path(), "Panel::size", "w.cpp", 10);
        assert_resolves_to(tmp.path(), "Widget::draw", "w.cpp", 13);
        let response = assert_resolves_to(tmp.path(), "void Panel::draw()", "w.cpp", 16);
        let diag = normalization_for(&response, "void Panel::draw()");
        assert!(diag.get("owner_matched").is_none(), "{diag}");
    }

    fn source_dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for (name, source) in files {
            let path = tmp.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        tmp
    }

    fn search_query(dir: &Path, query: &str) -> Value {
        call(&json!({"cwd": dir, "queries": [{"query": query}]})).unwrap()
    }

    fn assert_resolves_to(dir: &Path, query: &str, path: &str, line: u32) -> Value {
        let response = search_query(dir, query);
        let result = &response["results"][0];
        assert_eq!(result["resolved_as"], "symbol", "{query}: {response}");
        assert_eq!(result["target"]["path"], path, "{query}: {response}");
        assert_eq!(result["target"]["line"], line, "{query}: {response}");
        assert_eq!(result["query"], query);
        response
    }

    fn normalization_for(response: &Value, query: &str) -> Value {
        response["diagnostics"]["normalizations"]
            .as_array()
            .and_then(|all| all.iter().find(|n| n["query"] == query))
            .cloned()
            .unwrap_or_else(|| panic!("no normalization for {query}: {response}"))
    }

    const RUST_OWNERS: &str = "pub struct Alpha;\npub struct Beta;\npub struct Holder<T>(T);\n\n\
        impl Alpha {\n    pub fn run(&self) -> u8 {\n        1\n    }\n}\n\n\
        impl Beta {\n    pub fn run(&self) -> u8 {\n        2\n    }\n}\n\n\
        impl<T: Clone> Holder<T> {\n    pub fn run(&self) -> u8 {\n        3\n    }\n}\n\n\
        impl std::fmt::Display for Beta {\n    \
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        \
        write!(f, \"beta\")\n    }\n}\n";

    #[test]
    fn rust_qualifier_picks_the_impl_block_of_its_owner() {
        let tmp = source_dir(&[("owners.rs", RUST_OWNERS)]);
        for (query, line) in [
            ("Alpha::run", 6),
            ("Beta::run", 12),
            ("Holder::run", 18),
            ("crate::owners::Beta::run", 12),
            ("Beta::fmt", 24),
            ("pub fn Beta::run(&self) -> u8 {", 12),
        ] {
            let response = assert_resolves_to(tmp.path(), query, "owners.rs", line);
            let diag = normalization_for(&response, query);
            assert!(diag.get("owner_matched").is_none(), "{diag}");
        }
        let response = assert_resolves_to(tmp.path(), "Beta::run", "owners.rs", 12);
        assert_eq!(
            normalization_for(&response, "Beta::run"),
            json!({"query": "Beta::run", "normalized_to": "run", "owner": "Beta"})
        );
    }

    #[test]
    fn class_qualifier_picks_the_method_of_its_class() {
        let java = source_dir(&[(
            "Shapes.java",
            "class Store {\n    String get(String key) {\n        return key;\n    }\n}\n\n\
             class Cache {\n    String get(String key) {\n        return null;\n    }\n\n    \
             public void close() {\n    }\n}\n",
        )]);
        assert_resolves_to(java.path(), "Store.get", "Shapes.java", 2);
        assert_resolves_to(java.path(), "Cache.get", "Shapes.java", 8);
        assert_resolves_to(java.path(), "public void close()", "Shapes.java", 12);
        let python = source_dir(&[(
            "store.py",
            "import os\n\n\nclass Store:\n    def get(self, key):\n        \
             return os.path.join(key)\n\n\nclass Cache:\n    def get(self, key):\n        \
             return None\n",
        )]);
        assert_resolves_to(python.path(), "Store.get", "store.py", 5);
        assert_resolves_to(python.path(), "Cache.get", "store.py", 10);
        // The dotted call names no `join` definition, so it stays a literal search.
        let response = search_query(python.path(), "os.path.join");
        assert_eq!(
            response["results"][0]["resolved_as"], "literal",
            "{response}"
        );
        assert_eq!(response["diagnostics"], json!({}), "{response}");
    }

    #[test]
    fn dotted_go_receiver_picks_its_method() {
        let tmp = source_dir(&[(
            "srv.go",
            "package srv\n\ntype Server struct{}\ntype Client struct{}\n\n\
             func (s *Server) Run() error {\n\treturn nil\n}\n\n\
             func (c *Client) Run() error {\n\treturn nil\n}\n",
        )]);
        assert_resolves_to(tmp.path(), "Server.Run", "srv.go", 6);
        assert_resolves_to(tmp.path(), "Client.Run", "srv.go", 10);
    }

    #[test]
    fn declaration_lines_resolve_instead_of_missing_as_regex() {
        let tmp = source_dir(&[
            ("owners.rs", RUST_OWNERS),
            ("view.js", "function render(a, b) {\n  return a + b;\n}\n"),
        ]);
        assert_resolves_to(tmp.path(), "function render(a, b)", "view.js", 1);
        for query in ["pub fn run(&self) -> u8", "async fn run(&mut self)"] {
            let response = search_query(tmp.path(), query);
            let result = &response["results"][0];
            assert_eq!(result["resolved_as"], "ambiguous", "{query}: {response}");
            assert_eq!(result["candidates"].as_array().unwrap().len(), 3, "{query}");
            let diag = normalization_for(&response, query);
            assert_eq!(diag["normalized_to"], "run", "{diag}");
            assert_eq!(diag["stripped_keyword"], "fn", "{diag}");
        }
        // A declaration of a name with no definition searches the line literally.
        let response = search_query(tmp.path(), "pub fn missing_fn(&self)");
        assert_eq!(response["results"][0]["resolved_as"], "miss", "{response}");
        assert_eq!(
            normalization_for(&response, "pub fn missing_fn(&self)")["normalized_to"],
            "missing_fn"
        );
    }

    #[test]
    fn unknown_owner_returns_every_definition_and_names_the_owners() {
        let tmp = source_dir(&[("owners.rs", RUST_OWNERS)]);
        let response = search_query(tmp.path(), "Gamma::run");
        let result = &response["results"][0];
        assert_eq!(result["resolved_as"], "ambiguous", "{response}");
        assert_eq!(result["query"], "Gamma::run");
        assert_eq!(result["candidates"].as_array().unwrap().len(), 3);
        assert_eq!(
            normalization_for(&response, "Gamma::run"),
            json!({
                "query": "Gamma::run",
                "normalized_to": "run",
                "owner": "Gamma",
                "owner_matched": false,
                "owners_found": ["Alpha", "Beta", "Holder"],
            })
        );
    }

    #[test]
    fn patterns_file_names_and_bare_names_keep_their_routes() {
        let tmp = source_dir(&[
            ("owners.rs", RUST_OWNERS),
            ("config/config.json", "{}\n"),
            (
                "response.py",
                "class Response:\n    def json(self):\n        return {}\n",
            ),
        ]);
        for query in ["run|walk", r"fn\s+run", "run(a)+"] {
            let response = search_query(tmp.path(), query);
            assert_eq!(response["results"][0]["resolved_as"], "regex", "{query}");
            assert_eq!(response["diagnostics"], json!({}), "{query}");
        }
        // A dotted file name stays a file name although `json` has a definition.
        let response = search_query(tmp.path(), "config.json");
        assert_eq!(response["results"][0]["resolved_as"], "path", "{response}");
        assert_eq!(
            response["results"][0]["candidates"][0]["path"],
            "config/config.json"
        );
        // One that names no file resolves to the definition its owner holds.
        assert_resolves_to(tmp.path(), "Response.json", "response.py", 2);
        let response = search_query(tmp.path(), "run");
        assert_eq!(response["results"][0]["resolved_as"], "ambiguous");
        assert_eq!(response["diagnostics"], json!({}));
        let response = search_query(tmp.path(), "fn run");
        assert_eq!(
            normalization_for(&response, "fn run"),
            json!({"query": "fn run", "normalized_to": "run", "stripped_keyword": "fn"})
        );
    }
    #[test]
    fn regex_absence_and_noncode_references_have_exact_status() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("uv.lock"), "not the reference\n").unwrap();
        let response = call(&json!({"cwd": tmp.path(), "queries": [
            {"query": "uv.lock"}, {"query": "^absent$"}
        ]}))
        .unwrap();
        assert_eq!(response["results"][0]["status"], "no_match");
        assert_eq!(response["results"][1]["status"], "no_match");
        std::fs::write(tmp.path().join("notes.md"), "Use uv.lock for versions.\n").unwrap();
        let response =
            call(&json!({"cwd": tmp.path(), "queries": [{"query": "uv.lock"}]})).unwrap();
        assert_eq!(response["results"][0]["status"], "ok");
        assert!(response["results"][0]["preview"]
            .as_str()
            .unwrap()
            .contains("Use uv.lock"));
    }

    #[test]
    fn malformed_entry_fields_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        for entry in [
            json!({"query": "root", "glob": 7}),
            json!({"follow": {}, "glob": "*.rs"}),
            json!({"query": "root", "expand": 1}),
            json!({"query": "root", "context": "src"}),
        ] {
            assert!(call(&json!({"cwd": tmp.path(), "queries": [entry]})).is_err());
        }
    }

    #[test]
    fn validation_and_execution_errors_emit_one_content_free_record() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().display().to_string();
        std::fs::write(fixture.path().join("invalid_utf8.rs"), [0xff]).unwrap();
        let secret = "telemetry-secret-7f2e";
        let oversized: Vec<Value> = (0..11).map(|_| json!({"query": secret})).collect();
        let cases = vec![
            (
                "nonobject",
                json!(secret),
                "search arguments must be an object",
                "bad_object",
            ),
            (
                "missing cwd",
                json!({"queries": [{"query": secret}]}),
                "missing required parameter \"cwd\"",
                "bad_cwd",
            ),
            (
                "relative cwd",
                json!({"cwd": ".", "queries": [{"query": secret}]}),
                "is relative",
                "bad_cwd",
            ),
            (
                "unknown key",
                json!({"cwd": root, "queries": [{"query": secret}], "extra": true}),
                "only queries, cwd, and budget",
                "unknown_keys",
            ),
            (
                "bad budget",
                json!({"cwd": root, "queries": [{"query": secret}], "budget": 0}),
                "budget must be a positive integer",
                "bad_budget",
            ),
            (
                "missing queries",
                json!({"cwd": root}),
                "missing queries",
                "missing_queries",
            ),
            (
                "empty queries",
                json!({"cwd": root, "queries": []}),
                "queries must contain 1-10 entries; got 0",
                "empty_queries",
            ),
            (
                "oversized queries",
                json!({"cwd": root, "queries": oversized}),
                "queries must contain 1-10 entries; got 11",
                "oversized_queries",
            ),
            (
                "nonobject entry",
                json!({"cwd": root, "queries": [secret]}),
                "each entry must be an object",
                "bad_query_entry",
            ),
            (
                "nonstring query",
                json!({"cwd": root, "queries": [{"query": 7}]}),
                "query must be a string",
                "bad_query_entry",
            ),
            (
                "nonstring glob",
                json!({"cwd": root, "queries": [{"query": secret, "glob": 7}]}),
                "glob must be a string",
                "bad_query_entry",
            ),
            (
                "invalid follow",
                json!({"cwd": root, "queries": [{"follow": {"kind": "fetch_unknown", "target": {}}}]}),
                "unknown continuation",
                "bad_follow",
            ),
            (
                "route error",
                json!({"cwd": root, "queries": [{"query": "invalid_utf8.rs"}]}),
                "UTF-8",
                "route_error",
            ),
            (
                "invalid pattern",
                json!({"cwd": root, "queries": [{"pattern": "fn broken( {", "language": "rust"}]}),
                "invalid structural pattern",
                "bad_structural",
            ),
        ];

        for (name, args, expected_error, expected_class) in cases {
            let (cache, session, bloom) = components();
            let (telemetry, sink) = telemetry();
            let error = tool_search_v2(
                &args,
                &cache,
                &session,
                &bloom,
                &telemetry,
                "test-client",
                "test-worktree",
            )
            .expect_err(name);
            assert!(
                error.contains(expected_error),
                "{name}: expected {expected_error:?}, got {error:?}"
            );

            let log = std::fs::read_to_string(sink.path().join("current.jsonl"))
                .expect("telemetry file written");
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(lines.len(), 1, "{name}: exactly one telemetry record");
            let record: Value = serde_json::from_str(lines[0]).expect("valid telemetry record");
            assert_eq!(record["verb"], "tilth_search", "{name}");
            assert_eq!(
                record["version"],
                crate::telemetry::SCHEMA_VERSION,
                "{name}"
            );
            assert_eq!(record["outcome"], "error", "{name}");
            assert_eq!(record["error_class"], expected_class, "{name}");
            assert_eq!(record["route"], expected_class, "{name}");
            assert!(record.get("query").is_none(), "{name}: query field leaked");
            assert!(!lines[0].contains(secret), "{name}: query content leaked");
        }
    }

    /// Telemetry describes the search that ran, not the trimmed envelope: a
    /// budget-trimmed batch reports `budget_limited`, `route` collapses to
    /// `batch`, and `first_call` is a session fact rather than a constant.
    #[test]
    fn telemetry_snapshots_pretrim_inputs_and_session_first_call() {
        let root = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success());
        // Keep metadata independent of the checkout path, but force body trimming.
        let source = format!(
            "fn detect_file_type() {{\n{}\n}}\n",
            "    let _value = 1;\n".repeat(300)
        );
        std::fs::write(root.path().join("fixture.rs"), source).unwrap();
        let (cache, session, bloom) = components();
        let (telemetry, sink) = telemetry();
        let args = json!({
            "cwd": root.path(),
            "queries": [{"query": "detect_file_type"}, {"query": "detect_file_type"}],
            "budget": 500,
        });
        let mut output = String::new();
        for _ in 0..2 {
            output = tool_search_v2(
                &args,
                &cache,
                &session,
                &bloom,
                &telemetry,
                "test-client",
                "test-worktree",
            )
            .expect("budget fits the required metadata");
        }
        let emitted: Value = serde_json::from_str(&output).expect("valid json response");
        let trimmed = emitted["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["budget_limited"] == true);
        assert!(trimmed, "budget must have forced a trim: {output}");

        let records: Vec<Value> = std::fs::read_to_string(sink.path().join("current.jsonl"))
            .expect("telemetry file written")
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid record"))
            .collect();
        assert_eq!(records.len(), 2);
        for record in &records {
            assert_eq!(record["outcome"], "ok");
            assert_eq!(record["error_class"], Value::Null);
            assert_eq!(record["version"], crate::telemetry::SCHEMA_VERSION);
        }
        assert_eq!(records[0]["first_call"], true);
        assert_eq!(records[1]["first_call"], false);
        assert_eq!(records[0]["route"], "batch");
        assert_eq!(records[0]["routes_tried"], json!(["symbol", "symbol"]));
        assert_eq!(records[0]["budget_limited"], true);
    }

    #[test]
    fn glob_scoped_symbol_with_defs_in_other_files_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("render")).unwrap();
        // More definitions than a bare symbol scan retains (cap of 10).
        for name in (0..30).map(|i| format!("r{i:02}")) {
            std::fs::write(
                tmp.path().join(format!("render/{name}.go")),
                "package render\n\nfunc (r R) Render(w int) error {\n\treturn nil\n}\n",
            )
            .unwrap();
        }
        std::fs::write(
            tmp.path().join("context.go"),
            "package gin\n\nfunc (c *Context) Render(code int) {\n}\n",
        )
        .unwrap();
        let result = call(&json!({
            "cwd": tmp.path(),
            "queries": [{"query": "Render", "glob": "context.go"}]
        }))
        .expect("glob-scoped unique definition must resolve");
        assert_eq!(result["results"][0]["resolved_as"], "symbol");
        assert_eq!(result["results"][0]["target"]["path"], "context.go");
    }

    #[test]
    fn one_failing_entry_does_not_abort_the_batch() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn root() {}\n").unwrap();
        std::fs::write(tmp.path().join("invalid_utf8.rs"), [0xff, 0xfe]).unwrap();
        let result = call(&json!({
            "cwd": tmp.path(),
            "queries": [{"query": "invalid_utf8.rs"}, {"query": "root"}]
        }))
        .expect("a failing entry must not fail the batch");
        assert_eq!(result["results"][0]["status"], "error");
        assert!(result["results"][0]["error"].as_str().is_some());
        assert_eq!(result["results"][1]["resolved_as"], "symbol");
    }

    #[test]
    fn structural_execution_failure_returns_an_entry_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut structural = crate::search::StructuralPatterns::default();
        let pattern = "structural_witness_unique($A)";
        structural.prepare("python", pattern).unwrap();

        let (result, route, counts, failure) = execute_structural_entry(
            &structural,
            "python",
            pattern,
            tmp.path(),
            Some("["),
            &OutlineCache::new(),
        );

        assert_eq!(route, "error");
        assert_eq!(result["status"], "error");
        assert_eq!(result["completeness"], "partial");
        assert!(result["error"].as_str().unwrap().contains("invalid glob"));
        assert!(counts.is_none());
        assert!(failure.is_some());
    }

    #[test]
    fn invalid_structural_pattern_fails_only_its_entry() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "pub fn alive() {}\n\nfn caller() {\n    alive();\n}\n",
        )
        .unwrap();
        let response = call(&json!({"cwd": tmp.path(), "queries": [
            {"query": "alive"},
            {"pattern": "fn broken( {", "language": "rust"},
            {"pattern": "alive()", "language": "rust"},
        ]}))
        .expect("one bad pattern must not abort the batch");
        let results = response["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["resolved_as"], "symbol", "{}", results[0]);
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[1]["status"], "error");
        assert_eq!(results[1]["query"], "fn broken( {");
        assert!(results[1]["error"]
            .as_str()
            .unwrap()
            .contains("invalid structural pattern"));
        assert_eq!(results[2]["resolved_as"], "structural", "{}", results[2]);
        assert_eq!(results[2]["total_matches"], 1);
    }

    #[test]
    fn tiny_budget_returns_limited_results_instead_of_failing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn root() {}\n").unwrap();
        let result = call(&json!({
            "cwd": tmp.path(),
            "queries": [{"query": "root"}],
            "budget": 1
        }))
        .expect("a tiny budget must degrade, not fail");
        assert_eq!(result["results"][0]["budget_limited"], true);
        assert_eq!(result["results"][0]["query"], "root");
    }

    #[test]
    fn top_level_glob_filters_every_query_without_its_own_glob() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "// zebra_token\n").unwrap();
        std::fs::write(tmp.path().join("b.go"), "// zebra_token\n").unwrap();
        let result = call(&json!({
            "cwd": tmp.path(),
            "glob": "*.go",
            "queries": [{"query": "zebra_token"}]
        }))
        .expect("top-level glob accepted")
        .to_string();
        assert!(result.contains("b.go"), "{result}");
        assert!(!result.contains("a.rs"), "{result}");
    }

    #[test]
    fn per_query_glob_overrides_the_top_level_glob() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "// zebra_token\n").unwrap();
        std::fs::write(tmp.path().join("b.go"), "// zebra_token\n").unwrap();
        let result = call(&json!({
            "cwd": tmp.path(),
            "glob": "*.go",
            "queries": [{"query": "zebra_token", "glob": "*.rs"}]
        }))
        .expect("per-query glob accepted")
        .to_string();
        assert!(result.contains("a.rs"), "{result}");
        assert!(!result.contains("b.go"), "{result}");
    }

    // ---- press attack: request-cuts adversarial ----

    fn tokened_root_file(total: usize) -> String {
        (1..=total)
            .map(|n| {
                if n == 10 {
                    format!("fn root() {{}} // tok_{n} pad")
                } else {
                    format!("// tok_{n} padding padding padding padding")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn search_with(h: &Harness, args: &Value) -> Result<Value, String> {
        let out = tool_search_v2(
            args,
            &h.cache,
            &h.session,
            &h.bloom,
            &h.telemetry,
            "test-client",
            "test-worktree",
        )?;
        Ok(serde_json::from_str(&out).expect("response must be valid JSON"))
    }

    fn seen_lines_of(h: &Harness, path: &Path) -> Vec<u32> {
        let head = h.session.snapshots().head_tag(path);
        match head {
            None => Vec::new(),
            Some(tag) => h
                .session
                .snapshots()
                .by_tag(path, tag)
                .map_or_default(|s| s.seen_lines.into_iter().collect()),
        }
    }

    #[test]
    fn batch_with_a_failing_entry_records_seen_lines_only_for_the_successful_entry() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), tokened_root_file(30)).unwrap();
        let bad = tmp.path().join("invalid_utf8.rs");
        std::fs::write(&bad, [0xff, 0xfe, 0xfd]).unwrap();
        let h = Harness::new();
        let result = search_with(
            &h,
            &json!({"cwd": tmp.path(), "queries": [{"query": "invalid_utf8.rs"}, {"query": "root"}]}),
        )
        .expect("batch with one good entry succeeds");
        let solo = search_with(
            &Harness::new(),
            &json!({"cwd": tmp.path(), "queries": [{"query": "root"}]}),
        )
        .unwrap();
        assert_eq!(
            result["results"][1]["completeness"], solo["results"][0]["completeness"],
            "a sibling failure must not change the successful entry: {result} vs {solo}"
        );
        assert_eq!(result["results"][0]["status"], "error");
        assert_ne!(result["results"][1]["status"], "error", "{result}");
        assert!(result["results"][0]
            .get("preview")
            .is_none_or(serde_json::Value::is_null));
        assert!(
            seen_lines_of(&h, &bad).is_empty(),
            "failed entry must record nothing"
        );
        let preview = format!(
            "{}{}",
            result["results"][1]["preview"].as_str().unwrap_or(""),
            result["results"][1]["core"].as_str().unwrap_or("")
        );
        let a = tmp.path().join("a.rs");
        let seen = seen_lines_of(&h, &a);
        assert!(!seen.is_empty(), "{preview}");
        for n in seen {
            assert!(
                preview.contains(&format!("tok_{n} ")),
                "line {n} seen, not printed: {preview}"
            );
        }
    }

    #[test]
    fn batch_where_every_entry_fails_still_returns_the_route_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("invalid_utf8.rs"), [0xff, 0xfe]).unwrap();
        let h = Harness::new();
        let error = search_with(
            &h,
            &json!({"cwd": tmp.path(), "queries": [{"query": "invalid_utf8.rs"}, {"query": "invalid_utf8.rs"}]}),
        )
        .expect_err("all entries failed");
        assert!(error.contains("UTF-8"), "{error}");
    }

    #[test]
    fn tiny_budgets_return_valid_json_and_record_only_returned_lines() {
        for budget in [1u64, 2, 5, 10, 25, 50, 100, 200, 400] {
            let tmp = tempfile::tempdir().unwrap();
            let a = tmp.path().join("a.rs");
            std::fs::write(&a, tokened_root_file(30)).unwrap();
            let h = Harness::new();
            let result = search_with(
                &h,
                &json!({"cwd": tmp.path(), "queries": [{"query": "root"}], "budget": budget}),
            )
            .unwrap_or_else(|e| panic!("budget {budget} must not fail: {e}"));
            let preview = format!(
                "{}{}",
                result["results"][0]["preview"].as_str().unwrap_or(""),
                result["results"][0]["core"].as_str().unwrap_or("")
            );
            let tagged =
                preview.contains("a.rs#") || result["results"][0]["target"].get("tag").is_some();
            let seen = seen_lines_of(&h, &a);
            if !tagged {
                assert!(
                    seen.is_empty(),
                    "budget {budget}: seen {seen:?} but no tagged header: {preview}"
                );
            }
            for n in seen {
                assert!(
                    preview.contains(&format!("tok_{n} ")),
                    "budget {budget}: line {n} seen but not returned: {preview}"
                );
            }
        }
    }

    #[test]
    fn budget_one_flags_budget_limited_on_every_result_of_a_batch() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), tokened_root_file(30)).unwrap();
        let h = Harness::new();
        let result = search_with(
            &h,
            &json!({"cwd": tmp.path(), "queries": [{"query": "root"}, {"query": "tok_3"}], "budget": 1}),
        )
        .expect("degrades");
        for r in result["results"].as_array().unwrap() {
            assert_eq!(r["budget_limited"], true, "{r}");
        }
    }

    #[test]
    fn extra_top_level_keys_keep_the_generic_message() {
        let tmp = tempfile::tempdir().unwrap();
        let h = Harness::new();
        let error = search_with(
            &h,
            &json!({"cwd": tmp.path(), "queries": [{"query": "root"}], "scope": "src"}),
        )
        .expect_err("unknown key rejected");
        assert!(
            error.contains("search accepts only queries, cwd, and budget"),
            "{error}"
        );
    }

    #[test]
    fn top_level_non_string_glob_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let h = Harness::new();
        let error = search_with(
            &h,
            &json!({"cwd": tmp.path(), "queries": [{"query": "root"}], "glob": null}),
        )
        .expect_err("non-string top-level glob rejected");
        assert!(error.contains("glob must be a string"), "{error}");
    }
}
