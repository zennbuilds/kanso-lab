use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::cli::SetupArgs;
use crate::doctor::collect_report;
use crate::paths::{LabConfig, LabPaths, SANDBOX_IMAGE};
use crate::sandbox;
use crate::util::{
    command_exists, expand_tilde, print_json, prompt_line, prompt_yes_no, run_capture,
};
use crate::vm;

#[derive(Debug, Serialize)]
struct SetupResult {
    sandbox_enabled: bool,
    vm_enabled: bool,
    skill_path: Option<String>,
    skill_variant: String,
    config_path: String,
    sandbox_image_ready: bool,
    cleaned_disabled: Vec<String>,
}

/// Render a context-lean SKILL.md tailored strictly to the enabled environment(s).
pub fn render_skill_md(sandbox_enabled: bool, vm_enabled: bool) -> String {
    let mut out = String::new();
    match (sandbox_enabled, vm_enabled) {
        (true, false) => {
            out.push_str(
                "---\n\
name: kanso-lab\n\
description: Visually test and interact with Kanso OS GTK4 UI, themes, and settings in isolated headless Wayland sandboxes using kanso-lab.\n\
---\n\n\
# Kanso Lab\n\n\
Use `kanso-lab sandbox` to visually verify Kanso OS GTK4 apps, Settings, Store, Welcome, Clipboard, Theme Picker, Wallpaper Picker, and `gtk4-layer-shell` UI in lightweight headless Wayland containers (~250 MB RAM, starts in ~1 second; multiple parallel agents can each run their own named sandbox).\n\n",
            );
            out.push_str(SANDBOX_SKILL_SECTION);
            out.push('\n');
            out.push_str(PARALLEL_HYGIENE_SECTION);
        }
        (false, true) => {
            out.push_str(
                "---\n\
name: kanso-lab\n\
description: Test Kanso OS in disposable hardware-accelerated virtual machines (Linux KVM, Windows WHPX, Intel macOS HVF) built from the official ISO using kanso-lab.\n\
---\n\n\
# Kanso Lab\n\n\
Use `kanso-lab vm` to test full-system Kanso OS behavior in disposable copy-on-write virtual machines (Linux KVM, Windows WHPX, or Intel macOS HVF): live ISO boot, installer, Hyprland compositor behavior, greeter/login, systemd units, and Polkit root helpers.\n\n",
            );
            out.push_str(VM_SKILL_SECTION);
            out.push('\n');
            out.push_str(PARALLEL_HYGIENE_SECTION);
        }
        _ => {
            out.push_str(
                "---\n\
name: kanso-lab\n\
description: Visually test and interact with Kanso OS GTK4 UI, themes, settings, and full hardware-accelerated virtual machines using kanso-lab.\n\
---\n\n\
# Kanso Lab\n\n\
Use `kanso-lab` to visually verify Kanso OS changes in an isolated headless Wayland sandbox (fast, parallel, works on Linux, Windows, and macOS including Apple Silicon without GPU or KVM) or in a full virtual machine built from the official Kanso OS ISO (hardware-accelerated on Linux KVM, Windows WHPX, and Intel macOS HVF).\n\n\
## Choose the right target\n\n\
- **Sandbox (`kanso-lab sandbox ...`)** — Default for GTK4 apps, Kanso Settings, Store, Welcome, Clipboard, Theme Picker, Wallpaper Picker, `gtk4-layer-shell` UI, theme rendering, and Python unit tests/ruff. Uses ~150–200 MB RAM, starts in ~1 second, bind-mounts your checkout read-only for 0ms live edits, and scales to 15+ parallel agents.\n\
- **VM (`kanso-lab vm ...`)** — Use when testing full-system or Hyprland-specific behavior: live ISO boot, installer, Hyprland animations/IPC/rules, greeter/login, systemd units, or Polkit root helpers. Uses 2 GiB RAM CoW overlays with QGA + QMP HID control. On Apple Silicon macOS, use `sandbox` (x86_64 VMs cannot use HVF acceleration).\n\n",
            );
            out.push_str(SANDBOX_SKILL_SECTION);
            out.push('\n');
            out.push_str(VM_SKILL_SECTION);
            out.push('\n');
            out.push_str(PARALLEL_HYGIENE_SECTION);
        }
    }
    out
}

