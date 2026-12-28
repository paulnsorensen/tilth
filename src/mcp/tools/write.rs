//! `tilth_write` — apply a JSON `edits` array of whole-file-tag sections.
//!
//! The tool takes an `edits` JSON array of `{path, tag?, ops}` section objects
//! ([`crate::edit::json`] lowers them into the grammar-independent
//! [`crate::edit::parser`] `Section`/`Op` types). Each
//! section is resolved to a confined path, verified against the whole-file tag
//! recorded by the read that displayed it, and applied — with 3-way-merge
//! recovery when the live file has drifted since that read. `REM`/`MV` file ops
//! and tagless `[path]` seed-creates are handled here; egress always flows
//! through the seen-lines-gated apply / recover entrypoints, never raw
//! `apply_ops`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use crate::cache::OutlineCache;
use crate::edit::apply::{ApplyError, FileOp, Written};
use crate::edit::json::{lower_edits, teaching_error_for_string};
use crate::edit::mismatch::MismatchError;
use crate::edit::parser::{Cursor, Op, Section};
use crate::edit::recovery::{
    check_seen_lines, current_match_ranges, gated_apply, tagless_read, try_recover,
    unseen_anchor_lines, unseen_match_spans, EditError, TaglessRead,
};
use crate::edit::snapshots::{Snapshot, SnapshotStore};
use crate::edit::tag::{compute_file_hash, format_header};
use crate::error::TilthError;
#[cfg(test)]
use crate::index::bloom::BloomFilterCache;
use crate::session::Session;

/// Extract and validate the top-level `tool_write` arguments: the lowered
/// `{path, tag?, ops}` sections, the anchoring `cwd`, and the `diff` flag.
/// A string `edits` (legacy `[path#TAG]` blob or a double-encoded array) is
/// rejected with a teaching error that shows the corrected JSON form.
fn parse_write_args(args: &Value) -> Result<(Vec<Section>, &Path, bool), String> {
    let edits_val = args.get("edits").ok_or(
        "missing required parameter: edits (JSON array of {path, tag?, ops} section objects)",
    )?;
    if let Some(s) = edits_val.as_str() {
        return Err(teaching_error_for_string(s));
    }

    let show_diff = args
        .get("diff")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let cwd = super::require_cwd(args)?;

    // `lower_edits` enforces the 50-section batch cap up front (before lowering).
    let sections = lower_edits(edits_val)?;
    if sections.is_empty() {
        return Err("edits array contained no sections".into());
    }

    Ok((sections, cwd, show_diff))
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Default)]
pub(in crate::mcp) struct WriteProgress {
    // Edits published to a source whose rename has not succeeded.
    edited_move_sources: std::sync::Mutex<Vec<PathBuf>>,
    #[cfg(test)]
    before_move_rename: Option<Box<dyn Fn() + Send + Sync>>,
}

impl WriteProgress {
    pub(in crate::mcp) fn append_timeout_context(&self, message: &mut String) {
        let sources = self.edited_move_sources.lock().unwrap().clone();
        for source in sources {
            let _ = write!(
                message,
                "\n{} was edited; check both paths before retrying the move.",
                source.display()
            );
        }
    }
}
#[cfg(test)]
impl WriteProgress {
    pub(in crate::mcp) fn with_before_move_rename(hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            before_move_rename: Some(Box::new(hook)),
            ..Self::default()
        }
    }
}
#[cfg(test)]
pub(crate) fn tool_write(
    args: &Value,
    session: &Session,
    _bloom: &Arc<BloomFilterCache>,
    cache: &OutlineCache,
) -> Result<String, String> {
    let deadline = Instant::now().checked_add(crate::timeout::request_timeout());
    tool_write_until(args, session, cache, deadline, &WriteProgress::default())
}

pub(crate) fn tool_write_until(
    args: &Value,
    session: &Session,
    cache: &OutlineCache,
    deadline: Option<Instant>,
    progress: &WriteProgress,
) -> Result<String, String> {
    let (sections, cwd, show_diff) = parse_write_args(args)?;
    let _display_base = crate::format::set_display_base(cwd);

    let ctx = SectionCtx {
        deadline,
        progress,
        cwd,
        session,
        cache,
        show_diff,
        shown: RefCell::new(None),
    };
    let mut results: Vec<String> = Vec::with_capacity(sections.len());
    let mut shown: Vec<(usize, Shown)> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut any_ok = false;
    for section in &sections {
        let result = ctx
            .check_deadline()
            .map_err(|e| error_block(Path::new(&section.path), &e))
            .and_then(|()| apply_section(section, &ctx, &mut seen_paths));
        match result {
            Ok(block) => {
                any_ok = true;
                results.push(block);
            }
            Err(block) => results.push(block),
        }
        if let Some(refusal) = ctx.shown.take() {
            shown.push((results.len() - 1, refusal));
        }
    }
    settle_shown(&mut results, shown, session);
    let joined = results.join(SECTION_SEPARATOR);
    // Surface `isError: true` only when EVERY section failed — a mixed call
    // keeps `isError: false` with per-section `error:` lines. All-failed calls
    // were previously invisible to dashboards that key on the MCP error flag.
    if any_ok {
        Ok(joined)
    } else {
        Err(joined)
    }
}

/// The separator between the section blocks of a `tilth_write` response.
const SECTION_SEPARATOR: &str = "\n\n---\n\n";

/// Record the printed lines of each refusal in `shown` as displayed, in the
/// store that reads use, so that the same call applies, also from a resumed
/// tilth process. A host shows no text past its limit, so while the response
/// does not fit, the last printed refusal reverts to its plain form and
/// records nothing. A file over the tag cap mints no tag and reverts too.
fn settle_shown(results: &mut [String], mut shown: Vec<(usize, Shown)>, session: &Session) {
    if shown.is_empty() {
        return;
    }
    let limit = super::read::HOST_VISIBLE_MAX - super::read::HOST_CAP_RESERVE;
    while super::read::escaped_len(&results.join(SECTION_SEPARATOR)) > limit {
        let Some((i, refusal)) = shown.pop() else {
            break;
        };
        results[i] = refusal.fallback;
    }
    // A refusal promises a hold, so none may exceed what the session keeps.
    // The sections of one call never evict each other.
    let (mut count, mut bytes) = (0, 0);
    for (i, refusal) in shown {
        let size = crate::session::held_size(&refusal.section);
        if count >= crate::session::MAX_HELD_EDITS
            || bytes + size > crate::session::MAX_HELD_BYTES
            || session
                .record_snapshot(&refusal.path, &refusal.text, refusal.lines)
                .is_none()
        {
            results[i] = refusal.fallback;
        } else {
            count += 1;
            bytes += size;
            let key = crate::edit::normalize_path_key(&refusal.path);
            session.hold_edit(&key, refusal.hold, refusal.tag, refusal.section);
        }
    }
}

/// Shared per-call context threaded through the section pipeline: the caller's
/// cwd (anchor root for relative paths), the session store, the diff flag, and
/// the printed unseen-match refusal of the current section, if any.
struct SectionCtx<'a> {
    deadline: Option<Instant>,
    progress: &'a WriteProgress,
    cwd: &'a Path,
    session: &'a Session,
    cache: &'a OutlineCache,
    show_diff: bool,
    shown: RefCell<Option<Shown>>,
}

impl SectionCtx<'_> {
    fn check_deadline(&self) -> Result<(), TilthError> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(TilthError::EditRejected(
                "write request timed out; retry the edit".into(),
            ));
        }
        Ok(())
    }
}

/// A refusal that printed its unseen matches. Its lines count as displayed
/// only after [`settle_shown`] knows that the whole response fits what the
/// host shows.
struct Shown {
    path: PathBuf,
    text: String,
    lines: Vec<u32>,
    /// The refused section, which [`settle_shown`] holds for a confirm.
    section: Section,
    tag: u16,
    /// The id of the hold that the refusal printed.
    hold: u32,
    /// The section block with the plain refusal, for when the lines cannot
    /// count as displayed.
    fallback: String,
}

/// Resolve, confine, verify, apply, and commit one `[path#TAG]` section. Always
/// returns a `## <path>` Markdown block, `Ok` on success and `Err` on failure —
/// one failed section never aborts the others, and the variant lets the caller
/// decide the all-failed MCP `isError` flag.
fn apply_section(
    section: &Section,
    ctx: &SectionCtx,
    seen_paths: &mut HashSet<String>,
) -> Result<String, String> {
    let raw = &section.path;
    let path = match super::resolve_anchored(std::path::Path::new(raw), ctx.cwd) {
        Ok(p) => p,
        Err(e) => return Err(format!("## {raw}\nerror: {e}")),
    };
    // Key the duplicate-path guard on the canonical key so `src/a.rs` and
    // `src/./a.rs` collide, preserving the one-section-per-file invariant.
    if !seen_paths.insert(crate::edit::normalize_path_key(&path)) {
        return Err(format!(
            "## {}\nerror: duplicate path in this call — group all ops for a file under one section",
            crate::format::display_path(&path)
        ));
    }

    match commit_section(section, &path, ctx) {
        Ok(block) => Ok(block),
        Err(e) => Err(error_block(&path, &e)),
    }
}

fn error_block(path: &Path, e: &TilthError) -> String {
    format!("## {}\nerror: {e}", crate::format::display_path(path))
}

/// The per-section egress: read live content, verify/recover against the tag,
/// carry out any file op, write, and record the fresh snapshot.
fn commit_section(section: &Section, path: &Path, ctx: &SectionCtx) -> Result<String, TilthError> {
    if section.ops.iter().any(|op| matches!(op, Op::Create { .. })) && section.tag.is_some() {
        return Err(TilthError::EditRejected(format!(
            "create_file requires a tagless section for a new file: {} — drop the tag to create a new file, or use replace_text, rewrite, or replace to edit an existing one",
            crate::format::display_path(path)
        )));
    }
    let session = ctx.session;
    // A confirmation may itself move a file. Use its operations for both
    // locking and execution, and restore the hold if preparation fails.
    ctx.check_deadline()?;
    let held = section
        .hold
        .map(|id| {
            let key = crate::edit::normalize_path_key(path);
            ctx.check_deadline()?;
            take_held(id, &key, path, session).map(|(tag, edit)| (key, id, tag, edit))
        })
        .transpose()?;
    let section = held.as_ref().map_or(section, |(_, _, _, edit)| edit);
    let prepare = || {
        let dest = if section.ops.iter().any(|op| matches!(op, Op::Mv { .. })) {
            match FileOp::from_ops(&section.ops).map_err(EditError::Apply)? {
                Some(FileOp::Move(dest)) => Some(dest),
                _ => None,
            }
        } else {
            None
        };
        let locks = super::write_lock::acquire(path, dest.as_deref(), ctx.cwd, ctx.deadline)?;
        ctx.check_deadline()?;
        let live = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if section.tag.is_some() {
                    return Err(TilthError::NotFound {
                        path: path.to_path_buf(),
                        suggestion: None,
                    });
                }
                String::new()
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(TilthError::PermissionDenied {
                    path: path.to_path_buf(),
                });
            }
            Err(e) => {
                return Err(TilthError::IoError {
                    path: path.to_path_buf(),
                    source: e,
                });
            }
        };
        ctx.check_deadline()?;
        Ok((locks, live))
    };
    let (locks, live) = match prepare() {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some((key, id, tag, edit)) = held {
                session.hold_edit(&key, id, tag, edit);
            }
            return Err(error);
        }
    };

    if held
        .as_ref()
        .is_some_and(|(_, _, tag, _)| compute_file_hash(&live) != *tag)
    {
        return Err(TilthError::EditRejected(format!(
            "Edit rejected for {}: the file changed since the held edit was refused, so \
             nothing was written. Read the lines to edit and send the edit again.",
            crate::format::display_path(path)
        )));
    }

    let section = fill_live_tag(section, path, session, &live);
    let section: &Section = &section;
    let (new_text, file_op, normalized, written) =
        resolve_edit(section, path, session, &live, ctx.cwd)
            .map_err(|e| show_unseen_matches(e, section, path, &live, ctx))?;

    // Nested matches that an outer op consumed, for every receipt below.
    let nested = if written.is_some() {
        crate::edit::apply::nested_drops(path, &live, &section.ops)
    } else {
        Vec::new()
    };

    // File ops take precedence over an in-place write.
    if let Some(op) = file_op {
        let mut block = commit_file_op(&op, path, &new_text, &live, normalized, ctx)?;
        push_nested_notes(&mut block, &nested);
        return Ok(block);
    }

    // No-op guard: nothing changed.
    if new_text == live {
        let mut block = format!(
            "## {}\nno change (edit was a no-op)",
            crate::format::display_path(path)
        );
        push_nested_notes(&mut block, &nested);
        return Ok(block);
    }

    ctx.check_deadline()?;
    crate::util::atomic_write_bytes(path, new_text.as_bytes()).map_err(|e| {
        TilthError::IoError {
            path: path.to_path_buf(),
            source: e,
        }
    })?;
    // `update_after_write` consumes the raw spelling; evict only its alias.
    ctx.cache.invalidate_alias(path, &canonical_or_raw(path));
    ctx.cache.update_after_write(path, &live, &new_text);
    session.record_read(path);
    // A write with no drift proves only that the tag matched the live file.
    // Lines that the agent never authored or saw can still sit in it, so the
    // file keeps counting as the agent's own only while it matched the digest
    // that the session tracked before this write.
    let key = crate::edit::normalize_path_key(path);
    if written.is_some() {
        session.refresh_written(&key, &live, &new_text);
    } else {
        session.forget_written(&key);
    }

    let (summary, mut seen_lines) = summarize_changes(&live, &new_text, written.as_ref());
    seen_lines.extend(carried_seen_lines(
        section, path, session, &live, &new_text, ctx.cwd,
    ));
    let new_tag = session.record_write_snapshot(path, &new_text, seen_lines);
    drop(locks);

    // Decision 5: when the exact `old` failed and the whitespace-normalized
    // fallback landed the swap, say so on the status line so the model knows its
    // `old` did not match byte-for-byte.
    let status = if normalized {
        "applied (matched with whitespace normalization)"
    } else {
        "applied"
    };
    let mut block = format!("## {}\n{status}", crate::format::display_path(path));
    match new_tag {
        Some(tag) => {
            let header = format_header(&crate::format::display_path(path), tag);
            let _ = write!(block, "\n{header}");
            if !summary.is_empty() {
                let _ = write!(block, "\n{summary}");
            }
        }
        // Over the per-file snapshot cap: no tag minted. Mirror the read side's
        // note so the model knows why it cannot re-anchor a follow-up edit.
        None => {
            let _ = write!(
                block,
                "\n# {} (too large to tag; edits cannot be tag-verified)",
                crate::format::display_path(path)
            );
        }
    }
    push_nested_notes(&mut block, &nested);
    if ctx.show_diff {
        block.push_str(&render_bounded_diff(Some(&live), &new_text));
    }
    Ok(block)
}

/// Append one line per nested match that an outer op consumed.
fn push_nested_notes(block: &mut String, nested: &[(usize, usize, usize)]) {
    for &(op, dropped, outer) in nested {
        let noun = if dropped == 1 { "match" } else { "matches" };
        let _ = write!(
            block,
            "\n{dropped} nested {noun} of op {} left to op {}",
            op + 1,
            outer + 1
        );
    }
}

/// The held section with each relative `move_file` destination resolved
/// against the refusing call's cwd, so a confirm from another cwd writes to
/// the same place.
fn anchor_destinations(section: &Section, cwd: &Path) -> Section {
    let mut held = section.clone();
    for op in &mut held.ops {
        if let Op::Mv { dest } = op {
            if let Ok(abs) = super::resolve_anchored(Path::new(dest.as_str()), cwd) {
                *dest = abs.to_string_lossy().into_owned();
            }
        }
    }
    held
}

/// The provenance-teaching message for a `replace_text` `old` that did not
/// match against `path` under `tag` (decision 4 / ADR-005).
fn text_unmatched_message(path: &Path, tag: u16, preview: &str) -> String {
    format!(
        "text to replace was not found; copy old verbatim from the numbered lines of \
         {} — do not retype it from memory or shell output (preview: {preview})",
        format_header(&crate::format::display_path(path), tag)
    )
}

/// Enrich a `replace_text` no-match into decision 4's provenance-teaching error;
/// every other edit failure keeps its own already-actionable message. The tag is
/// the section's whole-file tag — always present when a `replace_text` reaches
/// the matcher, since a tagless text swap either takes the live tag in
/// [`fill_live_tag`] or is rejected in [`resolve_edit`].
fn map_edit_error(e: EditError, path: &Path, tag: u16) -> TilthError {
    if let EditError::Apply(ApplyError::TextUnmatched { preview }) = &e {
        return TilthError::EditRejected(text_unmatched_message(path, tag, preview));
    }
    e.into()
}

/// Consume a held section once. The caller checks its original tag under lock.
fn take_held(
    id: u32,
    key: &str,
    path: &Path,
    session: &Session,
) -> Result<(u16, Section), TilthError> {
    let p = crate::format::display_path(path);
    session.take_held_edit(key, id).ok_or_else(|| {
        TilthError::EditRejected(format!(
            "Edit rejected for {p}: held edit expired; resend the section. No held edit {} \
             exists for this file (it was used, dropped, or never made), so nothing was written.",
            crate::edit::tag::format_hold(id)
        ))
    })
}

