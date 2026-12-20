---
name: kanso-lab
description: Visually test and interact with Kanso OS GTK4 UI, themes, settings, and full hardware-accelerated virtual machines using the kanso-lab CLI.
---

# Kanso Lab

Use `kanso-lab` to visually verify Kanso OS changes in an isolated headless Wayland sandbox (fast, parallel, works on Linux, Windows, and macOS including Apple Silicon M-series without GPU or hypervisor) or in a full virtual machine built from the official Kanso OS ISO (hardware-accelerated on Linux KVM, Windows WHPX, and Intel macOS HVF).

## Choose the right target

- **Sandbox (`kanso-lab sandbox ...`)** — Default for GTK4 apps, Kanso Settings, Store, Welcome, Clipboard, Theme Picker, Wallpaper Picker, `gtk4-layer-shell` UI, theme rendering, and Python unit tests/ruff. Uses ~150–200 MB RAM, starts in ~1 second, bind-mounts your checkout read-only for 0ms live edits, and scales to 15+ parallel agents.
- **VM (`kanso-lab vm ...`)** — Use when testing full-system or Hyprland-specific behavior: live ISO boot, installer, Hyprland animations/IPC/rules, greeter/login, systemd units, or Polkit root helpers. Uses 2 GiB CoW overlays with zero-SSH QGA + QMP HID control. On Apple Silicon macOS, use `sandbox` (x86_64 VMs cannot use HVF acceleration).

## Sandbox workflow (default — fast, parallel, zero-copy)

1. Start an isolated sandbox bound read-only to your checkout/worktree (edits on host are live immediately in 0ms):
   ```bash
   kanso-lab --json sandbox start my-feature --repo /path/to/kanso-os
   ```
2. Launch a Kanso OS app (`settings`, `store`, `welcome`, `apps`, `commands`, `themes`, `power`, `clipboard`, `wallpaper`) — auto-waits for window and captures logs:
   ```bash
   kanso-lab --json sandbox launch my-feature settings --page appearance
   ```
3. Inspect the semantic GTK4 AT-SPI2 widget tree (roles, states, exact screen centers — no blind coordinate guessing):
   ```bash
   kanso-lab --json sandbox ui-tree my-feature --query "Appearance"
   ```
4. Interact semantically by label or via native Wayland pointer/keyboard (no root, no uinput):
   ```bash
   kanso-lab --json sandbox click my-feature --text "Appearance"
   kanso-lab sandbox drag my-feature 400 320 620 320
   kanso-lab sandbox key my-feature Escape
   kanso-lab sandbox type my-feature "sea glass"
   ```
5. Capture visual proof (supports `--window`, `--crop X,Y,W,H`, `--grid`, and `--diff baseline.png`):
   ```bash
   kanso-lab --json sandbox screenshot my-feature --out /tmp/after.png --diff /tmp/before.png
   ```
6. Run multi-step flows in one call, switch themes, inspect logs, or run Kanso OS Python tests/ruff inside the Arch sandbox:
   ```bash
   kanso-lab --json sandbox batch my-feature --steps '[{"action":"click","text":"Displays"},{"action":"wait","ms":200},{"action":"screenshot","out":"/tmp/displays.png"}]'
   kanso-lab sandbox theme my-feature cloud --mode light
   kanso-lab sandbox logs my-feature --app settings
   kanso-lab sandbox test my-feature --pattern 'test_settings_*.py' --ruff
   ```
7. Reset state cleanly between scenarios (`<200ms`) or clean up when finished:
   ```bash
   kanso-lab sandbox reset my-feature
   kanso-lab sandbox stop my-feature
   ```

## VM workflow (full OS, Hyprland, installer, greeter, systemd, Polkit)

1. One-time zero-touch golden base setup (auto-downloads/verifies latest ISO or uses `--iso`, runs unattended CIDATA install + enables QGA + autologin):
   ```bash
   kanso-lab vm init
   ```
2. Claim an isolated 2 GiB CoW VM, wait for guest agent + Hyprland desktop, and sync your repo (use `--wait-slot 180` when parallel agents compete for RAM):
   ```bash
   kanso-lab --json vm claim my-feature --wait-desktop --repo /path/to/kanso-os --wait-slot 180
   ```
   For live ISO / installer TUI testing:
   ```bash
   kanso-lab --json vm claim iso-check --iso /path/to/kanso-os.iso          # kmscon installer TUI
   kanso-lab --json vm claim live-check --iso /path/to/kanso-os.iso --live  # Try Kanso Live desktop
   ```
3. Incremental sync after edits (transfers only changed files via QGA, zero SSH needed), inspect state/UI tree, drive hardware HID input, capture screenshots & logs:
   ```bash
   kanso-lab --json vm sync my-feature --repo /path/to/kanso-os --reload
   kanso-lab --json vm state my-feature
   kanso-lab --json vm launch my-feature settings --page displays
   kanso-lab --json vm ui-tree my-feature
   kanso-lab --json vm click my-feature --text "Scale"
   kanso-lab --json vm screenshot my-feature --out /tmp/vm.png --grid
   kanso-lab vm logs my-feature --journal kanso-shell
   ```
4. Reset to a clean CoW overlay without losing your slot, or release when done:
   ```bash
   kanso-lab vm reset my-feature --wait-desktop
   kanso-lab vm release my-feature
   ```

## Parallel multi-agent rules

- Check fleet capacity anytime with `kanso-lab --json status`.
- Always pick a unique instance name tied to your task/branch (never stop or release another agent's sandbox or VM).
- Prefer `sandbox` whenever GTK4/UI/theme/Python verification is sufficient (~200 MB RAM, 15+ parallel sandboxes); reserve `vm` for Hyprland compositor, installer, greeter, systemd, and Polkit work.
- Always run `sandbox stop <name>` or `vm release <name>` when finished; run `kanso-lab prune` to reclaim dead or expired workloads.
