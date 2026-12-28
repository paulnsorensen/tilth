use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::types::{is_test_file, Match};

const VENDOR_DIRS: &[&str] = &[
    "node_modules",
    "vendor",
    "dist",
    "build",
    ".git",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "pkg",
    "out",
];

/// Sort matches by score (highest first). Deterministic: same inputs, same order.
/// Path-based scores use the path below `scope`, without changing result paths.
/// When `context` is in scope, nearby matches are boosted.
pub fn sort(matches: &mut [Match], query: &str, scope: &Path, context: Option<&Path>) {
    let ctx_parent = context
        .and_then(Path::parent)
        .and_then(|parent| parent.strip_prefix(scope).ok());
    // An enclosing package outside the scope must not affect ranking.
    let ctx_pkg_root = context
        .filter(|path| path.starts_with(scope))
        .and_then(crate::lang::package_root)
        .filter(|root| root.starts_with(scope));

    // Cache package roots for match paths — avoids repeated stat walks
    let mut pkg_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    // Capture now once so the sort comparator does not call SystemTime::now() O(n log n) times.
    let now = SystemTime::now();

    matches.sort_by(|a, b| {
        let sa = score(
            a,
            query,
            scope,
            ctx_parent,
            ctx_pkg_root,
            &mut pkg_cache,
            now,
        );
        let sb = score(
            b,
            query,
            scope,
            ctx_parent,
            ctx_pkg_root,
            &mut pkg_cache,
            now,
        );
        sb.cmp(&sa)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
}

/// Ranking function. Each match gets a score — no floating point, no randomness.
/// All boosts are positive (added), all penalties are positive (subtracted).
fn score(
    m: &Match,
    query: &str,
    scope: &Path,
    ctx_parent: Option<&Path>,
    ctx_pkg_root: Option<&Path>,
    pkg_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
    now: SystemTime,
) -> i32 {
    let mut s = 0i32;
    let scoped_path = m.path.strip_prefix(scope).ok();
    // For a single-file scope or an out-of-scope match, keep the file name only.
    let path = scoped_path
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| m.path.file_name().map(Path::new))
        .unwrap_or_else(|| Path::new(""));

    if m.is_definition {
        s += i32::from(m.def_weight) * 10;
        s += definition_name_boost(m, query);
    }
    if m.exact {
        s += 500;
    }

    s += query_intent_boost(m, query);
    s += multi_word_boost(path, &m.text, query);
    s += scope_proximity(scoped_path.unwrap_or(path)) as i32;
    s += recency(m.mtime, now) as i32;

    if m.file_lines > 0 && m.file_lines < 200 {
        s += 50;
    }

    if ctx_parent.is_some() || ctx_pkg_root.is_some() {
        s += context_proximity(
            &m.path,
            scoped_path.and_then(Path::parent),
            ctx_parent,
            ctx_pkg_root,
            pkg_cache,
        );
    }

    s += basename_boost(path, query);
    s += exported_api_boost(m);
    s -= non_code_penalty(path);
    s -= incidental_text_penalty(m, query);

    if is_test_file(path) && !looks_like_test_query(query) {
        s -= 120;
    }
    s -= fixture_penalty(path);

    // Vendor penalty (always active)
    if is_vendor_path(path) {
        s -= 200;
    }

    s
}

/// Boost matches whose file stem matches the query.
fn basename_boost(path: &Path, query: &str) -> i32 {
    if query.is_empty() {
        return 0;
    }

    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return 0;
    };
    let stem_lower = stem.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();

    if stem_lower == query_lower {
        return 500;
    }
    if stem_lower.starts_with(&query_lower)
        && stem_lower
            .as_bytes()
            .get(query_lower.len())
            .is_some_and(|&b| b == b'_' || b == b'.' || b == b'-')
    {
        return 350;
    }
    if stem_lower.ends_with(&query_lower) {
        return 250;
    }
    if stem_lower.contains(&query_lower) {
        return 180;
    }

    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if parent_name.eq_ignore_ascii_case(query) {
        return 200;
    }

    0
}

