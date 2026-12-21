use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::apps::{parse_batch_steps, parse_mouse_button, resolve_kanso_app, BatchStep};
use crate::budget::{BudgetLock, ResourceBudget};
use crate::cidata::{write_autoinstall_cidata_iso, write_try_live_cidata_iso, AutoinstallConfig};
use crate::cli::{MouseButton, VmCommand};
use crate::doctor::{detect_hypervisor, find_ovmf_pair, find_qemu_tool};
use crate::grid::{crop_png, diff_png, overlay_grid_png, parse_crop_rect, DiffReport};
use crate::paths::{
    default_capture_path, resolve_repo_root, validate_name, validate_resolution, GoldenMeta,
    LabPaths, VmLease,
};
use crate::qga;
use crate::qmp;
use crate::sandbox;
use crate::sync::{
    build_ustar_archive, compute_sync_delta, load_manifest, save_manifest,
    vm_apply_synced_files_script,
};
use crate::try_vm::{
    discover_isos_in_dirs, download_iso_release_with_progress, iso_filename_from_url,
    resolve_latest_iso_release, DownloadProgress, IsoRelease, TryPaths,
};
use crate::util::{
    combo_to_wtype_args, command_exists, format_bytes, pick_free_port, pick_free_port_at_least,
    pid_alive, print_json, run_capture, run_checked, shell_quote,
};

const EMBEDDED_UI_TREE: &str = include_str!("../docker/ui_tree.py");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmAccel {
    Kvm,
    Whpx,
    Hvf,
    Tcg,
}

struct VmRuntime {
    qemu_bin: PathBuf,
    qemu_img_bin: PathBuf,
    ovmf_code: PathBuf,
    ovmf_vars: PathBuf,
    accel: VmAccel,
}

struct GuestExecResult {
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    transport: &'static str,
}

fn select_vm_accel(
    os: &str,
    arch: &str,
    hypervisor_available: bool,
    allow_tcg: bool,
) -> Result<VmAccel> {
    match (os, arch) {
        ("linux", "x86_64") => {
            if hypervisor_available {
                Ok(VmAccel::Kvm)
            } else if allow_tcg {
                Ok(VmAccel::Tcg)
            } else {
                bail!("/dev/kvm not accessible. Enable virtualization in BIOS, join the `kvm` group, or pass --allow-tcg for slow software emulation.")
            }
        }
        ("windows", "x86_64") => {
            if hypervisor_available {
                Ok(VmAccel::Whpx)
            } else if allow_tcg {
                Ok(VmAccel::Tcg)
            } else {
                bail!("Windows Hypervisor Platform (WHPX) is not available. Enable the \"Windows Hypervisor Platform\" optional feature and restart (or pass --allow-tcg for slow software emulation).")
            }
        }
        ("macos", "x86_64") => {
            if hypervisor_available {
                Ok(VmAccel::Hvf)
            } else if allow_tcg {
                Ok(VmAccel::Tcg)
            } else {
                bail!("macOS Hypervisor.framework (HVF) is not available. Use `kanso-lab sandbox` instead (or pass --allow-tcg for slow software emulation).")
            }
        }
        ("macos", "aarch64") => {
            if allow_tcg {
                Ok(VmAccel::Tcg)
            } else {
                bail!("x86_64 VMs cannot use HVF hardware acceleration on Apple Silicon macOS. Use `kanso-lab sandbox` instead (or pass --allow-tcg for slow software emulation).")
            }
        }
        _ => {
            if allow_tcg {
                Ok(VmAccel::Tcg)
            } else {
                bail!(
                    "Hardware-accelerated x86_64 VMs are not supported on {os}/{arch}. Use `kanso-lab sandbox` instead (or pass --allow-tcg for slow software emulation)."
                )
            }
        }
    }
}

fn qemu_accel_args(accel: VmAccel) -> &'static [&'static str] {
    match accel {
        VmAccel::Kvm => &["-enable-kvm", "-machine", "q35,accel=kvm", "-cpu", "host"],
        VmAccel::Whpx => &["-machine", "q35,accel=whpx", "-cpu", "max,l3-cache=off"],
        VmAccel::Hvf => &["-machine", "q35,accel=hvf", "-cpu", "host"],
        VmAccel::Tcg => &["-machine", "q35,accel=tcg", "-cpu", "max"],
    }
}

