//! Per-file Bloom filters for fast "does file X contain symbol Y?" queries.
//!
//! Used to pre-filter candidate files before expensive tree-sitter parsing
//! in callee/caller resolution. A Bloom filter can definitively say "no"
//! (symbol is NOT in this file) but may produce false positives.
//!
//! Scan name-shaped runs even in comments and strings. Tree-sitter decides
//! whether a matching file contains a real call.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clru::CLruCache;
use fastbloom::BloomFilter;

use crate::lang::detect_file_type;
use crate::lang::spec::{spec, NameRule};
use crate::types::{FileType, Lang};

// ---------------------------------------------------------------------------
// BloomFilterCache
// ---------------------------------------------------------------------------

/// Count cap for the filter cache. Each filter is small relative to the
/// outline/parsed caches, but an unbounded map still grows for the whole
/// server lifetime on a large repo -- a count cap in the low thousands
/// bounds it, mirroring `OutlineCache` (`src/cache.rs`).
const MAX_BLOOM_ENTRIES: usize = 2000;

/// Thread-safe cache of per-file Bloom filters, keyed by path and validated
/// by supplied content. Stale entries are rebuilt on access.
///
/// `clru::CLruCache` is not thread-safe (unlike the `DashMap` this replaces),
/// so it is wrapped in a `Mutex` while keeping the external `&self` API
/// unchanged.
pub struct BloomFilterCache {
    filters: Mutex<CLruCache<PathBuf, (BloomFilter, u64)>>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

impl Default for BloomFilterCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BloomFilterCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            filters: Mutex::new(CLruCache::new(
                NonZeroUsize::new(MAX_BLOOM_ENTRIES).unwrap(),
            )),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Check if any of `targets` might appear in the file at `path`.
    ///
    /// - If a cached filter matches the supplied bytes, queries it directly.
    /// - Otherwise, builds a new filter from `content`, caches it, then queries.
    ///
    /// Computes the content fingerprint once and builds at most one filter,
    /// regardless of how many targets it checks.
    ///
    /// Returns `true` if any target MIGHT be in the file (possible false
    /// positive), `false` if all targets are DEFINITELY absent.
    #[must_use]
    pub fn contains_any<I, S>(&self, path: &Path, content: &str, targets: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let fingerprint = crate::util::content_fingerprint(content.as_bytes());
        // Fast path: check existing cached entry
        {
            let mut filters = self
                .filters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((filter, cached_fingerprint)) = filters.get(path) {
                if *cached_fingerprint == fingerprint {
                    return targets.into_iter().any(|t| filter.contains(t.as_ref()));
                }
            }
        }

        // Cache miss or stale: build and cache a new filter
        #[cfg(test)]
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let filter = build_filter(content, code_lang(path));
        let result = targets.into_iter().any(|t| filter.contains(t.as_ref()));
        let mut filters = self
            .filters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        filters.put(path.to_path_buf(), (filter, fingerprint));
        result
    }

    /// Check if `symbol` might appear in the file at `path`. Delegates to
    /// [`Self::contains_any`] with one target.
    #[cfg(test)]
    #[must_use]
    fn contains(&self, path: &Path, content: &str, symbol: &str) -> bool {
        self.contains_any(path, content, [symbol])
    }
}

/// The source language of `path`, or `None` when it is not a known code file.
fn code_lang(path: &Path) -> Option<Lang> {
    match detect_file_type(path) {
        FileType::Code(lang) => Some(lang),
        FileType::Markdown
        | FileType::StructuredData
        | FileType::Tabular
        | FileType::Log
        | FileType::Other => None,
    }
}

/// Build a Bloom filter from file content by extracting all identifiers.
fn build_filter(content: &str, lang: Option<Lang>) -> BloomFilter {
    let idents: HashSet<&str> = extract_identifiers(content, lang).collect();
    // Sized for unique identifiers, so the filter isn't over-allocated by
    // duplicate tokens (e.g. a variable name used 50 times).
    let expected = idents.len().max(1);

    let mut filter = BloomFilter::with_false_pos(0.01).expected_items(expected);
    for ident in idents {
        filter.insert(ident);
    }
    filter
}

// ---------------------------------------------------------------------------
// Identifier extraction
// ---------------------------------------------------------------------------

/// Scan the whole file without interpreting delimiters. Guessing where a
/// literal or comment ends can hide a later call from the prefilter.
fn extract_identifiers(content: &str, lang: Option<Lang>) -> impl Iterator<Item = &str> {
    IdentifierIter {
        content,
        rule: lang.map_or(NameRule::PLAIN, |lang| spec(lang).policy.names),
        pos: 0,
        pending: None,
    }
}

struct IdentifierIter<'a> {
    content: &'a str,
    rule: NameRule,
    pos: usize,
    pending: Option<&'a str>,
}

