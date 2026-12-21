//! `tilth_read` — batched file reads with smart view, suffix grammar
//! (`#n-m` / `#n` / `#heading` / `#symbol`), mode override
//! (`auto` / `full` / `signature` / `stripped`), and `if_modified_since` headers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::cache::OutlineCache;
use crate::mcp::path_suffix::PathSuffix;
use crate::session::Session;

mod plan;

const PATHS_SHAPE_EXAMPLE: &str = "paths: [\"a.rs\", \"b.rs\"]";

/// Header token pad reserved for truncation metadata (`truncated`,
/// `truncated_at_line`, `original_line_count`) that a caller may still add
/// after computing the body budget.
const HEADER_META_PAD_TOKENS: u64 = 16;

/// Minimum token amount the batch shrink loop removes from `available` per
/// pass, so a tiny `excess` still makes visible progress.
const BATCH_SHRINK_STEP_MIN: u64 = 16;

fn batching_note() -> String {
    format!(
        "\n\n> Note: paths accepts an array — batch related files in one call, e.g. {PATHS_SHAPE_EXAMPLE}."
    )
}

pub(in crate::mcp) fn tool_read(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
) -> Result<String, String> {
    // A bare-string `paths` coerces to a single-element array — the caller
    // asked for one file, not the wrong shape — and the response teaches
    // batching so the next call can request several files at once.
    let coerced_str = args.get("paths").and_then(Value::as_str).map(String::from);
    let note_tokens = if coerced_str.is_some() {
        crate::types::estimate_tokens(batching_note().len() as u64)
    } else {
        0
    };
    let patched;
    let dispatch_args = if let Some(s) = &coerced_str {
        let mut clone = args.clone();
        clone["paths"] = Value::Array(vec![Value::String(s.clone())]);
        // The nudge appended below escapes tool_read_paths's own budget
        // enforcement — shrink the budget passed down by the note's cost so
        // a coerced read still respects the caller's declared cap.
        let budget_val = args
            .get("budget")
            .and_then(Value::as_u64)
            .unwrap_or(crate::budget::DEFAULT_BUDGET);
        clone["budget"] = Value::from(budget_val.saturating_sub(note_tokens));
        patched = clone;
        &patched
    } else {
        args
    };

    let result = tool_read_paths(dispatch_args, cache, session, note_tokens);
    if coerced_str.is_some() {
        result.map(|mut body| {
            body.push_str(&batching_note());
            body
        })
    } else {
        result
    }
}

/// One `paths` entry of a read, parsed once. The planner and the renderer
/// both take it.
#[derive(Debug, Clone)]
struct Request {
    /// The request as the caller wrote it.
    raw: String,
    /// The path part of `raw`, used to spell a rewritten request.
    shown: String,
    path: PathBuf,
    suffix: PathSuffix,
}

impl Request {
    /// Split `raw` into its path and suffix, and anchor a relative path under
    /// `cwd`. Absolute paths pass through (trust-absolute).
    fn parse(raw: &str, cwd: &Path) -> Result<Self, String> {
        let (shown, suffix) = crate::mcp::path_suffix::parse_path_with_suffix(raw);
        Ok(Self {
            raw: raw.to_string(),
            path: super::resolve_anchored(&shown, cwd)?,
            shown: shown.to_string_lossy().into_owned(),
            suffix,
        })
    }

    /// This request narrowed to lines `start..=end`.
    fn with_range(&self, start: u32, end: u32) -> Self {
        Self {
            raw: format!("{}#{start}-{end}", self.shown),
            shown: self.shown.clone(),
            path: self.path.clone(),
            suffix: PathSuffix::LineRange(start as usize, end as usize),
        }
    }
}

/// The arguments of one `tilth_read` call, checked once.
struct ReadCall<'a> {
    budget: u64,
    mode: &'a str,
    since: Option<SystemTime>,
    cwd: &'a Path,
    requests: Vec<Request>,
}

impl<'a> ReadCall<'a> {
    /// Check `args` and parse each path. The checks run in a fixed order, so
    /// a call with several faults always reports the same one.
    fn parse(args: &'a Value) -> Result<Self, String> {
        // Default to DEFAULT_BUDGET when the caller omits `budget`, matching
        // `apply_budget` used by the other tools — an uncapped `mode=full` or
        // multi-file batch read would otherwise exceed the host response limit.
        let budget = args
            .get("budget")
            .and_then(Value::as_u64)
            .unwrap_or(crate::budget::DEFAULT_BUDGET);

        let paths_arr = match args.get("paths") {
            Some(v) => v.as_array().ok_or(
                "paths must be an array of file paths (use single-element array for one file)",
            )?,
            None => return Err("missing required parameter: paths (array of file paths)".into()),
        };

        if paths_arr.is_empty() {
            return Err("paths must contain at least one file".into());
        }
        if paths_arr.len() > MAX_READ_PATHS {
            return Err(format!(
                "batch read limited to {MAX_READ_PATHS} files (got {})",
                paths_arr.len()
            ));
        }

        let raw_paths: Vec<&str> = paths_arr
            .iter()
            .map(|p| {
                p.as_str().ok_or_else(|| {
                    format!("paths must be an array of strings, e.g. {PATHS_SHAPE_EXAMPLE}")
                })
            })
            .collect::<Result<_, _>>()?;

        // `mode: auto|full|signature|stripped` overrides the implicit smart-view.
        let mode = args.get("mode").and_then(Value::as_str).unwrap_or("auto");
        if !matches!(mode, "auto" | "full" | "signature" | "stripped") {
            return Err(format!(
                "unknown read mode: {mode}. Valid modes: auto, full, signature, stripped. \
                \"edit\" is not a mode — mode only controls the view; every tilth_read is already \
                tagged and editable."
            ));
        }

        // if_modified_since: skip files whose mtime is <= ts (return stub).
        let since = args
            .get("if_modified_since")
            .and_then(Value::as_str)
            .and_then(crate::mcp::iso::parse_iso_utc);

        // The absolute checkout directory anchors every relative path.
        let cwd = super::require_cwd(args)?;
        let requests = raw_paths
            .into_iter()
            .map(|raw| Request::parse(raw, cwd))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            budget,
            mode,
            since,
            cwd,
            requests,
        })
    }
}