fn strip_windows_verbatim(raw: &str, is_windows: bool) -> String {
    if is_windows {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw.to_string()
}

fn format_qemu_drive_path(raw: &str, is_windows: bool) -> String {
    let clean = strip_windows_verbatim(raw, is_windows);
    let normalized = if is_windows {
        clean.replace('\\', "/")
    } else {
        clean
    };
    normalized.replace(',', ",,")
}

fn qemu_drive_path(path: &Path) -> String {
    format_qemu_drive_path(&path.display().to_string(), cfg!(windows))
}

fn tool_path_arg(path: &Path) -> String {
    strip_windows_verbatim(&path.display().to_string(), cfg!(windows))
}

fn tar_sync_args(repo_root: &Path) -> Vec<String> {
    vec![
        "--exclude=.git".into(),
        "--exclude=target".into(),
        "-cf".into(),
        "-".into(),
        "-C".into(),
        tool_path_arg(repo_root),
        ".".into(),
    ]
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Serialize)]
struct VmListOutput {
    golden_ready: bool,
    golden_disk: String,
    golden_meta: Option<GoldenMeta>,
    leases: Vec<VmLeaseStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VmLeaseStatus {
    pub lease: VmLease,
    pub running: bool,
    pub qga_ready: bool,
}

pub fn load_golden_meta(paths: &LabPaths) -> Option<GoldenMeta> {
    let raw = fs::read_to_string(paths.vm_golden_meta()).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Returns true only when the golden image has actually been initialized (not left as an
/// empty qcow2 stub from an aborted/failed `vm init` run).
pub fn golden_ready(paths: &LabPaths) -> bool {
    let disk = paths.vm_golden_disk();
    let vars = paths.vm_golden_ovmf_vars();
    if !disk.is_file() || !vars.is_file() {
        return false;
    }
    if paths.vm_golden_meta().is_file() {
        return true;
    }
    // Backwards compatibility with manually initialized golden images created before meta.json.
    fs::metadata(&disk).map(|m| m.len()).unwrap_or(0) >= 16 * 1024 * 1024
}

fn cdrom_attach_args(id: &str, iso_path: &Path, bus: &str, raw_format: bool) -> [String; 4] {
    let drive_opt = if raw_format {
        format!(
            "file={},if=none,id={id},media=cdrom,format=raw,readonly=on",
            qemu_drive_path(iso_path)
        )
    } else {
        format!(
            "file={},if=none,id={id},media=cdrom,readonly=on",
            qemu_drive_path(iso_path)
        )
    };
    [
        "-drive".to_string(),
        drive_opt,
        "-device".to_string(),
        format!("ide-cd,drive={id},bus={bus}"),
    ]
}

struct IsoProgressPrinter {
    enabled: bool,
    is_tty: bool,
    started: Instant,
    last_phase: String,
    last_pct_bucket: i32,
    on_bar_line: bool,
}

impl IsoProgressPrinter {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            is_tty: io::stderr().is_terminal(),
            started: Instant::now(),
            last_phase: String::new(),
            last_pct_bucket: -1,
            on_bar_line: false,
        }
    }

    fn format_bar(bytes_done: u64, bytes_total: Option<u64>, elapsed_secs: f64) -> String {
        let speed = if elapsed_secs >= 0.25 && bytes_done > 0 {
            format!(
                "  {}/s",
                format_bytes((bytes_done as f64 / elapsed_secs) as u64)
            )
        } else {
            String::new()
        };
        if let Some(total) = bytes_total.filter(|&t| t > 0) {
            let ratio = (bytes_done as f64 / total as f64).clamp(0.0, 1.0);
            let width = 28usize;
            let filled = ((ratio * width as f64).round() as usize).min(width);
            let bar = format!("{}{}", "#".repeat(filled), "-".repeat(width - filled));
            format!(
                "  [{bar}] {:5.1}%  {} / {}{speed}",
                ratio * 100.0,
                format_bytes(bytes_done),
                format_bytes(total),
            )
        } else {
            format!("  Downloading...  {}{speed}", format_bytes(bytes_done))
        }
    }

    fn update(&mut self, prog: &DownloadProgress) {
        if !self.enabled {
            return;
        }
        let mut err = io::stderr().lock();
        if prog.phase == "downloading" {
            if self.last_phase != "downloading" {
                self.started = Instant::now();
                self.last_phase = "downloading".into();
                self.last_pct_bucket = -1;
            }
            let elapsed = self.started.elapsed().as_secs_f64();
            let line = Self::format_bar(prog.bytes_done, prog.bytes_total, elapsed);
            if self.is_tty {
                let _ = write!(err, "\r\x1b[2K{line}");
                let _ = err.flush();
                self.on_bar_line = true;
            } else {
                let bucket = prog
                    .bytes_total
                    .filter(|&t| t > 0)
                    .map(|t| ((prog.bytes_done.saturating_mul(10)) / t) as i32)
                    .unwrap_or(0);
                if bucket != self.last_pct_bucket {
                    self.last_pct_bucket = bucket;
                    let _ = writeln!(err, "{line}");
                }
            }
            return;
        }

        if self.on_bar_line {
            if let Some(total) = prog.bytes_total.filter(|&t| t > 0) {
                let final_bar =
                    Self::format_bar(total, Some(total), self.started.elapsed().as_secs_f64());
                let _ = write!(err, "\r\x1b[2K{final_bar}\n");
            } else {
                let _ = writeln!(err);
            }
            let _ = err.flush();
            self.on_bar_line = false;
        }

        if !prog.message.is_empty() && self.last_phase != prog.phase {
            self.last_phase = prog.phase.clone();
            let _ = writeln!(err, "  {}", prog.message);
        }
    }
}

pub fn run(paths: &LabPaths, action: &VmCommand, json_out: bool) -> Result<()> {
    match action {
        VmCommand::Init {
            iso,
            iso_url,
            disk_gb,
            ram_mb,
            cpus,
            interactive,
            gui,
            skip_finalize,
            keep_iso,
            timeout_mins,
            force,
            allow_tcg,
        } => init_golden(
            paths,
            iso.as_deref(),
            iso_url.as_deref(),
            *disk_gb,
            *ram_mb,
            *cpus,
            *interactive || *gui,
            *gui,
            *skip_finalize,
            *keep_iso,
            *timeout_mins,
            *force,
            *allow_tcg,
            json_out,
        ),
        VmCommand::Claim {
            name,
            ram_mb,
            cpus,
            resolution,
            iso,
            live,
            repo,
            wait,
            wait_desktop,
            boot_timeout,
            wait_slot,
            ttl_mins,
            ssh_user,
            force,
            allow_tcg,
        } => claim(
            paths,
            name,
            *ram_mb,
            *cpus,
            resolution,
            iso.as_deref(),
            *live,
            repo.as_deref(),
            *wait || *wait_desktop || repo.is_some(),
            *wait_desktop,
            *boot_timeout,
            *wait_slot,
            *ttl_mins,
            ssh_user,
            *force,
            *allow_tcg,
            json_out,
        ),
        VmCommand::Wait {
            name,
            desktop,
            window,
            text,
            timeout,
        } => wait_vm(
            paths,
            name,
            *desktop,
            window.as_deref(),
            text.as_deref(),
            *timeout,
            json_out,
        ),
        VmCommand::Sync {
            name,
            repo,
            with_wallpapers,
            reload,
        } => sync_vm(
            paths,
            name,
            repo.as_deref(),
            *with_wallpapers,
            *reload,
            json_out,
        ),
        VmCommand::Launch {
            name,
            app,
            page,
            no_wait,
            timeout,
            args,
        } => launch_vm_app(
            paths,
            name,
            app,
            page.as_deref(),
            *no_wait,
            *timeout,
            args,
            json_out,
        ),
        VmCommand::Exec {
            name,
            root,
            detach,
            timeout,
            cmd,
        } => exec_vm(paths, name, *root, *detach, *timeout, cmd, json_out),
        VmCommand::State { name } => state_vm(paths, name, json_out),
        VmCommand::UiTree {
            name,
            query,
            role,
            app,
            all,
            max_nodes,
        } => ui_tree_vm(
            paths,
            name,
            query.as_deref(),
            role.as_deref(),
            app.as_deref(),
            *all,
            *max_nodes,
            json_out,
        ),
        VmCommand::Screenshot {
            name,
            out,
            grid,
            crop,
            window,
            diff,
            diff_out,
        } => screenshot_vm(
            paths,
            name,
            out.as_deref(),
            *grid,
            crop.as_deref(),
            window.as_deref(),
            diff.as_deref(),
            diff_out.as_deref(),
            json_out,
        ),
        VmCommand::Click {
            name,
            x,
            y,
            text,
            role,
            button,
            double,
        } => click_vm(
            paths,
            name,
            *x,
            *y,
            text.as_deref(),
            role.as_deref(),
            *button,
            *double,
            json_out,
        ),
        VmCommand::Move { name, x, y } => move_vm(paths, name, *x, *y, json_out),
        VmCommand::Drag {
            name,
            x1,
            y1,
            x2,
            y2,
            button,
            steps,
        } => drag_vm(paths, name, *x1, *y1, *x2, *y2, *button, *steps, json_out),
        VmCommand::Scroll { name, x, y, delta } => scroll_vm(paths, name, *x, *y, *delta, json_out),
        VmCommand::Key { name, combo } => key_vm(paths, name, combo, json_out),
        VmCommand::Type { name, text } => type_vm(paths, name, text, json_out),
        VmCommand::Batch { name, file, steps } => {
            batch_vm(paths, name, file.as_deref(), steps.as_deref(), json_out)
        }
        VmCommand::Logs {
            name,
            app,
            journal,
            qemu,
            tail,
        } => logs_vm(
            paths,
            name,
            app.as_deref(),
            journal.as_deref(),
            *qemu,
            *tail,
            json_out,
        ),
        VmCommand::Reset {
            name,
            wait,
            wait_desktop,
            timeout,
        } => reset_vm(
            paths,
            name,
            *wait || *wait_desktop,
            *wait_desktop,
            *timeout,
            json_out,
        ),
        VmCommand::Release { name, all } => release(paths, name.as_deref(), *all, json_out),
        VmCommand::List => list_vms(paths, json_out),
    }
}

fn ensure_vm_ready(allow_tcg: bool) -> Result<VmRuntime> {
    let (_, hypervisor_available) = detect_hypervisor();
    let accel = select_vm_accel(
        std::env::consts::OS,
        std::env::consts::ARCH,
        hypervisor_available,
        allow_tcg,
    )?;
    let qemu_install_hint = if cfg!(target_os = "windows") {
        "Install QEMU with `winget install SoftwareFreedomConservancy.QEMU`."
    } else if cfg!(target_os = "macos") {
        "Install QEMU with `brew install qemu`."
    } else {
        "Install `qemu-desktop` (Arch) or `qemu-system-x86` (Debian/Ubuntu/Fedora)."
    };
    let qemu_bin = find_qemu_tool("qemu-system-x86_64")
        .with_context(|| format!("QEMU (`qemu-system-x86_64`) is required. {qemu_install_hint}"))?;
    let qemu_img_bin = find_qemu_tool("qemu-img")
        .with_context(|| format!("QEMU (`qemu-img`) is required. {qemu_install_hint}"))?;
    let ovmf_hint = if cfg!(target_os = "windows") {
        "OVMF UEFI firmware not found (expected `edk2-x86_64-code.fd` under `C:\\Program Files\\qemu\\share\\`)"
    } else if cfg!(target_os = "macos") {
        "OVMF UEFI firmware not found (install `qemu` via Homebrew)"
    } else {
        "OVMF UEFI firmware not found (install `edk2-ovmf` on Arch or `ovmf` on Debian/Ubuntu/Fedora)"
    };
    let (ovmf_code, ovmf_vars) = find_ovmf_pair().context(ovmf_hint)?;

    Ok(VmRuntime {
        qemu_bin,
        qemu_img_bin,
        ovmf_code,
        ovmf_vars,
        accel,
    })
}

fn ensure_ssh_key(paths: &LabPaths) -> Result<(PathBuf, Option<String>)> {
    let key = paths.vm_ssh_key();
    let pub_key = paths.vm_dir().join("id_ed25519.pub");
    if !key.is_file() {
        fs::create_dir_all(paths.vm_dir())?;
        if command_exists("ssh-keygen") {
            let _ = run_checked(
                "ssh-keygen",
                &[
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "kanso-lab",
                    "-f",
                    &key.display().to_string(),
                ],
            );
        }
    }
    let pub_text = fs::read_to_string(&pub_key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok((key, pub_text))
}

/// Resolve an ISO for `vm init`: explicit `--iso`, `--iso-url`, cached local ISO, or auto-download latest release.
/// Returns `(iso_path, owned_by_kanso_lab)` where `owned_by_kanso_lab` is true only when the ISO
/// lives in `kanso-lab`'s own ISO cache (so it can be safely removed after `base.qcow2` is built
/// without touching user-supplied `--iso` files, `~/Downloads`, or `kanso-try`'s cache).
fn resolve_init_iso(
    paths: &LabPaths,
    iso: Option<&Path>,
    iso_url: Option<&str>,
    json_out: bool,
) -> Result<(PathBuf, bool)> {
    if let Some(p) = iso {
        let abs =
            fs::canonicalize(p).with_context(|| format!("ISO file not found: {}", p.display()))?;
        return Ok((abs, false));
    }

    let dl_paths = TryPaths {
        config_dir: paths.config_dir.clone(),
        cache_dir: paths.vm_dir(),
        bin_dir: paths.bin_dir.clone(),
        downloads_dir: dirs::download_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Downloads")),
    };

    if let Some(url) = iso_url {
        let file_name = iso_filename_from_url(url)?;
        let release = IsoRelease {
            version: "custom".into(),
            file_name,
            iso_url: url.to_string(),
            sha256: None,
            sha256_url: Some(format!("{url}.sha256")),
            size_label: None,
            source: "custom URL".into(),
        };
        if !json_out {
            println!("Downloading Kanso OS ISO from {url}...");
        }
        let mut progress = IsoProgressPrinter::new(!json_out);
        let path = download_iso_release_with_progress(&dl_paths, &release, |prog| {
            progress.update(&prog);
        })?;
        return Ok((path, true));
    }

    // Check existing caches before downloading.
    let mut search_dirs = vec![(paths.vm_iso_dir(), "kanso-lab cache")];
    if let Ok(tp) = TryPaths::resolve() {
        search_dirs.push((tp.iso_dir(), "kanso-try cache"));
        search_dirs.push((tp.downloads_dir, "Downloads"));
    }
    let found = discover_isos_in_dirs(&search_dirs);
    if let Some(first) = found.first() {
        if !json_out {
            println!(
                "Using cached Kanso OS ISO: {} ({})",
                first.path.display(),
                first.source_label
            );
        }
        let owned = first.source_label == "kanso-lab cache";
        return Ok((first.path.clone(), owned));
    }

    // Download and SHA-256 verify latest official Kanso OS ISO automatically.
    let release = resolve_latest_iso_release().context(
        "could not resolve latest Kanso OS ISO release (pass --iso /path/to/kanso-os.iso for offline init)",
    )?;
    if !json_out {
        println!(
            "Downloading official Kanso OS {} ISO ({})...",
            release.version, release.file_name
        );
    }
    let mut progress = IsoProgressPrinter::new(!json_out);
    let path = download_iso_release_with_progress(&dl_paths, &release, |prog| {
        progress.update(&prog);
    })?;
    Ok((path, true))
}

/// Remove a kanso-lab-owned installer ISO (and its `.sha256` sidecar), returning bytes freed.
fn cleanup_owned_iso(iso_path: &Path) -> u64 {
    let mut freed = 0u64;
    if let Ok(meta) = fs::metadata(iso_path) {
        if fs::remove_file(iso_path).is_ok() {
            freed = freed.saturating_add(meta.len());
        }
    }
    let mut sidecar = iso_path.as_os_str().to_os_string();
    sidecar.push(".sha256");
    let sidecar_path = PathBuf::from(sidecar);
    if let Ok(meta) = fs::metadata(&sidecar_path) {
        if fs::remove_file(&sidecar_path).is_ok() {
            freed = freed.saturating_add(meta.len());
        }
    }
    if let Some(parent) = iso_path.parent() {
        let _ = fs::remove_dir(parent);
    }
    freed
}

/// Boot the freshly installed golden disk once with QGA enabled to configure passwordless autologin,
/// disable idle screen locking, install `kanso-ui-tree`, and trim the image cleanly.
fn finalize_golden_via_qga(
    paths: &LabPaths,
    rt: &VmRuntime,
    disk: &Path,
    vars: &Path,
    ram_mb: u32,
    cpus: u32,
    json_out: bool,
) -> Result<(bool, bool)> {
    let qga_port = pick_free_port()?;
    let qmp_port = pick_free_port()?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let vnc_display = vnc_port.saturating_sub(5900);

    let mut cmd = Command::new(&rt.qemu_bin);
    cmd.args(qemu_accel_args(rt.accel));
    cmd.args([
        "-smp",
        &cpus.min(4).to_string(),
        "-m",
        &format!("{}M", ram_mb.clamp(2048, 4096)),
        "-device",
        "virtio-balloon",
        "-device",
        "virtio-rng-pci",
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            qemu_drive_path(&rt.ovmf_code)
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", qemu_drive_path(vars)),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap,detect-zeroes=unmap,cache=writeback",
            qemu_drive_path(disk)
        ),
        "-device",
        "virtio-vga,edid=on,xres=1280,yres=800",
        "-vga",
        "none",
        "-display",
        "none",
        "-vnc",
        &format!("127.0.0.1:{vnc_display}"),
        "-device",
        "virtio-serial-pci",
        "-chardev",
        &format!("socket,id=qga0,host=127.0.0.1,port={qga_port},server=on,wait=off"),
        "-device",
        "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0",
        "-qmp",
        &format!("tcp:127.0.0.1:{qmp_port},server=on,wait=off"),
        "-netdev",
        "user,id=net0",
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);

    let finalize_log = paths.vm_golden_dir().join("finalize.log");
    let log_file = fs::File::create(&finalize_log)?;
    let log_err = log_file.try_clone()?;

    if !json_out {
        println!("Finalizing golden image (enabling autologin, QGA, and AT-SPI2 helper)...");
    }

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("failed to spawn QEMU for golden finalize boot")?;

    let qga_deadline = Instant::now() + Duration::from_secs(150);
    let mut qga_ok = false;
    while Instant::now() < qga_deadline {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        if qga::ping(qga_port) {
            qga_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(750));
    }

    if !qga_ok {
        let _ = qmp::quit(qmp_port);
        let _ = child.kill();
        let _ = child.wait();
        return Ok((false, false));
    }

    // Install kanso-ui-tree helper into guest /usr/local/bin/kanso-ui-tree.
    let _ = qga::write_file(
        qga_port,
        "/usr/local/bin/kanso-ui-tree",
        EMBEDDED_UI_TREE.as_bytes(),
    );

    // Configure greetd initial_session autologin (preserving default_session greeter!),
    // passwordless sudo for lab tooling, disable idle lock, and fstrim.
    let prep_script = r#"
set -e
chmod 0755 /usr/local/bin/kanso-ui-tree 2>/dev/null || true

# Configure greetd autologin for first boot into Hyprland while keeping kanso-greeter for logout/greeter tests.
mkdir -p /etc/greetd
cat > /etc/greetd/config.toml <<'EOF'
[terminal]
vt = 1

[initial_session]
command = "/usr/lib/kanso/libexec/kanso-start-hyprland"
user = "kanso"

[default_session]
command = "env GTK_USE_PORTAL=0 GDK_DEBUG=no-portals dbus-run-session cage -s -mlast -d -- /usr/lib/kanso/libexec/kanso-greeter"
user = "greeter"
EOF
chmod 0644 /etc/greetd/config.toml

# Passwordless sudo for optional SSH/agent root helpers inside disposable lab VMs.
mkdir -p /etc/sudoers.d
printf 'kanso ALL=(ALL:ALL) NOPASSWD: ALL\n' > /etc/sudoers.d/90-kanso-lab
chmod 0440 /etc/sudoers.d/90-kanso-lab

# Disable idle lock in user preferences so headless agent runs never lock mid-test.
python3 - <<'PYPREF' || true
import json
from pathlib import Path
prefs = Path("/home/kanso/.config/kanso/preferences.json")
if prefs.is_file():
    data = json.loads(prefs.read_text(encoding="utf-8"))
    idle = dict(data.get("idle") or {})
    idle["lock"] = 0
    data["idle"] = idle
    prefs.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PYPREF

mkdir -p /tmp/kanso-lab-logs
fstrim -av >/dev/null 2>&1 || true
sync
"#;

    let res = qga::exec(
        qga_port,
        "/usr/bin/bash",
        &["-c", prep_script],
        &[],
        None,
        Duration::from_secs(60),
    )?;
    let autologin_ok = res.exit_code == 0;

    // Power off cleanly so the golden qcow2 filesystem is quiescent and consistent.
    let _ = qga::shutdown(qga_port, "powerdown");
    let stop_deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < stop_deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return Ok((true, autologin_ok));
        }
        thread::sleep(Duration::from_millis(250));
    }
    let _ = qmp::system_powerdown(qmp_port);
    thread::sleep(Duration::from_secs(5));
    if child.try_wait()?.is_none() {
        let _ = qmp::quit(qmp_port);
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok((true, autologin_ok))
}

#[allow(clippy::too_many_arguments)]
fn init_golden(
    paths: &LabPaths,
    iso: Option<&Path>,
    iso_url: Option<&str>,
    disk_gb: u32,
    ram_mb: u32,
    cpus: u32,
    interactive: bool,
    gui: bool,
    skip_finalize: bool,
    keep_iso: bool,
    timeout_mins: u64,
    force: bool,
    allow_tcg: bool,
    json_out: bool,
) -> Result<()> {
    let rt = ensure_vm_ready(allow_tcg)?;
    fs::create_dir_all(paths.vm_golden_dir())?;
    let disk = paths.vm_golden_disk();
    let vars = paths.vm_golden_ovmf_vars();

    if golden_ready(paths) && !force {
        bail!(
            "golden image already exists at {} (pass --force to recreate it)",
            disk.display()
        );
    }

    let (iso_abs, owned_iso) = resolve_init_iso(paths, iso, iso_url, json_out)?;
    let iso_name = iso_abs
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("kanso-os.iso")
        .to_string();

    let _ = fs::remove_file(&disk);
    let _ = fs::remove_file(&vars);
    let _ = fs::remove_file(paths.vm_golden_meta());

    let qemu_img = rt.qemu_img_bin.to_string_lossy().into_owned();
    run_checked(
        &qemu_img,
        &[
            "create",
            "-f",
            "qcow2",
            &tool_path_arg(&disk),
            &format!("{disk_gb}G"),
        ],
    )?;
    fs::copy(&rt.ovmf_vars, &vars)?;
    let (_, ssh_pub) = ensure_ssh_key(paths)?;

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let vnc_display = vnc_port.saturating_sub(5900);

    let cidata_iso = paths.vm_golden_dir().join("cidata-autoinstall.iso");
    if !interactive {
        let cfg = AutoinstallConfig {
            ssh_authorized_keys: ssh_pub.into_iter().collect(),
            ..Default::default()
        };
        write_autoinstall_cidata_iso(&cidata_iso, &cfg)?;
    }

    let install_log = paths.vm_golden_install_log();

    if !json_out {
        if rt.accel == VmAccel::Tcg {
            println!("Warning: running with software TCG emulation (very slow). Consider `kanso-lab sandbox` for UI work.");
        }
        if interactive {
            println!("Booting official Kanso OS ISO in interactive mode...");
            if !gui {
                println!("  VNC:  127.0.0.1:{vnc_port}");
            }
            println!("Complete installation and power off the VM to finalize the golden image.");
        } else {
            println!(
                "Running zero-touch unattended Kanso OS installation into golden base image..."
            );
            println!("  ISO:  {}", iso_abs.display());
            println!(
                "  Disk: {} (grows as needed, up to {disk_gb} GiB)",
                disk.display()
            );
            println!("  Log:  {}", install_log.display());
        }
    }

    let mut cmd = Command::new(&rt.qemu_bin);
    cmd.args(qemu_accel_args(rt.accel));
    cmd.args([
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-device",
        "virtio-balloon",
        "-device",
        "virtio-rng-pci",
        "-boot",
        if interactive {
            "order=dc,menu=on"
        } else {
            "order=dc"
        },
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            qemu_drive_path(&rt.ovmf_code)
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", qemu_drive_path(&vars)),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap,detect-zeroes=unmap,cache=writeback",
            qemu_drive_path(&disk)
        ),
        "-device",
        "virtio-vga",
        "-vga",
        "none",
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);
    cmd.args(cdrom_attach_args("instiso", &iso_abs, "ide.0", false));

    if !interactive {
        cmd.arg("-no-reboot");
        cmd.args(cdrom_attach_args("cidata", &cidata_iso, "ide.1", true));
        cmd.args([
            "-serial",
            &format!("file:{}", qemu_drive_path(&install_log)),
        ]);
    }

    if gui {
        cmd.args([
            "-device",
            "usb-ehci",
            "-device",
            "usb-tablet",
            "-device",
            "usb-kbd",
            "-device",
            "ich9-intel-hda",
            "-device",
            "hda-duplex",
            "-display",
            "sdl",
        ]);
    } else {
        cmd.args([
            "-display",
            "none",
            "-vnc",
            &format!("127.0.0.1:{vnc_display}"),
        ]);
    }

    if interactive {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("failed to launch qemu-system-x86_64")?;
        if !status.success() {
            bail!("QEMU exited with status {:?}", status.code());
        }
    } else {
        let qemu_err_log = paths.vm_golden_dir().join("install-qemu.log");
        let lf = fs::File::create(&qemu_err_log)?;
        let lf_err = lf.try_clone()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::from(lf))
            .stderr(Stdio::from(lf_err))
            .spawn()
            .context("failed to spawn QEMU for unattended install")?;

        let started = Instant::now();
        let deadline = started + Duration::from_secs(timeout_mins.max(5) * 60);
        let is_tty = !json_out && io::stderr().is_terminal();
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&cidata_iso);
                let _ = fs::remove_file(&disk);
                let _ = fs::remove_file(&vars);
                if is_tty {
                    eprintln!();
                }
                bail!(
                    "unattended Kanso OS installation timed out after {timeout_mins} minute(s). Check {}",
                    install_log.display()
                );
            }
            if is_tty {
                let elapsed = started.elapsed().as_secs();
                let disk_bytes = fs::metadata(&disk).map(|m| m.len()).unwrap_or(0);
                let mut err = io::stderr().lock();
                let _ = write!(
                    err,
                    "\r\x1b[2K  Installing Kanso OS... ({:02}m {:02}s · disk {})",
                    elapsed / 60,
                    elapsed % 60,
                    format_bytes(disk_bytes),
                );
                let _ = err.flush();
            }
            thread::sleep(Duration::from_secs(1));
        };
        if is_tty {
            eprintln!();
        }
        let _ = fs::remove_file(&cidata_iso);
        if !status.success() {
            let _ = fs::remove_file(&disk);
            let _ = fs::remove_file(&vars);
            let qemu_err = fs::read_to_string(&qemu_err_log).unwrap_or_default();
            let err_hint = qemu_err
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(|l| format!(": {}", l.trim()))
                .unwrap_or_default();
            bail!(
                "unattended installation QEMU exited with {:?}{err_hint} (see {} and {})",
                status.code(),
                install_log.display(),
                qemu_err_log.display()
            );
        }
    }

    let (qga_ready, autologin_ready) = if skip_finalize {
        (false, false)
    } else {
        finalize_golden_via_qga(paths, &rt, &disk, &vars, ram_mb, cpus, json_out)?
    };

    let meta = GoldenMeta {
        iso_name,
        disk_gb,
        created_unix: now_unix(),
        qga_ready,
        autologin_ready,
        unattended: !interactive,
    };
    fs::write(
        paths.vm_golden_meta(),
        serde_json::to_string_pretty(&meta)? + "\n",
    )?;

    let iso_freed_bytes = if owned_iso && !keep_iso {
        cleanup_owned_iso(&iso_abs)
    } else {
        0
    };

    if json_out {
        print_json(&json!({
            "golden_disk": disk.display().to_string(),
            "ovmf_vars": vars.display().to_string(),
            "meta": meta,
            "iso_removed": iso_freed_bytes > 0,
            "iso_freed_bytes": iso_freed_bytes,
            "ready": true
        }))
    } else {
        if iso_freed_bytes > 0 {
            println!(
                "Removed temporary installer ISO ({} freed; pass --keep-iso to keep it).",
                format_bytes(iso_freed_bytes)
            );
        }
        println!(
            "Golden VM base image ready at {} (qga={}, autologin={})",
            disk.display(),
            qga_ready,
            autologin_ready
        );
        Ok(())
    }
}

