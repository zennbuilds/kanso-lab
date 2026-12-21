---
name: kanso-lab
description: Visually test and interact with Kanso OS GTK4 UI, themes, settings, and full hardware-accelerated virtual machines using kanso-lab.
---

# Kanso Lab

Use `kanso-lab` to visually verify Kanso OS changes in an isolated headless Wayland sandbox (fast, parallel, works on Linux, Windows, and macOS including Apple Silicon without GPU or KVM) or in a full virtual machine built from the official Kanso OS ISO (hardware-accelerated on Linux KVM, Windows WHPX, and Intel macOS HVF).

## Choose the right target

- **Sandbox (`kanso-lab sandbox ...`) — ALWAYS start here by default.** Uses ~150 MB RAM and boots in ~1s with 0ms live read-only repo mounts. Use for all GTK4 apps, Settings pages (Appearance, Bar, Notifications, etc.), Store, Welcome, Clipboard/Theme/Wallpaper pickers, `gtk4-layer-shell` UI, themes, and Python unit tests/ruff.
- **VM (`kanso-lab vm ...`) — ONLY when sandbox cannot test it.** Costs ~15× the RAM (~2.1 GiB) and ~15× the boot time (~15s); do **not** claim a VM for ordinary GTK4, Settings UI, or theme work. Reserve VMs strictly for Hyprland-backed behavior (`Displays` monitor layout/scale, `hyprctl` rules/animations, `kanso-shell` bar), greeter/login, systemd units, Polkit root helpers, or live ISO/installer testing. (On Apple Silicon macOS, always use `sandbox`.)

## Sandbox workflow (default — fast, parallel, zero-copy)

1. Start an isolated sandbox with a unique task name, bound read-only to your checkout/worktree (host edits are live immediately in 0ms):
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
   kanso-lab --json sandbox batch my-feature --steps '[{"action":"click","text":"Bar"},{"action":"wait","stable":true},{"action":"screenshot","out":"/tmp/bar.png"}]'
   kanso-lab sandbox theme my-feature cloud --mode light
   kanso-lab sandbox logs my-feature --app settings
   kanso-lab sandbox test my-feature --pattern 'test_settings_*.py' --ruff
   ```
7. Reset state cleanly between scenarios (`<200ms`) or stop your sandbox when finished (never stop another agent's instance):
   ```bash
   kanso-lab sandbox reset my-feature
   kanso-lab sandbox stop my-feature
   ```

## VM workflow (Hyprland, installer, greeter, systemd, Polkit only)

1. Claim an isolated 2 GiB CoW VM with a unique task name, wait for guest agent + Hyprland desktop, and sync your repo (use `--wait-slot 180` if parallel agents compete for RAM):
   ```bash
   kanso-lab --json vm claim my-feature --wait-desktop --repo /path/to/kanso-os --wait-slot 180
   ```
   For live ISO / installer TUI testing:
   ```bash
   kanso-lab --json vm claim iso-check --iso /path/to/kanso-os.iso          # kmscon installer TUI
   kanso-lab --json vm claim live-check --iso /path/to/kanso-os.iso --live  # Try Kanso Live desktop
   ```
2. Incremental sync after edits (transfers only changed files via QGA, zero SSH needed), inspect state/UI tree, drive hardware HID input, capture screenshots & logs:
   ```bash
   kanso-lab --json vm sync my-feature --repo /path/to/kanso-os --reload
   kanso-lab --json vm state my-feature
   kanso-lab --json vm launch my-feature settings --page displays
   kanso-lab --json vm ui-tree my-feature
   kanso-lab --json vm click my-feature --text "Scale"
   kanso-lab --json vm screenshot my-feature --out /tmp/vm.png --grid
   kanso-lab vm logs my-feature --journal kanso-shell
   ```
3. Reset to a clean CoW overlay without losing your slot, or release your VM when done (never release another agent's VM):
   ```bash
   kanso-lab vm reset my-feature --wait-desktop
   kanso-lab vm release my-feature
   ```