const SANDBOX_SKILL_SECTION: &str = "\
## Sandbox workflow (default — fast, parallel, zero-copy)

1. Start an isolated sandbox bound read-only to your checkout/worktree (edits on host are live immediately in 0ms; ~150–200 MB RAM):
   ```bash
   kanso-lab --json sandbox start my-feature --repo /path/to/kanso-os
   ```
2. Launch a Kanso OS app (`settings`, `store`, `welcome`, `apps`, `commands`, `themes`, `power`, `clipboard`, `wallpaper`) — auto-waits for window and captures logs:
   ```bash
   kanso-lab --json sandbox launch my-feature settings --page appearance
   ```
3. Inspect the semantic GTK4 AT-SPI2 widget tree (roles, states, exact screen centers — no blind coordinate guessing):
   ```bash
   kanso-lab --json sandbox ui-tree my-feature --query \"Appearance\"
   ```
4. Interact semantically by label or via native Wayland pointer/keyboard (no root, no uinput):
   ```bash
   kanso-lab --json sandbox click my-feature --text \"Appearance\"
   kanso-lab sandbox drag my-feature 400 320 620 320
   kanso-lab sandbox key my-feature Escape
   kanso-lab sandbox type my-feature \"sea glass\"
   ```
5. Capture visual proof (supports `--window`, `--crop X,Y,W,H`, `--grid`, and `--diff baseline.png`):
   ```bash
   kanso-lab --json sandbox screenshot my-feature --out /tmp/after.png --diff /tmp/before.png
   ```
6. Run multi-step flows in one call, switch themes, inspect logs, or run Kanso OS Python tests/ruff inside the Arch sandbox:
   ```bash
   kanso-lab --json sandbox batch my-feature --steps '[{\"action\":\"click\",\"text\":\"Displays\"},{\"action\":\"wait\",\"ms\":200},{\"action\":\"screenshot\",\"out\":\"/tmp/displays.png\"}]'
   kanso-lab sandbox theme my-feature cloud --mode light
   kanso-lab sandbox logs my-feature --app settings
   kanso-lab sandbox test my-feature --pattern 'test_settings_*.py' --ruff
   ```
7. Reset state cleanly between scenarios (`<200ms`) or clean up when finished:
   ```bash
   kanso-lab sandbox reset my-feature
   kanso-lab sandbox stop my-feature
   ```
";

