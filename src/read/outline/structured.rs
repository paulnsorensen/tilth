use std::cell::Cell;
use std::ops::{ControlFlow, Range};
use std::path::Path;

use tree_sitter::{Language, Node, ParseOptions, Parser};

const MAX_DEPTH: usize = 24;
const MAX_ROWS: usize = 32_768;
const PREVIEW_BYTES: usize = 80;
const OMITTED: &str =
    "> outline truncated — more keys or items exist. Read a range with path#start-end.";

pub fn outline(path: &Path, content: &str, max_lines: usize) -> (String, bool) {
    let format = path.extension().and_then(|ext| ext.to_str());
    if !matches!(format, Some("json" | "yaml" | "yml" | "toml")) {
        return key_value_outline(content, max_lines);
    }
    if content.len() as u64 > crate::cache::MAX_PARSED_FILE_BYTES {
        return (
            "[file exceeds structured outline parse limit; read a range with path#start-end]"
                .into(),
            false,
        );
    }

    let mut rows = Rows::new(content);
    let error = match format {
        Some("json") => syntax_outline(&mut rows, &tree_sitter_json::LANGUAGE.into(), false),
        Some("yaml" | "yml") => syntax_outline(&mut rows, &tree_sitter_yaml::LANGUAGE.into(), true),
        Some("toml") => toml_outline(&mut rows),
        _ => unreachable!(),
    };
    (rows.render(max_lines, error.as_deref()), false)
}

struct Row {
    span: Range<usize>,
    depth: usize,
    label: String,
}

struct Rows<'a> {
    source: &'a str,
    newlines: Vec<usize>,
    entries: Vec<Row>,
    omitted: bool,
}

impl<'a> Rows<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            newlines: memchr::memchr_iter(b'\n', source.as_bytes()).collect(),
            entries: Vec::new(),
            omitted: false,
        }
    }

    fn can_descend(&mut self, depth: usize) -> bool {
        let fits = depth < MAX_DEPTH && self.entries.len() < MAX_ROWS;
        self.omitted |= !fits;
        fits
    }

    fn push(&mut self, span: Range<usize>, depth: usize, label: String) {
        self.entries.push(Row { span, depth, label });
    }

    fn line(&self, offset: usize) -> usize {
        self.newlines.partition_point(|&newline| newline < offset) + 1
    }

    fn render(mut self, max_lines: usize, error: Option<&str>) -> String {
        // Keep the outline smaller than the source, even with no caller line cap.
        // Prefer shallow rows, but render retained rows in source order.
        let max_bytes = (self.source.len() / 6).clamp(1024, 24_000);
        self.entries.sort_by_key(|row| (row.depth, row.span.start));
        let mut rendered = Vec::new();
        let mut bytes = 0;
        for row in &self.entries {
            let start = self.line(row.span.start);
            let end = self.line(row.span.end.saturating_sub(1).max(row.span.start));
            let range = if start == end {
                format!("[{start}]")
            } else {
                format!("[{start}-{end}]")
            };
            let line = format!(
                "{range} {indent}{label}",
                indent = "  ".repeat(row.depth),
                label = row.label
            );
            if rendered.len() == max_lines || bytes + line.len() + 1 > max_bytes {
                self.omitted = true;
                break;
            }
            bytes += line.len() + 1;
            rendered.push((row.span.start, row.depth, line));
        }
        rendered.sort_by_key(|(offset, depth, _)| (*offset, *depth));

        let mut lines: Vec<_> = error.into_iter().map(str::to_owned).collect();
        lines.extend(rendered.into_iter().map(|(_, _, line)| line));
        if self.omitted {
            lines.push(OMITTED.to_string());
        }
        if lines.is_empty() {
            lines.push("(no keys or items)".to_string());
        }
        lines.join("\n")
    }
}

fn preview(text: &str) -> String {
    let clipped = crate::types::truncate_str(text, PREVIEW_BYTES);
    let mut result = clipped.split_whitespace().collect::<Vec<_>>().join(" ");
    if clipped.len() < text.len() {
        result.push_str("...");
    }
    result
}

fn members(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut next = node.named_child(0);
    std::iter::from_fn(move || {
        let current = next?;
        next = current.next_named_sibling();
        Some(current)
    })
    .filter(|child| !child.is_extra() && !child.is_error() && !child.is_missing())
}

