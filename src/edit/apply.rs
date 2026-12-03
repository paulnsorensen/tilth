//! Apply parsed [`Op`]s to file text.
//!
//! Ported from oh-my-pi `packages/hashline/src/apply.ts`, but the ~1300 lines of
//! that file are line-by-line boundary-repair heuristics that exist only because
//! the reference model decomposes every edit into single-line inserts+deletes
//! and must then reconcile indentation/brace drift. tilth's [`Op`] model carries
//! whole ranges and cursors, so a splice is exact — none of the boundary-repair
//! machinery (and none of its JSX-specific pieces) is needed. What is kept:
//! overlap rejection, bounds checking, and deferred-block lowering.

#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use super::block::{outline_for, resolve_block_in};
use super::parser::{BlockMode, Cursor, Op};
use super::rewrite::rewrite_spans;

/// File-level operation surfaced separately from the text edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOp {
    Create(String),
    Remove,
    Move(String),
}

impl FileOp {
    /// Extract the file-level op (`CREATE`/`REM`/`MV`) from `ops`, enforcing
    /// at most one file op per section. `CREATE` and `REM` cannot combine with
    /// content edits; `MV` may carry content edits for the destination.
    pub fn from_ops(ops: &[Op]) -> Result<Option<FileOp>, ApplyError> {
        let mut file_op: Option<FileOp> = None;
        let mut has_content = false;
        for op in ops {
            match op {
                Op::Create { content } => {
                    if file_op.is_some() {
                        return Err(ApplyError::FileOpConflict);
                    }
                    file_op = Some(FileOp::Create(content.clone()));
                }
                Op::Rem => {
                    if file_op.is_some() {
                        return Err(ApplyError::FileOpConflict);
                    }
                    file_op = Some(FileOp::Remove);
                }
                Op::Mv { dest } => {
                    if file_op.is_some() {
                        return Err(ApplyError::FileOpConflict);
                    }
                    file_op = Some(FileOp::Move(dest.clone()));
                }
                _ => has_content = true,
            }
        }
        // CREATE and REM operate on the whole file; neither combines with content edits.
        if matches!(file_op, Some(FileOp::Create(_) | FileOp::Remove)) && has_content {
            return Err(ApplyError::FileOpConflict);
        }
        Ok(file_op)
    }
}
/// Result of applying ops to a text body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    /// Post-edit text.
    pub text: String,
    /// First 1-based line that changed, or `None` for a no-op.
    pub first_changed_line: Option<usize>,
    /// A file-level op (`CREATE`/`REM`/`MV`), if present.
    pub file_op: Option<FileOp>,
    /// True when at least one `replace_text` op resolved only through the
    /// whitespace-normalized fallback (exact match failed). The write surface
    /// notes this on the section status line so the model knows its `old` did
    /// not match byte-for-byte.
    pub normalized_swap: bool,
    /// The new-text lines this apply wrote, from the splices themselves.
    pub written: Written,
}

/// Where an apply wrote in the new text (1-based, sorted, deduplicated).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Written {
    /// Lines that hold an op's payload: the only lines the caller authored.
    pub authored: Vec<u32>,
    /// The line now at each point where an op removed lines and wrote none.
    pub deleted_at: Vec<u32>,
}

/// Why an apply failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// Two ranged ops touch overlapping lines.
    #[error("overlapping edit ranges: lines {}-{} and {}-{}; line numbers refer to the version you read, so merge them into one op or make the ranges disjoint", a.0, a.1, b.0, b.1)]
    Overlap { a: (u32, u32), b: (u32, u32) },
    /// A line anchor is outside `1..=total`.
    #[error("line {line} out of bounds (file has {total} lines)")]
    OutOfBounds { line: u32, total: usize },
    /// A block anchor could not be resolved to a span.
    #[error("could not resolve block anchor: {0}")]
    BlockUnresolved(String),
    /// A file op (`create_file`/`delete_file`) combined with content ops, or
    /// more than one file op. The message names the JSON op names.
    #[error(
        "a section takes at most one create_file, delete_file, or move_file op, and create_file or delete_file takes no other op; keep one file op in this section and send the other ops in a later call"
    )]
    FileOpConflict,
    /// The requested text did not occur in the source.
    #[error("text to replace was not found; re-read the file and retry (preview: {preview})")]
    TextUnmatched { preview: String },
    /// The requested text occurred more than once in the source. `count` is a
    /// lower bound — the search stops once ambiguity is established.
    #[error("text to replace matched at least {count} times; add neighboring lines to old so it matches once, or pass all:true to replace every match")]
    TextAmbiguous { count: usize },
    /// `old` was empty; a match-once anchor cannot be empty.
    #[error("replace_text \"old\" must not be empty")]
    TextOldEmpty,
    /// `all`/`count` found occurrences that overlap each other, so the
    /// replacement set is not well defined.
    #[error("text to replace overlaps itself at byte {at}; add context so occurrences do not overlap (preview: {preview})")]
    TextSelfOverlap { at: usize, preview: String },
    /// `count` did not equal the number of occurrences found.
    #[error(
        "replace_text expected {expected} matches of \"old\" but found {found}; no change written"
    )]
    TextCountMismatch { expected: usize, found: usize },
    /// The file's language has no structural grammar, or the file did not parse.
    #[error("rewrite needs a language with a structural grammar; cannot rewrite {path}")]
    RewriteLanguage { path: String },
    /// The `rewrite` pattern did not compile.
    #[error("rewrite pattern is invalid: {message}")]
    RewritePattern { message: String },
    /// The `rewrite` pattern matched nothing.
    #[error("rewrite pattern \"{pattern}\" matched nothing")]
    RewriteUnmatched { pattern: String },
    /// `count` did not equal the number of `rewrite` matches.
    #[error(
        "rewrite expected {expected} matches of pattern \"{pattern}\" but found {found}; no change written"
    )]
    RewriteCountMismatch {
        pattern: String,
        expected: usize,
        found: usize,
    },
    #[error("rewrite replacement output exceeds 16 MiB; no change written")]
    RewriteOutputTooLarge,
}

impl ApplyError {
    /// Whether this describes a `replace_text` anchor that did not resolve, as
    /// opposed to a structural lowering failure. Lives with the variants so a
    /// new text-anchor error cannot silently fall through a consumer's match.
    pub(crate) fn is_text_match_failure(&self) -> bool {
        matches!(
            self,
            ApplyError::TextUnmatched { .. }
                | ApplyError::TextAmbiguous { .. }
                | ApplyError::TextOldEmpty
                | ApplyError::TextSelfOverlap { .. }
                | ApplyError::TextCountMismatch { .. }
                | ApplyError::RewriteLanguage { .. }
                | ApplyError::RewritePattern { .. }
                | ApplyError::RewriteUnmatched { .. }
                | ApplyError::RewriteCountMismatch { .. }
                | ApplyError::RewriteOutputTooLarge
        )
    }
}

/// A lowered, concrete line op — no blocks, no file ops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineOp {
    Swap {
        start: u32,
        end: u32,
        payload: Vec<String>,
    },
    Del {
        start: u32,
        end: u32,
    },
    Ins {
        cursor: Cursor,
        payload: Vec<String>,
    },
}

/// The first 80 chars of a caller-supplied `old`, quoted back in not-found errors.
fn preview_of(old: &str) -> String {
    old.chars().take(80).collect()
}

/// Resolve a unique literal text occurrence's byte span in `text`, counting
/// possibly-overlapping occurrences so a self-overlapping needle (e.g.
/// `old:"---"` in `"----"`) is reported as ambiguous rather than unique.
///
/// Stops at the second occurrence. The guard only needs "more than one", and
/// `old` is caller-supplied and bounded only by the snapshot cap: counting
/// every occurrence costs O(n·m), which measured 187s for a 200KB `old`
/// against a 400KB file — enough to wedge the single-threaded server.
fn find_text_span(text: &str, old: &str) -> Result<(usize, usize), ApplyError> {
    let Some(lead) = old.chars().next() else {
        return Err(ApplyError::TextOldEmpty);
    };
    let Some(start) = text.find(old) else {
        return Err(ApplyError::TextUnmatched {
            preview: preview_of(old),
        });
    };
    // `old` occupies `start`, so `lead`'s width lands on the next char boundary
    // — the earliest a second, possibly overlapping, occurrence could begin.
    let next = start + lead.len_utf8();
    if next <= text.len() && text[next..].contains(old) {
        return Err(ApplyError::TextAmbiguous { count: 2 });
    }
    Ok((start, start + old.len()))
}