const VM_SKILL_SECTION: &str = "\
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
   kanso-lab --json vm click my-feature --text \"Scale\"
   kanso-lab --json vm screenshot my-feature --out /tmp/vm.png --grid
   kanso-lab vm logs my-feature --journal kanso-shell
   ```
4. Reset to a clean CoW overlay without losing your slot, or release when done:
   ```bash
   kanso-lab vm reset my-feature --wait-desktop
   kanso-lab vm release my-feature
   ```
";

const PARALLEL_HYGIENE_SECTION: &str = "\
## Parallel multi-agent rules

- Check fleet capacity anytime with `kanso-lab --json status`.
- Always pick a unique instance name tied to your task/branch (never stop or release another agent's sandbox or VM).
- Prefer `sandbox` whenever GTK4/UI/theme/Python verification is sufficient (~200 MB RAM, 15+ parallel sandboxes); reserve `vm` for Hyprland compositor, installer, greeter, systemd, and Polkit work.
- Always run `sandbox stop <name>` or `vm release <name>` when finished; run `kanso-lab prune` to reclaim dead or expired workloads.
";

pub fn run(paths: &LabPaths, args: &SetupArgs, json: bool) -> Result<()> {
    let previous = paths.load_config().ok().flatten();
    let (sandbox_enabled, vm_enabled) = resolve_selection(args, previous.as_ref())?;
    let chosen_skill_dir = resolve_skill_dir(paths, args, previous.as_ref(), json)?;

    // Remove stale SKILL.md if the user moved or skipped the skill directory during reconfiguration.
    if let Some(prev_dir) = previous.as_ref().and_then(|c| c.skill_dir.as_ref()) {
        if chosen_skill_dir.as_ref() != Some(prev_dir) && prev_dir.exists() {
            let _ = fs::remove_dir_all(prev_dir);
        }
    }

    let skill_variant = match (sandbox_enabled, vm_enabled) {
        (true, false) => "sandbox-only",
        (false, true) => "vm-only",
        _ => "both",
    }
    .to_string();

    let skill_path = if let Some(ref dir) = chosen_skill_dir {
        fs::create_dir_all(dir)?;
        let path = dir.join("SKILL.md");
        fs::write(&path, render_skill_md(sandbox_enabled, vm_enabled))?;
        Some(path)
    } else {
        None
    };

    // If reconfiguring and disabling a previously enabled environment, optionally clean its artifacts.
    let mut cleaned_disabled = Vec::new();
    if let Some(ref prev) = previous {
        if prev.sandbox_enabled && !sandbox_enabled {
            let clean = if args.yes || json {
                false
            } else {
                prompt_yes_no(
                    "Sandbox is now disabled. Stop/remove existing sandbox containers and Docker image?",
                    true,
                )?
            };
            if clean && command_exists("docker") {
                for sb in sandbox::list_containers().unwrap_or_default() {
                    let _ = run_capture("docker", &["rm", "-f", &sb.container]);
                    cleaned_disabled.push(format!("container {}", sb.container));
                }
                let _ = run_capture("docker", &["rmi", "-f", SANDBOX_IMAGE]);
                cleaned_disabled.push(format!("docker image {SANDBOX_IMAGE}"));
            }
        }
        if prev.vm_enabled && !vm_enabled {
            let clean = if args.yes || json {
                false
            } else {
                prompt_yes_no(
                    "VM is now disabled. Release active VM leases and delete cached VM images?",
                    true,
                )?
            };
            if clean {
                for st in vm::load_leases(paths).unwrap_or_default() {
                    vm::terminate_lease(paths, &st.lease);
                    cleaned_disabled.push(format!("vm lease {}", st.lease.name));
                }
                if paths.vm_dir().exists() {
                    let _ = fs::remove_dir_all(paths.vm_dir());
                    cleaned_disabled.push(format!("dir {}", paths.vm_dir().display()));
                }
            }
        }
    }

    let cfg = LabConfig {
        sandbox_enabled,
        vm_enabled,
        installed_version: env!("CARGO_PKG_VERSION").to_string(),
        skill_dir: chosen_skill_dir,
    };
    paths.save_config(&cfg)?;

    let mut sandbox_image_ready = false;
    if sandbox_enabled && !args.skip_build {
        let report = collect_report(paths);
        if report.sandbox_image_built {
            sandbox_image_ready = true;
        } else if report.docker_running {
            if !json {
                println!("Preparing sandbox image (pulling prebuilt image or building locally)...");
            }
            sandbox::pull_or_build_image(paths, json)?;
            sandbox_image_ready = true;
        } else if !json {
            println!("Note: Docker daemon is not running yet. Start Docker and run:");
            println!("  kanso-lab sandbox build");
        }
    }

    if vm_enabled {
        fs::create_dir_all(paths.vm_golden_dir())?;
        fs::create_dir_all(paths.vm_leases_dir())?;
        fs::create_dir_all(paths.vm_instances_dir())?;
        if !json {
            let report = collect_report(paths);
            if !report.hypervisor_available || !report.qemu_installed {
                println!("Note: Hardware-accelerated VM support (KVM/WHPX/HVF + QEMU) is not fully available yet on this machine.");
                if cfg!(target_os = "windows") {
                    println!("  Enable \"Windows Hypervisor Platform\" and install QEMU (`winget install SoftwareFreedomConservancy.QEMU`), then verify with: kanso-lab doctor");
                } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                    println!("  Apple Silicon macOS cannot hardware-accelerate x86_64 VMs; use `kanso-lab sandbox` instead.");
                } else if cfg!(target_os = "macos") {
                    println!(
                        "  Install QEMU (`brew install qemu`) and verify with: kanso-lab doctor"
                    );
                } else {
                    println!("  Install QEMU + OVMF on Linux and verify with: kanso-lab doctor");
                }
            } else if !report.golden_vm_ready {
                println!("Next step for VMs: initialize the golden base image (zero-touch unattended install):");
                println!("  kanso-lab vm init");
            }
        }
    }

    let result = SetupResult {
        sandbox_enabled,
        vm_enabled,
        skill_path: skill_path.as_ref().map(|p| p.display().to_string()),
        skill_variant,
        config_path: paths.config_file().display().to_string(),
        sandbox_image_ready,
        cleaned_disabled,
    };

    if json {
        return print_json(&result);
    }

    println!();
    println!("Kanso Lab setup complete:");
    println!(
        "  Sandbox (headless Wayland): {}",
        if sandbox_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!(
        "  VM (official-ISO):           {}",
        if vm_enabled { "enabled" } else { "disabled" }
    );
    println!(
        "  Agent skill ({}): {}",
        result.skill_variant,
        result.skill_path.as_deref().unwrap_or("skipped")
    );
    println!("  Config saved:                {}", result.config_path);
    println!();
    println!("Re-run `kanso-lab setup` anytime to add, switch, or remove targets.");
    Ok(())
}

fn resolve_skill_dir(
    paths: &LabPaths,
    args: &SetupArgs,
    previous: Option<&LabConfig>,
    json: bool,
) -> Result<Option<PathBuf>> {
    if args.no_skill {
        return Ok(None);
    }
    if let Some(ref custom) = args.skill_dir {
        return Ok(Some(normalize_skill_dir(custom)));
    }
    if args.yes || json {
        return Ok(Some(
            previous
                .and_then(|c| c.skill_dir.clone())
                .unwrap_or_else(|| paths.skill_dir.clone()),
        ));
    }

    println!();
    if let Some(prev_dir) = previous.and_then(|c| c.skill_dir.as_ref()) {
        println!(
            "Current agent skill location: {}",
            prev_dir.join("SKILL.md").display()
        );
    }
    println!("Where should the Kanso Lab agent skill (SKILL.md) be installed?");
    println!("  [1] Global (recommended) — {}", paths.skill_dir.display());
    println!("  [2] Custom folder        — Install into a specific directory (e.g. a repo's .agents/skills)");
    println!("  [3] Skip / remove        — Do not install SKILL.md");
    println!();

    loop {
        let choice = prompt_line("Skill location [1/2/3] (default 1): ")?;
        match choice.as_str() {
            "" | "1" => return Ok(Some(paths.skill_dir.clone())),
            "2" => {
                let raw = prompt_line("Target directory path: ")?;
                if raw.is_empty() {
                    println!("Please enter a non-empty directory path.");
                    continue;
                }
                let expanded = expand_tilde(&raw);
                return Ok(Some(normalize_skill_dir(&expanded)));
            }
            "3" => return Ok(None),
            other => println!("Invalid choice {:?}. Enter 1, 2, or 3.", other),
        }
    }
}

fn normalize_skill_dir(dir: &Path) -> PathBuf {
    if dir.file_name().and_then(|s| s.to_str()) == Some("kanso-lab") {
        dir.to_path_buf()
    } else {
        dir.join("kanso-lab")
    }
}

fn resolve_selection(args: &SetupArgs, previous: Option<&LabConfig>) -> Result<(bool, bool)> {
    if args.both || (args.sandbox && args.vm) {
        return Ok((true, true));
    }
    if args.sandbox {
        return Ok((true, false));
    }
    if args.vm {
        return Ok((false, true));
    }
    if args.yes {
        if let Some(prev) = previous {
            return Ok((prev.sandbox_enabled, prev.vm_enabled));
        }
        return Ok((true, false));
    }

    println!("Kanso Lab Setup");
    if let Some(prev) = previous {
        let current = match (prev.sandbox_enabled, prev.vm_enabled) {
            (true, false) => "Sandbox only",
            (false, true) => "VM only",
            (true, true) => "Both Sandbox + VM",
            (false, false) => "none",
        };
        println!("Currently configured: {current} (choosing a different option updates SKILL.md and offers to clean unused targets)");
    }
    println!("Choose which testing environments to enable (at least one is required):");
    println!("  [1] Sandbox only      — Lightweight headless Wayland + GTK4 containers (~250 MB RAM, Linux/macOS/Windows)");
    println!("  [2] VM only           — Full virtual machines from the official Kanso OS ISO (Linux KVM / Windows WHPX / Intel macOS HVF)");
    println!("  [3] Both Sandbox + VM — Fast UI sandboxes plus full-system VMs");
    println!();

    loop {
        let choice = prompt_line("Selection [1/2/3] (default 1): ")?;
        match choice.as_str() {
            "" | "1" => return Ok((true, false)),
            "2" => return Ok((false, true)),
            "3" => return Ok((true, true)),
            other => {
                println!(
                    "Invalid choice {:?}. Enter 1, 2, or 3 (at least one target must be enabled).",
                    other
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_selection_respects_minimum_one() {
        let a = SetupArgs {
            sandbox: true,
            vm: false,
            both: false,
            skill_dir: None,
            no_skill: false,
            skip_build: true,
            yes: false,
        };
        assert_eq!(resolve_selection(&a, None).unwrap(), (true, false));

        let b = SetupArgs {
            sandbox: false,
            vm: true,
            both: false,
            skill_dir: None,
            no_skill: false,
            skip_build: true,
            yes: false,
        };
        assert_eq!(resolve_selection(&b, None).unwrap(), (false, true));

        let c = SetupArgs {
            sandbox: false,
            vm: false,
            both: true,
            skill_dir: None,
            no_skill: false,
            skip_build: true,
            yes: false,
        };
        assert_eq!(resolve_selection(&c, None).unwrap(), (true, true));

        let d = SetupArgs {
            sandbox: false,
            vm: false,
            both: false,
            skill_dir: None,
            no_skill: false,
            skip_build: true,
            yes: true,
        };
        assert_eq!(resolve_selection(&d, None).unwrap(), (true, false));
    }

    #[test]
    fn adaptive_skill_includes_only_enabled_targets() {
        let sb_only = render_skill_md(true, false);
        assert!(sb_only.contains("sandbox start"));
        assert!(sb_only.contains("ui-tree"));
        assert!(!sb_only.contains("vm claim"));

        let vm_only = render_skill_md(false, true);
        assert!(vm_only.contains("vm claim"));
        assert!(vm_only.contains("vm init"));
        assert!(!vm_only.contains("sandbox start"));

        let both = render_skill_md(true, true);
        assert!(both.contains("sandbox start"));
        assert!(both.contains("vm claim"));
        assert!(both.contains("Choose the right target"));
        assert!(both.contains("Parallel multi-agent rules"));
    }

    #[test]
    fn normalizes_custom_skill_directory() {
        assert_eq!(
            normalize_skill_dir(Path::new("/tmp/repo/.agents/skills")),
            PathBuf::from("/tmp/repo/.agents/skills/kanso-lab")
        );
        assert_eq!(
            normalize_skill_dir(Path::new("/tmp/repo/.agents/skills/kanso-lab")),
            PathBuf::from("/tmp/repo/.agents/skills/kanso-lab")
        );
    }
}