impl<'a> Iterator for IdentifierIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(bare) = self.pending.take() {
            return Some(bare);
        }

        let start = self.pos + self.content[self.pos..].find(|c| self.rule.starts(c))?;
        let run = &self.content[start..];
        let end = run.find(|c| !self.rule.continues(c)).unwrap_or(run.len());
        self.pos = start + end;
        let bare = &run[..end];

        // A mark can end a name or start an operator (e.g. `count!=0`).
        // Keep both forms so neither interpretation loses a candidate.
        if let Some(mark) = run[end..].chars().next().filter(|&c| self.rule.ends(c)) {
            self.pos += mark.len_utf8();
            self.pending = Some(bare);
            return Some(&self.content[start..self.pos]);
        }
        Some(bare)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_bloom_uses_supplied_content() {
        let cache = BloomFilterCache::new();
        let path = Path::new("source.rs");
        assert!(!cache.contains(path, "            ", "fresh_symbol"));
        assert!(cache.contains(path, "fresh_symbol", "fresh_symbol"));
        assert!(cache.contains(path, "fresh_symbol", "fresh_symbol"));
        assert_eq!(cache.builds.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn test_basic_membership() {
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(100);
        bf.insert("foo");
        bf.insert("bar");
        bf.insert("baz");

        assert!(bf.contains("foo"));
        assert!(bf.contains("bar"));
        assert!(bf.contains("baz"));
    }

    #[test]
    fn extracts_identifiers_across_rust_lifetimes() {
        let src = "fn longest<'a>(x: &'a str, y: &'a str) -> &'a str { x }";
        let idents: Vec<&str> = extract_identifiers(src, Some(Lang::Rust)).collect();
        for want in ["fn", "longest", "a", "x", "y", "str"] {
            assert!(
                idents.contains(&want),
                "lifetime tick swallowed identifier {want:?}; got {idents:?}"
            );
        }
    }

    #[test]
    fn extracts_identifiers_in_and_after_literals() {
        let cases = [
            (
                Lang::Rust,
                r##"let s = r#"a " b"#; target();"##,
                &["let", "s", "r", "a", "b", "target"][..],
            ),
            (
                Lang::JavaScript,
                "let x = 'foo'; bar();",
                &["let", "x", "foo", "bar"],
            ),
            (
                Lang::JavaScript,
                "const s = `text ${inside()}`; after();",
                &["const", "s", "text", "$", "inside", "after"],
            ),
            (
                Lang::Go,
                "s := `a \" b`; after()",
                &["s", "a", "b", "after"],
            ),
            (
                Lang::Bash,
                "cat <<'EOF'\ndon't\nEOF\nfzz",
                &["cat", "EOF", "don", "t", "EOF", "fzz"],
            ),
            (
                Lang::Python,
                "FIXTURE = \"\"\"\n{\\\"prompt\\\": \\\"count ripgrep's lines\\\"}\n\"\"\"\ndef after_double(): pass\nOTHER = '''owner's value'''\ndef after_single(): pass\n# caller's note\ndef after_hash(): pass\n",
                &[
                    "FIXTURE", "prompt", "count", "ripgrep", "s", "lines", "def", "after_double",
                    "pass", "OTHER", "owner", "s", "value", "def", "after_single", "pass",
                    "caller", "s", "note", "def", "after_hash", "pass",
                ],
            ),
        ];
        for (lang, source, expected) in cases {
            let names: Vec<_> = extract_identifiers(source, Some(lang)).collect();
            assert_eq!(names, expected, "{lang:?}: {source}");
        }
    }

    #[test]
    fn python_hash_comments_keep_names_at_any_line_ending() {
        for line_ending in ["\n", "\r\n", "\r"] {
            let source =
                format!("# hidden_comment{line_ending}def visible_name(): pass{line_ending}");
            let identifiers: Vec<&str> = extract_identifiers(&source, Some(Lang::Python)).collect();

            assert_eq!(
                identifiers,
                ["hidden_comment", "def", "visible_name", "pass"]
            );
        }
    }

    #[test]
    fn test_definitely_not_present() {
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(10);
        bf.insert("alpha");
        bf.insert("beta");
        bf.insert("gamma");

        // With only 3 items in a filter sized for 10 at 1% FPR,
        // these should almost certainly return false.
        let mut false_positives = 0;
        let test_items = [
            "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa", "lambda", "mu", "nu",
            "xi", "omicron", "pi", "rho", "sigma", "tau", "upsilon", "phi", "chi", "psi", "omega",
        ];
        for item in &test_items {
            if bf.contains(item) {
                false_positives += 1;
            }
        }
        // At most 1 false positive out of 21 items is generous
        assert!(
            false_positives <= 1,
            "too many false positives: {false_positives}/{}",
            test_items.len()
        );
    }

    #[test]
    fn test_false_positive_rate() {
        let n = 500;
        let mut bf = BloomFilter::with_false_pos(0.01).expected_items(n);

        // Insert N items
        for i in 0..n {
            bf.insert(&format!("item_{i}"));
        }

        // Verify all inserted items are found
        for i in 0..n {
            assert!(bf.contains(&format!("item_{i}")), "missing item_{i}");
        }

        // Test M random items that were NOT inserted
        let m = 10_000;
        let mut false_positives = 0;
        for i in 0..m {
            if bf.contains(&format!("notinserted_{i}")) {
                false_positives += 1;
            }
        }

        let fpr = f64::from(false_positives) / f64::from(m);
        // Target is 1%, allow up to 5% for statistical variance
        assert!(
            fpr < 0.05,
            "false positive rate too high: {fpr:.4} ({false_positives}/{m})"
        );
    }

    #[test]
    fn test_identifier_extraction() {
        let code = "fn foo(bar: Baz) { qux() }";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(idents, vec!["fn", "foo", "bar", "Baz", "qux"]);
    }

    #[test]
    fn extracts_identifiers_from_comments() {
        let code = "fn real() // fn fake()\n/* fn also_fake() */\nfn another()";
        let idents: Vec<_> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            [
                "fn",
                "real",
                "fn",
                "fake",
                "fn",
                "also_fake",
                "fn",
                "another"
            ]
        );
    }

    #[test]
    fn extracts_identifiers_with_language_name_rules() {
        for lang in [
            Lang::JavaScript,
            Lang::TypeScript,
            Lang::Tsx,
            Lang::Java,
            Lang::Scala,
        ] {
            let idents: Vec<_> = extract_identifiers("$start in$side end$", Some(lang)).collect();
            assert_eq!(idents, ["$start", "in$side", "end$"], "{lang:?}");
        }

        let idents: Vec<_> = extract_identifiers("with-dash", Some(Lang::Bash)).collect();
        assert_eq!(idents, ["with-dash"]);

        for lang in [Lang::Ruby, Lang::Elixir] {
            let idents: Vec<_> = extract_identifiers("valid? save! count!=0", Some(lang)).collect();
            assert_eq!(
                idents,
                ["valid?", "valid", "save!", "save", "count!", "count"]
            );
        }

        let idents: Vec<_> = extract_identifiers("größe_2 $plain-name?!", None).collect();
        assert_eq!(idents, ["größe_2", "plain", "name"]);
    }

    #[test]
    fn test_identifier_extraction_underscores_and_numbers() {
        let code = "_private __dunder var_123 _0 a1b2c3";
        let idents: Vec<&str> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            vec!["_private", "__dunder", "var_123", "_0", "a1b2c3"]
        );
    }

    #[test]
    fn test_identifier_extraction_empty() {
        let idents: Vec<&str> = extract_identifiers("", Some(Lang::Rust)).collect();
        assert_eq!(idents, [] as [&str; 0]);
    }

    #[test]
    fn test_identifier_extraction_no_identifiers() {
        let idents: Vec<&str> = extract_identifiers("123 + 456 = 789", Some(Lang::Rust)).collect();
        assert_eq!(idents, [] as [&str; 0]);
    }

    #[test]
    fn test_cache_content_invalidation() {
        let cache = BloomFilterCache::new();
        let path = Path::new("/tmp/test_bloom.rs");

        let old_content = "fn old_function() {}";
        let new_content = "fn new_function() {}";

        assert!(cache.contains(path, old_content, "old_function"));
        assert!(!cache.contains(path, old_content, "new_function"));

        assert!(cache.contains(path, new_content, "new_function"));
        assert!(!cache.contains(path, new_content, "old_function"));
        assert_eq!(cache.builds.load(std::sync::atomic::Ordering::Relaxed), 2);

        assert!(cache.contains(path, new_content, "new_function"));
        assert!(!cache.contains(path, new_content, "old_function"));
        assert_eq!(cache.builds.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn bloom_cache_bounds_entry_count() {
        let cache = BloomFilterCache::new();
        for i in 0..MAX_BLOOM_ENTRIES + 50 {
            let path = PathBuf::from(format!("/tmp/fake{i}.rs"));
            let _ = cache.contains(&path, "fn foo() {}", "foo");
        }
        let len = cache.filters.lock().unwrap().len();
        assert!(
            len <= MAX_BLOOM_ENTRIES,
            "cache grew unbounded: {len} entries"
        );
    }

    #[test]
    fn extracts_identifiers_from_escaped_strings() {
        let code = r#"let s = "escaped \"quote\" inside"; let t = 1;"#;
        let idents: Vec<_> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(
            idents,
            ["let", "s", "escaped", "quote", "inside", "let", "t"]
        );
    }

    #[test]
    fn extracts_identifiers_from_single_quotes() {
        let code = "let c = 'a'; let d = '\\n'; fn target() {}";
        let idents: Vec<_> = extract_identifiers(code, Some(Lang::Rust)).collect();
        assert_eq!(idents, ["let", "c", "a", "let", "d", "n", "fn", "target"]);
    }

    #[test]
    fn test_build_filter_integration() {
        let content = "pub fn search(query: &str) -> Vec<Match> { find(query) }";
        let filter = build_filter(content, Some(Lang::Rust));

        assert!(filter.contains("search"));
        assert!(filter.contains("query"));
        assert!(filter.contains("Vec"));
        assert!(filter.contains("Match"));
        assert!(filter.contains("find"));
        assert!(!filter.contains("nonexistent_symbol_xyz"));
    }
}
