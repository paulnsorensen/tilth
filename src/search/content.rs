use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::file_metadata;
use crate::error::TilthError;
use crate::search::rank;
use crate::types::{ContentScan, FacetTotals, Match, SearchResult};
use encoding_rs_io::DecodeReaderBytesBuilder;
use regex_automata::{meta::Regex, util::syntax, Input};

const MAX_MATCHES: usize = 10;
const FULL_MAX_MATCHES: usize = 100;
const EARLY_QUIT_FACTOR: usize = 3;
/// Response tokens one content hit costs on average; sizes the hit cap from a budget.
const TOKENS_PER_HIT: u64 = 400;

pub(super) const MAX_LINE_BYTES: usize = 500_000;
pub(super) const WINDOW_CHARS: usize = 400;
const MAX_TRUNCATED_LOCATIONS: usize = 3;
// One complete scalar after the scan boundary preserves regex assertions.
const LOOK_AHEAD_BYTES: usize = 4;

/// Content hits to keep for a response budget in tokens: the fixed floor for
/// small budgets, growing with the budget up to the full-search ceiling.
#[must_use]
pub fn match_cap_for_budget(budget: u64) -> usize {
    let cap = usize::try_from(budget / TOKENS_PER_HIT).unwrap_or(FULL_MAX_MATCHES);
    cap.clamp(MAX_MATCHES, FULL_MAX_MATCHES)
}

/// Keep `cap` ranked matches, taking the best match of each distinct file
/// before a second match of any file, so one noisy file cannot hide the rest.
/// Survivors keep their rank order.
fn cap_with_file_coverage(ranked: Vec<Match>, cap: usize) -> Vec<Match> {
    if ranked.len() <= cap {
        return ranked;
    }
    let mut picked = vec![false; ranked.len()];
    let mut files = std::collections::HashSet::new();
    let mut count = 0;
    for (index, m) in ranked.iter().enumerate() {
        if count == cap {
            break;
        }
        if files.insert(m.path.as_path()) {
            picked[index] = true;
            count += 1;
        }
    }
    for flag in &mut picked {
        if count == cap {
            break;
        }
        if !*flag {
            *flag = true;
            count += 1;
        }
    }
    let mut kept = Vec::with_capacity(cap);
    for (m, flag) in ranked.into_iter().zip(picked) {
        if flag {
            kept.push(m);
        }
    }
    kept
}

/// Bounded line search. Literal by default, regex if `is_regex`.
/// Returns the result plus, when a regex pattern failed to compile and was
/// retried as an escaped literal, the parse-failure reason (`None` on the
/// literal path, which is unaffected).
pub fn search(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    full: bool,
) -> Result<(SearchResult, Option<String>), TilthError> {
    let max_matches = if full { FULL_MAX_MATCHES } else { MAX_MATCHES };
    search_capped(pattern, scope, is_regex, context, glob, max_matches)
}