/// Turn a refusal whose only reason is unseen `rewrite` or `replace_text
/// all|count` matches, or unseen anchor lines, into one that prints each
/// line as `N:content` under `[path#TAG]`. Once those lines count as
/// displayed, the same call applies, and so does an empty-ops section that
/// sends the hold token the refusal prints as its `tag`: [`settle_shown`]
/// records the lines and holds the section after the whole response is built.
/// Every other refusal, a drifted or tag-collided section included, passes
/// through unchanged.
fn show_unseen_matches(
    e: TilthError,
    section: &Section,
    path: &Path,
    live: &str,
    ctx: &SectionCtx,
) -> TilthError {
    let Some(tag) = section.tag.filter(|&tag| tag == compute_file_hash(live)) else {
        return e;
    };
    let key = crate::edit::normalize_path_key(path);
    let Some(snap) = gate_snapshot(ctx.session, &key, tag, live, ctx.cwd) else {
        return e;
    };
    let multi_match = section
        .ops
        .iter()
        .any(|op| matches!(op, Op::TextSwapAll { .. } | Op::Rewrite { .. }));
    let (lines, what) = if let Some(spans) = multi_match
        .then(|| unseen_match_spans(&snap, path, &section.ops))
        .flatten()
    {
        let mut lines: Vec<u32> = spans.iter().flat_map(|&(lo, hi)| lo..=hi).collect();
        lines.sort_unstable();
        lines.dedup();
        let what = match spans.len() {
            1 => "1 match was".to_string(),
            n => format!("{n} matches were"),
        };
        (lines, what)
    } else if let Some(lines) = unseen_anchor_lines(&snap, path, &section.ops) {
        let what = match lines.len() {
            1 => "1 line was".to_string(),
            n => format!("{n} lines were"),
        };
        (lines, what)
    } else {
        return e;
    };
    // Only lines of the file are shown, and only those count as displayed.
    let total = u32::try_from(live.lines().count()).unwrap_or(u32::MAX);
    let lines: Vec<u32> = lines
        .into_iter()
        .filter(|&n| (1..=total).contains(&n))
        .collect();
    if lines.is_empty() {
        return e;
    }
    let rows: Vec<&str> = live.split('\n').collect();
    let p = crate::format::display_path(path);
    let hold = ctx.session.next_hold_id();
    let token = crate::edit::tag::format_hold(hold);
    let confirm = serde_json::json!({"path": p, "tag": token, "ops": []});
    let mut out = format!(
        "Edit rejected for {p}: {what} never displayed under this tag, so nothing was \
         written. The lines below are the read of them, and they now count as displayed. \
         The server holds your edit as {token}: send the section {confirm} to apply it once, \
         while the file stays as it is. Send the same call again unchanged also works.\n{}",
        format_header(&p, tag)
    );
    for &n in &lines {
        let row = (n as usize)
            .checked_sub(1)
            .and_then(|i| rows.get(i))
            .copied()
            .unwrap_or_default();
        let _ = write!(out, "\n{n}:{}", row.strip_suffix('\r').unwrap_or(row));
    }
    ctx.shown.replace(Some(Shown {
        path: path.to_path_buf(),
        text: live.to_string(),
        lines,
        section: anchor_destinations(section, ctx.cwd),
        tag,
        hold,
        fallback: error_block(path, &e),
    }));
    TilthError::EditRejected(out)
}

/// The edited text, any file op, whether a `replace_text` resolved through
/// whitespace normalization, and the lines the apply wrote. The last is `None`
/// after a 3-way merge, which cannot say where this section's lines landed.
type Resolved = (String, Option<FileOp>, bool, Option<Written>);

fn has_text_op(ops: &[Op]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::TextSwap { .. } | Op::TextSwapAll { .. } | Op::Rewrite { .. }
        )
    })
}

/// True when an op targets a line: a line edit, a block edit, or an insert
/// before or after a line. File ops and head or tail inserts target no line.
fn has_line_anchor(ops: &[Op]) -> bool {
    ops.iter().any(|op| match op {
        Op::Swap { .. } | Op::Del { .. } | Op::Block { .. } => true,
        Op::Ins { cursor, .. } => matches!(cursor, Cursor::Pre(_) | Cursor::Post(_)),
        _ => false,
    })
}

/// Give a tagless text or line-anchored section the live tag when this
/// session already displayed the live content. The server holds that tag, so
/// a rejection that asks the agent to resend it only costs a round trip. The
/// filled section then takes the tagged path, seen-lines gate included. Every
/// other section, and every `create_file` section, passes through unchanged.
///
/// Text ops match on content, so any snapshot of the live content serves.
/// Line numbers carry no content check, so a line-anchored section is filled
/// only when the agent's latest view of the file is a read of the live
/// content. After a write, the numbers of an earlier view can be stale.
fn fill_live_tag<'a>(
    section: &'a Section,
    path: &Path,
    session: &Session,
    live: &str,
) -> Cow<'a, Section> {
    let creates = section.ops.iter().any(|op| matches!(op, Op::Create { .. }));
    let anchored = has_text_op(&section.ops) || has_line_anchor(&section.ops);
    if section.tag.is_some() || creates || !anchored {
        return Cow::Borrowed(section);
    }
    let key = crate::edit::normalize_path_key(path);
    let live_tag = compute_file_hash(live);
    let store = session.snapshots();
    let snap = if has_line_anchor(&section.ops) {
        store
            .head(path)
            .filter(|_| !store.head_recorded_by_write(path))
    } else {
        store.by_tag(&key, live_tag)
    };
    if snap.is_none_or(|snap| snap.text != live) {
        return Cow::Borrowed(section);
    }
    let mut section = section.clone();
    section.tag = Some(live_tag);
    Cow::Owned(section)
}

/// Verify the section's tag against live content and produce the edit. On a
/// matched tag with intact content, the seen-lines-gated apply runs; on a
/// drifted (or tag-collided) tag, [`recover_edit`] runs; a tagless section
/// seeds/edits against live with synthetic empty provenance. A tagless text
/// or line-anchored edit reaches this point only when [`fill_live_tag`] found
/// no snapshot of the live content, so it is rejected. On a matched tag, lines that an
/// earlier tilth process in the checkout of `cwd` displayed for the exact live
/// content also pass the gate.
fn resolve_edit(
    section: &Section,
    path: &Path,
    session: &Session,
    live: &str,
    cwd: &Path,
) -> Result<Resolved, TilthError> {
    let key = crate::edit::normalize_path_key(path);
    let live_tag = compute_file_hash(live);

    match section.tag {
        // Tagless [path]: seed a new file or edit live with no source-line provenance.
        None => {
            if has_text_op(&section.ops) {
                return Err(tagless_text_error(path, live, &section.ops));
            }
            let snap = synthetic_snapshot(&key, live, live_tag);
            let r = gated_apply(&snap, path, &section.ops)?;
            Ok((r.text, r.file_op, r.normalized_swap, Some(r.written)))
        }
        // Tag matches live → no drift (or a 16-bit tag collision). Run the
        // seen-lines gate over the recorded snapshot and apply — but only when
        // the recorded content actually equals live; a colliding-tag snapshot
        // whose text differs would silently overwrite the live drift, so route
        // it through recovery instead.
        Some(tag) if tag == live_tag => {
            let Some(snap) = gate_snapshot(session, &key, tag, live, cwd) else {
                let store = session.snapshots();
                return recover_edit(&store, section, path, &key, tag, live);
            };
            let r =
                gated_apply(&snap, path, &section.ops).map_err(|e| map_edit_error(e, path, tag))?;
            Ok((r.text, r.file_op, r.normalized_swap, Some(r.written)))
        }
        // Tag ≠ live → the file drifted since the read. Recover via 3-way merge.
        Some(tag) => {
            let store = session.snapshots();
            recover_edit(&store, section, path, &key, tag, live)
        }
    }
}

/// The refusal for a tagless `replace_text` or `rewrite` section that no
/// snapshot of the live file could fill. It names the `tilth_read` call that
/// displays every line the section touches, so the agent reads once and
/// resends the section with the tag that read prints. When a text op does not
/// match as it asks, a new tag cannot help, so it asks for a fix. A file that
/// `.tilthignore` denies gets one fixed message, so the refusal does not tell
/// whether or where the text occurs.
fn tagless_text_error(path: &Path, live: &str, ops: &[Op]) -> TilthError {
    let p = crate::format::display_path(path);
    let hint = if crate::read::tilthignore_denies(path) {
        TaglessRead {
            ranges: Vec::new(),
            matched: true,
        }
    } else {
        tagless_read(path, live, ops)
    };
    // A bare read of a large code file returns an outline with no tag, so the
    // whole-file hint asks for mode "full".
    let read = if hint.ranges.is_empty() {
        format!("{} with mode \"full\"", serde_json::Value::from(vec![p]))
    } else {
        let paths: Vec<String> = hint
            .ranges
            .iter()
            .map(|(lo, hi)| format!("{p}#{lo}-{hi}"))
            .collect();
        serde_json::Value::from(paths).to_string()
    };
    let then = if hint.matched {
        "resend this section with the tag that read prints"
    } else {
        "fix each replace_text/rewrite op so it matches the file as asked, and send the \
         section with the tag that read prints"
    };
    TilthError::EditRejected(format!(
        "replace_text/rewrite requires the [path#TAG] from a tilth_read or tilth_search \
         result, and this section has no tag. Call tilth_read paths {read}, then {then}. \
         A file over the tag cap prints no tag; use line ops there."
    ))
}

/// The drift/collision egress: the recorded snapshot (if any) no longer matches
/// live content. Honor the seen-lines gate against the recorded snapshot, carry
/// a pure file op (`REM`/`MV`) through regardless of content drift, and
/// otherwise 3-way-merge the content edit onto live.
///
/// It reports no written lines: the merge moves this section's lines by the
/// drift, and only exact positions may mark a line authored. The agent re-reads
/// a merged range before it edits there.
fn recover_edit(
    store: &SnapshotStore,
    section: &Section,
    path: &Path,
    key: &str,
    tag: u16,
    live: &str,
) -> Result<Resolved, TilthError> {
    // Provenance gate: if the read's snapshot survives, an edit anchored on a
    // never-displayed line is rejected here exactly as on the no-drift path. A
    // missing snapshot means the tag was never recorded this session (fabricated,
    // cross-session replay, or LRU-evicted) — it earns no short-circuit below.
    let snapshot = store.by_tag(key, tag);
    if let Some(snapshot) = &snapshot {
        if let Err(error) = check_seen_lines(snapshot, path, &section.ops) {
            if matches!(&error, MismatchError::UnseenAnchor { reads, .. } if !reads.is_empty()) {
                let ranges = current_match_ranges(path, live, &section.ops);
                if !ranges.is_empty() {
                    let p = crate::format::display_path(path);
                    let paths: Vec<String> = ranges
                        .iter()
                        .map(|(lo, hi)| format!("{p}#{lo}-{hi}"))
                        .collect();
                    let paths = serde_json::Value::from(paths);
                    return Err(TilthError::EditRejected(format!(
                        "Edit rejected for {p}: file changed since the read. tilth_read paths {paths} shows every match range in the current file; use the tag returned by that read when retrying."
                    )));
                }
            }
            return Err(EditError::from(error).into());
        }
    }
    let file_op = FileOp::from_ops(&section.ops).map_err(EditError::Apply)?;
    let has_content = section
        .ops
        .iter()
        .any(|o| !matches!(o, Op::Rem | Op::Mv { .. }));
    // A pure file op carries no content edit — file-level intent is independent
    // of content drift, so proceed without recovery, but ONLY for a session-known
    // tag. An unknown/fabricated tag falls through to try_recover, which rejects
    // it as Fabricated rather than silently deleting/moving on unverified intent.
    if snapshot.is_some() && file_op.is_some() && !has_content {
        return Ok((live.to_string(), file_op, false, None));
    }
    let (text, normalized) = match try_recover(store, path, tag, &section.ops, live) {
        Ok(t) => t,
        Err(MismatchError::TextMatch {
            path: p,
            source: ApplyError::TextUnmatched { preview },
        }) => {
            return Err(TilthError::EditRejected(format!(
                "Edit rejected for {}: {}. The file also changed since the read that minted this tag — re-read to refresh it.",
                crate::format::display_path_str(&p),
                text_unmatched_message(path, tag, &preview)
            )));
        }
        Err(e) => return Err(e.into()),
    };
    Ok((text, file_op, normalized, None))
}

/// Whether `path` is a file that this session created and that still holds
/// what tilth last wrote. It reads the file again, right before a replace, so
/// a change after the section began is not lost.
fn own_file_unchanged(session: &Session, path: &Path) -> bool {
    std::fs::read_to_string(path)
        .is_ok_and(|now| session.created_unchanged(&crate::edit::normalize_path_key(path), &now))
}

fn create_target_exists_error(path: &Path) -> TilthError {
    // A dangling link cannot be read, so tagged recovery ops fail on it.
    if path.is_symlink() && !path.exists() {
        return TilthError::EditRejected(format!(
            "create_file target is a dangling symlink: {} — remove the link outside tilth_write, or choose another path",
            crate::format::display_path(path)
        ));
    }
    TilthError::EditRejected(format!(
        "create_file target already exists: {} — tilth_read it, then edit it with replace_text, rewrite, or replace, or remove it first with delete_file",
        crate::format::display_path(path)
    ))
}

/// Carry out a `CREATE`/`REM`/`MV` file op with confinement, then reconcile the
/// snapshot store (invalidate on remove, relocate on move). CREATE writes exact raw content.
fn commit_file_op(
    op: &FileOp,
    path: &Path,
    new_text: &str,
    live: &str,
    normalized: bool,
    ctx: &SectionCtx,
) -> Result<String, TilthError> {
    let session = ctx.session;
    // Decision 5: mirror the in-place write's whitespace-normalization note
    // when the move/create/remove section also carried a normalized swap.
    let suffix = if normalized {
        " (matched with whitespace normalization)"
    } else {
        ""
    };
    match op {
        FileOp::Create(content) => {
            ctx.check_deadline()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| TilthError::IoError {
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
            ctx.check_deadline()?;
            let created = crate::util::atomic_create_bytes_no_replace(path, content.as_bytes());
            match created {
                Ok(()) => {}
                // A file that this session created and nothing changed since
                // is the agent's own: overwrite it. Any other file stays.
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        && own_file_unchanged(session, path) =>
                {
                    ctx.check_deadline()?;
                    crate::util::atomic_write_bytes(path, content.as_bytes()).map_err(|e| {
                        TilthError::IoError {
                            path: path.to_path_buf(),
                            source: e,
                        }
                    })?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(create_target_exists_error(path));
                }
                Err(e) => {
                    return Err(TilthError::IoError {
                        path: path.to_path_buf(),
                        source: e,
                    });
                }
            }
            session.note_created(&crate::edit::normalize_path_key(path), content);
            ctx.cache
                .invalidate_spellings(path, &canonical_or_raw(path));
            session.record_read(path);
            let authored_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);
            let new_tag = session.record_write_snapshot(path, content, 1..=authored_lines);
            let mut block = format!("## {}\ncreated{suffix}", crate::format::display_path(path));
            if let Some(tag) = new_tag {
                let header = format_header(&crate::format::display_path(path), tag);
                let _ = write!(block, "\n{header}");
            }
            Ok(block)
        }
        FileOp::Remove => {
            // Capture the canonical key before the fs op: once the file is gone,
            // `normalize_path_key` falls back to a lexical (non-symlink-resolving)
            // spelling that can diverge from the canonical key `record` minted.
            // The already-canonical spelling survives that lexical fallback
            // unchanged, so invalidation still finds the recorded history.
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            ctx.check_deadline()?;
            std::fs::remove_file(path).map_err(|e| TilthError::IoError {
                path: path.to_path_buf(),
                source: e,
            })?;
            ctx.cache.invalidate_spellings(path, &canonical);
            session.invalidate_snapshot(&canonical);
            session.forget_written(&crate::edit::normalize_path_key(&canonical));
            session.forget_written(&crate::edit::normalize_path_key(path));
            Ok(format!(
                "## {}\nremoved{suffix}",
                crate::format::display_path(path)
            ))
        }
        FileOp::Move(dest_raw) => {
            let dest = super::resolve_anchored(std::path::Path::new(dest_raw), ctx.cwd)
                .map_err(TilthError::EditRejected)?;
            if dest.exists()
                && crate::edit::normalize_path_key(&dest) != crate::edit::normalize_path_key(path)
            {
                return Err(TilthError::EditRejected(format!(
                    "move destination already exists: {} — delete it or choose another destination",
                    crate::format::display_path(&dest)
                )));
            }
            // Capture the canonical source key before the fs op — see the
            // Remove arm above for why this must happen while the file still
            // exists at `path`.
            let canonical_src = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            ctx.check_deadline()?;
            // If the move also carried content edits, land them before renaming.
            let edits_content = new_text != live;
            if edits_content {
                crate::util::atomic_write_bytes(path, new_text.as_bytes()).map_err(|e| {
                    TilthError::IoError {
                        path: path.to_path_buf(),
                        source: e,
                    }
                })?;
                let source = path.to_path_buf();
                ctx.progress
                    .edited_move_sources
                    .lock()
                    .unwrap()
                    .push(source);
            }
            // Evict the source before the rename so a failed rename still
            // drops a source that this section already wrote.
            ctx.cache.invalidate_spellings(path, &canonical_src);
            #[cfg(test)]
            if let Some(hook) = &ctx.progress.before_move_rename {
                hook();
            }
            let prepared = dest.parent().map_or(Ok(()), |parent| {
                std::fs::create_dir_all(parent).map_err(|e| TilthError::IoError {
                    path: parent.to_path_buf(),
                    source: e,
                })
            });
            ctx.check_deadline().map_err(|error| {
                if edits_content {
                    TilthError::EditRejected(
                        "write request timed out; the source was edited but not moved — read the source before retrying the move".into(),
                    )
                } else {
                    error
                }
            })?;
            prepared?;
            std::fs::rename(path, &dest).map_err(|e| TilthError::IoError {
                path: dest.clone(),
                source: e,
            })?;
            if edits_content {
                ctx.progress
                    .edited_move_sources
                    .lock()
                    .unwrap()
                    .retain(|source| source != path);
            }
            ctx.cache
                .invalidate_spellings(&dest, &canonical_or_raw(&dest));
            session.relocate_snapshot(&canonical_src, &dest);
            session.forget_written(&crate::edit::normalize_path_key(&canonical_src));
            Ok(format!(
                "## {}\nmoved{suffix} → {}",
                crate::format::display_path(path),
                crate::format::display_path(&dest)
            ))
        }
    }
}

/// Lines of `new_text` the agent already saw in the version this edit applied
/// against and the edit left untouched, at their new line numbers.
///
/// Carries the seen lines of the section's tag only when they belong to
/// exactly `live` (no drift): a recorded snapshot whose text is `live`, and the
/// lines that the seen store saved for `live` in the checkout of `cwd`. A
/// 3-way-merge recovery or a tagless section carries nothing: the agent did
/// not see the merge base, so the safe answer is to require a re-read.
fn carried_seen_lines(
    section: &Section,
    path: &Path,
    session: &Session,
    live: &str,
    new_text: &str,
    cwd: &Path,
) -> Vec<u32> {
    let Some(tag) = section.tag else {
        return Vec::new();
    };
    let key = crate::edit::normalize_path_key(path);
    let base = session.snapshots().by_tag(&key, tag);
    let mut seen = match base {
        Some(snap) if snap.text == live => snap.seen_lines,
        Some(_) => return Vec::new(),
        None => HashSet::new(),
    };
    seen.extend(session.persisted_seen(cwd, &key, tag, live));
    carry_forward(live, new_text, &seen)
}

