use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::budget::DEFAULT_VM_RAM_MB;
use crate::paths::{LabPaths, SANDBOX_IMAGE, SANDBOX_IMAGE_SCHEMA};
use crate::sandbox;
use crate::util::{
    command_exists, host_available_ram_mb, host_ram_mb, print_json, recommended_max_sandboxes,
    recommended_max_vms, run_capture,
};
use crate::vm;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HypervisorBackend {
    Kvm,
    Whpx,
    Hvf,
    None,
}

impl HypervisorBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kvm => "kvm",
            Self::Whpx => "whpx",
            Self::Hvf => "hvf",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub os: String,
    pub arch: String,
    pub host_ram_mb: Option<u64>,
    pub host_available_ram_mb: Option<u64>,
    pub host_cpus: usize,
    pub recommended_max_sandboxes: Option<usize>,
    pub recommended_max_vms: Option<usize>,
    pub recommended_max_vms_2gb: Option<usize>,
    pub docker_cli: bool,
    pub docker_running: bool,
    pub sandbox_image_built: bool,
    pub sandbox_image_schema: Option<String>,
    pub sandbox_image_current: bool,
    pub kvm_available: bool,
    pub hypervisor_available: bool,
    pub hypervisor_backend: HypervisorBackend,
    pub qemu_installed: bool,
    pub qemu_img_installed: bool,
    pub ovmf_code: Option<String>,
    pub golden_vm_ready: bool,
    pub golden_vm_qga_ready: Option<bool>,
    pub skill_installed: bool,
    pub skill_path: String,
    pub configured_sandbox: Option<bool>,
    pub configured_vm: Option<bool>,
}