pub fn load_leases(paths: &LabPaths) -> Result<Vec<VmLeaseStatus>> {
    let dir = paths.vm_leases_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(lease) = serde_json::from_str::<VmLease>(&raw) {
                let running = pid_alive(lease.pid);
                let qga_ready = running && lease.qga_port > 0 && qga::ping(lease.qga_port);
                out.push(VmLeaseStatus {
                    lease,
                    running,
                    qga_ready,
                });
            }
        }
    }
    out.sort_by(|a, b| a.lease.name.cmp(&b.lease.name));
    Ok(out)
}

/// Fast lease list without QGA ping roundtrips (for budget/reap checks).
pub fn load_leases_fast(paths: &LabPaths) -> Result<Vec<VmLeaseStatus>> {
    let dir = paths.vm_leases_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(lease) = serde_json::from_str::<VmLease>(&raw) {
                let running = pid_alive(lease.pid);
                out.push(VmLeaseStatus {
                    lease,
                    running,
                    qga_ready: false,
                });
            }
        }
    }
    out.sort_by(|a, b| a.lease.name.cmp(&b.lease.name));
    Ok(out)
}

fn save_lease(paths: &LabPaths, lease: &VmLease) -> Result<()> {
    let lease_path = paths.vm_leases_dir().join(format!("{}.json", lease.name));
    fs::write(lease_path, serde_json::to_string_pretty(lease)? + "\n")?;
    Ok(())
}

fn touch_lease(paths: &LabPaths, lease: &mut VmLease) {
    lease.last_used_unix = now_unix();
    let _ = save_lease(paths, lease);
}

fn reap_stale_leases(paths: &LabPaths) -> Vec<String> {
    let mut reaped = Vec::new();
    for st in load_leases_fast(paths).unwrap_or_default() {
        if !st.running {
            let _ = fs::remove_file(
                paths
                    .vm_leases_dir()
                    .join(format!("{}.json", st.lease.name)),
            );
            let _ = fs::remove_dir_all(paths.vm_instances_dir().join(&st.lease.name));
            reaped.push(st.lease.name);
        }
    }
    reaped
}