/// Remap `seen` line numbers of `before` onto `after` through a diffy patch:
/// context and untouched lines keep their line (shifted); deleted lines drop.
fn carry_forward(before: &str, after: &str, seen: &HashSet<u32>) -> Vec<u32> {
    let Some(max_seen) = seen.iter().copied().max() else {
        return Vec::new();
    };
    let patch = diffy::create_patch(before, after);
    let mut carried = Vec::new();
    let (mut old, mut new) = (1u32, 1u32);
    let start = |range: &diffy::HunkRange| {
        let s = u32::try_from(range.start()).unwrap_or(u32::MAX);
        if range.is_empty() {
            s.saturating_add(1)
        } else {
            s
        }
    };
    for hunk in patch.hunks() {
        let (hunk_old, hunk_new) = (start(&hunk.old_range()), start(&hunk.new_range()));
        while old < hunk_old && old <= max_seen {
            if seen.contains(&old) {
                carried.push(new);
            }
            old += 1;
            new += 1;
        }
        old = old.max(hunk_old);
        new = new.max(hunk_new);
        for line in hunk.lines() {
            match line {
                diffy::Line::Context(_) => {
                    if seen.contains(&old) {
                        carried.push(new);
                    }
                    old += 1;
                    new += 1;
                }
                diffy::Line::Delete(_) => old += 1,
                diffy::Line::Insert(_) => new += 1,
            }
        }
    }
    while old <= max_seen {
        if seen.contains(&old) {
            carried.push(new);
        }
        old += 1;
        new += 1;
    }
    carried
}
const WRITE_RESPONSE_BUDGET: u64 = 6_000;
const WRITE_DIFF_BUDGET: u64 = 80;

/// Line numbers (1-based, sorted, deduplicated) in `after` that `before` -> `after`
/// changed: the lines a diff calls inserted, and the line now sitting at each
/// deletion point. Only the receipt of a 3-way merge uses it, to name where the
/// file changed; it never marks a line authored.
fn diff_lines(before: &str, after: &str) -> (Vec<u32>, Vec<u32>) {
    let patch = diffy::create_patch(before, after);
    let mut inserted: Vec<u32> = Vec::new();
    let mut deleted_at: Vec<u32> = Vec::new();
    for hunk in patch.hunks() {
        let mut cur = u32::try_from(hunk.new_range().start())
            .unwrap_or(u32::MAX)
            .max(1);
        for line in hunk.lines() {
            match line {
                diffy::Line::Context(_) => cur = cur.saturating_add(1),
                diffy::Line::Insert(_) => {
                    inserted.push(cur);
                    cur = cur.saturating_add(1);
                }
                diffy::Line::Delete(_) => deleted_at.push(cur),
            }
        }
    }
    inserted.sort_unstable();
    inserted.dedup();
    deleted_at.sort_unstable();
    deleted_at.dedup();
    (inserted, deleted_at)
}

/// Join sorted line numbers into `12-18, 40` ranges.
fn format_line_ranges(lines: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut iter = lines.iter().copied();
    let Some(mut lo) = iter.next() else {
        return String::new();
    };
    let mut hi = lo;
    for line in iter {
        if line == hi.saturating_add(1) {
            hi = line;
        } else {
            out.push(if lo == hi {
                lo.to_string()
            } else {
                format!("{lo}-{hi}")
            });
            lo = line;
            hi = line;
        }
    }
    out.push(if lo == hi {
        lo.to_string()
    } else {
        format!("{lo}-{hi}")
    });
    out.join(", ")
}

/// The slim receipt for an in-place write: where the change landed in the new
/// file, plus the lines the edit authored (the only ones marked seen). With no
/// `written` (a 3-way merge), a diff names the change and nothing is authored.
fn summarize_changes(before: &str, after: &str, written: Option<&Written>) -> (String, Vec<u32>) {
    let row_count = after.split('\n').count();
    let total_rows = row_count.saturating_sub(usize::from(after.ends_with('\n')));
    let total = u32::try_from(total_rows).unwrap_or(u32::MAX).max(1);
    let (changed, deleted_at, authored) = if let Some(w) = written {
        (w.authored.clone(), w.deleted_at.clone(), w.authored.clone())
    } else {
        let (changed, deleted_at) = diff_lines(before, after);
        (changed, deleted_at, Vec::new())
    };
    let deleted_at: Vec<u32> = deleted_at.into_iter().map(|l| l.min(total)).collect();
    let summary = if changed.is_empty() {
        if deleted_at.is_empty() {
            String::new()
        } else {
            format!("deleted at {}", format_line_ranges(&deleted_at))
        }
    } else {
        let mut all = changed;
        all.extend(deleted_at);
        all.sort_unstable();
        all.dedup();
        format!("changed {}", format_line_ranges(&all))
    };
    (summary, authored)
}

fn render_bounded_diff(before: Option<&str>, after: &str) -> String {
    let diff = render_text_diff(before, after);
    let bounded = crate::budget::apply_item(&diff, WRITE_DIFF_BUDGET, WRITE_RESPONSE_BUDGET);
    let Some((prefix, suffix)) = bounded.split_once("... truncated — raise `budget`") else {
        return bounded;
    };
    let remaining = match suffix.split_once("see the remaining ") {
        Some((_, remaining)) => remaining,
        None => "remaining output",
    };
    format!(
        "{prefix}... truncated ({remaining}) — use shell `git diff` to review Git changes; it may differ from this write patch."
    )
}
/// The snapshot that the seen-lines gate checks when a section's `tag` matches
/// `live`: the recorded version of `live`, or a synthetic one when that version
/// was evicted or another tilth process recorded it. It also holds the lines
/// that the seen store saved for `live` in the checkout of `cwd`, because a
/// resumed agent session runs in a new tilth process. `None` when the recorded
/// version differs from `live`: a 16-bit tag collision, which recovery handles.
fn gate_snapshot(
    session: &Session,
    key: &str,
    tag: u16,
    live: &str,
    cwd: &Path,
) -> Option<Snapshot> {
    let recorded = session.snapshots().by_tag(key, tag);
    let mut snap = match recorded {
        Some(snap) if snap.text == live => snap,
        Some(_) => return None,
        None => synthetic_snapshot(key, live, tag),
    };
    snap.seen_lines
        .extend(session.persisted_seen(cwd, key, tag, live));
    Some(snap)
}

/// A synthetic snapshot preserves the tag and full source after provenance
/// eviction, but it marks no source lines as displayed.
fn synthetic_snapshot(key: &str, text: &str, tag: u16) -> Snapshot {
    Snapshot {
        path: key.to_string(),
        text: text.to_string(),
        tag,
        recorded_at: 0,
        seen_lines: HashSet::new(),
    }
}

