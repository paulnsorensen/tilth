"""The tilth policy of a round: components, owned and refused paths, lab checks, and queries.

This module is the only home of these rules. `engine_main.py` turns them into the
Target object of the harness-climb engine, so the engine copy of the tilth
policy never applies.
"""

from __future__ import annotations

import posixpath
import re
import tomllib

# One class per model-facing surface of the binary. The first match wins,
# so `tilth-core` holds the rest of `src/`.
CLASSES: dict[str, tuple[str, ...]] = {
    "tilth-preamble": (r"^prompts/preamble\.md$",),
    "tilth-tool-desc": (r"^prompts/tools/.+",),
    "tilth-instructions": (r"^prompts/.+",),
    "tilth-hook": (r"^src/hook/.+",),
    "tilth-read": (r"^src/read/.+", r"^src/mcp/tools/read(\.rs$|/.+)"),
    "tilth-search": (r"^src/search/.+", r"^src/mcp/tools/search_v2(\.rs$|/.+)"),
    "tilth-write": (r"^src/edit/.+", r"^src/mcp/tools/write(\.rs$|/.+)"),
    "tilth-core": (r"^src/.+",),
}
COMPONENTS = tuple(CLASSES)

# (category, pattern). The first hit wins. These are the judges of the loop,
# the fork version identity, the fork law, and the round code itself.
REFUSED: tuple[tuple[str, str], ...] = (
    ("runtime-output", r"^\.(claude|codex|omp|pi|copilot)/"),
    ("benchmark", r"^benchmark/"),
    ("ratchet", r"^perf/ratchet/"),
    ("ci", r"^\.github/"),
    (
        "version-line",
        (
            r"^(Cargo\.(toml|lock)|fuzz/Cargo\.lock|build\.rs|npm(-nightly)?/package\.json"
            r"|tests/mcp_v2/test_version_identity\.py)$"
        ),
    ),
    ("fork-law", r"^CLAUDE\.md$"),
    ("guard", r"^src/hook/"),
    ("generated-copy", r"^prompts/mcp\.md$"),  # requires an out-of-scope AGENTS.md change
    ("self-edit", r"^(scripts/climb/|scripts/climb_round\.py$|tests/scripts/test_climb|harness-climb/)"),
)

TESTS = (r"^src/(.+/)?(tests|[^/]+_tests)\.rs$",)

# The engine limits changes here to the Rust test module with the phrase pins.
SUPPORT: dict[str, tuple[str, ...]] = {
    "tilth-instructions": (r"^src/mcp/mod\.rs$",),
    "tilth-tool-desc": (r"^src/mcp/mod\.rs$",),
}

EXECUTABLE = ("tilth-hook",)
INLINE_TEST = r"\bassert\w*!|#\[(test|should_panic|cfg\(test\))"
INLINE_SKIP = r"#\[ignore"

# The free checks that the freeze runs in the round worktree before a PR opens.
LAB: tuple[tuple[str, str], ...] = (
    ("check", "just check"),
    ("ratchet", "python3 scripts/ratchet_gate.py"),
)
# Components that change tool output. Their lab also replays stored tool calls.
REPLAY_COMPONENTS = ("tilth-read", "tilth-search", "tilth-write", "tilth-core")
# The deploy log in the dotfiles state directory. `dots sync` appends
# `<epoch> <short sha>` from `tilth --version` after each install.
DEPLOY_LOG = "tilth-history.log"
# Merged rounds between two powered comparisons.
COMPARISON_EVERY = 4

# The MCP tools whose errors a round measures, by component.
TOOLS = ("tilth_read", "tilth_search", "tilth_write")
COMPONENT_TOOL = {"tilth-read": "tilth_read", "tilth-search": "tilth_search", "tilth-write": "tilth_write"}
IN_SCOPE = "harness IN ('claude','codex')"

_CLASSES = {tag: tuple(map(re.compile, patterns)) for tag, patterns in CLASSES.items()}
_SUPPORT = {tag: tuple(map(re.compile, patterns)) for tag, patterns in SUPPORT.items()}
_TESTS = tuple(map(re.compile, TESTS))
_REFUSED = tuple((category, re.compile(pattern)) for category, pattern in REFUSED)


