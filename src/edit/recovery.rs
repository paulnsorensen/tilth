//! Recover from a stale tag by replaying the parsed ops against a cached
//! snapshot and 3-way-merging onto live content. Ported from oh-my-pi
//! `packages/hashline/src/recovery.ts`.
//!
//! Strategy order:
//! 1. Replay ops on the cached snapshot, then 3-way-merge base=snapshot,
//!    ours=result, theirs=live via `diffy::merge`. An external change to a
//!    different region — even one sitting inside the model patch's context
//!    window — merges cleanly; a real overlap on the same region returns a
//!    conflict (`Err`) that recovery rejects rather than writing markers.
//! 2. Session-chain fallback: when the snapshot was not the head, replay ops
//!    directly onto live iff line counts match AND every anchor line is
//!    byte-identical between snapshot and live.
//! 3. Otherwise reject with [`MismatchError`].

#![allow(dead_code)]

use std::path::Path;

use thiserror::Error;

use super::apply::{
    anchor_lines, apply_ops, find_all_text_spans, kept_multi_spans, lower_ops, match_text_span,
    ApplyError, ApplyResult, NewlineIndex,
};
use super::mismatch::MismatchError;
use super::parser::Op;
use super::rewrite::rewrite_match_spans;
use super::snapshots::{Snapshot, SnapshotStore};
use super::tag::compute_file_hash;

/// Attempt recovery for a stale-tag incident. Returns the recovered text or a
/// [`MismatchError`] describing why recovery failed.
///
/// # Errors
///
/// Returns [`MismatchError::Fabricated`] when `tag` was never recorded this
/// session, or [`MismatchError::Drift`] when the ops cannot be replayed onto
/// the live text.
pub fn try_recover(
    store: &SnapshotStore,
    path: &Path,
    tag: u16,
    ops: &[Op],
    live: &str,
) -> Result<(String, bool), MismatchError> {
    // Derive the store key through the crate's single canonical-key owner so a
    // tag recorded under a canonical realpath is found here regardless of the
    // raw path spelling (e.g. macOS case divergence).
    let key = super::normalize_path_key(path);
    let Some(snapshot) = store.by_tag(&key, tag) else {
        return Err(if store.find_by_tag(tag).is_empty() {
            MismatchError::Fabricated {
                path: key,
                expected_tag: tag,
            }
        } else {
            MismatchError::Drift {
                path: key,
                expected_tag: tag,
                actual_tag: compute_file_hash(live),
            }
        });
    };

    let is_head = store.head_tag(&key) == Some(tag);

    // Strategy 1: replay on snapshot, 3-way-merge the delta onto live.
    if let Some(merged) = merge_onto_live(path, &snapshot.text, live, ops) {
        return Ok(merged);
    }

    // Strategy 2: session-chain replay onto live directly.
    if !is_head {
        if let Some(recovered) = replay_session_chain(path, &snapshot, live, ops) {
            return Ok(recovered);
        }
    }

    // Both strategies discard their ApplyError, so a `replace_text` whose `old`
    // no longer resolves against live would surface as bare drift and send the
    // agent re-reading a file whose text simply does not contain the anchor.
    // Re-lower against live purely to recover that diagnosis — but only when a
    // text swap is present, since lowering a block op re-parses the outline
    // uncached (~86ms on 735KB of Rust) for a diagnosis it cannot produce.
    if ops.iter().any(is_text_swap) {
        if let Err(err) = lower_ops(path, live, ops) {
            if err.is_text_match_failure() {
                return Err(MismatchError::TextMatch {
                    path: key,
                    source: err,
                });
            }
        }
    }

    Err(MismatchError::Drift {
        path: key,
        expected_tag: tag,
        actual_tag: compute_file_hash(live),
    })
}

fn merge_onto_live(path: &Path, snapshot: &str, live: &str, ops: &[Op]) -> Option<(String, bool)> {
    let applied = apply_ops(path, snapshot, ops).ok()?;
    if applied.text == snapshot {
        return None;
    }
    // True three-way merge: base = tagged snapshot, ours = the model result,
    // theirs = live. External edits to lines that merely sit inside the model
    // patch's context window (but do not touch the same region) merge cleanly;
    // only a real overlap on the same region returns Err (conflict markers),
    // which we reject rather than write.
    let merged = diffy::merge(snapshot, &applied.text, live).ok()?;
    if merged == live {
        return None;
    }
    Some((merged, applied.normalized_swap))
}

fn replay_session_chain(
    path: &Path,
    snapshot: &Snapshot,
    live: &str,
    ops: &[Op],
) -> Option<(String, bool)> {
    let prev: Vec<&str> = snapshot.text.split('\n').collect();
    let curr: Vec<&str> = live.split('\n').collect();
    if prev.len() != curr.len() {
        return None;
    }
    let lowered = lower_ops(path, live, ops).ok()?;
    let anchors = anchor_lines(&lowered.line_ops);
    // These anchors resolved against LIVE, so check_seen_lines never saw them.
    if snapshot
        .first_unseen_anchor(anchors.iter().copied())
        .is_some()
    {
        return None;
    }
    for a in anchors {
        let idx = (a as usize).checked_sub(1)?;
        if idx >= prev.len() || idx >= curr.len() || prev[idx] != curr[idx] {
            return None;
        }
    }
    let applied = apply_ops(path, live, ops).ok()?;
    if applied.text == live {
        return None;
    }
    Some((applied.text, applied.normalized_swap))
}

/// seenLines gate for the drift path: reject an edit anchored on a line the
/// producer never displayed under this tag. An empty `seen_lines` set rejects
/// every source anchor because the producer displayed no source lines.
///
/// `replace_text` is tolerant: its resolved span need only OVERLAP the seen set
/// by one line (the model saw part of the text it is replacing). Line, insert,
/// and block ops stay strict — every anchored line must have been displayed.
pub fn check_seen_lines(snapshot: &Snapshot, path: &Path, ops: &[Op]) -> Result<(), MismatchError> {
    check_text_swap_overlap(snapshot, path, ops, ExactSwap::Gated)?;
    // On the drift path the live file can hold lines past the snapshot's last
    // line, so a line past that end is reported as not displayed.
    check_strict_anchors(snapshot, path, ops, PastEnd::Unseen)
}

/// How [`check_strict_anchors`] reports a line past the snapshot's last line.
/// `Named` (no drift: the snapshot is the live file) names the line count.
/// `Unseen` (drift) reports the line as not displayed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PastEnd {
    Named,
    Unseen,
}

/// Whether a single `replace_text` whose `old` matches byte-exactly once may
/// skip the overlap check. Only the no-drift egress ([`gated_apply`]) exempts
/// it: there the matched text is the text the edit applies to, so the exact
/// match proves the agent holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExactSwap {
    Exempt,
    Gated,
}