// YAML attaches trailing comment nodes to some block spans. Find the
// last token that belongs to the item, including anonymous punctuation.
fn syntax_span(mut node: Node<'_>) -> Range<usize> {
    let span = node.byte_range();
    if !node.kind().starts_with("block_") {
        return span;
    }
    while let Some(last) = node.child(node.child_count().saturating_sub(1)) {
        let mut next = Some(last);
        while next.is_some_and(|child| child.is_extra() || child.is_missing()) {
            next = next.and_then(|child| child.prev_sibling());
        }
        let Some(child) = next else {
            break;
        };
        // The scanner supplies block scalars as separate tokens. Keep the
        // scalar's own extent even when it has a child for the indicator.
        if node.kind() == "block_scalar" {
            break;
        }
        node = child;
    }
    span.start..node.end_byte()
}
fn syntax_outline(rows: &mut Rows<'_>, language: &Language, yaml: bool) -> Option<String> {
    let mut parser = Parser::new();
    if parser.set_language(language).is_err() {
        return Some("[parse error: structured grammar unavailable]".to_string());
    }

    let mut limit = rows.source.len();
    // The YAML scanner stores its row counter in a signed 16-bit field.
    if yaml {
        if let Some(newline) = rows.newlines.get(i16::MAX as usize - 1) {
            limit = *newline;
            rows.omitted = true;
        }
    }
    let input = &rows.source.as_bytes()[..limit];
    // Charge both parser progress callbacks and chunks requested by the lexer.
    let work = Cell::new(0);
    let max_work = 1000 + input.len() / 5;
    let spend = || {
        work.set(work.get() + 1);
        work.get() <= max_work
    };
    let mut progress = |_: &tree_sitter::ParseState| {
        if spend() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset: usize, _| {
            if !spend() || offset >= input.len() {
                &input[0..0]
            } else {
                &input[offset..(offset + 1024).min(input.len())]
            }
        },
        None,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    );
    let Some(tree) = tree.filter(|_| work.get() <= max_work) else {
        return Some("[parse error: exceeded structured outline work limit]".to_string());
    };
    let root = tree.root_node();
    walk_syntax(rows, root, 0);
    // The JSON grammar accepts a few extensions (such as comments and
    // multiple root values). Keep the original strict JSON diagnostic.
    let invalid_json = !yaml && serde_json::from_str::<serde::de::IgnoredAny>(rows.source).is_err();
    (root.has_error() || invalid_json)
        .then(|| "[parse error: some keys or items could not be read]".to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Mapping,
    Sequence,
    Scalar,
}

fn shape(node: Node<'_>) -> Shape {
    match node.kind() {
        "object" | "block_mapping" | "flow_mapping" => Shape::Mapping,
        "array" | "block_sequence" | "flow_sequence" => Shape::Sequence,
        _ => Shape::Scalar,
    }
}

fn unwrapped(node: Node<'_>) -> Node<'_> {
    if matches!(node.kind(), "block_node" | "flow_node") {
        members(node)
            .find(|child| !matches!(child.kind(), "anchor" | "tag"))
            .unwrap_or(node)
    } else {
        node
    }
}

fn syntax_key(source: &str, key: Node<'_>) -> String {
    let raw = &source[key.byte_range()];
    if key.kind() == "string" {
        preview(
            raw.strip_prefix('"')
                .and_then(|raw| raw.strip_suffix('"'))
                .unwrap_or(raw),
        )
    } else {
        preview(raw)
    }
}

fn syntax_value(source: &str, value: Node<'_>) -> String {
    let node = unwrapped(value);
    match shape(node) {
        Shape::Mapping => format!("{{{} keys}}", members(node).count()),
        Shape::Sequence => item_count(members(node).count()),
        Shape::Scalar => preview(&source[value.byte_range()]),
    }
}

fn item_count(count: usize) -> String {
    format!("[{count} items]")
}

fn walk_syntax(rows: &mut Rows<'_>, node: Node<'_>, depth: usize) {
    match node.kind() {
        "document" | "stream" | "block_node" | "flow_node" => {
            for child in members(node) {
                walk_syntax(rows, child, depth);
            }
        }
        _ if shape(node) == Shape::Mapping => {
            for pair in members(node) {
                if !rows.can_descend(depth) {
                    break;
                }
                if pair.kind() == "flow_node" {
                    // A bare YAML key in a flow mapping has an implicit null.
                    let key = syntax_key(rows.source, pair);
                    rows.push(pair.byte_range(), depth, format!("{key}:"));
                } else {
                    push_pair(rows, pair, depth);
                }
            }
        }
        _ if shape(node) == Shape::Sequence => {
            for (index, item) in members(node).enumerate() {
                if !rows.can_descend(depth) {
                    break;
                }
                let block_item = item.kind() == "block_sequence_item";
                let value = if block_item {
                    members(item).next()
                } else {
                    Some(item)
                };
                let lead_pair = value
                    .map(unwrapped)
                    .filter(|node| shape(*node) == Shape::Mapping)
                    .and_then(|mapping| members(mapping).next())
                    .filter(|pair| item.start_position().row == pair.start_position().row);
                let summary = if let Some(label) = lead_pair
                    .filter(|_| block_item)
                    .and_then(|pair| pair_label(rows.source, pair))
                {
                    label
                } else {
                    value.map_or_else(
                        || "null".to_string(),
                        |value| syntax_value(rows.source, value),
                    )
                };
                rows.push(syntax_span(item), depth, format!("{index}: {summary}"));
                if let Some(value) = value {
                    walk_syntax(rows, value, depth + 1);
                }
            }
        }
        "flow_pair" if rows.can_descend(depth) => {
            push_pair(rows, node, depth);
        }
        _ => {}
    }
}

fn pair_label(source: &str, pair: Node<'_>) -> Option<String> {
    let key = syntax_key(source, pair.child_by_field_name("key")?);
    Some(
        if let Some(value) = pair
            .child_by_field_name("value")
            .filter(|node| !node.is_missing())
        {
            format!("{key}: {}", syntax_value(source, value))
        } else {
            format!("{key}:")
        },
    )
}

fn push_pair(rows: &mut Rows<'_>, pair: Node<'_>, depth: usize) {
    if let Some(label) = pair_label(rows.source, pair) {
        rows.push(syntax_span(pair), depth, label);
        if let Some(value) = pair.child_by_field_name("value") {
            walk_syntax(rows, value, depth + 1);
        }
    }
}

fn toml_outline(rows: &mut Rows<'_>) -> Option<String> {
    match toml_edit::Document::parse(rows.source) {
        Ok(document) => {
            walk_table(rows, document.as_table(), 0);
            None
        }
        Err(error) => Some(error.span().map_or_else(
            || "[parse error: invalid TOML]".to_string(),
            |span| {
                format!(
                    "[parse error: invalid TOML at line {}]",
                    rows.line(span.start)
                )
            },
        )),
    }
}

fn walk_table(rows: &mut Rows<'_>, table: &toml_edit::Table, nesting: usize) {
    if !rows.can_descend(nesting) {
        return;
    }
    let values = table.get_values();
    let written_header = table
        .span()
        .filter(|span| !table.is_implicit() && !span.is_empty());
    let depth = if let Some(header) = written_header {
        let end = values
            .iter()
            .filter_map(|(_, val)| val.span().map(|span| span.end))
            .max()
            .unwrap_or(header.end)
            .max(header.end);
        // The parser retains the complete written header, including dotted paths
        // and double brackets. Implicit parents get no invented source range.
        let label = preview(&rows.source[header.clone()]);
        rows.push(header.start..end, 0, label);
        1
    } else {
        0
    };

    for (keys, val) in values {
        if !rows.can_descend(depth) {
            break;
        }
        push_toml_key(rows, &keys, val, depth);
    }
    for (_, item) in table {
        if !rows.can_descend(depth) {
            break;
        }
        match item {
            toml_edit::Item::Table(child) if !child.is_dotted() => {
                walk_table(rows, child, nesting + 1);
            }
            toml_edit::Item::ArrayOfTables(array) => {
                for child in array {
                    if !rows.can_descend(depth) {
                        break;
                    }
                    walk_table(rows, child, nesting + 1);
                }
            }
            _ => {}
        }
    }
}

fn push_toml_key(
    rows: &mut Rows<'_>,
    keys: &[&toml_edit::Key],
    value: &toml_edit::Value,
    depth: usize,
) {
    let Some(span) = value.span() else {
        return;
    };
    // Earlier parts of a dotted path may have been interned from a prior
    // assignment. The final key always points to this assignment.
    let Some(key) = keys.last().and_then(|key| key.span()) else {
        return;
    };
    let label = keys
        .iter()
        .map(|key| key.display_repr())
        .collect::<Vec<_>>()
        .join(".");
    push_toml_value(rows, key.start..span.end, &preview(&label), value, depth);
}

fn push_toml_value(
    rows: &mut Rows<'_>,
    span: Range<usize>,
    label: &str,
    value: &toml_edit::Value,
    depth: usize,
) {
    let summary = match value {
        toml_edit::Value::Array(array) => item_count(array.len()),
        toml_edit::Value::InlineTable(table) => format!("{{{} keys}}", table.len()),
        _ => preview(&rows.source[value.span().unwrap_or_else(|| span.clone())]),
    };
    rows.push(span, depth, format!("{label}: {summary}"));

    match value {
        toml_edit::Value::Array(array) => {
            for (index, child) in array.iter().enumerate() {
                if !rows.can_descend(depth + 1) {
                    break;
                }
                if let Some(span) = child.span() {
                    push_toml_value(rows, span, &index.to_string(), child, depth + 1);
                }
            }
        }
        toml_edit::Value::InlineTable(table) => {
            for (keys, child) in table.get_values() {
                if !rows.can_descend(depth + 1) {
                    break;
                }
                push_toml_key(rows, &keys, child, depth + 1);
            }
        }
        _ => {}
    }
}

fn key_value_outline(content: &str, max_lines: usize) -> (String, bool) {
    let truncated = content.lines().count() > max_lines;
    let body = content
        .lines()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    (body, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(ext: &str, input: &str, cap: usize) -> String {
        outline(Path::new(&format!("fixture.{ext}")), input, cap).0
    }

    #[test]
    fn toml_11_keeps_written_dotted_headers_and_multiline_inline_tables() {
        let input = "[a.b]\nx = {\n  value = 3,\n}\n[a]\ndotted.one = 1\ndotted.two = 2\n";
        let output = render("toml", input, 100);
        assert_eq!(
            output,
            "[1-4] [a.b]\n[2-4]   x: {1 keys}\n[3]     value: 3\n[5-7] [a]\n[6]   dotted.one: 1\n[7]   dotted.two: 2"
        );
    }

    #[test]
    fn toml_keeps_section_headers_and_array_counts() {
        let input = "[package]\nname = \"demo\"\n[a.b.c]\nfeatures = [\"a\", \"b\"]\n";
        let output = render("toml", input, 100);
        assert!(
            output.contains("[1-2] [package]\n[2]   name: \"demo\""),
            "{output}"
        );
        assert!(
            output.contains("[3-4] [a.b.c]\n[4]   features: [2 items]"),
            "{output}"
        );
        assert!(
            output.contains("[4]     0: \"a\"\n[4]     1: \"b\""),
            "{output}"
        );
    }

    #[test]
    fn malformed_toml_reports_a_line_without_echoing_the_input() {
        assert_eq!(
            render("toml", "before = 1\nbad = @", 100),
            "[parse error: invalid TOML at line 2]"
        );
    }

    #[test]
    fn a_tight_outline_prefers_shallow_rows() {
        let output = render("json", "{\"early\": [1, 2, 3], \"later\": 4}", 2);
        assert_eq!(
            output,
            format!("[1] early: [3 items]\n[1] later: 4\n{OMITTED}")
        );
    }

    #[test]
    fn yaml_ranges_exclude_following_items_and_comments() {
        let input = "steps:\r\n  - name: Build\r\n    run: |\r\n      make\r\n  # separator\r\n  - name: Test\r\n";
        let output = render("yml", input, 100);
        assert!(output.contains("[2-4]   0: name: Build"), "{output}");
        assert!(output.contains("[6]   1: name: Test"), "{output}");
    }

    #[test]
    fn yaml_flow_keeps_bare_keys_and_inline_items() {
        let output = render("yaml", "flags: {ready, target: [dev, prod]}\n", 100);
        assert_eq!(
            output,
            "[1] flags: {2 keys}\n[1]   ready:\n[1]   target: [2 items]\n[1]     0: dev\n[1]     1: prod"
        );
    }

    #[test]
    fn json_comments_still_report_a_parse_error() {
        let output = render("json", "{ /* not JSON */ \"key\": 1 }", 100);
        assert!(output.starts_with("[parse error:"), "{output}");
        assert!(output.contains("[1] key: 1"), "{output}");
    }

    #[test]
    fn oversized_files_suggest_a_range_instead_of_parsing() {
        let input = " ".repeat(crate::cache::MAX_PARSED_FILE_BYTES as usize + 1);
        let output = render("json", &input, 100);
        assert!(
            output.contains("structured outline parse limit"),
            "{output}"
        );
        assert!(output.contains("path#start-end"), "{output}");
    }
}
