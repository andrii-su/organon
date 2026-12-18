# CI and release checks

Every PR to `main` runs Rust and Python tests, lint, MCP protocol and filesystem
query contracts, a migration smoke test against the latest published binary,
and Package smoke builds. The Security workflow reviews new dependencies and
analyzes Rust and Python with CodeQL. Dependabot updates Cargo, uv, and Actions
dependencies weekly.
Dependency Review requires GitHub Dependency Graph and vulnerability alerts to
be enabled in the repository's Advanced Security settings.

The migration smoke creates a database with the previous release, opens it with
the current binary, and checks that its entities and history survive while new
changes remain recordable. The filesystem query contract uses a small local
fixture and checks FTS search, route candidates, context, impact, and history
through MCP without downloading an embedding model.

"Sources against rclone" (`sources-rclone.yml`, weekly, by hand, and on PRs
that touch the source adapters) syncs the S3 and WebDAV sources against
`rclone serve s3` and `rclone serve webdav` on localhost with
`tests/rclone_sources.py`: a full sync, an update/delete/create round, a no-op
sync, and wrong credentials failing as auth errors. rclone is a pinned
release whose SHA-256 is checked before it runs; bump `PINNED_RCLONE_VERSION` and
`PINNED_RCLONE_SHA256` together (from the release's `SHA256SUMS`).

After a merged PR labelled `release` passes CI, Security, and Package smoke,
the release coordinator creates a SemVer tag (unlabelled merges are not
released; a manual Package smoke run with `release` checked releases `main`,
which is also how to release a PR labelled only after its release job ran).
Release and Docker workflows publish from that tag. The Release workflow verifies all four archives and checksums, downloads the Linux
archive, runs its binary, and compares its version with the tag. The Docker
workflow pulls the pushed image by digest and checks its version. Both workflows
generate and verify build attestations. A failed publication or verification is
visible as a failed workflow run.

Package smoke and Release cache Rust build inputs by runner OS, target, and
Cargo lockfile. Docker builds use the GitHub Actions BuildKit cache. Check the
Actions usage and performance metrics to compare run times after the caches
warm up.