// Text swaps: resolve the span against the snapshot and require one seen
// line inside it. An `old` that does not resolve (unmatched/ambiguous/empty)
// skips the gate here — apply_ops re-resolves the same text and reports the
// real match failure, exactly as the strict path defers to it below.
fn check_text_swap_overlap(
    snapshot: &Snapshot,
    path: &Path,
    ops: &[Op],
    exact: ExactSwap,
) -> Result<(), MismatchError> {
    let lines = NewlineIndex::new(&snapshot.text);
    let kept = kept_spans_of(snapshot, path, ops);
    for (i, op) in ops.iter().enumerate() {
        if let Op::TextSwap { old, .. } = op {
            if let Ok((start, end, normalized)) = match_text_span(&snapshot.text, old) {
                // A whitespace-normalized match does not prove the agent holds
                // the exact text, so it stays gated even when exact is exempt.
                if normalized || exact == ExactSwap::Gated {
                    check_span_seen(snapshot, &lines, start, end)?;
                }
            }
        }
        let unseen = unseen_matches(snapshot, &lines, op, kept.get(i).and_then(Option::as_ref));
        let Some(&(lo, hi)) = unseen.first() else {
            continue;
        };
        if matches!(op, Op::Rewrite { .. }) {
            let line = (lo..=hi)
                .find(|l| !snapshot.seen_lines.contains(l))
                .unwrap_or(lo);
            return Err(with_reads(
                unseen_anchor(snapshot, line, (lo, hi)),
                merge_ranges(unseen),
            ));
        }
        // One displayed line per occurrence passes the overlap gate.
        let reads = unseen.iter().map(|&(lo, _)| (lo, lo)).collect();
        return Err(with_reads(
            unseen_anchor(snapshot, lo, (lo, hi)),
            merge_ranges(reads),
        ));
    }
    Ok(())
}

/// The line spans of the `replace_text all|count` or `rewrite` matches of `op`
/// that the gate refuses as never displayed. An all/count match needs one
/// displayed line. A rewrite match needs every line, because `$$$` captures
/// can span lines the agent never typed. Other ops, and an `old` or pattern
/// that does not resolve, give no spans: `apply_ops` reports the real failure.
fn unseen_matches(
    snapshot: &Snapshot,
    lines: &NewlineIndex,
    op: &Op,
    kept: Option<&Vec<(usize, usize)>>,
) -> Vec<(u32, u32)> {
    let every_line = match op {
        Op::TextSwapAll { .. } => false,
        Op::Rewrite { .. } => true,
        _ => return Vec::new(),
    };
    let Some(spans) = kept else {
        return Vec::new();
    };
    spans
        .iter()
        .map(|&(start, end)| lines.content_line_span(start, end))
        .filter(|&(lo, hi)| {
            if every_line {
                (lo..=hi).any(|l| !snapshot.seen_lines.contains(&l))
            } else {
                !span_overlaps_seen(snapshot, lo, hi)
            }
        })
        .collect()
}

/// The full line spans of the unseen `rewrite` and `replace_text all|count`
/// matches when they are the only reason that [`gated_apply`] refuses `ops`:
/// the other ops pass the gate on the displayed lines alone, and once the
/// spans count as displayed, every op applies. `None` for every other refusal
/// and for ops that the gate accepts.
pub(crate) fn unseen_match_spans(
    snapshot: &Snapshot,
    path: &Path,
    ops: &[Op],
) -> Option<Vec<(u32, u32)>> {
    let lines = NewlineIndex::new(&snapshot.text);
    let kept = kept_spans_of(snapshot, path, ops);
    let spans: Vec<(u32, u32)> = ops
        .iter()
        .enumerate()
        .flat_map(|(i, op)| {
            unseen_matches(snapshot, &lines, op, kept.get(i).and_then(Option::as_ref))
        })
        .collect();
    if spans.is_empty() {
        return None;
    }
    // A match span must not authorize a single-match swap or a line op that
    // happens to anchor inside it: those keep their own refusal.
    let single: Vec<Op> = ops
        .iter()
        .filter(|op| matches!(op, Op::TextSwap { .. }))
        .cloned()
        .collect();
    check_text_swap_overlap(snapshot, path, &single, ExactSwap::Exempt).ok()?;
    check_strict_anchors(snapshot, path, ops, PastEnd::Named).ok()?;
    let mut shown = snapshot.clone();
    shown
        .seen_lines
        .extend(spans.iter().flat_map(|&(lo, hi)| lo..=hi));
    gated_apply(&shown, path, ops).ok()?;
    Some(spans)
}

/// Rounds and lines [`unseen_anchor_lines`] works through before it gives up.
const MAX_UNSEEN_ROUNDS: usize = 8;
const MAX_UNSEEN_LINES: usize = 400;

/// Every line the gate refuses as never displayed when `ops` are the only
/// reason that [`gated_apply`] refuses. Once these lines count as displayed,
/// `ops` apply. Only lines that exist in the snapshot count. `None` when the
/// gate accepts `ops`, when another failure comes first, and when the lines
/// or the rounds exceed a bounded amount.
pub(crate) fn unseen_anchor_lines(
    snapshot: &Snapshot,
    path: &Path,
    ops: &[Op],
) -> Option<Vec<u32>> {
    let total = u32::try_from(snapshot.text.lines().count()).unwrap_or(u32::MAX);
    let mut shown = snapshot.clone();
    let mut added: Vec<u32> = Vec::new();
    // One more pass than rounds, so the last round's addition is still checked.
    for _ in 0..=MAX_UNSEEN_ROUNDS {
        let result = gated_apply(&shown, path, ops);
        let Err(EditError::Mismatch(MismatchError::UnseenAnchor {
            line,
            reread_lo,
            reread_hi,
            reads,
            ..
        })) = result
        else {
            return (result.is_ok() && !added.is_empty()).then(|| {
                added.sort_unstable();
                added
            });
        };
        let before = added.len();
        let spans = if reads.is_empty() {
            vec![(reread_lo, reread_hi), (line, line)]
        } else {
            reads
        };
        for (lo, hi) in spans {
            for l in lo.max(1)..=hi.min(total) {
                if shown.seen_lines.insert(l) {
                    added.push(l);
                }
            }
        }
        if added.len() == before || added.len() > MAX_UNSEEN_LINES {
            return None;
        }
    }
    None
}

/// The matches of the multi-match ops in `ops` that the edit applies, one slot
/// per op (see [`kept_multi_spans`]); empty when `ops` has no such op.
fn kept_spans_of(snapshot: &Snapshot, path: &Path, ops: &[Op]) -> Vec<Option<Vec<(usize, usize)>>> {
    if ops
        .iter()
        .any(|op| matches!(op, Op::TextSwapAll { .. } | Op::Rewrite { .. }))
    {
        kept_multi_spans(path, &snapshot.text, ops)
    } else {
        Vec::new()
    }
}

fn span_overlaps_seen(snapshot: &Snapshot, lo: u32, hi: u32) -> bool {
    (lo..=hi).any(|l| snapshot.seen_lines.contains(&l))
}

fn check_span_seen(
    snapshot: &Snapshot,
    lines: &NewlineIndex,
    start: usize,
    end: usize,
) -> Result<(), MismatchError> {
    let (lo, hi) = lines.content_line_span(start, end);
    if span_overlaps_seen(snapshot, lo, hi) {
        Ok(())
    } else {
        Err(unseen_anchor(snapshot, lo, (lo, hi)))
    }
}

fn with_reads(mut error: MismatchError, ranges: Vec<(u32, u32)>) -> MismatchError {
    if let MismatchError::UnseenAnchor { reads, .. } = &mut error {
        *reads = ranges;
    }
    error
}

/// `tilth_read` accepts at most this many paths in one call
/// (`maxItems` in `crate::mcp::tools::definitions`; a test there pins it).
pub(crate) const MAX_READ_RANGES: usize = 20;
/// Ranges this close together read as one range.
const MERGE_GAP: u32 = 3;