/// Render a real minimal unified diff for the `diff:true` branch via `diffy`
/// (already the recovery layer's merge engine), rather than a degenerate
/// all-removed-then-all-added block.
fn render_text_diff(before: Option<&str>, after: &str) -> String {
    let patch = diffy::create_patch(before.unwrap_or(""), after);
    format!("\n── diff ──\n{patch}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::OutlineCache;
    use crate::index::bloom::BloomFilterCache;
    use crate::session::Session;
    use serde_json::json;

    #[test]
    fn summarize_changes_marks_only_written_lines_seen() {
        let (before, after) = ("one\ntwo\nold\nfour\n", "one\ntwo\nthree\nfour\n");
        let written = Written {
            authored: vec![3],
            deleted_at: Vec::new(),
        };
        assert_eq!(
            summarize_changes(before, after, Some(&written)),
            ("changed 3".to_string(), vec![3])
        );
        // A 3-way merge names the change but authors nothing.
        assert_eq!(
            summarize_changes(before, after, None),
            ("changed 3".to_string(), Vec::new())
        );
    }

    #[test]
    fn tool_write_replace_text_all_with_count_mismatch_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.txt");
        let source = "foo\nfoo\nfoo\n";
        std::fs::write(&path, source).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let read = json!({"cwd": dir.path(), "paths": [path.to_str().unwrap()]});
        let read_out = crate::mcp::tools::read::tool_read(&read, &cache, &session).unwrap();
        let tag = read_out
            .split("m.txt#")
            .nth(1)
            .and_then(|s| s.get(..4))
            .expect("tag in read output")
            .to_string();
        let edit = |count: u64| {
            json!({"cwd": dir.path(), "edits": [{"path": path.to_str().unwrap(), "tag": tag,
                "ops": [{"op": "replace_text", "old": "foo", "new": "bar", "count": count}]}]})
        };
        let bad = super::tool_write(&edit(5), &session, &bloom, &cache);
        let msg = match bad {
            Ok(out) => out,
            Err(e) => e,
        };
        assert!(
            msg.contains("expected 5 matches") && msg.contains("found 3"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        super::tool_write(&edit(3), &session, &bloom, &cache).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bar\nbar\nbar\n");
    }

    const GO_SRC: &str = "package main\n\nfunc a() {\n\tx := w.Render(p)\n}\n\nfunc b() {\n\ty := t.inner.Render(q.Z())\n}\n";

    fn read_tag(
        dir: &Path,
        spec: &str,
        needle: &str,
        session: &Session,
        cache: &OutlineCache,
    ) -> String {
        let read = json!({"cwd": dir, "paths": [spec]});
        let out = crate::mcp::tools::read::tool_read(&read, cache, session).unwrap();
        out.split(needle)
            .nth(1)
            .and_then(|s| s.get(..4))
            .expect("tag in read output")
            .to_string()
    }

    #[test]
    fn tool_write_rewrite_replaces_every_match_and_reports_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        std::fs::write(&path, GO_SRC).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let tag = read_tag(
            dir.path(),
            path.to_str().unwrap(),
            "r.go#",
            &session,
            &cache,
        );
        let edit = |count: u64| {
            json!({"cwd": dir.path(), "edits": [{"path": path.to_str().unwrap(), "tag": tag,
                "ops": [{"op": "rewrite", "pattern": "$R.Render($W)",
                         "rewrite": "$R.Render(context.Background(), $W)", "count": count}]}]})
        };
        let msg = match super::tool_write(&edit(5), &session, &bloom, &cache) {
            Ok(out) => out,
            Err(e) => e,
        };
        assert!(
            msg.contains("rewrite expected 5 matches of pattern") && msg.contains("found 2"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), GO_SRC);
        let out = super::tool_write(&edit(2), &session, &bloom, &cache).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            GO_SRC
                .replace("w.Render(p)", "w.Render(context.Background(), p)")
                .replace(
                    "t.inner.Render(q.Z())",
                    "t.inner.Render(context.Background(), q.Z())"
                )
        );
        assert!(
            out.contains("changed ") && !out.contains("context.Background()"),
            "{out}"
        );
    }

    #[test]
    fn tool_write_rewrite_without_tag_or_on_unseen_match_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.go");
        std::fs::write(&path, GO_SRC).unwrap();
        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, "w.Render(p)\n").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let op = json!([{"op": "rewrite", "pattern": "$R.Render($W)", "rewrite": "$R.Draw($W)"}]);
        let run = |edits: Value| {
            let args = json!({"cwd": dir.path(), "edits": edits});
            match super::tool_write(&args, &session, &bloom, &cache) {
                Ok(out) => out,
                Err(e) => e,
            }
        };
        let tagless = run(json!([{"path": path.to_str().unwrap(), "ops": op}]));
        assert!(
            tagless.contains("requires the [path#TAG] from a tilth_read or tilth_search"),
            "{tagless}"
        );

        // Only the first function was displayed, so the second match is unseen.
        let spec = format!("{}#1-5", path.to_str().unwrap());
        let tag = read_tag(dir.path(), &spec, "r.go#", &session, &cache);
        let unseen = run(json!([{"path": path.to_str().unwrap(), "tag": tag, "ops": op}]));
        // The refusal itself displays the unseen match, so no re-read is needed.
        assert!(
            unseen.contains("1 match was never displayed")
                && unseen.contains("same call again unchanged")
                && unseen.contains(&format!("[r.go#{tag}]\n8:\ty := t.inner.Render(q.Z())")),
            "{unseen}"
        );
        assert!(!unseen.contains("tilth_read paths"), "{unseen}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), GO_SRC);

        let txt_tag = read_tag(
            dir.path(),
            txt.to_str().unwrap(),
            "notes.txt#",
            &session,
            &cache,
        );
        let unsupported = run(json!([{"path": txt.to_str().unwrap(), "tag": txt_tag, "ops": op}]));
        assert!(unsupported.contains("notes.txt"), "{unsupported}");
        assert_eq!(std::fs::read_to_string(&txt).unwrap(), "w.Render(p)\n");
    }

    #[test]
    fn tool_write_rewrite_rejects_capture_that_spans_unseen_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.rs");
        let source = "fn a() {\n    x();\n    y();\n    z();\n}\n";
        std::fs::write(&path, source).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let spec = format!("{}#2-2", path.to_str().unwrap());
        let tag = read_tag(dir.path(), &spec, "m.rs#", &session, &cache);
        let args = json!({"cwd": dir.path(), "edits": [{"path": path.to_str().unwrap(), "tag": tag,
            "ops": [{"op": "rewrite", "pattern": "fn a() { $$$B }", "rewrite": "fn a() {}"}]}]});
        let msg = super::tool_write(&args, &session, &bloom, &cache).unwrap_err();
        assert!(msg.contains("never displayed"), "{msg}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }

    /// Run `tool_write` on its own thread and wait at most 30 s, so a retaken
    /// snapshots lock fails the test instead of hanging the suite.
    fn write_bounded(
        args: &Value,
        session: &Arc<Session>,
        cache: &Arc<OutlineCache>,
    ) -> Result<String, String> {
        let (done, result) = std::sync::mpsc::channel();
        let (args, session, cache) = (args.clone(), Arc::clone(session), Arc::clone(cache));
        std::thread::spawn(move || {
            let bloom = Arc::new(BloomFilterCache::new());
            let _ = done.send(super::tool_write(&args, &session, &bloom, &cache));
        });
        result
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("tool_write did not return within 30 s: a lock was taken twice")
    }

    /// The `N:content` lines of a write response.
    fn numbered(out: &str) -> Vec<(u32, &str)> {
        out.lines()
            .filter_map(|line| {
                let (n, content) = line.split_once(':')?;
                Some((n.parse().ok()?, content))
            })
            .collect()
    }

    const CALL: &str = "    foo(x) + y";

    /// A Rust file with 14 `foo(x)` call sites, one in each 6-line function,
    /// on lines 11, 17, ..., 89. A read of lines 1-5 displays none of them.
    fn calls_source() -> String {
        let mut source = String::from(
            "// Call sites of foo.\n// Each useN calls foo once.\n\nfn foo(x: i32) -> i32 {\n    x\n}\n\n",
        );
        for i in 0..14 {
            let _ = write!(
                source,
                "fn use{i}() -> i32 {{\n    let x = {i};\n    let y = x + 1;\n{CALL}\n}}\n\n"
            );
        }
        source
    }

    fn call_lines() -> Vec<u32> {
        (0..14).map(|i| 11 + 6 * i).collect()
    }

    /// The calls fixture in a session that read only its lines 1-5.
    struct Calls {
        dir: tempfile::TempDir,
        path: PathBuf,
        session: Arc<Session>,
        cache: Arc<OutlineCache>,
        tag: String,
    }

    impl Calls {
        fn read_head() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("calls.rs");
            std::fs::write(&path, calls_source()).unwrap();
            let session = Arc::new(Session::new());
            let cache = Arc::new(OutlineCache::new());
            let spec = format!("{}#1-5", path.to_str().unwrap());
            let tag = read_tag(dir.path(), &spec, "calls.rs#", &session, &cache);
            Self {
                dir,
                path,
                session,
                cache,
                tag,
            }
        }

        fn write(&self, ops: &Value) -> Result<String, String> {
            let args = json!({"cwd": self.dir.path(), "edits": [{
                "path": self.path.to_str().unwrap(), "tag": self.tag, "ops": ops}]});
            write_bounded(&args, &self.session, &self.cache)
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.path).unwrap()
        }

        fn send(&self, path: &Path, tag: &str, ops: &Value) -> Result<String, String> {
            let args = json!({"cwd": self.dir.path(), "edits": [{
                "path": path.to_str().unwrap(), "tag": tag, "ops": ops}]});
            write_bounded(&args, &self.session, &self.cache)
        }

        /// The empty-ops section that confirms the hold `token`.
        fn confirm(&self, token: &str) -> Result<String, String> {
            self.send(&self.path, token, &json!([]))
        }

        /// Send `ops` twice: both calls are refused with `expected`, show no
        /// lines, and leave the file as `source`.
        fn assert_stays_refused(&self, ops: &Value, source: &str, expected: &str) {
            for attempt in ["first call", "identical retry"] {
                let refusal = self.write(ops).unwrap_err();
                assert!(refusal.contains(expected), "{attempt}: {refusal}");
                assert_eq!(numbered(&refusal), Vec::new(), "{attempt}: {refusal}");
                assert_eq!(self.text(), source, "{attempt} must not write");
            }
        }
    }

    #[test]
    fn unseen_rewrite_matches_are_shown_and_the_same_call_applies() {
        let calls = Calls::read_head();
        let source = calls.text();
        let ops = json!([{"op": "rewrite", "pattern": "foo($A)", "rewrite": "bar($A)"}]);
        let refusal = calls.write(&ops).unwrap_err();
        assert_eq!(calls.text(), source, "a refused call applies nothing");
        let header = format!("[calls.rs#{}]", calls.tag);
        let (head, shown) = refusal
            .split_once(&header)
            .unwrap_or_else(|| panic!("no {header} header: {refusal}"));
        assert!(
            head.contains("14 matches were never displayed")
                && head.contains("Send the same call again unchanged"),
            "{refusal}"
        );
        let expected: Vec<(u32, &str)> = call_lines().into_iter().map(|n| (n, CALL)).collect();
        assert_eq!(numbered(shown), expected);
        let applied = calls.write(&ops).expect("the identical call applies");
        assert!(applied.contains("applied"), "{applied}");
        assert_eq!(calls.text(), source.replace(CALL, "    bar(x) + y"));
    }

    #[test]
    fn unseen_replace_text_matches_are_shown_and_the_same_call_applies() {
        for extra in [json!({"all": true}), json!({"count": 14})] {
            let calls = Calls::read_head();
            let source = calls.text();
            let mut op = json!({"op": "replace_text", "old": "foo(x) + y", "new": "bar(x) + y"});
            op.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let ops = json!([op]);
            let refusal = calls.write(&ops).unwrap_err();
            assert_eq!(
                calls.text(),
                source,
                "{extra}: a refused call applies nothing"
            );
            let shown: Vec<u32> = numbered(&refusal).into_iter().map(|(n, _)| n).collect();
            assert_eq!(shown, call_lines(), "{extra}: {refusal}");
            calls.write(&ops).expect("the identical call applies");
            assert_eq!(calls.text(), source.replace(CALL, "    bar(x) + y"));
        }
    }

    #[test]
    fn a_refusal_records_exactly_the_printed_lines_as_seen() {
        let calls = Calls::read_head();
        let source = calls.text();
        let key = crate::edit::normalize_path_key(&calls.path);
        let tag = crate::edit::tag::parse_tag(&calls.tag).unwrap();
        let seen = || {
            calls
                .session
                .snapshots()
                .by_tag(&key, tag)
                .map_or_default(|snap| snap.seen_lines)
        };
        let before = seen();
        let ops = json!([{"op": "rewrite", "pattern": "foo($A)", "rewrite": "bar($A)"}]);
        calls.write(&ops).unwrap_err();
        let added: std::collections::BTreeSet<u32> = seen().difference(&before).copied().collect();
        assert_eq!(added, call_lines().into_iter().collect());
        assert_eq!(calls.text(), source);
    }

    #[test]
    fn other_refusals_show_no_lines_and_stay_refused() {
        let calls = Calls::read_head();
        let source = calls.text();
        let cases = [(
            "a count mismatch",
            json!([{"op": "replace_text", "old": "foo(x) + y", "new": "bar(x) + y", "count": 5}]),
            "expected 5 matches",
        )];
        for (case, ops, expected) in cases {
            eprintln!("case: {case}");
            calls.assert_stays_refused(&ops, &source, expected);
        }
    }

    /// The hold tokens a refusal prints, in order.
    fn hold_tokens(refusal: &str) -> Vec<String> {
        const LEAD: &str = "holds your edit as ";
        refusal
            .match_indices(LEAD)
            .map(|(at, _)| refusal[at + LEAD.len()..][..8].to_string())
            .collect()
    }

    fn hold_token(refusal: &str) -> String {
        hold_tokens(refusal)
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("no hold token: {refusal}"))
    }

    fn replace_line(n: u32, content: &str) -> Value {
        json!([{"op": "replace", "start": n, "end": n, "content": content}])
    }

    #[test]
    fn a_refused_line_op_is_held_and_the_empty_ops_confirm_applies_it() {
        let calls = Calls::read_head();
        let source = calls.text();
        let refusal = calls
            .write(&replace_line(41, "    bar(x) + y"))
            .unwrap_err();
        assert!(refusal.contains("never displayed"), "{refusal}");
        let token = hold_token(&refusal);
        assert!(token.starts_with('H'), "{token}");
        assert!(
            refusal.contains(&format!("\"tag\":\"{token}\"")) && refusal.contains("\"ops\":[]"),
            "{refusal}"
        );
        assert!(numbered(&refusal).contains(&(41, CALL)), "{refusal}");
        assert_eq!(calls.text(), source, "a refusal writes nothing");
        calls
            .confirm(&token)
            .expect("the confirm applies the held edit");
        let mut rows: Vec<&str> = source.split('\n').collect();
        rows[40] = "    bar(x) + y";
        let landed = rows.join("\n");
        assert_eq!(calls.text(), landed);
        // The token is consumed, and the file tag is unchanged by a no-op, so
        // only a consumed hold explains this refusal.
        let again = calls.confirm(&token).unwrap_err();
        assert!(again.contains("held edit expired"), "{again}");
        assert_eq!(calls.text(), landed);
    }

    #[test]
    fn confirmation_can_retry_after_a_live_read_failure() {
        let calls = Calls::read_head();
        let source = calls.text();
        let refusal = calls
            .write(&replace_line(41, "    bar(x) + y"))
            .unwrap_err();
        let token = hold_token(&refusal);
        std::fs::write(&calls.path, [0xff]).unwrap();
        let error = calls.confirm(&token).unwrap_err();
        assert!(error.contains("UTF-8"), "{error}");
        assert_eq!(std::fs::read(&calls.path).unwrap(), [0xff]);

        std::fs::write(&calls.path, source).unwrap();
        calls
            .confirm(&token)
            .expect("a read failure must not consume the hold");
        assert_eq!(calls.text().lines().nth(40), Some("    bar(x) + y"));
    }

    #[test]
    fn an_expired_batch_neither_writes_nor_consumes_a_hold() {
        let calls = Calls::read_head();
        let source = calls.text();
        let refusal = calls
            .write(&replace_line(41, "    bar(x) + y"))
            .unwrap_err();
        let token = hold_token(&refusal);
        let args = json!({"cwd": calls.dir.path(), "edits": [
            {"path": "new.rs", "ops": [{"op": "create_file", "content": "new"}]},
            {"path": calls.path, "tag": token, "ops": []}
        ]});
        let result = super::tool_write_until(
            &args,
            &calls.session,
            &calls.cache,
            Some(Instant::now()),
            &super::WriteProgress::default(),
        );
        assert!(!calls.dir.path().join("new.rs").exists(), "{result:?}");
        assert_eq!(calls.text(), source);
        assert!(result.unwrap_err().contains("timed out"));
        calls
            .confirm(&token)
            .expect("an expired batch must not consume the hold");
        assert_eq!(calls.text().lines().nth(40), Some("    bar(x) + y"));
    }

    #[test]
    fn a_rewrite_beside_a_line_op_on_an_undisplayed_line_shows_both_and_confirms() {
        let calls = Calls::read_head();
        let source = calls.text();
        let rewrite = json!({"op": "rewrite", "pattern": "foo($A)", "rewrite": "bar($A)"});
        let ops = json!([rewrite, {"op": "replace", "start": 12, "end": 12, "content": "}\n"}]);
        let refusal = calls.write(&ops).unwrap_err();
        let mut lines = call_lines();
        lines.push(12);
        lines.sort_unstable();
        let rows: Vec<&str> = source.split('\n').collect();
        let expected: Vec<(u32, &str)> = lines.iter().map(|&n| (n, rows[n as usize - 1])).collect();
        assert_eq!(numbered(&refusal), expected, "{refusal}");
        assert_eq!(calls.text(), source, "a refusal writes nothing");
        calls
            .confirm(&hold_token(&refusal))
            .expect("the confirm applies the held edit");
        let landed: Vec<String> = source
            .replace(CALL, "    bar(x) + y")
            .split('\n')
            .map(str::to_string)
            .collect();
        assert_eq!(calls.text(), landed.join("\n"));
    }

    #[test]
    fn two_refused_edits_on_one_tag_confirm_only_their_own_section() {
        let calls = Calls::read_head();
        let source = calls.text();
        let first = hold_token(
            &calls
                .write(&replace_line(41, "    bar(x) + y"))
                .unwrap_err(),
        );
        let second = hold_token(
            &calls
                .write(&replace_line(47, "    baz(x) + y"))
                .unwrap_err(),
        );
        assert_ne!(first, second);
        calls.confirm(&second).expect("the second hold applies");
        let mut rows: Vec<&str> = source.split('\n').collect();
        rows[46] = "    baz(x) + y";
        let landed = rows.join("\n");
        assert_eq!(calls.text(), landed, "only the second section lands");
        let stale = calls.confirm(&first).unwrap_err();
        assert!(stale.contains("changed"), "{stale}");
        assert_eq!(calls.text(), landed, "the stale hold writes nothing");
    }

    #[test]
    fn a_hold_token_sent_with_another_path_is_refused_and_stays_valid() {
        let calls = Calls::read_head();
        let source = calls.text();
        let token = hold_token(
            &calls
                .write(&replace_line(41, "    bar(x) + y"))
                .unwrap_err(),
        );
        let other = calls.dir.path().join("other.rs");
        std::fs::write(&other, &source).unwrap();
        let spec = format!("{}#1-5", other.to_str().unwrap());
        read_tag(
            calls.dir.path(),
            &spec,
            "other.rs#",
            &calls.session,
            &calls.cache,
        );
        let wrong = calls.send(&other, &token, &json!([])).unwrap_err();
        assert!(wrong.contains("held edit expired"), "{wrong}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), source);
        assert_eq!(calls.text(), source);
        calls.confirm(&token).expect("the right path still applies");
        assert_ne!(calls.text(), source);
    }

    #[test]
    fn an_evicted_hold_answers_expired_and_writes_nothing() {
        let calls = Calls::read_head();
        let source = calls.text();
        let token = hold_token(
            &calls
                .write(&replace_line(41, "    bar(x) + y"))
                .unwrap_err(),
        );
        for id in 1..=crate::session::MAX_HELD_EDITS as u32 {
            let filler = crate::edit::parser::Section {
                path: "filler.rs".into(),
                tag: None,
                hold: None,
                ops: Vec::new(),
            };
            calls.session.hold_edit("filler", id, 0, filler);
        }
        let gone = calls.confirm(&token).unwrap_err();
        assert!(
            gone.contains("held edit expired; resend the section"),
            "{gone}"
        );
        assert_eq!(calls.text(), source, "an expired hold writes nothing");
    }

    #[test]
    fn more_than_sixteen_refusals_in_one_batch_all_confirm() {
        const FILES: usize = 20;
        let calls = Calls::read_head();
        let paths: Vec<(PathBuf, String)> = (0..FILES)
            .map(|i| {
                let path = calls.dir.path().join(format!("f{i}.rs"));
                std::fs::write(&path, calls_source()).unwrap();
                let spec = format!("{}#1-5", path.to_str().unwrap());
                let name = format!("f{i}.rs#");
                let tag = read_tag(calls.dir.path(), &spec, &name, &calls.session, &calls.cache);
                (path, tag)
            })
            .collect();
        let batch = |tag_of: &dyn Fn(usize) -> Value| {
            let edits: Vec<Value> = paths
                .iter()
                .enumerate()
                .map(|(i, (path, tag))| match tag_of(i) {
                    Value::Null => json!({"path": path.to_str().unwrap(), "tag": tag,
                        "ops": replace_line(41, "    bar(x) + y")}),
                    token => json!({"path": path.to_str().unwrap(), "tag": token, "ops": []}),
                })
                .collect();
            let args = json!({"cwd": calls.dir.path(), "edits": edits});
            match write_bounded(&args, &calls.session, &calls.cache) {
                Ok(out) | Err(out) => out,
            }
        };
        let refusals = batch(&|_| Value::Null);
        let tokens = hold_tokens(&refusals);
        assert_eq!(tokens.len(), FILES, "{refusals}");
        batch(&|i| json!(tokens[i]));
        for (path, _) in &paths {
            let landed = std::fs::read_to_string(path).unwrap();
            assert_eq!(landed.lines().nth(40), Some("    bar(x) + y"), "{path:?}");
        }
    }

    #[test]
    fn a_normalized_single_match_replace_text_on_an_unseen_line_is_held_and_confirms() {
        let calls = Calls::read_head();
        let source = calls.text();
        let ops = json!([{"op": "replace_text", "old": "let x =  0;", "new": "let x = 70;"}]);
        let refusal = calls.write(&ops).unwrap_err();
        assert!(refusal.contains("never displayed"), "{refusal}");
        assert!(
            numbered(&refusal).contains(&(9, "    let x = 0;")),
            "{refusal}"
        );
        assert_eq!(calls.text(), source, "a refusal writes nothing");
        let applied = calls.confirm(&hold_token(&refusal)).unwrap();
        assert!(applied.contains("whitespace normalization"), "{applied}");
        assert_eq!(
            calls.text(),
            source.replacen("let x = 0;", "let x = 70;", 1)
        );
    }

    #[test]
    fn a_refusal_near_the_end_of_the_file_shows_only_lines_of_the_file() {
        let calls = Calls::read_head();
        let source = calls.text();
        let total = u32::try_from(source.lines().count()).unwrap();
        let last = json!([{"op": "replace", "start": total, "end": total, "content": "}"}]);
        let refusal = calls.write(&last).unwrap_err();
        assert_eq!(hold_tokens(&refusal).len(), 1, "{refusal}");
        let shown: Vec<u32> = numbered(&refusal).into_iter().map(|(n, _)| n).collect();
        assert_eq!(shown.iter().max(), Some(&total), "{refusal}");
        let key = crate::edit::normalize_path_key(&calls.path);
        let tag = crate::edit::tag::parse_tag(&calls.tag).unwrap();
        let seen = calls
            .session
            .snapshots()
            .by_tag(&key, tag)
            .map_or_default(|snap| snap.seen_lines);
        assert!(
            seen.iter().all(|&n| n <= total),
            "seen lines stay in the file"
        );
    }

    #[test]
    fn nine_unseen_anchor_rounds_fall_back_to_the_plain_refusal() {
        let calls = Calls::read_head();
        let source = calls.text();
        let ops = |n: usize| {
            let ops: Vec<Value> = call_lines()
                .into_iter()
                .take(n)
                .map(|l| json!({"op": "replace", "start": l, "end": l, "content": "    z"}))
                .collect();
            json!(ops)
        };
        let plain = calls.write(&ops(9)).unwrap_err();
        assert_eq!(numbered(&plain), Vec::new(), "{plain}");
        assert!(hold_tokens(&plain).is_empty(), "{plain}");
        let held = calls.write(&ops(8)).unwrap_err();
        assert_eq!(hold_tokens(&held).len(), 1, "{held}");
        assert_eq!(calls.text(), source);
    }

    #[test]
    fn the_receipt_names_nested_matches_left_to_another_op() {
        let calls = Calls::read_head();
        let source = calls.text();
        let ops = json!([
            {"op": "replace_text", "old": "foo(x)", "new": "bar(x)", "count": 14},
            {"op": "replace_text",
             "old": "let x = 0;\n    let y = x + 1;\n    foo(x) + y",
             "new": "let x = 0;\n    let y = x + 1;\n    qux(x) + y"}
        ]);
        let whole = calls.path.to_str().unwrap();
        read_tag(
            calls.dir.path(),
            whole,
            "calls.rs#",
            &calls.session,
            &calls.cache,
        );
        let applied = calls
            .write(&ops)
            .expect("every line was read, so it applies");
        assert!(
            applied.contains("1 nested match of op 1 left to op 2"),
            "{applied}"
        );
        let mut expected = source.replace("foo(x) + y", "bar(x) + y");
        expected = expected.replacen("bar(x) + y", "qux(x) + y", 1);
        assert_eq!(calls.text(), expected);
    }

    #[test]
    fn a_drifted_tag_rewrite_keeps_its_refusal() {
        let calls = Calls::read_head();
        let drifted = format!("// drift\n{}", calls.text());
        std::fs::write(&calls.path, &drifted).unwrap();
        let ops = json!([{"op": "rewrite", "pattern": "foo($A)", "rewrite": "bar($A)"}]);
        calls.assert_stays_refused(&ops, &drifted, "file changed since the read");
    }

    #[test]
    fn a_file_over_the_tag_cap_keeps_its_refusal() {
        let calls = Calls::read_head();
        // No read can tag a file over the cap, so the test hashes it itself.
        let big = format!(
            "a = token\n{}b = token\n",
            "x\n".repeat(crate::edit::snapshots::DEFAULT_PER_FILE_CAP / 2 + 1)
        );
        let path = calls.dir.path().join("big.txt");
        std::fs::write(&path, &big).unwrap();
        let tag = format!("{:04X}", compute_file_hash(&big));
        let args = json!({"cwd": calls.dir.path(), "edits": [{"path": path.to_str().unwrap(), "tag": tag,
            "ops": [{"op": "replace_text", "old": "token", "new": "marker", "all": true}]}]});
        for attempt in ["first call", "identical retry"] {
            let refusal = write_bounded(&args, &calls.session, &calls.cache).unwrap_err();
            assert!(refusal.contains("never displayed"), "{attempt}: {refusal}");
            assert_eq!(numbered(&refusal), Vec::new(), "{attempt}: {refusal}");
            assert!(
                std::fs::read_to_string(&path).unwrap() == big,
                "{attempt} must not write"
            );
        }
    }

    /// Unseen matches whose lines exceed what a host shows in one response.
    fn too_many_to_show() -> String {
        let pad = "z".repeat(80);
        let mut source = String::from("x = 0\nx = 1\n");
        for i in 0..600 {
            let _ = writeln!(source, "v{i} = token // {pad}");
        }
        source
    }

    #[test]
    fn a_refusal_too_large_for_the_host_shows_no_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.txt");
        let source = too_many_to_show();
        std::fs::write(&path, &source).unwrap();
        let session = Arc::new(Session::new());
        let cache = Arc::new(OutlineCache::new());
        let spec = format!("{}#1-2", path.to_str().unwrap());
        let tag = read_tag(dir.path(), &spec, "wide.txt#", &session, &cache);
        let args = json!({"cwd": dir.path(), "edits": [{"path": path.to_str().unwrap(), "tag": tag,
            "ops": [{"op": "replace_text", "old": "token", "new": "marker", "all": true}]}]});
        for attempt in ["first call", "identical retry"] {
            let refusal = write_bounded(&args, &session, &cache).unwrap_err();
            assert!(refusal.contains("tilth_read paths"), "{attempt}: {refusal}");
            assert_eq!(numbered(&refusal), Vec::new(), "{attempt}: {refusal}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn a_batch_keeps_the_shown_refusals_that_fit_and_reverts_the_rest() {
        let calls = Calls::read_head();
        let source = calls.text();
        let wide = calls.dir.path().join("wide.txt");
        std::fs::write(&wide, too_many_to_show()).unwrap();
        let spec = format!("{}#1-2", wide.to_str().unwrap());
        let wide_tag = read_tag(
            calls.dir.path(),
            &spec,
            "wide.txt#",
            &calls.session,
            &calls.cache,
        );
        let rewrite = json!([{"op": "rewrite", "pattern": "foo($A)", "rewrite": "bar($A)"}]);
        let replace = json!([{"op": "replace_text", "old": "token", "new": "marker", "all": true}]);
        let args = json!({"cwd": calls.dir.path(), "edits": [
            {"path": calls.path.to_str().unwrap(), "tag": calls.tag, "ops": rewrite},
            {"path": wide.to_str().unwrap(), "tag": wide_tag, "ops": replace},
        ]});
        let refusal = write_bounded(&args, &calls.session, &calls.cache).unwrap_err();
        let (first, second) = refusal.split_once(SECTION_SEPARATOR).unwrap();
        let shown: Vec<u32> = numbered(first).into_iter().map(|(n, _)| n).collect();
        assert_eq!(shown, call_lines(), "{first}");
        assert!(second.contains("tilth_read paths"), "{second}");
        assert_eq!(numbered(second), Vec::new(), "{second}");
        // The first section's lines now count as displayed; the second's do not.
        let out = write_bounded(&args, &calls.session, &calls.cache).unwrap();
        assert!(out.contains("applied") && out.contains("error:"), "{out}");
        assert_eq!(calls.text(), source.replace(CALL, "    bar(x) + y"));
        assert_eq!(std::fs::read_to_string(&wide).unwrap(), too_many_to_show());
    }

    #[test]
    fn incremental_write_create_evicts_parsed_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("created.rs");
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        // Seed a parsed entry, then remove the file so the create can fill the path.
        std::fs::write(&path, "fn stale() {}").unwrap();
        cache.get_or_parse(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(cache.has_parsed(&path));
        let request = json!({"cwd": dir.path(), "edits": [{"path": &path, "ops": [{
            "op": "create_file", "content": "fn fresh() {}"
        }]}]});
        let result = super::tool_write(&request, &session, &bloom, &cache).unwrap();
        assert!(result.contains("created"), "{result}");
        assert!(!cache.has_parsed(&path));
    }

    #[test]
    fn incremental_write_mixed_batch_preserves_rejected_and_unrelated_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let mut retained = Vec::new();
        for name in ["accepted", "rejected", "unrelated"] {
            let path = dir.path().join(format!("{name}.rs"));
            let source = format!("// {}\nfn {name}() {{}}\n", dir.path().display());
            std::fs::write(&path, source).unwrap();
            let old = cache.get_or_parse(&path).unwrap();
            let tag = read_for_tag(&session, &path);
            retained.push((path, old, tag));
        }
        let (accepted, old, tag) = &retained[0];
        let after = old.content().replace("accepted", "updated");
        let witness = crate::lang::treesitter::ParseWitness::new(&after);
        let (rejected, _, rejected_tag) = &retained[1];
        let request = json!({"cwd": dir.path(), "edits": [
            {"path": rejected, "tag": rejected_tag, "ops": [{
                "op": "replace_text", "old": "not_present", "new": "wrong"
            }]},
            {"path": accepted, "tag": tag, "ops": [{
                "op": "replace_text", "old": "accepted", "new": "updated"
            }]}
        ]});
        let result = super::tool_write(&request, &session, &bloom, &cache).unwrap();
        assert!(
            result.contains("error:") && result.contains("applied"),
            "{result}"
        );
        assert_eq!(
            cache.get_or_parse(accepted).unwrap().content().as_str(),
            after
        );
        assert_eq!(witness.count(), 0);
        assert_eq!(witness.incremental_count(), 1);
        for (path, snapshot, _) in &retained[1..] {
            assert!(Arc::ptr_eq(snapshot, &cache.get_or_parse(path).unwrap()));
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                snapshot.content().as_str()
            );
        }
    }

    #[test]
    fn incremental_write_failed_move_invalidates_already_committed_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.rs");
        let before = format!("// {}\nfn before() {{}}\n", dir.path().display());
        let after = before.replace("before", "changed");
        std::fs::write(&path, &before).unwrap();
        std::fs::write(dir.path().join("blocked"), "not a directory").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let old = cache.get_or_parse(&path).unwrap();
        let tag = read_for_tag(&session, &path);
        let witness = crate::lang::treesitter::ParseWitness::new(&after);
        let result = super::tool_write(
            &json!({"cwd": dir.path(), "edits": edits(&path, Some(&tag), json!([
                {"op": "replace_text", "old": "before", "new": "changed"},
                {"op": "move_file", "dest": "blocked/dest.rs"}
            ]))}),
            &session,
            &bloom,
            &cache,
        )
        .unwrap_err();
        assert!(result.contains("blocked"), "{result}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        assert_eq!(witness.count(), 0);
        assert_eq!(witness.incremental_count(), 0);
        assert!(!cache.has_parsed(&path));
        assert_eq!(cache.get_or_parse(&path).unwrap().content().as_str(), after);
        assert_eq!(witness.count(), 1);
        assert_eq!(old.content().as_str(), before);
    }

    #[test]
    fn incremental_write_cold_noop_and_external_changes_do_not_reuse_stale_trees() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.rs");
        let before = format!("// {}\nfn initial() {{}}\n", dir.path().display());
        let cold = before.replace("initial", "cold");
        std::fs::write(&path, &before).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let tag = read_for_tag(&session, &path);
        let cold_witness = crate::lang::treesitter::ParseWitness::new(&cold);
        let request = json!({"cwd": dir.path(), "edits": edits(&path, Some(&tag), json!([{
            "op": "replace_text", "old": "initial", "new": "cold"
        }]))});
        assert!(super::tool_write(&request, &session, &bloom, &cache)
            .unwrap()
            .contains("applied"));
        assert_eq!(cold_witness.count(), 0);
        assert_eq!(cold_witness.incremental_count(), 0);
        let retained = cache.get_or_parse(&path).unwrap();
        assert_eq!(retained.content().as_str(), cold);
        assert_eq!(cold_witness.count(), 1);

        let tag = read_for_tag(&session, &path);
        let noop = json!({"cwd": dir.path(), "edits": edits(&path, Some(&tag), json!([{
            "op": "replace_text", "old": "cold", "new": "cold"
        }]))});
        assert!(super::tool_write(&noop, &session, &bloom, &cache)
            .unwrap()
            .contains("no change"));
        assert!(Arc::ptr_eq(&retained, &cache.get_or_parse(&path).unwrap()));
        assert_eq!(cold_witness.count(), 1);
        assert_eq!(cold_witness.incremental_count(), 0);

        let external = before.replace("initial", "outside");
        crate::util::atomic_write_bytes(&path, external.as_bytes()).unwrap();
        let external_witness = crate::lang::treesitter::ParseWitness::new(&external);
        let tag = read_for_tag(&session, &path);
        let written = external.replace("outside", "after_external");
        let witness = crate::lang::treesitter::ParseWitness::new(&written);
        let request = json!({"cwd": dir.path(), "edits": edits(&path, Some(&tag), json!([{
            "op": "replace_text", "old": "outside", "new": "after_external"
        }]))});
        assert!(super::tool_write(&request, &session, &bloom, &cache)
            .unwrap()
            .contains("applied"));
        assert_eq!(external_witness.count(), 0);
        assert_eq!(witness.count(), 0);
        assert_eq!(
            witness.incremental_count(),
            0,
            "cached bytes differ from verified live bytes"
        );
        assert_eq!(
            cache.get_or_parse(&path).unwrap().content().as_str(),
            written
        );
        assert_eq!(witness.count(), 1);

        let newer = written.replace("after_external", "newer_external");
        let witness = crate::lang::treesitter::ParseWitness::new(&newer);
        crate::util::atomic_write_bytes(&path, newer.as_bytes()).unwrap();
        assert_eq!(cache.get_or_parse(&path).unwrap().content().as_str(), newer);
        assert_eq!(witness.count(), 1);
        assert_eq!(witness.incremental_count(), 0);
    }

    #[test]
    fn incremental_write_rename_and_delete_keep_unrelated_cache_warm() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.rs");
        let dest = dir.path().join("destination.rs");
        let other = dir.path().join("other.rs");
        let source = format!("// {}\nfn source() {{}}\n", dir.path().display());
        std::fs::write(&path, &source).unwrap();
        std::fs::write(&dest, "fn previous_destination() {}").unwrap();
        std::fs::write(&other, "fn unrelated() {}").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let old_source = cache.get_or_parse(&path).unwrap();
        let old_dest = cache.get_or_parse(&dest).unwrap();
        let unrelated = cache.get_or_parse(&other).unwrap();
        std::fs::remove_file(&dest).unwrap();
        let tag = read_for_tag(&session, &path);
        let witness = crate::lang::treesitter::ParseWitness::new(&source);
        let request = json!({"cwd": dir.path(), "edits": edits(&path, Some(&tag), json!([{
            "op": "move_file", "dest": dest
        }]))});
        let result = super::tool_write(&request, &session, &bloom, &cache).unwrap();
        assert!(result.contains("moved"), "{result}");
        assert!(!path.exists());
        assert!(!cache.has_parsed(&path));
        assert!(cache.get_or_parse(&path).is_none());
        assert!(!cache.has_parsed(&dest));
        assert_eq!(witness.count(), 0, "rename must not parse a new path");
        assert_eq!(witness.incremental_count(), 0);
        let moved = cache.get_or_parse(&dest).unwrap();
        assert_eq!(moved.content().as_str(), source);
        assert!(!Arc::ptr_eq(&old_dest, &moved));
        assert_eq!(witness.count(), 1);
        assert!(Arc::ptr_eq(
            &unrelated,
            &cache.get_or_parse(&other).unwrap()
        ));

        let tag = read_for_tag(&session, &dest);
        let request = json!({"cwd": dir.path(), "edits": edits(&dest, Some(&tag), json!([{
            "op": "delete_file"
        }]))});
        let result = super::tool_write(&request, &session, &bloom, &cache).unwrap();
        assert!(result.contains("removed"), "{result}");
        assert!(!dest.exists());
        assert!(!cache.has_parsed(&dest));
        assert!(cache.get_or_parse(&dest).is_none());
        assert_eq!(old_source.content().as_str(), source);
        assert_eq!(moved.content().as_str(), source);
        assert!(Arc::ptr_eq(
            &unrelated,
            &cache.get_or_parse(&other).unwrap()
        ));
    }

    fn tool_write_cold_cache(
        args: &Value,
        session: &Session,
        bloom: &Arc<BloomFilterCache>,
    ) -> Result<String, String> {
        super::tool_write(args, session, bloom, &OutlineCache::new())
    }

    fn services() -> (Session, Arc<BloomFilterCache>) {
        (Session::new(), Arc::new(BloomFilterCache::new()))
    }

    /// Build a one-section `edits` array Value. `ops` is the JSON ops array.
    fn edits(path: &Path, tag: Option<&str>, ops: Value) -> Value {
        let mut sec = serde_json::Map::new();
        sec.insert("path".into(), json!(path.to_str().unwrap()));
        if let Some(t) = tag {
            sec.insert("tag".into(), json!(t));
        }
        sec.insert("ops".into(), ops);
        json!([Value::Object(sec)])
    }

    /// Read a file in edit mode so the session records its whole-file-tag
    /// snapshot, and return the tag hex the read emitted in the `[path#TAG]`
    /// header. Fails the test if the header is absent.
    fn read_for_tag(session: &Session, path: &Path) -> String {
        let cache = OutlineCache::new();
        let out = crate::mcp::tools::tool_read(
            &json!({"paths": [path.to_str().unwrap()], "mode": "full", "cwd": path.parent().unwrap().to_str().unwrap()}),
            &cache,
            session,
        )
        .expect("edit-mode read");
        // cwd is the parent, so the header names the file relative to it.
        let marker = format!("{}#", rel(path));
        let idx = out
            .find(&marker)
            .unwrap_or_else(|| panic!("read must emit [path#TAG] header, got:\n{out}"));
        let after = &out[idx + marker.len()..];
        let tag: String = after.chars().take(4).collect();
        assert_eq!(tag.len(), 4, "4-hex tag expected, got {tag:?} in:\n{out}");
        tag
    }

    #[test]
    fn read_then_edit_round_trip_applies_without_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("a.rs");
        std::fs::write(&p, "fn a() {}\nfn b() {}\n").unwrap();
        let (session, bloom) = services();

        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "fn A() {}" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn A() {}\nfn b() {}\n",
            "replace 1 must replace only line 1"
        );
    }

    #[test]
    fn replace_content_ending_in_newline_adds_no_blank_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("a.rs");
        std::fs::write(&p, "fn a() {}\nfn b() {}\n").unwrap();
        let (session, bloom) = services();

        let tag = read_for_tag(&session, &p);
        // content ends in "\n" — must not splice an extra blank line, matching
        // the old grammar's finalize_payload trailing-blank strip.
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "fn A() {}\n" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn A() {}\nfn b() {}\n",
            "trailing newline in content must not add a blank line"
        );
    }

    #[test]
    fn edit_after_external_drift_recovers_not_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("drift.rs");
        std::fs::write(&p, "alpha\nbeta\nTARGET\ndelta\n").unwrap();
        let (session, bloom) = services();

        let tag = read_for_tag(&session, &p);
        std::fs::write(&p, "NEW1\nNEW2\nalpha\nbeta\nTARGET\ndelta\n").unwrap();

        let ops = json!([{ "op": "replace", "start": 3, "end": 3, "content": "RECOVERED" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("applied"),
            "expected recovery applied, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "NEW1\nNEW2\nalpha\nbeta\nRECOVERED\ndelta\n",
            "3-way merge must land the edit at the shifted position"
        );
    }

    #[test]
    fn conflicting_drift_yields_edit_rejected_not_silent_apply() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("conflict.rs");
        std::fs::write(&p, "a\nb\nTARGET\nd\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        std::fs::write(&p, "totally\ndifferent\ncontent\nhere\n").unwrap();
        let ops = json!([{ "op": "replace", "start": 3, "end": 3, "content": "NEW" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("error:") && out.contains("changed between read and edit"),
            "conflicting drift must be a Drift rejection, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "totally\ndifferent\ncontent\nhere\n",
            "rejected edit must not touch the file"
        );
    }

    /// Minimal seam for Finding 11: same line is drift-conflicted, not the
    /// whole file. Confirms rejection preserves unrelated surrounding lines
    /// and keeps the external change intact.
    #[test]
    fn same_line_drift_conflict_is_rejected_and_preserves_surrounding_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("same_line_conflict.rs");
        std::fs::write(&p, "a\nb\nTARGET\nd\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        // External process rewrites ONLY line 3, leaving a/b/d untouched.
        std::fs::write(&p, "a\nb\nEXTERNAL\nd\n").unwrap();
        let ops = json!([{ "op": "replace", "start": 3, "end": 3, "content": "NEW" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("same-line drift must be rejected, not silently applied");
        assert!(
            out.contains("error:") && out.contains("changed between read and edit"),
            "same-line drift must be a Drift rejection, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "a\nb\nEXTERNAL\nd\n",
            "rejected edit must keep the external change and leave a/b/d untouched"
        );
    }

    /// The #195 regression at the real read-to-write seam: one live Session
    /// reads the file (recording the head tag), an external process changes a
    /// nearby line, and the model edits a different line inside the same patch
    /// context window. The old exact-context patch apply rejected this; the
    /// 3-way merge must land BOTH non-overlapping changes. Runs both op shapes
    /// against the same freshly-read head tag.
    #[test]
    fn nearby_external_drift_merges_both_changes_not_rejects() {
        let base = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
        let external =
            "one\nTWO_EXTERNAL\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
        let expected = "one\nTWO_EXTERNAL\nthree\nfour\nFIVE_MODEL\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";

        // Both ops target line 5 and must survive the line-2 external change.
        let cases = [
            json!([{ "op": "replace", "start": 5, "end": 5, "content": "FIVE_MODEL" }]),
            json!([{ "op": "replace_text", "old": "five", "new": "FIVE_MODEL" }]),
        ];
        for ops in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let p = root.join("nearby.txt");
            std::fs::write(&p, base).unwrap();
            // One Session spans the read and the write, exactly as a live
            // process would; the external mutation lands between them.
            let (session, bloom) = services();
            let tag = read_for_tag(&session, &p);
            std::fs::write(&p, external).unwrap();

            let out = tool_write_cold_cache(
                &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
                &session,
                &bloom,
            )
            .expect("nearby drift must recover, not reject");
            assert!(out.contains("applied"), "expected applied, got:\n{out}");
            let final_bytes = std::fs::read_to_string(&p).unwrap();
            assert_eq!(
                final_bytes, expected,
                "3-way merge must land both non-overlapping changes"
            );
            assert!(
                final_bytes.ends_with('\n'),
                "fixture trailing newline must survive"
            );
        }
    }

    /// The drift branch must run the seen-lines gate exactly like the no-drift
    /// path: a symbol read displays only the symbol span, so after external
    /// drift an edit anchored on a never-displayed line is rejected — not
    /// silently recovered against the full snapshot.
    #[test]
    fn drift_branch_enforces_seen_lines_gate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("driftgate.rs");
        let content = "fn outer() {\n    let x = 1;\n}\nfn other() {\n    let y = 2;\n}\n";
        std::fs::write(&p, content).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();

        // Symbol read records only `outer`'s span (lines 1-3) as seen.
        crate::mcp::tools::tool_read(
            &json!({"paths": [format!("{}#outer", p.display())], "cwd": p.parent().unwrap().to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("symbol read");
        let tag = format!("{:04X}", compute_file_hash(content));

        // External drift: prepend a line so the tag no longer matches live.
        let drifted = format!("// prepended\n{content}");
        std::fs::write(&p, &drifted).unwrap();

        // Edit anchored on line 5 (inside `other`, never displayed) — on the
        // drift path this must still be rejected by the seen-lines gate.
        let ops = json!([{ "op": "replace", "start": 5, "end": 5, "content": "    let y = 9;" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("never displayed"),
            "drift branch must enforce seen-lines; unseen-line edit must be rejected, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            drifted,
            "rejected edit must not touch the file"
        );
    }

    /// A pure `delete_file` against an externally-drifted file must succeed:
    /// file-level intent is independent of content drift.
    #[test]
    fn pure_rem_on_drifted_file_removes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("remdrift.rs");
        std::fs::write(&p, "alpha\nbeta\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        // External drift.
        std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
        let ops = json!([{ "op": "delete_file" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("removed"),
            "pure delete_file on a drifted file must remove, not reject, got:\n{out}"
        );
        assert!(!p.exists(), "file must be deleted despite content drift");
    }

    /// A pure `move_file` against an externally-drifted file must move the
    /// (drifted) file rather than hard-reject.
    #[test]
    fn pure_mv_on_drifted_file_moves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("mvdrift.rs");
        std::fs::write(&p, "one\ntwo\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        std::fs::write(&p, "one\ntwo\nthree\n").unwrap();
        let ops = json!([{ "op": "move_file", "dest": "moved.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("moved"),
            "pure move_file on a drifted file must move, not reject, got:\n{out}"
        );
        assert!(!p.exists(), "source must be gone after move");
        assert_eq!(
            std::fs::read_to_string(root.join("moved.rs")).unwrap(),
            "one\ntwo\nthree\n",
            "the drifted live content is what moves"
        );
    }

    /// The drift path derives its file op through the canonical `FileOp::from_ops`
    /// guard, so two file ops in one drifted section are rejected as a conflict.
    #[test]
    fn conflicting_file_ops_on_drift_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("conflictops.rs");
        std::fs::write(&p, "x\ny\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        std::fs::write(&p, "x\ny\nz\n").unwrap();
        for ops in [
            json!([{"op": "delete_file"}, {"op": "move_file", "dest": "other.rs"}]),
            json!([
                {"op": "move_file", "dest": "other.rs"},
                {"op": "move_file", "dest": "../unreachable.rs"}
            ]),
        ] {
            let out = tool_write_cold_cache(
                &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
                &session,
                &bloom,
            )
            .expect_err("all sections failed → isError");
            assert!(
                out.contains("at most one create_file, delete_file, or move_file op"),
                "reject conflicts before resolving destinations:\n{out}"
            );
        }
        assert!(p.exists(), "rejected conflict must not remove the file");
        assert!(
            !root.join("other.rs").exists(),
            "rejected conflict must not move the file"
        );
    }

    /// A pure `delete_file` carrying a tag that was never recorded this session
    /// must be rejected as Fabricated and must not delete the file.
    #[test]
    fn pure_rem_with_fabricated_tag_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("neverread.rs");
        std::fs::write(&p, "alpha\nbeta\n").unwrap();
        let (session, bloom) = services();
        let bogus = format!(
            "{:04X}",
            crate::edit::tag::compute_file_hash("alpha\nbeta\n") ^ 0x1
        );
        let ops = json!([{ "op": "delete_file" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&bogus), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("not from this session"),
            "pure delete_file with a never-recorded tag must be Fabricated, got:\n{out}"
        );
        assert!(
            p.exists(),
            "fabricated-tag delete_file must not delete the file"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "alpha\nbeta\n",
            "fabricated-tag delete_file must leave the file untouched"
        );
    }

    /// A pure `move_file` carrying a never-recorded tag must be rejected as
    /// Fabricated and must not move the file.
    #[test]
    fn pure_mv_with_fabricated_tag_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("nevermoved.rs");
        std::fs::write(&p, "one\ntwo\n").unwrap();
        let (session, bloom) = services();
        let bogus = format!(
            "{:04X}",
            crate::edit::tag::compute_file_hash("one\ntwo\n") ^ 0x1
        );
        let ops = json!([{ "op": "move_file", "dest": "stolen.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&bogus), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("not from this session"),
            "pure move_file with a never-recorded tag must be Fabricated, got:\n{out}"
        );
        assert!(
            p.exists(),
            "fabricated-tag move_file must not move the source"
        );
        assert!(
            !root.join("stolen.rs").exists(),
            "fabricated-tag move_file must not create the destination"
        );
    }

    /// A 16-bit tag collision after external drift must not silently overwrite
    /// the live drift: when the recorded snapshot's content differs from live
    /// despite equal tags, the edit routes through recovery and is rejected.
    #[test]
    fn tag_collision_after_drift_does_not_silently_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("collide.rs");
        let original = "line one\n";
        std::fs::write(&p, original).unwrap();
        let (session, bloom) = services();

        let tag = read_for_tag(&session, &p);

        // Brute-force a different content that hashes to the same 16-bit tag.
        let base_tag = compute_file_hash(original);
        let mut colliding = None;
        for i in 0..500_000u32 {
            let cand = format!("candidate {i}\n");
            if compute_file_hash(&cand) == base_tag {
                colliding = Some(cand);
                break;
            }
        }
        let colliding = colliding.expect("16-bit collision found within search budget");
        assert_ne!(colliding, original, "collision must be different content");

        std::fs::write(&p, &colliding).unwrap();
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "overwrite" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("error:"),
            "colliding-tag edit over drifted content must be rejected, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            colliding,
            "rejected edit must leave the live (drifted) content intact"
        );
    }

    #[test]
    fn fabricated_tag_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("f.rs");
        std::fs::write(&p, "x\ny\n").unwrap();
        let (session, bloom) = services();
        let live_tag = crate::edit::tag::compute_file_hash("x\ny\n");
        let bogus = format!("{:04X}", live_tag ^ 0x1);
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "X" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&bogus), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("not from this session"),
            "unknown tag must be a Fabricated rejection, got:\n{out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\ny\n");
    }

    #[test]
    fn path_escape_via_dotdot_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (session, bloom) = services();
        let evil = Path::new("../evil.rs");
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "x" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(evil, Some("0000"), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("escapes") && out.contains(".."),
            "`..` traversal in a section path must be rejected, got:\n{out}"
        );
        assert!(
            !root.parent().unwrap().join("evil.rs").exists(),
            "no file may be created outside the root"
        );
    }

    #[test]
    fn absolute_path_outside_cwd_succeeds() {
        // Trust-absolute posture: an absolute section path OUTSIDE cwd (e.g. a
        // linked worktree) is written, not refused.
        let checkout = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("out.rs");
        std::fs::write(&target, "a\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &target);
        let ops = json!([{ "op": "replace", "start": 1, "end": 1, "content": "X" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&target, Some(&tag), ops), "cwd": checkout.path().to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("applied"),
            "absolute path outside cwd must be written (trust-absolute), got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "X\n",
            "the edit must land in the file outside cwd"
        );
    }

    #[test]
    fn mv_dest_escape_via_dotdot_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("m.rs");
        std::fs::write(&p, "content\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "move_file", "dest": "../escaped.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("escapes") && out.contains(".."),
            "move_file dest with `..` must be rejected, got:\n{out}"
        );
        assert!(p.exists(), "source file must remain after a rejected move");
        assert!(!root.parent().unwrap().join("escaped.rs").exists());
    }

    #[test]
    fn mv_moves_file_and_relocates_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("src.rs");
        std::fs::write(&p, "a\nb\nc\nd\n").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        // Range read records seen-lines {1,2} under the whole-file tag.
        crate::mcp::tools::tool_read(
            &json!({"paths": [format!("{}#1-2", p.display())], "cwd": p.parent().unwrap().to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("range read");
        let tag = format!("{:04X}", compute_file_hash("a\nb\nc\nd\n"));
        let ops = json!([{ "op": "move_file", "dest": "dest.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("moved"), "expected moved, got:\n{out}");
        assert!(!p.exists(), "source removed after move");
        let dest = root.join("dest.rs");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "a\nb\nc\nd\n");

        // The relocated snapshot must carry src's seen-lines {1,2}: an edit on
        // the never-displayed line 4 of dest is rejected by the seen-lines gate.
        let ops2 = json!([{ "op": "replace", "start": 4, "end": 4, "content": "D" }]);
        let rej = tool_write_cold_cache(
            &json!({"edits": edits(&dest, Some(&tag), ops2), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            rej.contains("never displayed"),
            "relocated snapshot must gate an unseen line at dest, got:\n{rej}"
        );
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "a\nb\nc\nd\n",
            "rejected edit must not touch dest"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mv_moves_file_and_relocates_snapshot_through_symlinked_dir() {
        // `link/` is a directory symlink to `real/`; every path passed to the
        // tools uses the `link/...` spelling so the canonical key minted at
        // record time (`real/...`, via canonicalize) diverges from the lexical
        // spelling. Only the parent dir is symlinked, so the fs ops still hit
        // the real file.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = link.join("src.rs");
        std::fs::write(real.join("src.rs"), "a\nb\nc\nd\n").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        // Range read via the `link/` spelling records seen-lines {1,2} under
        // the canonical `real/src.rs` key.
        crate::mcp::tools::tool_read(
            &json!({"paths": [format!("{}#1-2", p.display())], "cwd": link.to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("range read");
        let tag = format!("{:04X}", compute_file_hash("a\nb\nc\nd\n"));
        let ops = json!([{ "op": "move_file", "dest": "dest.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": link.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("moved"), "expected moved, got:\n{out}");
        let dest_link = link.join("dest.rs");
        assert_eq!(
            std::fs::read_to_string(real.join("dest.rs")).unwrap(),
            "a\nb\nc\nd\n"
        );

        // The relocated snapshot must carry src's seen-lines {1,2} even though
        // src and dest were only ever addressed via the `link/` spelling: an
        // edit on the never-displayed line 4 of dest is rejected by the
        // seen-lines gate. Pre-fix, canonicalizing after the rename falls back
        // to the unresolved `link/src.rs` lexical spelling, misses the
        // `real/src.rs` canonical key `record()` used, and the gate is
        // silently skipped.
        let ops2 = json!([{ "op": "replace", "start": 4, "end": 4, "content": "D" }]);
        let rej = tool_write_cold_cache(
            &json!({"edits": edits(&dest_link, Some(&tag), ops2), "cwd": link.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            rej.contains("never displayed"),
            "relocated snapshot must gate an unseen line at dest, got:\n{rej}"
        );
        assert_eq!(
            std::fs::read_to_string(real.join("dest.rs")).unwrap(),
            "a\nb\nc\nd\n",
            "rejected edit must not touch dest"
        );
    }

    #[test]
    fn mv_onto_existing_different_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src.rs");
        let dest = root.join("dest.rs");
        std::fs::write(&src, "source content\n").unwrap();
        std::fs::write(&dest, "dest content\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &src);
        let ops = json!([{ "op": "move_file", "dest": "dest.rs" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&src, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("already exists"),
            "move onto an existing different file must be rejected, got:\n{out}"
        );
        assert!(src.exists(), "source must remain after a rejected move");
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "dest content\n",
            "destination content must be untouched by the rejected move"
        );
    }

    #[test]
    fn rem_removes_file_and_invalidates_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("gone.rs");
        std::fs::write(&p, "bye\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "delete_file" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("removed"), "expected removed, got:\n{out}");
        assert!(!p.exists(), "file must be deleted by delete_file");

        // Recreate the path with fresh content. The pre-delete snapshot must have
        // been invalidated: the old tag is no longer known, so a stale-tag edit
        // is a Fabricated rejection ("not from this session").
        std::fs::write(&p, "fresh content here\n").unwrap();
        let stale = json!([{ "op": "replace", "start": 1, "end": 1, "content": "X" }]);
        let out2 = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), stale), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out2.contains("not from this session"),
            "post-delete edit with the old tag must be Fabricated, got:\n{out2}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fresh content here\n",
            "rejected stale edit must not touch the recreated file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rem_removes_file_and_invalidates_snapshot_through_symlinked_dir() {
        // `link/` is a directory symlink to `real/`; every path passed to the
        // tools uses the `link/...` spelling so the canonical key minted at
        // record time (`real/...`, via canonicalize) diverges from the lexical
        // spelling. Only the parent dir is symlinked, so the fs op still hits
        // the real file.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let p = link.join("gone.rs");
        std::fs::write(real.join("gone.rs"), "bye\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "delete_file" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": link.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("removed"), "expected removed, got:\n{out}");
        assert!(
            !real.join("gone.rs").exists(),
            "file must be deleted by delete_file"
        );

        // Recreate the path (via `real/`, since `link/` still resolves there)
        // with fresh content. The pre-delete snapshot must have been
        // invalidated: the old tag is no longer known, so a stale-tag edit is
        // a Fabricated rejection ("not from this session"). Pre-fix,
        // canonicalizing after the remove falls back to the unresolved
        // `link/gone.rs` lexical spelling, misses the `real/gone.rs` canonical
        // key `record()` used, so invalidation misses and the stale edit is
        // wrongly recovered instead.
        std::fs::write(real.join("gone.rs"), "fresh content here\n").unwrap();
        let stale = json!([{ "op": "replace", "start": 1, "end": 1, "content": "X" }]);
        let out2 = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), stale), "cwd": link.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out2.contains("not from this session"),
            "post-delete edit with the old tag must be Fabricated, got:\n{out2}"
        );
        assert_eq!(
            std::fs::read_to_string(real.join("gone.rs")).unwrap(),
            "fresh content here\n",
            "rejected stale edit must not touch the recreated file"
        );
    }

    #[test]
    fn tagless_section_seeds_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (session, bloom) = services();
        let p = root.join("new.rs");
        let ops = json!([{ "op": "prepend", "content": "fn seeded() {}" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn seeded() {}\n",
            "tagless section seeds the file with the inserted content"
        );
    }

    /// A tagless line-op section takes the live tag when this session displayed
    /// the live content, so the seen-lines gate checks the real record: a
    /// displayed line applies, and a line that was not displayed is not written.
    #[test]
    fn tagless_line_op_is_gated_by_the_lines_this_session_displayed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.rs");
        let mut original = String::new();
        for n in 1..=80 {
            let _ = writeln!(original, "l{n}");
        }
        std::fs::write(&path, &original).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let run = |line: u32| {
            let ops = json!([{"op": "replace", "start": line, "end": line, "content": "edited"}]);
            let args = json!({"cwd": dir.path(), "edits": edits(&path, None, ops)});
            match super::tool_write(&args, &session, &bloom, &cache) {
                Ok(out) => out,
                Err(e) => e,
            }
        };

        let cold = run(2);
        assert!(cold.contains("line 2 was never displayed"), "{cold}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let spec = format!("{}#1-10", path.to_str().unwrap());
        read_tag(dir.path(), &spec, "lines.rs#", &session, &cache);
        // The tagged path's confirm flow: show the unseen lines, hold the edit.
        let unseen = run(60);
        assert!(
            unseen.contains("never displayed under this tag, so nothing was written")
                && unseen.contains("60:l60"),
            "{unseen}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let applied = run(2);
        assert!(applied.contains("applied"), "{applied}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original.replacen("l2\n", "edited\n", 1)
        );
    }

    /// Line numbers carry no content check. After a write shifts lines, the
    /// numbers of the earlier view are stale, so a tagless line op is not
    /// filled from the write's snapshot and cannot land on a shifted line.
    #[test]
    fn tagless_line_op_after_a_write_is_not_filled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shift.rs");
        let mut original = String::new();
        for n in 1..=80 {
            let _ = writeln!(original, "l{n}");
        }
        std::fs::write(&path, &original).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let run = |ops: Value| {
            let args = json!({"cwd": dir.path(), "edits": edits(&path, None, ops)});
            match super::tool_write(&args, &session, &bloom, &cache) {
                Ok(out) => out,
                Err(e) => e,
            }
        };
        let spec = format!("{}#1-80", path.to_str().unwrap());
        read_tag(dir.path(), &spec, "shift.rs#", &session, &cache);

        let insert = run(json!([{"op": "insert_after", "line": 10, "content": "a\nb\nc"}]));
        assert!(insert.contains("applied"), "{insert}");
        let shifted = std::fs::read_to_string(&path).unwrap();
        assert_eq!(shifted.lines().nth(49), Some("l47"));

        // Line 50 of the read was l50; it is now line 53.
        let stale = run(json!([{"op": "replace", "start": 50, "end": 50, "content": "edited"}]));
        assert!(!stale.contains("applied"), "{stale}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), shifted);
    }

    #[test]
    fn tagless_text_swap_is_rejected_without_modifying_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("tagless.rs");
        let original = "head target\n";
        std::fs::write(&p, original).unwrap();
        let (session, _bloom) = services();
        let section = Section {
            path: p.to_string_lossy().into_owned(),
            tag: None,
            hold: None,
            ops: vec![Op::TextSwap {
                old: "target".into(),
                new: "replacement".into(),
            }],
        };
        let err = resolve_edit(&section, &p, &session, original, root).unwrap_err();
        match err {
            // The rejection names the exact section read that shows the match,
            // so one read supplies the tag and displays the matched lines.
            TilthError::EditRejected(message) => {
                assert!(
                    message.starts_with(
                        "replace_text/rewrite requires the [path#TAG] from a tilth_read or tilth_search"
                    ),
                    "unexpected rejection: {message}"
                );
                assert!(
                    message.contains("Call tilth_read paths [\"")
                        && message.contains("tagless.rs#1-1\"]"),
                    "rejection must name the read of the matched line: {message}"
                );
                assert!(
                    message.contains("over the tag cap"),
                    "rejection must name the over-cap case that has no tag: {message}"
                );
            }
            other => panic!("expected EditRejected, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    /// A resumed agent session runs in a new tilth process: a new `Session`
    /// over the same seen store keeps the lines the first one displayed, and
    /// only those, for the same content.
    #[test]
    fn a_new_session_in_the_checkout_keeps_saved_seen_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let state = dir.path().join("state");
        let p = root.join("a.rs");
        let original = "l1\nl2\nl3\nl4\n";
        std::fs::write(&p, original).unwrap();
        let first = Session::with_seen_dir(state.clone());
        let tag = first.record_snapshot(&p, original, [2, 3]).unwrap();
        first.save_seen(&root, first.take_unsaved_seen());

        let second = Session::with_seen_dir(state);
        let swap = |line: u32| Section {
            path: p.to_string_lossy().into_owned(),
            tag: Some(tag),
            hold: None,
            ops: vec![Op::Swap {
                start: line,
                end: line,
                payload: vec!["edited".into()],
            }],
        };
        let applied = resolve_edit(&swap(3), &p, &second, original, &root).unwrap();
        assert_eq!(applied.0, "l1\nl2\nedited\nl4\n");
        // Line 2 was displayed too, so it carries to the edited version.
        let carried = carried_seen_lines(&swap(3), &p, &second, original, &applied.0, &root);
        assert!(carried.contains(&2), "{carried:?}");
        assert!(
            resolve_edit(&swap(4), &p, &second, original, &root).is_err(),
            "line 4 was never displayed"
        );
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(
            resolve_edit(&swap(3), &p, &second, original, &elsewhere).is_err(),
            "another checkout does not share the record"
        );
    }

    #[test]
    fn replace_text_applies_through_tool_write_and_writes_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("swap.rs");
        std::fs::write(&p, "fn a() { target(); }\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace_text", "old": "target", "new": "renamed" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn a() { renamed(); }\n",
            "replace_text must substitute the matched text exactly once, in place"
        );
    }

    #[test]
    fn replace_text_with_absent_old_is_a_per_section_error_and_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("absent.rs");
        let original = "fn a() { present(); }\n";
        std::fs::write(&p, original).unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace_text", "old": "missing", "new": "renamed" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        // Decision 4: the not-found message teaches provenance — copy `old`
        // verbatim from the numbered read, naming the exact [path#TAG] source.
        assert_eq!(
            out,
            format!(
                "## {p}\nerror: text to replace was not found; copy old verbatim from the numbered lines of [{p}#{tag}] — do not retype it from memory or shell output (preview: missing)",
                p = rel(&p)
            )
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn replace_text_with_ambiguous_old_is_a_per_section_error_and_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("ambiguous.rs");
        let original = "fn a() { target(); }\nfn b() { target(); }\n";
        std::fs::write(&p, original).unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace_text", "old": "target", "new": "renamed" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert_eq!(
            out,
            format!(
                "## {}\nerror: text to replace matched at least 2 times; add neighboring lines to old so it matches once, or pass all:true to replace every match",
                rel(&p)
            )
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn drift_with_unmatched_replace_text_names_text_match_not_bare_drift() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("drift_swap.rs");
        std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        // Drift the file so its hash no longer matches the tag, and make sure
        // the replace_text anchor is absent from both the snapshot and the
        // drifted live text so recovery cannot land the edit either way.
        std::fs::write(&p, "alpha\nCHANGED\ngamma\n").unwrap();
        let ops = json!([{ "op": "replace_text", "old": "missing-text", "new": "replacement" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("Edit rejected for drift_swap.rs:"),
            "expected an Edit rejected message, got:\n{out}"
        );
        assert!(
            out.contains("The file also changed since the read that minted this tag"),
            "a drifted unmatched replace_text must report TextMatch, not bare Drift: {out}"
        );
        assert!(
            out.contains("copy old verbatim from the numbered lines of"),
            "drift + text-unmatched must still teach provenance: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "alpha\nCHANGED\ngamma\n",
            "rejected edit must not touch the file"
        );
    }

    #[test]
    fn create_file_creates_missing_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("newmod").join("thing.rs");
        let content = "fn thing() {}\n";
        let (session, bloom) = services();
        let ops = json!([{ "op": "create_file", "content": content }]);

        tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("create_file creates missing parent directory");

        assert_eq!(std::fs::read_to_string(&p).unwrap(), content);
    }

    #[test]
    fn create_file_new_file_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("created.rs");
        let content = "fn created() {}\n// exact\n";
        let (session, bloom) = services();
        let ops = json!([{ "op": "create_file", "content": content }]);

        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("create_file succeeds");

        let header_line = format!("[{}#", rel(&p));
        assert!(
            out.starts_with(&format!("## {}\ncreated\n{header_line}", rel(&p))),
            "expected created output with tag header, got: {out}"
        );
        assert!(
            !out.contains(content),
            "created output must not echo file body: {out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), content);
    }

    #[test]
    fn create_file_existing_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("existing.rs");
        let original = "original\n";
        std::fs::write(&p, original).unwrap();
        let (session, bloom) = services();
        let ops = json!([{ "op": "create_file", "content": "replacement\n" }]);

        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");

        assert_eq!(
            out,
            format!(
                "## {}\nerror: create_file target already exists: {} — tilth_read it, then edit it with replace_text, rewrite, or replace, or remove it first with delete_file",
                rel(&p),
                rel(&p)
            )
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn create_file_dangling_symlink_rejected_without_target_creation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("missing.rs");
        let link = root.join("link.rs");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (session, bloom) = services();
        let ops = json!([{ "op": "create_file", "content": "replacement\n" }]);

        let out = tool_write_cold_cache(
            &json!({"edits": edits(&link, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");

        assert_eq!(
            out,
            format!(
                "## {}\nerror: create_file target is a dangling symlink: {} — remove the link outside tilth_write, or choose another path",
                rel(&link),
                rel(&link)
            )
        );
        assert!(link.is_symlink(), "dangling symlink must remain untouched");
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert!(
            !target.exists(),
            "create_file must not create the symlink target"
        );
    }

    #[test]
    fn create_file_tag_present_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("tagged.rs");
        let (session, bloom) = services();
        let ops = json!([{ "op": "create_file", "content": "new\n" }]);

        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(&p, Some("ABCD"), ops),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");

        assert_eq!(
            out,
            format!(
                "## {}\nerror: create_file requires a tagless section for a new file: {} — drop the tag to create a new file, or use replace_text, rewrite, or replace to edit an existing one",
                rel(&p),
                rel(&p)
            )
        );
        assert!(!p.exists(), "tagged create must not create the file");
    }

    #[test]
    fn missing_edits_blob_rejected() {
        let (session, bloom) = services();
        let err = tool_write_cold_cache(&json!({}), &session, &bloom)
            .expect_err("no edits → top-level error");
        assert!(
            err.contains("edits"),
            "error must name the required param: {err}"
        );
    }

    /// A string `edits` (the legacy `[path#TAG]` grammar) is rejected with a
    /// teaching error that shows the JSON translation — before any file work.
    #[test]
    fn legacy_blob_string_yields_teaching_error() {
        let (session, bloom) = services();
        let err =
            tool_write_cold_cache(&json!({"edits": "[a.rs#0000]\nDEL 1\n"}), &session, &bloom)
                .expect_err("legacy blob string must be a teaching error");
        assert!(
            err.contains("JSON array"),
            "must teach the new shape: {err}"
        );
        assert!(
            err.contains("\"op\": \"delete\""),
            "must render the DEL as a delete op: {err}"
        );
    }

    /// A double-encoded array (JSON payload wrapped in a string) is rejected
    /// with an error naming the double-encoding and showing the unwrapped form.
    #[test]
    fn double_encoded_string_yields_teaching_error() {
        let (session, bloom) = services();
        let encoded = "[{\"path\":\"a.rs\",\"tag\":\"0000\",\"ops\":[]}]";
        let err = tool_write_cold_cache(&json!({"edits": encoded}), &session, &bloom)
            .expect_err("double-encoded array must be a teaching error");
        assert!(
            err.contains("double-encoded"),
            "must name the mistake: {err}"
        );
        assert!(
            err.contains("\"path\": \"a.rs\""),
            "must show the unwrapped form: {err}"
        );
    }

    /// An op that fails validation is rejected at the deserialize layer, naming
    /// the op and the offending field, before any file is touched.
    #[test]
    fn schema_rejection_names_op_and_field_before_file_touched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("keep.rs");
        std::fs::write(&p, "untouched\n").unwrap();
        let (session, bloom) = services();
        // `replace` missing its `content` field.
        let ops = json!([{ "op": "replace", "start": 1, "end": 2 }]);
        let err = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some("0000"), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("invalid op must be a top-level deserialize error");
        assert!(err.contains("replace"), "must name the op: {err}");
        assert!(err.contains("content"), "must name the field: {err}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "untouched\n",
            "no file may be touched when the op fails validation"
        );
    }

    /// More than 50 sections is rejected at the batch cap before any apply.
    #[test]
    fn batch_over_fifty_sections_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (session, bloom) = services();
        let sections: Vec<Value> = (0..51)
            .map(|i| {
                json!({
                    "path": format!("f{i}.rs"),
                    "tag": "0000",
                    "ops": [{ "op": "delete_file" }]
                })
            })
            .collect();
        let err = tool_write_cold_cache(
            &json!({"edits": Value::Array(sections), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("51 sections must exceed the cap");
        assert!(err.contains("50 sections"), "must name the cap: {err}");
    }

    #[test]
    fn multi_section_write_lands_edits_in_both_files() {
        // Wiring seam: the section loop must apply every section in one array,
        // landing independent edits in independent files.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("one.rs");
        let b = root.join("two.rs");
        std::fs::write(&a, "fn one() {}\n").unwrap();
        std::fs::write(&b, "fn two() {}\n").unwrap();
        let (session, bloom) = services();
        let tag_a = read_for_tag(&session, &a);
        let tag_b = read_for_tag(&session, &b);
        let edits_val = json!([
            {
                "path": a.to_str().unwrap(),
                "tag": tag_a,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn ONE() {}" }]
            },
            {
                "path": b.to_str().unwrap(),
                "tag": tag_b,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn TWO() {}" }]
            }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits_val, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert_eq!(
            out.matches("applied").count(),
            2,
            "both sections must apply, got:\n{out}"
        );
        assert!(out.contains(&format!("## {}", rel(&a))));
        assert!(out.contains(&format!("## {}", rel(&b))));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn ONE() {}\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "fn TWO() {}\n");
    }

    #[test]
    fn duplicate_path_in_one_call_is_rejected_second_section_only() {
        // Two sections for the same file must be refused on the second: the
        // seen_paths dedup guards against split, conflicting op groups.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("dup.rs");
        std::fs::write(&p, "fn a() {}\nfn b() {}\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let edits_val = json!([
            {
                "path": p.to_str().unwrap(),
                "tag": tag,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn A() {}" }]
            },
            {
                "path": p.to_str().unwrap(),
                "tag": tag,
                "ops": [{ "op": "replace", "start": 2, "end": 2, "content": "fn B() {}" }]
            }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits_val, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("per-section error returns Ok");
        assert!(
            out.contains("duplicate path"),
            "second section on same path must be a duplicate-path error, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn A() {}\nfn b() {}\n",
            "only the first section's edit lands; the duplicate is dropped"
        );
    }

    /// A `#symbol` edit-mode read records only the symbol's span as seen, so a
    /// tag-matched edit anchored INSIDE that span applies but one anchored on a
    /// never-displayed line is rejected.
    #[test]
    fn symbol_read_gates_edit_to_displayed_span() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("sym.rs");
        let content = "fn outer() {\n    let x = 1;\n}\nfn other() {\n    let y = 2;\n}\n";
        std::fs::write(&p, content).unwrap();
        let (session, bloom) = services();

        let cache = OutlineCache::new();
        let sym_out = crate::mcp::tools::tool_read(
            &json!({"paths": [format!("{}#outer", p.display())], "cwd": p.parent().unwrap().to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("symbol read");
        assert!(
            sym_out.lines().any(|l| l == "2:    let x = 1;"),
            "symbol read must display line 2 of the span, got:\n{sym_out}"
        );
        let tag = format!("{:04X}", compute_file_hash(content));

        // An edit anchored on line 5 (inside `other`, never displayed) is rejected.
        let reject_ops =
            json!([{ "op": "replace", "start": 5, "end": 5, "content": "    let y = 9;" }]);
        let reject = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), reject_ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            reject.contains("never displayed"),
            "edit on a line outside the read symbol span must be rejected, got:\n{reject}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            content,
            "rejected edit must not touch the file"
        );

        // An edit anchored on line 2 (inside the displayed span) applies.
        let ok_ops =
            json!([{ "op": "replace", "start": 2, "end": 2, "content": "    let x = 42;" }]);
        let ok = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ok_ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            ok.contains("applied"),
            "in-span edit must apply, got:\n{ok}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn outer() {\n    let x = 42;\n}\nfn other() {\n    let y = 2;\n}\n"
        );
    }

    /// A `mode:signature` read records nothing, so it must not grant seen-lines
    /// that would poison a later range read's unseen-anchor gate.
    #[test]
    fn signature_read_grants_no_seen_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("sig.rs");
        let content = "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n";
        std::fs::write(&p, content).unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();

        crate::mcp::tools::tool_read(
            &json!({"paths": [p.to_str().unwrap()], "mode": "signature", "cwd": p.parent().unwrap().to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("signature read");
        crate::mcp::tools::tool_read(
            &json!({"paths": [format!("{}#1-1", p.display())], "cwd": p.parent().unwrap().to_str().unwrap()}),
            &cache,
            &session,
        )
        .expect("range read");

        let tag = format!("{:04X}", compute_file_hash(content));
        let ops = json!([{ "op": "replace", "start": 3, "end": 3, "content": "fn C() {}" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert!(
            out.contains("never displayed"),
            "signature read must not grant seen-lines; line-3 edit must be rejected, got:\n{out}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), content);
    }

    /// A file with no trailing newline round-trips: the read mints a tag, and a
    /// tag-matched replace lands on the intended line without corrupting the
    /// missing-final-newline shape.
    #[test]
    fn no_trailing_newline_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("nonl.rs");
        std::fs::write(&p, "fn a() {}\nfn b() {}").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace", "start": 2, "end": 2, "content": "fn B() {}" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn a() {}\nfn B() {}",
            "replace 2 replaces line 2 and preserves the no-trailing-newline shape"
        );
    }

    /// An integer op field beyond u32 range is rejected at the deserialize
    /// layer — naming the op — before any file is touched. Locks the numeric
    /// bound of the "reject before any file work" acceptance criterion.
    #[test]
    fn u32_out_of_range_op_field_rejected_before_file_touched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("bounds.rs");
        std::fs::write(&p, "untouched\n").unwrap();
        let (session, bloom) = services();
        // start = u32::MAX + 1 — out of range for the wire field.
        let ops = json!([{ "op": "replace", "start": 4_294_967_296i64, "end": 1, "content": "x" }]);
        let err = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some("0000"), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("out-of-range integer must be a top-level deserialize error");
        assert!(err.contains("replace"), "must name the op: {err}");
        assert!(err.contains("u32"), "must name the expected type: {err}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "untouched\n",
            "no file may be touched when an op field is out of range"
        );
    }

    /// An unrecognized `op` verb is rejected at the deserialize layer, echoing
    /// the offending verb, before any file is touched.
    #[test]
    fn unknown_op_verb_rejected_naming_the_verb() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("keepverb.rs");
        std::fs::write(&p, "stable\n").unwrap();
        let (session, bloom) = services();
        let ops = json!([{ "op": "frobnicate", "start": 1, "end": 1 }]);
        let err = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some("0000"), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("unknown verb must be a top-level deserialize error");
        assert!(err.contains("frobnicate"), "must echo the bad verb: {err}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "stable\n",
            "no file may be touched when the op verb is unknown"
        );
    }

    /// Deserialize is all-or-nothing: an invalid op in a LATER section aborts
    /// the whole call before the apply loop, so a valid earlier section's file
    /// is left untouched. Best-effort per-section reporting begins only at the
    /// apply stage, never at the deserialize gate.
    #[test]
    fn deserialize_failure_in_later_section_leaves_earlier_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("first.rs");
        let b = root.join("second.rs");
        std::fs::write(&a, "fn keep() {}\n").unwrap();
        std::fs::write(&b, "fn other() {}\n").unwrap();
        let (session, bloom) = services();
        let tag_a = read_for_tag(&session, &a);
        // Section 0 is valid and would apply; section 1 carries an invalid op.
        let edits_val = json!([
            {
                "path": a.to_str().unwrap(),
                "tag": tag_a,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn KEEP() {}" }]
            },
            {
                "path": b.to_str().unwrap(),
                "tag": "0000",
                "ops": [{ "op": "replace", "start": 1, "end": 1 }]
            }
        ]);
        let err = tool_write_cold_cache(
            &json!({"edits": edits_val, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("invalid op in a later section must abort the whole call");
        assert!(
            err.contains("content"),
            "must name the missing field: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "fn keep() {}\n",
            "the valid earlier section's file must be untouched when a later section fails to deserialize"
        );
    }

    #[test]
    fn create_file_combined_with_content_op_is_a_file_op_conflict_and_does_not_create() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("conflict_create.rs");
        let (session, bloom) = services();
        let ops = json!([
            { "op": "create_file", "content": "fn created() {}\n" },
            { "op": "append", "content": "fn extra() {}" }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert_eq!(
            out,
            format!("## {}\nerror: {}", rel(&p), ApplyError::FileOpConflict)
        );
        assert!(
            !p.exists(),
            "create_file combined with a content op must not create the file"
        );
    }

    #[test]
    fn two_create_file_ops_in_one_section_is_a_file_op_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("double_create.rs");
        let (session, bloom) = services();
        let ops = json!([
            { "op": "create_file", "content": "first\n" },
            { "op": "create_file", "content": "second\n" }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("all sections failed → isError");
        assert_eq!(
            out,
            format!("## {}\nerror: {}", rel(&p), ApplyError::FileOpConflict)
        );
        assert!(
            !p.exists(),
            "two create_file ops in one section must not create the file"
        );
    }

    /// Decision 5: an exact-miss `replace_text` that resolves only through the
    /// whitespace-normalized fallback applies over the original span and flags
    /// the normalization on the status line.
    #[test]
    fn replace_text_normalized_match_notes_whitespace_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("ws.rs");
        // The file indents with a tab; the edit's `old` uses spaces, so the
        // exact match fails and only the normalized fallback can land it.
        std::fs::write(&p, "fn a() {\n\tlet y = 2;\n}\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let ops = json!([{ "op": "replace_text", "old": "    let y = 2;", "new": "let y = 42;" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("applied (matched with whitespace normalization)"),
            "status line must flag the normalized fallback, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "fn a() {\n\tlet y = 42;\n}\n",
            "new splices over the original span, preserving the file's tab indent"
        );
    }

    /// F6/F7 regression: a drifted tag plus an `old` that only matches after
    /// whitespace normalization must recover through the 3-way-merge path AND
    /// still carry the normalized-match note, not just "applied".
    #[test]
    fn drifted_tag_with_normalized_replace_text_notes_whitespace_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("drift_ws.rs");
        std::fs::write(&p, "fn a() {\n\tlet y = 2;\n}\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        // External edit prepends an unrelated line, drifting the tag while
        // leaving the target line's tab indent (and its surrounding context)
        // untouched, so the 3-way merge still lands cleanly.
        std::fs::write(&p, "// note\nfn a() {\n\tlet y = 2;\n}\n").unwrap();

        // `old` uses spaces where the file uses a tab, so only the
        // whitespace-normalized fallback can resolve the swap.
        let ops = json!([{ "op": "replace_text", "old": "    let y = 2;", "new": "let y = 42;" }]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("drifted write recovers");
        assert!(
            out.contains("applied (matched with whitespace normalization)"),
            "recovered status line must flag the normalized fallback, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "// note\nfn a() {\n\tlet y = 42;\n}\n",
            "3-way merge must land the normalized swap at the shifted position"
        );
    }

    /// F6/F7 regression: one section combining `move_file` with a
    /// whitespace-normalized `replace_text` must carry the normalization
    /// suffix on the `moved` status line, not just the bare move.
    #[test]
    fn move_file_combined_with_normalized_replace_text_notes_whitespace_normalization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("mv_ws.rs");
        std::fs::write(&p, "fn a() {\n\tlet y = 2;\n}\n").unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);

        let ops = json!([
            { "op": "move_file", "dest": "mv_ws_dest.rs" },
            { "op": "replace_text", "old": "    let y = 2;", "new": "let y = 42;" }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits(&p, Some(&tag), ops), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(
            out.contains("moved (matched with whitespace normalization)"),
            "status line must carry both the move and the normalization suffix, got:\n{out}"
        );
        assert!(!p.exists(), "source removed after move");
        assert_eq!(
            std::fs::read_to_string(root.join("mv_ws_dest.rs")).unwrap(),
            "fn a() {\n\tlet y = 42;\n}\n",
            "the normalized swap must land in the moved content"
        );
    }

    /// Decision 6: a call whose only section is rejected surfaces `isError: true`
    /// (an `Err` from `tool_write`), so dashboards keyed on the MCP flag see it.
    #[test]
    fn sole_rejected_section_surfaces_is_error() {
        // Two sections, both rejected: the call must surface isError (Err) AND
        // the joined body must name both files, not just report the flag.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("a.rs");
        let b = root.join("b.rs");
        std::fs::write(&a, "fn a() {}\n").unwrap();
        std::fs::write(&b, "fn b() {}\n").unwrap();
        let (session, bloom) = services();
        let bogus_a = format!("{:04X}", compute_file_hash("fn a() {}\n") ^ 0x1);
        let bogus_b = format!("{:04X}", compute_file_hash("fn b() {}\n") ^ 0x1);
        let edits_val = json!([
            {
                "path": a.to_str().unwrap(),
                "tag": bogus_a,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "X" }]
            },
            {
                "path": b.to_str().unwrap(),
                "tag": bogus_b,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "Y" }]
            }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits_val, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect_err("every section failed → isError:true");
        assert!(
            out.contains(&format!("## {}\nerror:", rel(&a))),
            "missing a's block, got:\n{out}"
        );
        assert!(
            out.contains(&format!("## {}\nerror:", rel(&b))),
            "missing b's block, got:\n{out}"
        );
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn a() {}\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "fn b() {}\n");
    }

    /// Decision 6: a mixed call (one section applies, one is rejected) stays
    /// `isError: false` (an `Ok`) and carries both section blocks.
    #[test]
    fn mixed_call_one_rejection_stays_ok_with_both_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("good.rs");
        let b = root.join("bad.rs");
        std::fs::write(&a, "fn a() {}\n").unwrap();
        std::fs::write(&b, "fn b() {}\n").unwrap();
        let (session, bloom) = services();
        let tag_a = read_for_tag(&session, &a);
        let bogus = format!("{:04X}", compute_file_hash("fn b() {}\n") ^ 0x1);
        let edits_val = json!([
            {
                "path": a.to_str().unwrap(),
                "tag": tag_a,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn A() {}" }]
            },
            {
                "path": b.to_str().unwrap(),
                "tag": bogus,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": "fn B() {}" }]
            }
        ]);
        let out = tool_write_cold_cache(
            &json!({"edits": edits_val, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("a mixed call keeps isError:false (Ok)");
        assert!(
            out.contains("applied"),
            "the good section must apply, got:\n{out}"
        );
        assert!(
            out.contains("not from this session"),
            "the bad section must still report its error, got:\n{out}"
        );
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn A() {}\n");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "fn b() {}\n",
            "the rejected section must not touch its file"
        );
    }

    #[test]
    fn large_one_line_edit_does_not_echo_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("large.txt");
        let original = (1..=1031)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 1, "end": 1, "content": "changed" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("write ok");
        assert!(out.contains("applied"), "expected applied, got:\n{out}");
        assert!(
            out.contains("changed 1") && !out.contains("1:changed"),
            "receipt must name the changed line without echoing it: {out}"
        );
        assert!(out.len() < 300, "slim receipt grew to {} bytes", out.len());
    }

    /// The label a write/read prints for a file directly under `cwd`.
    fn rel(path: &Path) -> String {
        path.file_name().unwrap().to_str().unwrap().to_string()
    }

    fn tag_from_output(path: &Path, output: &str) -> String {
        let marker = format!("{}#", rel(path));
        let idx = output
            .find(&marker)
            .unwrap_or_else(|| panic!("write must emit [path#TAG] header, got:\n{output}"));
        output[idx + marker.len()..].chars().take(4).collect()
    }

    #[test]
    fn diff_output_stays_bounded_for_a_large_one_line_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("large-diff.txt");
        let original = (1..=1031)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let tag = read_for_tag(&session, &p);
        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 1, "end": 1, "content": "changed" }])
                ),
                "diff": true,
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("write with diff");
        assert!(
            out.contains("── diff ──"),
            "diff heading must remain visible: {out}"
        );
        assert!(
            !out.contains("1031:line 1031"),
            "diff must not echo the whole file"
        );
        assert!(
            out.len() < 20_000,
            "bounded diff output grew to {} bytes",
            out.len()
        );
    }

    #[test]
    fn blank_changed_row_is_reported_and_authorized() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.txt");
        std::fs::write(&path, "before\nold\nafter").unwrap();
        let (session, bloom) = services();
        let cache = OutlineCache::new();
        let read = json!({"cwd": dir.path(), "paths": ["b.txt"]});
        let out = crate::mcp::tools::read::tool_read(&read, &cache, &session).unwrap();
        let tag = &out[out.find("b.txt#").unwrap() + 6..][..4];
        let edit = |tag: &str, start: u32, content: &str| {
            let args = json!({"cwd": dir.path(), "edits": [{"path": "b.txt", "tag": tag,
                "ops": [{"op": "replace", "start": start, "end": start, "content": content}]}]});
            tool_write(&args, &session, &bloom, &cache)
        };
        // Content "\n" is one blank row; "" would delete the line.
        let receipt = edit(tag, 2, "\n").unwrap();
        assert!(receipt.contains("changed 2"), "{receipt}");
        let new_tag = &receipt[receipt.find("b.txt#").unwrap() + 6..][..4];
        edit(new_tag, 2, "again").expect("the authored blank line must be editable");
    }

    #[test]
    fn no_diff_write_keeps_source_budget_for_changed_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("source-budget.txt");
        let original_line = "x".repeat(4 * 5_880 - 3);
        let replacement_line = format!("{}y", "x".repeat(4 * 5_880 - 4));
        let original = format!("{original_line}\ncontext");
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let tag = session
            .record_snapshot(&p, &original, [1, 2])
            .map(|tag| format!("{tag:04X}"))
            .unwrap();

        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 1, "end": 1, "content": replacement_line }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("write without diff");

        assert!(
            out.contains("changed 1") && !out.contains(&replacement_line),
            "the receipt must name the changed line without echoing it"
        );
        assert_eq!(
            session.snapshots().head(&p).unwrap().seen_lines,
            HashSet::from([1, 2]),
            "the authored line and the unchanged line seen before it stay authorized"
        );
    }

    #[test]
    fn write_diff_truncation_names_write_specific_follow_up() {
        let before = "a".repeat(10_000);
        let after = "b".repeat(10_000);
        let output = render_bounded_diff(Some(&before), &after);

        assert!(
            output.contains(
                "use shell `git diff` to review Git changes; it may differ from this write patch."
            ),
            "truncated write diff must name its follow-up: {output}"
        );
        assert!(
            !output.contains("raise `budget`"),
            "write diff must not suggest an ignored budget parameter: {output}"
        );
    }
    #[test]
    fn omitted_lines_are_not_authorized_by_the_fresh_write_tag() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("hidden.rs");
        let original = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let initial_tag = session
            .record_snapshot(&p, &original, 1..=10)
            .map(|tag| format!("{tag:04X}"))
            .unwrap();
        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&initial_tag),
                    json!([{ "op": "replace", "start": 1, "end": 1, "content": "changed" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("first write");
        let fresh_tag = tag_from_output(&p, &out);
        let err = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&fresh_tag),
                    json!([{ "op": "replace", "start": 50, "end": 50, "content": "hidden" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect_err("hidden line must require a reread");
        assert!(
            err.contains("never displayed"),
            "expected provenance error: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            format!(
                "changed\n{}",
                (2..=100)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        );
    }

    fn create_for_test(
        p: &std::path::Path,
        root: &std::path::Path,
        content: &str,
        session: &crate::session::Session,
        bloom: &std::sync::Arc<crate::index::bloom::BloomFilterCache>,
    ) -> String {
        let created = tool_write_cold_cache(
            &json!({
                "edits": edits(p, None, json!([{ "op": "create_file", "content": content }])),
                "cwd": root.to_str().unwrap()
            }),
            session,
            bloom,
        )
        .expect("create");
        tag_from_output(p, &created)
    }

    #[test]
    fn create_tag_authorizes_edits_to_created_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("created.rs");
        let content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, &content, &session, &bloom);
        tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 2, "end": 2, "content": "edited" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("line edit on created line");
        tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace_text", "old": "line 9", "new": "nine" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("replace_text on created line");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("edited") && text.contains("nine"), "{text}");
    }

    #[test]
    fn create_tag_survives_external_format_drift() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("created.go");
        let content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, &content, &session, &bloom);
        std::fs::write(&p, format!("{content}\n\n\n")).unwrap();
        tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 3, "end": 3, "content": "edited" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("edit of created line applies through drift recovery");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("edited") && !text.contains("line 3\n"),
            "{text}"
        );
    }

    #[test]
    fn create_tag_rejects_lines_beyond_created_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("created.go");
        let content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, &content, &session, &bloom);
        std::fs::write(&p, format!("{content}\nextra 11\nextra 12\n")).unwrap();
        let err = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 12, "end": 12, "content": "x" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect_err("line outside created content");
        assert!(err.contains("never displayed"), "{err}");
    }

    #[test]
    fn huge_single_line_edit_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("huge.txt");
        let original = "x".repeat(200_000);
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let tag = session
            .record_snapshot(&p, &original, [1])
            .map(|tag| format!("{tag:04X}"))
            .unwrap();
        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&tag),
                    json!([{ "op": "replace", "start": 1, "end": 1, "content": "changed" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("huge line write");
        assert!(
            out.contains("changed 1") && !out.contains("1:changed"),
            "receipt must name the changed line without echoing it: {out}"
        );
        assert!(
            !out.contains(&original[..1024]),
            "source line leaked into output"
        );
        assert!(
            crate::types::estimate_tokens(out.len() as u64) <= WRITE_RESPONSE_BUDGET,
            "single-line response exceeded budget: {} bytes",
            out.len()
        );
        assert_eq!(
            session.snapshots().head(&p).unwrap().seen_lines,
            HashSet::from([1]),
            "provenance must match the displayed line"
        );
    }

    #[test]
    fn twenty_sections_bound_source_and_diff_and_preserve_each_result() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (session, bloom) = services();
        let mut sections = Vec::new();
        let mut paths = Vec::new();
        for index in 0..20 {
            let p = root.join(format!("batch-{index}.txt"));
            let original = (1..=50)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&p, &original).unwrap();
            let tag = session
                .record_snapshot(&p, &original, [1])
                .map(|tag| format!("{tag:04X}"))
                .unwrap();
            sections.push(json!({
                "path": p.to_str().unwrap(),
                "tag": tag,
                "ops": [{ "op": "replace", "start": 1, "end": 1, "content": format!("changed {index}") }]
            }));
            paths.push(p);
        }
        let out = tool_write_cold_cache(
            &json!({"edits": sections, "diff": true, "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("twenty-section write");
        assert!(
            crate::types::estimate_tokens(out.len() as u64) <= WRITE_RESPONSE_BUDGET,
            "aggregate response exceeded budget: {} bytes",
            out.len()
        );
        for p in paths {
            let marker = format!("## {}\n", rel(&p));
            let start = out.find(&marker).unwrap();
            let rest = &out[start..];
            let block = rest.split("\n\n---\n\n").next().unwrap();
            assert!(
                block.contains("applied"),
                "missing success for {p:?}: {block}"
            );
            let fresh_tag = format!("{:04X}", session.snapshots().head(&p).unwrap().tag);
            assert!(
                block.contains(&format!("[{}#{}]", rel(&p), fresh_tag)),
                "missing fresh tag for {p:?}: {block}"
            );
            assert!(
                block.contains("── diff ──"),
                "missing diff for {p:?}: {block}"
            );
            assert!(
                block.contains("\nchanged 1\n"),
                "missing changed-line receipt for {p:?}: {block}"
            );
            assert_eq!(
                session.snapshots().head(&p).unwrap().seen_lines,
                HashSet::from([1]),
                "seen lines must equal the authored line for {p:?}"
            );
        }
    }

    #[test]
    fn mixed_failure_keeps_long_error_and_bounded_success() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let good = root.join("good.txt");
        let original = "one\ntwo\nthree\n";
        std::fs::write(&good, original).unwrap();
        let bad = std::path::PathBuf::from(format!("{}bad.txt", "../".repeat(180)));
        let (session, bloom) = services();
        let tag = session
            .record_snapshot(&good, original, [1])
            .map(|tag| format!("{tag:04X}"))
            .unwrap();
        let out = tool_write_cold_cache(
            &json!({
                "edits": [
                    {"path": good.to_str().unwrap(), "tag": tag, "ops": [{"op": "replace", "start": 1, "end": 1, "content": "ONE"}]},
                    {"path": bad.to_str().unwrap(), "tag": "0000", "ops": [{"op": "replace", "start": 1, "end": 1, "content": "bad"}]}
                ],
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("mixed calls return successful result");
        assert!(
            out.contains("## "),
            "section statuses must remain visible: {out}"
        );
        assert!(out.contains("applied"), "success status was lost: {out}");
        assert!(
            out.contains(bad.to_string_lossy().as_ref()),
            "long error path was lost"
        );
        assert!(out.contains("escapes"), "failure reason was lost: {out}");
        assert!(
            out.len() < 20_000,
            "successful output was not bounded: {}",
            out.len()
        );
    }

    #[test]
    fn stale_recovery_emits_fresh_tag_and_keeps_hidden_anchors_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("stale.txt");
        let original = (1..=100)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&p, &original).unwrap();
        let (session, bloom) = services();
        let initial_tag = session
            .record_snapshot(&p, &original, [2])
            .map(|tag| format!("{tag:04X}"))
            .unwrap();
        std::fs::write(&p, format!("external\n{original}")).unwrap();
        let out = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&initial_tag),
                    json!([{ "op": "replace", "start": 2, "end": 2, "content": "updated" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect("stale edit recovers");
        let fresh_tag = tag_from_output(&p, &out);
        let current = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            fresh_tag,
            format!("{:04X}", compute_file_hash(&current)),
            "write tag must match recovered full source"
        );
        assert!(
            out.contains("applied") && out.contains("changed 3"),
            "recovered output lost status/changed line: {out}"
        );
        let err = tool_write_cold_cache(
            &json!({
                "edits": edits(
                    &p,
                    Some(&fresh_tag),
                    json!([{ "op": "replace", "start": 90, "end": 90, "content": "hidden" }])
                ),
                "cwd": root.to_str().unwrap()
            }),
            &session,
            &bloom,
        )
        .expect_err("hidden stale anchor must require a reread");
        assert!(
            err.contains("never displayed"),
            "missing provenance error: {err}"
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), current);
    }

    // ---- press attack: request-cuts adversarial ----

    fn line_edit(
        p: &std::path::Path,
        root: &std::path::Path,
        tag: &str,
        line: u32,
        content: &str,
        session: &crate::session::Session,
        bloom: &std::sync::Arc<crate::index::bloom::BloomFilterCache>,
    ) -> Result<String, String> {
        tool_write_cold_cache(
            &json!({
                "edits": edits(p, Some(tag), json!([{ "op": "replace", "start": line, "end": line, "content": content }])),
                "cwd": root.to_str().unwrap()
            }),
            session,
            bloom,
        )
    }

    #[test]
    fn create_empty_file_authorizes_no_line_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("empty.rs");
        let (session, bloom) = services();
        let created = tool_write_cold_cache(
            &json!({"edits": edits(&p, None, json!([{ "op": "create_file", "content": "" }])), "cwd": root.to_str().unwrap()}),
            &session,
            &bloom,
        )
        .expect("create empty");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "");
        if created.contains(&format!("{}#", rel(&p))) {
            let tag = tag_from_output(&p, &created);
            let outcome = line_edit(&p, root, &tag, 1, "x", &session, &bloom);
            assert!(
                outcome.is_err(),
                "line 1 of an empty create was never authored: {outcome:?}"
            );
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "");
        }
    }

    #[test]
    fn create_without_trailing_newline_authorizes_exactly_its_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("nonl.go");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, "a\nb\nc", &session, &bloom);
        line_edit(&p, root, &tag, 3, "C", &session, &bloom)
            .expect("last unterminated line is authored");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\nb\nC");
        let (session, bloom) = services();
        let tag = create_for_test(&root.join("nonl2.go"), root, "a\nb\nc", &session, &bloom);
        let err = line_edit(&root.join("nonl2.go"), root, &tag, 4, "d", &session, &bloom)
            .expect_err("line 4 was never authored");
        assert!(
            err.contains("line 4 is past the end of the file, which has 3 lines"),
            "{err}"
        );
    }

    #[test]
    fn create_with_trailing_newline_does_not_authorize_the_phantom_next_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("nl.go");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, "a\nb\n", &session, &bloom);
        let outcome = line_edit(&p, root, &tag, 3, "phantom", &session, &bloom);
        assert!(outcome.is_err(), "line 3 does not exist: {outcome:?}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\nb\n");
    }

    #[test]
    fn create_crlf_content_authorizes_every_created_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for line in 1..=3u32 {
            let p = root.join(format!("crlf{line}.go"));
            let (session, bloom) = services();
            let tag = create_for_test(&p, root, "a\r\nb\r\nc\r\n", &session, &bloom);
            let outcome = line_edit(&p, root, &tag, line, "z", &session, &bloom);
            assert!(outcome.is_ok(), "line {line} of a CRLF create: {outcome:?}");
        }
    }

    #[test]
    fn create_tag_after_external_top_insertion_edits_the_authored_line_not_the_intruder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("shift.go");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, "one\ntwo\nthree\n", &session, &bloom);
        std::fs::write(&p, "ext1\next2\none\ntwo\nthree\n").unwrap();
        let outcome = line_edit(&p, root, &tag, 1, "ONE", &session, &bloom);
        let text = std::fs::read_to_string(&p).unwrap();
        // Either the edit is refused (file untouched) or it lands on the authored
        // line; it must never overwrite the external line the model never saw.
        assert!(
            text.contains("ext1") && text.contains("ext2"),
            "{outcome:?} {text}"
        );
        if outcome.is_ok() {
            assert!(text.contains("ONE") && !text.contains("\none\n"), "{text}");
        }
    }

    #[test]
    fn create_tag_after_external_top_insertion_rejects_shifted_line_numbers_beyond_created_content()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("shift2.go");
        let (session, bloom) = services();
        let tag = create_for_test(&p, root, "one\ntwo\nthree\n", &session, &bloom);
        let drifted = "ext1\next2\none\ntwo\nthree\n";
        std::fs::write(&p, drifted).unwrap();
        for line in [4u32, 5] {
            let outcome = line_edit(&p, root, &tag, line, "HIJACK", &session, &bloom);
            assert!(
                outcome.is_err(),
                "line {line} was never authored: {outcome:?}"
            );
            assert_eq!(std::fs::read_to_string(&p).unwrap(), drifted);
        }
    }
}

#[cfg(test)]
mod receipt_tests;
