---
status: reviewed
last_verified: 2026-12-20
---
# Nightly release staging

The nightly workflow replaces the rolling `nightly` GitHub release only after all five archives and their `.sha256` sidecars are built and verified. A failed or cancelled run leaves the previous complete release in place.[^1]

## Why

Before this design, a `prepare-release` job deleted the `nightly` release and tag first, and each matrix build uploaded its own archive. Run 50268042979 (commit bb209676, 2026-12-18) lost both macOS builds, so the release held 3 of 5 archives. The npm package stayed at the older version, but `npm-nightly/install.js` always downloads from the rolling release, so a macOS install got a 404.[^2]

## How it works

- Build jobs have `contents: read` and keep `tilth-<target>.*` as a workflow artifact named `nightly-<target>`.
- The `release` job (`needs: build`) downloads all artifacts and runs `scripts/verify_nightly_assets.py dist`. The script requires exactly ten files and checks each sidecar names its archive and matches its SHA-256.
- The job uploads the files to a draft release with tag `nightly-staging-<run_id>-<attempt>`. A draft creates no tag and no public URLs. The job then compares asset names and sizes with `dist/`.
- Only then does it delete the old `nightly` release and tag and publish the draft under `nightly`. This swap is two API calls. If the publish fails, the complete draft stays for a manual publish, and the next run deletes leftover staging drafts.
- `publish-npm` needs `release`, and `smoke-test` needs `publish-npm`.

## Gotchas

- Keep three lists in step: the build matrix, `ARCHIVES` in the script, and `PLATFORM_MAP` in `npm-nightly/install.js`. `tests/scripts/test_verify_nightly_assets.py` fails when they drift.
- macOS builds on `macos-26` (Apple silicon) can sit unassigned: GitHub cancels the job after about 15 minutes with "The job was not acquired by Runner of type hosted even after multiple attempts". This is hosted runner capacity, not a timeout or concurrency cancel in the workflow.[^3]

[^1]: .github/workflows/nightly.yml (release job)
[^2]: gh run view 50268042979; npm-nightly/install.js:33
[^3]: check-run annotations for jobs 155043097221 and 155043097224