/// Like `search`, keeping at most `max_matches` hits.
pub fn search_capped(
    pattern: &str,
    scope: &Path,
    is_regex: bool,
    context: Option<&Path>,
    glob: Option<&str>,
    max_matches: usize,
) -> Result<(SearchResult, Option<String>), TilthError> {
    let early_quit = max_matches.saturating_mul(EARLY_QUIT_FACTOR);
    let invalid_query = |reason: String| TilthError::InvalidQuery {
        query: pattern.to_string(),
        reason,
    };
    let compile = |pattern: &str| {
        Regex::builder()
            .syntax(syntax::Config::new().utf8(false).nest_limit(250))
            .configure(
                Regex::config()
                    .utf8_empty(false)
                    .nfa_size_limit(Some(100 * (1 << 20))),
            )
            .build(pattern)
            .map_err(|e| e.to_string())
    };
    let (matcher, fallback_reason) = if is_regex {
        match compile(pattern) {
            Ok(m) => (m, None),
            Err(reason) => {
                let literal = compile(&regex_syntax::escape(pattern)).map_err(|e| {
                    invalid_query(format!("{reason}; escaped-literal retry also failed: {e}"))
                })?;
                (literal, Some(reason))
            }
        }
    } else {
        let m = compile(&regex_syntax::escape(pattern)).map_err(invalid_query)?;
        (m, None)
    };

    let files_unreadable = AtomicUsize::new(0);
    let secret_hidden = AtomicUsize::new(0);
    let total_found = AtomicUsize::new(0);
    let coverage = Mutex::new(ContentScan::default());
    let sort = |matches: &mut [Match]| rank::sort(matches, pattern, scope, context);

    // Keeping up to the early-quit threshold per file preserves the walk's
    // sorted batch cutoff. Tally hits separately so the reported count stays exact.
    let mut all_matches = super::ordered_walk::walk_ordered(scope, glob, early_quit, |entry| {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            return Vec::new();
        }
        let path = entry.path();
        let secret = super::path_is_secret_file(path);
        let mut file = FileScan::default();
        if scan_file(path, &matcher, secret, early_quit.max(1), &sort, &mut file).is_err() {
            files_unreadable.fetch_add(1, Ordering::Relaxed);
        }
        {
            let mut scan = coverage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            scan.files_matched_glob += 1;
            scan.files_searched += usize::from(file.searched);
            if let Some(line) = file.first_truncated.filter(|_| !secret) {
                scan.files_truncated += 1;
                scan.first_truncated_lines.push((path.to_path_buf(), line));
                scan.first_truncated_lines.sort_unstable();
                scan.first_truncated_lines.truncate(MAX_TRUNCATED_LOCATIONS);
            }
        }
        if secret {
            secret_hidden.fetch_add(file.hits, Ordering::Relaxed);
        } else {
            total_found.fetch_add(file.hits, Ordering::Relaxed);
        }
        file.matches
    })?;

    let total = total_found.load(Ordering::Relaxed);

    sort(&mut all_matches);
    let all_matches = cap_with_file_coverage(all_matches, max_matches);

    Ok((
        SearchResult {
            query: pattern.to_string(),
            scope: scope.to_path_buf(),
            matches: all_matches,
            total_found: total,
            definitions: 0,
            usages: total,
            files_unreadable: files_unreadable.load(Ordering::Relaxed),
            facet_totals: FacetTotals::default(),
            secret_hidden: secret_hidden.load(Ordering::Relaxed),
            content_scan: Some(
                coverage
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ),
        },
        fallback_reason,
    ))
}

#[derive(Default)]
struct FileScan {
    searched: bool,
    first_truncated: Option<u64>,
    hits: usize,
    matches: Vec<Match>,
}

fn scan_file(
    path: &Path,
    matcher: &Regex,
    secret: bool,
    cap: usize,
    sort: &impl Fn(&mut [Match]),
    result: &mut FileScan,
) -> io::Result<()> {
    let mut decoded = DecodeReaderBytesBuilder::new()
        .strip_bom(true)
        .build(File::open(path)?);
    let mut prefix = Vec::new();
    decoded.by_ref().take(512).read_to_end(&mut prefix)?;
    if crate::lang::detection::is_binary(&prefix) {
        return Ok(());
    }
    result.searched = true;
    let mut reader = BufReader::new(Cursor::new(prefix).chain(decoded));
    let (file_lines, mtime) = file_metadata(path);
    let mut buf = Vec::new();
    let mut line = 0u64;
    loop {
        buf.clear();
        if reader
            .by_ref()
            .take((MAX_LINE_BYTES + LOOK_AHEAD_BYTES) as u64)
            .read_until(b'\n', &mut buf)?
            == 0
        {
            break;
        }
        line += 1;
        let ended = buf.last() == Some(&b'\n');
        if ended {
            buf.pop();
        }
        let limit = buf.len().min(MAX_LINE_BYTES);
        let truncated = buf.len() > limit;
        if truncated {
            result.first_truncated.get_or_insert(line);
        }
        // A search span keeps end-of-line and word-boundary assertions tied to
        // the real input, not to the artificial end of the scanned prefix.
        if let Some(hit) = matcher.find(Input::new(&buf).span(0..limit)) {
            let source = match std::str::from_utf8(&buf[..limit]) {
                Ok(source) => source,
                // The bound can cut a UTF-8 scalar after its first byte.
                Err(e) if truncated && e.error_len().is_none() => {
                    std::str::from_utf8(&buf[..e.valid_up_to()]).map_err(io::Error::other)?
                }
                Err(e) => return Err(io::Error::other(e)),
            };
            result.hits += 1;
            if !secret {
                result.matches.push(Match {
                    path: path.to_path_buf(),
                    line: line as u32,
                    text: match_window(source, hit.range(), truncated),
                    is_definition: false,
                    exact: false,
                    file_lines,
                    mtime,
                    def_range: None,
                    def_byte_range: None,
                    def_name: None,
                    def_weight: 0,
                    impl_target: None,
                });
                if result.matches.len() == cap.saturating_mul(2) {
                    sort(&mut result.matches);
                    result.matches.truncate(cap);
                }
            }
        }
        if truncated && !ended {
            // Discard the tail without allocating it or inventing a new line.
            reader.skip_until(b'\n')?;
        }
    }
    if result.matches.len() > cap {
        sort(&mut result.matches);
        result.matches.truncate(cap);
    }
    Ok(())
}

