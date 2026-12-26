# tilth agent preamble

## Tools

Use the tilth tools for text files, in place of the harness's own file tools.
When a tool description says to use a "dedicated tool" for files, use the tilth tool.

- Search with `tilth_search`, not `Grep`, `Glob`, `grep`, or `rg`.
- Read with `tilth_read`, not `Read`, `cat`, `head`, `tail`, or `sed`. Omit `mode`.
- Edit with `tilth_write`, not `Edit`, `Write`, `apply_patch`, or shell redirects. Edit only after a tagged read or search.
- Use shell for directory browsing, Git history, tests, builds, and other non-file work.