/// 0-200, closer to scope root = higher.
fn scope_proximity(path: &Path) -> u32 {
    let depth = path.components().count();
    200u32.saturating_sub(depth as u32 * 20)
}

/// Context-aware proximity boost with cached package roots.
fn context_proximity(
    match_path: &Path,
    scoped_parent: Option<&Path>,
    ctx_parent: Option<&Path>,
    ctx_pkg_root: Option<&Path>,
    pkg_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> i32 {
    let Some(scoped_parent) = scoped_parent else {
        return 0;
    };
    let mut score = 0;

    if let Some(cp) = ctx_parent {
        if scoped_parent == cp {
            score += 100;
        } else if shared_prefix_depth(cp, scoped_parent) >= 2 {
            score += 40;
        }
    }

    // Same package root (cached)
    if let Some(cp_root) = ctx_pkg_root {
        let match_dir = match match_path.parent() {
            Some(d) => d.to_path_buf(),
            None => return score,
        };
        let match_root = pkg_cache.entry(match_dir).or_insert_with_key(|dir| {
            crate::lang::package_root(dir).map(std::path::Path::to_path_buf)
        });
        if let Some(ref mr) = match_root {
            if mr == cp_root {
                score += 75;
            }
        }
    }

    score
}

fn definition_name_boost(m: &Match, query: &str) -> i32 {
    let Some(name) = m.def_name.as_deref() else {
        return 0;
    };

    let query_lower = query.to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();

    if name == query {
        220
    } else if name_lower == query_lower {
        180
    } else if m.impl_target.as_deref() == Some(query) {
        120
    } else if name_lower.starts_with(&query_lower) {
        80
    } else if name_lower.contains(&query_lower) {
        40
    } else {
        0
    }
}

fn query_intent_boost(m: &Match, query: &str) -> i32 {
    if query.is_empty() {
        return 0;
    }

    let looks_type = query.chars().next().is_some_and(char::is_uppercase);
    let looks_fn = query.chars().next().is_some_and(char::is_lowercase);
    let text = m.text.trim_start();

    if looks_type
        && (text.starts_with("struct ")
            || text.starts_with("pub struct ")
            || text.starts_with("enum ")
            || text.starts_with("pub enum ")
            || text.starts_with("trait ")
            || text.starts_with("pub trait ")
            || text.starts_with("interface ")
            || text.starts_with("export interface ")
            || text.starts_with("type ")
            || text.starts_with("export type ")
            || text.starts_with("class ")
            || text.starts_with("export class ")
            || text.starts_with("impl "))
    {
        return 90;
    }

    if looks_fn
        && (text.starts_with("fn ")
            || text.starts_with("pub fn ")
            || text.starts_with("pub(crate) fn ")
            || text.starts_with("async fn ")
            || text.starts_with("pub async fn ")
            || text.starts_with("function ")
            || text.starts_with("export function ")
            || text.starts_with("export default function ")
            || text.starts_with("export async function "))
    {
        return 70;
    }

    0
}

fn exported_api_boost(m: &Match) -> i32 {
    let text = m.text.trim_start();

    if text.starts_with("export default ") {
        90
    } else if text.starts_with("export ") {
        75
    } else if text.starts_with("pub ") {
        60
    } else {
        0
    }
}

/// Penalize matches in test fixtures, mocks, stubs, etc. Returns 90 for a path
/// with a fixture component, else 0.
fn fixture_penalty(path: &Path) -> i32 {
    // Anchor path matching to a PATH COMPONENT to avoid false positives like
    // `examples_parser.rs` being penalized because "examples" is a substring.
    let has_fixture_component = path.components().any(|c| {
        c.as_os_str().to_str().is_some_and(|s| {
            let s = s.to_ascii_lowercase();
            matches!(
                s.as_str(),
                "mock"
                    | "mocks"
                    | "fixture"
                    | "fixtures"
                    | "stub"
                    | "stubs"
                    | "fake"
                    | "fakes"
                    | "example"
                    | "examples"
            )
        })
    });

    if has_fixture_component {
        90
    } else {
        0
    }
}

/// Penalize matches that appear only in comments (not code).
fn incidental_text_penalty(m: &Match, query: &str) -> i32 {
    if m.is_definition {
        return 0;
    }

    let text = m.text.trim();
    let q_lower = query.to_ascii_lowercase();

    // Only use unambiguous comment prefixes — avoid '#' (Python/C preprocessor/Rust attrs)
    // and '*' (could be pointer deref, multiplication, glob, etc.)
    // Exempt /// doc comments — they're often the most useful context for a symbol.
    let is_comment = (text.starts_with("//") && !text.starts_with("///"))
        || text.starts_with("/*")
        || text.starts_with("<!--");

    // For '#' lines: only treat as comment in languages where # is always a comment
    let is_hash_comment = text.starts_with('#') && {
        let ext = m.path.extension().and_then(|e| e.to_str()).unwrap_or("");
        matches!(
            ext,
            "py" | "rb" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | "pl" | "r" | "R"
        )
    };

    if is_comment || is_hash_comment {
        return 150;
    }

    // Check if query only appears in a trailing comment (after //)
    // Skip false positives: :// is a URL scheme separator, not a comment
    // Skip // at start of line — that's a full-line comment, not trailing
    let t_lower = text.to_ascii_lowercase();
    if let Some(slash_pos) = t_lower.find("//") {
        let is_url = slash_pos > 0 && t_lower.as_bytes()[slash_pos - 1] == b':';
        if slash_pos > 0
            && !is_url
            && t_lower[slash_pos..].contains(&q_lower)
            && !t_lower[..slash_pos].contains(&q_lower)
        {
            return 100;
        }
    }

    0
}

fn multi_word_boost(path: &Path, text: &str, query: &str) -> i32 {
    if !query.contains(' ') {
        return 0;
    }

    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if words.len() < 2 {
        return 0;
    }

    let path_lower = path.to_string_lossy().to_ascii_lowercase();
    let text_lower = text.to_ascii_lowercase();
    let haystack = format!("{path_lower} {text_lower}");

    // Whole-word matching: split haystack on non-alphanumeric boundaries so
    // short words like "in" or "to" don't match unrelated substrings.
    let haystack_words: Vec<&str> = haystack
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    let matched = words
        .iter()
        .filter(|w| haystack_words.contains(&w.as_str()))
        .count();

    if matched == words.len() {
        300
    } else if matched >= words.len() - 1 {
        120
    } else {
        0
    }
}

/// Penalize non-code files: docs, config examples, generated output.
/// Returns positive value (subtracted from score by caller).
/// Note: `dist/`, `build/` are NOT penalized here — they are already covered by `VENDOR_DIRS`.
fn non_code_penalty(path: &Path) -> i32 {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    // Match on path components to avoid false positives (redoc/, javadoc/, pydoc/)
    let has_docs_component = path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s == "docs" || s == "doc")
    });

    let is_docs = ext == "md" || ext == "mdx" || ext == "txt" || ext == "rst" || has_docs_component;

    let is_config_example = path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("example" | "examples" | "sample" | "samples" | "template" | "templates")
        )
    }) && (ext == "md" || ext == "txt" || ext == "rst");

    let path_str = path.to_string_lossy();
    let is_generated = path_str.contains("generated");

    let mut penalty = 0;
    if is_docs {
        penalty += 250;
    }
    if is_config_example {
        penalty += 80;
    }
    if is_generated {
        penalty += 150;
    }
    penalty
}