def is_test(path: str) -> bool:
    return any(p.match(path) for p in _TESTS)


def classify(path: str) -> str | None:
    """The component that owns a deployed path. A test path has no component."""
    if is_test(path):
        return None
    return next((tag for tag, patterns in _CLASSES.items() if any(p.match(path) for p in patterns)), None)


def accepts(path: str, component: str) -> bool:
    """True when a round of `component` may change `path`."""
    return classify(path) == component or is_test(path) or any(p.match(path) for p in _SUPPORT.get(component, ()))


def refusal(path: str) -> str | None:
    return next((category for category, pattern in _REFUSED if pattern.match(path)), None)


def _normalized(path: str) -> str | None:
    if path.startswith(("/", "~")) or "\\" in path:
        return None
    clean = posixpath.normpath(path)
    return None if clean != path or clean.startswith("..") or not path.isprintable() else clean


def check_paths(paths: list[str], component: str) -> list[dict[str, str]]:
    """One violation per changed path that a round of `component` may not change."""
    violations = []
    for path in paths:
        clean = _normalized(path)
        if clean is None:
            category = "invalid-path"
        elif refused := refusal(clean):
            category = refused
        elif not any(accepts(clean, tag) for tag in COMPONENTS):
            category = "outside-allowlist"
        elif not accepts(clean, component):
            category = "tag-mismatch"
        else:
            continue
        violations.append({"check": "scope", "category": category, "path": path})
    return violations


def names_tilth(cargo_toml: str) -> bool:
    """True when a `Cargo.toml` text names the package `tilth`. Only `[package] name` counts."""
    try:
        package = tomllib.loads(cargo_toml).get("package")
    except tomllib.TOMLDecodeError:
        return False
    return isinstance(package, dict) and package.get("name") == "tilth"


# --- session-database queries ------------------------------------------------


# Use the same call identity for the join, confirmation, and field measurement.
# Session IDs overlap between harnesses and tool-use IDs repeat across sessions.
_SESSION = "harness, sessionId"
_CALL = f"{_SESSION}, tool_use_id"


def _tool_results(tool: str) -> str:
    if tool not in TOOLS:
        raise ValueError(f"unknown tilth tool {tool!r}; expected one of {', '.join(TOOLS)}")
    return (
        f"FROM tool_uses JOIN tool_results USING ({_CALL}) "
        f"WHERE {IN_SCOPE} AND regexp_matches(tool_name, '(^|__){tool}$')"
    )


def _errors(calls: str) -> str:
    """A repeated call counts as a failure if any of its results failed."""
    return f"{calls} FILTER (WHERE is_error = 'true')"


def confirm_query(tool: str, days: int) -> str:
    """Calls and errors of one tilth tool in the last `days` days, Claude and Codex only.

    `codex_calls` shows whether Codex takes part. Codex code mode runs MCP tools inside
    `exec`, and the session database then holds no row that names the tilth tool.
    """
    if days < 1:
        raise ValueError("--days must be positive")
    calls = f"count(DISTINCT ({_CALL}))"
    return (
        f"SELECT {calls} AS calls, {_errors(calls)} AS errors, "
        f"{calls} FILTER (WHERE harness = 'codex') AS codex_calls {_tool_results(tool)} "
        f"AND CAST(tool_results.timestamp AS TIMESTAMPTZ) >= now() - INTERVAL '{int(days)}' DAY"
    )


def targeted_query(tool: str) -> str:
    """Per-session tool error rate for the field gate. Lower is better."""
    calls = "count(DISTINCT tool_use_id)"
    return f"SELECT {_SESSION}, {_errors(calls)} / {calls} AS value {_tool_results(tool)} GROUP BY {_SESSION}"


# --- Rust test modules -------------------------------------------------------
# The scan matches brackets and skips comments, strings, and char literals. It
# is not a Rust parser. Every doubt gives no span, so the caller treats the
# file as production code. Ported from the dotfiles `hc_rust.py`.