/// Resolve every exact occurrence of `old` for `all`/`count` replacement.
/// Byte-exact only: the whitespace-normalized fallback never applies. Zero
/// occurrences are [`ApplyError::TextUnmatched`]; occurrences that overlap each
/// other are [`ApplyError::TextSelfOverlap`]; a `count` that differs from the
/// number found is [`ApplyError::TextCountMismatch`].
pub(super) fn find_all_text_spans(
    text: &str,
    old: &str,
    count: Option<usize>,
) -> Result<Vec<(usize, usize)>, ApplyError> {
    let Some(lead) = old.chars().next() else {
        return Err(ApplyError::TextOldEmpty);
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    while let Some(rel) = text[from..].find(old) {
        let start = from + rel;
        if let Some(&(_, prev_end)) = spans.last() {
            if start < prev_end {
                return Err(ApplyError::TextSelfOverlap {
                    at: start,
                    preview: preview_of(old),
                });
            }
        }
        spans.push((start, start + old.len()));
        // Step one char past the start so overlapping occurrences are seen.
        from = start + lead.len_utf8();
    }
    if spans.is_empty() {
        return Err(ApplyError::TextUnmatched {
            preview: preview_of(old),
        });
    }
    if let Some(expected) = count {
        if spans.len() != expected {
            return Err(ApplyError::TextCountMismatch {
                expected,
                found: spans.len(),
            });
        }
    }
    Ok(spans)
}

/// Resolve a `replace_text` span, exact first and whitespace-normalized second.
/// Returns `(start, end, normalized)` where `normalized` is true only when the
/// exact match failed and the collapse-whitespace fallback found a unique match.
/// The span is always into the ORIGINAL `text`, so `new` splices over the real
/// bytes regardless of how the match was found.
pub(super) fn match_text_span(text: &str, old: &str) -> Result<(usize, usize, bool), ApplyError> {
    match find_text_span(text, old) {
        Ok((s, e)) => Ok((s, e, false)),
        // An exact miss is the only failure the fallback may rescue. Ambiguity
        // (two exact matches) and an empty `old` keep their existing errors —
        // decision 5 leaves the not-unique and empty paths untouched.
        Err(ApplyError::TextUnmatched { .. }) => {
            let (s, e) = find_text_span_normalized(text, old)?;
            Ok((s, e, true))
        }
        Err(other) => Err(other),
    }
}

/// Collapse each maximal run of spaces/tabs in `s` to a single space, dropping
/// the run entirely when it is trailing (immediately followed by a newline or
/// end of string) since trailing whitespace never carries meaning. Newlines
/// and all other characters are preserved verbatim. Map-free: used only for
/// the needle (`old`), which the caller never needs to translate back.
fn normalize_ws(s: &str) -> String {
    let mut norm = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' || c == '\t' {
            while matches!(chars.peek(), Some(' ' | '\t')) {
                chars.next();
            }
            if !matches!(chars.peek(), Some('\n') | None) {
                norm.push(' ');
            }
        } else {
            norm.push(c);
        }
    }
    norm
}

/// Same collapsing rule as [`normalize_ws`], plus a map from every normalized
/// byte offset back to its originating byte offset in `s` (plus a trailing
/// sentinel = `s.len()`), needed to translate a match found in the normalized
/// haystack back to a real span in `text`.
fn normalize_ws_with_map(s: &str) -> (String, Vec<u32>) {
    let mut norm = String::with_capacity(s.len());
    let mut map: Vec<u32> = Vec::with_capacity(s.len() + 1);
    let mut chars = s.char_indices().peekable();
    while let Some((off, c)) = chars.next() {
        if c == ' ' || c == '\t' {
            while matches!(chars.peek(), Some((_, ' ' | '\t'))) {
                chars.next();
            }
            match chars.peek() {
                Some((_, '\n')) | None => {}
                _ => {
                    norm.push(' ');
                    map.push(off as u32);
                }
            }
        } else {
            let bytes = c.len_utf8();
            norm.push(c);
            for k in 0..bytes {
                map.push((off + k) as u32);
            }
        }
    }
    map.push(s.len() as u32);
    (norm, map)
}

/// The leading run of spaces/tabs in `line`.
fn leading_ws(line: &str) -> &str {
    let end = line
        .find(|c: char| c != ' ' && c != '\t')
        .unwrap_or(line.len());
    &line[..end]
}

/// A multi-line normalized match must still agree, line by line, on interior
/// indentation style: whitespace normalization equates a tab and four spaces,
/// which is correct for a single indent level but would silently accept an
/// `old` written in the wrong indentation style spanning several lines.
/// Single-line matches (nothing interior) and line-count mismatches (already
/// impossible once matched) pass through.
fn multiline_indentation_matches(original: &str, old: &str) -> bool {
    let orig_lines: Vec<&str> = original.split('\n').collect();
    let old_lines: Vec<&str> = old.split('\n').collect();
    if orig_lines.len() != old_lines.len() || orig_lines.len() < 2 {
        return true;
    }
    (1..orig_lines.len()).all(|i| leading_ws(orig_lines[i]) == leading_ws(old_lines[i]))
}

/// Whitespace-normalized fallback for a `replace_text` exact miss: collapse
/// runs of spaces/tabs and require exactly one match, counting
/// possibly-overlapping occurrences the same way [`find_text_span`] does so a
/// self-overlapping needle is reported as ambiguous rather than unique. Maps
/// the normalized match back to the original byte span, then rejects a
/// multi-line match whose interior indentation diverges from `old`'s. Zero →
/// [`ApplyError::TextUnmatched`]; two or more, or interior indentation
/// mismatch → [`ApplyError::TextAmbiguous`] / [`ApplyError::TextUnmatched`].
fn find_text_span_normalized(text: &str, old: &str) -> Result<(usize, usize), ApplyError> {
    let needle = normalize_ws(old);
    let needle = needle.trim_matches(' ');
    if needle.is_empty() {
        return Err(ApplyError::TextUnmatched {
            preview: preview_of(old),
        });
    }
    let (norm_text, map) = normalize_ws_with_map(text);
    let Some(at) = norm_text.find(needle) else {
        return Err(ApplyError::TextUnmatched {
            preview: preview_of(old),
        });
    };
    // Mirrors find_text_span's overlap probe: the earliest a second,
    // possibly-overlapping occurrence could begin is one lead-char-width past
    // this match's start.
    let lead = needle.chars().next().expect("checked non-empty above");
    let next = at + lead.len_utf8();
    if next <= norm_text.len() && norm_text[next..].contains(needle) {
        return Err(ApplyError::TextAmbiguous { count: 2 });
    }
    // `map` carries one entry per normalized byte plus the sentinel, so both
    // ends resolve to a real original offset.
    let start = map[at] as usize;
    let end = map[at + needle.len()] as usize;
    if !multiline_indentation_matches(&text[start..end], old) {
        return Err(ApplyError::TextUnmatched {
            preview: preview_of(old),
        });
    }
    Ok((start, end))
}

fn line_number(text: &str, byte_pos: usize) -> u32 {
    u32::try_from(memchr::memchr_iter(b'\n', &text.as_bytes()[..byte_pos]).count())
        .unwrap_or(u32::MAX)
        + 1
}

/// Reuse newline offsets when mapping many byte spans to source lines.
pub(super) struct NewlineIndex {
    offsets: Vec<usize>,
}

impl NewlineIndex {
    pub(super) fn new(text: &str) -> Self {
        Self {
            offsets: memchr::memchr_iter(b'\n', text.as_bytes()).collect(),
        }
    }

    fn line(&self, byte_pos: usize) -> u32 {
        u32::try_from(self.offsets.partition_point(|&at| at < byte_pos)).unwrap_or(u32::MAX - 1) + 1
    }

    /// Include the last byte before the exclusive end, not a phantom next line.
    pub(super) fn content_line_span(&self, start: usize, end: usize) -> (u32, u32) {
        (
            self.line(start),
            self.line(if end > start { end - 1 } else { start }),
        )
    }
}

fn line_separator(text: &str) -> &'static str {
    if text.contains("\r\n") && text.split("\r\n").all(|row| !row.contains('\n')) {
        "\r\n"
    } else {
        "\n"
    }
}