/// Render `call`. `batch` is set when the caller asked for more than one
/// path, so a batch the planner merged to one section keeps the batch
/// response shape.
fn render_read(
    call: &ReadCall,
    cache: &OutlineCache,
    session: &Session,
    note_tokens: u64,
    nexts: &[Option<plan::Continuation>],
    batch: bool,
) -> Result<Rendered, String> {
    let budget_val = call.budget;
    let budget = Some(budget_val);
    let mode_str = call.mode;
    let force_full = mode_str == "full";
    let force_signature = mode_str == "signature";
    let force_stripped = mode_str == "stripped";
    let since = call.since;
    let cwd = call.cwd;
    // Path labels print relative to cwd; file content is never rewritten.
    let _display_base = crate::format::set_display_base(cwd);

    let now = std::time::SystemTime::now();

    // Multi-file batch: per-file smart view applies, but no related-file hints
    // (those only make sense for whole-file reads of a single target).
    if batch {
        use rayon::prelude::*;

        // Per-path outcome. Workers are pure (read file, parse outline, format)
        // except for `session.record_read` (atomic + Mutex internally) and
        // `cache` access (Mutex-guarded LRU). Partitioned after the join to preserve
        // input order — `par_iter().collect()` is index-stable.
        enum PerPath {
            /// Label, body, the file it shows lines of, and the continuation
            /// request whose note ends the body.
            Content(String, String, Option<Record>, Option<String>),
            NotFound(String),
        }

        let outcomes: Vec<PerPath> = call
            .requests
            .par_iter()
            .enumerate()
            .map(|(index, Request { path, suffix, .. })| {
                let _display_base = crate::format::set_display_base(cwd);
                // Label used for the `── omitted (raise budget) ──` footer when
                // this part's rendered body does not fit the batch budget.
                let label = match suffix {
                    PathSuffix::Symbol(name) => {
                        format!("{}#{}", crate::format::display_path(path), name)
                    }
                    _ => crate::format::display_path(path),
                };
                if !path.exists() {
                    return PerPath::NotFound(crate::format::display_path(path));
                }
                if crate::read::tilthignore_denies(path) {
                    return PerPath::Content(label, crate::read::blocked_notice(path), None, None);
                }
                // A `#symbol` suffix that resolves cleanly to "symbol absent
                // from outline" is the symbol-equivalent of a missing file:
                // route it to the `── not found ──` footer with the qualified
                // `<path>#<symbol>` form. Precondition failures (unreadable
                // file, non-code file) fall through to the existing inline
                // error path so we don't misclassify them as "not found".
                if let PathSuffix::Symbol(name) = suffix {
                    if matches!(resolve_symbol(path, name, cache), SymbolLookup::Missing) {
                        return PerPath::NotFound(format!(
                            "{}#{}",
                            crate::format::display_path(path),
                            name
                        ));
                    }
                }
                session.record_read(path);
                if let Some(s_ts) = since {
                    if !crate::mcp::iso::file_changed_since(path, s_ts) {
                        return PerPath::Content(
                            label,
                            crate::mcp::iso::unchanged_stub(path, s_ts),
                            None,
                            None,
                        );
                    }
                }
                let signature = force_signature
                    || (!force_full
                        && mode_str == "auto"
                        && matches!(suffix, PathSuffix::None)
                        && should_auto_signature(path));
                let (body, spec) = if force_full && matches!(suffix, PathSuffix::None) {
                    let b =
                        crate::read::read_file(path, None, true, cache, true).unwrap_or_else(|e| {
                            format!("# {}\nerror: {}", crate::format::display_path(path), e)
                        });
                    (b, crate::read::SeenSpec::Whole)
                } else {
                    match read_single_with_suffix(path, suffix, signature, force_stripped, cache) {
                        Ok(view) => view,
                        // Keep the diagnostic inline, but never count its quoted
                        // query as numbered source from this file.
                        Err(err) => return PerPath::Content(label, err, None, None),
                    }
                };
                let next = shown_next(&spec, nexts.get(index));
                let body = with_continuation(body, next);
                // Name the file; the wrapper records the lines this part's own
                // span of the final response shows, so a follow-up tilth_write
                // can verify the tag.
                let record = should_record_edit_snapshot(
                    path,
                    suffix,
                    signature,
                    force_stripped,
                    force_full,
                )
                .then(|| (path.clone(), spec_tail(&spec)));
                PerPath::Content(label, body, record, next.map(|next| next.request.clone()))
            })
            .collect();

        let mut parts: Vec<String> = Vec::with_capacity(call.requests.len());
        let mut labels: Vec<String> = Vec::with_capacity(call.requests.len());
        let mut slots: Vec<Slot> = Vec::with_capacity(call.requests.len());
        let mut not_found: Vec<String> = Vec::new();
        for (request, outcome) in outcomes.into_iter().enumerate() {
            match outcome {
                PerPath::Content(label, s, record, next) => {
                    labels.push(label);
                    parts.push(s);
                    slots.push(Slot {
                        request,
                        record,
                        next,
                    });
                }
                PerPath::NotFound(s) => not_found.push(s),
            }
        }
        let mut footer = String::new();
        if !not_found.is_empty() {
            footer.push_str("── not found ──");
            for path in &not_found {
                let _ = write!(footer, "\n{path}");
            }
        }
        let join = |parts: &[String]| {
            let mut combined = parts.join("\n\n");
            if !footer.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(&footer);
            }
            combined
        };
        let mut combined = join(&parts);
        let whole = lay_out(
            slots
                .iter()
                .zip(&parts)
                .map(|(slot, part)| (slot, part.as_str(), part.len())),
        );
        let whole_meta = batch_meta(&slots, &parts, &whole);
        let complete = crate::mcp::iso::with_meta_header(Some(now), whole_meta.clone(), &combined);
        if crate::types::estimate_tokens(complete.len() as u64) <= budget_val {
            let shift = complete.len() - combined.len();
            return Ok(Rendered {
                parts: shift_parts(whole, shift, usize::MAX),
                text: complete,
            });
        }
        // The header of the response names at most what `whole_meta` names,
        // so its size bounds the body budget.
        let body_budget = response_body_budget(Some(now), &whole_meta, budget_val);
        let mut layout: Vec<Part> = Vec::new();
        if !parts.is_empty() {
            let framing_bytes = join(&vec![String::new(); parts.len()]).len();
            let mut available =
                body_budget.saturating_sub(crate::types::estimate_tokens(framing_bytes as u64));
            let mut rendered = parts.clone();
            let mut visible: Vec<usize> = parts.iter().map(String::len).collect();
            let mut prev_size = u64::MAX;
            loop {
                let caps = batch_part_caps(&parts, available);
                let mut candidate: Vec<String> = Vec::with_capacity(parts.len());
                let mut candidate_visible: Vec<usize> = Vec::with_capacity(parts.len());
                for (part, cap) in parts.iter().zip(caps) {
                    let clipped = crate::budget::apply_item(part, cap, budget_val);
                    candidate_visible.push(if clipped == *part {
                        part.len()
                    } else {
                        truncated_prefix_len(part, &clipped)
                    });
                    candidate.push(clipped);
                }
                let candidate_joined = join(&candidate);
                let size = crate::types::estimate_tokens(candidate_joined.len() as u64);
                if size >= prev_size {
                    break;
                }
                rendered = candidate;
                visible = candidate_visible;
                combined = candidate_joined;
                prev_size = size;
                let excess = size.saturating_sub(body_budget);
                if excess == 0 || available == 0 {
                    break;
                }
                available = available.saturating_sub(excess.max(BATCH_SHRINK_STEP_MIN));
            }
            layout = lay_out(
                slots
                    .iter()
                    .zip(&rendered)
                    .zip(&visible)
                    .map(|((slot, part), &len)| (slot, part.as_str(), len)),
            );
            if crate::types::estimate_tokens(combined.len() as u64) > body_budget {
                let footer_tokens = crate::types::estimate_tokens(footer.len() as u64);
                let sep_tokens = if footer.is_empty() {
                    0
                } else {
                    crate::types::estimate_tokens(2)
                };
                // Reserve worst-case space for the omitted-parts footer (every
                // label listed) before selecting whole parts, so the footer
                // and the not-found section both survive the shrink floor.
                let mut all_omitted = String::from("── omitted (raise budget) ──");
                for label in &labels {
                    let _ = write!(all_omitted, "\n{label}");
                }
                let omitted_reserve = crate::types::estimate_tokens(all_omitted.len() as u64)
                    + crate::types::estimate_tokens(2);
                let mut parts_budget =
                    body_budget.saturating_sub(footer_tokens + sep_tokens + omitted_reserve);
                let mut kept: Vec<&str> = Vec::new();
                let mut kept_index: Vec<usize> = Vec::new();
                let mut omitted_labels: Vec<&str> = Vec::new();
                for (index, (label, part)) in labels.iter().zip(rendered.iter()).enumerate() {
                    let sep = if kept.is_empty() {
                        0
                    } else {
                        crate::types::estimate_tokens(2)
                    };
                    let cost = crate::types::estimate_tokens(part.len() as u64) + sep;
                    if cost <= parts_budget {
                        parts_budget -= cost;
                        kept.push(part.as_str());
                        kept_index.push(index);
                    } else {
                        omitted_labels.push(label.as_str());
                    }
                }
                layout = lay_out(
                    kept_index
                        .iter()
                        .map(|&index| (&slots[index], rendered[index].as_str(), visible[index])),
                );
                let mut clipped_parts = kept.join("\n\n");
                if !omitted_labels.is_empty() {
                    if !clipped_parts.is_empty() {
                        clipped_parts.push_str("\n\n");
                    }
                    clipped_parts.push_str("── omitted (raise budget) ──");
                    for label in &omitted_labels {
                        let _ = write!(clipped_parts, "\n{label}");
                    }
                }
                combined = if footer.is_empty() {
                    clipped_parts
                } else {
                    format!("{clipped_parts}\n\n{footer}")
                };
            }
        }
        // Path lists that cannot fit collapse to counts, so the response
        // still says how many parts were omitted and how many paths were missing.
        if crate::types::estimate_tokens(combined.len() as u64) > body_budget {
            combined = batch_count_summary(parts.len(), not_found.len());
            layout.clear();
        }
        let meta = batch_meta(&slots, &parts, &layout);
        return Ok(finalize_parts(Some(now), meta, &combined, budget, layout));
    }

    let Request { path, suffix, .. } = &call.requests[0];
    let (path, suffix) = (path.clone(), suffix.clone());

    // A repo's .tilthignore hard-denies an explicit read of this path.
    if crate::read::tilthignore_denies(&path) {
        return Ok(Rendered::plain(finalize_response(
            None,
            serde_json::Map::new(),
            &crate::read::blocked_notice(&path),
            None,
        )));
    }

    // if_modified_since on a single path
    if let Some(s_ts) = since {
        if !crate::mcp::iso::file_changed_since(&path, s_ts) {
            let body = crate::mcp::iso::unchanged_stub(&path, s_ts);
            return Ok(Rendered::plain(finalize_response(
                Some(now),
                serde_json::Map::new(),
                &body,
                None,
            )));
        }
    }

    // Path-suffix grammar drives slicing; standalone `section`/`sections` were
    // removed per spec AC-5. Both `mode=signature` and `mode=stripped` are
    // whole-file shape modes — a suffix narrows to a specific range, so the
    // mode flags are dropped here in favor of the explicit slice the LLM asked for.
    if !matches!(suffix, PathSuffix::None) {
        // A missing file reports the same error and suggestions as a bare
        // read of the same path.
        if !path.exists() {
            crate::read::read_file_resolving(&path, None, false, cache, true, cwd)
                .map_err(|e| e.to_string())?;
        }
        session.record_read(&path);
        let mut meta = serde_json::Map::new();
        let (body, spec) =
            match read_single_with_suffix(&path, &suffix, force_signature, false, cache) {
                Ok(view) => view,
                Err(diagnostic) => {
                    let error =
                        finalize_parts(since.map(|_| now), meta, &diagnostic, budget, Vec::new());
                    return Err(error.text);
                }
            };
        let next = shown_next(&spec, nexts.first());
        if let Some(next) = next {
            meta.insert("next_view".into(), Value::String(next.request.clone()));
        }
        let body = with_continuation(body, next);
        let parts =
            if should_record_edit_snapshot(&path, &suffix, force_signature, false, force_full) {
                vec![whole_part(&path, &spec, body.len())]
            } else {
                Vec::new()
            };
        // Suffix-driven reads carry no view-meta — the LLM declared the slice —
        // except the exact `next_view` of a section cut at a construct.
        // Cache token still rides along when if_modified_since was supplied.
        return Ok(finalize_parts(
            since.map(|_| now),
            meta,
            &body,
            budget,
            parts,
        ));
    }

    session.record_read(&path);

    // Only genuine AUTO reads are credited with savings — where tilth transparently
    // returns an outline instead of the full file a naive `cat` would dump. An
    // explicit signature/stripped/full read asked for a specific view, so crediting
    // "saved vs the whole file" would overstate. Suffix reads already returned above.
    let auto_read = !force_signature && !force_stripped && !force_full;
    // Capture the file size up front, close to `read_file`'s own read. Statting
    // after the read+format pipeline would let an external append in that window
    // inflate the baseline and overstate savings; statting here means a concurrent
    // grow can only *understate* it, keeping the number a conservative lower bound.
    let savings_baseline = if auto_read {
        std::fs::metadata(&path).map(|m| m.len()).ok()
    } else {
        None
    };

    let auto_signature_promotion =
        !force_full && !force_stripped && mode_str == "auto" && should_auto_signature(&path);

    // `mode: signature` (explicit or auto-promoted) is an outline-style read.
    if force_signature || auto_signature_promotion {
        let response = respond_signature(&path, cache, auto_signature_promotion, budget)?;
        // Auto-promotion is a transparent outline of a large code file — the fork's
        // equivalent of returning less than the full file, so credit the savings.
        if let Some(file_byte_len) = savings_baseline {
            session.record_savings(
                crate::types::estimate_tokens(file_byte_len),
                crate::types::estimate_tokens(response.len() as u64) + note_tokens,
            );
        }
        return Ok(Rendered::plain(response));
    }

    // `mode: stripped` is comment/log-stripped; explicit only (no auto path).
    // Explicit shape request → no `next_view` hint, matching `mode=signature`.
    if force_stripped {
        return respond_stripped(&path, cache, budget).map(Rendered::plain);
    }

    // Cold-path fuzzy resolution: scope the gitignore-aware tree walk to the
    // per-call `cwd`, not the server's own process directory.
    let mut output = crate::read::read_file_resolving(&path, None, force_full, cache, true, cwd)
        .map_err(|e| e.to_string())?;
    // An outlined view emits no `[path#TAG]` and no numbered lines, so it
    // displayed nothing to anchor an edit against — recording whole-file
    // seenLines here would poison the snapshot for a later range read of the
    // same content and defeat the unseen-anchor gate. Record nothing.
    let record_whole = should_record_edit_snapshot(&path, &suffix, false, false, force_full);

    // Append related-file hint for outlined code files.
    if crate::read::would_outline(&path) {
        let related = crate::read::imports::resolve_related_files(&path);
        if !related.is_empty() {
            output.push_str("\n\n> Related: ");
            for (i, p) in related.iter().enumerate() {
                if i > 0 {
                    output.push_str(", ");
                }
                let _ = write!(output, "{}", crate::format::display_path(p));
            }
        }
    }

    // `mode=auto` on a large non-code file routes through `read_file` and
    // emits an outline (markdown headings, JSON keys). Signal that the LLM
    // got less than the full content so it can escalate to `mode=full`.
    // Keyed off the view marker in the emitted header, not `would_outline`'s
    // prediction — the never-worse outline gate (OGATE) can return full
    // content for a file that *would* outline, and labeling that body
    // `view: "outline"` would tell the LLM to re-read for content it has.
    let actually_outlined = output
        .lines()
        .next()
        .is_some_and(|l| l.ends_with("[keys]") || l.ends_with("[outline]"));
    let mut meta = serde_json::Map::new();
    if !force_full && actually_outlined {
        meta.insert("view".into(), Value::String("outline".into()));
        if let Some(total) = count_lines(&path) {
            meta.insert("original_line_count".into(), Value::from(total));
        }
        meta.insert("next_view".into(), Value::String("full".into()));
    }

    let parts = if record_whole {
        vec![whole_part(
            &path,
            &crate::read::SeenSpec::Whole,
            output.len(),
        )]
    } else {
        Vec::new()
    };
    let rendered = finalize_parts(None, meta, &output, budget, parts);
    // Credit savings vs the full file using the baseline captured before the read.
    if let Some(file_byte_len) = savings_baseline {
        session.record_savings(
            crate::types::estimate_tokens(file_byte_len),
            crate::types::estimate_tokens(rendered.text.len() as u64) + note_tokens,
        );
    }
    Ok(rendered)
}

/// Largest response a host is known to show the model in full. Claude Code
/// replaces results over about 50K characters with a `<persisted-output>`
/// preview. The smallest persisted MCP result seen locally (23 persisted
/// `tilth_read` results in benchmark/results/streams/plan/*.trajectory.jsonl)
/// is 52,438 bytes, while the largest non-persisted tilth result is 45,535
/// bytes. 40,000 sits below both, so text past it is never treated as seen.
pub(in crate::mcp) const HOST_VISIBLE_MAX: usize = 40_000;

/// Bytes kept free under [`HOST_VISIBLE_MAX`] for text added after the read:
/// the nudge tip and the batching note.
pub(in crate::mcp) const HOST_CAP_RESERVE: usize = 1_500;

/// Bytes kept free for the continuation line that ends a cut response.
const CUT_NOTE_RESERVE: usize = 600;

/// Bytes the JSON header line and the file headers of a response can use.
const HEADER_RESERVE: usize = 400;

/// Bytes kept free beside a construct that a host cut moves back to, so the
/// construct still fits one later response with its own section frame.
const CONSTRUCT_FIT_RESERVE: usize = 300;

/// Most paths one `tilth_read` call accepts.
const MAX_READ_PATHS: usize = 20;

/// Escaped bytes of the `Next:` path list in a cut note. Longer lists end in
/// `(+K more)` so the note stays inside [`CUT_NOTE_RESERVE`].
const NEXT_LIST_BUDGET: usize = 200;

/// A file a read shows lines of, and the last line its request covers.
type Record = (PathBuf, Option<u32>);

/// What one request of a batch contributes, before layout in the response.
/// `next` is the continuation request whose note ends the request's text.
struct Slot {
    request: usize,
    record: Option<Record>,
    next: Option<String>,
}

/// The byte span `start..end` of a response that one request produced.
/// `record` is set when the span shows editable numbered lines of that file.
#[derive(Clone)]
struct Part {
    request: usize,
    record: Option<Record>,
    start: usize,
    end: usize,
}

/// Response text plus the spans that attribute it to the requests behind it.
struct Rendered {
    text: String,
    parts: Vec<Part>,
}

impl Rendered {
    /// A response that shows no editable lines.
    fn plain(text: String) -> Self {
        Self {
            text,
            parts: Vec::new(),
        }
    }
}

/// The last line a view of `spec` covers, or `None` for a whole-file view.
fn spec_tail(spec: &crate::read::SeenSpec) -> Option<u32> {
    match spec {
        crate::read::SeenSpec::Whole => None,
        crate::read::SeenSpec::Ranges(ranges) => ranges.last().map(|&(_, end)| end),
    }
}

/// One part that spans a whole single-file `body`.
fn whole_part(path: &Path, spec: &crate::read::SeenSpec, len: usize) -> Part {
    Part {
        request: 0,
        record: Some((path.to_path_buf(), spec_tail(spec))),
        start: 0,
        end: len,
    }
}

/// Lay out `(slot, text, visible_len)` items joined by a blank line. A span
/// covers the first `visible_len` bytes of its text.
fn lay_out<'a>(items: impl Iterator<Item = (&'a Slot, &'a str, usize)>) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut offset = 0;
    for (slot, text, visible) in items {
        parts.push(Part {
            request: slot.request,
            record: slot.record.clone(),
            start: offset,
            end: offset + visible,
        });
        offset += text.len() + 2;
    }
    parts
}

/// Move spans right by `shift` bytes and drop what lies past `kept`, the
/// length of the text prefix that survived a cut.
fn shift_parts(parts: Vec<Part>, shift: usize, kept: usize) -> Vec<Part> {
    let mut shifted = Vec::with_capacity(parts.len());
    for part in parts {
        if part.start >= kept {
            continue;
        }
        shifted.push(Part {
            start: part.start + shift,
            end: part.end.min(kept) + shift,
            ..part
        });
    }
    shifted
}

const TRUNCATION_MARK: &str = "\n\n... truncated — raise";

/// Length of the prefix of `original` that the budget cut kept whole in
/// `result`, which `budget::apply_item` or `apply_with_info` produced from it.
/// A line the cut split in half does not count.
fn truncated_prefix_len(original: &str, result: &str) -> usize {
    let cut = result.rfind(TRUNCATION_MARK).unwrap_or(0);
    if original
        .get(cut..)
        .is_some_and(|rest| rest.starts_with('\n'))
    {
        return cut;
    }
    original
        .get(..cut)
        .and_then(|head| head.rfind('\n'))
        .unwrap_or(0)
}

/// Whether a view of `spec` shows any numbered line.
fn shows_lines(spec: &crate::read::SeenSpec) -> bool {
    !matches!(spec, crate::read::SeenSpec::Ranges(ranges) if ranges.is_empty())
}

/// The continuation of a planned section whose view of `spec` shows lines.
/// An error, a stub, or an outline shows no line, so it gets none.
fn shown_next<'a>(
    spec: &crate::read::SeenSpec,
    next: Option<&'a Option<plan::Continuation>>,
) -> Option<&'a plan::Continuation> {
    next.and_then(Option::as_ref).filter(|_| shows_lines(spec))
}

/// `body` followed by the note of its continuation, if any.
fn with_continuation(body: String, next: Option<&plan::Continuation>) -> String {
    match next {
        Some(next) => format!("{body}\n\n{}", next.note()),
        None => body,
    }
}

