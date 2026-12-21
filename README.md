# Kanso Lab

Tools to try [Kanso OS](https://github.com/zennbuilds/kanso-os) effortlessly or test changes in isolated environments:

- **Try Kanso OS (`kanso-try`)** — Minimal, zero-clutter Live launcher for anyone who wants to try Kanso OS in a temporary virtual machine on Linux, Windows, or macOS (one-click QEMU setup, automatic ISO download + SHA-256 verification, auto-boot straight into the live desktop with your keyboard layout, and one-click clean uninstallation).
- **Sandbox (`kanso-lab sandbox`)** — Headless Wayland (`wlroots`/`sway` + `pixman`) + GTK4 + `gtk4-layer-shell` + AT-SPI2 containers (~150–200 MB RAM, starts in ~1 second, zero-copy read-only repo bind mounts). Run 15+ isolated sandboxes in parallel on **Linux, Windows, and macOS (including Apple Silicon M-series)** with Docker — no GPU or hypervisor required.
- **VM (`kanso-lab vm`)** — Zero-touch unattended official-ISO QEMU virtual machines with real Hyprland, systemd, instant 2 GiB CoW overlays (`virtio-balloon` + `virtio-rng`), zero-SSH QEMU Guest Agent (QGA) control, QMP hardware HID input (works in installer TUI, greeter, and Hyprland), incremental delta sync, and lock-safe RAM-budgeted parallel slot queueing. Hardware-accelerated on **Linux (KVM)**, **Windows (WHPX)**, and **Intel macOS (HVF)**.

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

Check host readiness and parallel fleet capacity anytime:
```bash
kanso-lab doctor
kanso-lab status          # Host RAM budget, remaining parallel slots, active sandboxes & VMs
kanso-lab prune           # Reclaim crashed leases, exited containers, and idle workloads past TTL
```

## Sandbox Usage (UI, Shell, Themes, Settings, Python Tests)

```bash
# Start a named headless Wayland sandbox bound read-only to your local checkout (0ms live edits)
kanso-lab sandbox start my-feature --repo /path/to/kanso-os

# Launch any Kanso OS app (`settings`, `store`, `welcome`, `apps`, `commands`, `themes`, `power`, `clipboard`, `wallpaper`)
kanso-lab --json sandbox launch my-feature settings --page appearance

# Inspect live window geometry and the GTK4 AT-SPI2 widget tree (roles, states, exact screen coordinates)
kanso-lab --json sandbox state my-feature
kanso-lab --json sandbox ui-tree my-feature --query "Appearance"

# Click semantically by widget text or drive native Wayland pointer/drag/keyboard (no root, no uinput)
kanso-lab --json sandbox click my-feature --text "Appearance"
kanso-lab sandbox drag my-feature 400 320 620 320
kanso-lab sandbox key my-feature Escape
kanso-lab sandbox type my-feature "sea glass"

# Capture screenshots with optional coordinate grid, window/region crop, or pixel diff vs baseline
kanso-lab --json sandbox screenshot my-feature --out /tmp/after.png --grid --diff /tmp/before.png

# Run multi-step UI workflows in one call, switch themes, inspect app logs, or run Kanso OS tests/ruff
kanso-lab --json sandbox batch my-feature --steps '[{"action":"click","text":"Displays"},{"action":"wait","ms":200},{"action":"screenshot","out":"/tmp/displays.png"}]'
kanso-lab sandbox theme my-feature cloud --mode light
kanso-lab sandbox logs my-feature --app settings
kanso-lab sandbox test my-feature --pattern 'test_settings_*.py' --ruff

# Reset user state cleanly (<200ms) between runs or stop when finished
kanso-lab sandbox reset my-feature
kanso-lab sandbox stop my-feature
```

## VM Usage (Official ISO, Installer, Greeter, Hyprland, Systemd, Polkit)

Requires QEMU + OVMF UEFI firmware and hardware virtualization (`kvm` on Linux, **Windows Hypervisor Platform** on Windows with `winget install SoftwareFreedomConservancy.QEMU`, or `hvf` on Intel macOS). Uses zero-SSH **QEMU Guest Agent (QGA)** over loopback TCP for execution and incremental USTAR sync, plus **QMP hardware HID** input (works in installer TUI, greeter, and Hyprland) — identical across Linux, Windows, and macOS.

```bash
# One-time zero-touch golden base setup (auto-downloads/verifies latest official ISO or pass --iso)
kanso-lab vm init

# Claim a 2 GiB CoW VM, wait for Hyprland desktop, sync edits, and queue politely if RAM is full
kanso-lab --json vm claim my-feature --wait-desktop --repo /path/to/kanso-os --wait-slot 180

# Or test a live ISO directly (installer TUI by default, or --live for Try Kanso Live desktop)
kanso-lab --json vm claim iso-check --iso /path/to/kanso-os.iso
kanso-lab --json vm claim live-check --iso /path/to/kanso-os.iso --live

# Incremental sync (changed files only), inspect Hyprland & AT-SPI2 UI tree, interact, capture logs
kanso-lab --json vm sync my-feature --repo /path/to/kanso-os --reload
kanso-lab --json vm state my-feature
kanso-lab --json vm ui-tree my-feature
kanso-lab --json vm click my-feature --text "Scale"
kanso-lab --json vm screenshot my-feature --out /tmp/vm.png --grid
kanso-lab vm logs my-feature --journal kanso-shell

# Reset to a clean CoW overlay without giving up your slot, or release when done
kanso-lab vm reset my-feature --wait-desktop
kanso-lab vm release my-feature
```

## Clean Uninstall

```bash
kanso-lab uninstall
```

Removes all Kanso Lab containers, Docker image, VM leases/images, config, cache, agent skill (global or custom), and binary with a concise per-item log, offers an optional confirmation prompt to remove detected system dependencies (Docker/QEMU), and optionally saves the uninstall log to a file (`--save-log <path>`).