/// Render the covering lines of `edits` with each substitution applied.
///
/// `edits` must be non-empty and sorted ascending by start, with no overlapping
/// byte ranges — [`lower_text_swaps`] is the only producer and establishes all
/// three. The caller already knows the line span, so this returns only the
/// replacement lines rather than rescanning the prefix to recompute it.
fn render_swapped_lines(text: &str, edits: &[(usize, usize, &str)], strip_cr: bool) -> Vec<String> {
    let first_start = edits[0].0;
    let last_end = edits[edits.len() - 1].1;
    let line_start = text[..first_start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[last_end..]
        .find('\n')
        .map_or(text.len(), |i| last_end + i);
    let mut out = String::new();
    let mut cursor = line_start;
    for &(s, e, new) in edits {
        out.push_str(&text[cursor..s]);
        out.push_str(new);
        cursor = e;
    }
    out.push_str(&text[cursor..line_end]);
    out.split('\n')
        .map(|line| {
            if strip_cr {
                line.strip_suffix('\r').unwrap_or(line)
            } else {
                line
            }
            .to_string()
        })
        .collect()
}

/// Resolve a unique literal text occurrence to a whole-line replacement span.
///
/// Test-only: production lowers text swaps through [`lower_text_swaps`], which
/// also coalesces same-line swaps. This composes the same two primitives
/// ([`find_text_span`] then [`render_swapped_lines`]) for single-swap cases, and
/// is confined to `cfg(test)` so it cannot be mistaken for a second entry point.
#[cfg(test)]
fn resolve_text_swap(
    text: &str,
    old: &str,
    new: &str,
) -> Result<(u32, u32, Vec<String>), ApplyError> {
    let (start, end) = find_text_span(text, old)?;
    Ok((
        line_number(text, start),
        line_number(text, end),
        render_swapped_lines(text, &[(start, end, new)], line_separator(text) == "\r\n"),
    ))
}

/// Resolve every `Op::TextSwap` in `ops` against `text`, coalescing swaps whose
/// covering line spans overlap into a single [`LineOp::Swap`] so two substring
/// replacements on one line both apply instead of colliding in
/// [`reject_overlaps`]. Two swaps whose matched byte ranges genuinely overlap
/// still error. Returns one slot per op index in `ops`; `None` for
/// non-`TextSwap` ops and for ops merged into an earlier slot.
fn lower_text_swaps(
    path: &Path,
    text: &str,
    ops: &[Op],
) -> Result<(Vec<Vec<LineOp>>, bool), ApplyError> {
    struct Resolved<'a> {
        op_idx: usize,
        start: usize,
        end: usize,
        new: Cow<'a, str>,
        line_span: (u32, u32),
        multi: bool,
    }

    let newlines: Vec<usize> = memchr::memchr_iter(b'\n', text.as_bytes()).collect();
    let strip_cr = line_separator(text) == "\r\n";
    let line_at =
        |byte| u32::try_from(newlines.partition_point(|&at| at < byte)).unwrap_or(u32::MAX) + 1;
    let mut resolved: Vec<Resolved> = Vec::new();
    let mut normalized = false;
    for (op_idx, op) in ops.iter().enumerate() {
        let multi = matches!(op, Op::TextSwapAll { .. } | Op::Rewrite { .. });
        let spans: Vec<(usize, usize, Cow<str>)> = match op {
            Op::TextSwap { old, new } => {
                let (start, end, was_normalized) = match_text_span(text, old)?;
                normalized |= was_normalized;
                vec![(start, end, Cow::Borrowed(new.as_str()))]
            }
            Op::TextSwapAll { old, new, count } => find_all_text_spans(text, old, *count)?
                .into_iter()
                .map(|(start, end)| (start, end, Cow::Borrowed(new.as_str())))
                .collect(),
            Op::Rewrite {
                pattern,
                rewrite,
                count,
            } => rewrite_spans(path, text, pattern, rewrite, *count)?
                .into_iter()
                .map(|(start, end, new)| (start, end, Cow::Owned(new)))
                .collect(),
            _ => continue,
        };
        for (start, end, new) in spans {
            resolved.push(Resolved {
                op_idx,
                start,
                end,
                new,
                multi,
                // Covering span (may include a line past the match's real
                // content) — correct for run-coalescing/reject_overlaps below,
                // but not for the seen-lines gate; use content_line_span there.
                line_span: (line_at(start), line_at(end)),
            });
        }
    }
    // Sorting by byte start puts members of a run adjacent and makes the error
    // reported for a conflicting pair deterministic; grouping through a HashMap
    // left it dependent on iteration order.
    let matches: Vec<TextMatch> = resolved
        .iter()
        .map(|r| TextMatch {
            op_idx: r.op_idx,
            start: r.start,
            end: r.end,
            multi: r.multi,
        })
        .collect();
    let mut nested = nested_in_other_op(&matches).into_iter();
    resolved.retain(|_| nested.next().is_none_or(|outer| outer.is_none()));
    resolved.sort_by_key(|r| r.start);

    let mut out: Vec<Vec<LineOp>> = vec![Vec::new(); ops.len()];
    let mut run_start = 0;
    while run_start < resolved.len() {
        // Extend the run while the next swap's covering lines touch it. Keying
        // on an exact (start_line, end_line) match instead would split two
        // swaps that share a start line but differ in end line, and
        // reject_overlaps would then reject the very pair coalescing exists
        // to join.
        let mut run_end = run_start + 1;
        let mut last_line = resolved[run_start].line_span.1;
        while run_end < resolved.len() && resolved[run_end].line_span.0 <= last_line {
            if resolved[run_end].start < resolved[run_end - 1].end {
                return Err(ApplyError::Overlap {
                    a: resolved[run_end - 1].line_span,
                    b: resolved[run_end].line_span,
                });
            }
            last_line = last_line.max(resolved[run_end].line_span.1);
            run_end += 1;
        }

        let run = &resolved[run_start..run_end];
        let edits: Vec<(usize, usize, &str)> = run
            .iter()
            .map(|r| (r.start, r.end, r.new.as_ref()))
            .collect();
        let payload = render_swapped_lines(text, &edits, strip_cr);
        let primary = run.iter().map(|r| r.op_idx).min().unwrap_or(0);
        out[primary].push(LineOp::Swap {
            start: run[0].line_span.0,
            end: last_line,
            payload,
        });
        run_start = run_end;
    }

    Ok((out, normalized))
}

/// One resolved text match: the op that produced it and its byte span.
#[derive(Clone, Copy)]
pub(super) struct TextMatch {
    pub op_idx: usize,
    pub start: usize,
    pub end: usize,
    /// The match belongs to a `replace_text` with `all`/`count` or to a `rewrite`.
    pub multi: bool,
}

/// For each match of a multi-match op (`all`/`count` or `rewrite`) that lies
/// wholly inside a match of another op, the lowest index of an op whose match
/// holds it; `None` for every other match. The outer, more specific op wins
/// and the nested match is dropped. A single-match `replace_text` is never
/// dropped, so nesting inside it keeps its overlap error. Two multi-match
/// matches with the same span are not nested; they stay an overlap.
///
/// Assumes that the matches of one op do not overlap each other, so only the
/// last match that starts at or before `m` can hold it. When that does not
/// hold, a nested match can stay in, and the failure is safe: the apply
/// reports an `Overlap` error and writes nothing.
pub(super) fn nested_in_other_op(matches: &[TextMatch]) -> Vec<Option<usize>> {
    let mut by_op: HashMap<usize, Vec<TextMatch>> = HashMap::new();
    for m in matches {
        by_op.entry(m.op_idx).or_default().push(*m);
    }
    for spans in by_op.values_mut() {
        spans.sort_unstable_by_key(|m| m.start);
    }
    matches
        .iter()
        .map(|m| {
            if !m.multi {
                return None;
            }
            by_op
                .iter()
                .filter(|&(&op_idx, spans)| {
                    if op_idx == m.op_idx {
                        return false;
                    }
                    let at = spans.partition_point(|o| o.start <= m.start);
                    at.checked_sub(1).map(|i| spans[i]).is_some_and(|o| {
                        o.end >= m.end && !(o.multi && o.start == m.start && o.end == m.end)
                    })
                })
                .map(|(&op_idx, _)| op_idx)
                .min()
        })
        .collect()
}

/// The resolved matches of the text ops in `ops`, and per op whether it is a
/// multi-match op that resolved. An op that does not resolve contributes
/// nothing: `apply_ops` reports that failure.
fn collect_matches(path: &Path, text: &str, ops: &[Op]) -> (Vec<TextMatch>, Vec<bool>) {
    let mut matches: Vec<TextMatch> = Vec::new();
    let mut resolved = vec![false; ops.len()];
    for (op_idx, op) in ops.iter().enumerate() {
        let (spans, multi) = match op {
            Op::TextSwap { old, .. } => (
                match_text_span(text, old).map(|(start, end, _)| vec![(start, end)]),
                false,
            ),
            Op::TextSwapAll { old, count, .. } => (find_all_text_spans(text, old, *count), true),
            Op::Rewrite { pattern, count, .. } => (
                super::rewrite::rewrite_match_spans(path, text, pattern, *count),
                true,
            ),
            _ => continue,
        };
        let Ok(spans) = spans else {
            continue;
        };
        resolved[op_idx] = multi;
        matches.extend(spans.into_iter().map(|(start, end)| TextMatch {
            op_idx,
            start,
            end,
            multi,
        }));
    }
    (matches, resolved)
}

