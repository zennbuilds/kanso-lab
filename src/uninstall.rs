use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::cli::UninstallArgs;
use crate::doctor::find_qemu_tool;
use crate::paths::{LabPaths, SANDBOX_IMAGE};
use crate::sandbox;
use crate::util::{
    command_exists, expand_tilde, print_json, prompt_line, prompt_yes_no, run_capture,
};
use crate::vm;

#[derive(Debug, Serialize)]
struct UninstallSummary {
    dry_run: bool,
    removed_sandboxes: Vec<String>,
    removed_sandbox_image: bool,
    released_vms: Vec<String>,
    removed_paths: Vec<String>,
    dependency_uninstall_attempted: bool,
    actions: Vec<String>,
    saved_log: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DepRemovalPlan {
    pub label: &'static str,
    pub command: Vec<String>,
}

pub fn run(paths: &LabPaths, args: &UninstallArgs, json: bool) -> Result<()> {
    let sandboxes = if command_exists("docker") {
        sandbox::list_containers().unwrap_or_default()
    } else {
        Vec::new()
    };
    let vm_leases = vm::load_leases(paths).unwrap_or_default();
    let cfg = paths.load_config().ok().flatten();

    let mut target_paths: Vec<PathBuf> = vec![
        paths.cache_dir.clone(),
        paths.config_dir.clone(),
        paths.skill_dir.clone(),
    ];
    if let Some(custom_skill) = cfg.and_then(|c| c.skill_dir) {
        if !target_paths.contains(&custom_skill) {
            target_paths.push(custom_skill);
        }
    }
    let installed_bin = paths.bin_dir.join(if cfg!(windows) {
        "kanso-lab.exe"
    } else {
        "kanso-lab"
    });
    if installed_bin.exists() {
        target_paths.push(installed_bin.clone());
    }

    if !args.yes && !args.dry_run && !json {
        println!("This will remove all Kanso Lab state from your system:");
        if !sandboxes.is_empty() {
            println!(
                "  - {} sandbox container(s) and `{SANDBOX_IMAGE}` image",
                sandboxes.len()
            );
        } else {
            println!("  - `{SANDBOX_IMAGE}` Docker image (if present)");
        }
        if !vm_leases.is_empty() {
            println!("  - {} running/claimed VM lease(s)", vm_leases.len());
        }
        for p in &target_paths {
            if p.exists() {
                println!("  - {}", p.display());
            }
        }
        if !prompt_yes_no("Proceed with uninstalling Kanso Lab?", false)? {
            println!("Uninstall cancelled.");
            return Ok(());
        }
    }

    let mut summary = UninstallSummary {
        dry_run: args.dry_run,
        removed_sandboxes: Vec::new(),
        removed_sandbox_image: false,
        released_vms: Vec::new(),
        removed_paths: Vec::new(),
        dependency_uninstall_attempted: false,
        actions: Vec::new(),
        saved_log: None,
    };

    let prefix = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };

    // 1. Stop and remove sandbox containers + image
    for sb in sandboxes {
        if !args.dry_run {
            let _ = run_capture("docker", &["rm", "-f", &sb.container]);
        }
        record_action(
            &mut summary.actions,
            format!("{prefix} container {}", sb.container),
            json,
        );
        summary.removed_sandboxes.push(sb.name);
    }
    if command_exists("docker") {
        let has_img = run_capture("docker", &["image", "inspect", SANDBOX_IMAGE])
            .map(|o| o.status.success())
            .unwrap_or(false);
        if has_img {
            if !args.dry_run {
                let _ = run_capture("docker", &["rmi", "-f", SANDBOX_IMAGE]);
            }
            record_action(
                &mut summary.actions,
                format!("{prefix} docker image {SANDBOX_IMAGE}"),
                json,
            );
            summary.removed_sandbox_image = true;
        }
    }

    // 2. Shut down and release all VM leases
    for st in vm_leases {
        if !args.dry_run {
            vm::terminate_lease(paths, &st.lease);
        }
        record_action(
            &mut summary.actions,
            format!(
                "{} VM lease {} (PID {})",
                if args.dry_run {
                    "would release"
                } else {
                    "released"
                },
                st.lease.name,
                st.lease.pid
            ),
            json,
        );
        summary.released_vms.push(st.lease.name);
    }

    // 3. Delete cache, config, agent skill (global or custom), and installed binary
    for p in target_paths {
        if !p.exists() {
            continue;
        }
        let kind = if p.is_dir() { "dir" } else { "file" };
        if !args.dry_run {
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
        record_action(
            &mut summary.actions,
            format!("{prefix} {kind} {}", p.display()),
            json,
        );
        summary.removed_paths.push(p.display().to_string());
    }

    // 4. Optional dependency removal prompt — asked even if dependencies were already installed beforehand.
    let dep_plans = detect_dependency_removal_plans();
    if !dep_plans.is_empty() && !args.keep_deps && !args.dry_run {
        let should_remove = if args.remove_deps {
            true
        } else if args.yes || json {
            false
        } else {
            println!();
            println!("Detected system dependencies used by Kanso Lab (whether installed by Kanso Lab or already present):");
            for plan in &dep_plans {
                println!("  - {}: {}", plan.label, plan.command.join(" "));
            }
            prompt_yes_no(
                "Do you also want to uninstall these dependencies from your system?",
                false,
            )?
        };

        if should_remove {
            summary.dependency_uninstall_attempted = true;
            for plan in &dep_plans {
                let cmd_line = plan.command.join(" ");
                record_action(
                    &mut summary.actions,
                    format!("ran dependency uninstall ({}): {}", plan.label, cmd_line),
                    json,
                );
                if let Some((prog, rest)) = plan.command.split_first() {
                    let _ = Command::new(prog)
                        .args(rest)
                        .stdin(Stdio::inherit())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit())
                        .status();
                }
            }
        }
    }