pub fn find_qemu_tool(name: &str) -> Option<PathBuf> {
    if let Ok(path) = which::which(name) {
        return Some(path);
    }
    if cfg!(windows) {
        let exe = if name.ends_with(".exe") {
            name.to_string()
        } else {
            format!("{name}.exe")
        };
        let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
        let pf_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
        for base in [
            pf.as_deref(),
            Some(Path::new(r"C:\Program Files")),
            pf_x86.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let candidate = base.join("qemu").join(&exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Locate `remote-viewer` (from `virt-viewer`) inside a list of Windows-style installation roots
/// (e.g. `C:\Program Files`, `C:\Program Files (x86)`, `%LOCALAPPDATA%`).
pub fn find_remote_viewer_in_roots(roots: &[PathBuf]) -> Option<PathBuf> {
    let exe = "remote-viewer.exe";
    for root in roots {
        let direct = root.join("virt-viewer").join("bin").join(exe);
        if direct.is_file() {
            return Some(direct);
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.to_ascii_lowercase().starts_with("virtviewer"))
            })
            .collect();
        // Prefer the newest versioned directory name (e.g. "VirtViewer v11.0-256").
        dirs.sort();
        dirs.reverse();
        for dir in dirs {
            let candidate = dir.join("bin").join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Locate `remote-viewer` (`virt-viewer`) on `PATH` or standard Windows install directories.
pub fn find_remote_viewer() -> Option<PathBuf> {
    if let Ok(path) = which::which("remote-viewer") {
        return Some(path);
    }
    if cfg!(windows) {
        let mut roots: Vec<PathBuf> = Vec::new();
        for env_var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(val) = std::env::var_os(env_var) {
                roots.push(PathBuf::from(val));
            }
        }
        let default_pf = PathBuf::from(r"C:\Program Files");
        if !roots.contains(&default_pf) {
            roots.push(default_pf);
        }
        return find_remote_viewer_in_roots(&roots);
    }
    None
}

pub fn ovmf_candidates(
    os: &str,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
) -> Vec<(PathBuf, PathBuf)> {
    if os == "windows" {
        let mut bases: Vec<PathBuf> = Vec::new();
        for candidate in [
            program_files,
            Some(Path::new(r"C:\Program Files")),
            program_files_x86,
        ]
        .into_iter()
        .flatten()
        {
            if !bases.iter().any(|b| b == candidate) {
                bases.push(candidate.to_path_buf());
            }
        }
        let mut out = Vec::new();
        for base in bases {
            let share = base.join("qemu").join("share");
            out.push((
                share.join("edk2-x86_64-code.fd"),
                share.join("edk2-i386-vars.fd"),
            ));
            out.push((
                share.join("edk2-x86_64-code.fd"),
                share.join("OVMF_VARS.fd"),
            ));
            out.push((share.join("OVMF_CODE.fd"), share.join("OVMF_VARS.fd")));
        }
        return out;
    }

    let mut out = vec![
        (
            PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
            PathBuf::from("/usr/share/edk2/x64/OVMF_VARS.4m.fd"),
        ),
        (
            PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd"),
            PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd"),
        ),
        (
            PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.fd"),
            PathBuf::from("/usr/share/edk2/x64/OVMF_VARS.fd"),
        ),
        (
            PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd"),
            PathBuf::from("/usr/share/OVMF/OVMF_VARS_4M.fd"),
        ),
        (
            PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
            PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
        ),
        (
            PathBuf::from("/usr/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/usr/share/qemu/edk2-i386-vars.fd"),
        ),
    ];
    if os == "macos" {
        out.push((
            PathBuf::from("/opt/homebrew/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/opt/homebrew/share/qemu/edk2-i386-vars.fd"),
        ));
        out.push((
            PathBuf::from("/usr/local/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/usr/local/share/qemu/edk2-i386-vars.fd"),
        ));
    }
    out
}

pub fn find_ovmf_pair_in(candidates: &[(PathBuf, PathBuf)]) -> Option<(PathBuf, PathBuf)> {
    for (code, vars) in candidates {
        if code.is_file() && vars.is_file() {
            return Some((code.clone(), vars.clone()));
        }
    }
    None
}

pub fn find_ovmf_pair() -> Option<(PathBuf, PathBuf)> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let candidates = ovmf_candidates(std::env::consts::OS, pf.as_deref(), pf_x86.as_deref());
    if let Some(pair) = find_ovmf_pair_in(&candidates) {
        return Some(pair);
    }

    // Fallback: locate firmware relative to the installed qemu-system-x86_64 binary
    // (covers custom Windows/macOS install prefixes such as Scoop, Chocolatey, or Homebrew).
    if let Some(qemu_path) = find_qemu_tool("qemu-system-x86_64") {
        if let Some(bin_dir) = qemu_path.parent() {
            let mut share_dirs = vec![bin_dir.join("share"), bin_dir.join("share").join("qemu")];
            if let Some(prefix) = bin_dir.parent() {
                share_dirs.push(prefix.join("share").join("qemu"));
                share_dirs.push(prefix.join("share"));
            }
            for dir in share_dirs {
                let code = dir.join("edk2-x86_64-code.fd");
                if code.is_file() {
                    for vars_name in ["edk2-x86_64-vars.fd", "edk2-i386-vars.fd", "OVMF_VARS.fd"] {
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

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn whpx_available() -> bool {
    // Query WinHvPlatform.dll directly so standard (non-admin) users can detect WHPX.
    use std::ffi::{c_char, c_void};

    type WhvGetCapabilityFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExA(
            lp_lib_file_name: *const c_char,
            h_file: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: u32 = 0;

    unsafe {
        let module = LoadLibraryExA(
            c"WinHvPlatform.dll".as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if module.is_null() {
            return false;
        }
        let proc = GetProcAddress(module, c"WHvGetCapability".as_ptr());
        if proc.is_null() {
            FreeLibrary(module);
            return false;
        }
        let get_capability: WhvGetCapabilityFn = std::mem::transmute(proc);
        let mut present: i32 = 0;
        let mut written: u32 = 0;
        let hr = get_capability(
            WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
            std::ptr::from_mut(&mut present).cast::<c_void>(),
            std::mem::size_of::<i32>() as u32,
            &mut written,
        );
        FreeLibrary(module);
        hr == 0 && present != 0
    }
}

fn hypervisor_backend_for(os: &str, arch: &str, available: bool) -> HypervisorBackend {
    if !available {
        return HypervisorBackend::None;
    }
    match (os, arch) {
        ("linux", "x86_64") => HypervisorBackend::Kvm,
        ("windows", "x86_64") => HypervisorBackend::Whpx,
        ("macos", "x86_64") => HypervisorBackend::Hvf,
        _ => HypervisorBackend::None,
    }
}

pub fn detect_hypervisor() -> (HypervisorBackend, bool) {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let raw_available = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    let raw_available = whpx_available();

    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let raw_available = run_capture("sysctl", &["-n", "kern.hv_support"])
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1")
        .unwrap_or(false);

    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "x86_64")
    )))]
    let raw_available = false;

    let backend =
        hypervisor_backend_for(std::env::consts::OS, std::env::consts::ARCH, raw_available);
    (backend, backend != HypervisorBackend::None)
}

pub fn collect_report(paths: &LabPaths) -> DoctorReport {
    let ram = host_ram_mb();
    let avail_ram = host_available_ram_mb();
    let host_cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2);
    let docker_cli = command_exists("docker");
    let docker_running = docker_cli
        && run_capture("docker", &["info", "--format", "{{.ServerVersion}}"])
            .map(|o| o.status.success())
            .unwrap_or(false);
    let sandbox_image_built = docker_running
        && run_capture("docker", &["image", "inspect", SANDBOX_IMAGE])
            .map(|o| o.status.success())
            .unwrap_or(false);
    let sandbox_image_schema = if sandbox_image_built {
        sandbox::image_schema_version()
    } else {
        None
    };
    let sandbox_image_current = sandbox_image_schema.as_deref() == Some(SANDBOX_IMAGE_SCHEMA);
    let kvm_available = cfg!(target_os = "linux")
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();
    let (hypervisor_backend, hypervisor_available) = detect_hypervisor();
    let qemu_installed = find_qemu_tool("qemu-system-x86_64").is_some();
    let qemu_img_installed = find_qemu_tool("qemu-img").is_some();
    let ovmf_code = find_ovmf_pair().map(|(c, _)| c.display().to_string());
    let golden_vm_ready = vm::golden_ready(paths);
    let golden_vm_qga_ready = vm::load_golden_meta(paths).map(|m| m.qga_ready);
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
        host_available_ram_mb: avail_ram,
        host_cpus,
        recommended_max_sandboxes: ram.map(recommended_max_sandboxes),
        recommended_max_vms: ram.map(|r| recommended_max_vms(r, 4096)),
        recommended_max_vms_2gb: ram.map(|r| recommended_max_vms(r, DEFAULT_VM_RAM_MB)),
        docker_cli,
        docker_running,
        sandbox_image_built,
        sandbox_image_schema,
        sandbox_image_current,
        kvm_available,
        hypervisor_available,
        hypervisor_backend,
        qemu_installed,
        qemu_img_installed,
        ovmf_code,
        golden_vm_ready,
        golden_vm_qga_ready,
        skill_installed,
        skill_path: effective_skill_dir.join("SKILL.md").display().to_string(),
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
        let avail = report
            .host_available_ram_mb
            .map(|a| format!(", {:.1} GiB avail", a as f64 / 1024.0))
            .unwrap_or_default();
        println!(
            "  Host resources:     {:.1} GiB RAM{avail}, {} CPUs (parallel capacity: {} sandboxes, {} VMs @ 2 GiB)",
            ram as f64 / 1024.0,
            report.host_cpus,
            report.recommended_max_sandboxes.unwrap_or(2),
            report.recommended_max_vms_2gb.unwrap_or(1)
        );
    }
    println!(
        "  Agent skill:        {} ({})",
        yes_no(report.skill_installed),
        report.skill_path
    );
    println!();
    println!("Sandbox (headless Wayland + GTK4 + AT-SPI2 container):");
    println!("  Docker CLI:         {}", yes_no(report.docker_cli));
    println!("  Docker daemon:      {}", yes_no(report.docker_running));
    let img_status = if !report.sandbox_image_built {
        "missing (run `kanso-lab sandbox build`)".to_string()
    } else if report.sandbox_image_current {
        format!("ok (schema v{SANDBOX_IMAGE_SCHEMA})")
    } else {
        format!(
            "outdated (schema v{}, current v{SANDBOX_IMAGE_SCHEMA} — run `kanso-lab sandbox build`)",
            report.sandbox_image_schema.as_deref().unwrap_or("1")
        )
    };
    println!("  Sandbox image:      {img_status}");
    println!();
    let hv_status = match (
        report.hypervisor_available,
        report.os.as_str(),
        report.arch.as_str(),
    ) {
        (true, _, _) => format!("ok ({})", report.hypervisor_backend.as_str()),
        (false, "macos", "aarch64") => {
            "unavailable (Apple Silicon cannot accelerate x86_64; use `kanso-lab sandbox`)"
                .to_string()
        }
        (false, "windows", "x86_64") => {
            "missing (enable \"Windows Hypervisor Platform\" feature)".to_string()
        }
        (false, "linux", "x86_64") => {
            if Path::new("/dev/kvm").exists() {
                "permission denied (/dev/kvm exists — add user to `kvm` group)".to_string()
            } else {
                "missing (/dev/kvm)".to_string()
            }
        }
        (false, _, _) => format!("missing ({})", report.hypervisor_backend.as_str()),
    };
    println!("VM (zero-touch official-ISO hardware-accelerated virtual machine):");
    println!("  Hypervisor:         {hv_status}");
    println!("  qemu-system-x86_64: {}", yes_no(report.qemu_installed));
    println!(
        "  qemu-img:           {}",
        yes_no(report.qemu_img_installed)
    );
    println!(
        "  OVMF UEFI firmware: {}",
        report.ovmf_code.as_deref().unwrap_or("missing")
    );
    let golden_status = if !report.golden_vm_ready {
        "missing (run `kanso-lab vm init` for zero-touch unattended setup)".to_string()
    } else {
        format!(
            "ok (QGA={})",
            report
                .golden_vm_qga_ready
                .map(|b| if b { "ready" } else { "unverified" })
                .unwrap_or("legacy")
        )
    };
    println!("  Golden base image:  {golden_status}");

    Ok(())
}

fn yes_no(ok: bool) -> &'static str {
    if ok {
        "ok"
    } else {
        "missing"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_windows_ovmf_candidates() {
        let defaults = ovmf_candidates("windows", None, None);
        assert!(defaults.iter().any(|(code, vars)| {
            let c = code.to_string_lossy();
            let v = vars.to_string_lossy();
            c.contains(r"C:\Program Files")
                && c.ends_with("edk2-x86_64-code.fd")
                && v.ends_with("edk2-i386-vars.fd")
        }));
        assert!(defaults
            .iter()
            .any(|(_, vars)| vars.to_string_lossy().ends_with("OVMF_VARS.fd")));

        let custom = ovmf_candidates("windows", Some(Path::new(r"D:\Apps")), None);
        assert!(custom.iter().any(|(code, _)| {
            let c = code.to_string_lossy();
            c.contains(r"D:\Apps") && c.ends_with("edk2-x86_64-code.fd")
        }));
    }

    #[test]
    fn finds_ovmf_pair_in_temp_windows_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("qemu").join("share");
        fs::create_dir_all(&share).unwrap();
        let code = share.join("edk2-x86_64-code.fd");
        let vars_fallback = share.join("OVMF_VARS.fd");
        let vars_preferred = share.join("edk2-i386-vars.fd");
        fs::write(&code, b"code").unwrap();
        fs::write(&vars_fallback, b"vars").unwrap();

        let candidates = ovmf_candidates("windows", Some(tmp.path()), None);
        assert_eq!(
            find_ovmf_pair_in(&candidates),
            Some((code.clone(), vars_fallback))
        );

        fs::write(&vars_preferred, b"vars").unwrap();
        assert_eq!(find_ovmf_pair_in(&candidates), Some((code, vars_preferred)));
    }

    #[test]
    fn maps_hypervisor_backends_by_platform() {
        assert_eq!(
            hypervisor_backend_for("linux", "x86_64", true),
            HypervisorBackend::Kvm
        );
        assert_eq!(
            hypervisor_backend_for("windows", "x86_64", true),
            HypervisorBackend::Whpx
        );
        assert_eq!(
            hypervisor_backend_for("macos", "x86_64", true),
            HypervisorBackend::Hvf
        );
        assert_eq!(
            hypervisor_backend_for("macos", "aarch64", true),
            HypervisorBackend::None
        );
        assert_eq!(
            hypervisor_backend_for("windows", "x86_64", false),
            HypervisorBackend::None
        );
    }

    #[test]
    fn serializes_hypervisor_backend_names() {
        assert_eq!(
            serde_json::to_string(&HypervisorBackend::Kvm).unwrap(),
            "\"kvm\""
        );
        assert_eq!(
            serde_json::to_string(&HypervisorBackend::Whpx).unwrap(),
            "\"whpx\""
        );
        assert_eq!(
            serde_json::to_string(&HypervisorBackend::Hvf).unwrap(),
            "\"hvf\""
        );
        assert_eq!(
            serde_json::to_string(&HypervisorBackend::None).unwrap(),
            "\"none\""
        );
    }

    #[test]
    fn finds_windows_remote_viewer_in_versioned_virtviewer_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let older = tmp.path().join("VirtViewer v10.0-256").join("bin");
        let newer = tmp.path().join("VirtViewer v11.0-256").join("bin");
        fs::create_dir_all(&older).unwrap();
        fs::create_dir_all(&newer).unwrap();
        fs::write(older.join("remote-viewer.exe"), b"old").unwrap();
        let newest_exe = newer.join("remote-viewer.exe");
        fs::write(&newest_exe, b"new").unwrap();

        assert_eq!(
            find_remote_viewer_in_roots(&[tmp.path().to_path_buf()]),
            Some(newest_exe)
        );
    }
}