#[allow(clippy::too_many_arguments)]
fn spawn_vm_process(
    rt: &VmRuntime,
    inst_dir: &Path,
    overlay_disk: &Path,
    ovmf_vars: &Path,
    ram_mb: u32,
    cpus: u32,
    width: u32,
    height: u32,
    ssh_port: u16,
    vnc_port: u16,
    qmp_port: u16,
    qga_port: u16,
    iso_abs: Option<&Path>,
    live_mode: bool,
) -> Result<u32> {
    let vnc_display = vnc_port.saturating_sub(5900);
    let mut cmd = Command::new(&rt.qemu_bin);
    cmd.args(qemu_accel_args(rt.accel));
    cmd.args([
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-device",
        "virtio-balloon",
        "-device",
        "virtio-rng-pci",
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            qemu_drive_path(&rt.ovmf_code)
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", qemu_drive_path(ovmf_vars)),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap,detect-zeroes=unmap,cache=writeback",
            qemu_drive_path(overlay_disk)
        ),
        "-device",
        &format!("virtio-vga,edid=on,xres={width},yres={height}"),
        "-vga",
        "none",
        "-device",
        "usb-ehci",
        "-device",
        "usb-tablet",
        "-device",
        "usb-kbd",
        "-display",
        "none",
        "-vnc",
        &format!("127.0.0.1:{vnc_display}"),
        "-device",
        "virtio-serial-pci",
        "-chardev",
        &format!("socket,id=qga0,host=127.0.0.1,port={qga_port},server=on,wait=off"),
        "-device",
        "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0",
        "-qmp",
        &format!("tcp:127.0.0.1:{qmp_port},server=on,wait=off"),
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);

    if let Some(iso_p) = iso_abs {
        cmd.args(["-boot", "order=dc"]);
        cmd.args(cdrom_attach_args("liveiso", iso_p, "ide.0", false));
        if live_mode {
            let try_cidata = inst_dir.join("try-live-cidata.iso");
            write_try_live_cidata_iso(&try_cidata, "us")?;
            cmd.args(cdrom_attach_args("cidata", &try_cidata, "ide.1", true));
        }
    }

    let log_file = fs::File::create(inst_dir.join("qemu.log"))?;
    let log_err = log_file.try_clone()?;

    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("failed to spawn qemu-system-x86_64")?;
    Ok(child.id())
}

#[allow(clippy::too_many_arguments)]
fn claim(
    paths: &LabPaths,
    name: &str,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
    iso: Option<&Path>,
    live_mode: bool,
    repo: Option<&Path>,
    wait_ready: bool,
    wait_desktop: bool,
    boot_timeout: u64,
    wait_slot: u64,
    ttl_mins: u64,
    ssh_user: &str,
    force: bool,
    allow_tcg: bool,
    json_out: bool,
) -> Result<()> {
    let rt = ensure_vm_ready(allow_tcg)?;
    let clean = validate_name(name)?;
    let (width, height) = validate_resolution(resolution)?;
    let repo_abs = match repo {
        Some(p) => Some(resolve_repo_root(Some(p))?),
        None => None,
    };

    fs::create_dir_all(paths.vm_leases_dir())?;
    fs::create_dir_all(paths.vm_instances_dir())?;

    // Acquire atomic budget lock + optional slot queue waiting for high parallel agent contention.
    let slot_deadline = Instant::now() + Duration::from_secs(wait_slot);
    let lease_path = paths.vm_leases_dir().join(format!("{clean}.json"));
    let mut lease_file = loop {
        let _lock = BudgetLock::acquire(paths, Duration::from_secs(10))?;
        reap_stale_leases(paths);

        let existing = load_leases_fast(paths)?;
        for st in &existing {
            if st.running && st.lease.name == clean {
                bail!(
                    "VM lease `{clean}` is already running (PID {})",
                    st.lease.pid
                );
            }
        }

        let budget_ok = if force {
            Ok(())
        } else {
            let active_vms: Vec<(u32, u32)> = existing
                .iter()
                .filter(|s| s.running)
                .map(|s| (s.lease.ram_mb, s.lease.pid))
                .collect();
            let running_sandboxes = if command_exists("docker") {
                sandbox::list_containers()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|s| s.running)
                    .count()
            } else {
                0
            };
            let budget = ResourceBudget::from_host(running_sandboxes, &active_vms);
            budget.check_fit(u64::from(ram_mb), "VM")
        };

        match budget_ok {
            Ok(()) => {
                let lf = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lease_path)
                    .with_context(|| {
                        format!("failed to acquire lease `{clean}` (already claimed?)")
                    })?;
                break lf;
            }
            Err(err) => {
                if Instant::now() >= slot_deadline {
                    return Err(err);
                }
                drop(_lock);
                thread::sleep(Duration::from_millis(1500));
            }
        }
    };

    let inst_dir = paths.vm_instances_dir().join(&clean);
    let _ = fs::remove_dir_all(&inst_dir);
    fs::create_dir_all(&inst_dir)?;

    let overlay_disk = inst_dir.join("overlay.qcow2");
    let ovmf_vars = inst_dir.join("OVMF_VARS.fd");
    let iso_abs = match iso {
        Some(p) => Some(
            fs::canonicalize(p).with_context(|| format!("ISO file not found: {}", p.display()))?,
        ),
        None => None,
    };

    let qemu_img = rt.qemu_img_bin.to_string_lossy().into_owned();
    let prep_result: Result<()> = (|| {
        if iso_abs.is_some() {
            run_checked(
                &qemu_img,
                &[
                    "create",
                    "-f",
                    "qcow2",
                    &tool_path_arg(&overlay_disk),
                    "20G",
                ],
            )?;
            fs::copy(&rt.ovmf_vars, &ovmf_vars)?;
        } else {
            let golden_disk = paths.vm_golden_disk();
            let golden_vars = paths.vm_golden_ovmf_vars();
            if !golden_ready(paths) {
                bail!(
                    "golden VM base image is not initialized yet. Run `kanso-lab vm init` once to build it automatically (or pass `--iso <path>` to boot a live ISO directly)."
                );
            }
            run_checked(
                &qemu_img,
                &[
                    "create",
                    "-f",
                    "qcow2",
                    "-b",
                    &tool_path_arg(&golden_disk),
                    "-F",
                    "qcow2",
                    &tool_path_arg(&overlay_disk),
                ],
            )?;
            fs::copy(&golden_vars, &ovmf_vars)?;
        }
        Ok(())
    })();
    if let Err(err) = prep_result {
        let _ = fs::remove_file(&lease_path);
        let _ = fs::remove_dir_all(&inst_dir);
        return Err(err);
    }

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let qmp_port = pick_free_port()?;
    let qga_port = pick_free_port()?;

    let pid = match spawn_vm_process(
        &rt,
        &inst_dir,
        &overlay_disk,
        &ovmf_vars,
        ram_mb,
        cpus,
        width,
        height,
        ssh_port,
        vnc_port,
        qmp_port,
        qga_port,
        iso_abs.as_deref(),
        live_mode,
    ) {
        Ok(p) => p,
        Err(err) => {
            let _ = fs::remove_file(&lease_path);
            let _ = fs::remove_dir_all(&inst_dir);
            return Err(err);
        }
    };

    let now = now_unix();
    let lease = VmLease {
        name: clean.clone(),
        pid,
        ssh_port,
        vnc_port,
        ssh_user: ssh_user.to_string(),
        ram_mb,
        cpus,
        qmp_port,
        qga_port,
        resolution: Some(format!("{width}x{height}")),
        overlay_disk,
        ovmf_vars,
        iso_path: iso_abs,
        live_mode,
        repo_path: repo_abs.clone(),
        ttl_mins: Some(ttl_mins),
        created_unix: now,
        last_used_unix: now,
    };

    lease_file.write_all((serde_json::to_string_pretty(&lease)? + "\n").as_bytes())?;
    drop(lease_file);

    let mut ready_info: Option<Value> = None;
    if wait_ready {
        ready_info = Some(wait_vm_inner(
            paths,
            &lease,
            wait_desktop,
            None,
            None,
            boot_timeout,
        )?);
    }

    let mut sync_info: Option<Value> = None;
    if let Some(ref rp) = repo_abs {
        sync_info = Some(sync_vm_inner(paths, &lease, rp, false, false)?);
    }

    if json_out {
        print_json(&json!({
            "lease": lease,
            "ready": ready_info,
            "sync": sync_info,
        }))
    } else {
        if rt.accel == VmAccel::Tcg {
            println!("Warning: running with software TCG emulation (very slow). Consider `kanso-lab sandbox` for UI work.");
        }
        println!(
            "VM `{}` claimed (PID {}, {} MiB, {} vCPU, QGA 127.0.0.1:{}, QMP 127.0.0.1:{}, VNC 127.0.0.1:{})",
            lease.name,
            lease.pid,
            lease.ram_mb,
            lease.cpus,
            lease.qga_port,
            lease.qmp_port,
            lease.vnc_port,
        );
        Ok(())
    }
}

fn load_active_lease(paths: &LabPaths, name: &str) -> Result<VmLease> {
    let clean = validate_name(name)?;
    let lease_path = paths.vm_leases_dir().join(format!("{clean}.json"));
    if !lease_path.is_file() {
        bail!("no VM lease named `{clean}` (run `kanso-lab vm claim {clean}` first)");
    }
    let raw = fs::read_to_string(&lease_path)?;
    let mut lease: VmLease = serde_json::from_str(&raw)?;
    if !pid_alive(lease.pid) {
        bail!(
            "VM `{clean}` is no longer running (PID {} exited). Run `kanso-lab vm release {clean}`.",
            lease.pid
        );
    }
    touch_lease(paths, &mut lease);
    Ok(lease)
}

fn ssh_base_args(paths: &LabPaths, lease: &VmLease) -> Vec<String> {
    let known_hosts = if cfg!(windows) {
        "UserKnownHostsFile=NUL"
    } else {
        "UserKnownHostsFile=/dev/null"
    };
    let mut args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        known_hosts.into(),
        "-o".into(),
        "ConnectTimeout=5".into(),
        "-p".into(),
        lease.ssh_port.to_string(),
    ];
    let key = paths.vm_ssh_key();
    if key.is_file() {
        args.push("-i".into());
        args.push(tool_path_arg(&key));
    }
    args.push(format!("{}@127.0.0.1", lease.ssh_user));
    args
}

fn vm_wayland_prefix() -> &'static str {
    r#"export XDG_RUNTIME_DIR="/run/user/$(id -u)"; \
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-$(ls "$XDG_RUNTIME_DIR"/wayland-* 2>/dev/null | head -n1 | xargs -r basename)}"; \
export HYPRLAND_INSTANCE_SIGNATURE="${HYPRLAND_INSTANCE_SIGNATURE:-$(ls "$XDG_RUNTIME_DIR"/hypr 2>/dev/null | head -n1)}"; \
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"; \
export GTK_A11Y=atspi; export NO_AT_BRIDGE=0; "#
}

fn ssh_run(paths: &LabPaths, lease: &VmLease, remote_cmd: &str) -> Result<std::process::Output> {
    let mut args = ssh_base_args(paths, lease);
    args.push(format!("{}{}", vm_wayland_prefix(), remote_cmd));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_capture("ssh", &refs)
}

/// Run a shell script inside the guest using QEMU Guest Agent (primary, zero-SSH) with SSH fallback.
fn guest_run(
    paths: &LabPaths,
    lease: &VmLease,
    script: &str,
    as_root: bool,
    timeout: Duration,
) -> Result<GuestExecResult> {
    if lease.qga_port > 0 && qga::ping(lease.qga_port) {
        let full_cmd = if as_root {
            script.to_string()
        } else {
            let user_script = format!("{}{}", vm_wayland_prefix(), script);
            format!(
                "su -s /bin/bash {} -c {}",
                shell_quote(&lease.ssh_user),
                shell_quote(&user_script)
            )
        };
        let out = qga::exec(
            lease.qga_port,
            "/usr/bin/bash",
            &["-c", &full_cmd],
            &[],
            None,
            timeout,
        )?;
        return Ok(GuestExecResult {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            transport: "qga",
        });
    }

    if command_exists("ssh") {
        let remote = if as_root {
            format!("sudo bash -c {}", shell_quote(script))
        } else {
            script.to_string()
        };
        let out = ssh_run(paths, lease, &remote)?;
        return Ok(GuestExecResult {
            exit_code: out.status.code().unwrap_or(1),
            stdout: out.stdout,
            stderr: out.stderr,
            transport: "ssh",
        });
    }

    bail!(
        "neither QEMU Guest Agent (port {}) nor SSH (port {}) is reachable for VM `{}` (wait for boot with `kanso-lab vm wait {}`)",
        lease.qga_port,
        lease.ssh_port,
        lease.name,
        lease.name
    );
}

