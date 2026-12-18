---
name: kanso-lab
description: Visually test and interact with Kanso OS GTK4 UI, themes, settings, and full hardware-accelerated virtual machines using the kanso-lab CLI.
---

# Kanso Lab

Use `kanso-lab` to visually verify Kanso OS changes in an isolated headless Wayland sandbox (fast, parallel, works on Linux, Windows, and macOS including Apple Silicon M-series without GPU or hypervisor) or in a full virtual machine built from the official Kanso OS ISO (hardware-accelerated on Linux KVM, Windows WHPX, and Intel macOS HVF).

## Choose the right target

- **Sandbox (`kanso-lab sandbox ...`)** — Default for GTK4 apps, Kanso Settings, Store, Welcome, Clipboard, Theme Picker, Wallpaper Picker, `gtk4-layer-shell` UI, and theme rendering. Uses ~250 MB RAM and starts in ~1 second; multiple parallel agents can each run their own named sandbox (`agent-a`, `agent-b`, etc.).
- **VM (`kanso-lab vm ...`)** — Use when testing full-system or Hyprland-specific behavior: live ISO boot, installer, Hyprland animations/IPC/rules, greeter/login, systemd units, or Polkit root helpers. On Apple Silicon macOS, use `sandbox` (x86_64 VMs cannot use HVF acceleration).

## Typical Sandbox workflow

1. Start an isolated sandbox for your task:
   ```bash
   kanso-lab sandbox start my-feature --repo /path/to/kanso-os
   ```
2. Sync local edits into the running sandbox whenever you change code:
   ```bash
   kanso-lab sandbox sync my-feature --repo /path/to/kanso-os
   ```
3. Launch an app or run commands inside the live Wayland session:
   ```bash
   kanso-lab sandbox exec my-feature --detach -- python3 /usr/lib/kanso/scripts/settings_app.py
   ```
4. Inspect live window/layer geometry as JSON:
   ```bash
   kanso-lab --json sandbox state my-feature
   ```
5. Take a screenshot (add `--grid` to draw a 100px coordinate overlay for aiming clicks):
   ```bash
   kanso-lab sandbox screenshot my-feature --out /tmp/settings.png --grid
   ```
6. Interact with the UI:
   ```bash
   kanso-lab sandbox click my-feature 420 260
   kanso-lab sandbox key my-feature Escape
   kanso-lab sandbox type my-feature "sea glass"
   ```
7. Always clean up when finished:
   ```bash
   kanso-lab sandbox stop my-feature
   ```

## Typical VM workflow

1. Claim an isolated disposable VM (instant CoW overlay from the official ISO golden image):
   ```bash
   kanso-lab vm claim my-feature
   ```
2. Sync local edits, execute commands, inspect state, or capture screenshots:
   ```bash
   kanso-lab vm sync my-feature --repo /path/to/kanso-os
   kanso-lab --json vm state my-feature
   kanso-lab vm screenshot my-feature --out /tmp/vm.png --grid
   ```
3. Release the lease when finished so other agents can use the VM slot:
   ```bash
   kanso-lab vm release my-feature
   ```