/// The header fields of a batch. `next_view` lists, in section order, the
/// continuation of each section whose whole text, note included, `layout`
/// shows. A clipped or omitted section adds no entry.
fn batch_meta(slots: &[Slot], parts: &[String], layout: &[Part]) -> serde_json::Map<String, Value> {
    let requests: Vec<Value> = slots
        .iter()
        .zip(parts)
        .filter(|(slot, part)| {
            layout
                .iter()
                .any(|shown| shown.request == slot.request && shown.end - shown.start == part.len())
        })
        .filter_map(|(slot, _)| slot.next.clone().map(Value::String))
        .collect();
    let mut meta = serde_json::Map::new();
    if !requests.is_empty() {
        meta.insert("next_view".into(), Value::Array(requests));
    }
    meta
}

/// Render the read, cut it to the host limit, then record as seen exactly the
/// numbered lines each file's own span of the final text shows. An error, an
/// outline, a stub, or a cut-off tail shows no line, so it marks no line seen.
/// Before it renders, the planner merges close sections of one file and
/// completes ranges that end inside a construct.
fn tool_read_paths(
    args: &Value,
    cache: &OutlineCache,
    session: &Session,
    note_tokens: u64,
) -> Result<String, String> {
    let mut call = ReadCall::parse(args).map_err(cap_error)?;
    let batch = call.requests.len() > 1;
    let budget_bytes = usize::try_from(call.budget.saturating_mul(4)).unwrap_or(usize::MAX);
    let limit = budget_bytes
        .min(HOST_VISIBLE_MAX - HOST_CAP_RESERVE)
        .saturating_sub(CUT_NOTE_RESERVE + HEADER_RESERVE);
    let planned = plan::plan(&call.requests, cache, limit);
    let mut nexts = Vec::with_capacity(planned.len());
    call.requests = planned
        .into_iter()
        .map(|item| {
            nexts.push(item.next);
            item.request
        })
        .collect();
    let rendered = render_read(&call, cache, session, note_tokens, &nexts, batch);
    let _display_base = crate::format::set_display_base(call.cwd);
    let rendered = rendered.map_err(cap_error)?;
    let shown = cap_rendered(rendered, &call, cache);
    record_shown(session, &shown);
    Ok(shown.text)
}

/// Cut an error to the host display limit by characters. An error can echo
/// the caller's path, and a cut at a line would drop the whole message.
fn cap_error(err: String) -> String {
    const MARK: &str = "… (error cut at the host display limit)";
    let ceiling = HOST_VISIBLE_MAX - HOST_CAP_RESERVE;
    if escaped_len(&err) <= ceiling {
        return err;
    }
    let limit = ceiling - escaped_len(MARK);
    let mut used = 0;
    let mut end = 0;
    for (index, ch) in err.char_indices() {
        used += escaped_len(ch.encode_utf8(&mut [0; 4]));
        if used > limit {
            break;
        }
        end = index + ch.len_utf8();
    }
    format!("{}{MARK}", &err[..end])
}

/// Record the numbered lines inside each recordable span of `shown`.
fn record_shown(session: &Session, shown: &Rendered) {
    let mut by_path: Vec<(&Path, Vec<(u32, u32)>)> = Vec::new();
    for part in &shown.parts {
        let Some((path, _)) = &part.record else {
            continue;
        };
        let Some(slice) = shown.text.get(part.start..part.end) else {
            continue;
        };
        let ranges = numbered_ranges(slice);
        if ranges.is_empty() {
            continue;
        }
        match by_path.iter_mut().find(|(p, _)| *p == path.as_path()) {
            Some((_, existing)) => existing.extend(ranges),
            None => by_path.push((path.as_path(), ranges)),
        }
    }
    for (path, ranges) in by_path {
        crate::read::record_edit_snapshot(session, path, &crate::read::SeenSpec::Ranges(ranges));
    }
}

/// Length of `text` once JSON-escaped, without the surrounding quotes. It
/// counts the escapes `serde_json` writes: two bytes for `"`, `\\`, and the
/// short control escapes, six bytes for any other control byte.
pub(in crate::mcp) fn escaped_len(text: &str) -> usize {
    let mut len = 0;
    for byte in text.bytes() {
        len += match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

/// The `Next:` call that continues a response. `paths` is a JSON array and
/// `extra` holds any further arguments, each led by `, `.
fn next_call(paths: &str, extra: &str) -> String {
    format!("Next: tilth_read(paths: {paths}{extra})")
}

/// The line number of an `N:content` row, or `None` for any other line.
fn numbered_line(line: &str) -> Option<u32> {
    let (digits, _) = line.split_once(':')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The 1-based inclusive line ranges of the `N:content` rows in `text`.
fn numbered_ranges(text: &str) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for line in text.lines() {
        let Some(n) = numbered_line(line) else {
            continue;
        };
        match ranges.last_mut() {
            Some(last) if n == last.1.saturating_add(1) => last.1 = n,
            _ => ranges.push((n, n)),
        }
    }
    ranges
}

/// `kept_end`, or the start of the line where the construct it cuts begins.
/// The cut stays when the construct began before the part's first shown line,
/// or when the construct alone would not fit a response either.
fn construct_boundary(
    text: &str,
    kept_end: usize,
    parts: &[Part],
    ctx: &CutCtx,
    limit: usize,
) -> usize {
    let Some(part) = parts
        .iter()
        .find(|part| part.start < kept_end && kept_end < part.end)
    else {
        return kept_end;
    };
    let (Some((path, _)), Some(seen)) = (&part.record, text.get(part.start..kept_end)) else {
        return kept_end;
    };
    let shown = numbered_ranges(seen);
    let (Some(&(first, _)), Some(&(_, last))) = (shown.first(), shown.last()) else {
        return kept_end;
    };
    let hidden = text.get(kept_end..part.end).unwrap_or("");
    if hidden.lines().find_map(numbered_line) != last.checked_add(1) {
        return kept_end;
    }
    let Some(view) = plan::FileView::load(path) else {
        return kept_end;
    };
    let Some((start, end)) = view.cut_at(last, ctx.cache) else {
        return kept_end;
    };
    if start <= first {
        return kept_end;
    }
    if view.size(start, end) > limit.saturating_sub(HEADER_RESERVE + CONSTRUCT_FIT_RESERVE) {
        return kept_end;
    }
    let mut offset = part.start;
    for line in seen.split_inclusive('\n') {
        if numbered_line(line) == Some(start) {
            return offset;
        }
        offset += line.len();
    }
    kept_end
}

/// The request that produced a response, for the continuation note.
struct CutCtx<'a> {
    requests: &'a [Request],
    mode: &'a str,
    cache: &'a OutlineCache,
}

/// Cut `rendered` at a line boundary so its JSON-escaped size stays within
/// the host limit. A cut inside a construct moves back to the line before the
/// construct when the construct fits a response alone. A cut response ends
/// with the exact `tilth_read` call that continues it. The returned spans
/// stop at the cut.
fn cap_rendered(rendered: Rendered, call: &ReadCall, cache: &OutlineCache) -> Rendered {
    let ceiling = HOST_VISIBLE_MAX - HOST_CAP_RESERVE;
    let Rendered { text, parts } = rendered;
    if escaped_len(&text) <= ceiling {
        return Rendered { text, parts };
    }
    let ctx = &CutCtx {
        requests: &call.requests,
        mode: call.mode,
        cache,
    };
    let limit = ceiling - CUT_NOTE_RESERVE;
    let mut kept_end = 0;
    let mut used = 0;
    for line in text.split_inclusive('\n') {
        let cost = escaped_len(line);
        if used + cost > limit {
            break;
        }
        used += cost;
        kept_end += line.len();
    }
    let kept_end = construct_boundary(&text, kept_end, &parts, ctx, limit);
    let note = cut_note(&text, kept_end, &parts, ctx, limit);
    let mut out = text[..kept_end].to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&note);
    Rendered {
        parts: shift_parts(parts, 0, kept_end),
        text: out,
    }
}

/// The continuation `path#N[-tail]` for a file read cut before line `n`.
fn continue_at(path: &Path, n: u32, tail: Option<u32>) -> String {
    let display = crate::format::display_path(path);
    match tail {
        Some(end) => format!("{display}#{n}-{end}"),
        None => format!("{display}#{n}"),
    }
}

/// At most `NEXT_LIST_BUDGET` escaped bytes of `entries` as a JSON array,
/// plus how many entries did not fit.
fn bounded_paths(entries: &[String]) -> (String, usize) {
    let mut used = 0;
    let mut taken: Vec<Value> = Vec::new();
    for entry in entries {
        let cost = escaped_len(entry) + 4;
        if !taken.is_empty() && used + cost > NEXT_LIST_BUDGET {
            break;
        }
        used += cost;
        taken.push(Value::String(entry.clone()));
    }
    let more = entries.len() - taken.len();
    (Value::Array(taken).to_string(), more)
}

/// The note for a response cut at `kept_end`. It names one continuation per
/// cut request, built from the request itself so suffixes and range ends
/// survive. A line too big for any response gets a notice instead of a
/// continuation, so the note never sends the caller in a loop.
fn cut_note(text: &str, kept_end: usize, parts: &[Part], ctx: &CutCtx, limit: usize) -> String {
    const GENERIC: &str = "... cut at the host display limit. Read a smaller section with tilth_read using a path#N-M range.";
    let fits_alone = limit.saturating_sub(HEADER_RESERVE + 300);
    let mut next: Vec<String> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let mut shown_any = false;
    let mut whole_request = false;
    for part in parts {
        if part.end <= kept_end {
            shown_any |= part.end > part.start;
            continue;
        }
        let split = kept_end.clamp(part.start, part.end);
        let seen = text.get(part.start..split).unwrap_or("");
        let hidden = text.get(split..part.end).unwrap_or("");
        let request = ctx
            .requests
            .get(part.request)
            .map_or("", |request| request.raw.as_str());
        let last_seen = numbered_ranges(seen).last().map(|&(_, end)| end);
        let mut first_hidden: Option<(u32, usize)> = None;
        for line in hidden.split_inclusive('\n') {
            if let Some(n) = numbered_line(line) {
                first_hidden = Some((n, escaped_len(line)));
                break;
            }
        }
        if let (Some((n, size)), Some((path, tail))) = (first_hidden, &part.record) {
            if size > fits_alone {
                notices.push(format!(
                    "Line {n} of {} is {size} bytes, over the host display limit, so it is not shown.",
                    crate::format::display_path(path)
                ));
                if hidden.lines().filter_map(numbered_line).any(|m| m > n) {
                    next.push(continue_at(path, n.saturating_add(1), *tail));
                }
                shown_any |= !seen.is_empty();
                continue;
            }
        }
        match (&part.record, last_seen, first_hidden) {
            (Some((path, tail)), Some(last), Some(_)) => {
                next.push(continue_at(path, last.saturating_add(1), *tail));
            }
            (_, Some(_), None) => {}
            _ => {
                // Re-send the whole request only when this response showed none of the
                // part and the part fits alone; a partly shown part that cannot fit would
                // come back as a near-copy of what the caller already has.
                let part_fits =
                    escaped_len(text.get(part.start..part.end).unwrap_or("")) <= fits_alone;
                if shown_any && seen.is_empty() && part_fits {
                    next.push(request.to_string());
                    whole_request = true;
                } else {
                    notices.push(format!(
                        "{request} does not fit the host display limit in one response."
                    ));
                }
            }
        }
        shown_any |= !seen.is_empty();
    }

    let mut note = String::from("... cut at the host display limit.");
    for notice in notices.iter().take(2) {
        note.push(' ');
        note.push_str(notice);
    }
    if next.is_empty() {
        if notices.is_empty() {
            return GENERIC.to_string();
        }
    } else {
        let (list, more) = bounded_paths(&next);
        let mode = if ctx.mode == "auto" || !whole_request {
            String::new()
        } else {
            format!(", mode: \"{}\"", ctx.mode)
        };
        let _ = write!(note, " {}", next_call(&list, &mode));
        if more > 0 {
            let _ = write!(note, " (+{more} more)");
        }
    }
    if escaped_len(&note) > CUT_NOTE_RESERVE {
        return GENERIC.to_string();
    }
    note
}

/// Resolve a single path+suffix to its read output plus the [`SeenSpec`] the
/// view displayed (for the whole-file-tag snapshot's seen-lines provenance).
/// Symbol and heading spans are resolved exactly once here and reused for the
/// spec, so no caller re-parses to recover the same span. `signature` and
/// `stripped` are whole-file shape modes honored only for `PathSuffix::None`
/// (any explicit suffix wins); they are mutually exclusive — `signature` takes
/// precedence if both happen to be set. The returned spec for a whole-file
/// signature/stripped view is `Whole`, but those views never record (see
/// [`should_record_edit_snapshot`]). A section that shows no source (a
/// missing heading or symbol, or a range that does not overlap the file)
/// returns its diagnostic separately so only a batch can include it
/// alongside successful reads.
pub(crate) fn read_single_with_suffix(
    path: &Path,
    suffix: &PathSuffix,
    signature: bool,
    stripped: bool,
    cache: &OutlineCache,
) -> Result<(String, crate::read::SeenSpec), String> {
    use crate::read::SeenSpec;
    let render_err = |e: crate::error::TilthError| {
        format!("# {}\nerror: {}", crate::format::display_path(path), e)
    };
    if let Some((s, e)) = suffix_span(path, suffix, || count_lines(path), cache) {
        let range = format!("{s}-{e}");
        return crate::read::read_ranges(path, &[range.as_str()], true)
            .map(|body| (body, SeenSpec::Ranges(vec![(s, e)])))
            .map_err(render_err);
    }
    Ok(match suffix {
        // Reuse the raw anchor's diagnostic, including nearby headings.
        PathSuffix::Heading(h) => {
            let body = crate::read::read_ranges(path, &[h.as_str()], true).map_err(render_err)?;
            (body, SeenSpec::Ranges(Vec::new()))
        }
        PathSuffix::Symbol(name) => {
            return Err(format!(
                "# {}\nerror: symbol '{}' not found in outline",
                crate::format::display_path(path),
                name
            ));
        }
        // A line suffix always names a span, so only a whole-file read is left.
        PathSuffix::None | PathSuffix::LineRange(..) | PathSuffix::FromLine(_) => {
            debug_assert!(
                !(signature && stripped),
                "signature and stripped are mutually exclusive view modes"
            );
            if signature {
                // Multi-file batch path: discard the line count; view-meta is
                // not emitted for multi-file responses.
                let body =
                    read_signature_file(path, cache).map_or_else(render_err, |(body, _)| body);
                return Ok((body, SeenSpec::Whole));
            }
            if stripped {
                let body =
                    read_stripped_file(path, cache).map_or_else(render_err, |(body, _, _)| body);
                return Ok((body, SeenSpec::Whole));
            }
            match crate::read::read_file(path, None, false, cache, true) {
                Ok(body) => (body, SeenSpec::Whole),
                Err(err) => (render_err(err), SeenSpec::Ranges(Vec::new())),
            }
        }
    })
}