/// Sort and merge line ranges for one batched `tilth_read`: join ranges within
/// `MERGE_GAP` lines, then join the closest neighbours until at most
/// `MAX_READ_RANGES` remain. Small ranges keep the read under its budget, so
/// the read displays every line that it marks as seen.
fn merge_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1.saturating_add(MERGE_GAP + 1) => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    if merged.len() <= MAX_READ_RANGES {
        return merged;
    }
    let mut gaps: Vec<_> = merged
        .windows(2)
        .enumerate()
        .map(|(i, pair)| (pair[1].0 - pair[0].1, i))
        .collect();
    gaps.sort_unstable();
    let mut join = vec![false; gaps.len()];
    for &(_, i) in gaps.iter().take(merged.len() - MAX_READ_RANGES) {
        join[i] = true;
    }
    let mut compacted = Vec::with_capacity(MAX_READ_RANGES);
    let mut current = merged[0];
    for (i, next) in merged.into_iter().enumerate().skip(1) {
        if join[i - 1] {
            current.1 = next.1;
        } else {
            compacted.push(current);
            current = next;
        }
    }
    compacted.push(current);
    compacted
}

pub(crate) fn current_match_ranges(path: &Path, text: &str, ops: &[Op]) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    let lines = NewlineIndex::new(text);
    for op in ops {
        match op {
            Op::TextSwapAll { old, .. } => {
                if let Ok(spans) = find_all_text_spans(text, old, None) {
                    ranges.extend(spans.into_iter().map(|(start, end)| {
                        let (lo, _) = lines.content_line_span(start, end);
                        (lo, lo)
                    }));
                }
            }
            Op::Rewrite { pattern, .. } => {
                if let Ok(spans) = rewrite_match_spans(path, text, pattern, None) {
                    ranges.extend(
                        spans
                            .into_iter()
                            .map(|(start, end)| lines.content_line_span(start, end)),
                    );
                }
            }
            _ => {}
        }
    }
    merge_ranges(ranges)
}

/// The read that a tagless `replace_text`/`rewrite` section needs before it can
/// apply under a tag. See [`tagless_read`].
pub(crate) struct TaglessRead {
    /// Line spans to read, merged. Empty means read the whole file.
    pub ranges: Vec<(u32, u32)>,
    /// Every text op matched as the op asks, so the section can apply
    /// unchanged under the tag. `false` means the agent must fix an op first.
    pub matched: bool,
}

/// The lines one batched `tilth_read` must display before `ops` can apply
/// under its tag: every `replace_text` and `rewrite` match, and every line,
/// insert, and block op anchor. When a text op does not match as it asks (an
/// ambiguous match or a wrong `count`), the spans are all its current matches,
/// so the agent can fix the op. The whole file is named when an op matches
/// nothing, or when a line op anchors past the last line: a range read cannot
/// show the empty row after a final newline, but a whole-file read can.
pub(crate) fn tagless_read(path: &Path, text: &str, ops: &[Op]) -> TaglessRead {
    use super::apply::LineOp;
    use super::parser::Cursor;

    let lines = NewlineIndex::new(text);
    let last = u32::try_from(text.lines().count()).unwrap_or(u32::MAX);
    let mut ranges = Vec::new();
    let mut matched = true;
    let mut whole = false;
    for op in ops {
        let spans = match op {
            Op::TextSwap { old, .. } => match_text_span(text, old)
                .map(|(start, end, _)| vec![(start, end)])
                .or_else(|_| {
                    matched = false;
                    find_all_text_spans(text, old, None)
                }),
            Op::TextSwapAll { old, count, .. } => {
                find_all_text_spans(text, old, *count).or_else(|_| {
                    matched = false;
                    find_all_text_spans(text, old, None)
                })
            }
            Op::Rewrite { pattern, count, .. } => rewrite_match_spans(path, text, pattern, *count)
                .or_else(|_| {
                    matched = false;
                    rewrite_match_spans(path, text, pattern, None)
                }),
            _ => continue,
        };
        match spans {
            Ok(spans) => ranges.extend(
                spans
                    .into_iter()
                    .map(|(start, end)| lines.content_line_span(start, end)),
            ),
            Err(_) => whole = true,
        }
    }
    // The seen-lines gate also checks the anchors of a mixed section's line
    // ops. Take each op's endpoints, not every line between them, so a huge
    // range costs nothing here. A lowering failure adds nothing: the tagged
    // resend reports the real error.
    let non_text: Vec<Op> = ops.iter().filter(|o| !is_text_swap(o)).cloned().collect();
    if let Ok(lowered) = lower_ops(path, text, &non_text) {
        for op in &lowered.line_ops {
            let (lo, hi) = match op {
                LineOp::Swap { start, end, .. } | LineOp::Del { start, end } => {
                    ((*start).min(*end), (*start).max(*end))
                }
                LineOp::Ins {
                    cursor: Cursor::Pre(line) | Cursor::Post(line),
                    ..
                } => (*line, *line),
                LineOp::Ins { .. } => continue,
            };
            if hi > last {
                whole = true;
            } else {
                ranges.push((lo, hi));
            }
        }
    }
    TaglessRead {
        ranges: if whole {
            Vec::new()
        } else {
            merge_ranges(ranges)
        },
        matched,
    }
}

fn is_text_swap(op: &Op) -> bool {
    matches!(
        op,
        Op::TextSwap { .. } | Op::TextSwapAll { .. } | Op::Rewrite { .. }
    )
}
// Line/insert/block ops stay strict. Lower only the non-text-swap ops (text
// swaps handled above); a lowering failure skips the gate — apply_ops
// re-lowers this same text and reports the real ApplyError. Live-lowering
// paths re-check provenance themselves — see replay_session_chain.
fn check_strict_anchors(
    snapshot: &Snapshot,
    path: &Path,
    ops: &[Op],
    past_end: PastEnd,
) -> Result<(), MismatchError> {
    let non_text: Vec<Op> = ops.iter().filter(|o| !is_text_swap(o)).cloned().collect();
    let Ok(lowered) = lower_ops(path, &snapshot.text, &non_text) else {
        return Ok(());
    };
    // A range read displays lines 1..=last only, so no re-read can show a later
    // line. A whole-file read also shows and records the empty row after a
    // final newline, and `apply_line_ops` accepts that row, so a seen row
    // past `last` stays editable.
    let last = u32::try_from(snapshot.text.lines().count()).unwrap_or(u32::MAX);
    let beyond = anchor_lines(&lowered.line_ops)
        .into_iter()
        .filter(|&line| line > last && !snapshot.seen_lines.contains(&line))
        .max();
    if let (PastEnd::Named, Some(line)) = (past_end, beyond) {
        return Err(MismatchError::PastEnd {
            path: snapshot.path.clone(),
            line,
            last,
        });
    }
    // The region runs to the end of the op, so one re-read covers every line
    // the op touches, not only the first unseen one.
    for op in &lowered.line_ops {
        let lines = anchor_lines(std::slice::from_ref(op));
        if let Some(line) = snapshot.first_unseen_anchor(lines.iter().copied()) {
            let end = lines.last().copied().unwrap_or(line).max(line);
            return Err(unseen_anchor(snapshot, line, (line, end)));
        }
    }
    Ok(())
}

/// Build the unseen-anchor rejection, naming the displayed ranges and the
/// smallest re-read that would cover the offending anchor `region`.
fn unseen_anchor(snapshot: &Snapshot, line: u32, region: (u32, u32)) -> MismatchError {
    let ranges = snapshot.seen_ranges();
    let total = u32::try_from(snapshot.text.lines().count())
        .unwrap_or(u32::MAX)
        .max(1);
    let (reread_lo, reread_hi) = reread_span(region, &ranges, total);
    MismatchError::UnseenAnchor {
        path: snapshot.path.clone(),
        line,
        displayed: ranges,
        reread_lo,
        reread_hi,
        reads: Vec::new(),
    }
}