fn looks_like_test_query(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    q.contains("test") || q.contains("spec") || q.starts_with("should")
}

fn shared_prefix_depth(a: &Path, b: &Path) -> usize {
    a.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .zip(b.components().filter(|c| matches!(c, Component::Normal(_))))
        .take_while(|(l, r)| l == r)
        .count()
}
/// Check if path contains a vendor directory component.
fn is_vendor_path(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| VENDOR_DIRS.contains(&s))
    })
}

/// 0-100, newer = higher. Files modified within the last hour get max score.
fn recency(mtime: SystemTime, now: SystemTime) -> u32 {
    let age = now.duration_since(mtime).unwrap_or_default().as_secs();

    match age {
        0..=3_600 => 100,          // last hour
        3_601..=86_400 => 80,      // last day
        86_401..=604_800 => 50,    // last week
        604_801..=2_592_000 => 20, // last month
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::sort;
    use crate::types::Match;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    fn make_match(path: &str, text: &str, is_definition: bool, def_name: Option<&str>) -> Match {
        Match {
            path: PathBuf::from(path),
            line: 1,
            text: text.to_string(),
            is_definition,
            exact: true,
            file_lines: 40,
            mtime: SystemTime::now(),
            def_range: None,
            def_byte_range: None,
            def_name: def_name.map(ToString::to_string),
            def_weight: if is_definition { 80 } else { 0 },
            impl_target: None,
        }
    }

    #[test]
    fn prefers_exact_definition_name_over_usage() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match("/repo/src/auth.rs", "handleAuth(user)", false, None),
            make_match(
                "/repo/src/auth.rs",
                "pub fn handleAuth(req: Request) -> Response {",
                true,
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None);

        assert!(matches[0].is_definition);
        assert_eq!(matches[0].def_name.as_deref(), Some("handleAuth"));
    }

    #[test]
    fn prefers_non_test_match_for_non_test_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/__tests__/auth.test.ts",
                "export function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth.ts",
                "export function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None);

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth.ts"));
    }

    #[test]
    fn prefers_same_subtree_as_context() {
        let scope = PathBuf::from("/repo/src");
        let context = PathBuf::from("/repo/src/auth/controller.rs");
        let mut matches = vec![
            make_match(
                "/repo/src/payments/service.rs",
                "pub fn handleAuth() {",
                true,
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth/service.rs",
                "pub fn handleAuth() {",
                true,
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, Some(&context));

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth/service.rs"));
    }

    #[test]
    fn prefers_exported_api_over_local_definition() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/internal/auth.ts",
                "function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/public/auth.ts",
                "export function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None);

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/public/auth.ts"));
    }

    #[test]
    fn prefers_real_definition_over_fixture_match() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/fixtures/auth-fixture.ts",
                "export function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
            make_match(
                "/repo/src/auth.ts",
                "export function handleAuth() {",
                true,
                Some("handleAuth"),
            ),
        ];

        sort(&mut matches, "handleAuth", &scope, None);

        assert_eq!(matches[0].path, PathBuf::from("/repo/src/auth.ts"));
    }

    #[test]
    fn prefers_thinking_logic_over_schema_for_concept_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/internal/interfaces/client_models.go",
                "ThinkingConfig *GenerationConfigThinkingConfig `json:\"thinkingConfig,omitempty\"`",
                false,
                None,
            ),
            make_match(
                "/repo/src/internal/util/thinking.go",
                "func NormalizeThinkingBudget(model string, requested int) int {",
                true,
                Some("NormalizeThinkingBudget"),
            ),
        ];

        sort(&mut matches, "thinking", &scope, None);

        assert!(
            matches[0].path.to_string_lossy().contains("thinking.go"),
            "expected thinking.go first, got {:?}",
            matches[0].path,
        );
    }

    #[test]
    fn prefers_model_mapping_logic_over_docs_for_alias_query() {
        let scope = PathBuf::from("/repo/src");
        let mut matches = vec![
            make_match(
                "/repo/src/docs/FORCE_HANDLER_GUIDE.md",
                "Alias routing example",
                false,
                None,
            ),
            make_match(
                "/repo/src/internal/api/modules/amp/model_mapping.go",
                "func (m *DefaultModelMapper) MapModel(requestedModel string) string {",
                true,
                Some("MapModel"),
            ),
        ];

        sort(&mut matches, "alias", &scope, None);

        assert!(
            matches[0].path.to_string_lossy().contains("model_mapping"),
            "expected model_mapping.go first, got {:?}",
            matches[0].path,
        );
    }

    fn write_file(scope: &Path, relative: &str, contents: &str) {
        let path = scope.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn search_paths(scope: &Path, context: Option<&Path>) -> Vec<PathBuf> {
        let (result, _) =
            crate::search::content::search("rank_marker", scope, false, context, None, false)
                .unwrap();
        result.matches.into_iter().map(|hit| hit.path).collect()
    }

    #[test]
    fn real_search_prefers_source_to_fixtures_in_any_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let files = ["src/a.rs", "fixtures/a.rs"];
        for scope in [
            tmp.path().join("work/project"),
            tmp.path().join("work/fixtures/project"),
            tmp.path().join("work/examples/fixtures"),
        ] {
            for file in files {
                write_file(&scope, file, "fn rank_marker() {}\n");
            }
            assert_eq!(
                search_paths(&scope, None),
                files.map(|file| scope.join(file))
            );
        }
    }

    #[test]
    fn real_search_context_prefers_the_shared_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let files = ["lib/pay/a.rs", "src/auth/deep/b.rs"];
        for scope in [
            tmp.path().join("work/project"),
            tmp.path().join("work/fixtures/project"),
        ] {
            for file in files {
                write_file(&scope, file, "fn rank_marker() {}\n");
            }
            let context = "src/auth/controller.rs";
            write_file(&scope, context, "fn controller() {}\n");
            let [unrelated, nearby] = files.map(|file| scope.join(file));
            assert_eq!(
                search_paths(&scope, None),
                [unrelated.clone(), nearby.clone()]
            );
            assert_eq!(
                search_paths(&scope, Some(&scope.join(context))),
                [nearby, unrelated],
            );
        }
    }

    #[test]
    fn real_search_context_uses_only_packages_in_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = tmp.path().join("fixtures");
        write_file(tmp.path(), "Cargo.toml", "[workspace]\n");
        write_file(&scope, "a/Cargo.toml", "[workspace]\n");
        write_file(&scope, "a/a.rs", "fn rank_marker() {}\n");
        write_file(&scope, "z/deep/b.rs", "fn rank_marker() {}\n");
        write_file(&scope, "z/controller.rs", "fn controller() {}\n");
        let context = scope.join("z/controller.rs");
        let shallow = scope.join("a/a.rs");
        let same_package = scope.join("z/deep/b.rs");

        assert_eq!(
            search_paths(&scope, Some(&context)),
            [shallow.clone(), same_package.clone()],
        );

        write_file(&scope, "Cargo.toml", "[workspace]\n");
        assert_eq!(
            search_paths(&scope, Some(&context)),
            [same_package, shallow]
        );
    }

    #[test]
    fn scores_ignore_folder_names_above_and_at_scope() {
        let cases = [
            (
                "a.rs",
                "go",
                &[
                    "mock", "mocks", "fixture", "fixtures", "stub", "stubs", "fake", "fakes",
                    "example", "examples",
                ][..],
            ),
            ("a.rs", "go", &["docs", "doc", "generated"][..]),
            (
                "a.md",
                "go",
                &["sample", "samples", "template", "templates"][..],
            ),
            ("a.rs", "go", super::VENDOR_DIRS),
            (
                "a.rs",
                "go",
                &["__tests__", "folder.test.name", "folder.spec.name"][..],
            ),
            ("a.rs", "go", &["go"][..]),
            ("a.rs", "go there", &["go", "there"][..]),
        ];
        let mut changed = Vec::new();
        for (file, query, folders) in cases {
            let expected = score_in(Path::new("/work/project"), file, query);
            for folder in folders {
                for scope in [format!("/work/{folder}"), format!("/work/{folder}/project")] {
                    let actual = score_in(Path::new(&scope), file, query);
                    if actual != expected {
                        changed.push((scope, file, query, actual - expected));
                    }
                }
            }
        }
        assert!(changed.is_empty(), "changes to score: {changed:?}");
    }

    #[test]
    fn scores_keep_folder_rules_below_the_chosen_scope() {
        let scope = Path::new("/work/project");
        for (query, file, neutral, expected) in [
            ("go", "fixtures/a.rs", "lib/a.rs", -90),
            ("go", "docs/a.rs", "lib/a.rs", -250),
            ("go", "vendor/a.rs", "lib/a.rs", -200),
            ("go", "__tests__/a.rs", "lib/a.rs", -120),
            ("go", "go/a.rs", "lib/a.rs", 200),
            ("go there", "go/there/a.rs", "src/lib/a.rs", 300),
        ] {
            assert_eq!(
                score_in(scope, file, query) - score_in(scope, neutral, query),
                expected,
                "{file} for {query}",
            );
        }

        assert_eq!(
            score_in(&scope.join("fixtures"), "a.rs", "go"),
            score_in(&scope.join("src"), "a.rs", "go"),
        );
        let single_file = scope.join("go.rs");
        assert_eq!(
            score_in(&single_file, "", "go") - score_in(&single_file, "", "other"),
            500,
        );
    }

    fn score_in(scope: &Path, file: &str, query: &str) -> i32 {
        let path = scope.join(file);
        let mut hit = make_match(path.to_str().unwrap(), "run()", false, None);
        let now = SystemTime::UNIX_EPOCH;
        hit.mtime = now;
        super::score(&hit, query, scope, None, None, &mut HashMap::new(), now)
    }

    // --- Unit tests for individual penalty/boost functions ---

    #[test]
    fn non_code_penalty_docs_positive() {
        // Docs get penalized (positive return value, subtracted by caller)
        let path = PathBuf::from("/repo/docs/guide.md");
        assert!(super::non_code_penalty(&path) > 0);
    }

    #[test]
    fn non_code_penalty_no_double_penalty_for_dist() {
        // dist/ should NOT be penalized here — VENDOR_DIRS handles it
        let path = PathBuf::from("/repo/dist/bundle.js");
        assert_eq!(super::non_code_penalty(&path), 0);
    }

    #[test]
    fn non_code_penalty_no_double_penalty_for_build() {
        let path = PathBuf::from("/repo/build/output.js");
        assert_eq!(super::non_code_penalty(&path), 0);
    }

    #[test]
    fn non_code_penalty_generated_without_dist() {
        let path = PathBuf::from("/repo/src/generated/types.ts");
        assert!(super::non_code_penalty(&path) > 0);
    }

    #[test]
    fn non_code_penalty_normal_code_zero() {
        let path = PathBuf::from("/repo/src/auth.rs");
        assert_eq!(super::non_code_penalty(&path), 0);
    }

    #[test]
    fn non_code_penalty_example_component_penalized() {
        // A path whose 'examples' segment is a component should be penalized.
        let path = PathBuf::from("/repo/examples/guide.md");
        assert!(super::non_code_penalty(&path) > 0);
    }

    #[test]
    fn non_code_penalty_examples_substring_not_penalized() {
        // "examples" appearing only as a substring (not a component) must NOT
        // trigger the is_config_example penalty. Anchor to the docs-only baseline
        // (a plain .md path) instead of a literal, so the test survives a future
        // docs-penalty re-tune: the substring path must score exactly the same as
        // a plain docs file, proving no config-example penalty is added.
        let docs_only = super::non_code_penalty(&PathBuf::from("/repo/src/plain.md"));
        let substring = super::non_code_penalty(&PathBuf::from("/repo/src/examples_parser.md"));
        assert_eq!(
            substring, docs_only,
            "substring 'examples' must not add the config-example penalty (docs-only baseline)"
        );
    }

    #[test]
    fn fixture_penalty_flags_fixture_component() {
        // A path with one or more fixture components returns the flat 90 penalty
        // (there is no longer a 200 cap — the max contributor is a single 90).
        let penalty = super::fixture_penalty(Path::new("src/fixtures/mock_stub_fake.ts"));
        assert_eq!(
            penalty, 90,
            "a fixture-component path must return the flat 90 penalty, got {penalty}"
        );
    }

    #[test]
    fn fixture_penalty_zero_for_normal_code() {
        assert_eq!(super::fixture_penalty(Path::new("src/auth.ts")), 0);
    }

    #[test]
    fn fixture_penalty_examples_component_penalized() {
        // `examples/` as a path COMPONENT should be penalized.
        assert!(super::fixture_penalty(Path::new("examples/demo.rs")) > 0);
    }

    #[test]
    fn fixture_penalty_examples_substring_not_penalized() {
        // `examples_parser.rs` contains "examples" as a substring but NOT as a
        // standalone path component — must NOT be penalized.
        assert_eq!(
            super::fixture_penalty(Path::new("src/examples_parser.rs")),
            0
        );
    }

    #[test]
    fn incidental_text_penalty_comment_line() {
        // Lines starting with // should be penalized
        let m = make_match(
            "/repo/src/lib.rs",
            "// handleAuth is deprecated",
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 150);
    }

    #[test]
    fn incidental_text_penalty_no_hash_false_positive() {
        // # in C/Rust files should NOT trigger comment penalty
        let m = make_match("/repo/src/main.c", "#include <stdio.h>", false, None);
        assert_eq!(super::incidental_text_penalty(&m, "stdio"), 0);
    }

    #[test]
    fn incidental_text_penalty_hash_comment_in_python() {
        // # in .py files IS a comment — should be penalized
        let m = make_match(
            "/repo/src/main.py",
            "# handle_auth is deprecated",
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handle_auth"), 150);
    }

    #[test]
    fn incidental_text_penalty_no_star_false_positive() {
        // * should NOT trigger comment penalty
        let m = make_match("/repo/src/main.c", "*ptr = value;", false, None);
        assert_eq!(super::incidental_text_penalty(&m, "ptr"), 0);
    }

    #[test]
    fn incidental_text_penalty_no_string_literal_heuristic() {
        // String literals should NOT be penalized (fragile heuristic removed)
        let m = make_match(
            "/repo/src/lib.rs",
            r#"let msg = "handleAuth error";"#,
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_trailing_comment() {
        // Query only in trailing comment should be penalized
        let m = make_match(
            "/repo/src/lib.rs",
            "let x = 1; // handleAuth workaround",
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 100);
    }

    #[test]
    fn incidental_text_penalty_url_not_comment() {
        // :// is a URL scheme — should NOT be treated as trailing comment
        let m = make_match(
            "/repo/src/lib.rs",
            r#"let url = "https://handleAuth.example.com";"#,
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_skip_definitions() {
        // Definitions should never be penalized
        let m = make_match(
            "/repo/src/lib.rs",
            "// handleAuth docs",
            true,
            Some("handleAuth"),
        );
        assert_eq!(super::incidental_text_penalty(&m, "handleAuth"), 0);
    }

    #[test]
    fn incidental_text_penalty_doc_comment_exempt() {
        // /// doc comments should NOT be penalized — they provide useful symbol context
        let m = make_match(
            "/repo/src/lib.rs",
            "/// Handles auth validation for incoming requests",
            false,
            None,
        );
        assert_eq!(super::incidental_text_penalty(&m, "auth"), 0);
    }

    #[test]
    fn sign_convention_all_penalties_positive() {
        // All penalty functions should return >= 0 (positive values, subtracted by score())
        let doc_path = PathBuf::from("/repo/docs/guide.md");
        assert!(super::non_code_penalty(&doc_path) >= 0);

        assert!(super::fixture_penalty(Path::new("fixtures/mock.ts")) >= 0);

        let comment = make_match("/repo/src/lib.rs", "// TODO fix auth", false, None);
        assert!(super::incidental_text_penalty(&comment, "auth") >= 0);
    }

    #[test]
    fn vendor_path_detects_dist_and_build() {
        // dist/ and build/ are in VENDOR_DIRS — this is where the penalty comes from
        assert!(super::is_vendor_path(&PathBuf::from(
            "/repo/dist/bundle.js"
        )));
        assert!(super::is_vendor_path(&PathBuf::from(
            "/repo/build/output.js"
        )));
        assert!(!super::is_vendor_path(&PathBuf::from("/repo/src/auth.rs")));
    }
}