/// The byte spans of each multi-match op that survive nested-match dropping,
/// one slot per op in `ops`: `None` for other ops and for an op that does not
/// resolve (`apply_ops` reports that failure). The seen-lines gate asks here
/// so it judges the same matches that [`lower_text_swaps`] applies.
pub(super) fn kept_multi_spans(
    path: &Path,
    text: &str,
    ops: &[Op],
) -> Vec<Option<Vec<(usize, usize)>>> {
    let (matches, resolved) = collect_matches(path, text, ops);
    let nested = nested_in_other_op(&matches);
    let mut kept: Vec<Option<Vec<(usize, usize)>>> =
        resolved.iter().map(|&multi| multi.then(Vec::new)).collect();
    for (m, outer) in matches.iter().zip(nested) {
        if let (None, Some(spans)) = (outer, kept[m.op_idx].as_mut()) {
            spans.push((m.start, m.end));
        }
    }
    kept
}

/// The matches that the edit drops as nested in another op's match, as
/// `(op, dropped, outer)` with 0-based op indexes: `dropped` matches of `op`
/// are left to `outer`. A `count` is checked against the matches found, before
/// this drop, so the receipt names what the drop removed.
pub(crate) fn nested_drops(path: &Path, text: &str, ops: &[Op]) -> Vec<(usize, usize, usize)> {
    let (matches, _) = collect_matches(path, text, ops);
    let nested = nested_in_other_op(&matches);
    let mut drops: Vec<(usize, usize, usize)> = Vec::new();
    for (m, outer) in matches.iter().zip(nested) {
        let Some(outer) = outer else {
            continue;
        };
        match drops.iter_mut().find(|d| d.0 == m.op_idx && d.2 == outer) {
            Some(d) => d.1 += 1,
            None => drops.push((m.op_idx, 1, outer)),
        }
    }
    drops.sort_unstable();
    drops
}

/// Lower `ops` into concrete [`LineOp`]s by resolving block anchors against
/// `text` (language inferred from `path`). File ops are returned separately.
/// Result of lowering parsed [`Op`]s into line-level splices.
#[derive(Debug)]
pub(super) struct Lowered {
    pub line_ops: Vec<LineOp>,
    pub file_op: Option<FileOp>,
    pub normalized: bool,
}

pub(super) fn lower_ops(path: &Path, text: &str, ops: &[Op]) -> Result<Lowered, ApplyError> {
    // File ops (CREATE/REM/MV) plus the one-file-op conflict guard live in
    // the canonical `FileOp::from_ops`; the loop below handles only content ops.
    let file_op = FileOp::from_ops(ops)?;
    let mut line_ops = Vec::new();

    // Parse the outline once when any block ops need span resolution: each
    // `get_outline_entries` call re-parses the whole file, so resolving K block
    // anchors must not trigger K parses.
    let outline = if ops.iter().any(|o| matches!(o, Op::Block { .. })) {
        outline_for(path, text)
    } else {
        None
    };
    // Text swaps resolve against the pristine `text` up front so overlapping
    // and same-line groups can be detected/coalesced before lowering.
    let (mut text_swaps, normalized) = lower_text_swaps(path, text, ops)?;
    for (i, op) in ops.iter().enumerate() {
        match op {
            Op::Swap {
                start,
                end,
                payload,
            } => {
                line_ops.push(LineOp::Swap {
                    start: *start,
                    end: *end,
                    payload: payload.clone(),
                });
            }
            Op::Del { start, end } => {
                line_ops.push(LineOp::Del {
                    start: *start,
                    end: *end,
                });
            }
            Op::Ins { cursor, payload } => {
                line_ops.push(LineOp::Ins {
                    cursor: cursor.clone(),
                    payload: payload.clone(),
                });
            }
            Op::Block {
                anchor,
                mode,
                payload,
            } => {
                let span = outline
                    .as_deref()
                    .and_then(|entries| resolve_block_in(entries, anchor))
                    .ok_or_else(|| ApplyError::BlockUnresolved(format!("{anchor:?}")))?;
                match mode {
                    BlockMode::Swap => line_ops.push(LineOp::Swap {
                        start: span.start,
                        end: span.end,
                        payload: payload.clone(),
                    }),
                    BlockMode::Del => line_ops.push(LineOp::Del {
                        start: span.start,
                        end: span.end,
                    }),
                    BlockMode::InsPost => line_ops.push(LineOp::Ins {
                        cursor: Cursor::Post(span.end),
                        payload: payload.clone(),
                    }),
                }
            }
            Op::TextSwap { .. } | Op::TextSwapAll { .. } | Op::Rewrite { .. } => {
                line_ops.append(&mut text_swaps[i]);
            }
            Op::Create { .. } | Op::Rem | Op::Mv { .. } => {}
        }
    }

    Ok(Lowered {
        line_ops,
        file_op,
        normalized,
    })
}

/// The anchor lines an op set reads, for recovery's session-chain content check.
pub(super) fn anchor_lines(ops: &[LineOp]) -> Vec<u32> {
    let mut lines = Vec::new();
    for op in ops {
        match op {
            LineOp::Swap { start, end, .. } | LineOp::Del { start, end } => {
                for l in *start..=*end {
                    lines.push(l);
                }
            }
            LineOp::Ins { cursor, .. } => match cursor {
                Cursor::Pre(n) | Cursor::Post(n) => lines.push(*n),
                Cursor::Head | Cursor::Tail => {}
            },
        }
    }
    lines
}

/// Apply `ops` to `text`, resolving block anchors against `path`.
///
/// # Errors
///
/// Returns [`ApplyError`] when ops overlap, an anchor is out of bounds or
/// unresolved, or file ops conflict.
pub(super) fn apply_ops(path: &Path, text: &str, ops: &[Op]) -> Result<ApplyResult, ApplyError> {
    let lowered = lower_ops(path, text, ops)?;
    let mut result = apply_line_ops(text, &lowered.line_ops)?;
    result.file_op = lowered.file_op;
    result.normalized_swap = lowered.normalized;
    Ok(result)
}

/// One resolved splice against the original line vector.
struct Splice {
    idx: usize, // 0-based start index in the split vector
    len: usize, // number of original elements consumed
    new: Vec<String>,
    // Inclusive range this splice occupies for overlap checking; `None` for
    // pure inserts (zero-width points).
    range: Option<(u32, u32)>,
}

