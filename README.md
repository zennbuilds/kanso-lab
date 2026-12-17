# Kanso Lab

Optional bare-metal & KVM testing harness for [Kanso OS](https://github.com/zennbuilds/kanso-os) maintainers and contributors.

## What this repository is for

Most Kanso OS contributions only need the main repository (`git clone https://github.com/zennbuilds/kanso-os && make check`).

`kanso-lab` is the companion workspace for heavy local Linux testing that does not belong inside the main OS repository:

- **Disposable KVM virtual machines**: Booting and testing Arch/Kanso OS guests, installer flows, greeter/login transitions, root helpers, and live Hyprland UI regressions on a KVM-capable Linux host.
- **Parallel worktree & live-desktop tooling**: Safely previewing and switching branches on a bare-metal development machine without disrupting the main checkout.

## Status

Work in progress — the harness and portable setup script are being prepared and verified across fresh Linux hosts before being published here.