/// The smallest re-read joining the anchor `region` to the nearest displayed
/// range, capped at 60 lines. Capping keeps the anchor covered by dropping the
/// far (range) side of the window; a region that itself exceeds the cap keeps
/// its full span, so the window can exceed 60 lines (ADR-007).
fn reread_span(region: (u32, u32), ranges: &[(u32, u32)], total: u32) -> (u32, u32) {
    const CAP: u32 = 60;
    let (a_lo, a_hi) = region;
    let nearest = ranges.iter().min_by_key(|(r_lo, r_hi)| {
        if a_hi < *r_lo {
            r_lo - a_hi
        } else if a_lo > *r_hi {
            a_lo - r_hi
        } else {
            0
        }
    });
    // Empty provenance has no nearest displayed range; `unwrap_or(region)` keeps
    // the reread calculation total while still naming the anchor region.
    let (r_lo, r_hi) = nearest.copied().unwrap_or(region);
    let mut lo = a_lo.min(r_lo);
    let mut hi = a_hi.max(r_hi);
    if hi - lo + 1 > CAP {
        if a_lo > r_hi {
            // Anchor after the range: keep the anchor end, trim the low side.
            lo = hi.saturating_sub(CAP - 1).min(a_lo);
        } else {
            // Anchor before or overlapping the range: keep the anchor start, trim the high side.
            hi = (lo + CAP - 1).max(a_hi);
        }
    }
    let hi = hi.min(total).max(lo);
    (lo, hi)
}

