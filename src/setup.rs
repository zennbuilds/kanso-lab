use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::cli::SetupArgs;
use crate::doctor::collect_report;
use crate::paths::{LabConfig, LabPaths, SANDBOX_IMAGE};
use crate::sandbox;
use crate::util::{command_exists, print_json, prompt_line, prompt_yes_no, run_capture};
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
- **Sandbox (`kanso-lab sandbox ...`)** — Default for GTK4 apps, Kanso Settings, Store, Welcome, Clipboard, Theme Picker, Wallpaper Picker, `gtk4-layer-shell` UI, and theme rendering. Uses ~250 MB RAM and starts in ~1 second; parallel agents can each run their own named sandbox.\n\
- **VM (`kanso-lab vm ...`)** — Use when testing full-system or Hyprland-specific behavior: live ISO boot, installer, Hyprland animations/IPC/rules, greeter/login, systemd units, or Polkit root helpers. On Apple Silicon macOS, use `sandbox` (x86_64 VMs cannot use HVF acceleration).\n\n",
            );
            out.push_str(SANDBOX_SKILL_SECTION);
            out.push('\n');
            out.push_str(VM_SKILL_SECTION);
        }
    }
    out
}

const SANDBOX_SKILL_SECTION: &str = "\
## Sandbox workflow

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
4. Inspect live output and window geometry as JSON:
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
   kanso-lab sandbox type my-feature \"sea glass\"
   ```
7. Always clean up when finished:
   ```bash
   kanso-lab sandbox stop my-feature
   ```
";

const VM_SKILL_SECTION: &str = "\
## VM workflow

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
                println!("Next step for VMs: initialize a golden base image from an official Kanso OS ISO:");
                println!("  kanso-lab vm init --iso /path/to/kanso-os-<version>-x86_64.iso");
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

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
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
        assert!(sb_only.contains("kanso-lab sandbox start"));
        assert!(!sb_only.contains("kanso-lab vm claim"));

        let vm_only = render_skill_md(false, true);
        assert!(vm_only.contains("kanso-lab vm claim"));
        assert!(!vm_only.contains("kanso-lab sandbox start"));

        let both = render_skill_md(true, true);
        assert!(both.contains("kanso-lab sandbox start"));
        assert!(both.contains("kanso-lab vm claim"));
        assert!(both.contains("Choose the right target"));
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
