# Kanso Lab

Tools to try [Kanso OS](https://github.com/zennbuilds/kanso-os) effortlessly or test changes in isolated environments:

- **Try Kanso OS (`kanso-try`)** — Minimal, zero-clutter Live launcher for anyone who wants to try Kanso OS in a temporary virtual machine on Linux, Windows, or macOS (one-click QEMU setup, automatic ISO download + SHA-256 verification, auto-boot straight into the live desktop with your keyboard layout, and one-click clean uninstallation).
- **Sandbox (`kanso-lab sandbox`)** — Headless Wayland (`wlroots`/`sway` + `pixman`) + GTK4 + `gtk4-layer-shell` containers (~250 MB RAM, starts in ~1 second). Run multiple isolated sandboxes in parallel on **Linux, Windows, and macOS (including Apple Silicon M-series)** with Docker — no GPU or hypervisor required.
- **VM (`kanso-lab vm`)** — Full hardware-accelerated QEMU virtual machines booted from the official Kanso OS ISO with real Hyprland, systemd, instant copy-on-write overlays, loopback TCP QMP control, portable `tar`/`ssh` sync, and RAM-aware concurrency limits. Hardware-accelerated on **Linux (KVM)**, **Windows (WHPX)**, and **Intel macOS (HVF)**. Use for Hyprland compositor behavior, installer, greeter, systemd, and Polkit/root-helper changes.

## Platform Support

| Platform | Sandbox (`kanso-lab sandbox`) | VM (`kanso-lab vm` / `kanso-try`) |
| --- | --- | --- |
| **Linux** (`x86_64` / `aarch64`) | Supported (Docker) | Hardware-accelerated on `x86_64` via **KVM** (`/dev/kvm`) |
| **Windows** (`x86_64`) | Supported (Docker Desktop) | Hardware-accelerated via **WHPX** (Windows Hypervisor Platform) |
| **macOS — Intel** (`x86_64`) | Supported (Docker / OrbStack / Colima) | Hardware-accelerated via **HVF** (Hypervisor.framework) |
| **macOS — Apple Silicon** (`aarch64` / M-series) | Supported (Docker / OrbStack / Colima) | No native `x86_64` hardware virtualization (use `sandbox`; `--allow-tcg` / software emulation is slower) |

## Try Kanso OS (`kanso-try`)

Run one command to open the visual **Try Kanso OS** launcher (nothing on your PC is changed, and no desktop or Start Menu clutter is added):

Linux / macOS:
```bash
curl -fsSL https://raw.githubusercontent.com/zennbuilds/kanso-lab/main/try.sh | bash
```

Windows (PowerShell):
```powershell
irm https://raw.githubusercontent.com/zennbuilds/kanso-lab/main/try.ps1 | iex
```

From a local checkout (requires Rust):
```bash
KANSO_TRY_FROM_SOURCE=1 ./try.sh
```

What `kanso-try` gives you out of the box:
- **Zero-prompt Live boot** — Automatically downloads and verifies the latest official Kanso OS ISO, applies your detected keyboard layout, and boots straight into the live desktop.
- **Smooth window & fullscreen top bar on every OS** — Hardware acceleration (`kvm` / `whpx` / `hvf`), SPICE + `virt-viewer` on Linux and Windows (hover fullscreen exit bar, live aspect-preserving window resize via `spice-vdagent`, and clipboard sharing), and native Cocoa hover menu bar on macOS.
- **Minimal footprint & clean uninstall** — No persistent VM disks or desktop icons. When you finish trying Kanso OS, click **Uninstall** (or run `kanso-try uninstall`) to remove the cached ISO, binary, PATH entry, and optionally only the tools that `kanso-try` installed.

Common commands (100% synced between GUI and CLI):
```bash
kanso-try                  # Open visual Try Kanso OS launcher
kanso-try --cli            # Terminal launcher (same flow, no browser needed)
kanso-try start            # Boot Kanso OS Live immediately (--keyboard de, --fullscreen, --iso <path>)
kanso-try doctor           # Check QEMU, OVMF, viewer, hardware acceleration, and cached ISO
kanso-try uninstall        # Cleanly remove cached ISO, binary, PATH entry, and optionally installed tools
```

## Developer & Agent Setup (`kanso-lab`)

Linux / macOS:
```bash
curl -fsSL https://raw.githubusercontent.com/zennbuilds/kanso-lab/main/init.sh | bash
```

Windows (PowerShell):
```powershell
irm https://raw.githubusercontent.com/zennbuilds/kanso-lab/main/init.ps1 | iex
```

From a local checkout (requires Rust):
```bash
KANSO_LAB_FROM_SOURCE=1 ./init.sh
```

During `kanso-lab setup`, choose **Sandbox**, **VM**, or **Both** (at least one), and choose whether to install the agent skill (`SKILL.md`) globally (`~/.agents/skills/kanso-lab/`), into a custom folder (`--skill-dir <path>`), or skip it. The generated `SKILL.md` includes only the target(s) you enabled so agents don't waste context on unused tools. Re-run `kanso-lab setup` anytime to add, switch, or remove targets and regenerate `SKILL.md`.

Check host readiness anytime:
```bash
kanso-lab doctor
```

## Sandbox Usage (UI, Shell, Themes, Settings)

```bash
# Start a named headless Wayland sandbox and sync your local kanso-os checkout
kanso-lab sandbox start my-feature --repo /path/to/kanso-os

# Sync edits whenever you change files
kanso-lab sandbox sync my-feature --repo /path/to/kanso-os

# Launch Kanso Settings inside the live Wayland session
kanso-lab sandbox exec my-feature --detach -- python3 /usr/lib/kanso/scripts/settings_app.py

# Inspect outputs and window geometry as JSON
kanso-lab --json sandbox state my-feature

# Capture a screenshot (add --grid for a 100px coordinate overlay)
kanso-lab sandbox screenshot my-feature --out /tmp/settings.png --grid

# Drive pointer & keyboard via native Wayland protocols (no root, no uinput)
kanso-lab sandbox click my-feature 420 260
kanso-lab sandbox key my-feature Escape
kanso-lab sandbox type my-feature "sea glass"

# Clean up
kanso-lab sandbox stop my-feature
```

## VM Usage (Official ISO, Installer, Greeter, Root Helpers)

Requires QEMU + OVMF UEFI firmware and hardware virtualization (`kvm` on Linux, **Windows Hypervisor Platform** on Windows with `winget install SoftwareFreedomConservancy.QEMU`, or `hvf` on Intel macOS). On Windows and Linux, `kanso-lab vm sync` works natively using `tar` over `ssh` (and uses `rsync` as a fast path on Unix when installed). QMP control and screendump fallback run cross-platform over loopback TCP (`127.0.0.1`).

```bash
# One-time: install the official Kanso OS ISO into a golden base image
kanso-lab vm init --iso /path/to/kanso-os-x86_64.iso

# Claim a disposable CoW overlay VM (or pass --iso to boot a live ISO directly)
kanso-lab vm claim installer-check

# Sync edits, inspect state, capture screenshots, interact
kanso-lab vm sync installer-check --repo /path/to/kanso-os
kanso-lab vm screenshot installer-check --out /tmp/vm.png --grid

# Release the VM when done
kanso-lab vm release installer-check
```

## Clean Uninstall

```bash
kanso-lab uninstall
```

Removes all Kanso Lab containers, Docker image, VM leases/images, config, cache, agent skill (global or custom), and binary with a concise per-item log, offers an optional confirmation prompt to remove detected system dependencies (Docker/QEMU), and optionally saves the uninstall log to a file (`--save-log <path>`).
