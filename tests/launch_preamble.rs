const PREAMBLE: &str = include_str!("../prompts/preamble.md");

const BANNED_TERMS: [&str; 6] = [
    "hallouminate",
    "wiki",
    "delegat",
    "taste-tester",
    "reviewer",
    "fork_turns",
];

/// The preamble covers only how to use tilth, so `## Tools` is its one section.
/// Text between the title and that section has no heading, so it needs its own check.
#[test]
fn launch_preamble_has_only_the_tools_section() {
    let mut lines = Vec::new();
    let mut headings = Vec::new();
    for line in PREAMBLE.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        lines.push(line);
        if line.starts_with('#') {
            headings.push(line);
        }
    }
    assert_eq!(
        headings,
        ["# tilth agent preamble", "## Tools"],
        "the preamble covers only how to use tilth; general agent policy belongs to the caller"
    );
    assert_eq!(
        lines[1], "## Tools",
        "the preamble has text before its `## Tools` section"
    );
}

/// The preamble replaces the harness prompt so that the model uses the tilth tools, not the
/// harness's own. The harness can still offer those tools, so the preamble must name each one.
#[test]
fn launch_preamble_overrides_the_harness_file_tools() {
    for tool in ["Read", "Edit", "Write", "Grep", "Glob", "apply_patch"] {
        assert!(
            PREAMBLE.contains(&format!("`{tool}`")),
            "the preamble does not name the harness tool {tool:?}"
        );
    }
}

#[test]
fn launch_preamble_has_no_personal_policy_terms() {
    let lowered = PREAMBLE.to_lowercase();
    for term in BANNED_TERMS {
        assert!(
            !lowered.contains(term),
            "preamble contains banned term {term:?}"
        );
    }
}

#[test]
fn launch_preamble_first_line_is_unique_heading() {
    let first = PREAMBLE
        .lines()
        .find(|line| !line.trim().is_empty())
        .expect("preamble is empty");
    assert!(
        first.starts_with("# "),
        "first line is not an H1: {first:?}"
    );
    assert!(
        first.to_lowercase().contains("tilth"),
        "first heading lacks `tilth`: {first:?}"
    );
    let h1_count = PREAMBLE.lines().filter(|l| l.starts_with("# ")).count();
    assert_eq!(h1_count, 1, "preamble must have exactly one H1");
}

/// Callers test this line to detect a usable preamble file, so its text is a contract.
#[test]
fn launch_preamble_first_line_is_the_detection_marker() {
    assert_eq!(PREAMBLE.lines().next(), Some("# tilth agent preamble"));
}

/// `tilth preamble --append` adds one `\n` after this text, and that makes one empty line.
#[test]
fn launch_preamble_ends_with_one_newline() {
    assert!(PREAMBLE.ends_with('\n') && !PREAMBLE.ends_with("\n\n"));
}