/// Splice `line_ops` into `text`, treating it as `split('\n')` rows with 1-based
/// line numbers (self-consistent with the whole-file-tag numbered-line render).
pub(super) fn apply_line_ops(text: &str, line_ops: &[LineOp]) -> Result<ApplyResult, ApplyError> {
    let separator = line_separator(text);
    let rows: Vec<Cow<str>> = text.split(separator).map(Cow::Borrowed).collect();
    let total = rows.len();

    let mut splices: Vec<Splice> = Vec::with_capacity(line_ops.len());
    for op in line_ops {
        match op {
            LineOp::Swap {
                start,
                end,
                payload,
            } => {
                check_bounds(*start, total)?;
                check_bounds(*end, total)?;
                splices.push(Splice {
                    idx: (*start - 1) as usize,
                    len: (*end - *start + 1) as usize,
                    new: payload.clone(),
                    range: Some((*start, *end)),
                });
            }
            LineOp::Del { start, end } => {
                check_bounds(*start, total)?;
                check_bounds(*end, total)?;
                splices.push(Splice {
                    idx: (*start - 1) as usize,
                    len: (*end - *start + 1) as usize,
                    new: Vec::new(),
                    range: Some((*start, *end)),
                });
            }
            LineOp::Ins { cursor, payload } => {
                let idx = match cursor {
                    Cursor::Pre(n) => {
                        check_bounds(*n, total)?;
                        (*n - 1) as usize
                    }
                    Cursor::Post(n) => {
                        check_bounds(*n, total)?;
                        *n as usize
                    }
                    Cursor::Head => 0,
                    Cursor::Tail => {
                        if text.ends_with(separator) {
                            total - 1
                        } else {
                            total
                        }
                    }
                };
                splices.push(Splice {
                    idx,
                    len: 0,
                    new: payload.clone(),
                    range: None,
                });
            }
        }
    }

    reject_overlaps(&splices)?;
    let written = written_lines(&splices);

    let first_changed_line = splices.iter().map(|s| s.idx + 1).min();

    // Apply in descending index order so earlier splices don't invalidate the
    // indices of later ones.
    let mut order: Vec<usize> = (0..splices.len()).collect();
    order.sort_by(|&a, &b| {
        splices[b].idx.cmp(&splices[a].idx).then_with(|| {
            // At the same index, apply the ranged splice before a zero-width
            // insert so the insert lands relative to the post-splice rows rather
            // than mid-range (e.g. `INS.PRE 2` + `SWAP 2.=3`, order-independent).
            let rank = |s: &Splice| usize::from(s.range.is_none());
            rank(&splices[a]).cmp(&rank(&splices[b])).then_with(|| {
                // Among equal-idx zero-width inserts, apply the later
                // original op first so sequential same-idx splices land in
                // author order (each later splice pushes earlier ones back).
                if splices[a].range.is_none() && splices[b].range.is_none() {
                    b.cmp(&a)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
        })
    });

    let mut owned = rows;
    for &i in &order {
        let s = &splices[i];
        let end = (s.idx + s.len).min(owned.len());
        owned.splice(s.idx..end, s.new.iter().map(|l| Cow::Owned(l.clone())));
    }

    let out = owned.join(separator);
    let first_changed_line = if out == text {
        None
    } else {
        first_changed_line
    };
    Ok(ApplyResult {
        text: out,
        first_changed_line,
        file_op: None,
        normalized_swap: false,
        written,
    })
}

/// The new-text lines `splices` write, walked in final row order. At one index
/// the inserts land in author order before a ranged splice (see the apply order
/// in [`apply_line_ops`]). Positions come from the splices, never from a diff,
/// so a moved or duplicated line cannot pass as authored.
fn written_lines(splices: &[Splice]) -> Written {
    let mut order: Vec<usize> = (0..splices.len()).collect();
    order.sort_by_key(|&i| (splices[i].idx, usize::from(splices[i].range.is_some()), i));
    let line = |at: usize| u32::try_from(at + 1).unwrap_or(u32::MAX);
    let mut written = Written::default();
    // Non-overlapping splices in row order: every removed row sits before `idx`.
    let (mut added, mut removed) = (0usize, 0usize);
    for i in order {
        let s = &splices[i];
        let at = s.idx + added - removed;
        written.authored.extend((at..at + s.new.len()).map(line));
        if s.new.is_empty() && s.len > 0 {
            written.deleted_at.push(line(at));
        }
        added += s.new.len();
        removed += s.len;
    }
    written.deleted_at.dedup();
    written
}

fn check_bounds(line: u32, total: usize) -> Result<(), ApplyError> {
    if line < 1 || line as usize > total {
        return Err(ApplyError::OutOfBounds { line, total });
    }
    Ok(())
}

/// Reject any two ranged splices that overlap, and any insert landing inside a
/// ranged splice.
fn reject_overlaps(splices: &[Splice]) -> Result<(), ApplyError> {
    let mut ranged: Vec<(u32, u32)> = splices.iter().filter_map(|s| s.range).collect();
    ranged.sort_unstable();
    for pair in ranged.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b.0 <= a.1 {
            return Err(ApplyError::Overlap { a, b });
        }
    }

    for s in splices.iter().filter(|s| s.range.is_none()) {
        let anchor = s.idx as u32;
        let before = ranged.partition_point(|r| r.0 <= anchor);
        if let Some(&r) = ranged.get(before.saturating_sub(1)) {
            if anchor + 1 > r.0 && anchor < r.1 {
                return Err(ApplyError::Overlap {
                    a: r,
                    b: (anchor, anchor),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn p() -> PathBuf {
        PathBuf::from("apply_fixture.rs")
    }

    fn apply(text: &str, ops: &[Op]) -> Result<ApplyResult, ApplyError> {
        apply_ops(&p(), text, ops)
    }

    #[test]
    fn written_names_the_rows_each_op_wrote() {
        let r = apply(
            "a\nb\nc\nd\n",
            &[
                Op::Ins {
                    cursor: Cursor::Pre(2),
                    payload: vec!["p".into()],
                },
                Op::Swap {
                    start: 2,
                    end: 3,
                    payload: vec!["X".into()],
                },
                Op::Del { start: 4, end: 4 },
                Op::Ins {
                    cursor: Cursor::Tail,
                    payload: vec!["t".into()],
                },
                Op::Ins {
                    cursor: Cursor::Head,
                    payload: vec![String::new()],
                },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "\na\np\nX\nt\n");
        assert_eq!(r.written.authored, vec![1, 3, 4, 5]);
        assert_eq!(r.written.deleted_at, vec![5]);

        let all = apply(
            "foo\nbar\nfoo\n",
            &[Op::TextSwapAll {
                old: "foo".into(),
                new: "x".into(),
                count: Some(2),
            }],
        )
        .unwrap();
        assert_eq!(all.written.authored, vec![1, 3]);
    }

    #[test]
    fn swap_replaces_range() {
        let r = apply(
            "a\nb\nc\nd\n",
            &[Op::Swap {
                start: 2,
                end: 3,
                payload: vec!["X".into(), "Y".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nX\nY\nd\n");
        assert_eq!(r.first_changed_line, Some(2));
    }

    #[test]
    fn swap_preserves_crlf_lines() {
        let text = "a\r\nb\r\nc\r\n";
        let result = apply(
            text,
            &[Op::Swap {
                start: 2,
                end: 2,
                payload: vec!["B".into()],
            }],
        )
        .unwrap();
        assert_eq!(result.text, "a\r\nB\r\nc\r\n");
    }

    #[test]
    fn del_removes_range() {
        let r = apply("a\nb\nc\nd\n", &[Op::Del { start: 2, end: 3 }]).unwrap();
        assert_eq!(r.text, "a\nd\n");
    }

    #[test]
    fn ins_pre_and_post() {
        let r = apply(
            "a\nb\n",
            &[Op::Ins {
                cursor: Cursor::Pre(2),
                payload: vec!["mid".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nmid\nb\n");

        let r = apply(
            "a\nb\n",
            &[Op::Ins {
                cursor: Cursor::Post(1),
                payload: vec!["mid".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nmid\nb\n");
    }

    #[test]
    fn ins_head_and_tail() {
        let r = apply(
            "a\nb",
            &[Op::Ins {
                cursor: Cursor::Head,
                payload: vec!["top".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "top\na\nb");

        let r = apply(
            "a\nb",
            &[Op::Ins {
                cursor: Cursor::Tail,
                payload: vec!["bot".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nb\nbot");
    }

    #[test]
    fn multiple_ops_apply_independently() {
        let r = apply(
            "a\nb\nc\nd\ne\n",
            &[
                Op::Swap {
                    start: 1,
                    end: 1,
                    payload: vec!["A".into()],
                },
                Op::Del { start: 4, end: 4 },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "A\nb\nc\ne\n");
    }

    #[test]
    fn block_swap_by_symbol_resolves_and_replaces() {
        let src = "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n";
        let r = apply(
            src,
            &[Op::Block {
                anchor: super::super::parser::BlockAnchor::Symbol("beta".into()),
                mode: BlockMode::Swap,
                payload: vec!["fn beta() { 99 }".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "fn alpha() {\n    1\n}\n\nfn beta() { 99 }\n");
    }

    #[test]
    fn deep_attributed_block_anchors_replace_only_the_method() {
        let src = "pub mod a {\n    pub mod b {\n        #[inline]\n        pub fn method() {\n            1\n        }\n    }\n}\n";
        let expected =
            "pub mod a {\n    pub mod b {\n        #[cold]\n        pub fn method() { 2 }\n    }\n}\n";
        for anchor in [
            super::super::parser::BlockAnchor::Symbol("method".into()),
            super::super::parser::BlockAnchor::Line(5),
        ] {
            let result = apply(
                src,
                &[Op::Block {
                    anchor,
                    mode: BlockMode::Swap,
                    payload: vec![
                        "        #[cold]".into(),
                        "        pub fn method() { 2 }".into(),
                    ],
                }],
            )
            .unwrap();
            assert_eq!(result.text, expected);
        }
    }

    #[test]
    fn exported_block_anchor_replaces_the_wrapper_and_declaration() {
        let result = apply_ops(
            std::path::Path::new("fixture.ts"),
            "export default\nfunction run() { return 1; }\n",
            &[Op::Block {
                anchor: super::super::parser::BlockAnchor::Symbol("run".into()),
                mode: BlockMode::Swap,
                payload: vec![
                    "export default".into(),
                    "function run() { return 2; }".into(),
                ],
            }],
        )
        .unwrap();
        assert_eq!(
            result.text,
            "export default\nfunction run() { return 2; }\n"
        );
    }

    #[test]
    fn same_line_nested_declarations_keep_the_outer_tail_range() {
        let result = apply_ops(
            std::path::Path::new("fixture.js"),
            "function run() { function run() {}\n    return 1;\n}\n",
            &[Op::Block {
                anchor: super::super::parser::BlockAnchor::Line(2),
                mode: BlockMode::Swap,
                payload: vec!["function run() { return 2; }".into()],
            }],
        )
        .unwrap();
        assert_eq!(result.text, "function run() { return 2; }\n");
    }

    #[test]
    fn block_del_by_line_removes_span() {
        let src = "fn alpha() {\n    1\n}\n\nfn beta() {\n    2\n}\n";
        let r = apply(
            src,
            &[Op::Block {
                anchor: super::super::parser::BlockAnchor::Line(1),
                mode: BlockMode::Del,
                payload: vec![],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "\nfn beta() {\n    2\n}\n");
    }

    #[test]
    fn overlapping_ranges_rejected() {
        let err = apply(
            "a\nb\nc\nd\n",
            &[
                Op::Swap {
                    start: 1,
                    end: 3,
                    payload: vec!["X".into()],
                },
                Op::Del { start: 2, end: 2 },
            ],
        )
        .unwrap_err();
        assert_eq!(
            err,
            ApplyError::Overlap {
                a: (1, 3),
                b: (2, 2)
            }
        );
    }

    #[test]
    fn out_of_bounds_rejected() {
        let err = apply("a\nb\n", &[Op::Del { start: 9, end: 9 }]).unwrap_err();
        assert_eq!(err, ApplyError::OutOfBounds { line: 9, total: 3 });
    }

    #[test]
    fn rem_reports_file_op() {
        let r = apply("a\nb\n", &[Op::Rem]).unwrap();
        assert_eq!(r.file_op, Some(FileOp::Remove));
        assert_eq!(r.text, "a\nb\n", "REM does not edit text");
    }

    #[test]
    fn mv_reports_file_op() {
        let r = apply(
            "a\n",
            &[Op::Mv {
                dest: "b.rs".into(),
            }],
        )
        .unwrap();
        assert_eq!(r.file_op, Some(FileOp::Move("b.rs".into())));
    }

    #[test]
    fn rem_with_content_op_conflicts() {
        let err = apply("a\nb\n", &[Op::Rem, Op::Del { start: 1, end: 1 }]).unwrap_err();
        assert_eq!(err, ApplyError::FileOpConflict);
    }

    #[test]
    fn mv_leaves_text_untouched() {
        let r = apply(
            "a\nb\n",
            &[Op::Mv {
                dest: "b.rs".into(),
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nb\n", "MV is a file op — text is unchanged");
        assert_eq!(r.first_changed_line, None);
    }

    #[test]
    fn ins_head_into_empty_file() {
        let r = apply(
            "",
            &[Op::Ins {
                cursor: Cursor::Head,
                payload: vec!["x".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "x\n");
        assert_eq!(r.first_changed_line, Some(1));
    }

    #[test]
    fn single_line_file_swap_and_delete() {
        // A file with no trailing newline is one row.
        let swapped = apply(
            "abc",
            &[Op::Swap {
                start: 1,
                end: 1,
                payload: vec!["X".into()],
            }],
        )
        .unwrap();
        assert_eq!(swapped.text, "X");
        assert_eq!(swapped.first_changed_line, Some(1));

        let deleted = apply("abc", &[Op::Del { start: 1, end: 1 }]).unwrap();
        assert_eq!(deleted.text, "");
        assert_eq!(deleted.first_changed_line, Some(1));
    }

    #[test]
    fn swap_first_and_last_content_line() {
        // "a\nb\nc\n" splits to [a, b, c, ""]; line 3 is the last content line.
        let r = apply(
            "a\nb\nc\n",
            &[
                Op::Swap {
                    start: 1,
                    end: 1,
                    payload: vec!["A".into()],
                },
                Op::Swap {
                    start: 3,
                    end: 3,
                    payload: vec!["C".into()],
                },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "A\nb\nC\n");
        assert_eq!(r.first_changed_line, Some(1));
    }

    #[test]
    fn adjacent_ranges_are_allowed() {
        // (1,2) and (3,4) touch but do not overlap — both must apply.
        let r = apply(
            "a\nb\nc\nd\ne\n",
            &[
                Op::Swap {
                    start: 1,
                    end: 2,
                    payload: vec!["X".into()],
                },
                Op::Swap {
                    start: 3,
                    end: 4,
                    payload: vec!["Y".into()],
                },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "X\nY\ne\n");
    }

    #[test]
    fn touching_shared_line_ranges_are_rejected() {
        // (2,3) and (3,4) share line 3 → genuine overlap.
        let err = apply(
            "a\nb\nc\nd\ne\n",
            &[
                Op::Swap {
                    start: 2,
                    end: 3,
                    payload: vec!["X".into()],
                },
                Op::Swap {
                    start: 3,
                    end: 4,
                    payload: vec!["Y".into()],
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(err, ApplyError::Overlap { .. }), "{err:?}");
    }

    #[test]
    fn crlf_line_endings_survive_line_replacement() {
        let r = apply(
            "a\r\nb\r\nc\r\n",
            &[Op::Swap {
                start: 2,
                end: 2,
                payload: vec!["B".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\r\nB\r\nc\r\n");
    }

    #[test]
    fn crlf_text_swap_preserves_exact_bytes() {
        let result = apply(
            "a = 1\r\nb = 2\r\n",
            &[Op::TextSwap {
                old: "a = 1".into(),
                new: "a = 3".into(),
            }],
        )
        .unwrap();
        assert_eq!(result.text.as_bytes(), b"a = 3\r\nb = 2\r\n");
    }

    #[test]
    fn crlf_rewrite_preserves_exact_bytes() {
        let result = apply(
            "fn main() {\r\n    f(1);\r\n}\r\n",
            &[Op::Rewrite {
                pattern: "f($A)".into(),
                rewrite: "g($A)".into(),
                count: Some(1),
            }],
        )
        .unwrap();
        assert_eq!(result.text.as_bytes(), b"fn main() {\r\n    g(1);\r\n}\r\n");
    }

    #[test]
    fn insert_at_range_top_boundary_is_order_independent() {
        // `INS.PRE 2` (insert before line 2) + `SWAP 2.=3` share 0-based idx 1.
        // The result must not depend on op-list order: the ranged swap applies
        // first, then the insert lands before the swapped rows.
        let ins = Op::Ins {
            cursor: Cursor::Pre(2),
            payload: vec!["mid".into()],
        };
        let swap = Op::Swap {
            start: 2,
            end: 3,
            payload: vec!["X".into()],
        };

        let insert_first = apply("a\nb\nc\nd\n", &[ins.clone(), swap.clone()]).unwrap();
        assert_eq!(insert_first.text, "a\nmid\nX\nd\n");

        let swap_first = apply("a\nb\nc\nd\n", &[swap, ins]).unwrap();
        assert_eq!(swap_first.text, "a\nmid\nX\nd\n");

        assert_eq!(insert_first.text, swap_first.text);
    }

    #[test]
    fn ins_tail_on_newline_terminated_file_appends_as_new_line() {
        // "a\nb\n" splits into ["a","b",""] — Tail must resolve to the phantom
        // empty row's index so append lands as new content, not after it.
        let r = apply(
            "a\nb\n",
            &[Op::Ins {
                cursor: Cursor::Tail,
                payload: vec!["x".into()],
            }],
        )
        .unwrap();
        assert_eq!(r.text, "a\nb\nx\n");
    }

    #[test]
    fn multiple_appends_land_in_author_order() {
        let r = apply(
            "a\n",
            &[
                Op::Ins {
                    cursor: Cursor::Tail,
                    payload: vec!["x".into()],
                },
                Op::Ins {
                    cursor: Cursor::Tail,
                    payload: vec!["y".into()],
                },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "a\nx\ny\n");
    }

    #[test]
    fn multiple_insert_befores_at_same_line_land_in_author_order() {
        let r = apply(
            "a\nb\n",
            &[
                Op::Ins {
                    cursor: Cursor::Pre(2),
                    payload: vec!["x".into()],
                },
                Op::Ins {
                    cursor: Cursor::Pre(2),
                    payload: vec!["y".into()],
                },
            ],
        )
        .unwrap();
        assert_eq!(r.text, "a\nx\ny\nb\n");
    }

    #[test]
    fn resolve_text_swap_unique_match_substitutes() {
        let result = resolve_text_swap("alpha target omega\n", "target", "replacement")
            .expect("unique match");
        assert_eq!(result, (1, 1, vec!["alpha replacement omega".to_string()]));
    }

    #[test]
    fn resolve_text_swap_zero_matches_errors() {
        let err = resolve_text_swap("alpha\n", "target", "replacement").unwrap_err();
        assert_eq!(
            err,
            ApplyError::TextUnmatched {
                preview: "target".into()
            }
        );
    }

    #[test]
    fn resolve_text_swap_multi_match_errors() {
        let err = resolve_text_swap("target\ntarget\n", "target", "replacement").unwrap_err();
        assert_eq!(err, ApplyError::TextAmbiguous { count: 2 });
    }

    #[test]
    fn resolve_text_swap_mid_line_span() {
        let text = "head OLD-one\nmiddle two TAIL\nend\n";
        let result = resolve_text_swap(text, "OLD-one\nmiddle two", "NEW\nreplacement")
            .expect("unique multi-line match");
        assert_eq!(
            result,
            (
                1,
                2,
                vec!["head NEW".to_string(), "replacement TAIL".to_string()]
            )
        );
    }

    #[test]
    fn resolve_text_swap_multibyte_final_char_applies_exactly() {
        let text = "prefix café";
        let result = resolve_text_swap(text, "é", "X").expect("unique match");
        assert_eq!(result, (1, 1, vec!["prefix cafX".to_string()]));
        let applied = apply_line_ops(
            text,
            &[LineOp::Swap {
                start: result.0,
                end: result.1,
                payload: result.2,
            }],
        )
        .expect("lowered op applies");
        assert_eq!(applied.text, "prefix cafX");
    }

    #[test]
    fn resolve_text_swap_newline_only_applies_exactly() {
        let text = "a\nb";
        let result = resolve_text_swap(text, "\n", "X").expect("unique match");
        assert_eq!(result, (1, 2, vec!["aXb".to_string()]));
        let applied = apply_line_ops(
            text,
            &[LineOp::Swap {
                start: result.0,
                end: result.1,
                payload: result.2,
            }],
        )
        .expect("lowered op applies");
        assert_eq!(applied.text, "aXb");
    }

    #[test]
    fn resolve_text_swap_interior_newline_applies_exactly() {
        let text = "a\nb\nc";
        let result = resolve_text_swap(text, "a\nb", "X\nY").expect("unique match");
        assert_eq!(result, (1, 2, vec!["X".to_string(), "Y".to_string()]));
        let applied = apply_line_ops(
            text,
            &[LineOp::Swap {
                start: result.0,
                end: result.1,
                payload: result.2,
            }],
        )
        .expect("lowered op applies");
        assert_eq!(applied.text, "X\nY\nc");
    }

    #[test]
    fn resolve_text_swap_newline_ending_at_eof_applies_exactly() {
        let text = "a\nb\n";
        let result = resolve_text_swap(text, "b\n", "X").expect("unique match");
        assert_eq!(result, (2, 3, vec!["X".to_string()]));
        let applied = apply_line_ops(
            text,
            &[LineOp::Swap {
                start: result.0,
                end: result.1,
                payload: result.2,
            }],
        )
        .expect("lowered op applies");
        assert_eq!(applied.text, "a\nX");
    }

    /// A self-overlapping needle has more occurrences than `match_indices`
    /// reports; counting non-overlapping matches made the uniqueness guard
    /// fail open and silently apply one of several candidate spans.
    #[test]
    fn resolve_text_swap_self_overlapping_match_is_ambiguous() {
        let err = resolve_text_swap("----", "---", "X").expect_err("two true occurrences");
        assert_eq!(err, ApplyError::TextAmbiguous { count: 2 });
    }

    /// Three overlapping occurrences must still be caught. `count` is a lower
    /// bound: the scan stops once ambiguity is established, because counting
    /// them all is O(n·m) in a caller-supplied needle.
    #[test]
    fn resolve_text_swap_self_overlapping_triple_is_ambiguous() {
        let err = resolve_text_swap("/////", "///", "//").expect_err("three true occurrences");
        let ApplyError::TextAmbiguous { count } = err else {
            panic!("expected TextAmbiguous, got {err:?}");
        };
        assert!(
            count >= 2,
            "count is a lower bound on occurrences, got {count}"
        );
    }

    /// The early exit must not scan the whole file: a large self-overlapping
    /// needle used to take minutes here.
    #[test]
    fn resolve_text_swap_large_self_overlapping_needle_returns_promptly() {
        let text = "a".repeat(400_000);
        let old = "a".repeat(200_000);
        let started = std::time::Instant::now();
        let err = resolve_text_swap(&text, &old, "X").expect_err("ambiguous");
        assert!(matches!(err, ApplyError::TextAmbiguous { .. }), "{err:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "took {:?}; the occurrence scan is not short-circuiting",
            started.elapsed()
        );
    }

    /// The overlap fix must not make a genuinely unique match ambiguous.
    #[test]
    fn resolve_text_swap_unique_match_still_applies_after_overlap_fix() {
        let result = resolve_text_swap("let a = foo(1);\n", "foo", "baz").expect("unique");
        assert_eq!(result, (1, 1, vec!["let a = baz(1);".to_string()]));
    }

    #[test]
    fn resolve_text_swap_empty_old_is_rejected() {
        assert_eq!(
            resolve_text_swap("fn f() {}\n", "", "X").expect_err("empty old"),
            ApplyError::TextOldEmpty
        );
    }

    /// An empty file previously let an empty `old` through as a silent insert.
    #[test]
    fn resolve_text_swap_empty_old_on_empty_file_is_rejected() {
        assert_eq!(
            resolve_text_swap("", "", "X").expect_err("empty old"),
            ApplyError::TextOldEmpty
        );
    }

    #[test]
    fn match_text_span_prefers_exact_and_flags_no_normalization() {
        let (s, e, normalized) = match_text_span("let x = 1;\n", "let x = 1;").expect("exact");
        assert!(!normalized, "an exact match must not report normalization");
        assert_eq!((s, e), (0, 10));
    }

    #[test]
    fn match_text_span_normalizes_tabs_against_spaces() {
        // `old` is indented with spaces; the file uses a leading tab.
        let text = "fn f() {\n\tlet y = 2;\n}\n";
        let (s, e, normalized) = match_text_span(text, "    let y = 2;").expect("normalized match");
        assert!(
            normalized,
            "tab/space divergence must resolve via normalization"
        );
        assert_eq!(
            &text[s..e],
            "let y = 2;",
            "the span excludes the leading whitespace trimmed on both sides"
        );
    }

    #[test]
    fn match_text_span_ignores_trailing_space_in_old() {
        let text = "let x = 1;\n";
        let (s, e, normalized) = match_text_span(text, "let x = 1; ").expect("normalized match");
        assert!(normalized);
        assert_eq!(&text[s..e], "let x = 1;");
    }

    #[test]
    fn match_text_span_zero_normalized_matches_is_unmatched() {
        let err = match_text_span("let x = 1;\n", "totally different").unwrap_err();
        assert!(
            matches!(err, ApplyError::TextUnmatched { .. }),
            "no match either way must stay TextUnmatched, got {err:?}"
        );
    }

    #[test]
    fn match_text_span_two_normalized_matches_is_ambiguous() {
        // Neither line matches "x y" exactly (space-run lengths differ), but both
        // collapse to it — the fallback must report ambiguity, not pick one.
        let text = "x  y\nx   y\n";
        let err = match_text_span(text, "x y").unwrap_err();
        assert!(
            matches!(err, ApplyError::TextAmbiguous { count: 2 }),
            "two normalized matches must be ambiguous, got {err:?}"
        );
    }

    #[test]
    fn match_text_span_normalized_self_overlapping_is_ambiguous() {
        let err = match_text_span("x  x  x", "x x").unwrap_err();
        assert!(
            matches!(err, ApplyError::TextAmbiguous { count: 2 }),
            "{err:?}"
        );
    }

    #[test]
    fn match_text_span_normalized_tab_indented_overlap_is_ambiguous() {
        let text = "\t}\n\t}\n\t}\n\t}\n";
        let old = "  }\n  }\n  }";
        let err = match_text_span(text, old).unwrap_err();
        assert!(matches!(err, ApplyError::TextAmbiguous { .. }), "{err:?}");
    }

    #[test]
    fn match_text_span_normalized_rejects_multiline_indentation_mismatch() {
        let text = "fn f() {\n    foo();\n}\n"; // spaces
        let old = "{\n\tfoo();\n}"; // tab -- interior line indent differs
        let err = match_text_span(text, old).unwrap_err();
        assert!(matches!(err, ApplyError::TextUnmatched { .. }), "{err:?}");
    }

    #[test]
    fn match_text_span_normalized_multiline_trailing_space_only_still_matches() {
        let text = "foo();\nbar();\n";
        let old = "foo();  \nbar();"; // trailing spaces on line 1 only
        let (s, e, normalized) =
            match_text_span(text, old).expect("trailing-only mismatch matches");
        assert!(normalized);
        assert_eq!(&text[s..e], "foo();\nbar();");
    }

    #[test]
    fn text_swap_applies_through_whitespace_normalization() {
        let text = "fn f() {\n\tlet y = 2;\n}\n";
        let ops = vec![Op::TextSwap {
            old: "    let y = 2;".into(),
            new: "let y = 42;".into(),
        }];
        let lowered = lower_ops(Path::new("a.rs"), text, &ops).expect("lower");
        assert!(
            lowered.normalized,
            "fallback must flag normalization up the stack"
        );
        let applied = apply_line_ops(text, &lowered.line_ops).expect("apply");
        assert_eq!(
            applied.text, "fn f() {\n\tlet y = 42;\n}\n",
            "new splices over the original span, leaving the file's own indentation"
        );
    }

    /// Two disjoint substring replacements on one line are the most natural
    /// `replace_text` batch; each lowers to the same covering line span, so
    /// they must coalesce instead of colliding in `reject_overlaps`.
    #[test]
    fn two_disjoint_text_swaps_on_one_line_both_apply() {
        let text = "let a = foo(bar);\n";
        let ops = vec![
            Op::TextSwap {
                old: "foo".into(),
                new: "baz".into(),
            },
            Op::TextSwap {
                old: "bar".into(),
                new: "qux".into(),
            },
        ];
        let lowered = lower_ops(Path::new("a.rs"), text, &ops).expect("both lower");
        let applied = apply_line_ops(text, &lowered.line_ops).expect("both apply");
        assert_eq!(applied.text, "let a = baz(qux);\n");
    }

    /// Swaps sharing a start line but ending on different lines used to land in
    /// different groups (the key was the exact line span), so they were emitted
    /// as two `LineOp::Swap`s and then rejected by `reject_overlaps` — the exact
    /// collision coalescing exists to prevent.
    #[test]
    fn text_swaps_sharing_a_start_line_but_not_an_end_line_coalesce() {
        let text = "let a = foo(bar,\n    baz);\ntail\n";
        let ops = vec![
            Op::TextSwap {
                old: "foo".into(),
                new: "qux".into(),
            },
            Op::TextSwap {
                old: "bar,\n    baz".into(),
                new: "ONE\n    TWO".into(),
            },
        ];
        let lowered = lower_ops(Path::new("a.rs"), text, &ops).expect("both lower");
        let applied = apply_line_ops(text, &lowered.line_ops).expect("both apply");
        assert_eq!(applied.text, "let a = qux(ONE\n    TWO);\ntail\n");
    }

    #[test]
    fn text_swaps_with_overlapping_byte_ranges_still_error() {
        let text = "abcdef\n";
        let ops = vec![
            Op::TextSwap {
                old: "abcd".into(),
                new: "X".into(),
            },
            Op::TextSwap {
                old: "cdef".into(),
                new: "Y".into(),
            },
        ];
        let err = lower_ops(Path::new("a.rs"), text, &ops).expect_err("byte ranges overlap");
        assert!(
            matches!(err, ApplyError::Overlap { .. }),
            "expected Overlap, got {err:?}"
        );
    }

    /// `create_file` combined with a content op raises `FileOpConflict`. The
    /// message names the JSON ops the caller can send, not the internal
    /// CREATE/REM/MV grammar.
    #[test]
    fn file_op_conflict_message_names_the_json_ops() {
        let err = FileOp::from_ops(&[
            Op::Create {
                content: "x\n".into(),
            },
            Op::Del { start: 1, end: 1 },
        ])
        .expect_err("create + content conflicts");
        assert_eq!(err, ApplyError::FileOpConflict);
        assert_eq!(
            err.to_string(),
            "a section takes at most one create_file, delete_file, or move_file op, and create_file or delete_file takes no other op; keep one file op in this section and send the other ops in a later call"
        );
    }

    fn all_op(old: &str, new: &str, count: Option<usize>) -> Op {
        Op::TextSwapAll {
            old: old.into(),
            new: new.into(),
            count,
        }
    }

    fn apply_all(text: &str, ops: &[Op]) -> Result<String, ApplyError> {
        apply_ops(Path::new("a.rs"), text, ops).map(|r| r.text)
    }

    #[test]
    fn all_replaces_every_occurrence() {
        let text = "foo a\nb foo foo\nc\nfoo\n";
        let out = apply_all(text, &[all_op("foo", "bar", None)]).expect("apply");
        assert_eq!(out, "bar a\nb bar bar\nc\nbar\n");
    }

    #[test]
    fn crlf_text_swap_all_preserves_exact_bytes() {
        let text = "foo\r\nfoo\r\n";
        let out = apply_all(text, &[all_op("foo", "bar", None)]).expect("apply");
        assert_eq!(out.as_bytes(), b"bar\r\nbar\r\n");
    }

    #[test]
    fn count_exact_match_succeeds() {
        let text = "x\nx\nx\n";
        let out = apply_all(text, &[all_op("x", "y", Some(3))]).expect("apply");
        assert_eq!(out, "y\ny\ny\n");
    }

    #[test]
    fn count_mismatch_reports_expected_and_found() {
        let text = "x\nx\nx\n";
        let err = apply_all(text, &[all_op("x", "y", Some(12))]).unwrap_err();
        assert_eq!(
            err,
            ApplyError::TextCountMismatch {
                expected: 12,
                found: 3
            }
        );
        assert_eq!(
            err.to_string(),
            "replace_text expected 12 matches of \"old\" but found 3; no change written"
        );
        assert!(err.is_text_match_failure());
    }

    #[test]
    fn all_with_zero_matches_is_unmatched() {
        let err = apply_all("abc\n", &[all_op("zzz", "y", None)]).unwrap_err();
        assert!(matches!(err, ApplyError::TextUnmatched { .. }), "{err:?}");
    }

    #[test]
    fn all_rejects_self_overlapping_occurrences() {
        let err = apply_all("aaa\n", &[all_op("aa", "b", None)]).unwrap_err();
        assert!(matches!(err, ApplyError::TextSelfOverlap { .. }), "{err:?}");
        assert!(err.is_text_match_failure());
    }

    #[test]
    fn all_does_not_use_whitespace_normalized_fallback() {
        let text = "fn f() {\n\tlet y = 2;\n}\n";
        let err = apply_all(text, &[all_op("    let y = 2;", "z", None)]).unwrap_err();
        assert!(matches!(err, ApplyError::TextUnmatched { .. }), "{err:?}");
    }

    #[test]
    fn all_overlapping_another_op_in_section_is_rejected() {
        let text = "foo\nfoo\nlast\n";
        let ops = vec![
            all_op("foo", "bar", None),
            Op::Swap {
                start: 2,
                end: 2,
                payload: vec!["other".into()],
            },
        ];
        let err = apply_all(text, &ops).unwrap_err();
        assert!(matches!(err, ApplyError::Overlap { .. }), "{err:?}");
    }

    #[test]
    fn all_coalesces_same_line_occurrences() {
        let out = apply_all("a a a\n", &[all_op("a", "b", None)]).expect("apply");
        assert_eq!(out, "b b b\n");
    }

    fn swap(old: &str, new: &str) -> Op {
        Op::TextSwap {
            old: old.into(),
            new: new.into(),
        }
    }

    #[test]
    fn an_all_match_nested_in_another_ops_match_is_dropped() {
        let text = "x Result<bool> y\nz FnMut() -> Result<bool> w\n";
        let out = apply_all(
            text,
            &[
                all_op("Result<bool>", "R", None),
                all_op("FnMut() -> Result<bool>", "F", None),
            ],
        )
        .expect("nested match drops");
        assert_eq!(out, "x R y\nz F w\n");
    }

    #[test]
    fn an_all_match_inside_a_specific_swap_is_dropped_and_count_still_checks_the_original() {
        let text = "a\n  Ok(true)\nb\nOk(true)\n";
        let ops = |count| {
            [
                all_op("Ok(true)", "Ok(false)", count),
                swap("a\n  Ok(true)\n", "a\n  keep\n"),
            ]
        };
        let out = apply_all(text, &ops(Some(2))).expect("count is the original 2");
        assert_eq!(out, "a\n  keep\nb\nOk(false)\n");
        let err = apply_all(text, &ops(Some(1))).unwrap_err();
        assert!(
            matches!(err, ApplyError::TextCountMismatch { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn nested_drops_name_each_dropped_match_and_the_op_that_kept_it() {
        let text = "a\n  Ok(true)\nb\nOk(true)\nc\nOk(true)\n";
        let ops = [
            all_op("Ok(true)", "Ok(false)", Some(3)),
            swap("a\n  Ok(true)\n", "a\n  keep\n"),
            swap("c\nOk(true)\n", "c\n  keep\n"),
        ];
        assert_eq!(nested_drops(&p(), text, &ops), vec![(0, 1, 1), (0, 1, 2)]);
        assert_eq!(nested_drops(&p(), text, &ops[..1]), Vec::new());
    }

    #[test]
    fn a_partial_overlap_and_a_nested_single_swap_stay_errors() {
        let partial = apply_all(
            "foo bar baz\n",
            &[all_op("foo bar", "X", None), all_op("bar baz", "Y", None)],
        )
        .unwrap_err();
        assert!(matches!(partial, ApplyError::Overlap { .. }), "{partial:?}");
        let nested = apply_all(
            "aaa XYZ bbb\n",
            &[all_op("aaa XYZ", "Q", None), swap("XYZ", "R")],
        )
        .unwrap_err();
        assert!(matches!(nested, ApplyError::Overlap { .. }), "{nested:?}");
    }
}
