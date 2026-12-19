## Summary
<!-- Briefly describe what changed and why. One PR per issue — do not combine multiple unrelated issues into a single pull request. -->

Fixes #

## Verification
- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --all-targets --locked -- -D warnings` passes
- [ ] `cargo test --locked` passes (with focused regression tests added/updated)
- [ ] `shellcheck init.sh try.sh docker/entrypoint.sh` passes (if shell scripts changed)

## Platform / live notes
<!-- Note which OS/hypervisor was tested live (Linux KVM, Windows WHPX, macOS HVF/TCG, Docker sandbox), or write "N/A". -->
