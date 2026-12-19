# Contributing to Kanso Lab

Thank you for contributing to `kanso-lab` and `kanso-try`!

## Quick start

1. Create a descriptive branch from `main` (e.g., `fix/try-fullscreen`, `feat/vm-auto-detect`).
2. Keep changes scoped and cross-platform aware (Linux, Windows, and macOS).

### Running checks

```bash
# Formatting, lints, unit tests, and release build
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked

# Shell script linting (Linux/macOS)
shellcheck init.sh try.sh docker/entrypoint.sh
```

Every pull request runs the Rust matrix (Linux, macOS, Windows), `shellcheck`, and the headless Wayland sandbox smoke test in `.github/workflows/ci.yml`.

## Standards

- **One PR per issue**: Open a separate pull request for each bug fix or feature — do not combine multiple unrelated issues into a single PR. Link the issue with `Fixes #<number>`.
- **High-signal tests**: Add or extend unit tests covering new behavior or bug fixes (a bug-fix test should fail before the fix and pass with it).
- **Clear user copy**: Keep `kanso-try` prompts and errors plain and jargon-free for non-technical users.
- **No personal state or artifacts**: Never commit local ISOs, VM disks, screenshots, or hardcoded `/home/<user>` paths.
- **Release boundaries**: Do not bump versions, tag releases, or push container images in feature/fix PRs.
