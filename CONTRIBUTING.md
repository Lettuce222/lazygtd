# Contributing

Use the repository's pinned Rust toolchain and a C compiler for bundled SQLite.
Run these checks on the branch before opening a pull request:

    cargo fmt --all -- --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked
    cargo run --locked -- --demo
    python3 -m unittest discover -s .github/scripts -p test_release_plan.py
    python3 -m unittest discover -s scripts -p 'test_*.py'

Use synthetic fixtures and temporary databases in tests. Do not add private
task data, agent settings, credentials, built executables, or local DB files.
Include reproduction steps and the platform when reporting a bug. See
[SECURITY.md](SECURITY.md) for vulnerability reports.

## Versioning

The first normal release is `v0.1.0`. Each push to `main` runs CI. GitHub
Actions reads all non-merge commits since the highest published normal
release and applies the largest applicable bump once. Use Conventional
Commits in individual commits and squash titles. Scopes are optional.

| Commit | Before 1.0 | From 1.0 |
| --- | --- | --- |
| `fix:`, `perf:`, `revert:`, `build(deps):` or other `build:` | Patch | Patch |
| `feat:` | Minor | Minor |
| `feat(cli)!:` or any type with `!`, `BREAKING CHANGE:` or `BREAKING-CHANGE:` footer | Minor | Major |
| Other messages, including `docs:`, `test:` and `ci:` alone | No release | No release |

Mark incompatible changes to documented CLI flags, JSON output, configuration
or agent interfaces as breaking and explain the migration in the footer.
For example, a fix and a feature after `v0.1.3` produce `v0.2.0`.

Git tags and GitHub Releases track published versions. The root versions in
`Cargo.toml` and `Cargo.lock` set the minimum version for builds from source.
Raise both together to explicitly start a new series such as `1.0.0`.
CI stamps both files in the build workspace only. It publishes the tested
commit after all checks pass. Retrying a failed publish reuses that commit's
tag. The local installer stamps its exported copy only.
