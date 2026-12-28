use crate::lang::treesitter::{extract_definition_name, node_text_simple, NodeTextMode};
use crate::types::{Lang, OutlineEntry, OutlineKind};
use tree_sitter::{Node, Point};

/// Get the tree-sitter Language for a given Lang variant.
pub fn outline_language(lang: Lang) -> Option<tree_sitter::Language> {
    crate::lang::spec::spec(lang).grammar.map(Into::into)
}

/// Parse markdown content into a tree-sitter block tree.
///
/// Returns `None` if the parser fails to set the language (should not happen
/// in practice). The block grammar is what tilth's outline / definition
/// scanners need: it emits `atx_heading`, `setext_heading`, `section`, and
/// `fenced_code_block` nodes. Inline structure (emphasis, links inside the
/// heading text) is parsed by a separate inline grammar tilth doesn't use —
/// heading text is read as the raw inline node's text.
///
/// Centralised so both `read::outline::markdown` and
/// `search::symbol::find_defs_markdown_buf` configure the parser the same
/// way.
pub fn parse_markdown(content: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_md::LANGUAGE.into()).ok()?;
    parser.parse(content, None)
}

/// Map an `atx_heading` or `setext_heading` node to its 1-6 level by
/// inspecting the marker child. Returns `None` for malformed nodes.
pub fn heading_level(node: tree_sitter::Node) -> Option<u8> {
    let kind = node.kind();
    if kind == "atx_heading" {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "atx_h1_marker" => return Some(1),
                "atx_h2_marker" => return Some(2),
                "atx_h3_marker" => return Some(3),
                "atx_h4_marker" => return Some(4),
                "atx_h5_marker" => return Some(5),
                "atx_h6_marker" => return Some(6),
                _ => {}
            }
        }
        None
    } else if kind == "setext_heading" {
        // setext H1: `=====`; H2: `-----`. Marker is a child node.
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "setext_h1_underline" => return Some(1),
                "setext_h2_underline" => return Some(2),
                _ => {}
            }
        }
        None
    } else {
        None
    }
}

/// Read the heading text of an `atx_heading` / `setext_heading` node from
/// pre-split source lines. Returns the inline content with surrounding
/// whitespace + trailing `#`s (for ATX-closed headings like `## Foo ##`)
/// trimmed, matching the previous hand-rolled scanner's output.
pub fn heading_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    // Both heading kinds expose their inline content as an `inline` child.
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "inline" {
            let text = node_text_simple(child, lines, NodeTextMode::Full);
            return text.trim().trim_end_matches('#').trim().to_string();
        }
    }
    String::new()
}

/// Walk top-level children of the root node, extracting outline entries.
pub(crate) fn walk_top_level(
    root: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
) -> Vec<OutlineEntry> {
    walk_entries(root, lines, lang, false)
}

/// Read the same declaration tree as the outline, with headers for every entry.
pub(crate) fn signature_entries(
    content: &str,
    lang: Lang,
    tree: Option<&tree_sitter::Tree>,
) -> Vec<OutlineEntry> {
    if let Some(tree) = tree {
        let lines: Vec<_> = content.lines().collect();
        walk_entries(tree.root_node(), &lines, lang, true)
    } else if let Some((tree, lines)) = parse_outline(content, lang) {
        walk_entries(tree.root_node(), &lines, lang, true)
    } else {
        Vec::new()
    }
}

fn walk_entries(root: Node, lines: &[&str], lang: Lang, all_signatures: bool) -> Vec<OutlineEntry> {
    let mut cursor = root.walk();
    collect_sibling_entries(root.children(&mut cursor), lines, lang, 0, all_signatures)
}

/// Convert a sibling sequence into entries while associating only contiguous,
/// language-approved leading adornments with the following declaration.
fn collect_sibling_entries<'tree>(
    children: impl Iterator<Item = tree_sitter::Node<'tree>>,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Vec<OutlineEntry> {
    let spec = crate::lang::spec::spec(lang);
    let policy = spec.attach_leading_adornment;
    let mut entries = Vec::new();
    let mut pending = Vec::new();

    for child in children {
        if spec.policy.outline_flatten.contains(&child.kind()) {
            let mut cursor = child.walk();
            entries.extend(collect_sibling_entries(
                child.children(&mut cursor),
                lines,
                lang,
                depth,
                all_signatures,
            ));
            pending.clear();
            continue;
        }
        if let Some(mut entry) = node_to_entry(child, lines, lang, depth, all_signatures) {
            let attach_pending = pending.last().is_some_and(|last| contiguous(*last, child))
                && pending
                    .iter()
                    .all(|adornment| policy(*adornment, Some(child), lines));
            if attach_pending {
                entry.span_start_line = pending[0].start_position().row as u32 + 1;
            }
            pending.clear();
            entries.push(entry);
        } else if policy(child, None, lines) {
            if pending
                .last()
                .is_some_and(|previous| !contiguous(*previous, child))
            {
                pending.clear();
            }
            pending.push(child);
        } else {
            pending.clear();
        }
    }

    entries
}

fn contiguous(previous: tree_sitter::Node, next: tree_sitter::Node) -> bool {
    previous.end_position().row + 1 == next.start_position().row
}

fn wrapper_span_start_line(
    wrapper: tree_sitter::Node,
    inner: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
) -> u32 {
    let policy = crate::lang::spec::spec(lang).attach_leading_adornment;
    let mut pending = Vec::new();
    let mut cursor = wrapper.walk();
    for child in wrapper.children(&mut cursor) {
        if child.id() == inner.id() {
            let attached = pending.last().is_some_and(|last| contiguous(*last, child))
                && pending
                    .iter()
                    .all(|adornment| policy(*adornment, Some(inner), lines));
            return if attached {
                pending[0].start_position().row as u32 + 1
            } else {
                inner.start_position().row as u32 + 1
            };
        }
        if policy(child, None, lines) {
            if pending
                .last()
                .is_some_and(|previous| !contiguous(*previous, child))
            {
                pending.clear();
            }
            pending.push(child);
        } else {
            pending.clear();
        }
    }
    inner.start_position().row as u32 + 1
}