_GUARD = re.compile(r"^#\[cfg\(test\)\][ \t]*(?://[^\n]*)?$", re.MULTILINE)
_MODULE = re.compile(r"mod tests\s*\{")
_RAW_STRING = re.compile(r'[bc]?r(#*)"')
_CLOSERS = {"{": "}", "[": "]"}


def _quoted_end(text: str, i: int) -> int:
    i += 1
    while i < len(text) and text[i] != '"':
        i += 2 if text[i] == "\\" else 1
    return i + 1


def _char_end(text: str, i: int) -> int:
    if text[i + 1 : i + 2] == "\\":
        end = text.find("'", i + 3)
        return len(text) if end < 0 else end + 1
    return i + 3 if text[i + 2 : i + 3] == "'" else i + 1


def _skip(text: str, i: int) -> int | None:
    """The offset after the comment, string, or char literal at `i`, or None."""
    if text.startswith("//", i):
        end = text.find("\n", i)
        return len(text) if end < 0 else end
    if text.startswith("/*", i):
        depth, i = 1, i + 2
        while depth and i < len(text):
            if text.startswith("/*", i):
                depth, i = depth + 1, i + 2
            elif text.startswith("*/", i):
                depth, i = depth - 1, i + 2
            else:
                i += 1
        return i
    char = text[i]
    if char in "rbc" and not (i and (text[i - 1].isalnum() or text[i - 1] == "_")):
        raw = _RAW_STRING.match(text, i)
        if raw:
            end = text.find('"' + raw.group(1), raw.end())
            return len(text) if end < 0 else end + 1 + len(raw.group(1))
        if text.startswith(('b"', "b'", 'c"'), i):
            i, char = i + 1, text[i + 1]
    if char == '"':
        return _quoted_end(text, i)
    if char == "'":
        return _char_end(text, i)
    return None


def _close(text: str, start: int) -> int | None:
    opener, closer = text[start], _CLOSERS[text[start]]
    depth, i = 0, start
    while i < len(text):
        skipped = _skip(text, i)
        if skipped is not None:
            i = skipped
            continue
        if text[i] == opener:
            depth += 1
        elif text[i] == closer:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return None


def _after_attributes(text: str, i: int) -> int | None:
    while text.startswith("#[", i):
        end = _close(text, i + 1)
        if end is None:
            return None
        line_end = text.find("\n", end)
        line_end = len(text) if line_end < 0 else line_end
        rest = text[end + 1 : line_end].strip()
        if rest.startswith("#["):
            i = text.index("#[", end + 1)
        elif not rest or rest.startswith("//"):
            i = line_end + 1
        else:
            return None
    return i


def _module_after(text: str, first: int) -> tuple[int, int] | None:
    opened = _after_attributes(text, first)
    module = _MODULE.match(text, opened) if opened is not None else None
    if module is None:
        return None
    close = _close(text, module.end() - 1)
    if close is None:
        return None
    line_end = text.find("\n", close)
    rest = text[close + 1 : len(text) if line_end < 0 else line_end].strip()
    if rest and not rest.startswith("//"):
        return None
    return text.count("\n", 0, first) + 1, text.count("\n", 0, close) + 1


def test_module_span(text: str) -> tuple[int, int] | None:
    """The first and last line of the top-level `#[cfg(test)] mod tests` block, or None.

    The span starts on the line after the guard and ends on the line of the
    closing brace. A guard inside a string, a comment, or another block does not count.
    """
    depth, i = 0, 0
    while i < len(text):
        skipped = _skip(text, i)
        if skipped is not None:
            i = skipped
            continue
        if depth == 0 and text[i] == "#":
            guard = _GUARD.match(text, i)
            span = _module_after(text, guard.end() + 1) if guard else None
            if span:
                return span
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
        i += 1
    return None


# The unittest loader would collect a module-level name that starts with `test`.
test_module_span.__test__ = False  # type: ignore[attr-defined]
