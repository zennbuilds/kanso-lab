use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::paths::{LabPaths, SANDBOX_IMAGE};
use crate::util::{
    command_exists, host_ram_mb, print_json, recommended_max_sandboxes, recommended_max_vms,
    run_capture,
};

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub os: String,
    pub arch: String,
    pub host_ram_mb: Option<u64>,
    pub recommended_max_sandboxes: Option<usize>,
    pub recommended_max_vms: Option<usize>,
    pub docker_cli: bool,
    pub docker_running: bool,
    pub sandbox_image_built: bool,
    pub kvm_available: bool,
    pub qemu_installed: bool,
    pub qemu_img_installed: bool,
    pub ovmf_code: Option<String>,
    pub golden_vm_ready: bool,
    pub skill_installed: bool,
    pub configured_sandbox: Option<bool>,
    pub configured_vm: Option<bool>,
}

pub fn find_ovmf_pair() -> Option<(PathBuf, PathBuf)> {
    let candidates = [
        (
            "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
        ),
        (
            "/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd",
        ),
        (
            "/usr/share/edk2/x64/OVMF_CODE.fd",
            "/usr/share/edk2/x64/OVMF_VARS.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
        (
            "/usr/share/qemu/edk2-x86_64-code.fd",
            "/usr/share/qemu/edk2-i386-vars.fd",
        ),
        (
            "/opt/homebrew/share/qemu/edk2-x86_64-code.fd",
            "/opt/homebrew/share/qemu/edk2-i386-vars.fd",
        ),
        (
            "/usr/local/share/qemu/edk2-x86_64-code.fd",
            "/usr/local/share/qemu/edk2-i386-vars.fd",
        ),
        (
            r"C:\Program Files\qemu\share\edk2-x86_64-code.fd",
            r"C:\Program Files\qemu\share\edk2-i386-vars.fd",
        ),
    ];
    for (code, vars) in candidates {
        let c = Path::new(code);
        let v = Path::new(vars);
        if c.is_file() && v.is_file() {
            return Some((c.to_path_buf(), v.to_path_buf()));
        }
    }

    // Fallback: locate firmware relative to the installed qemu-system-x86_64 binary
    // (covers custom Windows/macOS install prefixes such as Scoop, Chocolatey, or Homebrew).
    if let Ok(qemu_path) = which::which("qemu-system-x86_64") {
        if let Some(bin_dir) = qemu_path.parent() {
            let mut share_dirs = vec![bin_dir.join("share"), bin_dir.join("share").join("qemu")];
            if let Some(prefix) = bin_dir.parent() {
                share_dirs.push(prefix.join("share").join("qemu"));
                share_dirs.push(prefix.join("share"));
            }
            for dir in share_dirs {
                let code = dir.join("edk2-x86_64-code.fd");
                if code.is_file() {
                    for vars_name in ["edk2-x86_64-vars.fd", "edk2-i386-vars.fd"] {
                        let vars = dir.join(vars_name);
                        if vars.is_file() {
                            return Some((code, vars));
                        }
                    }
                }
            }
        }
    }

    None
}

pub fn collect_report(paths: &LabPaths) -> DoctorReport {
    let ram = host_ram_mb();
    let docker_cli = command_exists("docker");
    let docker_running = docker_cli
        && run_capture("docker", &["info", "--format", "{{.ServerVersion}}"])
            .map(|o| o.status.success())
            .unwrap_or(false);
    let sandbox_image_built = docker_running
        && run_capture("docker", &["image", "inspect", SANDBOX_IMAGE])
            .map(|o| o.status.success())
            .unwrap_or(false);
    let kvm_available = cfg!(target_os = "linux") && Path::new("/dev/kvm").exists();
    let qemu_installed = command_exists("qemu-system-x86_64");
    let qemu_img_installed = command_exists("qemu-img");
    let ovmf_code = find_ovmf_pair().map(|(c, _)| c.display().to_string());
    let golden_vm_ready = paths.vm_golden_disk().is_file() && paths.vm_golden_ovmf_vars().is_file();
    let cfg = paths.load_config().ok().flatten();
    let effective_skill_dir = cfg
        .as_ref()
        .and_then(|c| c.skill_dir.clone())
        .unwrap_or_else(|| paths.skill_dir.clone());
    let skill_installed = effective_skill_dir.join("SKILL.md").is_file();

    DoctorReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        host_ram_mb: ram,
        recommended_max_sandboxes: ram.map(recommended_max_sandboxes),
        recommended_max_vms: ram.map(|r| recommended_max_vms(r, 4096)),
        docker_cli,
        docker_running,
        sandbox_image_built,
        kvm_available,
        qemu_installed,
        qemu_img_installed,
        ovmf_code,
        golden_vm_ready,
        skill_installed,
        configured_sandbox: cfg.as_ref().map(|c| c.sandbox_enabled),
        configured_vm: cfg.as_ref().map(|c| c.vm_enabled),
    }
}

pub fn run(paths: &LabPaths, json: bool) -> Result<()> {
    let report = collect_report(paths);
    if json {
        return print_json(&report);
    }

    println!("Kanso Lab environment ({} / {})", report.os, report.arch);
    if let Some(ram) = report.host_ram_mb {
        println!(
            "  Host RAM:           {:.1} GiB (recommended parallel: {} sandboxes, {} VMs @ 4 GiB)",
            ram as f64 / 1024.0,
            report.recommended_max_sandboxes.unwrap_or(2),
            report.recommended_max_vms.unwrap_or(1)
        );
    }
    println!(
        "  Agent skill:        {} ({})",
        yes_no(report.skill_installed),
        paths.skill_dir.join("SKILL.md").display()
    );
    println!();
    println!("Sandbox (headless Wayland + GTK4 container):");
    println!("  Docker CLI:         {}", yes_no(report.docker_cli));
    println!("  Docker daemon:      {}", yes_no(report.docker_running));
    println!(
        "  Sandbox image:      {}",
        yes_no(report.sandbox_image_built)
    );
    println!();
    println!("VM (official-ISO KVM virtual machine):");
    println!("  /dev/kvm:           {}", yes_no(report.kvm_available));
    println!("  qemu-system-x86_64: {}", yes_no(report.qemu_installed));
    println!(
        "  qemu-img:           {}",
        yes_no(report.qemu_img_installed)
    );
    println!(
        "  OVMF UEFI firmware: {}",
        report.ovmf_code.as_deref().unwrap_or("missing")
    );
    println!("  Golden base image:  {}", yes_no(report.golden_vm_ready));

    Ok(())
}

fn yes_no(ok: bool) -> &'static str {
    if ok {
        "ok"
    } else {
        "missing"
    }
}