fn wait_vm_inner(
    paths: &LabPaths,
    lease: &VmLease,
    desktop: bool,
    window: Option<&str>,
    text: Option<&str>,
    timeout_secs: u64,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
    // Stage 1: Wait for guest agent (or SSH fallback) to respond.
    let transport = loop {
        if !pid_alive(lease.pid) {
            bail!(
                "VM `{}` exited while waiting for boot (PID {}). Check {}",
                lease.name,
                lease.pid,
                paths
                    .vm_instances_dir()
                    .join(&lease.name)
                    .join("qemu.log")
                    .display()
            );
        }
        if lease.qga_port > 0 && qga::ping(lease.qga_port) {
            break "qga";
        }
        if command_exists("ssh") {
            if let Ok(out) = ssh_run(paths, lease, "true") {
                if out.status.success() {
                    break "ssh";
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {timeout_secs}s waiting for guest agent / SSH in VM `{}`",
                lease.name
            );
        }
        thread::sleep(Duration::from_millis(500));
    };

    // Stage 2: Optionally wait for Hyprland compositor socket.
    let need_desktop = desktop || window.is_some() || text.is_some();
    if need_desktop {
        loop {
            if let Ok(st) = query_state_json(paths, lease) {
                let has_monitors = st["monitors"]
                    .as_array()
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
                if has_monitors {
                    break;
                }
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {timeout_secs}s waiting for Hyprland desktop in VM `{}`",
                    lease.name
                );
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    // Stage 3: Optionally wait for window or AT-SPI2 text.
    let mut matched_window: Option<Value> = None;
    let mut matched_widget: Option<Value> = None;
    if window.is_some() || text.is_some() {
        loop {
            let win_ok = match window {
                Some(needle) => {
                    let st = query_state_json(paths, lease)?;
                    if let Some(w) = find_hypr_window(&st, needle) {
                        matched_window = Some(w.clone());
                        true
                    } else {
                        false
                    }
                }
                None => true,
            };
            let text_ok = if win_ok {
                match text {
                    Some(needle) => {
                        let tree =
                            query_ui_tree_vm(paths, lease, Some(needle), None, None, false, 10)?;
                        if let Some(first) = tree["nodes"].as_array().and_then(|a| a.first()) {
                            matched_widget = Some(first.clone());
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                }
            } else {
                false
            };

            if win_ok && text_ok {
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for window={window:?} text={text:?} in VM `{}`",
                    lease.name
                );
            }
            thread::sleep(Duration::from_millis(300));
        }
    }

    Ok(json!({
        "name": lease.name,
        "ready": true,
        "transport": transport,
        "desktop_ready": need_desktop,
        "window": matched_window,
        "widget": matched_widget,
    }))
}

fn wait_vm(
    paths: &LabPaths,
    name: &str,
    desktop: bool,
    window: Option<&str>,
    text: Option<&str>,
    timeout: u64,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let res = wait_vm_inner(paths, &lease, desktop, window, text, timeout)?;
    if json_out {
        print_json(&res)
    } else {
        println!(
            "VM `{}` is ready (transport={}).",
            lease.name,
            res["transport"].as_str().unwrap_or("qga")
        );
        Ok(())
    }
}

fn sync_via_tar_ssh(paths: &LabPaths, lease: &VmLease, repo_root: &Path) -> Result<()> {
    if !command_exists("tar") {
        bail!("`tar` is required for SSH vm sync fallback");
    }
    if !command_exists("ssh") {
        bail!("`ssh` is required for SSH vm sync fallback");
    }

    let mut tar_child = Command::new("tar")
        .args(tar_sync_args(repo_root))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar` for vm sync")?;
    let tar_stdout = tar_child
        .stdout
        .take()
        .context("failed to capture `tar` stdout")?;
    let mut tar_stderr = tar_child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut err) = tar_stderr {
            let _ = err.read_to_end(&mut buf);
        }
        buf
    });

    let mut ssh_args = ssh_base_args(paths, lease);
    ssh_args.push(
        "rm -rf /tmp/kanso-os-sync && mkdir -p /tmp/kanso-os-sync && tar -xf - -C /tmp/kanso-os-sync"
            .to_string(),
    );
    let ssh_child = match Command::new("ssh")
        .args(&ssh_args)
        .stdin(Stdio::from(tar_stdout))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = tar_child.kill();
            let _ = tar_child.wait();
            let _ = stderr_reader.join();
            return Err(err).context("failed to spawn `ssh` for vm sync");
        }
    };

    let ssh_out = ssh_child
        .wait_with_output()
        .context("failed to wait for `ssh` during vm sync")?;
    let tar_status = tar_child
        .wait()
        .context("failed to wait for `tar` during vm sync")?;
    let tar_err = stderr_reader.join().unwrap_or_default();

    if !tar_status.success() {
        bail!(
            "`tar` failed during vm sync: {}",
            String::from_utf8_lossy(&tar_err).trim()
        );
    }
    if !ssh_out.status.success() {
        bail!(
            "`ssh` failed while unpacking synced files: {}",
            String::from_utf8_lossy(&ssh_out.stderr).trim()
        );
    }
    Ok(())
}

fn sync_vm_inner(
    paths: &LabPaths,
    lease: &VmLease,
    repo_root: &Path,
    with_wallpapers: bool,
    reload_hypr: bool,
) -> Result<Value> {
    let manifest_path = paths
        .vm_instances_dir()
        .join(&lease.name)
        .join("sync-manifest.json");
    let prev = load_manifest(&manifest_path);
    let delta = compute_sync_delta(repo_root, prev.as_ref(), with_wallpapers)?;

    if delta.changed.is_empty() && delta.removed.is_empty() {
        if reload_hypr {
            let _ = guest_run(
                paths,
                lease,
                "hyprctl reload",
                false,
                Duration::from_secs(10),
            );
        }
        return Ok(json!({
            "name": lease.name,
            "synced_from": repo_root.display().to_string(),
            "transport": "noop",
            "changed_files": 0,
            "removed_files": 0,
            "unchanged_files": delta.unchanged,
            "ok": true
        }));
    }

    let transport: &str;
    if lease.qga_port > 0 && qga::ping(lease.qga_port) {
        transport = "qga-incremental";
        if !delta.changed.is_empty() {
            let tar_bytes = build_ustar_archive(&delta.changed)?;
            qga::write_file(lease.qga_port, "/tmp/kanso-sync.tar", &tar_bytes)?;
            let unpack = qga::exec(
                lease.qga_port,
                "/usr/bin/bash",
                &[
                    "-c",
                    "mkdir -p /tmp/kanso-os-sync && tar -xf /tmp/kanso-sync.tar -C /tmp/kanso-os-sync && rm -f /tmp/kanso-sync.tar",
                ],
                &[],
                None,
                Duration::from_secs(60),
            )?;
            if unpack.exit_code != 0 {
                bail!(
                    "failed to unpack incremental sync archive inside VM: {}",
                    String::from_utf8_lossy(&unpack.stderr)
                );
            }
        }
        let apply_script = vm_apply_synced_files_script(&delta.removed);
        let apply = qga::exec(
            lease.qga_port,
            "/usr/bin/bash",
            &["-c", &apply_script],
            &[],
            None,
            Duration::from_secs(60),
        )?;
        if apply.exit_code != 0 {
            bail!(
                "failed to apply synced files inside VM: {}",
                String::from_utf8_lossy(&apply.stderr)
            );
        }
    } else {
        transport = if cfg!(unix) && command_exists("rsync") {
            let dest = format!("{}@127.0.0.1:/tmp/kanso-os-sync/", lease.ssh_user);
            let mut ssh_cmd = format!(
                "ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -p {}",
                lease.ssh_port
            );
            let key = paths.vm_ssh_key();
            if key.is_file() {
                ssh_cmd.push_str(&format!(" -i {}", shell_quote(&key.display().to_string())));
            }
            run_checked(
                "rsync",
                &[
                    "-az",
                    "--delete",
                    "--exclude=.git",
                    "--exclude=target",
                    "-e",
                    &ssh_cmd,
                    &format!("{}/", repo_root.display()),
                    &dest,
                ],
            )?;
            "rsync"
        } else {
            sync_via_tar_ssh(paths, lease, repo_root)?;
            "tar-ssh"
        };
        let apply_script = vm_apply_synced_files_script(&delta.removed);
        let res = guest_run(paths, lease, &apply_script, true, Duration::from_secs(60))?;
        if res.exit_code != 0 {
            bail!(
                "failed to apply synced files inside VM: {}",
                String::from_utf8_lossy(&res.stderr)
            );
        }
    }

    save_manifest(&manifest_path, &delta.manifest)?;

    if reload_hypr {
        let _ = guest_run(
            paths,
            lease,
            "hyprctl reload",
            false,
            Duration::from_secs(10),
        );
    }

    Ok(json!({
        "name": lease.name,
        "synced_from": repo_root.display().to_string(),
        "transport": transport,
        "changed_files": delta.changed.len(),
        "removed_files": delta.removed.len(),
        "unchanged_files": delta.unchanged,
        "reloaded_hyprland": reload_hypr,
        "ok": true
    }))
}

fn sync_vm(
    paths: &LabPaths,
    name: &str,
    repo: Option<&Path>,
    with_wallpapers: bool,
    reload: bool,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let repo_candidate = repo.or(lease.repo_path.as_deref());
    let repo_root = resolve_repo_root(repo_candidate)?;
    let res = sync_vm_inner(paths, &lease, &repo_root, with_wallpapers, reload)?;

    if json_out {
        print_json(&res)
    } else {
        println!(
            "Synced {} into VM `{}` ({} changed, {} removed, {} unchanged via {})",
            repo_root.display(),
            lease.name,
            res["changed_files"].as_u64().unwrap_or(0),
            res["removed_files"].as_u64().unwrap_or(0),
            res["unchanged_files"].as_u64().unwrap_or(0),
            res["transport"].as_str().unwrap_or("qga")
        );
        Ok(())
    }
}

fn exec_vm(
    paths: &LabPaths,
    name: &str,
    as_root: bool,
    detach: bool,
    timeout_secs: u64,
    cmd: &[String],
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let joined = cmd
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");

    if detach && lease.qga_port > 0 && qga::ping(lease.qga_port) {
        let full = if as_root {
            format!("nohup {joined} >/dev/null 2>&1 </dev/null &")
        } else {
            let u = format!(
                "{}{} >/dev/null 2>&1 </dev/null &",
                vm_wayland_prefix(),
                joined
            );
            format!(
                "su -s /bin/bash {} -c {}",
                shell_quote(&lease.ssh_user),
                shell_quote(&u)
            )
        };
        let pid = qga::exec_detached(lease.qga_port, "/usr/bin/bash", &["-c", &full], &[])?;
        if json_out {
            return print_json(&json!({
                "detached": true,
                "pid": pid,
                "transport": "qga",
                "exit_code": 0,
            }));
        }
        println!(
            "Started detached command in VM `{}` (guest PID {pid})",
            lease.name
        );
        return Ok(());
    }

    let script = if detach {
        format!("nohup {joined} >/dev/null 2>&1 </dev/null &")
    } else {
        joined
    };
    let out = guest_run(
        paths,
        &lease,
        &script,
        as_root,
        Duration::from_secs(timeout_secs.max(5)),
    )?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if json_out {
        print_json(&json!({
            "exit_code": out.exit_code,
            "detached": detach,
            "transport": out.transport,
            "stdout": stdout,
            "stderr": stderr,
        }))?;
        if out.exit_code != 0 {
            bail!("VM exec exited with status {}", out.exit_code);
        }
        return Ok(());
    }
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    if out.exit_code != 0 {
        bail!("VM exec exited with status {}", out.exit_code);
    }
    Ok(())
}

fn query_state_json(paths: &LabPaths, lease: &VmLease) -> Result<Value> {
    let py = r#"python3 - <<'PY'
import json, subprocess
def hjson(cmd):
    p = subprocess.run(["hyprctl", "-j", cmd], capture_output=True, text=True)
    if p.returncode != 0 or not p.stdout.strip():
        return None
    try:
        return json.loads(p.stdout)
    except Exception:
        return None
err_p = subprocess.run(["hyprctl", "configerrors"], capture_output=True, text=True)
cfg_errors = [l.strip() for l in (err_p.stdout or "").splitlines() if l.strip()] if err_p.returncode == 0 else []
print(json.dumps({
    "monitors": hjson("monitors") or [],
    "clients": hjson("clients") or [],
    "activewindow": hjson("activewindow") or {},
    "layers": hjson("layers") or {},
    "configerrors": cfg_errors,
}))
PY"#;
    let out = guest_run(paths, lease, py, false, Duration::from_secs(15))?;
    if out.exit_code != 0 {
        bail!(
            "failed to query Hyprland state in VM `{}`: {}",
            lease.name,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    serde_json::from_slice(&out.stdout).context("failed to parse Hyprland state JSON")
}

fn state_vm(paths: &LabPaths, name: &str, json_out: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let val = query_state_json(paths, &lease)?;
    if json_out {
        return print_json(&val);
    }
    let monitors = val["monitors"].as_array().map(|a| a.len()).unwrap_or(0);
    let clients = val["clients"].as_array().cloned().unwrap_or_default();
    let cfg_errs = val["configerrors"].as_array().map(|a| a.len()).unwrap_or(0);
    println!(
        "VM `{}`: {monitors} monitor(s), {} window(s), {cfg_errs} Hyprland config error(s)",
        lease.name,
        clients.len()
    );
    for c in &clients {
        println!(
            "  - [{}] {:?}",
            c["class"].as_str().unwrap_or(""),
            c["title"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

fn find_hypr_window<'a>(state_val: &'a Value, needle: &str) -> Option<&'a Value> {
    let low = needle.to_ascii_lowercase();
    state_val["clients"].as_array()?.iter().find(|c| {
        let class = c["class"].as_str().unwrap_or("").to_ascii_lowercase();
        let title = c["title"].as_str().unwrap_or("").to_ascii_lowercase();
        class.contains(&low) || title.contains(&low)
    })
}

fn query_ui_tree_vm(
    paths: &LabPaths,
    lease: &VmLease,
    query: Option<&str>,
    role: Option<&str>,
    app: Option<&str>,
    all: bool,
    max_nodes: u32,
) -> Result<Value> {
    // Ensure helper exists inside guest if this VM wasn't initialized with finalize.
    if lease.qga_port > 0 && qga::ping(lease.qga_port) {
        let check = qga::exec(
            lease.qga_port,
            "/usr/bin/test",
            &["-x", "/usr/local/bin/kanso-ui-tree"],
            &[],
            None,
            Duration::from_secs(5),
        );
        if !matches!(check, Ok(r) if r.exit_code == 0) {
            let _ = qga::write_file(
                lease.qga_port,
                "/usr/local/bin/kanso-ui-tree",
                EMBEDDED_UI_TREE.as_bytes(),
            );
            let _ = qga::exec(
                lease.qga_port,
                "/usr/bin/chmod",
                &["0755", "/usr/local/bin/kanso-ui-tree"],
                &[],
                None,
                Duration::from_secs(5),
            );
        }
    }

    let mut cmd = format!("/usr/local/bin/kanso-ui-tree --max-nodes {max_nodes}");
    if let Some(q) = query {
        cmd.push_str(&format!(" --query {}", shell_quote(q)));
    }
    if let Some(r) = role {
        cmd.push_str(&format!(" --role {}", shell_quote(r)));
    }
    if let Some(a) = app {
        cmd.push_str(&format!(" --app {}", shell_quote(a)));
    }
    if all {
        cmd.push_str(" --all");
    }

    let out = guest_run(paths, lease, &cmd, false, Duration::from_secs(20))?;
    if out.exit_code != 0 {
        bail!(
            "kanso-ui-tree failed in VM `{}`: {}{}",
            lease.name,
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }
    serde_json::from_slice(&out.stdout).context("failed to parse AT-SPI2 UI tree JSON from VM")
}

#[allow(clippy::too_many_arguments)]
fn ui_tree_vm(
    paths: &LabPaths,
    name: &str,
    query: Option<&str>,
    role: Option<&str>,
    app: Option<&str>,
    all: bool,
    max_nodes: u32,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let val = query_ui_tree_vm(paths, &lease, query, role, app, all, max_nodes)?;
    if json_out {
        return print_json(&val);
    }
    let nodes = val["nodes"].as_array().cloned().unwrap_or_default();
    println!(
        "UI tree for VM `{}` ({} widget(s)):",
        lease.name,
        nodes.len()
    );
    for n in &nodes {
        let role = n["role"].as_str().unwrap_or("");
        let label = n["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| n["text"].as_str())
            .unwrap_or("");
        if let Some(c) = n["center"].as_array() {
            println!(
                "  [{role}] {:?} center=({}, {})",
                label,
                c[0].as_i64().unwrap_or(0),
                c[1].as_i64().unwrap_or(0)
            );
        } else {
            println!("  [{role}] {:?}", label);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn launch_vm_app(
    paths: &LabPaths,
    name: &str,
    app: &str,
    page: Option<&str>,
    no_wait: bool,
    timeout: u64,
    extra_args: &[String],
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let spec = resolve_kanso_app(app, page, extra_args)?;
    let log_path = format!("/tmp/kanso-lab-logs/{}.log", spec.log_name);
    let argv_json = serde_json::to_string(&spec.argv)?;
    let script = format!(
        "mkdir -p /tmp/kanso-lab-logs && python3 -c {py} {argv} {log}",
        py = shell_quote(
            "import json, subprocess, sys; argv = json.loads(sys.argv[1]); log = open(sys.argv[2], 'ab'); p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True, close_fds=True); print(p.pid)"
        ),
        argv = shell_quote(&argv_json),
        log = shell_quote(&log_path),
    );
    let out = guest_run(paths, &lease, &script, false, Duration::from_secs(15))?;
    if out.exit_code != 0 {
        bail!(
            "failed to launch `{}` in VM `{}`: {}",
            spec.id,
            lease.name,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let pid: u32 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);

    let mut mapped_window: Option<Value> = None;
    if !no_wait {
        let wait_res = wait_vm_inner(paths, &lease, true, Some(spec.window_hint), None, timeout)?;
        mapped_window = wait_res.get("window").cloned();
    }

    if json_out {
        print_json(&json!({
            "name": lease.name,
            "app": spec.id,
            "pid": pid,
            "log_path": log_path,
            "window": mapped_window,
        }))
    } else {
        println!(
            "Launched `{}` in VM `{}` (PID {pid}, log {log_path})",
            spec.id, lease.name
        );
        Ok(())
    }
}

fn vm_display_dimensions(paths: &LabPaths, lease: &VmLease) -> (u32, u32) {
    if let Ok(st) = query_state_json(paths, lease) {
        if let Some(m) = st["monitors"].as_array().and_then(|a| a.first()) {
            let w = m["width"].as_u64().unwrap_or(0) as u32;
            let h = m["height"].as_u64().unwrap_or(0) as u32;
            if w > 0 && h > 0 {
                return (w, h);
            }
        }
    }
    if let Some(ref res) = lease.resolution {
        if let Ok((w, h)) = validate_resolution(res) {
            return (w, h);
        }
    }
    (1280, 800)
}

#[allow(clippy::too_many_arguments)]
fn screenshot_vm_inner(
    paths: &LabPaths,
    lease: &VmLease,
    out_path: Option<&Path>,
    grid: bool,
    crop: Option<&str>,
    window: Option<&str>,
    diff_baseline: Option<&Path>,
    diff_out: Option<&Path>,
) -> Result<(PathBuf, usize, &'static str, Option<DiffReport>)> {
    let dest = match out_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            p.to_path_buf()
        }
        None => default_capture_path(paths, "vm", &lease.name)?,
    };

    // Try Wayland `grim` inside guest first (cleanest compositor capture); fall back to QMP framebuffer
    // screendump automatically (works on UEFI, Limine, Plymouth, kmscon installer, and greeter!).
    let (mut png_bytes, source) =
        match guest_run(paths, lease, "grim -", false, Duration::from_secs(15)) {
            Ok(out) if out.exit_code == 0 && !out.stdout.is_empty() => (out.stdout, "grim"),
            _ => {
                let inst_dir = paths.vm_instances_dir().join(&lease.name);
                fs::create_dir_all(&inst_dir)?;
                let tmp_ppm = inst_dir.join("screendump.ppm");
                let bytes =
                    qmp::screendump_png(lease.qmp_port, &tmp_ppm, &tool_path_arg(&tmp_ppm))?;
                (bytes, "qmp")
            }
        };

    if let Some(win_needle) = window {
        let st = query_state_json(paths, lease)?;
        let Some(c) = find_hypr_window(&st, win_needle) else {
            bail!(
                "no Hyprland window matching {:?} found for --window crop",
                win_needle
            );
        };
        let x = c["at"][0].as_u64().unwrap_or(0) as u32;
        let y = c["at"][1].as_u64().unwrap_or(0) as u32;
        let ww = c["size"][0].as_u64().unwrap_or(0) as u32;
        let hh = c["size"][1].as_u64().unwrap_or(0) as u32;
        if ww > 0 && hh > 0 {
            png_bytes = crop_png(&png_bytes, x, y, ww, hh)?;
        }
    } else if let Some(rect_str) = crop {
        let (x, y, w, h) = parse_crop_rect(rect_str)?;
        png_bytes = crop_png(&png_bytes, x, y, w, h)?;
    }

    let diff_report = if let Some(base_path) = diff_baseline {
        let base_bytes = fs::read(base_path)
            .with_context(|| format!("failed to read baseline PNG {}", base_path.display()))?;
        let (report, visual) = diff_png(&base_bytes, &png_bytes, 2, diff_out.is_some())?;
        if let (Some(dp), Some(vis_bytes)) = (diff_out, visual) {
            if let Some(parent) = dp.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(dp, vis_bytes)?;
        }
        Some(report)
    } else {
        None
    };

    let final_bytes = if grid {
        overlay_grid_png(&png_bytes)?
    } else {
        png_bytes
    };
    fs::write(&dest, &final_bytes)?;

    Ok((dest, final_bytes.len(), source, diff_report))
}

#[allow(clippy::too_many_arguments)]
fn screenshot_vm(
    paths: &LabPaths,
    name: &str,
    out_path: Option<&Path>,
    grid: bool,
    crop: Option<&str>,
    window: Option<&str>,
    diff_baseline: Option<&Path>,
    diff_out: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let (dest, bytes_len, source, diff_report) = screenshot_vm_inner(
        paths,
        &lease,
        out_path,
        grid,
        crop,
        window,
        diff_baseline,
        diff_out,
    )?;

    if json_out {
        print_json(&json!({
            "name": lease.name,
            "path": dest.display().to_string(),
            "bytes": bytes_len,
            "source": source,
            "grid": grid,
            "diff": diff_report,
        }))
    } else {
        println!("{}", dest.display());
        if let Some(ref rep) = diff_report {
            println!(
                "Diff vs baseline: {} changed pixel(s) ({:.2}%), identical={}",
                rep.changed_pixels, rep.diff_percent, rep.identical
            );
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn click_vm_inner(
    paths: &LabPaths,
    lease: &VmLease,
    x: Option<u32>,
    y: Option<u32>,
    text: Option<&str>,
    role: Option<&str>,
    button: MouseButton,
    double: bool,
) -> Result<Value> {
    let (tx, ty, matched_widget) = if let Some(label) = text {
        let tree = query_ui_tree_vm(paths, lease, Some(label), role, None, false, 50)?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        let text_low = label.trim().to_ascii_lowercase();
        let chosen = nodes
            .into_iter()
            .filter(|n| n.get("center").and_then(Value::as_array).is_some())
            .max_by_key(|n| {
                let name_low = n["name"].as_str().unwrap_or("").trim().to_ascii_lowercase();
                let has_actions = n["actions"]
                    .as_array()
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
                (name_low == text_low, has_actions)
            })
            .with_context(|| format!("no visible widget matching text={label:?} role={role:?}"))?;
        let cx = chosen["center"][0].as_u64().unwrap_or(0) as u32;
        let cy = chosen["center"][1].as_u64().unwrap_or(0) as u32;
        (cx, cy, Some(chosen))
    } else if let (Some(px), Some(py)) = (x, y) {
        (px, py, None)
    } else {
        bail!("provide pixel coordinates `<x> <y>` or `--text <label>`");
    };

    let (w, h) = vm_display_dimensions(paths, lease);
    qmp::pointer_click(lease.qmp_port, tx, ty, w, h, button, double)?;

    Ok(json!({
        "action": if double { "double-click" } else { "click" },
        "x": tx,
        "y": ty,
        "button": button.as_str(),
        "monitor": [w, h],
        "transport": "qmp-hid",
        "widget": matched_widget,
    }))
}

#[allow(clippy::too_many_arguments)]
fn click_vm(
    paths: &LabPaths,
    name: &str,
    x: Option<u32>,
    y: Option<u32>,
    text: Option<&str>,
    role: Option<&str>,
    button: MouseButton,
    double: bool,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let res = click_vm_inner(paths, &lease, x, y, text, role, button, double)?;
    if json_out {
        print_json(&res)
    } else {
        println!(
            "Sent {} ({}) at ({}, {}) to VM `{}`",
            res["action"].as_str().unwrap_or("click"),
            button.as_str(),
            res["x"].as_u64().unwrap_or(0),
            res["y"].as_u64().unwrap_or(0),
            lease.name
        );
        Ok(())
    }
}

fn move_vm(paths: &LabPaths, name: &str, x: u32, y: u32, json_out: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let (w, h) = vm_display_dimensions(paths, &lease);
    qmp::pointer_move(lease.qmp_port, x, y, w, h)?;
    if json_out {
        print_json(&json!({ "action": "move", "x": x, "y": y, "monitor": [w, h] }))
    } else {
        println!("Moved pointer to ({x}, {y}) in VM `{}`", lease.name);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn drag_vm(
    paths: &LabPaths,
    name: &str,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    button: MouseButton,
    steps: u32,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let (w, h) = vm_display_dimensions(paths, &lease);
    qmp::pointer_drag(lease.qmp_port, x1, y1, x2, y2, w, h, button, steps)?;
    if json_out {
        print_json(&json!({
            "action": "drag",
            "from": [x1, y1],
            "to": [x2, y2],
            "button": button.as_str(),
            "steps": steps,
        }))
    } else {
        println!(
            "Dragged ({x1}, {y1}) -> ({x2}, {y2}) in VM `{}`",
            lease.name
        );
        Ok(())
    }
}

fn scroll_vm(
    paths: &LabPaths,
    name: &str,
    x: u32,
    y: u32,
    delta: f64,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let (w, h) = vm_display_dimensions(paths, &lease);
    qmp::pointer_scroll(lease.qmp_port, x, y, w, h, delta)?;
    if json_out {
        print_json(&json!({ "action": "scroll", "x": x, "y": y, "delta": delta }))
    } else {
        println!("Scrolled {delta} at ({x}, {y}) in VM `{}`", lease.name);
        Ok(())
    }
}

fn key_vm_inner(paths: &LabPaths, lease: &VmLease, combo: &str) -> Result<Value> {
    // Hardware HID via QMP works in UEFI, kmscon installer, greetd login, AND Hyprland.
    if qmp::send_key_combo(lease.qmp_port, combo).is_ok() {
        return Ok(json!({ "action": "key", "combo": combo, "transport": "qmp-hid" }));
    }
    // Fallback to Wayland `wtype` for XKB-only keysyms not mapped in QMP qcodes.
    let wtype_args = combo_to_wtype_args(combo)?;
    let cmd = format!(
        "wtype {}",
        wtype_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let out = guest_run(paths, lease, &cmd, false, Duration::from_secs(10))?;
    if out.exit_code != 0 {
        bail!("VM key failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(json!({ "action": "key", "combo": combo, "transport": "wtype" }))
}

fn key_vm(paths: &LabPaths, name: &str, combo: &str, json_out: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let res = key_vm_inner(paths, &lease, combo)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Sent key `{combo}` to VM `{}`", lease.name);
        Ok(())
    }
}

fn type_vm_inner(paths: &LabPaths, lease: &VmLease, text: &str) -> Result<Value> {
    let cmd = format!("wtype -- {}", shell_quote(text));
    if let Ok(out) = guest_run(paths, lease, &cmd, false, Duration::from_secs(15)) {
        if out.exit_code == 0 {
            return Ok(json!({
                "action": "type",
                "length": text.chars().count(),
                "transport": "wtype",
            }));
        }
    }
    // Fallback to hardware HID typing for pre-login TTY / kmscon installer / greeter!
    qmp::type_ascii(lease.qmp_port, text)?;
    Ok(json!({
        "action": "type",
        "length": text.chars().count(),
        "transport": "qmp-hid",
    }))
}

fn type_vm(paths: &LabPaths, name: &str, text: &str, json_out: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let res = type_vm_inner(paths, &lease, text)?;
    if json_out {
        print_json(&res)
    } else {
        println!(
            "Typed {} character(s) into VM `{}`",
            text.chars().count(),
            lease.name
        );
        Ok(())
    }
}

fn batch_vm(
    paths: &LabPaths,
    name: &str,
    file: Option<&Path>,
    steps_inline: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let raw = if let Some(path) = file {
        fs::read_to_string(path)
            .with_context(|| format!("failed to read batch file {}", path.display()))?
    } else if let Some(s) = steps_inline {
        s.to_string()
    } else {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    };

    let steps = parse_batch_steps(&raw).context("failed to parse batch steps JSON")?;
    let mut results = Vec::with_capacity(steps.len());
    let (w, h) = vm_display_dimensions(paths, &lease);

    for (idx, step) in steps.into_iter().enumerate() {
        let res = match step {
            BatchStep::Click {
                x,
                y,
                text,
                role,
                button,
                double,
            } => click_vm_inner(
                paths,
                &lease,
                x,
                y,
                text.as_deref(),
                role.as_deref(),
                parse_mouse_button(&button)?,
                double,
            )?,
            BatchStep::Move { x, y } => {
                qmp::pointer_move(lease.qmp_port, x, y, w, h)?;
                json!({ "action": "move", "x": x, "y": y })
            }
            BatchStep::Drag {
                x1,
                y1,
                x2,
                y2,
                button,
                steps,
            } => {
                let btn = parse_mouse_button(&button)?;
                qmp::pointer_drag(lease.qmp_port, x1, y1, x2, y2, w, h, btn, steps)?;
                json!({ "action": "drag", "from": [x1, y1], "to": [x2, y2] })
            }
            BatchStep::Scroll { x, y, delta, .. } => {
                qmp::pointer_scroll(lease.qmp_port, x, y, w, h, delta)?;
                json!({ "action": "scroll", "x": x, "y": y, "delta": delta })
            }
            BatchStep::Key { combo } => key_vm_inner(paths, &lease, &combo)?,
            BatchStep::Type { text } => type_vm_inner(paths, &lease, &text)?,
            BatchStep::Wait {
                window,
                text,
                stable: _,
                ms,
                timeout,
            } => {
                let r = if window.is_some() || text.is_some() {
                    wait_vm_inner(
                        paths,
                        &lease,
                        true,
                        window.as_deref(),
                        text.as_deref(),
                        timeout,
                    )?
                } else {
                    json!({ "ok": true })
                };
                if ms > 0 {
                    thread::sleep(Duration::from_millis(ms));
                }
                r
            }
            BatchStep::Screenshot {
                out,
                grid,
                crop,
                window,
                diff,
            } => {
                let (dest, bytes, source, rep) = screenshot_vm_inner(
                    paths,
                    &lease,
                    out.as_deref().map(Path::new),
                    grid,
                    crop.as_deref(),
                    window.as_deref(),
                    diff.as_deref().map(Path::new),
                    None,
                )?;
                json!({
                    "action": "screenshot",
                    "path": dest.display().to_string(),
                    "bytes": bytes,
                    "source": source,
                    "diff": rep,
                })
            }
            BatchStep::UiTree { query, role } => query_ui_tree_vm(
                paths,
                &lease,
                query.as_deref(),
                role.as_deref(),
                None,
                false,
                100,
            )?,
            BatchStep::State => query_state_json(paths, &lease)?,
            BatchStep::Theme { theme, mode } => {
                let mut cmd = format!(
                    "bash /usr/lib/kanso/scripts/switch_theme.sh {}",
                    shell_quote(&theme)
                );
                if let Some(ref m) = mode {
                    cmd.push_str(&format!(" --mode {}", shell_quote(m)));
                }
                let out = guest_run(paths, &lease, &cmd, false, Duration::from_secs(30))?;
                json!({ "action": "theme", "exit_code": out.exit_code })
            }
            BatchStep::Exec { cmd } => {
                let joined = cmd
                    .iter()
                    .map(|s| shell_quote(s))
                    .collect::<Vec<_>>()
                    .join(" ");
                let out = guest_run(paths, &lease, &joined, false, Duration::from_secs(60))?;
                json!({
                    "action": "exec",
                    "exit_code": out.exit_code,
                    "stdout": String::from_utf8_lossy(&out.stdout),
                    "stderr": String::from_utf8_lossy(&out.stderr),
                })
            }
        };
        results.push(json!({ "step": idx, "result": res }));
    }

    if json_out {
        print_json(&json!({ "name": lease.name, "steps_run": results.len(), "results": results }))
    } else {
        println!(
            "Completed {} batch step(s) in VM `{}`.",
            results.len(),
            lease.name
        );
        Ok(())
    }
}

fn logs_vm(
    paths: &LabPaths,
    name: &str,
    app: Option<&str>,
    journal: Option<&str>,
    qemu_log: bool,
    tail: usize,
    json_out: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let text = if qemu_log {
        let log_path = paths.vm_instances_dir().join(&lease.name).join("qemu.log");
        let raw = fs::read_to_string(&log_path).unwrap_or_default();
        let lines: Vec<&str> = raw.lines().collect();
        let start = lines.len().saturating_sub(tail);
        lines[start..].join("\n") + "\n"
    } else if let Some(unit) = journal {
        let cmd = format!(
            "journalctl -u {} -n {tail} --no-pager 2>&1 || journalctl --user -u {} -n {tail} --no-pager 2>&1",
            shell_quote(unit),
            shell_quote(unit)
        );
        let out = guest_run(paths, &lease, &cmd, true, Duration::from_secs(15))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    } else if let Some(app_name) = app {
        let clean_app = validate_name(app_name)?;
        let cmd = format!(
            "tail -n {tail} {} 2>/dev/null || echo '(no log for {clean_app})'",
            shell_quote(&format!("/tmp/kanso-lab-logs/{clean_app}.log"))
        );
        let out = guest_run(paths, &lease, &cmd, false, Duration::from_secs(15))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        let cmd = format!(
            "for f in /tmp/kanso-lab-logs/*.log; do [ -f \"$f\" ] || continue; echo \"=== $(basename \"$f\") ===\"; tail -n {tail} \"$f\"; done; \
             echo '=== hyprctl configerrors ==='; hyprctl configerrors 2>/dev/null || true"
        );
        let out = guest_run(paths, &lease, &cmd, false, Duration::from_secs(15))?;
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    if json_out {
        print_json(&json!({
            "name": lease.name,
            "app": app,
            "journal": journal,
            "qemu": qemu_log,
            "log": text,
        }))
    } else {
        print!("{text}");
        Ok(())
    }
}

fn stop_qemu_process(lease: &VmLease) {
    let _ = qmp::quit(lease.qmp_port);
    if pid_alive(lease.pid) {
        thread::sleep(Duration::from_millis(200));
    }
    #[cfg(unix)]
    {
        if pid_alive(lease.pid) {
            let _ = Command::new("kill")
                .args(["-TERM", &lease.pid.to_string()])
                .status();
            thread::sleep(Duration::from_millis(300));
            if pid_alive(lease.pid) {
                let _ = Command::new("kill")
                    .args(["-KILL", &lease.pid.to_string()])
                    .status();
            }
        }
    }
    #[cfg(windows)]
    {
        if pid_alive(lease.pid) {
            let _ = Command::new("taskkill")
                .args(["/PID", &lease.pid.to_string(), "/T", "/F"])
                .status();
        }
    }
}

fn reset_vm(
    paths: &LabPaths,
    name: &str,
    wait_ready: bool,
    wait_desktop: bool,
    timeout: u64,
    json_out: bool,
) -> Result<()> {
    let mut lease = load_active_lease(paths, name)?;
    let rt = ensure_vm_ready(true)?;
    let (width, height) = lease
        .resolution
        .as_deref()
        .and_then(|r| validate_resolution(r).ok())
        .unwrap_or((1280, 800));

    stop_qemu_process(&lease);

    let inst_dir = paths.vm_instances_dir().join(&lease.name);
    let _ = fs::remove_file(inst_dir.join("sync-manifest.json"));
    let _ = fs::remove_file(&lease.overlay_disk);
    let _ = fs::remove_file(&lease.ovmf_vars);

    let qemu_img = rt.qemu_img_bin.to_string_lossy().into_owned();
    if lease.iso_path.is_some() {
        run_checked(
            &qemu_img,
            &[
                "create",
                "-f",
                "qcow2",
                &tool_path_arg(&lease.overlay_disk),
                "20G",
            ],
        )?;
        fs::copy(&rt.ovmf_vars, &lease.ovmf_vars)?;
    } else {
        let golden_disk = paths.vm_golden_disk();
        let golden_vars = paths.vm_golden_ovmf_vars();
        if !golden_disk.is_file() || !golden_vars.is_file() {
            bail!("golden VM image missing at {}", golden_disk.display());
        }
        run_checked(
            &qemu_img,
            &[
                "create",
                "-f",
                "qcow2",
                "-b",
                &tool_path_arg(&golden_disk),
                "-F",
                "qcow2",
                &tool_path_arg(&lease.overlay_disk),
            ],
        )?;
        fs::copy(&golden_vars, &lease.ovmf_vars)?;
    }

    let pid = spawn_vm_process(
        &rt,
        &inst_dir,
        &lease.overlay_disk,
        &lease.ovmf_vars,
        lease.ram_mb,
        lease.cpus,
        width,
        height,
        lease.ssh_port,
        lease.vnc_port,
        lease.qmp_port,
        lease.qga_port,
        lease.iso_path.as_deref(),
        lease.live_mode,
    )?;
    lease.pid = pid;
    lease.last_used_unix = now_unix();
    save_lease(paths, &lease)?;

    let ready_info = if wait_ready {
        Some(wait_vm_inner(
            paths,
            &lease,
            wait_desktop,
            None,
            None,
            timeout,
        )?)
    } else {
        None
    };

    if json_out {
        print_json(&json!({
            "name": lease.name,
            "reset": true,
            "pid": lease.pid,
            "ready": ready_info,
        }))
    } else {
        println!(
            "Reset VM `{}` onto a fresh CoW overlay (new PID {})",
            lease.name, lease.pid
        );
        Ok(())
    }
}

pub fn terminate_lease(paths: &LabPaths, lease: &VmLease) {
    stop_qemu_process(lease);
    let _ = fs::remove_file(paths.vm_leases_dir().join(format!("{}.json", lease.name)));
    let _ = fs::remove_dir_all(paths.vm_instances_dir().join(&lease.name));
}

fn release(paths: &LabPaths, name: Option<&str>, all: bool, json_out: bool) -> Result<()> {
    let leases = load_leases_fast(paths)?;
    let mut released = Vec::new();
    if all {
        for st in leases {
            terminate_lease(paths, &st.lease);
            released.push(st.lease.name);
        }
    } else if let Some(n) = name {
        let clean = validate_name(n)?;
        if let Some(st) = leases.into_iter().find(|s| s.lease.name == clean) {
            terminate_lease(paths, &st.lease);
            released.push(clean);
        } else {
            bail!("no VM lease named `{clean}`");
        }
    } else {
        bail!("specify a VM <name> or pass --all");
    }

    if json_out {
        print_json(&json!({ "released": released }))
    } else if released.is_empty() {
        println!("No active VM leases.");
        Ok(())
    } else {
        println!("Released VM(s): {}", released.join(", "));
        Ok(())
    }
}

fn list_vms(paths: &LabPaths, json_out: bool) -> Result<()> {
    let leases = load_leases(paths)?;
    let golden_ready = paths.vm_golden_disk().is_file() && paths.vm_golden_ovmf_vars().is_file();
    let golden_meta = load_golden_meta(paths);

    if json_out {
        return print_json(&VmListOutput {
            golden_ready,
            golden_disk: paths.vm_golden_disk().display().to_string(),
            golden_meta,
            leases,
        });
    }

    println!(
        "Golden base image: {} ({})",
        if golden_ready {
            "ready"
        } else {
            "not initialized"
        },
        paths.vm_golden_disk().display()
    );
    if let Some(ref meta) = golden_meta {
        println!(
            "  ISO={}  unattended={}  qga={}  autologin={}",
            meta.iso_name, meta.unattended, meta.qga_ready, meta.autologin_ready
        );
    }
    if leases.is_empty() {
        println!("No active VM leases.");
        return Ok(());
    }
    for st in leases {
        println!(
            "  {:<18} {:<8} QGA={:<5} RAM={:<4}M PID={:<7} QGA_PORT={:<5} QMP={:<5} VNC={}",
            st.lease.name,
            if st.running { "running" } else { "stopped" },
            if st.qga_ready { "ok" } else { "wait" },
            st.lease.ram_mb,
            st.lease.pid,
            st.lease.qga_port,
            st.lease.qmp_port,
            st.lease.vnc_port,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_hypervisor_backend_and_qemu_args() {
        let linux = select_vm_accel("linux", "x86_64", true, false).unwrap();
        assert_eq!(linux, VmAccel::Kvm);
        assert_eq!(
            qemu_accel_args(linux),
            &["-enable-kvm", "-machine", "q35,accel=kvm", "-cpu", "host"]
        );

        let win = select_vm_accel("windows", "x86_64", true, false).unwrap();
        assert_eq!(win, VmAccel::Whpx);
        assert_eq!(
            qemu_accel_args(win),
            &["-machine", "q35,accel=whpx", "-cpu", "max,l3-cache=off"]
        );

        let mac_intel = select_vm_accel("macos", "x86_64", true, false).unwrap();
        assert_eq!(mac_intel, VmAccel::Hvf);
        assert_eq!(
            qemu_accel_args(mac_intel),
            &["-machine", "q35,accel=hvf", "-cpu", "host"]
        );

        let arm_mac_err = select_vm_accel("macos", "aarch64", true, false)
            .unwrap_err()
            .to_string();
        assert!(arm_mac_err.contains("Apple Silicon"));
        assert!(arm_mac_err.contains("kanso-lab sandbox"));

        let arm_mac_tcg = select_vm_accel("macos", "aarch64", false, true).unwrap();
        assert_eq!(arm_mac_tcg, VmAccel::Tcg);
        assert_eq!(
            qemu_accel_args(arm_mac_tcg),
            &["-machine", "q35,accel=tcg", "-cpu", "max"]
        );

        let no_whpx = select_vm_accel("windows", "x86_64", false, false)
            .unwrap_err()
            .to_string();
        assert!(no_whpx.contains("WHPX"));
        assert_eq!(
            select_vm_accel("windows", "x86_64", false, true).unwrap(),
            VmAccel::Tcg
        );

        let no_kvm = select_vm_accel("linux", "x86_64", false, false)
            .unwrap_err()
            .to_string();
        assert!(no_kvm.contains("/dev/kvm"));
        assert_eq!(
            select_vm_accel("linux", "x86_64", false, true).unwrap(),
            VmAccel::Tcg
        );

        assert!(select_vm_accel("windows", "aarch64", true, false)
            .unwrap_err()
            .to_string()
            .contains("kanso-lab sandbox"));
        assert!(select_vm_accel("linux", "aarch64", true, false)
            .unwrap_err()
            .to_string()
            .contains("kanso-lab sandbox"));
    }

    #[test]
    fn formats_qemu_drive_paths_safely() {
        assert_eq!(
            format_qemu_drive_path(r"\\?\C:\Program Files\qemu\share\edk2-x86_64-code.fd", true),
            "C:/Program Files/qemu/share/edk2-x86_64-code.fd"
        );
        assert_eq!(
            format_qemu_drive_path(r"C:\vms\a,b\overlay.qcow2", true),
            "C:/vms/a,,b/overlay.qcow2"
        );
        assert_eq!(
            format_qemu_drive_path("/home/dev/a,b/overlay.qcow2", false),
            "/home/dev/a,,b/overlay.qcow2"
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\server\share\kanso.iso", true),
            r"\\server\share\kanso.iso"
        );
    }

    #[test]
    fn builds_portable_tar_sync_args() {
        let args = tar_sync_args(Path::new("/tmp/kanso-os"));
        assert_eq!(
            args,
            vec![
                "--exclude=.git",
                "--exclude=target",
                "-cf",
                "-",
                "-C",
                "/tmp/kanso-os",
                "."
            ]
        );
    }

    #[test]
    fn cdrom_attach_assigns_distinct_q35_ide_buses() {
        let primary = cdrom_attach_args("instiso", Path::new("/tmp/kanso.iso"), "ide.0", false);
        let cidata = cdrom_attach_args("cidata", Path::new("/tmp/cidata.iso"), "ide.1", true);
        assert_eq!(primary[3], "ide-cd,drive=instiso,bus=ide.0");
        assert_eq!(cidata[3], "ide-cd,drive=cidata,bus=ide.1");
        assert!(cidata[1].contains("format=raw"));
        assert!(!primary[1].contains("format=raw"));
    }

    #[test]
    fn formats_iso_download_progress_bar() {
        let bar = IsoProgressPrinter::format_bar(512 * 1024 * 1024, Some(1024 * 1024 * 1024), 4.0);
        assert!(bar.contains("50.0%"), "bar was: {bar}");
        assert!(
            bar.contains("[##############--------------]"),
            "bar was: {bar}"
        );
        assert!(bar.contains("/s"), "bar was: {bar}");

        let unknown = IsoProgressPrinter::format_bar(10 * 1024 * 1024, None, 2.0);
        assert!(unknown.contains("Downloading..."), "bar was: {unknown}");
    }

    #[test]
    fn golden_ready_ignores_empty_stub_without_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = LabPaths {
            config_dir: tmp.path().join("cfg"),
            cache_dir: tmp.path().join("cache"),
            bin_dir: tmp.path().join("bin"),
            skill_dir: tmp.path().join("skill"),
        };
        fs::create_dir_all(paths.vm_golden_dir()).unwrap();
        fs::write(paths.vm_golden_disk(), vec![0u8; 196_992]).unwrap();
        fs::write(paths.vm_golden_ovmf_vars(), vec![0u8; 1024]).unwrap();
        assert!(!golden_ready(&paths));

        fs::write(paths.vm_golden_meta(), "{}").unwrap();
        assert!(golden_ready(&paths));
    }

    #[test]
    fn cleanup_owned_iso_removes_iso_and_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_dir = tmp.path().join("iso");
        fs::create_dir_all(&iso_dir).unwrap();
        let iso = iso_dir.join("kanso-os-0.1.1-x86_64.iso");
        let sha = iso_dir.join("kanso-os-0.1.1-x86_64.iso.sha256");
        let sha_bytes = b"deadbeef  kanso-os-0.1.1-x86_64.iso\n";
        fs::write(&iso, vec![0u8; 4096]).unwrap();
        fs::write(&sha, sha_bytes).unwrap();

        let freed = cleanup_owned_iso(&iso);
        assert_eq!(freed, 4096 + sha_bytes.len() as u64);
        assert!(!iso.exists());
        assert!(!sha.exists());
        assert!(!iso_dir.exists());
    }
}
