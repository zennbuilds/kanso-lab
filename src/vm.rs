use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::cli::{MouseButton, VmCommand};
use crate::doctor::find_ovmf_pair;
use crate::grid::overlay_grid_png;
use crate::paths::{default_capture_path, resolve_repo_root, validate_name, LabPaths, VmLease};
use crate::util::{
    combo_to_wtype_args, command_exists, host_ram_mb, pick_free_port, pid_alive, print_json,
    recommended_max_vms, run_capture, run_checked, shell_quote,
};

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
        } => init_golden(paths, iso, *disk_gb, *ram_mb, *cpus, *gui, *force, json),
        VmCommand::Claim {
            name,
            ram_mb,
            cpus,
            iso,
            ssh_user,
            force,
        } => claim(
            paths,
            name,
            *ram_mb,
            *cpus,
            iso.as_deref(),
            ssh_user,
            *force,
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

fn ensure_kvm_ready() -> Result<(PathBuf, PathBuf)> {
    if !cfg!(target_os = "linux") {
        bail!(
            "KVM VMs require Linux with /dev/kvm. On {} use `kanso-lab sandbox` instead.",
            std::env::consts::OS
        );
    }
    if !Path::new("/dev/kvm").exists() {
        bail!("/dev/kvm not found. Enable virtualization in BIOS or load kvm_intel/kvm_amd.");
    }
    if !command_exists("qemu-system-x86_64") || !command_exists("qemu-img") {
        bail!("QEMU (`qemu-system-x86_64` and `qemu-img`) is required. Install qemu-full or qemu-desktop.");
    }
    find_ovmf_pair().context(
        "OVMF UEFI firmware not found (install `edk2-ovmf` on Arch or `ovmf` on Debian/Ubuntu/Fedora)",
    )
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
    json: bool,
) -> Result<()> {
    let (ovmf_code, ovmf_vars_src) = ensure_kvm_ready()?;
    let iso_abs =
        fs::canonicalize(iso).with_context(|| format!("ISO file not found: {}", iso.display()))?;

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

    run_checked(
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            &disk.display().to_string(),
            &format!("{disk_gb}G"),
        ],
    )?;
    fs::copy(&ovmf_vars_src, &vars)?;
    let _ = ensure_ssh_key(paths);

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port()?.max(5900);
    let vnc_display = vnc_port.saturating_sub(5900);

    if !json {
        println!("Booting official Kanso OS ISO to initialize golden base image...");
        println!("  ISO:  {}", iso_abs.display());
        println!("  Disk: {} ({disk_gb} GiB)", disk.display());
        if !gui {
            println!(
                "  VNC:  127.0.0.1:{vnc_port} (connect with any VNC viewer to finish install)"
            );
        }
        println!("  SSH:  127.0.0.1:{ssh_port}");
        println!("Complete installation and power off the VM to finalize the golden image.");
    }

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args([
        "-enable-kvm",
        "-machine",
        "q35,accel=kvm",
        "-cpu",
        "host",
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-boot",
        "order=dc,menu=on",
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            ovmf_code.display()
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", vars.display()),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            disk.display()
        ),
        "-cdrom",
        &iso_abs.display().to_string(),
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
        cmd.args(["-display", "sdl"]);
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
    json: bool,
) -> Result<()> {
    let (ovmf_code, ovmf_vars_src) = ensure_kvm_ready()?;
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
    let qmp_socket = inst_dir.join("qmp.sock");
    let iso_abs = match iso {
        Some(p) => Some(
            fs::canonicalize(p).with_context(|| format!("ISO file not found: {}", p.display()))?,
        ),
        None => None,
    };

    if iso_abs.is_some() {
        run_checked(
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                &overlay_disk.display().to_string(),
                "20G",
            ],
        )?;
        fs::copy(&ovmf_vars_src, &ovmf_vars)?;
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
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-b",
                &golden_disk.display().to_string(),
                "-F",
                "qcow2",
                &overlay_disk.display().to_string(),
            ],
        )?;
        fs::copy(&golden_vars, &ovmf_vars)?;
    }

    let ssh_port = pick_free_port()?;
    let vnc_port = pick_free_port()?.max(5900);
    let vnc_display = vnc_port.saturating_sub(5900);

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args([
        "-enable-kvm",
        "-machine",
        "q35,accel=kvm",
        "-cpu",
        "host",
        "-smp",
        &cpus.to_string(),
        "-m",
        &format!("{ram_mb}M"),
        "-drive",
        &format!(
            "if=pflash,format=raw,readonly=on,file={}",
            ovmf_code.display()
        ),
        "-drive",
        &format!("if=pflash,format=raw,file={}", ovmf_vars.display()),
        "-drive",
        &format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            overlay_disk.display()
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
        &format!("unix:{},server=on,wait=off", qmp_socket.display()),
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22"),
        "-device",
        "virtio-net-pci,netdev=net0",
    ]);

    if let Some(ref iso_p) = iso_abs {
        cmd.args(["-boot", "order=dc", "-cdrom", &iso_p.display().to_string()]);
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
        qmp_socket,
        overlay_disk,
        ovmf_vars,
        iso_path: iso_abs,
        created_unix,
    };

    lease_file.write_all((serde_json::to_string_pretty(&lease)? + "\n").as_bytes())?;

    if json {
        print_json(&lease)
    } else {
        println!(
            "VM `{}` claimed (PID {}, SSH 127.0.0.1:{}, VNC 127.0.0.1:{})",
            lease.name, lease.pid, lease.ssh_port, lease.vnc_port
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
    let mut args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        "UserKnownHostsFile=/dev/null".into(),
        "-o".into(),
        "ConnectTimeout=5".into(),
        "-p".into(),
        lease.ssh_port.to_string(),
    ];
    let key = paths.vm_ssh_key();
    if key.is_file() {
        args.push("-i".into());
        args.push(key.display().to_string());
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

fn sync_vm(paths: &LabPaths, name: &str, repo: Option<&Path>, json: bool) -> Result<()> {
    let lease = load_active_lease(paths, name)?;
    let repo_root = resolve_repo_root(repo)?;
    let dest = format!("{}@127.0.0.1:/tmp/kanso-os-sync/", lease.ssh_user);
    let mut ssh_cmd = format!(
        "ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -p {}",
        lease.ssh_port
    );
    let key = paths.vm_ssh_key();
    if key.is_file() {
        ssh_cmd.push_str(&format!(" -i {}", shell_quote(&key.display().to_string())));
    }

    if command_exists("rsync") {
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
        bail!("`rsync` is required for `kanso-lab vm sync`");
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
        #[cfg(unix)]
        {
            qmp_screendump_png(&lease.qmp_socket)?
        }
        #[cfg(not(unix))]
        {
            bail!(
                "grim failed inside VM `{}`: {}",
                lease.name,
                String::from_utf8_lossy(&out.stderr)
            );
        }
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

#[cfg(unix)]
fn qmp_send_command(socket: &Path, command_json: &str) -> Result<String> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("failed to connect to QMP socket {}", socket.display()))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?; // QMP greeting
    stream.write_all(b"{\"execute\":\"qmp_capabilities\"}\n")?;
    line.clear();
    reader.read_line(&mut line)?;
    stream.write_all(format!("{command_json}\n").as_bytes())?;
    line.clear();
    reader.read_line(&mut line)?;
    Ok(line)
}

#[cfg(unix)]
fn qmp_screendump_png(socket: &Path) -> Result<Vec<u8>> {
    let tmp_ppm = socket.with_extension("ppm");
    let cmd = serde_json::json!({
        "execute": "screendump",
        "arguments": { "filename": tmp_ppm.display().to_string() }
    })
    .to_string();
    let _ = qmp_send_command(socket, &cmd)?;
    let raw = fs::read(&tmp_ppm).context("QMP screendump did not produce a PPM file")?;
    let _ = fs::remove_file(&tmp_ppm);
    ppm_p6_to_png(&raw)
}

#[cfg(unix)]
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
    #[cfg(unix)]
    {
        if lease.qmp_socket.exists() {
            let _ = qmp_send_command(&lease.qmp_socket, "{\"execute\":\"quit\"}");
        }
        if pid_alive(lease.pid) {
            let _ = Command::new("kill")
                .args(["-TERM", &lease.pid.to_string()])
                .status();
            std::thread::sleep(std::time::Duration::from_millis(300));
            if pid_alive(lease.pid) {
                let _ = Command::new("kill")
                    .args(["-KILL", &lease.pid.to_string()])
                    .status();
            }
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
            "  {:<18} {:<8} PID={:<7} SSH=127.0.0.1:{:<5} VNC=127.0.0.1:{}",
            st.lease.name,
            if st.running { "running" } else { "stopped" },
            st.lease.pid,
            st.lease.ssh_port,
            st.lease.vnc_port,
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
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
}