/// Convert a tree-sitter node to an `OutlineEntry` based on its kind.
fn node_to_entry(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Option<OutlineEntry> {
    if let Some(entry) = (crate::lang::spec::spec(lang).policy.special_outline)(
        node,
        lines,
        lang,
        depth,
        all_signatures,
    ) {
        return Some(entry);
    }
    let kind_str = node.kind();
    let spec = crate::lang::spec::spec(lang);
    let canonical = (spec.canonical_anchor)(node);
    let span_start_line = (spec.semantic_start)(node, canonical, lines);
    // Keep anonymous default exports in signature reads without adding an outline symbol.
    let summarize_export_value =
        all_signatures && kind_str == "export_statement" && callable_value(node).is_some();
    if spec.definition_wrappers.contains(&kind_str) && !summarize_export_value {
        let (mut entry, inner, unnamed_wrapper) =
            if let Some(inner) = node.child_by_field_name("definition") {
                (
                    node_to_entry(inner, lines, lang, depth, all_signatures)?,
                    inner,
                    false,
                )
            } else {
                // Some grammars, such as JavaScript, expose wrapped declarations as unnamed children.
                let mut cursor = node.walk();
                let mut found = None;
                for child in node.children(&mut cursor) {
                    if let Some(entry) = node_to_entry(child, lines, lang, depth, all_signatures) {
                        found = Some((entry, child, true));
                        break;
                    }
                }
                found?
            };
        entry.span_start_line = if unnamed_wrapper {
            entry
                .span_start_line
                .min(span_start_line.min(wrapper_span_start_line(node, inner, lines, lang)))
        } else {
            wrapper_span_start_line(node, inner, lines, lang)
        };
        entry.end_line = entry.end_line.max(node.end_position().row as u32 + 1);
        return Some(entry);
    }
    let start_line = canonical.start_position().row as u32 + 1;
    let end_line = node.end_position().row as u32 + 1;

    let (kind, name) = match kind_str {
        // Functions
        "function_declaration"
        | "function_definition"
        | "function_item"
        | "method_definition"
        | "method_declaration"
        | "method"
        | "singleton_method"
        | "constructor_declaration"
        | "init_declaration"
        | "deinit_declaration"
        | "protocol_function_declaration" => {
            let name = find_child_text(node, "name", lines)
                .or_else(|| find_child_text(node, "identifier", lines))
                .or_else(|| extract_definition_name(node, lines))
                .or_else(|| first_identifier_text(node, lines))
                .unwrap_or_else(|| {
                    // Swift deinit has no name field — use the node kind as name
                    if kind_str == "deinit_declaration" {
                        "deinit".into()
                    } else {
                        "<anonymous>".into()
                    }
                });
            (OutlineKind::Function, name)
        }

        // Classes & structs
        "class_declaration" | "class_definition" | "class" | "class_specifier" => {
            let name = find_child_text(node, "name", lines)
                .or_else(|| find_child_text(node, "identifier", lines))
                .or_else(|| (spec.definitions.extract_name)(node, lines))
                .unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::Class, name)
        }
        "struct_item" | "struct_declaration" | "struct_specifier" => {
            let name = find_child_text(node, "name", lines).unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::Struct, name)
        }

        // Interfaces & traits
        "interface_declaration"
        | "type_alias_declaration"
        | "trait_item"
        | "trait_declaration"
        | "trait_definition"
        | "protocol_declaration" => {
            let name = find_child_text(node, "name", lines).unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::Interface, name)
        }
        "type_item" | "type_definition" | "typealias_declaration" => {
            let name = find_child_text(node, "name", lines).unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::TypeAlias, name)
        }

        // Enums
        "enum_item" | "enum_declaration" | "enum_definition" => {
            let name = find_child_text(node, "name", lines).unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::Enum, name)
        }

        // Impl blocks (Rust)
        "impl_item" => {
            let name = find_child_text(node, "type", lines).unwrap_or_else(|| "<impl>".into());
            (OutlineKind::Module, format!("impl {name}"))
        }

        // Objects (Scala companion objects, singletons; Kotlin object declarations)
        "object_declaration" | "object_definition" => {
            let name = find_child_text(node, "name", lines)
                .or_else(|| find_child_text(node, "identifier", lines))
                .or_else(|| (spec.definitions.extract_name)(node, lines))
                .unwrap_or_else(|| "<anonymous>".into());
            (OutlineKind::Module, name)
        }

        // Constants and variables
        "const_item" | "const_declaration" | "static_item" => {
            let name = find_child_text(node, "name", lines)
                .or_else(|| first_identifier_text(node, lines))
                .or_else(|| extract_definition_name(node, lines))
                .unwrap_or_else(|| "<const>".into());
            (OutlineKind::Constant, name)
        }
        "val_definition" => {
            let name = first_identifier_text(node, lines).unwrap_or_else(|| "<val>".into());
            (OutlineKind::ImmutableVariable, name)
        }
        "lexical_declaration" | "variable_declaration" | "var_definition" | "var_declaration" => {
            let name = first_identifier_text(node, lines)
                .or_else(|| extract_definition_name(node, lines))
                .unwrap_or_else(|| "<var>".into());
            (OutlineKind::Variable, name)
        }

        // Properties (C#, Swift, Kotlin)
        "property_declaration" | "protocol_property_declaration" => {
            let name = find_child_text(node, "name", lines)
                .or_else(|| first_identifier_text(node, lines))
                .unwrap_or_else(|| "<property>".into());
            (OutlineKind::Property, name)
        }

        // Imports — collect as a group
        "import_statement"
        | "import_declaration"
        | "import"
        | "import_header"
        | "use_declaration"
        | "namespace_use_declaration"
        | "use_item"
        | "using_directive" => {
            let text = node_text(node, lines);
            (OutlineKind::Import, text)
        }

        // Exports — `export` is a modifier on a wrapped declaration, not a
        // peer of `function`/`class`/`const`. Recurse into the inner
        // declaration so the entry renders with its real kind. Falling back to
        // `OutlineKind::Export` only when there is no nameable declaration
        // inside (`export { … }`, `export * from …`, `export default <expr>`).
        // Without this, `export_statement`'s `name` is the full source span
        // (already starts with `export `), and the renderer prepends the
        // `Export` kind_label `"export"` again — producing the doubled-keyword
        // outline header `export export async function foo(`.
        "export_statement" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(mut inner) = node_to_entry(child, lines, lang, depth, all_signatures) {
                    // `export` is an ownership adornment; keep the inner
                    // declaration's canonical anchor and extend its span.
                    inner.span_start_line = inner.span_start_line.min(span_start_line);
                    inner.end_line = inner.end_line.max(node.end_position().row as u32 + 1);
                    return Some(inner);
                }
            }
            // No nameable inner declaration; strip leading `export ` so the
            // rendered name doesn't duplicate the `kind_label`.
            let raw = node_text(node, lines);
            let name = raw
                .strip_prefix("export ")
                .map(str::to_string)
                .unwrap_or(raw);
            (OutlineKind::Export, name)
        }

        // Module declarations
        "mod_item"
        | "module"
        | "internal_module"
        | "namespace_declaration"
        | "namespace_definition"
        | "file_scoped_namespace_declaration" => {
            let name = find_child_text(node, "name", lines).unwrap_or_else(|| "<module>".into());
            (OutlineKind::Module, name)
        }

        _ => return None,
    };

    // Collect children for classes, impls, modules, traits/interfaces
    let is_namespace = matches!(
        kind_str,
        "internal_module"
            | "namespace_declaration"
            | "namespace_definition"
            | "file_scoped_namespace_declaration"
    );
    let children = if matches!(
        kind,
        OutlineKind::Class | OutlineKind::Struct | OutlineKind::Module | OutlineKind::Interface
    ) && depth < 1
    {
        // Namespaces are transparent wrappers — don't consume a depth level,
        // so classes inside namespaces still collect their methods.
        let child_depth = if is_namespace { depth } else { depth + 1 };
        collect_children(node, lines, lang, child_depth, all_signatures)
    } else {
        Vec::new()
    };

    let signature = (all_signatures
        || matches!(kind, OutlineKind::Function | OutlineKind::Property))
    .then(|| {
        extract_signature(
            node,
            canonical.start_position().row,
            signature_end(node, kind, lang),
            lines,
            lang,
        )
    });

    // Extract doc comment if present
    let doc = extract_doc(node, lines);

    Some(OutlineEntry {
        kind,
        name,
        start_line,
        span_start_line,
        end_line,
        signature,
        children,
        doc,
    })
}

fn is_transparent_declaration_wrapper(node: tree_sitter::Node, lang: Lang) -> bool {
    crate::lang::spec::spec(lang)
        .definition_wrappers
        .contains(&node.kind())
}

/// Collect child entries from a class/struct/impl body.
fn collect_children(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Vec<OutlineEntry> {
    let mut cursor = node.walk();

    // Look for a body node first (C# uses `declaration_list` instead of
    // `*_body`/`*_block`).
    let body = node.children(&mut cursor).find(|c| {
        let k = c.kind();
        k.contains("body") || k.contains("block") || k == "declaration_list"
    });

    let parent = body.unwrap_or(node);
    let mut cursor = parent.walk();
    collect_sibling_entries(
        parent.children(&mut cursor),
        lines,
        lang,
        depth,
        all_signatures,
    )
}

/// Format the source between the canonical declaration row and its AST body.
fn extract_signature(
    node: Node,
    start_row: usize,
    end: Point,
    lines: &[&str],
    lang: Lang,
) -> String {
    const MAX_LEN: usize = 120;
    const ELISION: &str = " … ";
    // Keep a same-line export prefix but not an enclosing class or earlier sibling.
    let prefix = node.parent().filter(|parent| {
        parent.kind() == "export_statement" && parent.start_position().row == start_row
    });
    let scope = prefix.unwrap_or(node);
    let start = scope.start_position();
    let mut from = if start.row < start_row {
        Point::new(start_row, 0)
    } else {
        start
    };
    let attach = crate::lang::spec::spec(lang).attach_leading_adornment;
    let mut previous = scope.prev_sibling();
    while let Some(adornment) = previous
        .filter(|part| part.start_position().row == start_row && attach(*part, Some(scope), lines))
    {
        from = adornment.start_position();
        previous = adornment.prev_sibling();
    }
    let mut text = String::new();
    if signature_rows(from, end, lines).any(|row| row.contains(['/', '#'])) {
        let mut cursor = scope.walk();
        while cursor.node().start_position() < end {
            let part = cursor.node();
            if is_signature_comment(part) {
                if part.end_position() > from {
                    join_signature_rows(
                        &mut text,
                        signature_rows(from, part.start_position(), lines),
                    );
                    from = part.end_position();
                }
            } else if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break;
                }
            }
            if cursor.node() == scope {
                break;
            }
        }
    }
    join_signature_rows(&mut text, signature_rows(from, end, lines));
    text.truncate(text.trim_end_matches([',', ' ']).len());
    if text.len() > MAX_LEN {
        let tail_len = (MAX_LEN - ELISION.len()) / 4;
        let head = text.floor_char_boundary(MAX_LEN - ELISION.len() - tail_len);
        let tail = text.ceil_char_boundary(text.len() - tail_len);
        return format!(
            "{}{ELISION}{}",
            text[..head].trim_end(),
            text[tail..].trim_start()
        );
    }
    text
}

fn signature_rows<'a>(from: Point, to: Point, lines: &'a [&str]) -> impl Iterator<Item = &'a str> {
    lines
        .iter()
        .enumerate()
        .take(to.row + 1)
        .skip(from.row)
        .filter_map(move |(row, line)| {
            let start = if row == from.row { from.column } else { 0 };
            let end = if row == to.row {
                to.column.min(line.len())
            } else {
                line.len()
            };
            line.get(start..end)
        })
}

fn join_signature_rows<'a>(text: &mut String, rows: impl Iterator<Item = &'a str>) {
    for row in rows {
        let row = row.trim();
        if row.is_empty() {
            continue;
        }
        let closes = row.starts_with([')', ']', '}', '>']);
        if closes && text.ends_with(',') {
            text.pop();
        }
        if !text.is_empty()
            && !closes
            && !row.starts_with(',')
            && !text.ends_with(['(', '[', '{', '<'])
        {
            text.push(' ');
        }
        text.push_str(row);
    }
}

fn is_signature_comment(node: Node) -> bool {
    node.is_extra() && node.kind().contains("comment")
}

fn header_delimiter(kind: &str) -> bool {
    matches!(kind, "=" | ":" | ";" | "end")
}

fn callable_value(node: Node) -> Option<Node> {
    node.child_by_field_name("value")
        .filter(|value| value.child_by_field_name("body").is_some())
}