fn match_window(line: &str, hit: Range<usize>, truncated: bool) -> String {
    let source = line.trim_end();
    let too_wide = line
        .strip_suffix('\r')
        .unwrap_or(line)
        .chars()
        .nth(WINDOW_CHARS)
        .is_some();
    if !truncated && !too_wide {
        return source.to_string();
    }
    let start = source.floor_char_boundary(hit.start.min(source.len()));
    let end = source.ceil_char_boundary(hit.end.min(source.len()));
    let spare = WINDOW_CHARS - source[start..end].chars().take(WINDOW_CHARS).count();
    let right = source[end..].chars().take(spare / 2).count();
    let start = source[..start]
        .char_indices()
        .rev()
        .take(spare - right)
        .last()
        .map_or(start, |(i, _)| i);
    let end = source[start..]
        .char_indices()
        .nth(WINDOW_CHARS)
        .map_or(source.len(), |(i, _)| start + i);
    let left_ellipsis = if start > 0 { "…" } else { "" };
    let right_ellipsis =
        if end < source.len() || truncated || (too_wide && source.len() < line.len()) {
            "…"
        } else {
            ""
        };
    format!("{left_ellipsis}{}{right_ellipsis}", &source[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn hit(path: &str, line: u32) -> Match {
        Match {
            path: PathBuf::from(path),
            line,
            text: String::new(),
            is_definition: false,
            exact: false,
            file_lines: 0,
            mtime: std::time::SystemTime::UNIX_EPOCH,
            def_range: None,
            def_byte_range: None,
            def_name: None,
            def_weight: 0,
            impl_target: None,
        }
    }

    #[test]
    fn bounded_search_finds_large_logs_and_both_kinds_of_minified_files() {
        let dir = tempfile::tempdir().unwrap();
        let tail = "ordinary log line\n".repeat(32_000);
        std::fs::write(
            dir.path().join("service.log"),
            format!("header\nrelease marker 42\n{tail}"),
        )
        .unwrap();
        let js = format!(
            "const pad = '{}';const marker = 'release marker 42';",
            "é".repeat(60_000)
        );
        for name in ["app.min.js", "bundle.js"] {
            std::fs::write(dir.path().join(name), &js).unwrap();
        }
        for (query, regex) in [("release marker 42", false), (r"release marker \d+", true)] {
            let (result, _) = search(query, dir.path(), regex, None, None, false).unwrap();
            let mut locations: Vec<_> = result
                .matches
                .iter()
                .map(|m| {
                    assert!(m.text.contains("release marker 42"));
                    assert!(m.text.len() < 1_600, "the preview must be a window");
                    (m.path.file_name().unwrap().to_str().unwrap(), m.line)
                })
                .collect();
            locations.sort_unstable();
            assert_eq!(result.total_found, 3, "{query}");
            assert_eq!(
                locations,
                [("app.min.js", 1), ("bundle.js", 1), ("service.log", 2)]
            );
        }
    }

    #[test]
    fn bounded_search_preserves_line_numbers_and_does_not_invent_a_regex_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let source = format!("{}edge_words\nsecond line\r\n", "x".repeat(499_996));
        std::fs::write(dir.path().join("long.txt"), source).unwrap();
        let (result, _) =
            search(r"edge$|^second line", dir.path(), true, None, None, false).unwrap();
        let hits: Vec<_> = result
            .matches
            .iter()
            .map(|m| (m.line, m.text.as_str()))
            .collect();
        assert_eq!(hits, [(2, "second line")]);
    }

    #[test]
    fn bounded_search_matches_at_exact_limit_but_not_across_it() {
        let dir = tempfile::tempdir().unwrap();
        // The first line ends at the bound. The second has a multi-byte word
        // character past it. The third cuts the bound inside a UTF-8 scalar.
        let pad = "x".repeat(MAX_LINE_BYTES - 4);
        let source = format!("{pad}edge\n{pad}edgeé\n{pad}tag💬\nafter");
        std::fs::write(dir.path().join("limits.txt"), source).unwrap();
        let (result, _) = search(r"edge\b|tag|after", dir.path(), true, None, None, false).unwrap();
        let mut hits: Vec<_> = result.matches.iter().map(|m| m.line).collect();
        hits.sort_unstable();
        assert_eq!(hits, [1, 3, 4]);
        assert_eq!(result.files_unreadable, 0);
        assert_eq!(
            result.content_scan.unwrap().first_truncated_lines,
            [(dir.path().join("limits.txt"), 2)]
        );
        let (result, _) = search(r"edge\n.*tag", dir.path(), true, None, None, false).unwrap();
        assert_eq!(result.total_found, 0);
    }

    #[test]
    fn bounded_search_keeps_hit_counts_when_candidates_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("many.txt"),
            "release marker\n".repeat(40_000),
        )
        .unwrap();
        let (result, _) = search("release marker", dir.path(), false, None, None, false).unwrap();
        assert_eq!(result.total_found, 40_000);
        assert_eq!(result.matches.len(), MAX_MATCHES);
        assert_eq!(result.matches[0].line, 1);
        assert!(!result.has_unsearched_line_tails());
    }

    #[test]
    fn bounded_search_keeps_bom_text_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let utf16: Vec<u8> = [0xFEFF]
            .into_iter()
            .chain("first\r\nrelease marker\r\n".encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        std::fs::write(dir.path().join("utf16.txt"), utf16).unwrap();
        let (result, _) = search("release marker", dir.path(), false, None, None, false).unwrap();
        assert_eq!(result.total_found, 1);
        assert_eq!(result.matches[0].line, 2);
        assert_eq!(result.matches[0].text, "release marker");
    }

    #[test]
    fn cap_grows_with_budget_between_the_floor_and_ceiling() {
        assert_eq!(match_cap_for_budget(1), MAX_MATCHES);
        assert_eq!(match_cap_for_budget(8_000), 20);
        assert_eq!(match_cap_for_budget(24_000), 60);
        assert_eq!(match_cap_for_budget(10_000_000), FULL_MAX_MATCHES);
    }

    #[test]
    fn cap_covers_distinct_files_before_repeating_one() {
        let mut ranked: Vec<Match> = (1..=6).map(|line| hit("noisy.rs", line)).collect();
        ranked.push(hit("b.rs", 1));
        ranked.push(hit("c.rs", 1));
        let kept = cap_with_file_coverage(ranked, 4);
        let labels: Vec<(String, u32)> = kept
            .iter()
            .map(|m| (m.path.to_string_lossy().into_owned(), m.line))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("noisy.rs".to_string(), 1),
                ("noisy.rs".to_string(), 2),
                ("b.rs".to_string(), 1),
                ("c.rs".to_string(), 1),
            ]
        );
    }
}