/// Whether an edit-mode read of `path` with `suffix` should record a
/// whole-file-tag snapshot. Any explicit suffix renders numbered lines under
/// the tag, also when `signature` or `stripped` is set (the suffix wins, see
/// [`read_single_with_suffix`]), so it records. A whole-file read records
/// nothing for the signature and stripped views (non-editable, no tag
/// emitted) or an outlined view (no numbered lines shown — recording
/// whole-file seen-lines would poison the snapshot for a later range read and
/// defeat the unseen-anchor gate). The single predicate the three `tool_read`
/// dispatch sites share.
fn should_record_edit_snapshot(
    path: &Path,
    suffix: &PathSuffix,
    signature: bool,
    stripped: bool,
    force_full: bool,
) -> bool {
    if !matches!(suffix, PathSuffix::None) {
        return true;
    }
    if signature || stripped {
        return false;
    }
    force_full || !crate::read::would_outline(path)
}

fn find_symbol_entry(entries: &[crate::types::OutlineEntry], name: &str) -> Option<(usize, usize)> {
    crate::lang::outline::find_entry_by_name(entries, name).map(|(s, e)| (s as usize, e as usize))
}

/// Outcome of looking up `name` in `path`'s outline. Distinguishes a
/// genuine miss (file parsed cleanly, symbol absent) from precondition
/// failures (file unreadable, or not a code-with-grammar file). Lets the
/// multi-file batch route only true misses to the `── not found ──`
/// footer instead of misclassifying I/O or file-type errors as such.
enum SymbolLookup {
    Found(usize, usize),
    Missing,
    PreconditionFailed,
}

fn resolve_symbol(path: &Path, name: &str, cache: &OutlineCache) -> SymbolLookup {
    let Ok(content) = std::fs::read_to_string(path) else {
        return SymbolLookup::PreconditionFailed;
    };
    let crate::types::FileType::Code(lang) = crate::lang::detect_file_type(path) else {
        return SymbolLookup::PreconditionFailed;
    };
    // Symbol selectors use the deep semantic index; display outlines remain shallow.
    let entries = cache.parse_source(path, &content).map_or_else(
        || crate::lang::outline::get_deep_outline_entries(&content, lang),
        |parsed| {
            crate::lang::outline::deep_outline_entries(
                parsed.tree().root_node(),
                &parsed.content().lines().collect::<Vec<_>>(),
                lang,
            )
        },
    );
    match find_symbol_entry(&entries, name) {
        Some((s, e)) => SymbolLookup::Found(s, e),
        None => SymbolLookup::Missing,
    }
}

/// The 1-based line span that `suffix` names in `path`: the one resolver for
/// the planner and the renderer. `None` for a whole-file read and for a
/// heading or symbol that does not resolve. Only `#n` calls `total`, the line
/// count of `path`.
fn suffix_span(
    path: &Path,
    suffix: &PathSuffix,
    total: impl FnOnce() -> Option<u32>,
    cache: &OutlineCache,
) -> Option<(u32, u32)> {
    let cast = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    match suffix {
        PathSuffix::LineRange(start, end) => Some((cast(*start), cast(*end))),
        PathSuffix::FromLine(start) => {
            let start = cast(*start);
            Some((start, total().map_or(start, |total| total.max(start))))
        }
        PathSuffix::Heading(heading) => crate::read::resolve_heading_span(path, heading),
        PathSuffix::Symbol(name) => match resolve_symbol(path, name, cache) {
            SymbolLookup::Found(start, end) => Some((cast(start), cast(end))),
            SymbolLookup::Missing | SymbolLookup::PreconditionFailed => None,
        },
        PathSuffix::None => None,
    }
}

fn should_auto_signature(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !matches!(
        crate::lang::detect_file_type(path),
        crate::types::FileType::Code(_)
    ) {
        return false;
    }
    crate::types::estimate_tokens(meta.len()) > crate::read::TOKEN_THRESHOLD
}

/// Cheap line count for view-meta. Returns `None` when the file can't be
/// read; OS page cache makes the second read effectively free when a helper
/// already touched the file moments earlier. Byte-level newline scan avoids
/// allocating a UTF-8 `String` just to count `\n` (and tolerates non-UTF-8
/// content, which `read_to_string` would reject).
fn count_lines(path: &Path) -> Option<u32> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return Some(0);
    }
    let nl = memchr::memchr_iter(b'\n', &bytes).count();
    let total = if bytes.last() == Some(&b'\n') {
        nl
    } else {
        nl + 1
    };
    Some(u32::try_from(total).unwrap_or(u32::MAX))
}

fn batch_count_summary(omitted: usize, not_found: usize) -> String {
    let mut sections = Vec::new();
    if omitted > 0 {
        sections.push(format!("── omitted (raise budget) ──\n{omitted} parts"));
    }
    if not_found > 0 {
        sections.push(format!("── not found ──\n{not_found} paths"));
    }
    sections.join("\n\n")
}
fn batch_part_caps(parts: &[String], budget: u64) -> Vec<u64> {
    let mut needs: Vec<(usize, u64)> = parts
        .iter()
        .enumerate()
        .map(|(index, part)| (index, crate::types::estimate_tokens(part.len() as u64)))
        .collect();
    needs.sort_by_key(|&(index, cost)| (cost, index));
    let mut caps = vec![0; parts.len()];
    let mut remaining = budget;
    for (position, &(index, cost)) in needs.iter().enumerate() {
        let count = (needs.len() - position) as u64;
        if cost <= remaining / count {
            caps[index] = cost;
            remaining -= cost;
        } else {
            let share = remaining / count;
            let extra = remaining % count;
            for (offset, &(index, _)) in needs[position..].iter().enumerate() {
                caps[index] = share + u64::from((offset as u64) < extra);
            }
            break;
        }
    }
    caps
}

/// Body-token budget available for content after reserving the estimated
/// JSON header line plus `HEADER_META_PAD_TOKENS` for truncation metadata
/// that a caller may still add.
fn response_body_budget(
    now: Option<SystemTime>,
    meta: &serde_json::Map<String, Value>,
    total_budget: u64,
) -> u64 {
    let header_preview = crate::mcp::iso::with_meta_header(now, meta.clone(), "");
    let header_tokens = crate::types::estimate_tokens(header_preview.len() as u64);
    total_budget.saturating_sub(header_tokens + HEADER_META_PAD_TOKENS)
}

/// Apply budget to `body`, then prepend a single JSON header line that
/// combines the optional cache token (`now`) with any view-shape `meta`
/// fields the caller built (`view`, `original_line_count`, `next_view`,
/// `lines_stripped`, ...). If the budget actually clipped the body, the
/// truncation fields (`truncated`, `truncated_at_line`,
/// `original_line_count`) are merged into the same meta object before the
/// header is rendered so the agent only ever parses one line.
///
/// Budget accounting has two layers: this function subtracts the JSON
/// header's estimated tokens (plus a 16-token pad for the truncation
/// fields that may be added later) from the user-requested budget before
/// calling `apply_with_info`. `apply_with_info` then reserves an additional
/// 50 tokens internally for the body's own `# path (...)` header line.
/// Net: user budget covers the rendered response including both headers.
fn finalize_response(
    now: Option<SystemTime>,
    meta: serde_json::Map<String, Value>,
    body: &str,
    budget: Option<u64>,
) -> String {
    finalize_parts(now, meta, body, budget, Vec::new()).text
}

/// [`finalize_response`] for a body whose `parts` are byte spans of `body`.
/// The budget cut runs here and the host cap runs afterwards, so the host
/// cap's continuation note is never clipped by a small `budget`. The returned
/// parts sit in the coordinates of the final text and stop where the cut did.
fn finalize_parts(
    now: Option<SystemTime>,
    mut meta: serde_json::Map<String, Value>,
    body: &str,
    budget: Option<u64>,
    parts: Vec<Part>,
) -> Rendered {
    // A budget looser than the host cap never cuts first: the host cap runs
    // last with spans in hand and writes the continuation note. Cutting here
    // would keep only the header, since `budget::truncate` prefers the
    // header separator over a line boundary.
    let host_bytes = (HOST_VISIBLE_MAX - HOST_CAP_RESERVE) as u64;
    let budget = budget.filter(|tokens| tokens.saturating_mul(4) < host_bytes);
    let Some(total_budget) = budget else {
        let text = crate::mcp::iso::with_meta_header(now, meta, body);
        let shift = text.len() - body.len();
        return Rendered {
            parts: shift_parts(parts, shift, body.len()),
            text,
        };
    };

    let body_budget =
        |meta: &serde_json::Map<String, Value>| response_body_budget(now, meta, total_budget);

    let (mut body_final, info) = crate::budget::apply_with_info(body, body_budget(&meta));
    if let Some(info) = info {
        meta.insert("truncated".into(), Value::Bool(true));
        meta.insert("truncated_at_line".into(), Value::from(info.at_line));
        // Don't clobber an already-set original_line_count (the caller may have
        // set a more accurate value from a non-budgeted source).
        meta.entry("original_line_count")
            .or_insert_with(|| Value::from(info.original_line_count));
        let (final_body, final_info) = crate::budget::apply_with_info(body, body_budget(&meta));
        if let Some(info) = final_info {
            meta.insert("truncated_at_line".into(), Value::from(info.at_line));
            meta.entry("original_line_count")
                .or_insert_with(|| Value::from(info.original_line_count));
        }
        body_final = final_body;
    }
    let kept = if body_final == body {
        body.len()
    } else {
        truncated_prefix_len(body, &body_final)
    };
    let text = crate::mcp::iso::with_meta_header(now, meta, &body_final);
    let shift = text.len() - body_final.len();
    Rendered {
        parts: shift_parts(parts, shift, kept),
        text,
    }
}

/// Single-file `mode=signature` (explicit or auto-promoted). Builds the
/// view-meta object and routes through `finalize_response` so budget +
/// header accounting stay in one place.
fn respond_signature(
    path: &Path,
    cache: &OutlineCache,
    auto_promotion: bool,
    budget: Option<u64>,
) -> Result<String, String> {
    let (body, total_lines) = read_signature_file(path, cache).map_err(|e| e.to_string())?;
    let mut meta = serde_json::Map::new();
    meta.insert("view".into(), Value::String("signature".into()));
    meta.insert("original_line_count".into(), Value::from(total_lines));
    // Implicit promotion from `mode=auto` advertises the escalation path.
    // Explicit `mode=signature` doesn't — the LLM picked this view on purpose.
    if auto_promotion {
        meta.insert("next_view".into(), Value::String("full".into()));
    }
    Ok(finalize_response(None, meta, &body, budget))
}

/// Single-file `mode=stripped`. Explicit shape request, so no `next_view`
/// hint — same contract as explicit `mode=signature`.
fn respond_stripped(
    path: &Path,
    cache: &OutlineCache,
    budget: Option<u64>,
) -> Result<String, String> {
    let (body, total_lines, lines_stripped) =
        read_stripped_file(path, cache).map_err(|e| e.to_string())?;
    let mut meta = serde_json::Map::new();
    meta.insert("view".into(), Value::String("stripped".into()));
    meta.insert("original_line_count".into(), Value::from(total_lines));
    meta.insert("lines_stripped".into(), Value::from(lines_stripped));
    Ok(finalize_response(None, meta, &body, budget))
}

/// Returns `(body, total_lines)` so the dispatcher can build view-meta
/// without re-reading the file. `total_lines` is the file's raw line count
/// before any view shaping (caller exposes it as `original_line_count`).
fn read_signature_file(
    path: &Path,
    cache: &OutlineCache,
) -> Result<(String, u32), crate::error::TilthError> {
    let content = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => crate::error::TilthError::NotFound {
            path: path.to_path_buf(),
            suggestion: None,
        },
        std::io::ErrorKind::PermissionDenied => crate::error::TilthError::PermissionDenied {
            path: path.to_path_buf(),
        },
        _ => crate::error::TilthError::IoError {
            path: path.to_path_buf(),
            source: e,
        },
    })?;
    let meta = std::fs::metadata(path).map_err(|e| crate::error::TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    let line_count = content.lines().count() as u32;
    let header = crate::format::file_header(
        path,
        meta.len(),
        line_count,
        crate::types::ViewMode::Signature,
    );
    let crate::types::FileType::Code(lang) = crate::lang::detect_file_type(path) else {
        let body = crate::read::read_file(path, None, false, cache, false)?;
        return Ok((body, line_count));
    };
    let entries = cache.parse_source(path, &content).map_or_else(
        || crate::lang::outline::get_outline_entries(&content, lang),
        |parsed| parsed.outline_entries(),
    );
    let lines: Vec<&str> = content.lines().collect();
    let mut body = String::new();
    render_signature_entries(&entries, &lines, &mut body);
    if body.is_empty() {
        body = crate::edit::tag::render_numbered_slice(&content, 1);
    }
    Ok((format!("{header}\n\n{}", body.trim_end()), line_count))
}

fn render_signature_entries(
    entries: &[crate::types::OutlineEntry],
    lines: &[&str],
    out: &mut String,
) {
    for entry in entries {
        let idx = entry.start_line.saturating_sub(1) as usize;
        if let Some(line) = lines.get(idx) {
            let _ = writeln!(out, "{}:{line}", entry.start_line);
        }
        render_signature_entries(&entry.children, lines, out);
    }
}