/// Stop at a direct body child, never at braces inside a parameter or return type.
fn signature_end(node: Node, kind: OutlineKind, lang: Lang) -> Point {
    let body = node.child_by_field_name("body");
    let value = callable_value(node);
    let bodies = crate::lang::spec::spec(lang).policy.outline_body_kinds;
    let mut end = node.start_position();
    let mut after_equals = false;
    let mut cursor = node.walk();
    for part in node.children(&mut cursor) {
        let part_kind = part.kind();
        if Some(part) == body || bodies.contains(&part_kind) {
            break;
        }
        if is_signature_comment(part) {
            continue;
        }
        // A declaration can assign or export a callable without naming it.
        if Some(part) == value {
            return signature_end(part, OutlineKind::Function, lang);
        }
        if part_kind == "variable_declarator" {
            if let Some(callable) = callable_value(part) {
                return signature_end(callable, OutlineKind::Function, lang);
            }
        }
        if kind == OutlineKind::Property
            && (after_equals || matches!(part_kind, "property_delegate" | "property_element"))
        {
            end = property_value_end(part, end);
            if part.end_position().row > part.start_position().row {
                break;
            }
        } else if !header_delimiter(part_kind) {
            end = part.end_position();
        }
        after_equals = part_kind == "=";
    }
    end
}