    // 5. Optional uninstall audit log export
    if let Some(ref log_path) = args.save_log {
        write_audit_log("kanso-lab", log_path, summary.dry_run, &summary.actions)?;
        summary.saved_log = Some(log_path.display().to_string());
    } else if !args.dry_run && !args.yes && !json && !summary.actions.is_empty() {
        println!();
        if prompt_yes_no("Save the uninstall log to a file?", false)? {
            let default_log = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("kanso-lab-uninstall.log");
            let entered = prompt_line(&format!("Log file path [{}]: ", default_log.display()))?;
            let dest = if entered.is_empty() {
                default_log
            } else {
                expand_tilde(&entered)
            };
            write_audit_log("kanso-lab", &dest, summary.dry_run, &summary.actions)?;
            println!("Saved uninstall log to {}", dest.display());
            summary.saved_log = Some(dest.display().to_string());
        }
    }

    if json {
        return print_json(&summary);
    }

    if args.dry_run {
        println!("Dry run complete. No files were removed.");
    } else {
        println!("Kanso Lab has been cleanly uninstalled.");
        if cfg!(windows) && installed_bin.exists() {
            println!(
                "Note: Windows locks running executables. Delete {} manually after this command exits.",
                installed_bin.display()
            );
        }
    }
    Ok(())
}

fn record_action(actions: &mut Vec<String>, entry: String, json: bool) {
    if !json {
        println!("  [uninstall] {entry}");
    }
    actions.push(entry);
}

pub fn write_audit_log(
    tool_name: &str,
    path: &Path,
    dry_run: bool,
    actions: &[String],
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut text = format!("{tool_name} uninstall log (unix={ts}, dry_run={dry_run})\n");
    for line in actions {
        text.push_str(&format!("- {line}\n"));
    }
    fs::write(path, text)?;
    Ok(())
}

pub fn detect_qemu_removal_plan() -> Option<DepRemovalPlan> {
    find_qemu_tool("qemu-system-x86_64")?;

    #[cfg(target_os = "linux")]
    {
        if command_exists("pacman") {
            return Some(DepRemovalPlan {
                label: "QEMU + OVMF",
                command: vec!["sudo", "pacman", "-Rns", "qemu-desktop", "edk2-ovmf"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        } else if command_exists("apt-get") {
            return Some(DepRemovalPlan {
                label: "QEMU + OVMF",
                command: vec!["sudo", "apt-get", "remove", "qemu-system-x86", "ovmf"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        } else if command_exists("dnf") {
            return Some(DepRemovalPlan {
                label: "QEMU + OVMF",
                command: vec!["sudo", "dnf", "remove", "qemu-system-x86", "edk2-ovmf"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if command_exists("brew") {
            return Some(DepRemovalPlan {
                label: "QEMU",
                command: vec!["brew", "uninstall", "qemu"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            return Some(DepRemovalPlan {
                label: "QEMU",
                command: vec!["winget", "uninstall", "SoftwareFreedomConservancy.QEMU"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    None
}

fn detect_dependency_removal_plans() -> Vec<DepRemovalPlan> {
    let has_docker = command_exists("docker");
    let mut plans = Vec::new();

    #[cfg(target_os = "linux")]
    {
        if has_docker {
            if command_exists("pacman") {
                plans.push(DepRemovalPlan {
                    label: "Docker",
                    command: vec!["sudo", "pacman", "-Rns", "docker"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                });
            } else if command_exists("apt-get") {
                plans.push(DepRemovalPlan {
                    label: "Docker",
                    command: vec!["sudo", "apt-get", "remove", "docker.io"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                });
            } else if command_exists("dnf") {
                plans.push(DepRemovalPlan {
                    label: "Docker",
                    command: vec!["sudo", "dnf", "remove", "docker"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                });
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if has_docker && command_exists("brew") {
            plans.push(DepRemovalPlan {
                label: "Docker / Colima",
                command: vec!["brew", "uninstall", "docker", "colima"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if has_docker && command_exists("winget") {
            plans.push(DepRemovalPlan {
                label: "Docker Desktop",
                command: vec!["winget", "uninstall", "Docker.DockerDesktop"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    if let Some(qemu_plan) = detect_qemu_removal_plan() {
        plans.push(qemu_plan);
    }

    let _ = has_docker;
    plans
}
