# Kanso Lab

Tools to try [Kanso OS](https://github.com/zennbuilds/kanso-os) effortlessly or test changes in isolated environments:

- **Try Kanso OS (`kanso-try`)** — Friendly, zero-jargon launcher for anyone who wants to boot Kanso OS live or install it into a persistent virtual machine on Linux, Windows, or macOS (automatic ISO download + SHA-256 verification, seamless mouse with no `Ctrl+Alt+G` trap, crisp resolution, audio, and a transparent uninstaller).
- **Sandbox (`kanso-lab sandbox`)** — Headless Wayland (`wlroots`/`sway` + `pixman`) + GTK4 + `gtk4-layer-shell` containers (~250 MB RAM, starts in ~1 second). Run multiple isolated sandboxes in parallel on Linux, macOS, Windows, or cloud instances with Docker — no `/dev/kvm` or GPU required.
- **VM (`kanso-lab vm`)** — Full KVM virtual machines booted from the official Kanso OS ISO with real Hyprland, systemd, instant copy-on-write overlays, and RAM-aware concurrency limits (Linux KVM). Use for Hyprland compositor behavior, installer, greeter, systemd, and Polkit/root-helper changes.

## Try Kanso OS in a VM (`kanso-try`)

Run one command to launch the guided setup (pick an ISO from `~/Downloads`, enter a path, or download the latest official ISO with automatic SHA-256 verification):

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
- **Try Live** — Boot straight into the live Kanso OS desktop using zero permanent disk space.
- **Install & Keep** — Create a thin-provisioned persistent VM (default `25 GB`, only uses real space as files are written) and relaunch it anytime just by running `kanso-try`.
- **Smooth desktop defaults** — Hardware acceleration (`kvm` on Linux, `whpx` on Windows, `hvf` on Intel macOS), seamless absolute mouse pointer (no `Ctrl+Alt+G` trap), crisp `1440x900` (or custom) Intel-safe `virtio-vga` + SDL display, and working audio.
- **Guided dependency checks** — If QEMU or UEFI firmware is missing, prints the exact one-line install command (`pacman`, `apt`, `dnf`, `winget`, `brew`) and offers to run it after explicit confirmation.

Common commands:
```bash
kanso-try                  # Guided launcher (or relaunch a saved persistent VM)
kanso-try start --live     # Boot straight into Kanso OS Live
kanso-try start --install  # Create and boot a persistent VM
kanso-try list             # Show saved VMs and discovered ISOs
kanso-try reset            # Delete a saved VM to start fresh
kanso-try uninstall        # Remove VMs, config, cache, optional ISOs, binary, and optionally QEMU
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

During `kanso-lab setup`, choose **Sandbox**, **KVM VM**, or **Both** (at least one), and choose whether to install the agent skill (`SKILL.md`) globally (`~/.agents/skills/kanso-lab/`), into a custom folder (`--skill-dir <path>`), or skip it. The generated `SKILL.md` includes only the target(s) you enabled so agents don't waste context on unused tools. Re-run `kanso-lab setup` anytime to add, switch, or remove targets and regenerate `SKILL.md`.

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

## KVM VM Usage (Official ISO, Installer, Greeter, Root Helpers)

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
