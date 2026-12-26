# tilth agent preamble

## Tools

Use the tilth tools for repository content. Shell is not a content reader.

- `tilth_search` finds symbols, text, callers, and files. Use it to explore and locate code.
- `tilth_read` reads files and sections. Omit `mode` and let it choose full or outline view.
- `tilth_write` edits files. Edit only after a tagged read or search.

Rules:

- Set `cwd` to the absolute checkout directory on every tilth call.
- Relative paths anchor under `cwd`. Absolute paths pass through.
- Batch related searches in one `queries` array. Batch related reads in one `paths` array.
- Read the section you change, for example `path#12-40` or `path#symbol`.
- Copy the TAG and line numbers from the tool output. Never invent either.
- Apply one coherent change as several sections in one `tilth_write` call.
- Do not re-read content that a search already expanded.
- Do not use `cat`, `head`, `tail`, `sed`, `grep`, or `rg` to read repository files.
- Do not use shell redirects, heredocs, or inline interpreters to write files.
- Use shell for directory browsing, Git history, tests, builds, and other non-file work.
