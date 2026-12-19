use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::cli::{MouseButton, VmCommand};
use crate::doctor::{detect_hypervisor, find_ovmf_pair, find_qemu_tool};
use crate::grid::overlay_grid_png;
use crate::paths::{default_capture_path, resolve_repo_root, validate_name, LabPaths, VmLease};
use crate::util::{
    combo_to_wtype_args, command_exists, host_ram_mb, pick_free_port, pick_free_port_at_least,
    pid_alive, print_json, recommended_max_vms, run_capture, run_checked, shell_quote,
};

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
                bail!("/dev/kvm not found. Enable virtualization in BIOS or load kvm_intel/kvm_amd (or pass --allow-tcg for slow software emulation).")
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

#[derive(Debug, Serialize)]
struct VmListOutput {
    golden_ready: bool,
    golden_disk: String,
    leases: Vec<VmLeaseStatus>,
}

#[derive(Debug, Serialize)]
pub struct VmLeaseStatus {
    pub lease: VmLease,
    pub running: bool,
}

pub fn run(paths: &LabPaths, action: &VmCommand, json: bool) -> Result<()> {
    match action {
        VmCommand::Init {
            iso,
            disk_gb,
            ram_mb,
            cpus,
            gui,
            force,
            allow_tcg,
        } => init_golden(
            paths, iso, *disk_gb, *ram_mb, *cpus, *gui, *force, *allow_tcg, json,
        ),
        VmCommand::Claim {
            name,
            ram_mb,
            cpus,
            iso,
            ssh_user,
            force,
            allow_tcg,
        } => claim(
            paths,
            name,
            *ram_mb,
            *cpus,
            iso.as_deref(),
            ssh_user,
            *force,
            *allow_tcg,
            json,
        ),
        VmCommand::Sync { name, repo } => sync_vm(paths, name, repo.as_deref(), json),
        VmCommand::Exec { name, cmd } => exec_vm(paths, name, cmd, json),
        VmCommand::State { name } => state_vm(paths, name, json),
        VmCommand::Screenshot { name, out, grid } => {
            screenshot_vm(paths, name, out.as_deref(), *grid, json)
        }
        VmCommand::Click {
            name,
            x,
            y,
            button,
            double,
        } => click_vm(paths, name, *x, *y, *button, *double, json),
        VmCommand::Key { name, combo } => key_vm(paths, name, combo, json),
        VmCommand::Type { name, text } => type_vm(paths, name, text, json),
        VmCommand::Release { name, all } => release(paths, name.as_deref(), *all, json),
        VmCommand::List => list_vms(paths, json),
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
        "Install `qemu-full` or `qemu-desktop`."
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

fn ensure_ssh_key(paths: &LabPaths) -> Result<PathBuf> {
    let key = paths.vm_ssh_key();
    if key.is_file() {
        return Ok(key);
    }
    fs::create_dir_all(paths.vm_dir())?;
    if command_exists("ssh-keygen") {
        run_checked(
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
        )?;
    }
    Ok(key)
}

#[allow(clippy::too_many_arguments)]
fn init_golden(
    paths: &LabPaths,
    iso: &Path,
    disk_gb: u32,
    ram_mb: u32,
    cpus: u32,
    gui: bool,
    force: bool,
    allow_tcg: bool,
    json: bool,
) -> Result<()> {
    let rt = ensure_vm_ready(allow_tcg)?;
    let iso_abs =
        fs::canonicalize(iso).with_context(|| format!("ISO file not found: {}", iso.display()))?;
    let iso_arg = tool_path_arg(&iso_abs);

    fs::create_dir_all(paths.vm_golden_dir())?;
    let disk = paths.vm_golden_disk();
    let vars = paths.vm_golden_ovmf_vars();

    if disk.exists() && !force {
        bail!(
            "golden image already exists at {} (pass --force to recreate it)",
            disk.display()
        );
    }
    let _ = fs::remove_file(&disk);
    let _ = fs::remove_file(&vars);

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
    let _ = ensure_ssh_key(paths);

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let vnc_display = vnc_port.saturating_sub(5900);

    if !json {
        if rt.accel == VmAccel::Tcg {
            println!("Warning: running with software TCG emulation (very slow). Consider `kanso-lab sandbox` for UI work.");
        }
        println!("Booting official Kanso OS ISO to initialize golden base image...");
        println!("  ISO:  {iso_arg}");
        println!("  Disk: {} ({disk_gb} GiB)", disk.display());
        if !gui {
            println!(
                "  VNC:  127.0.0.1:{vnc_port} (connect with any VNC viewer to finish install)"
            );
        }
        println!("  SSH:  127.0.0.1:{ssh_port}");
        println!("Complete installation and power off the VM to finalize the golden image.");
    }

    let mut cmd = Command::new(&rt.qemu_bin);
    cmd.args(qemu_accel_args(rt.accel));
    cmd.args([
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-boot",
        "order=dc,menu=on",
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            qemu_drive_path(&rt.ovmf_code)
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", qemu_drive_path(&vars)),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            qemu_drive_path(&disk)
        ),
        "-cdrom",
        &iso_arg,
        // Always use safe virtio-vga (never virtio-vga-gl + gtk,gl=on) to avoid Intel i915 hangs.
        "-device",
        "virtio-vga",
        "-vga",
        "none",
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);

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

    let status = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to launch qemu-system-x86_64")?;
    if !status.success() {
        bail!("QEMU exited with status {:?}", status.code());
    }

    if json {
        print_json(&serde_json::json!({
            "golden_disk": disk.display().to_string(),
            "ovmf_vars": vars.display().to_string(),
            "ready": true
        }))
    } else {
        println!("Golden VM base image finalized at {}", disk.display());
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
                out.push(VmLeaseStatus { lease, running });
            }
        }
    }
    out.sort_by(|a, b| a.lease.name.cmp(&b.lease.name));
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn claim(
    paths: &LabPaths,
    name: &str,
    ram_mb: u32,
    cpus: u32,
    iso: Option<&Path>,
    ssh_user: &str,
    force: bool,
    allow_tcg: bool,
    json: bool,
) -> Result<()> {
    let rt = ensure_vm_ready(allow_tcg)?;
    let clean = validate_name(name)?;

    fs::create_dir_all(paths.vm_leases_dir())?;
    fs::create_dir_all(paths.vm_instances_dir())?;

    // Check active leases and enforce host RAM concurrency cap.
    let existing = load_leases(paths)?;
    let mut active_count = 0usize;
    for st in &existing {
        if st.running {
            active_count += 1;
            if st.lease.name == clean {
                bail!(
                    "VM lease `{clean}` is already running (PID {})",
                    st.lease.pid
                );
            }
        } else {
            // Reclaim stale lease whose QEMU process already exited.
            let _ = fs::remove_file(
                paths
                    .vm_leases_dir()
                    .join(format!("{}.json", st.lease.name)),
            );
            let _ = fs::remove_dir_all(paths.vm_instances_dir().join(&st.lease.name));
        }
    }

    if !force {
        if let Some(total_ram) = host_ram_mb() {
            let max_vms = recommended_max_vms(total_ram, ram_mb);
            if active_count >= max_vms {
                bail!(
                    "concurrency guard: {active_count} VM(s) already active (host has {:.1} GiB RAM, limit {max_vms} @ {} MiB each). Release a VM or pass --force.",
                    total_ram as f64 / 1024.0,
                    ram_mb
                );
            }
        }
    }

    // Acquire atomic lease file before creating disk/process.
    let lease_path = paths.vm_leases_dir().join(format!("{clean}.json"));
    let mut lease_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lease_path)
        .with_context(|| format!("failed to acquire lease `{clean}` (already claimed?)"))?;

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
        if !golden_disk.is_file() || !golden_vars.is_file() {
            let _ = fs::remove_file(&lease_path);
            let _ = fs::remove_dir_all(&inst_dir);
            bail!(
                "golden VM image not initialized. Run `kanso-lab vm init --iso /path/to/kanso-os.iso` first (or pass --iso to boot a live ISO directly)."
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

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let vnc_display = vnc_port.saturating_sub(5900);
    let qmp_port = pick_free_port()?;

    let mut cmd = Command::new(&rt.qemu_bin);
    cmd.args(qemu_accel_args(rt.accel));
    cmd.args([
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            qemu_drive_path(&rt.ovmf_code)
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", qemu_drive_path(&ovmf_vars)),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            qemu_drive_path(&overlay_disk)
        ),
        "-device",
        "virtio-vga",
        "-vga",
        "none",
        "-display",
        "none",
        "-vnc",
        &format!("127.0.0.1:{vnc_display}"),
        "-qmp",
        &format!("tcp:127.0.0.1:{qmp_port},server=on,wait=off"),
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);

    if let Some(ref iso_p) = iso_abs {
        cmd.args(["-boot", "order=dc", "-cdrom", &tool_path_arg(iso_p)]);
    }

    let log_file = fs::File::create(inst_dir.join("qemu.log"))?;
    let log_err = log_file.try_clone()?;

    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("failed to spawn qemu-system-x86_64")?;

    let created_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let lease = VmLease {
        name: clean.clone(),
        pid: child.id(),
        ssh_port,
        vnc_port,
        ssh_user: ssh_user.to_string(),
        ram_mb,
        cpus,
        qmp_port,
        overlay_disk,
        ovmf_vars,
        iso_path: iso_abs,
        created_unix,
    };

    lease_file.write_all((serde_json::to_string_pretty(&lease)? + "\n").as_bytes())?;

    if json {
        print_json(&lease)
    } else {
        if rt.accel == VmAccel::Tcg {
            println!("Warning: running with software TCG emulation (very slow). Consider `kanso-lab sandbox` for UI work.");
        }
        println!(
            "VM `{}` claimed (PID {}, SSH 127.0.0.1:{}, VNC 127.0.0.1:{}, QMP 127.0.0.1:{})",
            lease.name, lease.pid, lease.ssh_port, lease.vnc_port, lease.qmp_port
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
    let lease: VmLease = serde_json::from_str(&raw)?;
    if !pid_alive(lease.pid) {
        bail!(
            "VM `{clean}` is no longer running (PID {} exited). Run `kanso-lab vm release {clean}`.",
            lease.pid
        );
    }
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
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"; "#
}

fn ssh_run(paths: &LabPaths, lease: &VmLease, remote_cmd: &str) -> Result<std::process::Output> {
    let mut args = ssh_base_args(paths, lease);
    args.push(format!("{}{}", vm_wayland_prefix(), remote_cmd));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_capture("ssh", &refs)
}

fn sync_via_tar_ssh(paths: &LabPaths, lease: &VmLease, repo_root: &Path) -> Result<()> {
    if !command_exists("tar") {
        bail!("`tar` is required for `kanso-lab vm sync`");
    }
    if !command_exists("ssh") {
        bail!("`ssh` is required for `kanso-lab vm sync`");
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

fn sync_vm(paths: &LabPaths, name: &str, repo: Option<&Path>, json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let repo_root = resolve_repo_root(repo)?;

    if cfg!(unix) && command_exists("rsync") {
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
    } else {
        sync_via_tar_ssh(paths, &lease, &repo_root)?;
    }

    let install_cmd = "sudo cp -a /tmp/kanso-os-sync/scripts/. /usr/lib/kanso/scripts/ && \
sudo cp -a /tmp/kanso-os-sync/themes/. /usr/share/kanso/themes/ && \
sudo cp -a /tmp/kanso-os-sync/settings/. /usr/share/kanso/settings/";
    let out = ssh_run(paths, &lease, install_cmd)?;
    if !out.status.success() {
        bail!(
            "failed to apply synced files inside VM: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    if json {
        print_json(&serde_json::json!({
            "name": lease.name,
            "synced_from": repo_root.display().to_string(),
            "ok": true
        }))
    } else {
        println!("Synced {} into VM `{}`", repo_root.display(), lease.name);
        Ok(())
    }
}

fn exec_vm(paths: &LabPaths, name: &str, cmd: &[String], json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let joined = cmd
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let out = ssh_run(paths, &lease, &joined)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(1);
    if json {
        print_json(&serde_json::json!({
            "exit_code": code,
            "stdout": stdout,
            "stderr": stderr,
        }))?;
        if !out.status.success() {
            bail!("VM exec exited with status {code}");
        }
        return Ok(());
    }
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    if !out.status.success() {
        bail!("VM exec exited with status {code}");
    }
    Ok(())
}

fn state_vm(paths: &LabPaths, name: &str, json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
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
print(json.dumps({
    "monitors": hjson("monitors") or [],
    "clients": hjson("clients") or [],
    "activewindow": hjson("activewindow") or {},
    "layers": hjson("layers") or {},
}))
PY"#;
    let out = ssh_run(paths, &lease, py)?;
    if !out.status.success() {
        bail!(
            "failed to query Hyprland state in VM `{}`: {}",
            lease.name,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    if json {
        return print_json(&val);
    }
    let monitors = val["monitors"].as_array().map(|a| a.len()).unwrap_or(0);
    let clients = val["clients"].as_array().cloned().unwrap_or_default();
    println!(
        "VM `{}`: {monitors} monitor(s), {} window(s)",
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

fn screenshot_vm(
    paths: &LabPaths,
    name: &str,
    out_path: Option<&Path>,
    grid: bool,
    json: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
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

    let out = ssh_run(paths, &lease, "grim -")?;
    let png_bytes = if out.status.success() && !out.stdout.is_empty() {
        out.stdout
    } else {
        qmp_screendump_png(paths, &lease).with_context(|| {
            format!(
                "grim failed inside VM `{}` ({})",
                lease.name,
                String::from_utf8_lossy(&out.stderr).trim()
            )
        })?
    };

    let final_bytes = if grid {
        overlay_grid_png(&png_bytes)?
    } else {
        png_bytes
    };
    fs::write(&dest, &final_bytes)?;

    if json {
        print_json(&serde_json::json!({
            "name": lease.name,
            "path": dest.display().to_string(),
            "bytes": final_bytes.len(),
            "grid": grid
        }))
    } else {
        println!("{}", dest.display());
        Ok(())
    }
}

fn read_qmp_reply(reader: &mut BufReader<TcpStream>, line: &mut String) -> Result<String> {
    for _ in 0..32 {
        line.clear();
        let n = reader.read_line(line)?;
        if n == 0 {
            bail!("QMP connection closed unexpectedly");
        }
        if !line.contains("\"event\"") {
            return Ok(line.clone());
        }
    }
    bail!("QMP returned too many asynchronous events without a command reply")
}

fn qmp_send_command(qmp_port: u16, command_json: &str) -> Result<String> {
    if qmp_port == 0 {
        bail!("invalid QMP port 0");
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, qmp_port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .with_context(|| format!("failed to connect to QMP at {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?; // QMP greeting
    stream.write_all(b"{\"execute\":\"qmp_capabilities\"}\n")?;
    let _ = read_qmp_reply(&mut reader, &mut line)?;
    stream.write_all(format!("{command_json}\n").as_bytes())?;
    read_qmp_reply(&mut reader, &mut line)
}

fn qmp_screendump_png(paths: &LabPaths, lease: &VmLease) -> Result<Vec<u8>> {
    let inst_dir = paths.vm_instances_dir().join(&lease.name);
    fs::create_dir_all(&inst_dir)?;
    let tmp_ppm = inst_dir.join("screendump.ppm");
    let cmd = serde_json::json!({
        "execute": "screendump",
        "arguments": { "filename": tool_path_arg(&tmp_ppm) }
    })
    .to_string();
    let reply = qmp_send_command(lease.qmp_port, &cmd)?;
    if reply.contains("\"error\"") {
        bail!("QMP screendump failed: {}", reply.trim());
    }
    let raw = fs::read(&tmp_ppm).context("QMP screendump did not produce a PPM file")?;
    let _ = fs::remove_file(&tmp_ppm);
    ppm_p6_to_png(&raw)
}

fn ppm_p6_to_png(ppm: &[u8]) -> Result<Vec<u8>> {
    // Parse binary PPM (P6 <width> <height> <maxval>\n<rgb bytes>)
    let mut pos = 0usize;
    let mut tokens: Vec<String> = Vec::new();
    while tokens.len() < 4 && pos < ppm.len() {
        while pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < ppm.len() && ppm[pos] == b'#' {
            while pos < ppm.len() && ppm[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < ppm.len() && !ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if start < pos {
            tokens.push(String::from_utf8_lossy(&ppm[start..pos]).to_string());
        }
    }
    if tokens.len() < 4 || tokens[0] != "P6" {
        bail!("unsupported QMP screendump format (expected P6 PPM)");
    }
    if pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let width: u32 = tokens[1].parse()?;
    let height: u32 = tokens[2].parse()?;
    let rgb = &ppm[pos..];
    let expected = (width as usize) * (height as usize) * 3;
    if rgb.len() < expected {
        bail!("truncated PPM screendump");
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&rgb[..expected])?;
    }
    Ok(out)
}

fn click_vm(
    paths: &LabPaths,
    name: &str,
    x: u32,
    y: u32,
    button: MouseButton,
    double: bool,
    json: bool,
) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let action = if double { "double-click" } else { "click" };
    // Prefer kanso-wl-pointer if installed in guest, otherwise hyprctl movecursor + wlrctl/ydotool.
    let remote = format!(
        "if command -v kanso-wl-pointer >/dev/null 2>&1; then \
           read -r W H < <(hyprctl -j monitors | python3 -c 'import json,sys; m=json.load(sys.stdin)[0]; print(m[\"width\"], m[\"height\"])'); \
           kanso-wl-pointer {action} {x} {y} \"$W\" \"$H\" {}; \
         else \
           hyprctl dispatch movecursor {x} {y}; \
         fi",
        button.as_str()
    );
    let out = ssh_run(paths, &lease, &remote)?;
    if !out.status.success() {
        bail!("VM click failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if json {
        print_json(
            &serde_json::json!({ "action": action, "x": x, "y": y, "button": button.as_str() }),
        )
    } else {
        println!("Sent {action} at ({x}, {y}) to VM `{}`", lease.name);
        Ok(())
    }
}

fn key_vm(paths: &LabPaths, name: &str, combo: &str, json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let wtype_args = combo_to_wtype_args(combo)?;
    let cmd = format!(
        "wtype {}",
        wtype_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let out = ssh_run(paths, &lease, &cmd)?;
    if !out.status.success() {
        bail!("VM key failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if json {
        print_json(&serde_json::json!({ "action": "key", "combo": combo }))
    } else {
        println!("Sent key `{combo}` to VM `{}`", lease.name);
        Ok(())
    }
}

fn type_vm(paths: &LabPaths, name: &str, text: &str, json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let cmd = format!("wtype -- {}", shell_quote(text));
    let out = ssh_run(paths, &lease, &cmd)?;
    if !out.status.success() {
        bail!("VM type failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if json {
        print_json(&serde_json::json!({ "action": "type", "length": text.len() }))
    } else {
        println!(
            "Typed {} character(s) into VM `{}`",
            text.chars().count(),
            lease.name
        );
        Ok(())
    }
}

pub fn terminate_lease(paths: &LabPaths, lease: &VmLease) {
    let _ = qmp_send_command(lease.qmp_port, "{\"execute\":\"quit\"}");
    if pid_alive(lease.pid) {
        std::thread::sleep(Duration::from_millis(200));
    }
    #[cfg(unix)]
    {
        if pid_alive(lease.pid) {
            let _ = Command::new("kill")
                .args(["-TERM", &lease.pid.to_string()])
                .status();
            std::thread::sleep(Duration::from_millis(300));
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
    let _ = fs::remove_file(paths.vm_leases_dir().join(format!("{}.json", lease.name)));
    let _ = fs::remove_dir_all(paths.vm_instances_dir().join(&lease.name));
}

fn release(paths: &LabPaths, name: Option<&str>, all: bool, json: bool) -> Result<()> {
    let leases = load_leases(paths)?;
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

    if json {
        print_json(&serde_json::json!({ "released": released }))
    } else if released.is_empty() {
        println!("No active VM leases.");
        Ok(())
    } else {
        println!("Released VM(s): {}", released.join(", "));
        Ok(())
    }
}

fn list_vms(paths: &LabPaths, json: bool) -> Result<()> {
    let leases = load_leases(paths)?;
    let golden_ready = paths.vm_golden_disk().is_file() && paths.vm_golden_ovmf_vars().is_file();

    if json {
        return print_json(&VmListOutput {
            golden_ready,
            golden_disk: paths.vm_golden_disk().display().to_string(),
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
    if leases.is_empty() {
        println!("No active VM leases.");
        return Ok(());
    }
    for st in leases {
        println!(
            "  {:<18} {:<8} PID={:<7} SSH=127.0.0.1:{:<5} VNC=127.0.0.1:{:<5} QMP=127.0.0.1:{}",
            st.lease.name,
            if st.running { "running" } else { "stopped" },
            st.lease.pid,
            st.lease.ssh_port,
            st.lease.vnc_port,
            st.lease.qmp_port,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_ppm_p6_to_valid_png() {
        let mut ppm = b"P6\n2 2\n255\n".to_vec();
        ppm.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        let png_bytes = ppm_p6_to_png(&ppm).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let reader = dec.read_info().unwrap();
        assert_eq!(reader.info().width, 2);
        assert_eq!(reader.info().height, 2);
    }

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
}
