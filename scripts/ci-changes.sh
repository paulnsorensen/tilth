#!/usr/bin/env bash
# Print which CI jobs a change needs, as `name=true` or `name=false` lines for $GITHUB_OUTPUT.
#
# Usage: scripts/ci-changes.sh <base>    compares <base> with HEAD
#
# When a test starts to read a file outside its own area, add that file here.
# Otherwise CI skips the test when only that file changes.
set -uo pipefail

base=${1:?usage: ci-changes.sh <base>}

# `git diff --quiet` exits 0 only when nothing differs. An error, such as an
# unknown base, counts as a change, so a job is never skipped by mistake.
changed() { ! git diff --quiet "$base" HEAD -- "$@"; }

report() {
  local name=$1
  shift
  if "$@"; then echo "$name=true"; else echo "$name=false"; fi
}

# A change to the CI definition runs every job.
ci=(.github/workflows/ci.yml scripts/ci-changes.sh)

# `check` is the required gate, so it lists what it does NOT read. A new
# top-level path then runs the gate until someone adds it here.
needs_check() {
  changed . ':(exclude,glob)*.md' ':!.claude' ':!.hallouminate' ':!.serena' ':!benchmark' ':!docs' \
    ':!fuzz' ':!oss-fuzz' ':!skills' ||
    changed AGENTS.md benchmark/graduation benchmark/hook_corpus.json
}

report check needs_check

# The whole benchmark suite.
report benchmark changed "${ci[@]}" benchmark scripts/regen-agents-md.sh

# Only the benchmark tests with the `repo_files` marker, which read these files.
report repo_files changed "${ci[@]}" .claude/skills/tilth-benchmark .hallouminate/wiki AGENTS.md CLAUDE.md \
  Cargo.lock Cargo.toml prompts src

report markdown changed "${ci[@]}" .markdownlint.json AGENTS.md prompts scripts/regen-agents-md.sh