/// Keep an initializer's first line as a type hint, up to any unclosed bracket.
fn property_value_end(value: Node, mut end: Point) -> Point {
    let row = value.start_position().row;
    let mut before_open = None;
    let mut cursor = value.walk();
    loop {
        let part = cursor.node();
        if part.start_position().row > row {
            break;
        }
        if part.end_position().row > row {
            if before_open.is_some() || !cursor.goto_first_child() {
                break;
            }
            continue;
        }
        match part.kind() {
            "{" | "(" | "[" => before_open = Some(end),
            "}" | ")" | "]" => before_open = None,
            _ => {}
        }
        if !header_delimiter(part.kind()) && !is_signature_comment(part) {
            end = part.end_position();
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
    before_open.unwrap_or(end)
}

/// Find a named child and return its text.
fn find_child_text(node: tree_sitter::Node, field: &str, lines: &[&str]) -> Option<String> {
    node.child_by_field_name(field).map(|n| node_text(n, lines))
}

/// Resolve the variable name from an assignment `name` field, unwrapping a
/// `subscript` (`ARR[0]=x`) to its base `variable_name` so the symbol
/// surfaces as `ARR`, not `ARR[0]`.
fn assignment_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let name = node.child_by_field_name("name")?;
    if name.kind() == "subscript" {
        let mut cursor = name.walk();
        let base = name
            .children(&mut cursor)
            .find(|c| c.kind() == "variable_name")
            .unwrap_or(name);
        Some(node_text(base, lines))
    } else {
        Some(node_text(name, lines))
    }
}

/// Get the text of a node, truncated to the first line.
fn node_text(node: tree_sitter::Node, lines: &[&str]) -> String {
    node_text_simple(node, lines, NodeTextMode::Truncated)
}

/// Find the first identifier-like child.
/// Recurses one level through declarators and `variable_declaration` nodes to find
/// the actual identifier inside wrapper nodes (e.g. Kotlin `property_declaration`
/// → `variable_declaration` → `simple_identifier`).
fn first_identifier_text(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let kind = child.kind();
        if kind.contains("identifier") || kind.contains("name") {
            let text = node_text(child, lines);
            if !text.is_empty() {
                return Some(text);
            }
        }
        // Recurse one level through wrapper nodes (variable_declarator, variable_declaration)
        if kind.contains("declarator") || kind.contains("declaration") {
            let mut inner = child.walk();
            for grandchild in child.children(&mut inner) {
                if grandchild.kind().contains("identifier") {
                    let text = node_text(grandchild, lines);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

/// Extract a doc comment from the previous sibling.
fn extract_doc(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let prev = node.prev_sibling()?;
    let kind = prev.kind();
    if kind.contains("comment") || kind.contains("doc") {
        let text = node_text(prev, lines);
        let trimmed = text
            .trim_start_matches("///")
            .trim_start_matches("//!")
            .trim_start_matches("/**")
            .trim_start_matches('#')
            .trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Elixir-specific outline helpers
// ---------------------------------------------------------------------------

/// Elixir function-like definition keywords that produce `OutlineKind::Function`.
/// This is the subset of definition keywords handled uniformly (extract function
/// name from arguments). Container keywords (`defmodule`, `defprotocol`, `defimpl`,
/// `defstruct`, `defexception`) have their own match arms in `elixir_call_to_entry`.
/// See also `ELIXIR_DEFINITION_TARGETS` in `elixir.rs` for the complete set.
const ELIXIR_DEF_KEYWORDS: &[&str] = &[
    "def",
    "defp",
    "defmacro",
    "defmacrop",
    "defguard",
    "defguardp",
    "defdelegate",
];

/// Convert an Elixir `call` node to an outline entry.
///
/// In the Elixir tree-sitter grammar, `defmodule`, `def`, `defp`, `defstruct`,
/// etc. are all `call` nodes whose `target` field is an identifier like `"def"`.
fn elixir_call_to_entry(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Option<OutlineEntry> {
    let target = node.child_by_field_name("target")?;
    let keyword = node_text(target, lines);
    let start_line = node.start_position().row as u32 + 1;
    let end_line = node.end_position().row as u32 + 1;

    let (kind, name) = match keyword.as_str() {
        "defmodule" => {
            let name = elixir_first_arg_text(node, lines)?;
            (OutlineKind::Module, name)
        }
        kw if ELIXIR_DEF_KEYWORDS.contains(&kw) => {
            let name = elixir_func_name(node, lines)?;
            (OutlineKind::Function, name)
        }
        "defstruct" | "defexception" => (OutlineKind::Struct, keyword.clone()),
        "defprotocol" => {
            let name = elixir_first_arg_text(node, lines)?;
            (OutlineKind::Interface, name)
        }
        "defimpl" => {
            let name = elixir_first_arg_text(node, lines)?;
            (OutlineKind::Module, format!("impl {name}"))
        }
        "use" | "import" | "alias" | "require" => {
            let text = node_text(node, lines);
            (OutlineKind::Import, text)
        }
        _ => return None,
    };

    let signature = (all_signatures || kind == OutlineKind::Function).then(|| {
        extract_signature(
            node,
            node.start_position().row,
            elixir_signature_end(node, lines),
            lines,
            lang,
        )
    });

    // Collect children for modules, protocols, impls
    let children = if matches!(kind, OutlineKind::Module | OutlineKind::Interface) && depth < 1 {
        elixir_collect_children(node, lines, lang, depth + 1, all_signatures)
    } else {
        Vec::new()
    };

    // Extract @doc / @moduledoc from previous sibling
    let doc = elixir_extract_doc(node, lines);

    Some(OutlineEntry {
        kind,
        name,
        start_line,
        span_start_line: start_line,
        end_line,
        signature,
        children,
        doc,
    })
}

/// An inline Elixir body is the top-level `do:` argument, not a default
/// expression or a nested keyword used by the function head.
fn elixir_signature_end(node: Node, lines: &[&str]) -> Point {
    if let Some(args) = super::treesitter::elixir_arguments(node) {
        let mut cursor = args.walk();
        for child in args.named_children(&mut cursor) {
            if child.kind() != "keywords" {
                continue;
            }
            let mut cursor = child.walk();
            for pair in child.named_children(&mut cursor) {
                if pair
                    .child_by_field_name("key")
                    .is_some_and(|key| node_text(key, lines).trim() == "do:")
                {
                    let before = pair
                        .prev_named_sibling()
                        .or_else(|| child.prev_named_sibling());
                    return before.map_or(pair.start_position(), |arg| arg.end_position());
                }
            }
        }
    }
    signature_end(node, OutlineKind::Function, Lang::Elixir)
}

/// Convert an Elixir `unary_operator` node (`@type`, `@typep`, `@opaque`) to an outline entry.
fn elixir_attr_to_entry(node: tree_sitter::Node, lines: &[&str]) -> Option<OutlineEntry> {
    let operand = node.child_by_field_name("operand")?;
    if operand.kind() != "call" {
        return None;
    }
    let target = operand.child_by_field_name("target")?;
    let attr_name = node_text(target, lines);
    let start_line = node.start_position().row as u32 + 1;
    let end_line = node.end_position().row as u32 + 1;
    match attr_name.as_str() {
        "type" | "typep" | "opaque" => {
            let name = elixir_type_name(operand, lines)?;
            let sig = extract_signature(
                node,
                node.start_position().row,
                node.end_position(),
                lines,
                Lang::Elixir,
            );
            Some(OutlineEntry {
                kind: OutlineKind::TypeAlias,
                name,
                start_line,
                span_start_line: start_line,
                end_line,
                signature: Some(sig),
                children: Vec::new(),
                doc: None,
            })
        }
        "callback" | "macrocallback" => {
            let name = elixir_callback_name(operand, lines)?;
            let sig = extract_signature(
                node,
                node.start_position().row,
                node.end_position(),
                lines,
                Lang::Elixir,
            );
            Some(OutlineEntry {
                kind: OutlineKind::Function,
                name,
                start_line,
                span_start_line: start_line,
                end_line,
                signature: Some(sig),
                children: Vec::new(),
                doc: None,
            })
        }
        _ => None,
    }
}

/// Extract the first argument text from an Elixir call node.
/// For `defmodule Foo.Bar do ... end`, returns `"Foo.Bar"`.
fn elixir_first_arg_text(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let args = super::treesitter::elixir_arguments(node)?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.is_named() {
            return Some(node_text(child, lines));
        }
    }
    None
}

/// Extract function name from an Elixir `def`/`defp` call node.
///
/// For `def greet(name) do ... end`, the AST is:
///   call[target=def] → arguments → call[target=greet] → arguments → ...
/// For `def greet(name), do: ...` (keyword form), same structure.
fn elixir_func_name(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let args = super::treesitter::elixir_arguments(node)?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        return super::treesitter::elixir_extract_func_head_name(child, lines);
    }
    None
}

/// Extract type name from an Elixir `@type` call.
/// For `@type t :: %{...}`, the call operand is `type t :: %{...}`,
/// and we extract `t` from the first argument.
fn elixir_type_name(call: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let args = super::treesitter::elixir_arguments(call)?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        // `type t :: ...` → binary_operator with left=identifier
        if child.kind() == "binary_operator" {
            if let Some(left) = child.child_by_field_name("left") {
                // left may be a call like `t()` or an identifier `t`
                if left.kind() == "call" {
                    if let Some(target) = left.child_by_field_name("target") {
                        return Some(node_text(target, lines));
                    }
                }
                return Some(node_text(left, lines));
            }
        }
        // Bare identifier
        if child.kind() == "identifier" {
            return Some(node_text(child, lines));
        }
    }
    None
}

/// Extract callback name from an Elixir `@callback` call.
/// For `@callback handle_event(event :: term()) :: :ok`, the call operand is
/// `callback handle_event(...) :: :ok`. The arguments contain a `binary_operator`
/// with `::`, whose left side is a `call` with target = the callback name.
fn elixir_callback_name(call: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let args = super::treesitter::elixir_arguments(call)?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        if child.kind() == "binary_operator" {
            // `handle_event(...) :: return_type` → left is the function head
            if let Some(left) = child.child_by_field_name("left") {
                return super::treesitter::elixir_extract_func_head_name(left, lines);
            }
        }
        // Bare callback without return type spec (unlikely but handle it)
        return super::treesitter::elixir_extract_func_head_name(child, lines);
    }
    None
}

/// Collect child entries from an Elixir module/protocol/impl `do_block`.
///
/// This intentionally includes `use`/`alias`/`import`/`require` as import entries
/// inside module outlines. In Elixir these are structural — `use GenServer` injects
/// callbacks, `alias Foo.Bar` affects name resolution — so they provide useful
/// context alongside function definitions.
fn elixir_collect_children(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Vec<OutlineEntry> {
    let mut cursor = node.walk();

    // Find the do_block child.
    let Some(do_block) = node.children(&mut cursor).find(|c| c.kind() == "do_block") else {
        return Vec::new();
    };

    let mut cursor = do_block.walk();
    collect_sibling_entries(
        do_block.children(&mut cursor),
        lines,
        lang,
        depth,
        all_signatures,
    )
}

/// Extract @doc or @moduledoc text from the previous sibling of an Elixir definition.
///
/// In Elixir, `@doc "text"` is a `unary_operator` node. We check if the
/// previous sibling is such a node and extract the string content.
fn elixir_extract_doc(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let prev = node.prev_sibling()?;
    if prev.kind() != "unary_operator" {
        return None;
    }
    let operand = prev.child_by_field_name("operand")?;
    if operand.kind() != "call" {
        return None;
    }
    let target = operand.child_by_field_name("target")?;
    let attr = node_text(target, lines);
    if attr != "doc" && attr != "moduledoc" {
        return None;
    }
    // Get the doc argument — use tree-sitter node types to handle all forms:
    //   `@doc "text"`           → string node
    //   `@doc """heredoc"""`    → string node (multi-line)
    //   `@doc ~S"""sigil"""`    → sigil node
    //   `@doc ~s"""sigil"""`    → sigil node
    //   `@doc false`            → boolean node (suppress docs)
    let args = super::treesitter::elixir_arguments(operand)?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if !child.is_named() {
            continue;
        }
        match child.kind() {
            // `@doc false` suppresses documentation
            "boolean" => return None,
            // Regular string (`"text"`, `"""heredoc"""`) or sigil (`~S"""..."""`, `~s"""..."""`)
            "string" | "sigil" => {
                return elixir_extract_doc_string(child, lines);
            }
            _ => {}
        }
    }
    None
}

/// Extract the first meaningful line from an Elixir doc string or sigil node.
///
/// For single-line strings (`"text"`), returns the content without quotes.
/// For heredocs/sigils (`"""..."""`, `~S"""..."""`), returns the first
/// non-empty content line. Uses tree-sitter source lines rather than
/// fragile string trimming.
fn elixir_extract_doc_string(node: tree_sitter::Node, lines: &[&str]) -> Option<String> {
    let start_row = node.start_position().row;
    let end_row = node.end_position().row;

    if start_row == end_row {
        // Single-line: `"text"` or `~s"text"` — strip delimiters and sigil prefix
        let mut text = node_text(node, lines);
        // Strip sigil prefix (~s, ~S, etc.) if present
        if text.starts_with('~') && text.len() >= 2 {
            text = text[2..].to_string();
        }
        let trimmed = text.trim_matches('"').trim();
        if trimmed.is_empty() {
            return None;
        }
        return Some(trimmed.to_string());
    }

    // Multi-line (heredoc or sigil): scan interior lines for first non-empty content
    for row in (start_row + 1)..end_row {
        if row >= lines.len() {
            break;
        }
        let line = lines[row].trim();
        if !line.is_empty() && line != "\"\"\"" {
            return Some(line.to_string());
        }
    }
    None
}

pub(crate) fn bash_special_outline(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    _depth: usize,
    all_signatures: bool,
) -> Option<OutlineEntry> {
    let name = match node.kind() {
        "variable_assignment" => assignment_name(node, lines).unwrap_or_else(|| "<var>".into()),
        "declaration_command" => {
            let mut cursor = node.walk();
            let found = node
                .children(&mut cursor)
                .find_map(|child| match child.kind() {
                    "variable_assignment" => assignment_name(child, lines),
                    "variable_name" => Some(node_text(child, lines)),
                    _ => None,
                });
            found?
        }
        _ => return None,
    };
    Some(OutlineEntry {
        kind: OutlineKind::Variable,
        name,
        start_line: node.start_position().row as u32 + 1,
        span_start_line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
        signature: all_signatures.then(|| {
            extract_signature(
                node,
                node.start_position().row,
                node.end_position(),
                lines,
                lang,
            )
        }),
        children: Vec::new(),
        doc: extract_doc(node, lines),
    })
}

pub(crate) fn elixir_special_outline(
    node: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    depth: usize,
    all_signatures: bool,
) -> Option<OutlineEntry> {
    match node.kind() {
        "call" => elixir_call_to_entry(node, lines, lang, depth, all_signatures),
        "unary_operator" => elixir_attr_to_entry(node, lines),
        _ => None,
    }
}

pub(crate) fn bash_import_source(text: &str) -> String {
    let trimmed = text.trim().trim_end_matches(';');
    let after = trimmed
        .strip_prefix("source")
        .or_else(|| trimmed.strip_prefix('.'))
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(trimmed, str::trim_start);
    if after.contains('$') {
        return String::new();
    }
    after
        .trim_matches(|character| character == '"' || character == '\'')
        .to_string()
}

pub(crate) fn elixir_import_source(text: &str) -> String {
    let trimmed = text.trim().trim_end_matches(';');
    for prefix in ["use ", "import ", "alias ", "require "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.split(',').next().unwrap_or(rest).trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Extract the source module name from an import statement text.
/// Handles: `use std::fs;` → `std::fs`, `import X from "react"` → `react`,
/// `from collections import X` → `collections`
///
/// The `lang` parameter is needed to disambiguate `use` (Rust path vs Elixir module)
/// and `import` (JS/TS `from` syntax vs Elixir/Python/Go bare module name).
pub(crate) fn extract_import_source(text: &str, lang: Option<crate::types::Lang>) -> String {
    if let Some(source) =
        lang.and_then(|language| crate::lang::spec::spec(language).policy.import_source)
    {
        return source(text);
    }
    let trimmed = text.trim().trim_end_matches(';');

    // Rust: `use foo::bar` → `foo::bar`
    if let Some(rest) = trimmed.strip_prefix("use ") {
        return rest
            .split('{')
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_end_matches("::")
            .to_string();
    }

    // JS/TS: `import ... from "source"` or `import "source"`
    if trimmed.starts_with("import") {
        if let Some(from_pos) = trimmed.find("from ") {
            let source = &trimmed[from_pos + 5..];
            return source
                .trim()
                .trim_matches(|c| c == '"' || c == '\'' || c == ';')
                .to_string();
        }
        // Direct import: `import "source"`
        let after = trimmed.strip_prefix("import ").unwrap_or("");
        return after
            .trim()
            .trim_matches(|c| c == '"' || c == '\'' || c == ';')
            .to_string();
    }

    // Python: `from module import ...` or `import module`
    if let Some(rest) = trimmed.strip_prefix("from ") {
        return rest.split_whitespace().next().unwrap_or("").to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("import ") {
        return rest.split_whitespace().next().unwrap_or("").to_string();
    }

    // C/C++: #include "file.h" or #include <header>
    if let Some(rest) = trimmed.strip_prefix("#include") {
        return rest.trim().to_string(); // preserves quotes/angles for external detection
    }

    // Go: `import "source"` — already handled above via "import"
    // Fallback: first meaningful token
    trimmed
        .split_whitespace()
        .last()
        .unwrap_or(trimmed)
        .to_string()
}

fn parse_outline(content: &str, lang: Lang) -> Option<(tree_sitter::Tree, Vec<&str>)> {
    let ts_lang = outline_language(lang)?;
    let tree = super::treesitter::parse_source(content, &ts_lang)?;
    Some((tree, content.lines().collect()))
}

pub(crate) fn is_path_line_entry_kind(kind: OutlineKind) -> bool {
    matches!(
        kind,
        OutlineKind::Function
            | OutlineKind::Class
            | OutlineKind::Struct
            | OutlineKind::Interface
            | OutlineKind::TypeAlias
            | OutlineKind::Enum
            | OutlineKind::Module
            | OutlineKind::TestSuite
            | OutlineKind::TestCase
    )
}

/// Return whether `entry` is a callable, type, or container path-line target.
///
/// Path-line and edit-block anchors intentionally ignore imports, exports,
/// variables, and other non-block outline entries.
fn owns_path_line(entry: &OutlineEntry, line: u32) -> bool {
    is_path_line_entry_kind(entry.kind) && (entry.span_start_line..=entry.end_line).contains(&line)
}

/// Get structured outline entries for file content.
pub fn get_outline_entries(content: &str, lang: Lang) -> Vec<OutlineEntry> {
    let Some((tree, lines)) = parse_outline(content, lang) else {
        return Vec::new();
    };
    walk_top_level(tree.root_node(), &lines, lang)
}

/// Parse once and return every callable, type, or container entry.
///
/// Entries are deepest-first and flattened. Transparent wrappers replace their
/// inner declaration entry structurally, so distinct declarations stay distinct.
pub(crate) fn get_deep_outline_entries(content: &str, lang: Lang) -> Vec<OutlineEntry> {
    let Some((tree, lines)) = parse_outline(content, lang) else {
        return Vec::new();
    };
    deep_outline_entries(tree.root_node(), &lines, lang)
}

/// Parse the full declaration tree for consumers that need deep parent/sibling context.
/// The regular outline remains shallow for display stability.
pub(crate) fn get_deep_outline_tree(content: &str, lang: Lang) -> Vec<OutlineEntry> {
    let Some(ts_lang) = outline_language(lang) else {
        return Vec::new();
    };
    let Some(tree) = super::treesitter::parse_source(content, &ts_lang) else {
        return Vec::new();
    };
    deep_outline_tree_from_tree(content, lang, &tree)
}

pub(crate) fn deep_outline_tree_from_tree(
    content: &str,
    lang: Lang,
    tree: &tree_sitter::Tree,
) -> Vec<OutlineEntry> {
    let lines: Vec<_> = content.lines().collect();
    let mut located = Vec::new();
    collect_located_entries(tree.root_node(), &lines, lang, &mut located);
    let mut flat = deep_outline_entries(tree.root_node(), &lines, lang);
    reconcile_semantic_spans(&mut located, &mut flat);
    build_located_tree(located)
}

struct LocatedEntry {
    start_byte: usize,
    end_byte: usize,
    entry: OutlineEntry,
    children: Vec<OutlineEntry>,
}

fn collect_located_entries(
    root: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    entries: &mut Vec<LocatedEntry>,
) {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if is_transparent_declaration_wrapper(node, lang) {
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            pending.extend(children.into_iter().rev());
            continue;
        }
        if let Some(mut entry) = node_to_entry(node, lines, lang, 1, false) {
            if is_path_line_entry_kind(entry.kind) {
                entry.children.clear();
                entries.push(LocatedEntry {
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                    entry,
                    children: Vec::new(),
                });
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
}

fn reconcile_semantic_spans(entries: &mut [LocatedEntry], flat: &mut Vec<OutlineEntry>) {
    for located in entries {
        if let Some(index) = flat.iter().position(|candidate| {
            candidate.kind == located.entry.kind
                && candidate.name == located.entry.name
                && candidate.start_line == located.entry.start_line
                && candidate.end_line == located.entry.end_line
        }) {
            let candidate = flat.remove(index);
            located.entry.start_line = candidate.start_line;
            located.entry.span_start_line = candidate.span_start_line;
            located.entry.end_line = candidate.end_line;
            located.entry.signature = candidate.signature;
            located.entry.doc = candidate.doc;
        }
    }
}

fn build_located_tree(entries: Vec<LocatedEntry>) -> Vec<OutlineEntry> {
    let mut roots = Vec::new();
    let mut stack: Vec<LocatedEntry> = Vec::new();
    for located in entries {
        while stack.last().is_some_and(|parent| {
            located.start_byte < parent.start_byte || located.end_byte > parent.end_byte
        }) {
            finish_located(&mut stack, &mut roots);
        }
        stack.push(located);
    }
    while !stack.is_empty() {
        finish_located(&mut stack, &mut roots);
    }
    roots
}

fn finish_located(stack: &mut Vec<LocatedEntry>, roots: &mut Vec<OutlineEntry>) {
    let mut located = stack.pop().expect("stack is non-empty");
    located.entry.children = located.children;
    if let Some(parent) = stack.last_mut() {
        parent.children.push(located.entry);
    } else {
        roots.push(located.entry);
    }
}

pub(crate) fn deep_outline_entries(
    root: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
) -> Vec<OutlineEntry> {
    let mut entries = Vec::new();
    collect_deep_outline_entries(root, lines, lang, &mut entries);
    entries
}

fn collect_deep_outline_entries(
    root: tree_sitter::Node,
    lines: &[&str],
    lang: Lang,
    entries: &mut Vec<OutlineEntry>,
) {
    let mut pending = vec![(root, false)];
    while let Some((node, expanded)) = pending.pop() {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        if expanded {
            for mut entry in collect_sibling_entries(children.into_iter(), lines, lang, 1, false) {
                if is_path_line_entry_kind(entry.kind) {
                    entry.children.clear();
                    entries.push(entry);
                }
            }
            continue;
        }

        pending.push((node, true));
        let mut traversal_children = Vec::new();
        for child in children {
            if is_transparent_declaration_wrapper(child, lang) {
                let mut wrapper_cursor = child.walk();
                traversal_children.extend(wrapper_cursor.node().children(&mut wrapper_cursor));
            } else {
                traversal_children.push(child);
            }
        }
        pending.extend(
            traversal_children
                .into_iter()
                .rev()
                .map(|child| (child, false)),
        );
    }
}

fn get_outline_entries_and_entry(
    content: &str,
    lang: Lang,
    line: u32,
    accepts: fn(&OutlineEntry, u32) -> bool,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    let Some(ts_lang) = outline_language(lang) else {
        return (Vec::new(), None);
    };
    let Some(tree) = super::treesitter::parse_source(content, &ts_lang) else {
        return (Vec::new(), None);
    };
    outline_entries_and_entry_from_tree(content, lang, &tree, line, accepts)
}

fn outline_entries_and_entry_from_tree(
    content: &str,
    lang: Lang,
    tree: &tree_sitter::Tree,
    line: u32,
    accepts: fn(&OutlineEntry, u32) -> bool,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    let lines: Vec<_> = content.lines().collect();
    let root = tree.root_node();
    let entry = deep_outline_entries(root, &lines, lang)
        .into_iter()
        .find(|entry| accepts(entry, line));
    (walk_top_level(root, &lines, lang), entry)
}

pub(crate) fn get_outline_entries_and_entry_at_line(
    content: &str,
    lang: Lang,
    line: u32,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    get_outline_entries_and_entry(content, lang, line, owns_path_line)
}

pub(crate) fn outline_entries_and_entry_at_line_from_tree(
    content: &str,
    lang: Lang,
    tree: &tree_sitter::Tree,
    line: u32,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    outline_entries_and_entry_from_tree(content, lang, tree, line, owns_path_line)
}

/// Parse once, return the shallow outline, and resolve the deepest converted
/// declaration with the requested name and canonical start line. When provided,
/// `semantic_end` distinguishes declarations that share both values. If no
/// name-matching entry exists, retain the deepest exact identity so callers can
/// perform explicit moved-name recovery.
pub(crate) fn get_outline_entries_and_entry_by_name_at_start_line(
    content: &str,
    lang: Lang,
    name: &str,
    line: u32,
    semantic_end: Option<u32>,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    let Some(ts_lang) = outline_language(lang) else {
        return (Vec::new(), None);
    };
    let Some(tree) = super::treesitter::parse_source(content, &ts_lang) else {
        return (Vec::new(), None);
    };
    outline_entries_and_entry_by_name_from_tree(content, lang, &tree, name, line, semantic_end)
}

pub(crate) fn outline_entries_and_entry_by_name_from_tree(
    content: &str,
    lang: Lang,
    tree: &tree_sitter::Tree,
    name: &str,
    line: u32,
    semantic_end: Option<u32>,
) -> (Vec<OutlineEntry>, Option<OutlineEntry>) {
    let lines: Vec<_> = content.lines().collect();
    let root = tree.root_node();
    let mut deep_entries = deep_outline_entries(root, &lines, lang);
    let matches_identity = |entry: &OutlineEntry| {
        entry.start_line == line && semantic_end.is_none_or(|end| entry.end_line == end)
    };
    let entry_index = deep_entries
        .iter()
        .position(|entry| entry.name == name && matches_identity(entry))
        .or_else(|| deep_entries.iter().position(matches_identity));
    let entry = entry_index.map(|index| deep_entries.swap_remove(index));
    (walk_top_level(root, &lines, lang), entry)
}

/// Resolve one raw tree-sitter definition match against a converted entry from
/// the same parsed tree. Normal definitions use name/range identity; synthetic
/// implementation matches use their explicit trait/interface target.
pub(crate) fn find_entry_for_definition<'a>(
    entries: &'a [OutlineEntry],
    name: Option<&str>,
    line: u32,
    raw_range: (u32, u32),
    impl_target: Option<&str>,
) -> Option<&'a OutlineEntry> {
    entries.iter().find(|entry| {
        entry.end_line == raw_range.1
            && converted_definition_entry_matches(entry, name, line, impl_target)
    })
}

fn converted_definition_entry_matches(
    entry: &OutlineEntry,
    name: Option<&str>,
    line: u32,
    impl_target: Option<&str>,
) -> bool {
    if !(entry.span_start_line..=entry.end_line).contains(&line) {
        return false;
    }
    if impl_target.is_some() {
        return name
            .and_then(|name| name.split_once(" implements ").map(|(class, _)| class))
            .is_none_or(|class| entry.name == class);
    }
    name.is_some_and(|name| entry.name == name)
}

/// First outline entry named `name` (depth-first pre-order), returning its
/// 1-based inclusive semantic ownership span. This is the single canonical
/// symbol-walk shared by the `#symbol` read selector and block-anchor
/// resolution.
pub fn find_entry_by_name(entries: &[OutlineEntry], name: &str) -> Option<(u32, u32)> {
    for e in entries {
        if e.name == name {
            return Some((e.span_start_line, e.end_line));
        }
        if let Some(hit) = find_entry_by_name(&e.children, name) {
            return Some(hit);
        }
    }
    None
}

/// First outline entry whose canonical display/search anchor is `start_line`,
/// returning the full entry so consumers can choose its semantic span.
pub fn find_entry_by_start_line(
    entries: &[OutlineEntry],
    start_line: u32,
) -> Option<&OutlineEntry> {
    for entry in entries {
        if entry.start_line == start_line {
            return Some(entry);
        }
        if let Some(found) = find_entry_by_start_line(&entry.children, start_line) {
            return Some(found);
        }
    }
    None
}

/// Deep outline tree of `content` in the language of `path`, or `None` when
/// `path` has no code grammar. A `tree` already parsed from `content` skips
/// the parse.
pub(crate) fn deep_outline_for_path(
    path: &std::path::Path,
    content: &str,
    tree: Option<&tree_sitter::Tree>,
) -> Option<Vec<OutlineEntry>> {
    let crate::types::FileType::Code(lang) = super::detect_file_type(path) else {
        return None;
    };
    Some(match tree {
        Some(tree) => deep_outline_tree_from_tree(content, lang, tree),
        None => get_deep_outline_tree(content, lang),
    })
}

/// The innermost path-line entry whose span holds every line of
/// `first..=last`. The walk descends only into entries that hold the lines.
/// The deepest entry wins, and the first in source order wins a tie.
pub(crate) fn innermost_entry(
    entries: &[OutlineEntry],
    first: u32,
    last: u32,
) -> Option<&OutlineEntry> {
    let mut pending: Vec<(&OutlineEntry, usize)> =
        entries.iter().rev().map(|entry| (entry, 0)).collect();
    let mut best: Option<(usize, &OutlineEntry)> = None;
    while let Some((entry, depth)) = pending.pop() {
        if !is_path_line_entry_kind(entry.kind) {
            continue;
        }
        if entry.span_start_line <= first && last <= entry.end_line {
            if best.is_none_or(|(best_depth, _)| depth > best_depth) {
                best = Some((depth, entry));
            }
            pending.extend(entry.children.iter().rev().map(|child| (child, depth + 1)));
        }
    }
    best.map(|(_, entry)| entry)
}

/// Kinds whose body holds other definitions, so a line between two members
/// is a clean place to stop.
fn is_container(kind: OutlineKind) -> bool {
    matches!(
        kind,
        OutlineKind::Class
            | OutlineKind::Struct
            | OutlineKind::Interface
            | OutlineKind::Enum
            | OutlineKind::Module
            | OutlineKind::TestSuite
    )
}

/// The span of the construct that a stop after `line` cuts in two, or `None`
/// when `line` and `line + 1` do not lie inside one construct. A stop between
/// two members of a class or impl does not cut it. A module never counts:
/// Python's whole-file root parses as one, and a module body is a member list.
pub(crate) fn cut_construct(entries: &[OutlineEntry], line: u32) -> Option<(u32, u32)> {
    let entry = innermost_entry(entries, line, line.checked_add(1)?)?;
    if entry.kind == OutlineKind::Module || (is_container(entry.kind) && !entry.children.is_empty())
    {
        return None;
    }
    Some((entry.span_start_line, entry.end_line))
}

#[cfg(test)]
mod construct_tests {
    use std::path::Path;

    use super::{cut_construct, deep_outline_for_path, innermost_entry};

    const RUST: &str = "\
struct Point {
    x: i32,
    y: i32,
}

impl Point {
    fn a(&self) -> i32 {
        self.x
    }

    fn b(&self) -> i32 {
        self.y
    }
}

fn tail() {}
";

    fn rust_outline() -> Vec<crate::types::OutlineEntry> {
        deep_outline_for_path(Path::new("p.rs"), RUST, None).expect("rust has a grammar")
    }

    #[test]
    fn innermost_entry_holds_every_line_of_the_span() {
        let entries = rust_outline();
        let name = |first, last| innermost_entry(&entries, first, last).map(|e| e.name.as_str());
        assert_eq!(name(8, 8), Some("a"), "a line inside a method");
        assert_eq!(name(7, 9), Some("a"), "the whole method");
        assert_eq!(name(9, 11), Some("impl Point"), "a span across two methods");
        assert_eq!(name(4, 6), None, "a span across two top-level items");
        assert_eq!(name(16, 16), Some("tail"));
        assert_eq!(name(5, 5), None, "a blank line between items");
    }

    #[test]
    fn files_without_a_grammar_have_no_outline() {
        assert!(deep_outline_for_path(Path::new("notes.txt"), RUST, None).is_none());
    }

    #[test]
    fn cut_construct_names_the_innermost_cut_definition() {
        let entries = rust_outline();
        assert_eq!(cut_construct(&entries, 2), Some((1, 4)), "struct body");
        assert_eq!(cut_construct(&entries, 7), Some((7, 9)), "method body");
        assert_eq!(cut_construct(&entries, 10), None, "between methods");
        assert_eq!(cut_construct(&entries, 4), None, "after the struct");
        assert_eq!(cut_construct(&entries, 15), None, "last line");
    }

    #[test]
    fn python_root_module_is_not_a_construct() {
        let source = "a = 1\nb = 2\nc = 3\n";
        let entries = deep_outline_for_path(Path::new("m.py"), source, None).unwrap();
        assert_eq!(cut_construct(&entries, 1), None);
    }
}

#[cfg(test)]
mod markdown_helper_tests {
    use super::{heading_level, heading_text, parse_markdown};

    /// Walk the tree and collect every `atx_heading`/`setext_heading` node.
    fn collect_headings(tree: &tree_sitter::Tree) -> Vec<tree_sitter::Node<'_>> {
        let mut out = Vec::new();
        let mut cursor = tree.walk();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "atx_heading" | "setext_heading") {
                out.push(node);
            }
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }
        out.sort_by_key(|n| n.start_position().row);
        out
    }

    #[test]
    fn parse_returns_block_tree_with_sections() {
        let src = "# Top\n\ncontent\n\n## Sub\n\nmore\n";
        let tree = parse_markdown(src).unwrap();
        let root = tree.root_node();
        assert_eq!(root.kind(), "document");
        // The document contains at least one section node.
        let mut cursor = root.walk();
        let has_section = root.children(&mut cursor).any(|c| c.kind() == "section");
        assert!(has_section, "expected document to contain section children");
    }

    #[test]
    fn fenced_code_blocks_do_not_emit_headings() {
        // The whole point: a `# foo` inside a fenced code block must NOT be
        // parsed as an atx_heading. The hand-rolled scanners had to track
        // fence state manually; the AST does this for free.
        let src = "# Real\n\n```python\n# fake heading\nprint('x')\n```\n\n## Also Real\n";
        let tree = parse_markdown(src).unwrap();
        let headings = collect_headings(&tree);
        let lines: Vec<&str> = src.lines().collect();
        let texts: Vec<String> = headings.iter().map(|n| heading_text(*n, &lines)).collect();
        assert_eq!(texts, vec!["Real".to_string(), "Also Real".to_string()]);
    }

    #[test]
    fn tilde_fences_are_recognised() {
        let src = "# Real\n\n~~~\n# inside tilde fence\n~~~\n\n## Other\n";
        let tree = parse_markdown(src).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let headings = collect_headings(&tree);
        let texts: Vec<String> = headings.iter().map(|n| heading_text(*n, &lines)).collect();
        assert_eq!(texts, vec!["Real".to_string(), "Other".to_string()]);
    }

    #[test]
    fn level_extraction_covers_h1_through_h6() {
        let src = "# A\n\n## B\n\n### C\n\n#### D\n\n##### E\n\n###### F\n";
        let tree = parse_markdown(src).unwrap();
        let headings = collect_headings(&tree);
        let levels: Vec<u8> = headings.iter().filter_map(|n| heading_level(*n)).collect();
        assert_eq!(levels, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn trailing_atx_close_hashes_are_stripped() {
        let src = "## Foo ##\n";
        let tree = parse_markdown(src).unwrap();
        let lines: Vec<&str> = src.lines().collect();
        let headings = collect_headings(&tree);
        assert_eq!(heading_text(headings[0], &lines), "Foo");
    }
}

#[cfg(test)]
mod bash_outline_tests {
    use super::{extract_import_source, get_outline_entries};
    use crate::search::callees::extract_callee_names;
    use crate::types::{Lang, OutlineKind};

    // Fixture covering both function syntaxes, top-level vars, and a nested local.
    const BASH_FIXTURE: &str = r#"MY_CONST=hello
DEBUG_MODE=0

greet() { echo "hi $1"; }

function cleanup {
    rm -f /tmp/x
}

main() {
    greet world
    cleanup
    local y=1
}
"#;

    #[test]
    fn bash_outline_functions_and_vars() {
        let entries = get_outline_entries(BASH_FIXTURE, Lang::Bash);

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

        // All three functions must appear
        assert!(
            names.contains(&"greet"),
            "expected greet in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"cleanup"),
            "expected cleanup in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"main"),
            "expected main in outline, got: {names:?}"
        );

        // Top-level variables must appear
        assert!(
            names.contains(&"MY_CONST"),
            "expected MY_CONST in outline, got: {names:?}"
        );
        assert!(
            names.contains(&"DEBUG_MODE"),
            "expected DEBUG_MODE in outline, got: {names:?}"
        );

        // Functions must have Function kind
        for fname in &["greet", "cleanup", "main"] {
            let entry = entries.iter().find(|e| e.name == *fname).unwrap();
            assert_eq!(
                entry.kind,
                OutlineKind::Function,
                "{fname} should be OutlineKind::Function"
            );
        }

        // Variables must have Variable kind
        for vname in &["MY_CONST", "DEBUG_MODE"] {
            let entry = entries.iter().find(|e| e.name == *vname).unwrap();
            assert_eq!(
                entry.kind,
                OutlineKind::Variable,
                "{vname} should be OutlineKind::Variable"
            );
        }

        // Nested `local y=1` must NOT appear at the top level
        assert!(
            !names.contains(&"y"),
            "nested local 'y' must not appear in top-level outline, got: {names:?}"
        );
    }

    #[test]
    fn go_outline_names_const_and_var_declarations() {
        let src =
            "package x\n\nvar GlobalVar = 1\nconst MaxRetries = 3\nconst (\n\tA = 1\n\tB = 2\n)\n";
        let entries = get_outline_entries(src, Lang::Go);
        let mut got = Vec::new();
        for entry in &entries {
            got.push((entry.kind, entry.name.as_str(), entry.start_line));
        }
        assert_eq!(
            got,
            vec![
                (OutlineKind::Variable, "GlobalVar", 3),
                (OutlineKind::Constant, "MaxRetries", 4),
                (OutlineKind::Constant, "A", 5),
            ]
        );
    }

    #[test]
    fn bash_callee_names_for_main() {
        // Derive main's range from the outline so the test can't silently drift
        // if the fixture is edited.
        let main = get_outline_entries(BASH_FIXTURE, Lang::Bash)
            .into_iter()
            .find(|e| e.name == "main")
            .expect("main must be in the outline");
        let names = extract_callee_names(
            BASH_FIXTURE,
            Lang::Bash,
            Some((main.start_line, main.end_line)),
        );

        assert!(
            names.contains(&"greet".to_string()),
            "expected greet as callee, got: {names:?}"
        );
        assert!(
            names.contains(&"cleanup".to_string()),
            "expected cleanup as callee, got: {names:?}"
        );
        // echo is called inside greet, outside main's range, so it is absent here.
    }

    #[test]
    fn bash_outline_surfaces_declarations_and_hyphenated_names() {
        // export/declare/readonly declarations must surface (the common config
        // pattern), and hyphenated function names must be captured whole.
        let src = "export E_VAR=1\n\
                   declare -r D_VAR=2\n\
                   readonly R_VAR=3\n\
                   deploy-app() { :; }\n";
        let entries = get_outline_entries(src, Lang::Bash);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

        for v in ["E_VAR", "D_VAR", "R_VAR"] {
            let e = entries
                .iter()
                .find(|e| e.name == v)
                .unwrap_or_else(|| panic!("{v} should be outlined, got: {names:?}"));
            assert_eq!(e.kind, OutlineKind::Variable, "{v} should be a Variable");
        }
        let dep = entries
            .iter()
            .find(|e| e.name == "deploy-app")
            .unwrap_or_else(|| panic!("deploy-app should be outlined whole, got: {names:?}"));
        assert_eq!(dep.kind, OutlineKind::Function);
    }

    #[test]
    fn bash_extract_import_source_source_keyword() {
        let line = "source ./lib/utils.sh";
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./lib/utils.sh");
    }

    #[test]
    fn bash_extract_import_source_dot_keyword() {
        let line = ". ./config.sh";
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./config.sh");
    }

    #[test]
    fn bash_extract_import_source_quoted() {
        let line = r#"source "./lib/helpers.sh""#;
        let result = extract_import_source(line, Some(Lang::Bash));
        assert_eq!(result, "./lib/helpers.sh");
    }

    #[test]
    fn bash_extract_import_source_variable_expanded_returns_empty() {
        let line = r#"source "$DIR/lib.sh""#;
        let result = extract_import_source(line, Some(Lang::Bash));
        assert!(
            result.is_empty(),
            "variable-expanded source should return empty, got: {result:?}"
        );
    }

    #[test]
    fn bash_subscript_assignment_surfaces_base_name() {
        // `ARR[0]=hello` should appear as `ARR` (Variable), not `ARR[0]`.
        let entries = get_outline_entries("ARR[0]=hello\n", Lang::Bash);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"ARR"),
            "expected ARR in outline, got: {names:?}"
        );
        assert!(
            !names.contains(&"ARR[0]"),
            "ARR[0] must not appear verbatim in outline, got: {names:?}"
        );
        let entry = entries.iter().find(|e| e.name == "ARR").unwrap();
        assert_eq!(
            entry.kind,
            OutlineKind::Variable,
            "ARR should be OutlineKind::Variable"
        );
    }

    #[test]
    fn bash_extract_import_source_tab_separated() {
        // `source\t./lib.sh` (tab separator) must be parsed correctly.
        let result = extract_import_source("source\t./lib/utils.sh", Some(Lang::Bash));
        assert_eq!(result, "./lib/utils.sh");
    }
}

#[cfg(test)]
mod signature_tests {
    use super::signature_entries;
    use crate::types::Lang;

    #[test]
    fn headers_stop_at_language_body_nodes() {
        let cases = [
            (
                Lang::JavaScript,
                "function App({ title }, o = {}) { paint(); }",
                "App",
                "function App({ title }, o = {})",
            ),
            (
                Lang::Rust,
                "fn f(a: [u8; { 1 }]) -> [u8; { 2 }] { a }",
                "f",
                "fn f(a: [u8; { 1 }]) -> [u8; { 2 }]",
            ),
            (
                Lang::Rust,
                "#[inline] pub fn fast() { work() }",
                "fast",
                "#[inline] pub fn fast()",
            ),
            (
                Lang::C,
                "static struct { int x; } g(void) { return y; }",
                "g",
                "static struct { int x; } g(void)",
            ),
            (
                Lang::Go,
                "package p\nfunc put(v interface{}) struct{ A int } { return x }",
                "put",
                "func put(v interface{}) struct{ A int }",
            ),
            (
                Lang::Python,
                "def f(a = {}, b: int = 1) -> dict[str, int]: return {}",
                "f",
                "def f(a = {}, b: int = 1) -> dict[str, int]",
            ),
            (
                Lang::Scala,
                "def one(a: Int): Int = a",
                "one",
                "def one(a: Int): Int",
            ),
            (
                Lang::Ruby,
                "def app=(base)\n  @app = base\nend",
                "app=",
                "def app=(base)",
            ),
            (Lang::Ruby, "def sum(a) = a + 1", "sum", "def sum(a)"),
            (
                Lang::CSharp,
                "class A { int Run(string s = \"{\") => 1; }",
                "Run",
                "int Run(string s = \"{\")",
            ),
            (
                Lang::CSharp,
                "class A { public int Q { get; set; } = 1; }",
                "Q",
                "public int Q",
            ),
            (
                Lang::Php,
                "<?php\nclass A { function run($o = '{'): array { return []; } }",
                "run",
                "function run($o = '{'): array",
            ),
            (
                Lang::Swift,
                "class A { func run(o: () -> Void = {}, b: Int) -> Int { 1 } }",
                "run",
                "func run(o: () -> Void = {}, b: Int) -> Int",
            ),
            (
                Lang::Kotlin,
                "class A { fun run(a: () -> Unit = {}, b: Int): Int = 1 }",
                "run",
                "fun run(a: () -> Unit = {}, b: Int): Int",
            ),
            (
                Lang::Kotlin,
                "val sink by lazy(NONE) {\n  make()\n}\n",
                "sink",
                "val sink by lazy(NONE)",
            ),
            (
                Lang::Elixir,
                "defmodule A do\n  def put(%{state: s}, k \\\\ %{}) when k in 1..2 do k end\nend",
                "put",
                "def put(%{state: s}, k \\\\ %{}) when k in 1..2",
            ),
            (
                Lang::Elixir,
                "def one(%{a: b}), do: {b}",
                "one",
                "def one(%{a: b})",
            ),
            (
                Lang::Elixir,
                "defdelegate two(a), to: B",
                "two",
                "defdelegate two(a), to: B",
            ),
            (Lang::Bash, "a() { b; }; c() ( d )", "c", "c()"),
        ];
        for (lang, src, name, expected) in cases {
            let entries = signature_entries(src, lang, None);
            let entry = entries
                .iter()
                .flat_map(|entry| std::iter::once(entry).chain(&entry.children))
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("{lang:?}: {name:?} absent from {entries:?}"));
            assert_eq!(
                entry.signature.as_deref(),
                Some(expected),
                "{lang:?}: {src}"
            );
        }
    }

    #[test]
    fn multiline_header_drops_comments_but_not_comment_tokens_in_strings() {
        let src = "def f(\r\n    # line comment\r\n    marker = \"#\",\r\n) -> str:\r\n    return marker\r\n";
        let entries = signature_entries(src, Lang::Python, None);
        assert_eq!(
            entries[0].signature.as_deref(),
            Some("def f(marker = \"#\") -> str")
        );
    }

    #[test]
    fn long_header_keeps_unicode_boundaries_and_return_type() {
        let params = "é".repeat(90);
        let src = format!("fn f({params}: u8) -> Result<Answer, Error> {{ todo!() }}");
        let entries = signature_entries(&src, Lang::Rust, None);
        let signature = entries[0].signature.as_deref().unwrap();
        assert!(signature.len() <= 120, "{signature}");
        assert!(signature.starts_with("fn f(é"), "{signature}");
        assert!(signature.contains(" … "), "{signature}");
        assert!(
            signature.ends_with("-> Result<Answer, Error>"),
            "{signature}"
        );
    }
}

#[cfg(test)]
mod semantic_span_tests {
    use super::get_outline_entries;
    use crate::types::{Lang, OutlineKind};

    #[test]
    fn python_decorators_and_continued_headers_keep_canonical_anchor() {
        let source = "class Handler:\n\
                      \u{20}   @logged\n\
                      \u{20}   async \\\n\
                      \u{20}   def blocked(self) -> bool:\n\
                      \u{20}       return True\n";
        let entries = get_outline_entries(source, Lang::Python);
        let handler = entries
            .iter()
            .find(|entry| entry.name == "Handler")
            .expect("class should be outlined");
        let blocked = handler
            .children
            .iter()
            .find(|entry| entry.name == "blocked")
            .expect("decorated method should be outlined");

        assert_eq!(blocked.kind, OutlineKind::Function);
        assert_eq!(blocked.start_line, 4);
        assert_eq!(blocked.span_start_line, 2);
        assert_eq!(blocked.end_line, 5);
        assert_eq!(
            blocked.signature.as_deref(),
            Some("def blocked(self) -> bool")
        );
    }

    #[test]
    fn javascript_export_wrapper_keeps_inner_declaration_shape() {
        let entries = get_outline_entries("export function run() {}\n", Lang::JavaScript);
        let entry = entries
            .first()
            .expect("exported function should be outlined");
        assert_eq!(entry.kind, OutlineKind::Function);
        assert_eq!(entry.name, "run");
        assert_eq!(entry.start_line, 1);
        assert_eq!(entry.span_start_line, 1);
    }

    #[test]
    fn python_wrapper_does_not_cross_blank_or_comment_separation() {
        let source = "@first\n\
                      \n\
                      # unrelated\n\
                      @second\n\
                      def run():\n\
                          return 1\n";
        let entries = get_outline_entries(source, Lang::Python);
        let run = entries
            .iter()
            .find(|entry| entry.name == "run")
            .expect("run should be outlined");
        assert_eq!(run.start_line, 5);
        assert_eq!(run.span_start_line, 4);
    }

    #[test]
    fn annotation_bearing_languages_keep_canonical_and_semantic_lines() {
        let cases = [
            (Lang::Java, "@Deprecated\nclass Foo {}\n", "Foo", 2, 1),
            (Lang::CSharp, "[Obsolete]\nclass Foo {}\n", "Foo", 2, 1),
            (
                Lang::Kotlin,
                "@Deprecated(\"old\")\nclass Foo {}\n",
                "Foo",
                2,
                1,
            ),
            (Lang::TypeScript, "@sealed\nclass Foo {}\n", "Foo", 2, 1),
            (Lang::Tsx, "@sealed\nclass Foo {}\n", "Foo", 2, 1),
            (Lang::JavaScript, "@sealed\nclass Foo {}\n", "Foo", 2, 1),
            (
                Lang::Php,
                "<?php\n#[Attr]\nfunction run() {}\n",
                "run",
                3,
                2,
            ),
            (
                Lang::Python,
                "@logged\ndef run():\n    return 1\n",
                "run",
                2,
                1,
            ),
            (Lang::Rust, "#[inline]\nfn run() {}\n", "run", 2, 1),
            (Lang::Scala, "@deprecated\nclass Foo\n", "Foo", 2, 1),
            (
                Lang::Swift,
                "@available(*, deprecated)\nfunc run() {}\n",
                "run",
                2,
                1,
            ),
            (
                Lang::C,
                "[[nodiscard]]\nint run() { return 0; }\n",
                "run",
                2,
                1,
            ),
            (
                Lang::Cpp,
                "[[nodiscard]]\nint run() { return 0; }\n",
                "run",
                2,
                1,
            ),
        ];

        for (lang, source, name, start_line, span_start_line) in cases {
            let entries = get_outline_entries(source, lang);
            let entry = entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("{lang:?} should outline {name}"));
            assert_eq!(entry.start_line, start_line, "{lang:?} canonical line");
            assert_eq!(
                entry.span_start_line, span_start_line,
                "{lang:?} semantic line"
            );
        }
    }
    #[test]
    fn deep_outline_handles_pathological_ast_depth_iteratively() {
        let depth = 1_000;
        let source = format!(
            "void run() {{\n{}{}{}\n",
            "{\n".repeat(depth),
            "}\n".repeat(depth),
            "}\n",
        );
        let entries = super::get_deep_outline_entries(&source, Lang::C);
        assert!(entries.iter().any(|entry| entry.name == "run"));
    }

    #[test]
    fn embedded_adornments_stop_at_blank_and_comment_gaps() {
        let cases = [
            (
                Lang::C,
                "[[nodiscard]]\n\nint run() { return 0; }\n",
                "run",
                3,
                3,
            ),
            (
                Lang::Cpp,
                "[[nodiscard]]\n\nint run() { return 0; }\n",
                "run",
                3,
                3,
            ),
            (
                Lang::Java,
                "@First // unrelated\nclass Foo {}\n",
                "Foo",
                2,
                2,
            ),
            (
                Lang::CSharp,
                "[First] // unrelated\nclass Foo {}\n",
                "Foo",
                2,
                2,
            ),
            (
                Lang::Java,
                "@First\n\n// unrelated\n@Second\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::CSharp,
                "[First]\n\n/* unrelated */\n[Second]\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::Kotlin,
                "@First\n\n// unrelated\n@Second\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::Scala,
                "@First\n\n// unrelated\n@Second\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::Swift,
                "@available(*, deprecated)\n\n// unrelated\n@available(*, unavailable)\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::TypeScript,
                "@first\n\n// unrelated\n@second\nclass Foo {}\n",
                "Foo",
                5,
                4,
            ),
            (
                Lang::Php,
                "<?php\n#[First]\n\n/* unrelated */\n#[Second]\nclass Foo {}\n",
                "Foo",
                6,
                5,
            ),
        ];

        for (lang, source, name, start_line, span_start_line) in cases {
            let entry = get_outline_entries(source, lang)
                .into_iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("{lang:?} should outline {name}"));
            assert_eq!(entry.start_line, start_line, "{lang:?} keyword line");
            assert_eq!(
                entry.span_start_line, span_start_line,
                "{lang:?} should keep only contiguous adornments"
            );
        }
    }

    #[test]
    fn keyword_anchor_survives_name_on_following_line() {
        let entries = get_outline_entries("@sealed\nclass\nFoo {}\n", Lang::TypeScript);
        let entry = entries
            .iter()
            .find(|entry| entry.name == "Foo")
            .expect("split class should be outlined");
        assert_eq!(entry.start_line, 2);
        assert_eq!(entry.span_start_line, 1);
    }

    #[test]
    fn elixir_dialyzer_is_not_positional_definition_metadata() {
        let source = "defmodule M do\n\
                      @dialyzer {:nowarn_function, helper: 0}\n\
                      def run, do: :ok\n\
                      end\n";
        let entries = get_outline_entries(source, Lang::Elixir);
        let entry = super::find_entry_by_start_line(&entries, 3).expect("run should be outlined");
        assert_eq!(entry.start_line, 3);
        assert_eq!(entry.span_start_line, 3);
    }

    #[test]
    fn rust_outer_attributes_extend_only_the_next_declaration() {
        let source = "#[inline]\n\
                      #[cfg(test)]\n\
                      fn run() {}\n\
                      \n\
                      #[cold]\n\
                      // separated from the next declaration\n\
                      fn cold_run() {}\n";
        let entries = get_outline_entries(source, Lang::Rust);
        let run = entries
            .iter()
            .find(|entry| entry.name == "run")
            .expect("run should be outlined");
        let cold_run = entries
            .iter()
            .find(|entry| entry.name == "cold_run")
            .expect("cold_run should be outlined");

        assert_eq!(run.start_line, 3);
        assert_eq!(run.span_start_line, 1);
        assert_eq!(cold_run.start_line, 7);
        assert_eq!(cold_run.span_start_line, 7);
    }

    #[test]
    fn elixir_definition_metadata_is_conservative_and_contiguous() {
        let source = "@doc \"run\"\n\
                      @spec run(integer()) :: integer()\n\
                      def run(value), do: value\n\
                      @custom true\n\
                      def other, do: :ok\n\
                      @doc \"separated\"\n\
                      \n\
                      def split, do: :ok\n";
        let entries = get_outline_entries(source, Lang::Elixir);
        let run = entries
            .iter()
            .find(|entry| entry.name == "run")
            .expect("run should be outlined");
        let other = entries
            .iter()
            .find(|entry| entry.name == "other")
            .expect("other should be outlined");
        let split = entries
            .iter()
            .find(|entry| entry.name == "split")
            .expect("split should be outlined");

        assert_eq!(run.start_line, 3);
        assert_eq!(run.span_start_line, 1);
        assert_eq!(other.span_start_line, 5);
        assert_eq!(split.span_start_line, 8);
    }
}