/// `mode=stripped`: whole-file read with plain comments, debug logging, and
/// repeated blank lines removed. Doc comments and TODO/FIXME-style markers
/// are preserved. Reuses the same `strip_noise` heuristic search uses when
/// expanding match bodies. Rendered with original 1-indexed line numbers in
/// a left gutter so the agent sees both surviving content and which line
/// numbers were dropped. Hashlines are intentionally suppressed even in
/// edit mode: stripped output is non-contiguous with the file on disk and
/// cannot round-trip through `tilth_write`. Non-code files fall back to
/// the default view (same escape hatch as `read_signature_file`).
///
/// Returns `(body, total_lines, lines_stripped)` so the dispatcher can
/// build view-meta without re-counting.
fn read_stripped_file(
    path: &Path,
    cache: &OutlineCache,
) -> Result<(String, u32, u32), crate::error::TilthError> {
    let content = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => crate::error::TilthError::NotFound {
            path: path.to_path_buf(),
            suggestion: None,
        },
        std::io::ErrorKind::PermissionDenied => crate::error::TilthError::PermissionDenied {
            path: path.to_path_buf(),
        },
        _ => crate::error::TilthError::IoError {
            path: path.to_path_buf(),
            source: e,
        },
    })?;
    let meta = std::fs::metadata(path).map_err(|e| crate::error::TilthError::IoError {
        path: path.to_path_buf(),
        source: e,
    })?;
    let total_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);

    // Non-code: stripped means nothing without comment syntax. Fall through
    // to the default outline-or-full view, consistent with read_signature_file.
    if !matches!(
        crate::lang::detect_file_type(path),
        crate::types::FileType::Code(_)
    ) {
        let body = crate::read::read_file(path, None, false, cache, false)?;
        return Ok((body, total_lines, 0));
    }

    let skip_lines = crate::search::strip::strip_noise(&content, path, Some((1, total_lines)));

    let last_line = (total_lines.max(1)) as usize;
    let width = (last_line.ilog10() + 1) as usize;
    let mut body = String::with_capacity(content.len());
    let mut kept: u32 = 0;
    for (i, line) in content.lines().enumerate() {
        let line_num = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if skip_lines.contains(&line_num) {
            continue;
        }
        let _ = writeln!(body, "{line_num:>width$}  {line}");
        kept += 1;
    }
    let stripped = total_lines.saturating_sub(kept);
    let header = crate::format::file_header(
        path,
        meta.len(),
        total_lines,
        crate::types::ViewMode::Stripped,
    );
    let note = format!(
        "// stripped {stripped} of {total_lines} lines (plain comments, debug logs, blank collapse) — non-editable view"
    );
    Ok((
        format!("{header}\n{note}\n\n{}", body.trim_end()),
        total_lines,
        stripped,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::OutlineCache;
    use crate::session::Session;

    fn services() -> (Session, OutlineCache) {
        (Session::new(), OutlineCache::new())
    }

    #[test]
    fn symbol_read_resolves_doubly_nested_definition() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested.rs");
        std::fs::write(
            &path,
            "mod outer {\n    mod inner {\n        fn target() {\n            let value = 1;\n        }\n    }\n}\n",
        )
        .unwrap();

        assert_eq!(
            suffix_span(
                &path,
                &PathSuffix::Symbol("target".into()),
                || None,
                &OutlineCache::new()
            ),
            Some((3, 5)),
            "symbol lookup must reach definitions below the shallow display outline"
        );
    }

    #[test]
    fn edit_snapshot_records_every_section_and_no_whole_file_shape_view() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.rs");
        std::fs::write(&small, "fn one() {}\nfn two() {}\n").unwrap();
        let big = dir.path().join("big.rs");
        std::fs::write(
            &big,
            "let big = \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\";\n".repeat(3000),
        )
        .unwrap();
        assert!(crate::read::would_outline(&big), "fixture must outline");

        let range = PathSuffix::LineRange(1, 2);
        let symbol = PathSuffix::Symbol("two".into());
        let record = |path: &Path, suffix: &PathSuffix, signature, stripped, force_full| {
            should_record_edit_snapshot(path, suffix, signature, stripped, force_full)
        };
        // An explicit suffix prints numbered lines whatever the shape mode.
        for (path, suffix) in [(&small, &range), (&small, &symbol), (&big, &range)] {
            assert!(record(path, suffix, false, false, false), "{suffix:?}");
            assert!(
                record(path, suffix, true, false, false),
                "signature {suffix:?}"
            );
            assert!(
                record(path, suffix, false, true, false),
                "stripped {suffix:?}"
            );
        }
        // A whole-file shape view prints no editable lines.
        for path in [&small, &big] {
            assert!(!record(path, &PathSuffix::None, true, false, false));
            assert!(!record(path, &PathSuffix::None, false, true, false));
        }
        assert!(record(&small, &PathSuffix::None, false, false, false));
        assert!(
            !record(&big, &PathSuffix::None, false, false, false),
            "outline view"
        );
        assert!(
            record(&big, &PathSuffix::None, false, false, true),
            "mode=full"
        );
    }

    #[test]
    fn batch_part_caps_share_spare_budget_across_multiple_large_parts() {
        let parts = vec![
            "a".repeat(16),
            "b".repeat(80),
            "c".repeat(120),
            "d".repeat(200),
        ];
        let caps = batch_part_caps(&parts, 64);
        assert_eq!(caps, [4, 20, 20, 20]);
        assert_eq!(caps.iter().sum::<u64>(), 64);
        assert_eq!(batch_part_caps(&parts, 25), [4, 7, 7, 7]);
        // Remainder branch: an uneven split hands the leftover token to the
        // earliest-sorted parts still being shared.
        assert_eq!(batch_part_caps(&parts, 65), [4, 20, 21, 20]);
        // Below-count branch: fewer spare tokens than parts still assigns
        // one token each to the earliest-sorted parts, none to the rest.
        let big_parts = vec!["a".repeat(80), "b".repeat(120), "c".repeat(200)];
        assert_eq!(batch_part_caps(&big_parts, 2), [1, 1, 0]);
        // Unsorted input: caps track each part's original index, not input order.
        let reversed: Vec<String> = parts.iter().rev().cloned().collect();
        assert_eq!(batch_part_caps(&reversed, 64), [20, 20, 20, 4]);
    }

    #[test]
    fn batch_meta_lists_continuations_only_of_wholly_shown_sections() {
        let slot = |request: usize, next: Option<&str>| Slot {
            request,
            record: None,
            next: next.map(str::to_owned),
        };
        // Request 1 is missing, so slot indices and request indices differ.
        let slots = [
            slot(0, Some("a.rs#5-9")),
            slot(2, None),
            slot(3, Some("c.rs#7-8")),
            slot(4, Some("d.rs#2-3")),
        ];
        let parts: Vec<String> = ["aaaa", "bb", "cccccc", "dd"].map(String::from).to_vec();
        let whole = lay_out(
            slots
                .iter()
                .zip(&parts)
                .map(|(s, p)| (s, p.as_str(), p.len())),
        );
        let names = |layout: &[Part]| batch_meta(&slots, &parts, layout).get("next_view").cloned();
        assert_eq!(
            names(&whole),
            Some(serde_json::json!(["a.rs#5-9", "c.rs#7-8", "d.rs#2-3"]))
        );
        // A clipped section loses its note, so it loses its entry; an
        // omitted one has no span at all.
        let partial = lay_out(
            [
                (&slots[0], "aa", 2),
                (&slots[1], "bb", 2),
                (&slots[2], "cccccc", 6),
            ]
            .into_iter(),
        );
        assert_eq!(names(&partial), Some(serde_json::json!(["c.rs#7-8"])));
        assert_eq!(names(&[]), None);
    }

    #[test]
    fn batch_read_uses_spare_budget_before_clipping_a_large_part() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.rs");
        let large = dir.path().join("large.rs");
        std::fs::write(&small, "fn small() {}\n").unwrap();
        let mut source = String::new();
        for line in 0..120 {
            let _ = writeln!(source, "let value_{line} = {line};");
        }
        std::fs::write(&large, &source).unwrap();
        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": ["small.rs", "large.rs"],
            "mode": "full",
            "budget": 10_000,
            "cwd": dir.path().to_str().unwrap()
        });
        let full = tool_read(&args, &cache, &session).unwrap();
        let budget = crate::types::estimate_tokens(full.len() as u64);
        let budgeted = tool_read(
            &serde_json::json!({
                "paths": ["small.rs", "large.rs"],
                "mode": "full",
                "budget": budget,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(
            !budgeted.contains("... truncated"),
            "a batch that fits must return both parts without clipping: {budgeted}"
        );
        assert!(budgeted.contains("let value_119 = 119;"), "{budgeted}");
        assert!(
            budgeted.find("fn small()").unwrap() < budgeted.find("let value_119").unwrap(),
            "input order must survive parallel rendering: {budgeted}"
        );
        let under = tool_read(
            &serde_json::json!({
                "paths": ["small.rs", "large.rs"],
                "mode": "full",
                "budget": budget - 1,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(
            under.contains("... truncated") || under.contains("\"truncated\":true"),
            "one token under the exact-fit budget must truncate: {under}"
        );
    }

    #[test]
    fn batch_read_redistributes_over_budget_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.rs"), "fn small() {}\n").unwrap();
        let mut source = String::new();
        for line in 0..200 {
            let _ = writeln!(source, "let value_{line} = {line};");
        }
        // Multibyte text sits past the truncation cut, so this exercises
        // char-boundary-safe clipping of a part that gets dropped, not one
        // that survives untouched.
        source.push_str("const CAFÉ: &str = \"café\";\n");
        std::fs::write(dir.path().join("large.rs"), source).unwrap();
        let (session, cache) = services();
        for paths in [["small.rs", "large.rs"], ["large.rs", "small.rs"]] {
            let out = tool_read(
                &serde_json::json!({
                    "paths": paths,
                    "mode": "full",
                    "budget": 500,
                    "cwd": dir.path().to_str().unwrap()
                }),
                &cache,
                &session,
            )
            .unwrap();
            assert!(
                out.contains("fn small()"),
                "small part must remain complete: {out}"
            );
            assert!(
                out.contains("let value_50 = 50;"),
                "large part must receive spare budget: {out}"
            );
            assert!(
                out.contains("... truncated"),
                "over-budget part must be marked: {out}"
            );
            assert!(
                !out.contains("café"),
                "multibyte text past the cut must be dropped, not corrupted: {out}"
            );
            assert!(
                !out.contains("\"truncated\":true"),
                "aggregate must not be clipped: {out}"
            );
            let small_at = out.find("fn small()").unwrap();
            let large_at = out.find("let value_50").unwrap();
            assert_eq!(small_at < large_at, paths[0] == "small.rs");
            assert!(crate::types::estimate_tokens(out.len() as u64) <= 500);
        }
    }

    #[test]
    fn batch_read_complete_range_keeps_tag_and_edit_guard() {
        use crate::index::bloom::BloomFilterCache;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("range.rs");
        let mut source = String::new();
        for line in 1..=120 {
            let _ = writeln!(source, "let value_{line} = {line};");
        }
        std::fs::write(&path, &source).unwrap();
        std::fs::write(dir.path().join("small.rs"), "fn small() {}\n").unwrap();
        let (session, cache) = services();
        let sizing_session = Session::new();
        let mut args = serde_json::json!({
            "paths": ["small.rs", "range.rs#20-80", "absent.rs"],
            "budget": 10_000,
            "cwd": dir.path().to_str().unwrap()
        });
        let full = tool_read(&args, &cache, &sizing_session).unwrap();
        args["budget"] = Value::from(crate::types::estimate_tokens(full.len() as u64));
        let out = tool_read(&args, &cache, &session).unwrap();
        assert!(out.contains("20:let value_20 = 20;"), "{out}");
        assert!(out.contains("80:let value_80 = 80;"), "{out}");
        assert!(out.contains("── not found ──"), "{out}");
        assert!(out.contains("absent.rs"), "{out}");
        assert!(!out.contains("... truncated"), "{out}");

        let tag = crate::edit::tag::format_tag(crate::edit::tag::compute_file_hash(&source));
        assert!(out.contains(&format!("[range.rs#{tag}]")));
        let bloom = Arc::new(BloomFilterCache::new());
        let write = |line| {
            crate::mcp::tools::tool_write(
                &serde_json::json!({
                    "edits": [{"path": path.to_str().unwrap(), "tag": tag, "ops": [{"op": "replace", "start": line, "end": line, "content": "changed"}]}],
                    "cwd": dir.path().to_str().unwrap()
                }),
                &session,
                &bloom,
                &cache,
            )
        };
        assert!(write(2).unwrap_err().contains("never displayed"));
        assert!(write(20).unwrap().contains("applied"));
    }

    #[test]
    fn batch_read_over_budget_reserves_missing_footer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("small.rs"), "fn small() {}\n").unwrap();
        let mut source = String::new();
        for line in 0..300 {
            let _ = writeln!(source, "let value_{line} = {line};");
        }
        std::fs::write(dir.path().join("large.rs"), source).unwrap();
        let (session, cache) = services();
        let out = tool_read(
            &serde_json::json!({
                "paths": ["small.rs", "large.rs", "absent.rs"],
                "mode": "full",
                "budget": 500,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(out.contains("fn small() {}"), "{out}");
        assert!(out.contains("... truncated"), "{out}");
        assert!(out.contains("── not found ──"), "{out}");
        assert!(out.contains("absent.rs"), "{out}");
        assert!(
            !out.contains("\"truncated\":true"),
            "aggregate must not clip the footer: {out}"
        );
        assert!(crate::types::estimate_tokens(out.len() as u64) <= 500);
    }

    #[test]
    fn batch_read_shrink_floor_keeps_not_found_footer() {
        let dir = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        let mut names = Vec::new();
        for file_index in 0..6 {
            let mut source = String::new();
            for line in 0..400 {
                let _ = writeln!(source, "let value_{file_index}_{line} = {line};");
            }
            let name = format!("large_{file_index}.rs");
            std::fs::write(dir.path().join(&name), source).unwrap();
            names.push(name);
        }
        names.push("absent.rs".to_string());
        let path_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let out = tool_read(
            &serde_json::json!({
                "paths": path_refs,
                "mode": "full",
                "budget": 90,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(out.contains("── not found ──"), "{out}");
        assert!(out.contains("absent.rs"), "{out}");
        for name in &names[..6] {
            assert!(
                out.contains(name.as_str()),
                "missing {name} as a part header or omitted-section entry: {out}"
            );
        }
        assert!(
            !out.contains("\"truncated\":true"),
            "aggregate must not clip the footer at the shrink floor: {out}"
        );
        assert!(crate::types::estimate_tokens(out.len() as u64) <= 120);
    }

    #[test]
    fn batch_read_counts_sections_when_path_lists_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        let mut names = Vec::new();
        for file_index in 0..6 {
            let mut source = String::new();
            for line in 0..400 {
                let _ = writeln!(source, "let value_{file_index}_{line} = {line};");
            }
            let name = format!("large_{file_index}.rs");
            std::fs::write(dir.path().join(&name), source).unwrap();
            names.push(name);
        }
        for missing_index in 0..6 {
            names.push(format!("absent_{missing_index}.rs"));
        }
        let path_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let out = tool_read(
            &serde_json::json!({
                "paths": path_refs,
                "mode": "full",
                "budget": 70,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(
            out.contains("── omitted (raise budget) ──\n6 parts"),
            "{out}"
        );
        assert!(out.contains("── not found ──\n6 paths"), "{out}");
        assert!(
            !out.contains("\"truncated\":true"),
            "aggregate must not clip the count summary: {out}"
        );
        assert!(crate::types::estimate_tokens(out.len() as u64) <= 70);
    }

    #[test]
    fn batch_read_second_shrink_pass_still_fits_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        for (name, lines) in [("a.rs", 150), ("b.rs", 250), ("c.rs", 350)] {
            let mut source = String::new();
            for line in 0..lines {
                let _ = writeln!(source, "let value_{name}_{line} = {line};");
            }
            std::fs::write(dir.path().join(name), source).unwrap();
        }
        let out = tool_read(
            &serde_json::json!({
                "paths": ["a.rs", "b.rs", "c.rs"],
                "mode": "full",
                "budget": 300,
                "cwd": dir.path().to_str().unwrap()
            }),
            &cache,
            &session,
        )
        .unwrap();
        assert!(
            !out.contains("\"truncated\":true"),
            "second shrink pass must still fit the budget: {out}"
        );
        assert!(crate::types::estimate_tokens(out.len() as u64) <= 300);
    }

    #[test]
    fn batch_read_tiny_budgets_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.rs"), "fn one() {}\n").unwrap();
        std::fs::write(dir.path().join("two.rs"), "fn two() {}\n").unwrap();
        let (session, cache) = services();
        for budget in [0, 1, 2, 16] {
            let out = tool_read(
                &serde_json::json!({
                    "paths": ["one.rs", "two.rs"],
                    "budget": budget,
                    "cwd": dir.path().to_str().unwrap()
                }),
                &cache,
                &session,
            )
            .unwrap();
            assert_ne!(out, "");
            let header_line = out.lines().next().unwrap();
            let header: Value = serde_json::from_str(header_line)
                .unwrap_or_else(|e| panic!("header line must be JSON: {header_line}: {e}"));
            let truncated = header
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            for name in ["one.rs", "two.rs"] {
                assert!(
                    out.contains(name) || truncated,
                    "budget {budget}: {name} must be represented or truncation flagged: {out}"
                );
            }
        }
    }

    #[test]
    fn read_relative_path_anchors_under_cwd() {
        // A relative path + cwd reads from <cwd>/<path>, not <server-cwd>/<path>.
        // Prevents worktree agents from silently reading the wrong checkout.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("hello.rs"), "fn hello() {}").unwrap();

        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": ["hello.rs"],
            "mode": "full",
            "cwd": root.to_str().unwrap()
        });
        let result = tool_read(&args, &cache, &session).unwrap();
        assert!(
            result.contains("fn hello()"),
            "expected file content via cwd-anchored path, got: {result}"
        );
    }

    #[test]
    fn read_absolute_path_ignores_cwd() {
        // Absolute paths are used as-is even when cwd points elsewhere.
        let tmp = tempfile::tempdir().unwrap();
        let abs_file = tmp.path().join("abs.rs");
        std::fs::write(&abs_file, "fn abs() {}").unwrap();

        let unrelated = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full",
            "cwd": unrelated.path().to_str().unwrap()
        });
        let result = tool_read(&args, &cache, &session).unwrap();
        assert!(
            result.contains("fn abs()"),
            "absolute path must resolve independently of cwd, got: {result}"
        );
    }

    #[test]
    fn read_absolute_path_outside_cwd_succeeds() {
        // Trust-absolute posture: an absolute path OUTSIDE cwd (e.g. a linked
        // worktree) is honored, not refused. cwd is still required as the anchor.
        let checkout = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let abs_file = elsewhere.path().join("check.rs");
        std::fs::write(&abs_file, "fn check() {}").unwrap();

        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": [abs_file.to_str().unwrap()],
            "mode": "full",
            "cwd": checkout.path().to_str().unwrap()
        });
        let result = tool_read(&args, &cache, &session).unwrap();
        assert!(
            result.contains("fn check()"),
            "absolute path outside cwd must read (trust-absolute), got: {result}"
        );
    }

    #[test]
    fn read_missing_cwd_refused_with_teaching_error() {
        // A read without cwd is refused before any path resolution — the server
        // cannot see the caller's shell cwd, so it must be told the checkout dir.
        let (session, cache) = services();
        let args = serde_json::json!({ "paths": ["src/foo.rs"], "mode": "full" });
        let err = tool_read(&args, &cache, &session).unwrap_err();
        assert!(
            err.contains("cwd") && err.contains("absolute checkout directory"),
            "missing cwd must refuse with the teaching error: {err}"
        );
    }

    #[test]
    fn read_relative_dotdot_path_refused() {
        // A relative `..` path must not climb out of cwd.
        let tmp = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": ["../escape.rs"],
            "mode": "full",
            "cwd": tmp.path().to_str().unwrap()
        });
        let err = tool_read(&args, &cache, &session).unwrap_err();
        assert!(
            err.contains("escapes") && err.contains(".."),
            "relative `..` path must be refused: {err}"
        );
    }

    /// A large non-code file reads as an OUTLINE in `mode:auto` — no
    /// `[path#TAG]` and no numbered `N:content` rows are displayed. Recording
    /// whole-file seenLines here poisons the snapshot so a later range read of
    /// the same content inherits an all-lines seen set, defeating the
    /// unseen-anchor gate. The outline read must record nothing.
    #[test]
    fn single_path_auto_outline_read_grants_no_whole_file_seen_lines() {
        use crate::index::bloom::BloomFilterCache;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("big.md");
        let mut content = String::new();
        // Few headings, large plain-text bodies: the markdown outline (headings
        // only) is a small fraction of the full-file token cost, so OGATE does
        // not fire and the read genuinely returns an outline (not full content).
        for i in 1..=40 {
            let _ = writeln!(content, "# Section {i}");
            for j in 0..60 {
                let _ = writeln!(
                    content,
                    "Body paragraph line {j} of section {i} with padding text to bloat bytes."
                );
            }
        }
        std::fs::write(&p, &content).unwrap();
        assert!(
            crate::read::would_outline(&p),
            "fixture must be large enough to outline"
        );

        let (session, cache) = services();
        let cwd = root.to_str().unwrap();

        // Edit-mode auto read → outline (the path under test).
        tool_read(
            &serde_json::json!({"paths": [p.to_str().unwrap()], "cwd": cwd}),
            &cache,
            &session,
        )
        .expect("edit-mode auto read");

        // Range read of the same content records only lines 1-3.
        let range = format!("{}#1-3", p.to_str().unwrap());
        tool_read(
            &serde_json::json!({"paths": [range], "cwd": cwd}),
            &cache,
            &session,
        )
        .expect("edit-mode range read");

        // An edit anchored on line 50 (never displayed) must be rejected.
        let tag = crate::edit::tag::format_tag(crate::edit::tag::compute_file_hash(&content));
        let edits = serde_json::json!([{ "path": p.to_str().unwrap(), "tag": tag, "ops": [{ "op": "replace", "start": 50, "end": 50, "content": "# edited line 50" }] }]);
        let bloom = Arc::new(BloomFilterCache::new());
        let out = crate::mcp::tools::tool_write(
            &serde_json::json!({"edits": edits, "cwd": cwd}),
            &session,
            &bloom,
            &cache,
        )
        .expect_err("sole rejected section → isError");
        assert!(
            out.contains("never displayed"),
            "outline read must not grant whole-file seenLines; line-50 edit must be rejected, got:\n{out}"
        );
        assert!(
            !out.contains("applied"),
            "edit on an unseen line must not apply, got:\n{out}"
        );
    }

    /// A missing heading must neither extend nor discard an earlier section read.
    #[test]
    fn heading_read_gates_edit_to_displayed_section() {
        use crate::index::bloom::BloomFilterCache;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let p = root.join("doc.md");
        let content = "# Section A\nalpha\nmore a\n\n# Section B\nbeta\nmore b\n";
        std::fs::write(&p, content).unwrap();
        let (session, cache) = services();
        let cwd = root.to_str().unwrap();

        // Heading read displays only Section A (lines 1-4).
        let out = read_paths(&session, &cache, root, &["doc.md## Section A"]);
        let tag = crate::edit::tag::format_tag(crate::edit::tag::compute_file_hash(content));
        assert!(out.contains(&format!("[doc.md#{tag}]")), "{out}");
        assert!(out.contains("2:alpha"), "{out}");
        assert!(!out.contains("6:beta"), "{out}");
        assert_eq!(session.take_unsaved_seen().len(), 1);

        let err = tool_read(
            &serde_json::json!({"paths": ["doc.md## Missing"], "cwd": cwd}),
            &cache,
            &session,
        )
        .expect_err("a single missing heading must signal isError");
        assert!(err.contains("# Missing"), "{err}");
        assert!(err.contains("heading not found in file"), "{err}");
        assert!(err.contains("Closest matches:"), "{err}");
        assert!(
            err.contains("# Section A") && err.contains("# Section B"),
            "{err}"
        );
        assert_eq!(session.take_unsaved_seen(), []);
        assert_eq!(seen(&session, &p, 8), [1, 2, 3, 4]);
        let bloom = Arc::new(BloomFilterCache::new());

        // Edit on line 6 (inside Section B, never displayed) is rejected.
        let reject = serde_json::json!([{ "path": p.to_str().unwrap(), "tag": tag, "ops": [{ "op": "replace", "start": 6, "end": 6, "content": "BETA" }] }]);
        let out = crate::mcp::tools::tool_write(
            &serde_json::json!({"edits": reject, "cwd": cwd}),
            &session,
            &bloom,
            &cache,
        )
        .expect_err("sole rejected section → isError");
        assert!(
            out.contains("never displayed"),
            "heading read must not grant whole-file seenLines; a Section-B edit must be rejected, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            content,
            "rejected edit must not touch the file"
        );

        // Edit on line 2 (inside the displayed Section A) applies.
        let ok = serde_json::json!([{ "path": p.to_str().unwrap(), "tag": tag, "ops": [{ "op": "replace", "start": 2, "end": 2, "content": "ALPHA" }] }]);
        let out = crate::mcp::tools::tool_write(
            &serde_json::json!({"edits": ok, "cwd": cwd}),
            &session,
            &bloom,
            &cache,
        )
        .expect("write call");
        assert!(
            out.contains("applied"),
            "in-section edit must apply, got:\n{out}"
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "# Section A\nALPHA\nmore a\n\n# Section B\nbeta\nmore b\n"
        );
    }

    #[test]
    fn mixed_heading_batch_records_only_the_matching_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(&path, "# Section A\nalpha\n# Section B\nbeta\n").unwrap();
        let (session, cache) = services();

        // A diagnostic can echo a line that looks like numbered source.
        let out = read_paths(
            &session,
            &cache,
            dir.path(),
            &["doc.md## Section A", "doc.md## Missing\n4:beta"],
        );
        assert!(out.contains("2:alpha"), "{out}");
        assert!(out.contains("heading not found in file"), "{out}");
        assert!(out.contains("Closest matches:"), "{out}");
        assert_eq!(seen(&session, &path, 5), [1, 2]);
    }

    /// A single-path section read that shows no source signals isError,
    /// records no lines, and leaves the unseen-line edit gate closed.
    #[test]
    fn failed_single_section_reads_signal_is_error() {
        use crate::index::bloom::BloomFilterCache;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cwd = root.to_str().unwrap();
        let a = root.join("a.rs");
        let content = numbered_source(30);
        std::fs::write(&a, &content).unwrap();
        let (session, cache) = services();

        read_paths(&session, &cache, root, &["a.rs#1-5"]);
        assert_eq!(session.take_unsaved_seen().len(), 1);

        let cases = [
            ("a.rs#no_such_symbol", "symbol 'no_such_symbol' not found"),
            ("a.rs#900-950", "range out of bounds (file has 30 lines)"),
            ("a.rs#31-35", "range out of bounds (file has 30 lines)"),
            ("a.rs#31", "range out of bounds (file has 30 lines)"),
            ("nope.rs#10-20", "not found"),
            ("nope.md## Heading", "not found"),
        ];
        for (path, want) in cases {
            let err = tool_read(
                &serde_json::json!({"paths": [path], "cwd": cwd}),
                &cache,
                &session,
            )
            .expect_err(path);
            assert!(err.contains(want), "{path}: {err}");
            assert_eq!(session.take_unsaved_seen(), [], "{path}");
        }
        assert_eq!(seen(&session, &a, 30), (1..=5).collect::<Vec<_>>());

        // A range that overlaps the file and runs past its end still shows
        // the lines that exist.
        let tail = read_paths(&session, &cache, root, &["a.rs#28-50"]);
        assert!(tail.contains("value_30 ="), "{tail}");
        assert_eq!(seen(&session, &a, 30), [1, 2, 3, 4, 5, 28, 29, 30]);

        let tag = crate::edit::tag::format_tag(crate::edit::tag::compute_file_hash(&content));
        let edit = serde_json::json!([{ "path": "a.rs", "tag": tag, "ops": [{ "op": "replace", "start": 20, "end": 20, "content": "let x = 1;" }] }]);
        let out = crate::mcp::tools::tool_write(
            &serde_json::json!({"edits": edit, "cwd": cwd}),
            &session,
            &Arc::new(BloomFilterCache::new()),
            &cache,
        )
        .expect_err("line 20 was never displayed");
        assert!(out.contains("never displayed"), "{out}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), content);
    }

    /// A not-found error for an oversize path stays under the host display
    /// limit, with or without a section selector.
    #[test]
    fn oversize_missing_path_error_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let (session, cache) = services();
        let long = "a".repeat(60_000);
        for path in [format!("{long}.rs"), format!("{long}.rs#1-2")] {
            let err = tool_read(
                &serde_json::json!({"paths": [path], "cwd": dir.path()}),
                &cache,
                &session,
            )
            .expect_err("missing path");
            let head = &err[..err.len().min(200)];
            assert!(
                escaped_len(&err) <= HOST_VISIBLE_MAX,
                "{} bytes: {head}",
                err.len()
            );
            // The message itself survives the cut, not only a cut note.
            assert!(err.contains(&long[..1000]), "{head}");
            assert!(err.ends_with("(error cut at the host display limit)"));
        }
    }

    /// An argument error that echoes an oversized input stays within the
    /// host display limit, like every other read error.
    #[test]
    fn oversize_argument_errors_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let (session, cache) = services();
        let long = "a".repeat(60_000);
        let calls = [
            serde_json::json!({"paths": ["a.rs"], "cwd": cwd, "mode": long}),
            serde_json::json!({"paths": ["a.rs"], "cwd": long}),
            serde_json::json!({"paths": [format!("../{long}.rs")], "cwd": cwd}),
        ];
        for args in calls {
            let err = tool_read(&args, &cache, &session).expect_err("bad argument");
            let head = &err[..err.len().min(200)];
            assert!(
                escaped_len(&err) <= HOST_VISIBLE_MAX,
                "{} bytes: {head}",
                err.len()
            );
            assert!(err.contains(&long[..1000]), "{head}");
            assert!(err.ends_with("(error cut at the host display limit)"));
        }
    }

    /// A mistyped file name keeps its suggestion when a section selector
    /// follows it.
    #[test]
    fn mistyped_name_with_section_keeps_the_suggestion() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join("README.md"), "# Title\nbody\n").unwrap();
        let (session, cache) = services();
        let read_err = |path: &str| {
            tool_read(
                &serde_json::json!({"paths": [path], "cwd": cwd}),
                &cache,
                &session,
            )
            .expect_err(path)
        };

        let bare = read_err("READMEE.md");
        assert!(bare.contains("README.md"), "{bare}");
        for path in ["READMEE.md#1-5", "READMEE.md## Title", "READMEE.md#intro"] {
            assert_eq!(read_err(path), bare, "{path}");
        }
    }

    /// A batch keeps its contract: failing sections stay inline or in the
    /// not-found footer, and the call succeeds.
    #[test]
    fn batch_with_failing_sections_stays_a_success() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.rs");
        std::fs::write(&a, numbered_source(30)).unwrap();
        let (session, cache) = services();

        let out = read_paths(
            &session,
            &cache,
            dir.path(),
            &["a.rs#1-3", "a.rs#900-950", "a.rs#nope", "nope.rs#1-2"],
        );
        assert!(out.contains("value_3 ="), "{out}");
        assert!(out.contains("range out of bounds"), "{out}");
        assert!(out.contains("── not found ──"), "{out}");
        assert!(
            out.contains("a.rs#nope") && out.contains("nope.rs"),
            "{out}"
        );
        assert_eq!(seen(&session, &a, 30), [1, 2, 3]);
    }

    /// Same defect on the multi-path branch: an outlined file in a batch read
    /// must not record whole-file seenLines either.
    #[test]
    fn multi_path_auto_outline_read_grants_no_whole_file_seen_lines() {
        use crate::index::bloom::BloomFilterCache;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let big = root.join("big.md");
        let small = root.join("small.md");
        let mut content = String::new();
        for i in 1..=2000 {
            let _ = writeln!(
                content,
                "# Section {i} with enough padding text to bloat bytes"
            );
        }
        std::fs::write(&big, &content).unwrap();
        std::fs::write(&small, "# small\n").unwrap();
        assert!(crate::read::would_outline(&big), "fixture must outline");

        let (session, cache) = services();
        let cwd = root.to_str().unwrap();

        // Multi-path edit-mode auto read → big.md outlines.
        tool_read(
            &serde_json::json!({"paths": [big.to_str().unwrap(), small.to_str().unwrap()], "cwd": cwd}),
            &cache,
            &session,
        )
        .expect("edit-mode multi read");

        let range = format!("{}#1-3", big.to_str().unwrap());
        tool_read(
            &serde_json::json!({"paths": [range], "cwd": cwd}),
            &cache,
            &session,
        )
        .expect("edit-mode range read");

        let tag = crate::edit::tag::format_tag(crate::edit::tag::compute_file_hash(&content));
        let edits = serde_json::json!([{ "path": big.to_str().unwrap(), "tag": tag, "ops": [{ "op": "replace", "start": 50, "end": 50, "content": "# edited line 50" }] }]);
        let bloom = Arc::new(BloomFilterCache::new());
        let out = crate::mcp::tools::tool_write(
            &serde_json::json!({"edits": edits, "cwd": cwd}),
            &session,
            &bloom,
            &cache,
        )
        .expect_err("sole rejected section → isError");
        assert!(
            out.contains("never displayed"),
            "multi-path outline read must not grant whole-file seenLines, got:\n{out}"
        );
    }

    // -- savings recording tests ------------------------------------------

    /// A large file with large function bodies read in auto mode (outline) must record
    /// saved > 0 and baseline > 0 on the session.
    #[test]
    fn tool_read_large_file_records_positive_savings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        // Build a file large enough to exceed TOKEN_THRESHOLD (6 000 tokens ≈ 24 KB)
        // with functions that have substantial bodies so the outline compresses well.
        let mut src = String::from("// header\n");
        for i in 0..200 {
            let _ = writeln!(src, "fn func_{i}() {{");
            // 20 lines of body per function so outline is much smaller than full content
            for j in 0..20 {
                let _ = writeln!(src, "    let v_{i}_{j}: u64 = {j} * {i} + 42;");
            }
            src.push_str("}\n");
        }
        std::fs::write(&path, &src).unwrap();
        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_size > 24_000,
            "test file must be large enough to trigger outline: {file_size} bytes"
        );
        let cache = OutlineCache::new();
        let session = Session::new();
        let args = serde_json::json!({ "paths": [path.to_str().unwrap()], "cwd": dir.path().to_str().unwrap() });

        tool_read(&args, &cache, &session).expect("large file read");

        let (baseline, saved) = session.savings();
        assert!(
            baseline > 0,
            "baseline must be > 0 for a non-empty file: baseline={baseline}"
        );
        assert!(
            saved > 0,
            "large outlined file must record positive savings: saved={saved}, baseline={baseline}"
        );
    }

    /// A small file read in auto mode (full content) must record baseline > 0
    /// but saved == 0 (no reduction applied).
    #[test]
    fn tool_read_small_file_records_zero_savings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.rs");
        std::fs::write(&path, "fn small() {}\n").unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let args = serde_json::json!({ "paths": [path.to_str().unwrap()], "cwd": dir.path().to_str().unwrap() });

        tool_read(&args, &cache, &session).expect("small file read");

        let (baseline, saved) = session.savings();
        assert!(baseline > 0, "baseline must be > 0 for a non-empty file");
        assert_eq!(
            saved, 0,
            "small file returned in full must record zero savings"
        );
    }

    /// A single-section read requested an explicit range — the naive baseline is
    /// that range, not the whole file — so it must NOT record a (bogus) full-file
    /// saving. Guards against over-counting explicit sub-view reads.
    #[test]
    fn tool_read_section_records_no_savings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sectioned.rs");
        // Large file: a full-file baseline would book a big (bogus) "saving".
        let mut src = String::new();
        for i in 0..500 {
            let _ = writeln!(src, "fn f_{i}() {{ let v = {i}; }}");
        }
        std::fs::write(&path, &src).unwrap();
        let cache = OutlineCache::new();
        let session = Session::new();
        let args = serde_json::json!({ "paths": [format!("{}#1-5", path.display())], "cwd": dir.path().to_str().unwrap() });

        tool_read(&args, &cache, &session).expect("section read");

        let (baseline, saved) = session.savings();
        assert_eq!(
            baseline, 0,
            "section reads must not record a full-file baseline"
        );
        assert_eq!(saved, 0, "section reads must not record savings");
    }

    /// A non-array, non-string `paths` (number, bool, object) is a type
    /// error, not a missing parameter — the bare-string coercion only
    /// applies to strings, so every other wrong shape must still be
    /// reported as wrong-type, never misdiagnosed as absent.
    #[test]
    fn tool_read_paths_wrong_type_reports_type_error() {
        let (session, cache) = services();
        let args = serde_json::json!({ "paths": 42, "cwd": "/" });
        let err =
            tool_read(&args, &cache, &session).expect_err("wrong-type paths must be rejected");
        assert!(
            err.contains("paths must be an array of file paths"),
            "error must name the type mismatch: {err}"
        );
        assert!(
            !err.contains("missing required parameter"),
            "wrong-type paths must not be misreported as missing: {err}"
        );
    }

    /// A coerced bare-string read appends a batching nudge after
    /// `tool_read_paths` returns — the caller's declared `budget` must still
    /// cap the combined body, not just the pre-nudge response. The absolute
    /// `<= budget` check alone can never reliably catch a regression:
    /// `truncate` flat-reserves 50 header tokens, so for a short tempdir path
    /// there is more than the note's 25 tokens of slack under the cap and the
    /// unfixed code passes too. It is kept as a cheap guard and paired with an
    /// exact statement of the contract — a coerced read at `budget` must equal
    /// the array-shaped read at `budget - note_tokens`, with the note appended.
    ///
    /// Equality is deliberate. Token-count comparisons between the two reads
    /// are knife edges in both directions: the shrink reserves 25 tokens
    /// (100 bytes) for a 99-byte note, so a 1-byte margin is all that separates
    /// them and truncation's line-boundary rounding swamps it. Byte equality
    /// has no margin to lose, and it fails pre-fix on every platform because
    /// the unfixed code truncates against the full `budget`.
    #[test]
    fn tool_read_coerced_paths_respects_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.rs");
        let mut src = String::new();
        for i in 0..500 {
            let _ = writeln!(src, "let v{i} = {i};");
        }
        std::fs::write(&path, &src).unwrap();
        let budget = 200u64;

        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": path.to_str().unwrap(),
            "mode": "full",
            "budget": budget,
            "cwd": dir.path().to_str().unwrap()
        });
        let out = tool_read(&args, &cache, &session).expect("coerced read must succeed");
        let out_tokens = crate::types::estimate_tokens(out.len() as u64);

        assert!(
            out_tokens <= budget,
            "coerced read + nudge must respect the caller's declared budget ({budget}): got {out_tokens} tokens",
        );

        // The note's cost must come out of the caller's budget, so the coerced
        // read is exactly the array read budgeted `note_tokens` lower, plus the
        // note. Unfixed, the body is truncated against the full `budget` and is
        // strictly longer — this fails regardless of tempdir path length.
        let note = batching_note();
        let note_tokens = crate::types::estimate_tokens(note.len() as u64);
        let (session_arr, cache_arr) = services();
        let array_args = serde_json::json!({
            "paths": [path.to_str().unwrap()],
            "mode": "full",
            "budget": budget - note_tokens,
            "cwd": dir.path().to_str().unwrap()
        });
        let array_out =
            tool_read(&array_args, &cache_arr, &session_arr).expect("array read must succeed");

        assert_eq!(
            out,
            format!("{array_out}{note}"),
            "coerced read must be the array read at budget-minus-note plus the note",
        );
    }

    /// A coerced bare-string auto read on a large file (outline path) must
    /// book savings against what the caller actually receives (response +
    /// batching note), not the pre-note body — else the note's tokens are
    /// booked as savings never delivered (PR #149 affinage review).
    #[test]
    fn tool_read_coerced_paths_savings_excludes_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rs");
        // Build a file large enough to exceed TOKEN_THRESHOLD (6 000 tokens
        // ≈ 24 KB) so the outline compresses well below the file size and
        // genuine (non-saturated) savings are booked.
        let mut src = String::from("// header\n");
        for i in 0..200 {
            let _ = writeln!(src, "fn func_{i}() {{");
            for j in 0..20 {
                let _ = writeln!(src, "    let v_{i}_{j}: u64 = {j} * {i} + 42;");
            }
            src.push_str("}\n");
        }
        std::fs::write(&path, &src).unwrap();
        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_size > 24_000,
            "test file must be large enough to trigger outline: {file_size} bytes"
        );

        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": path.to_str().unwrap(),
            "cwd": dir.path().to_str().unwrap()
        });

        let out = tool_read(&args, &cache, &session).expect("coerced read must succeed");
        let (baseline, saved) = session.savings();

        let baseline_tokens = crate::types::estimate_tokens(file_size);
        assert_eq!(baseline, baseline_tokens);

        // What the caller actually received includes the batching note.
        let note_len = batching_note().len() as u64;
        let response_len = out.len() as u64 - note_len;
        let expected_returned =
            crate::types::estimate_tokens(response_len) + crate::types::estimate_tokens(note_len);
        let expected_saved = baseline_tokens.saturating_sub(expected_returned);
        assert_eq!(
            saved, expected_saved,
            "booked savings must account for the batching note actually delivered to the caller"
        );
    }

    /// The general auto-read path (non-code file over `TOKEN_THRESHOLD`, e.g.
    /// markdown/JSON/YAML) must also book savings against what the caller
    /// actually receives (response + batching note) — this path
    /// (read.rs:404) is a separate `record_savings` call site from the
    /// signature/auto-promotion path above and was missed by the fix that
    /// covered only code files.
    #[test]
    fn tool_read_coerced_paths_savings_excludes_note_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.md");
        let mut src = String::from("# Top\n\n## Headline Marker\n\nBody preview line one.\n");
        src.push_str(&"filler line repeated for size.\n".repeat(2_000));
        std::fs::write(&path, &src).unwrap();
        let file_size = std::fs::metadata(&path).unwrap().len();

        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": path.to_str().unwrap(),
            "cwd": dir.path().to_str().unwrap()
        });

        let out = tool_read(&args, &cache, &session).expect("coerced read must succeed");
        assert!(out.contains("[outline]"), "expected outline path: {out}");
        let (baseline, saved) = session.savings();

        let baseline_tokens = crate::types::estimate_tokens(file_size);
        assert_eq!(baseline, baseline_tokens);

        let note_len = batching_note().len() as u64;
        let response_len = out.len() as u64 - note_len;
        let expected_returned =
            crate::types::estimate_tokens(response_len) + crate::types::estimate_tokens(note_len);
        let expected_saved = baseline_tokens.saturating_sub(expected_returned);
        assert_eq!(
            saved, expected_saved,
            "booked savings must account for the batching note actually delivered to the caller"
        );
    }

    fn numbered_source(lines: usize) -> String {
        let mut out = String::new();
        for i in 1..=lines {
            let _ = writeln!(out, "let value_{i} = \"{}\";", "x".repeat(30));
        }
        out
    }

    fn read_paths(session: &Session, cache: &OutlineCache, dir: &Path, paths: &[&str]) -> String {
        let args = serde_json::json!({"paths": paths, "cwd": dir.to_str().unwrap()});
        tool_read(&args, cache, session).expect("read must succeed")
    }

    fn is_stub(out: &str) -> bool {
        out.contains("unchanged")
    }

    fn last_shown_line(out: &str) -> u32 {
        out.lines()
            .filter_map(|l| l.split_once(':').and_then(|(n, _)| n.parse::<u32>().ok()))
            .next_back()
            .unwrap_or_else(|| panic!("no numbered lines in: {}", &out[..out.len().min(1500)]))
    }

    /// The server cannot tell which agent context sent a call, so a path that
    /// one context displayed must still reach a second context in full.
    #[test]
    fn reread_of_a_path_another_context_displayed_sends_the_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(30)).unwrap();
        let (session, cache) = services();

        for paths in [&["a.rs"][..], &["a.rs#3-9"], &["a.rs", "a.rs#2-3"]] {
            let first = read_paths(&session, &cache, dir.path(), paths);
            let second = read_paths(&session, &cache, dir.path(), paths);
            assert!(first.contains("value_5 ="), "{first}");
            assert!(!is_stub(&second), "{paths:?}: {second}");
            assert!(second.contains("value_5 ="), "{paths:?}: {second}");
        }
    }

    /// The `if_modified_since` stub names the same call without the
    /// timestamp, so a resend returns the view the caller asked for.
    #[test]
    fn if_modified_since_stub_names_the_original_call() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(30)).unwrap();
        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": ["a.rs#3-9"],
            "if_modified_since": "2099-01-01T00:00:00Z",
            "cwd": dir.path().to_str().unwrap()
        });
        let out = tool_read(&args, &cache, &session).unwrap();
        assert!(!out.contains("value_5 ="), "{out}");
        assert!(
            out.contains("(unchanged @ 2099-01-01T00:00:00Z). To re-send, repeat the call without if_modified_since."),
            "{out}"
        );
        assert!(!out.contains("mode"), "{out}");
    }

    #[test]
    fn error_read_leaves_lines_unseen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(30)).unwrap();
        let (session, cache) = services();

        let missing = tool_read(
            &serde_json::json!({"paths": ["a.rs#nope"], "cwd": dir.path()}),
            &cache,
            &session,
        )
        .expect_err("missing symbol");
        assert!(missing.contains("not found"), "{missing}");
        let next = read_paths(&session, &cache, dir.path(), &["a.rs"]);
        assert!(!is_stub(&next), "an error response showed no lines: {next}");
        assert!(next.contains("value_30"), "{next}");
    }

    #[test]
    fn error_read_after_full_read_is_an_error_not_a_stub() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(30)).unwrap();
        let (session, cache) = services();
        read_paths(&session, &cache, dir.path(), &["a.rs"]);

        for spec in ["a.rs#nope", "a.rs### Missing"] {
            let out = tool_read(
                &serde_json::json!({"paths": [spec], "cwd": dir.path()}),
                &cache,
                &session,
            )
            .expect_err(spec);
            assert!(!is_stub(&out), "must report the error: {out}");
            assert!(out.contains("error"), "{out}");
        }
    }

    #[test]
    fn clipped_read_records_only_emitted_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.rs");
        std::fs::write(&path, numbered_source(3000)).unwrap();
        let (session, cache) = services();

        let out = read_paths(&session, &cache, dir.path(), &["big.rs#1-3000"]);
        let shown = last_shown_line(&out);
        assert!(
            (100..3000).contains(&shown),
            "cap must clip mid-file: {shown}"
        );
        assert!(
            out.contains(&format!("big.rs#{}", shown + 1)),
            "exact continuation call expected: {}",
            &out[out.len().saturating_sub(400)..]
        );
        let head = session.snapshots().head(&path).expect("snapshot recorded");
        assert_eq!(head.first_unseen_anchor(1..=3000), Some(shown + 1));
    }

    #[test]
    fn small_read_after_clipped_one_does_not_mark_hidden_lines_seen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.rs"), numbered_source(3000)).unwrap();
        let (session, cache) = services();

        let clipped = read_paths(&session, &cache, dir.path(), &["big.rs#1-3000"]);
        let shown = last_shown_line(&clipped);
        let small = read_paths(&session, &cache, dir.path(), &["big.rs#2-4"]);
        assert!(small.contains("value_3 ="), "{small}");
        let tail = format!("big.rs#{}-{}", shown + 1, shown + 5);
        let out = read_paths(&session, &cache, dir.path(), &[tail.as_str()]);
        assert!(!is_stub(&out), "hidden lines were never shown: {out}");
        assert!(out.contains(&format!("value_{} =", shown + 1)), "{out}");
    }

    #[test]
    fn batch_records_only_emitted_source_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.rs"), numbered_source(600)).unwrap();
        let two = dir.path().join("two.rs");
        std::fs::write(&two, numbered_source(600)).unwrap();
        let (session, cache) = services();
        let args = serde_json::json!({
            "paths": ["one.rs", "two.rs"],
            "mode": "full",
            "cwd": dir.path().to_str().unwrap()
        });
        let out = tool_read(&args, &cache, &session).unwrap();
        assert!(escaped_len(&out) <= HOST_VISIBLE_MAX, "{}", out.len());
        let shown = last_shown_line(&out);
        assert!(
            (1..600).contains(&shown),
            "second file must be clipped: {shown}"
        );
        assert!(out.contains(&format!("two.rs#{}", shown + 1)));

        let head = session.snapshots().head(&two).unwrap();
        assert_eq!(head.first_unseen_anchor(1..=600), Some(shown + 1));
        let again = read_paths(&session, &cache, dir.path(), &["one.rs#1-600"]);
        assert!(!is_stub(&again), "a re-read sends the text: {again}");
        assert!(again.contains("value_2 ="), "{again}");
        let tail = format!("two.rs#{}-{}", shown + 1, shown + 3);
        let rest = read_paths(&session, &cache, dir.path(), &[tail.as_str()]);
        assert!(!is_stub(&rest), "{rest}");
    }

    #[test]
    fn serialized_response_stays_under_the_host_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = String::new();
        let quotes = '"'.to_string().repeat(50);
        for i in 0..1000 {
            let _ = writeln!(source, "{i} {quotes}");
        }
        std::fs::write(dir.path().join("esc.txt"), source).unwrap();
        let (session, cache) = services();
        let out = read_paths(&session, &cache, dir.path(), &["esc.txt#1-1000"]);
        assert!(
            escaped_len(&out) <= HOST_VISIBLE_MAX,
            "escaped size {} exceeds the host cap",
            escaped_len(&out)
        );
        assert!(out.contains("esc.txt#"), "continuation expected");
    }

    #[test]
    fn declaration_prefixed_symbol_resolves() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.rs"),
            "fn other() {}\n\nfn recv_ref() {\n    let x = 1;\n}\n",
        )
        .unwrap();
        let (session, cache) = services();
        let out = read_paths(&session, &cache, dir.path(), &["a.rs#fn recv_ref"]);
        assert!(out.contains("let x = 1;"), "{out}");
        assert!(!out.contains("error"), "{out}");
    }

    /// A budget above the host cap, so the host cap alone cuts the response.
    fn read_wide(session: &Session, cache: &OutlineCache, dir: &Path, paths: &[&str]) -> String {
        let args = serde_json::json!({
            "paths": paths,
            "budget": 60_000,
            "cwd": dir.to_str().unwrap()
        });
        tool_read(&args, cache, session).expect("read must succeed")
    }

    fn seen(session: &Session, path: &Path, total: u32) -> Vec<u32> {
        let head = session.snapshots().head(path).expect("snapshot recorded");
        let mut out = Vec::new();
        for n in 1..=total {
            if head.first_unseen_anchor(n..=n).is_none() {
                out.push(n);
            }
        }
        out
    }

    #[test]
    fn mixed_batch_records_only_the_range_part() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.rs");
        std::fs::write(&a, numbered_source(60)).unwrap();
        std::fs::write(dir.path().join("big.rs"), numbered_source(3000)).unwrap();
        let (session, cache) = services();

        let out = read_paths(&session, &cache, dir.path(), &["a.rs#10-20", "big.rs"]);
        assert!(out.contains("value_20 ="), "{out}");
        assert_eq!(seen(&session, &a, 60), (10..=20).collect::<Vec<_>>());
        let again = read_paths(&session, &cache, dir.path(), &["a.rs#43-43"]);
        assert!(!is_stub(&again), "line 43 was never shown: {again}");
        assert!(again.contains("value_43 ="), "{again}");
    }

    #[test]
    fn partly_shown_oversize_part_is_not_resent_whole() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(60)).unwrap();
        let mut fns = String::new();
        for i in 0..3000 {
            let _ = writeln!(fns, "fn function_with_a_long_name_{i}() {{}}");
        }
        std::fs::write(dir.path().join("big.rs"), fns).unwrap();
        let (session, cache) = services();

        let out = read_paths(&session, &cache, dir.path(), &["a.rs#10-20", "big.rs"]);
        assert!(out.contains("cut at the host display limit"), "{out}");
        assert!(
            !out.contains("Next: tilth_read(paths: [\"big.rs\"]"),
            "a partly shown part must not be re-sent whole: {}",
            &out[out.len().saturating_sub(400)..]
        );
        assert!(
            out.contains("big.rs does not fit the host display limit"),
            "{}",
            &out[out.len().saturating_sub(400)..]
        );
    }

    #[test]
    fn oversize_line_is_never_a_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let long = "y".repeat(60_000);
        let source = format!("let a = 1;\nlet b = \"{long}\";\nlet c = 3;\n");
        std::fs::write(dir.path().join("long.rs"), source).unwrap();
        let json = format!("{{\"k\":\"{}\"}}", "z".repeat(60_000));
        std::fs::write(dir.path().join("data.json"), json).unwrap();
        let (session, cache) = services();

        let out = read_paths(&session, &cache, dir.path(), &["long.rs#1-3"]);
        assert!(escaped_len(&out) <= HOST_VISIBLE_MAX, "{}", out.len());
        assert!(out.contains("Line 2 of long.rs"), "{out}");
        assert!(!out.contains("long.rs#2"), "must not loop on line 2: {out}");
        assert!(out.contains("long.rs#3-3"), "{out}");

        let args = serde_json::json!({
            "paths": ["data.json"],
            "mode": "full",
            "cwd": dir.path().to_str().unwrap()
        });
        let out = tool_read(&args, &cache, &session).unwrap();
        assert!(escaped_len(&out) <= HOST_VISIBLE_MAX, "{}", out.len());
        assert!(
            !out.contains("Next: tilth_read(paths: [\"data.json\""),
            "{out}"
        );
    }

    #[test]
    fn continuation_keeps_every_part_suffix_and_range_end() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.rs"), numbered_source(3000)).unwrap();
        std::fs::write(dir.path().join("a.rs"), numbered_source(5)).unwrap();
        std::fs::write(dir.path().join("c.rs"), "fn c() {}\n").unwrap();
        std::fs::write(dir.path().join("doc.md"), "# Title\n\ntext\n").unwrap();
        let (session, cache) = services();

        let out = read_wide(
            &session,
            &cache,
            dir.path(),
            &["big.rs#100-2400", "a.rs", "c.rs#c", "doc.md"],
        );
        let shown = last_shown_line(&out);
        let expected = format!(
            "tilth_read(paths: [\"big.rs#{}-2400\",\"a.rs\",\"c.rs#c\",\"doc.md\"])",
            shown + 1
        );
        assert!(
            out.contains(&expected),
            "want {expected} in: {}",
            &out[out.len().saturating_sub(700)..]
        );
    }

    #[test]
    fn long_continuation_list_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.rs"), numbered_source(3000)).unwrap();
        let mut names = Vec::new();
        for i in 0..19 {
            let name = format!("module_with_a_rather_long_name_{i}.rs");
            std::fs::write(dir.path().join(&name), numbered_source(3)).unwrap();
            names.push(name);
        }
        let mut paths = vec!["big.rs#1-3000"];
        for name in &names {
            paths.push(name.as_str());
        }
        let (session, cache) = services();

        let out = read_wide(&session, &cache, dir.path(), &paths);
        assert!(escaped_len(&out) <= HOST_VISIBLE_MAX, "{}", out.len());
        let (_, note) = out.rsplit_once('\n').expect("cut note present");
        assert!(escaped_len(note) <= CUT_NOTE_RESERVE, "{note}");
        assert!(note.contains("more)"), "{note}");
    }

    #[test]
    fn recorded_lines_match_shown_lines_across_budgets() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.rs");
        std::fs::write(&big, numbered_source(3000)).unwrap();
        for budget in [300, 800, 2000, 6000] {
            let (session, cache) = services();
            let args = serde_json::json!({
                "paths": ["big.rs#1-3000"],
                "budget": budget,
                "cwd": dir.path().to_str().unwrap()
            });
            let out = tool_read(&args, &cache, &session).unwrap();
            assert!(
                out.contains("big.rs#") || out.contains("budget"),
                "{budget}: {out}"
            );
            let shown = if out.contains("value_1 =") {
                last_shown_line(&out)
            } else {
                0
            };
            let want: Vec<u32> = (1..=shown).collect();
            let got = match session.snapshots().head(&big) {
                Some(_) => seen(&session, &big, 3000),
                None => Vec::new(),
            };
            assert_eq!(got, want, "budget {budget}");
        }
    }
}