/// Failure from the composed edit egress: either the provenance gate rejected
/// the edit, or applying the ops to the gated snapshot failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EditError {
    #[error(transparent)]
    Mismatch(#[from] MismatchError),
    #[error(transparent)]
    Apply(#[from] ApplyError),
}

/// The composed no-drift edit egress: enforce the seenLines provenance gate on
/// `snapshot`, then apply `ops` to the snapshot text. This is the single
/// entrypoint PR2 wires; raw `apply_ops` stays module-internal so no caller can
/// apply edits while skipping the gate.
///
/// The gate matches [`check_seen_lines`] with one exemption: a single
/// `replace_text` (no `all`/`count`) whose `old` matches byte-exactly once in
/// `snapshot.text` skips the overlap check. `all`/`count`, `rewrite`, line,
/// insert, and block ops stay gated.
///
/// # Errors
///
/// Returns [`EditError::Mismatch`] when the provenance gate rejects the edit,
/// or [`EditError::Apply`] when applying the ops fails.
pub fn gated_apply(snapshot: &Snapshot, path: &Path, ops: &[Op]) -> Result<ApplyResult, EditError> {
    check_text_swap_overlap(snapshot, path, ops, ExactSwap::Exempt)?;
    check_strict_anchors(snapshot, path, ops, PastEnd::Named)?;
    Ok(apply_ops(path, &snapshot.text, ops)?)
}

#[cfg(test)]
mod tests {
    use super::super::parser::Cursor;
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn many_ranges_keep_leftmost_equal_gap_merges() {
        let ranges: Vec<_> = (0..10_000).map(|i| (i * 10 + 1, i * 10 + 1)).collect();
        let merged = merge_ranges(ranges);
        assert_eq!(merged.len(), MAX_READ_RANGES);
        assert_eq!(merged[0], (1, 99_801));
        assert_eq!(merged[1], (99_811, 99_811));
        assert_eq!(merged[19], (99_991, 99_991));
    }

    #[test]
    fn many_matches_map_first_and_last_lines() {
        let text = "target\n".repeat(2_000);
        let ranges = current_match_ranges(
            &p(),
            &text,
            &[Op::TextSwapAll {
                old: "target".into(),
                new: "done".into(),
                count: None,
            }],
        );
        assert_eq!(ranges, vec![(1, 2_000)]);
    }

    fn p() -> PathBuf {
        PathBuf::from("recovery_fixture.rs")
    }

    fn swap(line: u32, to: &str) -> Vec<Op> {
        vec![Op::Swap {
            start: line,
            end: line,
            payload: vec![to.to_string()],
        }]
    }

    #[test]
    fn moved_but_unchanged_block_recovers_via_three_way_merge() {
        let mut store = SnapshotStore::new();
        let snapshot = "line1\nline2\nTARGET\nline4\nline5\n";
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, []).unwrap();

        // External edit prepended a line, shifting TARGET from line 3 to line 4.
        let live = "PREPENDED\nline1\nline2\nTARGET\nline4\nline5\n";
        let (recovered, _) = try_recover(&store, &p(), tag, &swap(3, "CHANGED"), live)
            .expect("moved block recovers");
        assert_eq!(
            recovered,
            "PREPENDED\nline1\nline2\nCHANGED\nline4\nline5\n"
        );
    }

    /// The bug this fix targets: on a FRESH read (the recorded tag is still the
    /// head, so strategy 2 never runs) an external edit to a line that merely
    /// sits inside the model patch's context window must merge with the model
    /// edit, not hard-reject. The old exact-context patch apply failed here
    /// because the changed context line no longer matched live. Both op shapes
    /// (line replace and text swap) must land both non-overlapping changes.
    #[test]
    fn nearby_nonoverlapping_drift_merges_on_head_tag() {
        let snapshot =
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
        // External edit changed line 2 only; the model edits line 5.
        let live =
            "one\nTWO_EXTERNAL\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
        let expected = "one\nTWO_EXTERNAL\nthree\nfour\nFIVE_MODEL\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";

        // Line-op variant: {"op":"replace","start":5,"end":5,...}.
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, []).unwrap();
        assert_eq!(store.head_tag(&key), Some(tag), "tag must be head");
        let (recovered, _) = try_recover(&store, &p(), tag, &swap(5, "FIVE_MODEL"), live)
            .expect("line-op nearby drift must merge");
        assert_eq!(recovered, expected);
        assert!(recovered.ends_with('\n'), "trailing newline preserved");

        // Text-swap variant: {"op":"replace_text","old":"five",...}.
        let mut store = SnapshotStore::new();
        let tag = store.record(&key, snapshot, []).unwrap();
        let ops = vec![Op::TextSwap {
            old: "five".to_string(),
            new: "FIVE_MODEL".to_string(),
        }];
        let (recovered, _) =
            try_recover(&store, &p(), tag, &ops, live).expect("text-swap nearby drift must merge");
        assert_eq!(recovered, expected);
        assert!(recovered.ends_with('\n'), "trailing newline preserved");
    }

    #[test]
    fn conflicting_edit_yields_drift() {
        let mut store = SnapshotStore::new();
        let snapshot = "a\nb\nTARGET\nd\n";
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, []).unwrap();

        // Live diverged everywhere — the patch context cannot match.
        let live = "totally\ndifferent\ncontent\nhere\n";
        let err = try_recover(&store, &p(), tag, &swap(3, "NEW"), live).unwrap_err();
        assert!(
            matches!(err, MismatchError::Drift { expected_tag, .. } if expected_tag == tag),
            "{err:?}"
        );
    }

    /// A drifted file whose live text no longer contains the `replace_text`
    /// anchor must name the match failure. Reporting bare drift tells the agent
    /// to re-read, which cannot fix text that simply is not there.
    #[test]
    fn drifted_text_swap_reports_the_match_failure_not_bare_drift() {
        let mut store = SnapshotStore::new();
        let snapshot = "a\nlet x = OLDNAME;\nc\n";
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, []).unwrap();

        // External edit removed the anchor text entirely and changed the shape.
        let live = "a\nlet x = SOMETHING_ELSE;\nc\nextra\n";
        let ops = vec![Op::TextSwap {
            old: "OLDNAME".to_string(),
            new: "NEWNAME".to_string(),
        }];
        let err = try_recover(&store, &p(), tag, &ops, live).unwrap_err();
        // Branch on the variant, not its prose — the point of carrying the
        // ApplyError is that callers can tell the match failures apart.
        let MismatchError::TextMatch { source, .. } = &err else {
            panic!("expected TextMatch, got {err:?}");
        };
        assert!(
            matches!(source, ApplyError::TextUnmatched { .. }),
            "expected TextUnmatched, got {source:?}"
        );
    }

    /// The specific-error path must not swallow genuine drift.
    #[test]
    fn drifted_text_swap_that_still_matches_yields_drift() {
        let mut store = SnapshotStore::new();
        let snapshot = "a\nlet x = OLDNAME;\nc\n";
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, []).unwrap();

        // Anchor still present, but live diverged so recovery declines.
        let live = "totally\ndifferent\nlet x = OLDNAME;\nand\nmore\n";
        let ops = vec![Op::TextSwap {
            old: "OLDNAME".to_string(),
            new: "NEWNAME".to_string(),
        }];
        // Must reject — accepting an Ok here would let a wrong recovery pass,
        // which is the regression this test exists to catch.
        let err = try_recover(&store, &p(), tag, &ops, live)
            .expect_err("divergent live must not recover");
        assert!(
            matches!(err, MismatchError::Drift { .. }),
            "a resolvable anchor must not report TextMatch, got {err:?}"
        );
    }

    /// Positive counterpart to `ambiguous_in_snapshot_unique_in_live_must_not_edit_an_unseen_line`:
    /// a session-chain recovery whose anchor line WAS displayed under this tag
    /// (non-empty `seen_lines` covering it) must still succeed. An off-by-one
    /// in the provenance guard would silently kill strategy-2 recovery for
    /// every read that records provenance, and every other test here uses an
    /// empty seen set, so nothing else would catch it.
    #[test]
    fn session_chain_recovery_succeeds_when_anchor_line_was_seen() {
        let mut store = SnapshotStore::new();
        let snapshot = "line1\nline2\nTARGET\nline4\nline5\n";
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, [1u32, 2, 3]).unwrap();

        // Record a later snapshot so `tag` is no longer the head, forcing
        // `try_recover` to consider the session-chain strategy at all.
        let _ = store.record(&key, "line1\nline2\nTARGET\nline4\nline5\nline6\n", []);

        // Live diverged on line2 (not the anchor), so strategy 1's exact-context
        // patch cannot match and must fall through to the session-chain replay.
        // Line count matches the snapshot, and the anchored line (TARGET) is
        // byte-identical, so the session-chain strategy can land the edit.
        let live = "line1\nCHANGED2\nTARGET\nline4\nline5\n";
        let ops = vec![Op::TextSwap {
            old: "TARGET".to_string(),
            new: "RECOVERED".to_string(),
        }];
        let (recovered, _) =
            try_recover(&store, &p(), tag, &ops, live).expect("seen anchor must recover");
        assert_eq!(recovered, "line1\nCHANGED2\nRECOVERED\nline4\nline5\n");
    }

    #[test]
    fn text_swap_gate_survives_multibyte_old_end() {
        let mut store = SnapshotStore::new();
        let snapshot = "line1\nlet s = \"caf\u{e9}\";\nline3\n"; // caf + e-acute, 2-byte UTF-8
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, [2u32]).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        let ops = vec![Op::TextSwap {
            old: "caf\u{e9}".into(),
            new: "coffee".into(),
        }];
        check_seen_lines(&snap, &p(), &ops).expect("seen line 2 covers the swap");
    }

    #[test]
    fn text_swap_gate_survives_multibyte_old_end_before_newline() {
        let mut store = SnapshotStore::new();
        let snapshot = "line1\ncaf\u{e9}\nline3\n"; // old ends right at EOL
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, snapshot, [2u32]).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        let ops = vec![Op::TextSwap {
            old: "caf\u{e9}".into(),
            new: "coffee".into(),
        }];
        check_seen_lines(&snap, &p(), &ops).expect("seen line 2 covers the swap");
    }

    /// Probe: `check_seen_lines` skips the provenance gate whenever `lower_ops`
    /// fails, and `replace_text` makes that failure content-triggerable. If an
    /// `old` that is ambiguous in the snapshot is unique in live, the gate is
    /// skipped and `replay_session_chain` lowers against live — potentially
    /// landing the edit on a line the read never displayed.
    #[test]
    fn ambiguous_in_snapshot_unique_in_live_must_not_edit_an_unseen_line() {
        let mut store = SnapshotStore::new();
        let mut lines: Vec<String> = (1..=40).map(|i| format!("line{i}")).collect();
        lines[1] = "ANCHOR".to_string(); // line 2 — displayed
        lines[39] = "ANCHOR".to_string(); // line 40 — never displayed
        let snapshot = lines.join("\n") + "\n";
        let key = p().to_string_lossy().into_owned();
        // Only lines 1-3 were ever shown to the model.
        let tag = store.record(&key, &snapshot, [1u32, 2, 3]).unwrap();
        // A later snapshot makes `tag` non-head so strategy 2 is reachable.
        let mut newer = lines.clone();
        newer[10] = "unrelated".to_string();
        let _ = store.record(&key, &(newer.join("\n") + "\n"), []);

        // External edit removed the line-2 occurrence, preserving line count.
        let mut live_lines = lines.clone();
        live_lines[1] = "SOMETHING_ELSE".to_string();
        let live = live_lines.join("\n") + "\n";

        let ops = vec![Op::TextSwap {
            old: "ANCHOR".to_string(),
            new: "PWNED".to_string(),
        }];

        // Compose exactly as the write egress does: gate, then recover.
        let snap = store.by_tag(&key, tag).expect("snapshot recorded");

        // The gate still skips here — lowering against the snapshot is
        // ambiguous, and on the no-drift path apply_ops re-lowers the same text
        // and reports that accurately. So the skip itself is not the bug.
        assert!(
            check_seen_lines(&snap, &p(), &ops).is_ok(),
            "gate is expected to skip an unlowerable anchor; the bypass is downstream"
        );

        // Recovery must refuse: strategy 2 resolves against live, so line 40 is
        // reachable there even though it was never displayed under this tag.
        match try_recover(&store, &p(), tag, &ops, &live) {
            Ok((text, _)) => {
                panic!("provenance bypass: edit landed on a line the read never displayed:\n{text}")
            }
            Err(e) => assert!(
                matches!(
                    e,
                    MismatchError::TextMatch { .. } | MismatchError::Drift { .. }
                ),
                "unexpected rejection: {e:?}"
            ),
        }
    }

    #[test]
    fn unknown_tag_yields_fabricated() {
        let store = SnapshotStore::new();
        let bogus_tag = 0xBEEF;
        let err = try_recover(&store, &p(), bogus_tag, &swap(1, "x"), "a\nb\n").unwrap_err();
        assert!(
            matches!(err, MismatchError::Fabricated { expected_tag, .. } if expected_tag == bogus_tag),
            "{err:?}"
        );
    }

    #[test]
    fn session_chain_recovers_when_not_head() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        // v1 (stale tag the model will anchor against).
        let v1 = "a\nb\nTARGET\nd\n";
        // The stale tag displayed its target line before the later snapshot.
        let tag1 = store.record(&key, v1, [3u32]).unwrap();
        // v2 is the head — an in-session edit changed line 2 (b → MODIFIED).
        let v2 = "a\nMODIFIED\nTARGET\nd\n";
        store.record(&key, v2, []).unwrap();

        // Model edits against the stale tag1; live == v2. Strategy 1's patch
        // context (which includes the old line 2 "b") cannot match live, so the
        // session-chain fallback applies the edit directly onto live.
        let live = v2;
        let (recovered, _) =
            try_recover(&store, &p(), tag1, &swap(3, "NEW"), live).expect("session chain recovers");
        assert_eq!(recovered, "a\nMODIFIED\nNEW\nd\n");
    }

    #[test]
    fn seen_lines_gate_rejects_undisplayed_anchor() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        // Only lines 1-3 were displayed under this tag.
        let tag = store
            .record(&key, "l1\nl2\nl3\nl4\nl5\n", [1, 2, 3])
            .unwrap();
        let snap = store.by_tag(&key, tag).unwrap();

        // An edit anchored on line 5 (never displayed) is rejected.
        let err = check_seen_lines(&snap, &p(), &swap(5, "x")).unwrap_err();
        assert!(
            matches!(err, MismatchError::UnseenAnchor { line: 5, .. }),
            "{err:?}"
        );

        // An edit anchored on a displayed line passes.
        assert!(check_seen_lines(&snap, &p(), &swap(2, "x")).is_ok());
    }

    /// A line past the last line cannot be displayed by any read, so the gate
    /// names the line count instead of a re-read (sentinel C2, 2026-12-02).
    /// The phantom row after a final newline counts as past the end too.
    #[test]
    fn seen_lines_gate_names_a_line_past_the_end() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, "l1\nl2\nl3\n", [1, 2, 3]).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        for end in [4, 9] {
            let ops = vec![Op::Swap {
                start: 1,
                end,
                payload: vec!["x".into()],
            }];
            let err = gated_apply(&snap, &p(), &ops).unwrap_err();
            assert_eq!(
                err,
                EditError::Mismatch(MismatchError::PastEnd {
                    path: key.clone(),
                    line: end,
                    last: 3
                })
            );
            // On the drift path live can be longer than the snapshot, so the
            // line stays a not-displayed refusal there.
            let drift = check_seen_lines(&snap, &p(), &ops).unwrap_err();
            assert!(
                matches!(drift, MismatchError::UnseenAnchor { line: 4, .. }),
                "{drift:?}"
            );
        }
        assert!(gated_apply(&snap, &p(), &swap(3, "x")).is_ok());
    }

    /// The re-read for an unseen line op covers every line the op touches, so
    /// one read (or one shown refusal) clears the whole op.
    #[test]
    fn seen_lines_gate_reread_covers_the_whole_op() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let text = (1..=50).fold(String::new(), |mut text, n| {
            let _ = std::fmt::Write::write_fmt(&mut text, format_args!("l{n}\n"));
            text
        });
        let tag = store.record(&key, &text, []).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        let ops = vec![Op::Swap {
            start: 18,
            end: 39,
            payload: vec!["x".into()],
        }];
        let err = check_seen_lines(&snap, &p(), &ops).unwrap_err();
        let MismatchError::UnseenAnchor {
            line,
            reread_lo,
            reread_hi,
            ..
        } = err
        else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!((line, reread_lo, reread_hi), (18, 18, 39));
        assert_eq!(
            unseen_anchor_lines(&snap, &p(), &ops),
            Some((18..=39).collect())
        );
    }

    #[test]
    fn seen_lines_gate_covers_insert_anchor() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, "l1\nl2\nl3\n", [1, 2]).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        let ins = vec![Op::Ins {
            cursor: Cursor::Pre(3),
            payload: vec!["x".into()],
        }];
        let err = check_seen_lines(&snap, &p(), &ins).unwrap_err();
        assert!(
            matches!(err, MismatchError::UnseenAnchor { line: 3, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn empty_seen_lines_rejects_every_anchor() {
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, "l1\nl2\n", []).unwrap();
        let snap = store.by_tag(&key, tag).unwrap();
        // No source lines were displayed, so every anchored edit requires a reread.
        assert!(check_seen_lines(&snap, &p(), &swap(2, "x")).is_err());
    }

    #[test]
    fn recovery_key_is_canonical_not_raw_spelling() {
        let mut store = SnapshotStore::new();
        // Record under the canonical key, exactly as the recording path does.
        let canonical = super::super::normalize_path_key(&p());
        let snapshot = "line1\nTARGET\nline3\n";
        let tag = store.record(&canonical, snapshot, []).unwrap();

        // Recover using a differently-spelled path that canonicalizes to the
        // same key. A raw `to_string_lossy` key ("./recovery_fixture.rs") would
        // miss the recorded canonical key and fail recovery.
        let raw_spelling = PathBuf::from("./recovery_fixture.rs");
        assert_ne!(
            raw_spelling.to_string_lossy(),
            canonical,
            "raw spelling must differ from the canonical key for this test to bite"
        );
        let (recovered, _) = try_recover(&store, &raw_spelling, tag, &swap(2, "CHANGED"), snapshot)
            .expect("canonical key lookup recovers despite raw path spelling");
        assert_eq!(recovered, "line1\nCHANGED\nline3\n");
    }

    #[test]
    fn gated_apply_enforces_seen_lines_then_applies() {
        let snap = Snapshot {
            path: "g.rs".into(),
            text: "l1\nl2\nl3\n".into(),
            tag: 0,
            recorded_at: 1,
            seen_lines: [1, 2].into_iter().collect(),
        };

        // An edit on an unseen line is rejected by the composed gate, naming the
        // displayed range and the smallest re-read that covers line 3.
        let err = gated_apply(&snap, &p(), &swap(3, "x")).unwrap_err();
        assert_eq!(
            err,
            EditError::Mismatch(MismatchError::UnseenAnchor {
                path: "g.rs".into(),
                line: 3,
                displayed: vec![(1, 2)],
                reread_lo: 1,
                reread_hi: 3,
                reads: Vec::new(),
            })
        );

        // An edit on a seen line passes the gate and applies to snapshot text.
        let result = gated_apply(&snap, &p(), &swap(2, "CHANGED")).unwrap();
        assert_eq!(result.text, "l1\nCHANGED\nl3\n");
    }

    #[test]
    fn reread_span_keeps_anchor_start_when_anchor_precedes_distant_range() {
        // Anchor before the range and wider than the cap: the whole anchor must
        // survive. Before the `.max(a_hi)` clamp this returned (1, 60) and
        // dropped anchor lines 61-200.
        let (lo, hi) = reread_span((1, 200), &[(250, 260)], 300);
        assert_eq!((lo, hi), (1, 200));
        // Narrow anchor: the cap trims the range side, never the anchor.
        let (lo, hi) = reread_span((1, 5), &[(200, 300)], 500);
        assert_eq!((lo, hi), (1, 60));
    }

    #[test]
    fn reread_span_covers_anchor_when_region_exceeds_cap_after_range() {
        let (lo, hi) = reread_span((100, 200), &[(1, 10)], 300);
        assert!(
            lo <= 100 && 100 <= hi,
            "reread span ({lo},{hi}) must cover anchor line 100"
        );
    }

    #[test]
    fn replace_text_span_overlapping_seen_lines_applies_but_disjoint_is_rejected() {
        let lines: Vec<String> = (1..=1000).map(|i| format!("line{i}")).collect();
        let text = lines.join("\n") + "\n";
        let snap = Snapshot {
            path: "big.rs".into(),
            text,
            tag: 0,
            recorded_at: 1,
            seen_lines: (886u32..=897).collect(),
        };

        // Span 897-898 overlaps the seen set on line 897 → tolerant gate applies.
        let ok_ops = vec![Op::TextSwap {
            old: "line897\nline898".into(),
            new: "R897\nR898".into(),
        }];
        let applied = gated_apply(&snap, &p(), &ok_ops).expect("overlapping span applies");
        assert!(
            applied.text.contains("R897\nR898"),
            "the overlapping edit must land"
        );

        // Span 898-899 shares no seen line → the drift-path gate rejects it,
        // naming the displayed range and the smallest covering re-read.
        let rej_ops = vec![Op::TextSwap {
            old: "line898\nline899".into(),
            new: "X".into(),
        }];
        let s = check_seen_lines(&snap, &p(), &rej_ops)
            .unwrap_err()
            .to_string();
        assert!(s.contains("displayed: 886-897"), "{s}");
        assert!(s.contains("Re-read big.rs#886-899"), "{s}");
    }

    #[test]
    fn replace_text_span_ending_in_newline_does_not_count_phantom_next_line() {
        // `old` ending in "\n" resolves to a byte span whose exclusive end sits
        // at the start of the NEXT line. The gate must attribute the span to the
        // line whose content it replaces, not the phantom next line — otherwise
        // a swap of an unseen line 5 slips through because a seen line 6 appears
        // to overlap.
        let text = (1..=10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let seen_six = Snapshot {
            path: "nl.rs".into(),
            text: text.clone(),
            tag: 0,
            recorded_at: 1,
            seen_lines: [6u32].into_iter().collect(),
        };
        // Only line 6 was displayed; the swap replaces line 5's content → reject.
        let ops = vec![Op::TextSwap {
            old: "l5\n".into(),
            new: "X\n".into(),
        }];
        let err = check_seen_lines(&seen_six, &p(), &ops).unwrap_err();
        assert!(
            matches!(err, MismatchError::UnseenAnchor { line: 5, .. }),
            "a trailing-newline span must attribute to its content line, got {err:?}"
        );

        // With line 5 itself seen, the same swap passes the tolerant gate.
        let seen_five = Snapshot {
            seen_lines: [5u32].into_iter().collect(),
            ..seen_six
        };
        assert!(
            check_seen_lines(&seen_five, &p(), &ops).is_ok(),
            "the swap must apply when its real content line was displayed"
        );
    }

    #[test]
    fn line_op_just_past_seen_range_names_range_and_adjacent_reread() {
        let snap = Snapshot {
            path: "f.rs".into(),
            text: "l1\nl2\nl3\nl4\nl5\nl6\nl7\n".into(),
            tag: 0,
            recorded_at: 1,
            seen_lines: (1u32..=5).collect(),
        };
        // A line op stays strict — line 6 was never displayed.
        let err = check_seen_lines(&snap, &p(), &swap(6, "x")).unwrap_err();
        let s = err.to_string();
        assert!(s.contains("line 6 was never displayed"), "{s}");
        assert!(s.contains("displayed: 1-5"), "{s}");
        assert!(s.contains("Re-read f.rs#1-6"), "{s}");
    }

    #[test]
    fn two_displayed_ranges_pick_nearest_and_cap_reread_at_sixty() {
        let total = 4000u32;
        let text = (1..=total)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let mut seen: Vec<u32> = (2655..=2700).collect();
        seen.extend(3250..=3270);
        let snap = Snapshot {
            path: "f.rs".into(),
            text,
            tag: 0,
            recorded_at: 1,
            seen_lines: seen.into_iter().collect(),
        };
        let err = check_seen_lines(&snap, &p(), &swap(2823, "x")).unwrap_err();
        let s = err.to_string();
        assert!(s.contains("displayed: 2655-2700, 3250-3270"), "{s}");
        // Nearest range is 2655-2700; the naive join 2655-2823 exceeds 60 lines,
        // so the window keeps the anchor and trims the low side to 2764-2823.
        assert!(s.contains("Re-read f.rs#2764-2823"), "{s}");
    }

    #[test]
    fn gate_skips_on_lowering_failure_so_apply_surfaces_real_error() {
        let snap = Snapshot {
            path: "g.rs".into(),
            text: "l1\nl2\n".into(),
            tag: 0,
            recorded_at: 1,
            seen_lines: [1].into_iter().collect(),
        };
        // REM combined with another op fails lowering (FileOpConflict). The
        // gate must not misreport that as UnseenAnchor { line: 0 }.
        let mut ops = vec![Op::Rem];
        ops.extend(swap(1, "x"));

        assert!(check_seen_lines(&snap, &p(), &ops).is_ok());
        let err = gated_apply(&snap, &p(), &ops).unwrap_err();
        assert_eq!(err, EditError::Apply(ApplyError::FileOpConflict));
    }

    fn snap_with_seen(text: &str, seen: &[u32]) -> Snapshot {
        Snapshot {
            path: "g.rs".into(),
            text: text.into(),
            tag: 0,
            recorded_at: 1,
            seen_lines: seen.iter().copied().collect(),
        }
    }

    fn all_foo(count: Option<usize>) -> Vec<Op> {
        vec![Op::TextSwapAll {
            old: "foo".into(),
            new: "bar".into(),
            count,
        }]
    }

    #[test]
    fn all_gate_rejects_when_any_occurrence_is_unseen() {
        let snap = snap_with_seen("foo\nmid\nfoo\n", &[1, 2]);
        let err = gated_apply(&snap, &p(), &all_foo(None)).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { line, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!(line, 3, "must name the unseen occurrence's line");
    }

    #[test]
    fn all_gate_names_one_read_line_per_unseen_occurrence() {
        // Occurrences 70 lines apart sit past the old 60-line re-read window.
        let text = format!(
            "foo\n{}foo\n{}foo\n",
            "mid\n".repeat(69),
            "mid\n".repeat(69)
        );
        let snap = snap_with_seen(&text, &[1]);
        let err = gated_apply(&snap, &p(), &all_foo(None)).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { line, reads, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!(line, 71);
        assert_eq!(reads, vec![(71, 71), (141, 141)]);
    }

    #[test]
    fn merge_ranges_joins_near_ranges_and_caps_the_batch() {
        assert_eq!(
            merge_ranges(vec![(12, 12), (1, 2), (5, 6), (30, 31)]),
            vec![(1, 6), (12, 12), (30, 31)]
        );
        let spread: Vec<(u32, u32)> = (0..25).map(|i| (i * 100, i * 100)).collect();
        let merged = merge_ranges(spread);
        assert_eq!(merged.len(), MAX_READ_RANGES);
        assert_eq!((merged[0].0, merged[MAX_READ_RANGES - 1].1), (0, 2400));
    }

    #[test]
    fn all_gate_accepts_when_every_occurrence_is_seen() {
        let snap = snap_with_seen("foo\nmid\nfoo\n", &[1, 3]);
        let r = gated_apply(&snap, &p(), &all_foo(Some(2))).expect("apply");
        assert_eq!(r.text, "bar\nmid\nbar\n");
    }

    #[test]
    fn all_replay_on_live_never_applies_unseen_anchor() {
        // Snapshot is not head; live has equal line count and identical anchor
        // lines, but line 3 was never displayed under the snapshot.
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, "foo\nmid\nfoo\n", [1]).unwrap();
        store.record(&key, "foo\nmid2\nfoo\n", [1, 3]).unwrap();
        let live = "foo\nmid2\nfoo\n";
        let err = try_recover(&store, &p(), tag, &all_foo(None), live).unwrap_err();
        assert!(
            matches!(err, MismatchError::Drift { .. }),
            "unseen occurrence must reject as drift: {err:?}"
        );
    }
    const RW_SRC: &str = "fn a() {\n    foo(1);\n}\nfn b() {\n    foo(2);\n}\n";

    fn rewrite_foo(count: Option<usize>) -> Vec<Op> {
        vec![Op::Rewrite {
            pattern: "foo($A)".into(),
            rewrite: "bar($A)".into(),
            count,
        }]
    }

    #[test]
    fn rewrite_gate_rejects_when_any_match_is_unseen() {
        let snap = snap_with_seen(RW_SRC, &[1, 2, 3]);
        let err = gated_apply(&snap, &p(), &rewrite_foo(None)).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { line, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!(line, 5, "must name the first unseen match's line");
    }

    #[test]
    fn rewrite_gate_rejection_names_full_span_reads() {
        let src = "fn a() {\n    foo(1);\n}\nfn b() {\n    foo(\n        2,\n    );\n}\n";
        let snap = snap_with_seen(src, &[1, 2, 3]);
        let err = gated_apply(&snap, &p(), &rewrite_foo(None)).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { line, reads, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        // A rewrite must see every line of each match, so each read is a full span.
        assert_eq!((line, reads), (5, vec![(5, 7)]));
    }

    #[test]
    fn rewrite_with_many_matches_names_merged_reads() {
        let text = "fn a() { foo(1); }\n".repeat(1001);
        let snap = snap_with_seen(&text, &[1]);
        let err = gated_apply(&snap, &p(), &rewrite_foo(None)).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { reads, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!(reads, vec![(2, 1001)]);
    }

    #[test]
    fn single_text_swap_rejection_keeps_the_reread() {
        let snap = snap_with_seen("foo\nmid\nbar\n", &[1]);
        let ops = vec![Op::TextSwap {
            old: "bar".into(),
            new: "baz".into(),
        }];
        let err = check_seen_lines(&snap, &p(), &ops).unwrap_err();
        let MismatchError::UnseenAnchor { reads, .. } = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert!(
            reads.is_empty(),
            "a single swap keeps the bounded re-read hint"
        );
    }

    fn text_swap(old: &str, new: &str) -> Vec<Op> {
        vec![Op::TextSwap {
            old: old.into(),
            new: new.into(),
        }]
    }

    #[test]
    fn gated_apply_exempts_an_exact_unique_replace_text_on_an_unseen_line() {
        let snap = snap_with_seen("foo\nmid\nbar\n", &[1]);
        let r = gated_apply(&snap, &p(), &text_swap("bar", "baz"))
            .expect("an exact unique match applies without a displayed line");
        assert_eq!(r.text, "foo\nmid\nbaz\n");
        assert!(!r.normalized_swap);
    }

    #[test]
    fn gated_apply_keeps_the_gate_for_a_normalized_replace_text_on_an_unseen_line() {
        let snap = snap_with_seen("foo\nmid\nlet  x = 1;\n", &[1]);
        let err = gated_apply(&snap, &p(), &text_swap("let x = 1;", "let x = 2;")).unwrap_err();
        assert!(
            matches!(
                err,
                EditError::Mismatch(MismatchError::UnseenAnchor { line: 3, .. })
            ),
            "a whitespace-normalized match must stay gated: {err:?}"
        );
    }

    #[test]
    fn gated_apply_rejects_an_ambiguous_replace_text() {
        let snap = snap_with_seen("foo\nmid\nfoo\n", &[2]);
        let err = gated_apply(&snap, &p(), &text_swap("foo", "bar")).unwrap_err();
        assert!(
            matches!(err, EditError::Apply(ApplyError::TextAmbiguous { .. })),
            "{err:?}"
        );
    }

    #[test]
    fn gated_apply_keeps_the_gate_for_count_one_on_an_unseen_line() {
        let snap = snap_with_seen("foo\nmid\nbar\n", &[1]);
        let ops = vec![Op::TextSwapAll {
            old: "bar".into(),
            new: "baz".into(),
            count: Some(1),
        }];
        let err = gated_apply(&snap, &p(), &ops).unwrap_err();
        assert!(
            matches!(
                err,
                EditError::Mismatch(MismatchError::UnseenAnchor { line: 3, .. })
            ),
            "{err:?}"
        );
    }

    #[test]
    fn gated_apply_keeps_the_gate_for_a_line_op_beside_an_exempt_replace_text() {
        let snap = snap_with_seen("foo\nmid\nbar\n", &[1]);
        let mut ops = text_swap("bar", "baz");
        ops.extend(swap(2, "x"));
        let err = gated_apply(&snap, &p(), &ops).unwrap_err();
        assert!(
            matches!(
                err,
                EditError::Mismatch(MismatchError::UnseenAnchor { line: 2, .. })
            ),
            "{err:?}"
        );
    }

    #[test]
    fn rewrite_gate_accepts_when_every_match_is_seen() {
        let snap = snap_with_seen(RW_SRC, &[2, 5]);
        let r = gated_apply(&snap, &p(), &rewrite_foo(Some(2))).expect("apply");
        assert_eq!(
            r.text,
            "fn a() {\n    bar(1);\n}\nfn b() {\n    bar(2);\n}\n"
        );
    }

    #[test]
    fn rewrite_replay_on_live_never_applies_unseen_match() {
        // The snapshot displayed only the first match; live differs on a line
        // next to it, so the merge conflicts and only the chain replay could
        // apply the rewrite. It must refuse the unseen second match.
        let mut store = SnapshotStore::new();
        let key = p().to_string_lossy().into_owned();
        let tag = store.record(&key, RW_SRC, [1, 2]).unwrap();
        let live = "fn a() {\n    foo(1);\n} // z\nfn b() {\n    foo(2);\n}\n";
        store.record(&key, live, [1, 2, 3]).unwrap();
        let err = try_recover(&store, &p(), tag, &rewrite_foo(None), live).unwrap_err();
        assert!(
            matches!(err, MismatchError::Drift { .. }),
            "unseen match must reject as drift: {err:?}"
        );
    }

    #[test]
    fn rewrite_gate_rejects_multiline_capture_with_unseen_interior() {
        let src = "fn a() {\n    x();\n    y();\n    z();\n}\n";
        let snap = snap_with_seen(src, &[1]);
        let ops = vec![Op::Rewrite {
            pattern: "fn a() { $$$B }".into(),
            rewrite: "fn a() {}".into(),
            count: None,
        }];
        let err = gated_apply(&snap, &p(), &ops).unwrap_err();
        let EditError::Mismatch(MismatchError::UnseenAnchor { line, .. }) = err else {
            panic!("expected UnseenAnchor, got {err:?}");
        };
        assert_eq!(line, 2, "must name the first unseen line of the match");
    }

    #[test]
    fn rewrite_gate_accepts_multiline_match_when_every_line_is_seen() {
        let src = "fn a() {\n    x();\n    y();\n}\n";
        let snap = snap_with_seen(src, &[1, 2, 3, 4]);
        let ops = vec![Op::Rewrite {
            pattern: "fn a() { $$$B }".into(),
            rewrite: "fn a() {}".into(),
            count: None,
        }];
        let r = gated_apply(&snap, &p(), &ops).expect("apply");
        assert_eq!(r.text, "fn a() {}\n");
    }
}
