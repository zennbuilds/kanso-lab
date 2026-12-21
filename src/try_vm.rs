use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::cidata::{
    detect_host_keyboard, keyboard_label, normalize_keyboard, write_try_live_cidata_iso,
    SUPPORTED_KEYBOARDS,
};
use crate::doctor::{detect_hypervisor, find_ovmf_pair, find_qemu_tool, find_remote_viewer};
use crate::paths::{default_bin_dir, validate_resolution};
use crate::try_gui::{self, GuiArgs};
use crate::uninstall::{detect_qemu_removal_plan, write_audit_log};
use crate::util::{
    command_exists, expand_tilde, format_bytes, format_ram_label, free_disk_bytes, host_ram_mb,
    pick_free_port, print_json, prompt_line, prompt_yes_no, run_checked, shell_quote,
};

pub const DEFAULT_RESOLUTION: &str = "1920x1080";
pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/zennbuilds/kanso-os/releases?per_page=10";
pub const PAGES_ORIGIN: &str = "https://kanso-os.pages.dev";
pub const PAGES_RELEASE_JS_URL: &str = "https://kanso-os.pages.dev/release.js";
pub const KANSO_DOWNLOAD_URL: &str = "https://kanso-os.pages.dev/#download";

/// Real Kanso OS Hyprland shortcuts shown in both the visual launcher and terminal summary.
pub const KANSO_SHORTCUTS: &[(&str, &str)] = &[
    ("Super", "Open app launcher"),
    ("Super + S", "Switch themes"),
    ("Super + Enter", "Open terminal"),
    ("Super + Q", "Close window"),
    ("Super + P", "All shortcuts"),
];

/// Display viewer backend for `kanso-try`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewerMode {
    /// Linux & Windows: SPICE + `remote-viewer` (live resize, clipboard, hover fullscreen top bar)
    /// with QEMU GTK fallback; macOS: QEMU Cocoa (native hover menu bar) with SDL fallback.
    #[default]
    Auto,
    /// Launch QEMU headless with SPICE and connect `remote-viewer` (`virt-viewer`).
    Spice,
    /// Launch QEMU with the native GTK window (`gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on`).
    Gtk,
    /// Launch QEMU with the SDL display.
    Sdl,
    /// Launch QEMU with the macOS Cocoa display.
    Cocoa,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolvedViewer {
    Spice,
    Gtk,
    Sdl,
    Cocoa,
}

#[derive(Debug, Parser)]
#[command(
    name = "kanso-try",
    version,
    about = "Try Kanso OS live in a temporary virtual machine — nothing on your PC is changed"
)]
pub struct TryCli {
    /// Emit machine-readable JSON output (for non-interactive subcommands)
    #[arg(long, global = true)]
    pub json: bool,

    /// Force the terminal menu instead of opening the visual launcher window
    #[arg(long, global = true)]
    pub cli: bool,

    #[command(subcommand)]
    pub command: Option<TryCommand>,
}

#[derive(Debug, Subcommand)]
pub enum TryCommand {
    /// Boot Kanso OS Live right away
    Start(StartArgs),
    /// Open the visual Try Kanso OS launcher window
    Gui(GuiArgs),
    /// Check QEMU, UEFI firmware, hardware acceleration, display viewer, and cached ISO
    Doctor,
    /// Cleanly remove kanso-try, cached ISO, PATH entry, and optionally tools it installed
    Uninstall(TryUninstallArgs),
}

#[derive(Debug, Args, Default)]
pub struct StartArgs {
    /// Path to a local Kanso OS ISO file
    #[arg(long, conflicts_with = "iso_url")]
    pub iso: Option<PathBuf>,
    /// Direct HTTPS URL to a Kanso OS ISO (downloads and verifies .sha256 if available)
    #[arg(long, conflicts_with = "iso")]
    pub iso_url: Option<String>,
    /// Keyboard layout inside Kanso OS Live (e.g. us, uk, de, fr; auto-detected if omitted)
    #[arg(long)]
    pub keyboard: Option<String>,
    /// RAM in MB for the live VM (auto-tuned from host RAM if omitted)
    #[arg(long)]
    pub ram_mb: Option<u32>,
    /// CPU core count for the live VM (auto-tuned from host CPUs if omitted)
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Initial screen resolution as WIDTHxHEIGHT (default: 1440x900)
    #[arg(long)]
    pub resolution: Option<String>,
    /// Start the VM window in fullscreen mode
    #[arg(long)]
    pub fullscreen: bool,
    /// Display viewer backend (auto selects the best top-bar viewer for your OS)
    #[arg(long, value_enum, default_value_t = ViewerMode::Auto)]
    pub viewer: ViewerMode,
    /// Show the launch plan and QEMU command without starting the VM
    #[arg(long)]
    pub dry_run: bool,
    /// Accept defaults without interactive prompts where possible
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Args, Default)]
pub struct TryUninstallArgs {
    /// Skip confirmation prompts (removes cached ISOs unless `--keep-iso` is set; keeps tools unless `--remove-deps` is set)
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Show what would be removed without deleting anything
    #[arg(long)]
    pub dry_run: bool,
    /// Keep downloaded Kanso OS ISO files
    #[arg(long, conflicts_with = "remove_iso")]
    pub keep_iso: bool,
    /// Also remove downloaded Kanso OS ISO files
    #[arg(long, conflicts_with = "keep_iso")]
    pub remove_iso: bool,
    /// Keep QEMU / virt-viewer even if kanso-try installed them
    #[arg(long, conflicts_with = "remove_deps")]
    pub keep_deps: bool,
    /// Also uninstall tools that kanso-try installed (QEMU / virt-viewer)
    #[arg(long, conflicts_with = "keep_deps")]
    pub remove_deps: bool,
    /// Save the uninstall audit log to this file path
    #[arg(long)]
    pub save_log: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TryPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub downloads_dir: PathBuf,
}

impl TryPaths {
    pub fn resolve() -> Result<Self> {
        let home = dirs::home_dir().context("could not determine user home directory")?;
        let config_base = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
        let cache_base = dirs::cache_dir().unwrap_or_else(|| home.join(".cache"));
        let downloads_dir = dirs::download_dir().unwrap_or_else(|| home.join("Downloads"));
        let bin_dir = default_bin_dir(&home, "kanso-try");

        Ok(Self {
            config_dir: config_base.join("kanso-try"),
            cache_dir: cache_base.join("kanso-try"),
            bin_dir,
            downloads_dir,
        })
    }

    pub fn iso_dir(&self) -> PathBuf {
        self.cache_dir.join("iso")
    }

    pub fn state_file(&self) -> PathBuf {
        self.config_dir.join("state.json")
    }

    pub fn installed_bin(&self) -> PathBuf {
        self.bin_dir.join(if cfg!(windows) {
            "kanso-try.exe"
        } else {
            "kanso-try"
        })
    }
}

/// Minimal persisted state: remembers the user's keyboard preference and tracks *only*
/// system packages that `kanso-try` itself installed so Uninstall can cleanly offer to remove them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TryState {
    #[serde(default)]
    pub installed_qemu: bool,
    #[serde(default)]
    pub installed_virt_viewer: bool,
    #[serde(default)]
    pub installed_packages: Vec<String>,
    #[serde(default)]
    pub keyboard: Option<String>,
}

impl TryState {
    pub fn load(paths: &TryPaths) -> Self {
        let Ok(raw) = fs::read_to_string(paths.state_file()) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, paths: &TryPaths) -> Result<()> {
        fs::create_dir_all(&paths.config_dir)?;
        let raw = serde_json::to_string_pretty(self)? + "\n";
        fs::write(paths.state_file(), raw)?;
        Ok(())
    }

    pub fn has_tracked_tools(&self) -> bool {
        self.installed_qemu || self.installed_virt_viewer || !self.installed_packages.is_empty()
    }
}

/// Snapshot of host tools taken right before `kanso-try` runs an installer so we only
/// record packages that `kanso-try` actually added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSnapshot {
    pub had_qemu: bool,
    pub had_ovmf: bool,
    pub had_virt_viewer: bool,
}

impl ToolSnapshot {
    pub fn capture() -> Self {
        Self {
            had_qemu: find_qemu_tool("qemu-system-x86_64").is_some(),
            had_ovmf: find_ovmf_pair().is_some(),
            had_virt_viewer: find_remote_viewer().is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiscoveredIso {
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    pub modified_unix: u64,
    pub source_label: String,
    pub has_sha256_sidecar: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IsoRelease {
    pub version: String,
    pub file_name: String,
    pub iso_url: String,
    pub sha256: Option<String>,
    pub sha256_url: Option<String>,
    pub size_label: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallPlan {
    pub label: String,
    pub display_command: String,
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuLaunchSpec {
    pub os: String,
    pub arch: String,
    pub kvm_available: bool,
    pub title: String,
    pub cpus: u32,
    pub ram_mb: u32,
    pub width: u32,
    pub height: u32,
    pub ovmf_code: PathBuf,
    pub ovmf_vars: PathBuf,
    pub iso_path: PathBuf,
    pub fullscreen: bool,
    pub viewer: ResolvedViewer,
    pub spice_port: Option<u16>,
    /// Temporary `CIDATA` ISO9660 image containing `kanso-try-live` + keyboard layout
    /// so Kanso OS boots straight into the Live desktop without showing the installer menu.
    pub cidata_iso_path: Option<PathBuf>,
    /// Loopback QMP TCP port for graceful shutdown from callers (e.g. GUI Stop / SPICE close).
    pub qmp_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryUninstallSummary {
    pub dry_run: bool,
    pub removed_isos: Vec<String>,
    pub kept_isos: Vec<String>,
    pub removed_paths: Vec<String>,
    pub path_cleaned: bool,
    pub deps_uninstall_attempted: bool,
    pub actions: Vec<String>,
    pub saved_log: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    pub phase: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostAccelStatus {
    pub backend: String,
    pub available: bool,
    pub message: Option<String>,
    pub fix_command: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryDoctorOutput {
    pub os: String,
    pub arch: String,
    pub qemu_installed: bool,
    pub ovmf_found: bool,
    pub virt_viewer_installed: bool,
    pub default_viewer: ResolvedViewer,
    pub accel: HostAccelStatus,
    pub host_ram_mb: Option<u64>,
    pub recommended_ram_mb: u32,
    pub host_cpus: usize,
    pub recommended_cpus: u32,
    pub keyboard: String,
    pub cached_isos: Vec<DiscoveredIso>,
    pub tracked_tools: TryState,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostKvmState {
    Available,
    Missing,
    PermissionDenied,
    NotApplicable,
}

struct TempSessionDir(PathBuf);

impl TempSessionDir {
    fn create() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("kanso-try-live-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create temporary directory {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn run(cli: &TryCli) -> Result<()> {
    let paths = TryPaths::resolve()?;
    match &cli.command {
        None => {
            if !cli.cli && !cli.json && try_gui::has_graphical_display() {
                try_gui::run(&paths, &GuiArgs::default())
            } else {
                run_interactive(&paths)
            }
        }
        Some(TryCommand::Start(args)) => run_start(&paths, args, cli.json),
        Some(TryCommand::Gui(args)) => try_gui::run(&paths, args),
        Some(TryCommand::Doctor) => run_doctor(&paths, cli.json),
        Some(TryCommand::Uninstall(args)) => run_uninstall(&paths, args, cli.json),
    }
}

pub fn recommended_try_ram_mb(host_ram_mb: Option<u64>) -> u32 {
    match host_ram_mb {
        Some(total) if total >= 32_768 => 6144,
        Some(total) if total >= 6_144 => 4096,
        Some(_) => 2048,
        None => 4096,
    }
}

pub fn recommended_try_cpus(available: usize) -> u32 {
    if available <= 2 {
        available.max(1) as u32
    } else {
        (available / 2).clamp(2, 4) as u32
    }
}

pub fn host_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

pub fn effective_keyboard(paths: &TryPaths, override_kb: Option<&str>) -> String {
    if let Some(kb) = override_kb {
        return normalize_keyboard(kb);
    }
    let state = TryState::load(paths);
    if let Some(saved) = state.keyboard {
        return normalize_keyboard(&saved);
    }
    detect_host_keyboard()
}

pub fn check_host_accel() -> HostAccelStatus {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    if os == "linux" {
        match check_kvm_state() {
            HostKvmState::Available => HostAccelStatus {
                backend: "kvm".to_string(),
                available: true,
                message: None,
                fix_command: None,
            },
            HostKvmState::PermissionDenied => HostAccelStatus {
                backend: "kvm".to_string(),
                available: false,
                message: Some(
                    "Hardware virtualization (/dev/kvm) exists, but your user needs permission. Run the command below and log back in for full speed."
                        .to_string(),
                ),
                fix_command: Some("sudo usermod -aG kvm \"$USER\"".to_string()),
            },
            HostKvmState::Missing | HostKvmState::NotApplicable => HostAccelStatus {
                backend: "tcg".to_string(),
                available: false,
                message: Some(
                    "Hardware virtualization (/dev/kvm) was not detected. Enable VT-x / AMD-V in BIOS/UEFI for smooth speed."
                        .to_string(),
                ),
                fix_command: None,
            },
        }
    } else if os == "windows" {
        let (_, hv_ok) = detect_hypervisor();
        if hv_ok {
            HostAccelStatus {
                backend: "whpx".to_string(),
                available: true,
                message: None,
                fix_command: None,
            }
        } else {
            HostAccelStatus {
                backend: "whpx".to_string(),
                available: false,
                message: Some(
                    "Windows Hypervisor Platform (WHPX) is not enabled yet. Run this command in an Administrator PowerShell and restart your PC."
                        .to_string(),
                ),
                fix_command: Some(
                    "Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All"
                        .to_string(),
                ),
            }
        }
    } else if os == "macos" && arch == "x86_64" {
        let (_, hv_ok) = detect_hypervisor();
        HostAccelStatus {
            backend: if hv_ok { "hvf" } else { "tcg" }.to_string(),
            available: hv_ok,
            message: if hv_ok {
                None
            } else {
                Some("macOS Hypervisor.framework (HVF) is unavailable.".to_string())
            },
            fix_command: None,
        }
    } else if os == "macos" && arch == "aarch64" {
        HostAccelStatus {
            backend: "tcg".to_string(),
            available: false,
            message: Some(
                "Apple Silicon Mac detected: Kanso OS is x86_64, so it runs under software emulation and feels slower than on Linux, Windows, or Intel Macs."
                    .to_string(),
            ),
            fix_command: None,
        }
    } else {
        HostAccelStatus {
            backend: "unknown".to_string(),
            available: false,
            message: None,
            fix_command: None,
        }
    }
}

fn check_kvm_state() -> HostKvmState {
    #[cfg(target_os = "linux")]
    {
        let kvm = Path::new("/dev/kvm");
        if !kvm.exists() {
            return HostKvmState::Missing;
        }
        match fs::OpenOptions::new().read(true).write(true).open(kvm) {
            Ok(_) => HostKvmState::Available,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                HostKvmState::PermissionDenied
            }
            Err(_) => HostKvmState::Missing,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        HostKvmState::NotApplicable
    }
}

pub fn build_accel_args(os: &str, arch: &str, kvm_available: bool) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let args = match (os, arch) {
        ("linux", _) if kvm_available => {
            vec!["-enable-kvm", "-machine", "q35,accel=kvm", "-cpu", "host"]
        }
        ("linux", _) => {
            warnings.push(
                "Hardware virtualization (/dev/kvm) is unavailable; running in software emulation mode (slower). Enable virtualization (VT-x / AMD-V) in BIOS/UEFI or check kvm group permissions."
                    .to_string(),
            );
            vec!["-machine", "q35,accel=tcg", "-cpu", "max"]
        }
        ("windows", _) => vec!["-machine", "q35,accel=whpx", "-cpu", "max,l3-cache=off"],
        ("macos", "x86_64") => vec!["-machine", "q35,accel=hvf", "-cpu", "host"],
        ("macos", "aarch64") => {
            warnings.push(
                "Apple Silicon Mac detected: Kanso OS is an x86_64 desktop, so it will run under software emulation (TCG) and feel noticeably slower than on Linux, Windows, or Intel Macs."
                    .to_string(),
            );
            vec!["-machine", "q35,accel=tcg", "-cpu", "max"]
        }
        _ => {
            warnings.push(format!(
                "No hardware acceleration preset for {os}/{arch}; using QEMU default CPU emulation."
            ));
            vec!["-machine", "q35", "-cpu", "max"]
        }
    };

    (args.into_iter().map(String::from).collect(), warnings)
}

fn qemu_opt_path(path: &Path) -> String {
    let raw = path.display().to_string();
    let clean = if cfg!(windows) {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            raw
        }
        .replace('\\', "/")
    } else {
        raw
    };
    clean.replace(',', ",,")
}

fn plain_tool_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if cfg!(windows) {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw
}

/// Parse the output of `qemu-system-x86_64 -spice help`.
/// Note: QEMU exits with status `1` even when SPICE IS supported and it prints the
/// options list, so callers must inspect output rather than checking exit code.
pub fn parse_qemu_spice_help(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    combined.contains("spice options:") || combined.contains("port=<")
}

/// Check whether the host `qemu-system-x86_64` binary has SPICE support compiled in.
pub fn qemu_has_spice() -> bool {
    let Some(qemu_bin) = find_qemu_tool("qemu-system-x86_64") else {
        return false;
    };
    let Ok(out) = Command::new(qemu_bin).args(["-spice", "help"]).output() else {
        return false;
    };
    parse_qemu_spice_help(
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}

/// Check whether `qemu-system-x86_64 -display help` advertises a display backend (e.g. `gtk`, `cocoa`, `sdl`).
pub fn qemu_supports_display(backend: &str) -> bool {
    let Some(qemu_bin) = find_qemu_tool("qemu-system-x86_64") else {
        return false;
    };
    let Ok(out) = Command::new(qemu_bin).args(["-display", "help"]).output() else {
        return false;
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .any(|line| line.trim().eq_ignore_ascii_case(backend))
}

/// Choose the best display viewer with a visual top bar for each platform.
pub fn resolve_viewer_mode(
    os: &str,
    requested: ViewerMode,
    remote_viewer_available: bool,
    spice_supported: bool,
    gtk_supported: bool,
    cocoa_supported: bool,
) -> Result<ResolvedViewer> {
    match requested {
        ViewerMode::Spice => {
            if !remote_viewer_available {
                bail!(
                    "`remote-viewer` (from `virt-viewer`) is required for `--viewer spice`. Install `virt-viewer` or omit `--viewer` to use the built-in display."
                );
            }
            if !spice_supported {
                bail!("this QEMU build does not include SPICE support; use `--viewer gtk` or `--viewer sdl`.");
            }
            Ok(ResolvedViewer::Spice)
        }
        ViewerMode::Gtk => Ok(ResolvedViewer::Gtk),
        ViewerMode::Sdl => Ok(ResolvedViewer::Sdl),
        ViewerMode::Cocoa => Ok(ResolvedViewer::Cocoa),
        ViewerMode::Auto => match os {
            "linux" | "windows" => {
                if remote_viewer_available && spice_supported {
                    Ok(ResolvedViewer::Spice)
                } else if gtk_supported {
                    Ok(ResolvedViewer::Gtk)
                } else {
                    Ok(ResolvedViewer::Sdl)
                }
            }
            "macos" => {
                if cocoa_supported {
                    Ok(ResolvedViewer::Cocoa)
                } else {
                    Ok(ResolvedViewer::Sdl)
                }
            }
            _ => Ok(ResolvedViewer::Sdl),
        },
    }
}

pub fn resolve_host_viewer(requested: ViewerMode) -> Result<ResolvedViewer> {
    resolve_viewer_mode(
        std::env::consts::OS,
        requested,
        find_remote_viewer().is_some(),
        qemu_has_spice(),
        qemu_supports_display("gtk"),
        qemu_supports_display("cocoa"),
    )
}

/// Build smooth, desktop-ready QEMU arguments for Kanso OS Live:
/// - Seamless absolute pointer + USB HID keyboard
/// - Intel i915-safe rendering (`virtio-vga` with `gl=off`, NEVER `virtio-vga-gl` or `gtk,gl=on`)
/// - Visual top bar on every platform (SPICE hover bar on Linux, GTK `Machine`/`View` bar on Windows/Linux fallback, Cocoa menu bar on macOS)
/// - `CIDATA` `kanso-try-live` CD-ROM for zero-prompt auto-boot into the Live desktop
/// - Memory ballooning, audio, and NAT networking
pub fn build_qemu_args(spec: &QemuLaunchSpec) -> (Vec<String>, Vec<String>) {
    let (accel_args, warnings) = build_accel_args(&spec.os, &spec.arch, spec.kvm_available);
    let mut args = Vec::with_capacity(64);

    args.push("-name".to_string());
    args.push(spec.title.clone());
    args.extend(accel_args);

    args.push("-smp".to_string());
    args.push(spec.cpus.to_string());
    args.push("-m".to_string());
    args.push(format!("{}M", spec.ram_mb));

    // Allow the guest to return unused RAM pages back to the host.
    args.push("-device".to_string());
    args.push("virtio-balloon".to_string());

    // UEFI firmware (read-only code + temporary per-session writable vars copy).
    args.push("-drive".to_string());
    args.push(format!(
        "if=pflash,format=raw,readonly=on,file={}",
        qemu_opt_path(&spec.ovmf_code)
    ));
    args.push("-drive".to_string());
    args.push(format!(
        "if=pflash,format=raw,file={}",
        qemu_opt_path(&spec.ovmf_vars)
    ));

    // Boot straight from the Kanso OS Live ISO (no virtual hard disk needed).
    args.push("-boot".to_string());
    args.push("order=d".to_string());
    args.push("-cdrom".to_string());
    args.push(plain_tool_path(&spec.iso_path));

    // Attach temporary CIDATA marker so Kanso OS skips the installer menu and applies keyboard layout.
    if let Some(ref cidata) = spec.cidata_iso_path {
        args.push("-drive".to_string());
        args.push(format!(
            "file={},if=none,id=cidata,media=cdrom,format=raw,readonly=on",
            qemu_opt_path(cidata)
        ));
        args.push("-device".to_string());
        args.push("ide-cd,drive=cidata".to_string());
    }

    // Seamless absolute pointer + USB HID keyboard.
    args.extend([
        "-device".to_string(),
        "usb-ehci".to_string(),
        "-device".to_string(),
        "usb-tablet".to_string(),
        "-device".to_string(),
        "usb-kbd".to_string(),
    ]);

    // Crisp native aspect ratio with Intel i915-safe rendering (never virtio-vga-gl or gl=on).
    args.extend([
        "-device".to_string(),
        format!(
            "virtio-vga,edid=on,xres={},yres={}",
            spec.width, spec.height
        ),
        "-vga".to_string(),
        "none".to_string(),
    ]);

    match spec.viewer {
        ResolvedViewer::Spice => {
            let port = spec.spice_port.unwrap_or(5930);
            args.extend([
                "-spice".to_string(),
                format!(
                    "port={port},addr=127.0.0.1,disable-ticketing=on,image-compression=off,seamless-migration=off"
                ),
                "-device".to_string(),
                "virtio-serial-pci".to_string(),
                "-chardev".to_string(),
                "spicevmc,id=vdagent,name=vdagent".to_string(),
                "-device".to_string(),
                "virtserialport,chardev=vdagent,name=com.redhat.spice.0".to_string(),
                "-display".to_string(),
                "none".to_string(),
            ]);
        }
        ResolvedViewer::Gtk => {
            // show-menubar=on ensures the visual Machine/View bar (Fullscreen, Quit) is always accessible.
            // grab-on-hover=on captures Super/VM hotkeys automatically while cursor is inside the window.
            let display_arg = if spec.fullscreen {
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on,full-screen=on"
            } else {
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on"
            };
            args.extend(["-display".to_string(), display_arg.to_string()]);
        }
        ResolvedViewer::Cocoa => {
            args.extend(["-display".to_string(), "cocoa".to_string()]);
            if spec.fullscreen {
                args.push("-full-screen".to_string());
            }
        }
        ResolvedViewer::Sdl => {
            args.extend(["-display".to_string(), "sdl".to_string()]);
            if spec.fullscreen {
                args.push("-full-screen".to_string());
            }
        }
    }

    // Audio support.
    args.extend([
        "-device".to_string(),
        "ich9-intel-hda".to_string(),
        "-device".to_string(),
        "hda-duplex".to_string(),
    ]);

    // Zero-config NAT internet access inside Kanso OS Live.
    args.extend([
        "-netdev".to_string(),
        "user,id=net0".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=net0".to_string(),
    ]);

    if let Some(qmp_port) = spec.qmp_port {
        args.extend([
            "-qmp".to_string(),
            format!("tcp:127.0.0.1:{qmp_port},server=on,wait=off"),
        ]);
    }

    (args, warnings)
}

pub fn discover_isos_in_dirs(dirs_with_labels: &[(PathBuf, &'static str)]) -> Vec<DiscoveredIso> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut found = Vec::new();

    for (dir, label) in dirs_with_labels {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let file_name = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };
            let lower = file_name.to_ascii_lowercase();
            if !lower.starts_with("kanso-os-") || !lower.ends_with(".iso") {
                continue;
            }
            let dedup_key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen.insert(dedup_key) {
                continue;
            }
            let meta = fs::metadata(&path).ok();
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_unix = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let sidecar = sidecar_sha256_path(&path);
            found.push(DiscoveredIso {
                path,
                file_name,
                size_bytes,
                modified_unix,
                source_label: (*label).to_string(),
                has_sha256_sidecar: sidecar.is_file(),
            });
        }
    }

    found.sort_by(|a, b| {
        b.modified_unix
            .cmp(&a.modified_unix)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });
    found
}

pub fn discover_isos(paths: &TryPaths) -> Vec<DiscoveredIso> {
    let mut dirs = vec![(paths.iso_dir(), "kanso-try cache")];
    if let Some(cache_base) = paths.cache_dir.parent() {
        dirs.push((
            cache_base.join("kanso-lab").join("vm").join("iso"),
            "kanso-lab cache",
        ));
    }
    dirs.push((paths.downloads_dir.clone(), "Downloads"));
    discover_isos_in_dirs(&dirs)
}

/// Total reclaimable size (cached ISO + binary + config/cache files) shown on the Uninstall button.
pub fn reclaimable_bytes(paths: &TryPaths) -> u64 {
    let mut total = 0u64;
    for iso in discover_isos_in_dirs(&[(paths.iso_dir(), "kanso-try cache")]) {
        total = total.saturating_add(iso.size_bytes);
    }
    if let Ok(meta) = fs::metadata(paths.installed_bin()) {
        total = total.saturating_add(meta.len());
    }
    total
}

fn sidecar_sha256_path(iso_path: &Path) -> PathBuf {
    let mut os = iso_path.as_os_str().to_os_string();
    os.push(".sha256");
    PathBuf::from(os)
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn parse_sha256_text(text: &str, expected_filename: Option<&str>) -> Option<String> {
    let mut fallback: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        if !is_valid_sha256_hex(hash) {
            continue;
        }
        let lower_hash = hash.to_ascii_lowercase();
        let file_token = parts.next().map(|f| f.trim_start_matches('*'));
        if let (Some(expected), Some(actual)) = (expected_filename, file_token) {
            let actual_name = actual.rsplit(['/', '\\']).next().unwrap_or(actual);
            if actual_name.eq_ignore_ascii_case(expected) {
                return Some(lower_hash);
            }
        }
        if fallback.is_none() {
            fallback = Some(lower_hash);
        }
    }

    fallback
}

pub fn iso_filename_from_url(url: &str) -> Result<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let segment = without_query.rsplit('/').next().unwrap_or("").trim();
    if segment.is_empty()
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains("..")
        || !segment.to_ascii_lowercase().ends_with(".iso")
    {
        bail!("invalid ISO filename derived from URL: {url}");
    }
    Ok(segment.to_string())
}

pub fn parse_github_releases_json(json_text: &str) -> Option<IsoRelease> {
    let value: serde_json::Value = serde_json::from_str(json_text).ok()?;
    let releases = value.as_array()?;

    for release in releases {
        if release
            .get("draft")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let tag = release
            .get("tag_name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("latest");
        let assets = match release.get("assets").and_then(serde_json::Value::as_array) {
            Some(a) => a,
            None => continue,
        };

        let mut iso_asset: Option<(&str, &str, Option<u64>)> = None;
        for asset in assets {
            let Some(name) = asset.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(url) = asset
                .get("browser_download_url")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".iso") && url.starts_with("https://") {
                let size = asset.get("size").and_then(serde_json::Value::as_u64);
                let is_x86 = lower.contains("x86_64") || lower.contains("amd64");
                if iso_asset.is_none() || is_x86 {
                    iso_asset = Some((name, url, size));
                    if is_x86 {
                        break;
                    }
                }
            }
        }

        if let Some((iso_name, iso_url, size_bytes)) = iso_asset {
            let expected_sha_name = format!("{iso_name}.sha256");
            let sha256_url = assets.iter().find_map(|asset| {
                let name = asset.get("name").and_then(serde_json::Value::as_str)?;
                let url = asset
                    .get("browser_download_url")
                    .and_then(serde_json::Value::as_str)?;
                if name.eq_ignore_ascii_case(&expected_sha_name) && url.starts_with("https://") {
                    Some(url.to_string())
                } else {
                    None
                }
            });

            return Some(IsoRelease {
                version: tag.trim_start_matches('v').to_string(),
                file_name: iso_name.to_string(),
                iso_url: iso_url.to_string(),
                sha256: None,
                sha256_url,
                size_label: size_bytes.map(format_bytes),
                source: "GitHub Releases".to_string(),
            });
        }
    }

    None
}

fn extract_js_string_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("{key}:");
    let mut start_idx = 0usize;
    while let Some(rel) = text[start_idx..].find(&needle) {
        let abs = start_idx + rel;
        let prev_char = text[..abs].chars().next_back();
        if prev_char.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            start_idx = abs + needle.len();
            continue;
        }
        let rest = text[abs + needle.len()..].trim_start();
        if let Some(after_new_url) = rest.strip_prefix("new URL(") {
            let inner = after_new_url.trim_start();
            return parse_quoted_string(inner);
        }
        return parse_quoted_string(rest);
    }
    None
}

fn parse_quoted_string(input: &str) -> Option<String> {
    let mut chars = input.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    for ch in chars {
        if ch == quote {
            return Some(out);
        }
        out.push(ch);
    }
    None
}

pub fn parse_pages_release_js(js_text: &str, base_origin: &str) -> Option<IsoRelease> {
    let raw_url = extract_js_string_field(js_text, "url")?;
    let iso_url = if raw_url.starts_with("https://") {
        raw_url
    } else if raw_url.starts_with('/') {
        format!("{}{}", base_origin.trim_end_matches('/'), raw_url)
    } else {
        return None;
    };
    let file_name = iso_filename_from_url(&iso_url).ok()?;
    let sha256 = extract_js_string_field(js_text, "sha256")
        .filter(|s| is_valid_sha256_hex(s))
        .map(|s| s.to_ascii_lowercase());
    let version = extract_js_string_field(js_text, "version").unwrap_or_else(|| "latest".into());
    let size_label = extract_js_string_field(js_text, "size");

    Some(IsoRelease {
        version,
        file_name,
        iso_url,
        sha256,
        sha256_url: None,
        size_label,
        source: "kanso-os.pages.dev".to_string(),
    })
}

fn fetch_text_url(url: &str) -> Result<String> {
    if command_exists("curl") {
        return run_checked("curl", &["-fsSL", "--max-time", "20", url]);
    }
    #[cfg(target_os = "windows")]
    {
        if command_exists("powershell") {
            let out = Command::new("powershell")
                .env("KANSO_FETCH_URL", url)
                .args([
                    "-NoProfile",
                    "-Command",
                    "(Invoke-WebRequest -Uri $env:KANSO_FETCH_URL -UseBasicParsing -TimeoutSec 20).Content",
                ])
                .output()
                .context("failed to run PowerShell Invoke-WebRequest")?;
            if !out.status.success() {
                bail!(
                    "failed to fetch {url}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            return Ok(String::from_utf8_lossy(&out.stdout).to_string());
        }
    }
    bail!("neither `curl` nor PowerShell is available to fetch {url}");
}

pub fn resolve_latest_iso_release() -> Result<IsoRelease> {
    if let Ok(gh_json) = fetch_text_url(GITHUB_RELEASES_API) {
        if let Some(release) = parse_github_releases_json(&gh_json) {
            return Ok(release);
        }
    }
    let release_js = fetch_text_url(PAGES_RELEASE_JS_URL).context(
        "could not reach the official Kanso OS release metadata (check your internet connection)",
    )?;
    parse_pages_release_js(&release_js, PAGES_ORIGIN)
        .context("could not find an official Kanso OS ISO URL in release metadata")
}

/// Turn raw `curl` download failures (especially HTTP 503/404 during rollouts or offline errors)
/// into plain-English messages suitable for non-technical users.
pub fn format_curl_download_error(exit_code: Option<i32>, stderr: &str) -> String {
    let trimmed = stderr.trim();
    for code in [503u16, 502, 504] {
        let needle = format!("error: {code}");
        if trimmed.contains(&needle) {
            return format!(
                "The Kanso OS download server is temporarily unavailable (HTTP {code}). A new release may still be rolling out — please try again later."
            );
        }
    }
    if trimmed.contains("error: 404") {
        return "The Kanso OS download file was not found on the server (HTTP 404). A new release may still be rolling out — please try again later.".to_string();
    }
    if matches!(exit_code, Some(6) | Some(7)) {
        return "Could not reach the Kanso OS download server. Please check your internet connection and try again later.".to_string();
    }
    if exit_code == Some(22) && trimmed.is_empty() {
        return "The Kanso OS download server returned an error. A new release may still be rolling out — please try again later.".to_string();
    }
    if trimmed.is_empty() {
        format!(
            "Download failed (curl exit {:?}). Please try again later.",
            exit_code
        )
    } else {
        format!("Download failed: {trimmed}")
    }
}

fn download_file_with_progress(url: &str, dest: &Path) -> Result<()> {
    if command_exists("curl") {
        let dest_str = dest.display().to_string();
        let status = Command::new("curl")
            .args(["-fL", "--progress-bar", "-C", "-", "-o", &dest_str, url])
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("failed to spawn curl")?;
        if status.success() {
            return Ok(());
        }
        if status.code() == Some(33) {
            let _ = fs::remove_file(dest);
            let retry = Command::new("curl")
                .args(["-fL", "--progress-bar", "-o", &dest_str, url])
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("failed to retry curl download")?;
            if retry.success() {
                return Ok(());
            }
            bail!("{}", format_curl_download_error(retry.code(), ""));
        }
        bail!("{}", format_curl_download_error(status.code(), ""));
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("powershell") {
            let status = Command::new("powershell")
                .env("KANSO_DL_URL", url)
                .env("KANSO_DL_DEST", dest)
                .args([
                    "-NoProfile",
                    "-Command",
                    "Invoke-WebRequest -Uri $env:KANSO_DL_URL -OutFile $env:KANSO_DL_DEST -UseBasicParsing",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("failed to run PowerShell Invoke-WebRequest")?;
            if status.success() {
                return Ok(());
            }
            bail!("download failed (PowerShell exit {:?})", status.code());
        }
    }

    bail!("no download tool found (install `curl` to download Kanso OS ISOs automatically)");
}

fn compute_sha256(path: &Path) -> Result<String> {
    let path_str = path.display().to_string();

    if command_exists("sha256sum") {
        let out = run_checked("sha256sum", &[&path_str])?;
        if let Some(hash) = parse_sha256_text(&out, None) {
            return Ok(hash);
        }
        bail!("unexpected output from sha256sum");
    }

    if command_exists("shasum") {
        let out = run_checked("shasum", &["-a", "256", &path_str])?;
        if let Some(hash) = parse_sha256_text(&out, None) {
            return Ok(hash);
        }
        bail!("unexpected output from shasum");
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("powershell") {
            let out = Command::new("powershell")
                .env("KANSO_HASH_FILE", path)
                .args([
                    "-NoProfile",
                    "-Command",
                    "(Get-FileHash -Algorithm SHA256 -LiteralPath $env:KANSO_HASH_FILE).Hash.ToLower()",
                ])
                .output()
                .context("failed to run PowerShell Get-FileHash")?;
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(hash) = parse_sha256_text(&text, None) {
                    return Ok(hash);
                }
            }
        }
    }

    bail!("no SHA-256 verification tool found (`sha256sum`, `shasum`, or PowerShell)");
}

fn replace_file(from: &Path, to: &Path) -> Result<()> {
    if cfg!(windows) && to.exists() {
        let _ = fs::remove_file(to);
    }
    fs::rename(from, to)
        .with_context(|| format!("failed to move {} to {}", from.display(), to.display()))
}

fn fetch_content_length(url: &str) -> Option<u64> {
    if !command_exists("curl") {
        return None;
    }
    let out = Command::new("curl")
        .args(["-fsSLI", "--max-time", "10", url])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut length = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(n) = v.trim().parse::<u64>() {
                    length = Some(n);
                }
            }
        }
    }
    length
}

fn check_free_space_for_download(dir: &Path, expected_bytes: Option<u64>) -> Result<()> {
    let needed = expected_bytes
        .map(|b| b.saturating_add(256 * 1024 * 1024))
        .unwrap_or(2 * 1024 * 1024 * 1024);
    if let Some(avail) = free_disk_bytes(dir) {
        if avail < needed {
            bail!(
                "not enough free disk space in {} (available {}, need at least {})",
                dir.display(),
                format_bytes(avail),
                format_bytes(needed)
            );
        }
    }
    Ok(())
}

/// Download (or reuse a verified cached copy of) a Kanso OS ISO release, reporting progress
/// updates to `on_progress`.
pub fn download_iso_release_with_progress<F>(
    paths: &TryPaths,
    release: &IsoRelease,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(DownloadProgress),
{
    if !release.iso_url.starts_with("https://") {
        bail!(
            "refusing to download ISO over non-HTTPS URL: {}",
            release.iso_url
        );
    }
    fs::create_dir_all(paths.iso_dir())?;
    let final_path = paths.iso_dir().join(&release.file_name);

    on_progress(DownloadProgress {
        phase: "checking".into(),
        bytes_done: 0,
        bytes_total: None,
        message: format!("Checking Kanso OS {}...", release.version),
    });

    let expected_sha = match (&release.sha256, &release.sha256_url) {
        (Some(hash), _) => Some(hash.clone()),
        (None, Some(sha_url)) => fetch_text_url(sha_url)
            .ok()
            .and_then(|txt| parse_sha256_text(&txt, Some(&release.file_name))),
        (None, None) => None,
    };

    if final_path.is_file() {
        let size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        if let Some(ref expected) = expected_sha {
            on_progress(DownloadProgress {
                phase: "verifying".into(),
                bytes_done: size,
                bytes_total: Some(size),
                message: "Verifying cached Kanso OS image...".into(),
            });
            let actual = compute_sha256(&final_path)?;
            if actual == *expected {
                let _ = fs::write(
                    sidecar_sha256_path(&final_path),
                    format!("{actual}  {}\n", release.file_name),
                );
                on_progress(DownloadProgress {
                    phase: "done".into(),
                    bytes_done: size,
                    bytes_total: Some(size),
                    message: "Cached image verified.".into(),
                });
                return Ok(final_path);
            }
            let _ = fs::remove_file(&final_path);
        } else {
            on_progress(DownloadProgress {
                phase: "done".into(),
                bytes_done: size,
                bytes_total: Some(size),
                message: "Using cached Kanso OS image.".into(),
            });
            return Ok(final_path);
        }
    }

    let bytes_total = fetch_content_length(&release.iso_url);
    check_free_space_for_download(&paths.iso_dir(), bytes_total)?;
    let part_path = paths.iso_dir().join(format!("{}.part", release.file_name));

    if !command_exists("curl") {
        on_progress(DownloadProgress {
            phase: "downloading".into(),
            bytes_done: 0,
            bytes_total,
            message: format!("Downloading Kanso OS {}...", release.version),
        });
        download_file_with_progress(&release.iso_url, &part_path)?;
    } else {
        let dest_str = part_path.display().to_string();
        let url = release.iso_url.clone();
        let mut child = Command::new("curl")
            .args(["-fsSL", "-C", "-", "-o", &dest_str, &url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn curl")?;

        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            let done = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
            on_progress(DownloadProgress {
                phase: "downloading".into(),
                bytes_done: done,
                bytes_total,
                message: format!("Downloading Kanso OS {}...", release.version),
            });
            std::thread::sleep(Duration::from_millis(250));
        };

        if !status.success() {
            if status.code() == Some(33) {
                let _ = fs::remove_file(&part_path);
                let mut retry = Command::new("curl")
                    .args(["-fsSL", "-o", &dest_str, &url])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .context("failed to retry curl download")?;
                let retry_status = loop {
                    if let Some(st) = retry.try_wait()? {
                        break st;
                    }
                    let done = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                    on_progress(DownloadProgress {
                        phase: "downloading".into(),
                        bytes_done: done,
                        bytes_total,
                        message: format!("Downloading Kanso OS {}...", release.version),
                    });
                    std::thread::sleep(Duration::from_millis(250));
                };
                if !retry_status.success() {
                    let mut err = String::new();
                    if let Some(mut se) = retry.stderr.take() {
                        let _ = se.read_to_string(&mut err);
                    }
                    bail!("{}", format_curl_download_error(retry_status.code(), &err));
                }
            } else {
                let mut err = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = se.read_to_string(&mut err);
                }
                bail!("{}", format_curl_download_error(status.code(), &err));
            }
        }
    }

    let final_size = fs::metadata(&part_path).map(|m| m.len()).ok();
    if let Some(ref expected) = expected_sha {
        on_progress(DownloadProgress {
            phase: "verifying".into(),
            bytes_done: final_size.unwrap_or(0),
            bytes_total: final_size.or(bytes_total),
            message: "Verifying download integrity...".into(),
        });
        let actual = compute_sha256(&part_path)?;
        if actual != *expected {
            let _ = fs::remove_file(&part_path);
            bail!(
                "SHA-256 checksum mismatch for {} (expected {expected}, got {actual})",
                release.file_name
            );
        }
        replace_file(&part_path, &final_path)?;
        let _ = fs::write(
            sidecar_sha256_path(&final_path),
            format!("{actual}  {}\n", release.file_name),
        );
        on_progress(DownloadProgress {
            phase: "done".into(),
            bytes_done: final_size.unwrap_or(0),
            bytes_total: final_size.or(bytes_total),
            message: format!("Verified {}", &actual[..12]),
        });
    } else {
        replace_file(&part_path, &final_path)?;
        on_progress(DownloadProgress {
            phase: "done".into(),
            bytes_done: final_size.unwrap_or(0),
            bytes_total: final_size.or(bytes_total),
            message: format!("Downloaded {}", release.file_name),
        });
    }

    Ok(final_path)
}

fn download_iso_release(paths: &TryPaths, release: &IsoRelease) -> Result<PathBuf> {
    if !release.iso_url.starts_with("https://") {
        bail!(
            "refusing to download ISO over non-HTTPS URL: {}",
            release.iso_url
        );
    }
    fs::create_dir_all(paths.iso_dir())?;
    let final_path = paths.iso_dir().join(&release.file_name);

    let expected_sha = match (&release.sha256, &release.sha256_url) {
        (Some(hash), _) => Some(hash.clone()),
        (None, Some(sha_url)) => fetch_text_url(sha_url)
            .ok()
            .and_then(|txt| parse_sha256_text(&txt, Some(&release.file_name))),
        (None, None) => None,
    };

    if final_path.is_file() {
        if let Some(ref expected) = expected_sha {
            println!("Found cached {}, verifying checksum...", release.file_name);
            let actual = compute_sha256(&final_path)?;
            if actual == *expected {
                println!("  [ok] SHA-256 verified ({})", &actual[..12]);
                let _ = fs::write(
                    sidecar_sha256_path(&final_path),
                    format!("{actual}  {}\n", release.file_name),
                );
                return Ok(final_path);
            }
            println!("  [warn] Cached ISO checksum did not match; re-downloading fresh copy.");
            let _ = fs::remove_file(&final_path);
        } else {
            return Ok(final_path);
        }
    }

    let size_suffix = release
        .size_label
        .as_deref()
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    println!(
        "Downloading Kanso OS {}{size_suffix} from {}...",
        release.version, release.source
    );

    let bytes_total = fetch_content_length(&release.iso_url);
    check_free_space_for_download(&paths.iso_dir(), bytes_total)?;
    let part_path = paths.iso_dir().join(format!("{}.part", release.file_name));
    download_file_with_progress(&release.iso_url, &part_path)?;

    if let Some(ref expected) = expected_sha {
        println!("Verifying SHA-256 checksum...");
        let actual = compute_sha256(&part_path)?;
        if actual != *expected {
            let _ = fs::remove_file(&part_path);
            bail!(
                "SHA-256 checksum mismatch for {} (expected {expected}, got {actual}). The corrupted file was deleted.",
                release.file_name
            );
        }
        println!("  [ok] SHA-256 verified ({})", &actual[..12]);
        replace_file(&part_path, &final_path)?;
        let _ = fs::write(
            sidecar_sha256_path(&final_path),
            format!("{actual}  {}\n", release.file_name),
        );
    } else {
        replace_file(&part_path, &final_path)?;
    }

    Ok(final_path)
}

fn download_from_direct_url(paths: &TryPaths, url: &str) -> Result<PathBuf> {
    if !url.starts_with("https://") {
        bail!("only https:// ISO URLs are supported (got {url})");
    }
    let file_name = iso_filename_from_url(url)?;
    let release = IsoRelease {
        version: "custom".to_string(),
        file_name,
        iso_url: url.to_string(),
        sha256: None,
        sha256_url: Some(format!("{url}.sha256")),
        size_label: None,
        source: "direct URL".to_string(),
    };
    download_iso_release(paths, &release)
}

/// Detect a targeted 1-click install plan for the exact tools missing on this host:
/// - Linux: QEMU + OVMF and/or `virt-viewer` (SPICE hover fullscreen bar + live resize + clipboard)
/// - Windows: QEMU (`SoftwareFreedomConservancy.QEMU`) and/or `RedHat.VirtViewer` via `winget`
/// - macOS: QEMU via Homebrew (uses native macOS Cocoa hover menu bar in fullscreen)
pub fn detect_missing_tools_install_plan(
    missing_qemu_or_ovmf: bool,
    missing_virt_viewer: bool,
) -> Option<InstallPlan> {
    if !missing_qemu_or_ovmf && !missing_virt_viewer {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        if command_exists("pacman") {
            let mut pkgs = Vec::new();
            if missing_qemu_or_ovmf {
                pkgs.extend(["qemu-desktop", "edk2-ovmf"]);
            }
            if missing_virt_viewer {
                pkgs.push("virt-viewer");
            }
            let display_command = format!("sudo pacman -S --needed --noconfirm {}", pkgs.join(" "));
            let mut args = vec![
                "pacman".into(),
                "-S".into(),
                "--needed".into(),
                "--noconfirm".into(),
            ];
            args.extend(pkgs.into_iter().map(String::from));
            return Some(InstallPlan {
                label: "Arch Linux (pacman)".to_string(),
                display_command,
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("apt-get") {
            let mut pkgs = Vec::new();
            if missing_qemu_or_ovmf {
                pkgs.extend(["qemu-system-x86", "qemu-utils", "ovmf"]);
            }
            if missing_virt_viewer {
                pkgs.push("virt-viewer");
            }
            let cmd = format!(
                "sudo apt-get update && sudo apt-get install -y {}",
                pkgs.join(" ")
            );
            return Some(InstallPlan {
                label: "Debian / Ubuntu (apt)".to_string(),
                display_command: cmd.clone(),
                program: "sh".to_string(),
                args: vec!["-c".to_string(), cmd],
            });
        }
        if command_exists("dnf") {
            let mut pkgs = Vec::new();
            if missing_qemu_or_ovmf {
                pkgs.extend(["qemu-system-x86", "qemu-ui-gtk", "qemu-ui-sdl", "edk2-ovmf"]);
            }
            if missing_virt_viewer {
                pkgs.push("virt-viewer");
            }
            let display_command = format!("sudo dnf install -y {}", pkgs.join(" "));
            let mut args = vec!["dnf".into(), "install".into(), "-y".into()];
            args.extend(pkgs.into_iter().map(String::from));
            return Some(InstallPlan {
                label: "Fedora (dnf)".to_string(),
                display_command,
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("zypper") {
            let mut pkgs = Vec::new();
            if missing_qemu_or_ovmf {
                pkgs.extend(["qemu-x86", "qemu-ovmf-x86_64"]);
            }
            if missing_virt_viewer {
                pkgs.push("virt-viewer");
            }
            let display_command = format!("sudo zypper install -y {}", pkgs.join(" "));
            let mut args = vec!["zypper".into(), "install".into(), "-y".into()];
            args.extend(pkgs.into_iter().map(String::from));
            return Some(InstallPlan {
                label: "openSUSE (zypper)".to_string(),
                display_command,
                program: "sudo".to_string(),
                args,
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = missing_virt_viewer;
        if missing_qemu_or_ovmf && command_exists("brew") {
            return Some(InstallPlan {
                label: "macOS (Homebrew)".to_string(),
                display_command: "brew install qemu".to_string(),
                program: "brew".to_string(),
                args: vec!["install".into(), "qemu".into()],
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            let qemu_cmd = "winget install --id SoftwareFreedomConservancy.QEMU --exact --accept-source-agreements --accept-package-agreements";
            let vv_cmd = "winget install --id RedHat.VirtViewer --exact --accept-source-agreements --accept-package-agreements";
            return match (missing_qemu_or_ovmf, missing_virt_viewer) {
                (true, true) => {
                    let combined = format!("{qemu_cmd} && {vv_cmd}");
                    Some(InstallPlan {
                        label: "Windows (winget)".to_string(),
                        display_command: combined.clone(),
                        program: "cmd".to_string(),
                        args: vec!["/C".into(), combined],
                    })
                }
                (true, false) => Some(InstallPlan {
                    label: "Windows (winget)".to_string(),
                    display_command: qemu_cmd.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "install".into(),
                        "--id".into(),
                        "SoftwareFreedomConservancy.QEMU".into(),
                        "--exact".into(),
                        "--accept-source-agreements".into(),
                        "--accept-package-agreements".into(),
                    ],
                }),
                (false, true) => Some(InstallPlan {
                    label: "Windows (winget)".to_string(),
                    display_command: vv_cmd.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "install".into(),
                        "--id".into(),
                        "RedHat.VirtViewer".into(),
                        "--exact".into(),
                        "--accept-source-agreements".into(),
                        "--accept-package-agreements".into(),
                    ],
                }),
                (false, false) => None,
            };
        }
    }

    None
}

/// Detect the full 1-click install plan for QEMU (+ `virt-viewer` on Linux & Windows).
pub fn detect_qemu_install_plan() -> Option<InstallPlan> {
    detect_missing_tools_install_plan(true, cfg!(any(target_os = "linux", target_os = "windows")))
}

/// Record ONLY the tools that `kanso-try` actually added during setup (never marking pre-existing tools).
pub fn record_installed_tools(paths: &TryPaths, before: ToolSnapshot) -> Result<TryState> {
    let after = ToolSnapshot::capture();
    let mut state = TryState::load(paths);

    let added_qemu = !before.had_qemu && after.had_qemu;
    let added_ovmf = !before.had_ovmf && after.had_ovmf;
    let added_vv = !before.had_virt_viewer && after.had_virt_viewer;

    if added_qemu || added_ovmf {
        state.installed_qemu = true;
    }
    if added_vv {
        state.installed_virt_viewer = true;
    }

    #[cfg(target_os = "linux")]
    {
        let mut pkgs: Vec<String> = state.installed_packages.clone();
        let mut push_unique = |name: &str| {
            if !pkgs.iter().any(|p| p == name) {
                pkgs.push(name.to_string());
            }
        };
        if command_exists("pacman") {
            if added_qemu {
                push_unique("qemu-desktop");
            }
            if added_ovmf {
                push_unique("edk2-ovmf");
            }
            if added_vv {
                push_unique("virt-viewer");
            }
        } else if command_exists("apt-get") {
            if added_qemu {
                push_unique("qemu-system-x86");
                push_unique("qemu-utils");
            }
            if added_ovmf {
                push_unique("ovmf");
            }
            if added_vv {
                push_unique("virt-viewer");
            }
        } else if command_exists("dnf") {
            if added_qemu {
                push_unique("qemu-system-x86");
                push_unique("qemu-ui-gtk");
                push_unique("qemu-ui-sdl");
            }
            if added_ovmf {
                push_unique("edk2-ovmf");
            }
            if added_vv {
                push_unique("virt-viewer");
            }
        } else if command_exists("zypper") {
            if added_qemu {
                push_unique("qemu-x86");
            }
            if added_ovmf {
                push_unique("qemu-ovmf-x86_64");
            }
            if added_vv {
                push_unique("virt-viewer");
            }
        }
        state.installed_packages = pkgs;
    }

    state.save(paths)?;
    Ok(state)
}

/// Build an uninstall plan strictly for the tools that `kanso-try` itself installed.
/// Returns `None` if the user already had QEMU installed before using `kanso-try`.
pub fn detect_tracked_tool_removal_plan(state: &TryState) -> Option<InstallPlan> {
    if !state.has_tracked_tools() {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        let mut pkgs = state.installed_packages.clone();
        if pkgs.is_empty() {
            if command_exists("pacman") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-desktop".into(), "edk2-ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("apt-get") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-system-x86".into(), "ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("dnf") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-system-x86".into(), "edk2-ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("zypper") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-x86".into(), "qemu-ovmf-x86_64".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            }
        }
        if pkgs.is_empty() {
            return None;
        }
        let label = if state.installed_qemu && state.installed_virt_viewer {
            "QEMU + virt-viewer"
        } else if state.installed_virt_viewer {
            "virt-viewer"
        } else {
            "QEMU"
        };
        if command_exists("pacman") {
            let mut args = vec![
                "pacman".to_string(),
                "-Rns".to_string(),
                "--noconfirm".to_string(),
            ];
            args.extend(pkgs.iter().cloned());
            let display = format!("sudo pacman -Rns {}", pkgs.join(" "));
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: display,
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("apt-get") {
            let mut args = vec![
                "apt-get".to_string(),
                "remove".to_string(),
                "-y".to_string(),
            ];
            args.extend(pkgs.iter().cloned());
            let display = format!("sudo apt-get remove -y {}", pkgs.join(" "));
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: display,
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("dnf") {
            let mut args = vec!["dnf".to_string(), "remove".to_string(), "-y".to_string()];
            args.extend(pkgs.iter().cloned());
            let display = format!("sudo dnf remove -y {}", pkgs.join(" "));
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: display,
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("zypper") {
            let mut args = vec!["zypper".to_string(), "remove".to_string(), "-y".to_string()];
            args.extend(pkgs.iter().cloned());
            let display = format!("sudo zypper remove -y {}", pkgs.join(" "));
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: display,
                program: "sudo".to_string(),
                args,
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if state.installed_qemu && command_exists("brew") {
            return Some(InstallPlan {
                label: "QEMU".to_string(),
                display_command: "brew uninstall qemu".to_string(),
                program: "brew".to_string(),
                args: vec!["uninstall".into(), "qemu".into()],
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            let qemu_rm = "winget uninstall --id SoftwareFreedomConservancy.QEMU --exact";
            let vv_rm = "winget uninstall --id RedHat.VirtViewer --exact";
            return match (state.installed_qemu, state.installed_virt_viewer) {
                (true, true) => {
                    let combined = format!("{vv_rm} & {qemu_rm}");
                    Some(InstallPlan {
                        label: "QEMU + Virt-Viewer".to_string(),
                        display_command: combined.clone(),
                        program: "cmd".to_string(),
                        args: vec!["/C".into(), combined],
                    })
                }
                (false, true) => Some(InstallPlan {
                    label: "Virt-Viewer".to_string(),
                    display_command: vv_rm.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "uninstall".into(),
                        "--id".into(),
                        "RedHat.VirtViewer".into(),
                        "--exact".into(),
                    ],
                }),
                (true, false) => Some(InstallPlan {
                    label: "QEMU".to_string(),
                    display_command: qemu_rm.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "uninstall".into(),
                        "--id".into(),
                        "SoftwareFreedomConservancy.QEMU".into(),
                        "--exact".into(),
                    ],
                }),
                (false, false) => None,
            };
        }
    }

    None
}

/// Build a GUI-safe privilege-escalated command (`pkexec` on Linux when available) from an `InstallPlan`.
pub fn gui_install_command(plan: &InstallPlan) -> (String, Vec<String>) {
    if cfg!(target_os = "linux") && plan.program == "sudo" && command_exists("pkexec") {
        let mut args = plan.args.clone();
        if !args.is_empty() {
            return ("pkexec".to_string(), args);
        }
        args.push(plan.program.clone());
        return ("pkexec".to_string(), args);
    }
    if cfg!(target_os = "linux") && plan.program == "sh" && command_exists("pkexec") {
        if let Some(cmd) = plan.args.get(1) {
            let un_sudo = cmd.replace("sudo ", "");
            return (
                "pkexec".to_string(),
                vec!["sh".to_string(), "-c".to_string(), un_sudo],
            );
        }
    }
    (plan.program.clone(), plan.args.clone())
}

pub fn ensure_vm_dependencies(paths: &TryPaths, interactive: bool) -> Result<(PathBuf, PathBuf)> {
    let missing_qemu = find_qemu_tool("qemu-system-x86_64").is_none();
    let ovmf = find_ovmf_pair();
    let wants_virt_viewer = cfg!(any(target_os = "linux", target_os = "windows"));
    let missing_vv = wants_virt_viewer && find_remote_viewer().is_none();

    if !missing_qemu {
        if let Some(pair) = ovmf {
            // If QEMU + OVMF are ready but Virt-Viewer is missing on Linux/Windows (and QEMU has SPICE),
            // offer a quick 1-click install so fullscreen has a hover top bar & zero aspect stretching.
            if interactive && missing_vv && qemu_has_spice() {
                if let Some(plan) = detect_missing_tools_install_plan(false, true) {
                    println!();
                    println!("Recommended display viewer (`virt-viewer`) is not installed yet.");
                    println!("It adds a hover fullscreen top bar (Exit Fullscreen / Close), live window resizing, and clipboard sharing.");
                    println!("  {}", plan.display_command);
                    if prompt_yes_no("Install virt-viewer now?", true)? {
                        let before = ToolSnapshot::capture();
                        let status = Command::new(&plan.program)
                            .args(&plan.args)
                            .stdin(Stdio::inherit())
                            .stdout(Stdio::inherit())
                            .stderr(Stdio::inherit())
                            .status();
                        if status.is_ok_and(|s| s.success()) {
                            let _ = record_installed_tools(paths, before);
                            println!("  [ok] virt-viewer installed.");
                        } else {
                            println!("  [warn] Could not install virt-viewer; continuing with built-in window.");
                        }
                    }
                }
            }
            return Ok(pair);
        }
    }

    let mut missing_items = Vec::new();
    if missing_qemu {
        missing_items.push("QEMU");
    }
    if ovmf.is_none() {
        missing_items.push("UEFI firmware (OVMF)");
    }
    if missing_vv {
        missing_items.push("Virt-Viewer (fullscreen top bar & live resize)");
    }

    println!();
    println!("Required tools missing: {}", missing_items.join(", "));
    if let Some(plan) = detect_missing_tools_install_plan(true, missing_vv) {
        println!("Install command ({}):", plan.label);
        println!("  {}", plan.display_command);
        if interactive && prompt_yes_no("Install these tools now?", true)? {
            let before = ToolSnapshot::capture();
            let status = Command::new(&plan.program)
                .args(&plan.args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .with_context(|| format!("failed to run `{}`", plan.display_command))?;
            if !status.success() {
                bail!("install command exited with status {:?}", status.code());
            }
            let _ = record_installed_tools(paths, before);
            if find_qemu_tool("qemu-system-x86_64").is_some() {
                if let Some(pair) = find_ovmf_pair() {
                    println!("  [ok] Required tools are ready.");
                    return Ok(pair);
                }
            }
            bail!(
                "install finished, but QEMU or UEFI firmware was not detected yet. Restart your terminal and run `kanso-try` again."
            );
        }
        bail!(
            "please install the required tools with:\n  {}\nthen run `kanso-try` again.",
            plan.display_command
        );
    }

    if cfg!(target_os = "windows") {
        bail!("please install QEMU (`winget install --id SoftwareFreedomConservancy.QEMU --exact`), then run `kanso-try` again.");
    }
    bail!(
        "please install QEMU (with GTK or SDL display support) and OVMF/edk2 UEFI firmware, then run `kanso-try` again."
    );
}

fn print_host_notices() {
    let accel = check_host_accel();
    if !accel.available {
        if let Some(msg) = accel.message {
            println!();
            println!("Note: {msg}");
            if let Some(cmd) = accel.fix_command {
                println!("  {cmd}");
            }
        }
    }
}

fn resolve_iso_interactive(paths: &TryPaths) -> Result<PathBuf> {
    let found = discover_isos(paths);
    if let Some(existing) = found.first() {
        println!(
            "Using cached Kanso OS image: {} ({})",
            existing.file_name,
            format_bytes(existing.size_bytes)
        );
        return Ok(existing.path.clone());
    }

    let release = resolve_latest_iso_release()?;
    download_iso_release(paths, &release)
}

fn prompt_keyboard_choice(current: &str) -> Result<String> {
    println!();
    println!("Choose keyboard layout:");
    for (idx, (code, label)) in SUPPORTED_KEYBOARDS.iter().enumerate() {
        let marker = if *code == current { " (current)" } else { "" };
        println!("  [{:>2}] {:<10} {}{}", idx + 1, code, label, marker);
    }
    let raw = prompt_line(&format!("Layout number or code [{}]: ", current))?;
    if raw.is_empty() {
        return Ok(current.to_string());
    }
    if let Ok(num) = raw.parse::<usize>() {
        if num >= 1 && num <= SUPPORTED_KEYBOARDS.len() {
            return Ok(SUPPORTED_KEYBOARDS[num - 1].0.to_string());
        }
    }
    Ok(normalize_keyboard(&raw))
}

pub fn run_interactive(paths: &TryPaths) -> Result<()> {
    println!("Try Kanso OS");
    println!("Boot Kanso OS Live in a temporary window — nothing on your PC is changed.");

    let (ovmf_code, ovmf_vars_src) = ensure_vm_dependencies(paths, true)?;
    print_host_notices();

    let mut keyboard = effective_keyboard(paths, None);
    let cached = discover_isos(paths);
    let ram_mb = recommended_try_ram_mb(host_ram_mb());
    let cpus = recommended_try_cpus(host_cpus());

    println!();
    if let Some(iso) = cached.first() {
        println!(
            "  Image:     {} ({}, ready)",
            iso.file_name,
            format_bytes(iso.size_bytes)
        );
    } else {
        println!("  Image:     Will download latest Kanso OS Live ISO automatically");
    }
    println!("  Keyboard:  {} ({})", keyboard_label(&keyboard), keyboard);
    println!(
        "  Memory:    {} RAM · {} CPUs",
        format_ram_label(ram_mb),
        cpus
    );
    println!();
    println!("Press Enter to start Kanso OS, [K] to change keyboard, or [U] to uninstall.");

    loop {
        let input = prompt_line("Action [Enter = Try Kanso OS / K / U]: ")?;
        if input.eq_ignore_ascii_case("k") {
            keyboard = prompt_keyboard_choice(&keyboard)?;
            let mut state = TryState::load(paths);
            state.keyboard = Some(keyboard.clone());
            let _ = state.save(paths);
            println!(
                "  Keyboard set to {} ({}).",
                keyboard_label(&keyboard),
                keyboard
            );
            continue;
        }
        if input.eq_ignore_ascii_case("u") {
            return run_uninstall(paths, &TryUninstallArgs::default(), false);
        }
        if input.is_empty()
            || input.eq_ignore_ascii_case("y")
            || input.eq_ignore_ascii_case("start")
        {
            break;
        }
        println!("Press Enter to start, K for keyboard, or U to uninstall.");
    }

    loop {
        let iso = resolve_iso_interactive(paths)?;
        launch_live(
            &ovmf_code,
            &ovmf_vars_src,
            &iso,
            &keyboard,
            ram_mb,
            cpus,
            DEFAULT_RESOLUTION,
            false,
            ViewerMode::Auto,
            false,
        )?;

        let bytes = reclaimable_bytes(paths);
        println!();
        println!("Thanks for trying Kanso OS!");
        println!("  Download & install guide: {KANSO_DOWNLOAD_URL}");
        println!();
        println!("  [1] Try again (launches immediately from cache)");
        if bytes > 0 {
            println!("  [2] Uninstall & free {}", format_bytes(bytes));
        } else {
            println!("  [2] Uninstall kanso-try");
        }
        println!("  [3] Exit");
        let next = prompt_line("Choice [3]: ")?;
        match next.as_str() {
            "1" => continue,
            "2" => return run_uninstall(paths, &TryUninstallArgs::default(), false),
            _ => return Ok(()),
        }
    }
}

fn run_start(paths: &TryPaths, args: &StartArgs, _json: bool) -> Result<()> {
    let (ovmf_code, ovmf_vars_src) = ensure_vm_dependencies(paths, !args.yes)?;
    if !args.dry_run {
        print_host_notices();
    }

    let ram_mb = args
        .ram_mb
        .unwrap_or_else(|| recommended_try_ram_mb(host_ram_mb()));
    let cpus = args
        .cpus
        .unwrap_or_else(|| recommended_try_cpus(host_cpus()));
    let resolution = args.resolution.as_deref().unwrap_or(DEFAULT_RESOLUTION);
    validate_resolution(resolution)?;

    let keyboard = effective_keyboard(paths, args.keyboard.as_deref());
    if let Some(ref explicit_kb) = args.keyboard {
        let mut state = TryState::load(paths);
        state.keyboard = Some(normalize_keyboard(explicit_kb));
        let _ = state.save(paths);
    }

    let iso = if let Some(ref iso_path) = args.iso {
        let expanded = expand_tilde(&iso_path.display().to_string());
        if !expanded.is_file() {
            bail!("ISO file not found: {}", expanded.display());
        }
        expanded
    } else if let Some(ref url) = args.iso_url {
        download_from_direct_url(paths, url)?
    } else {
        resolve_iso_interactive(paths)?
    };

    launch_live(
        &ovmf_code,
        &ovmf_vars_src,
        &iso,
        &keyboard,
        ram_mb,
        cpus,
        resolution,
        args.fullscreen,
        args.viewer,
        args.dry_run,
    )
}

fn run_doctor(paths: &TryPaths, json: bool) -> Result<()> {
    let qemu_installed = find_qemu_tool("qemu-system-x86_64").is_some();
    let ovmf_found = find_ovmf_pair().is_some();
    let virt_viewer_installed = find_remote_viewer().is_some();
    let default_viewer = resolve_host_viewer(ViewerMode::Auto).unwrap_or(ResolvedViewer::Sdl);
    let accel = check_host_accel();
    let total_ram = host_ram_mb();
    let cpus = host_cpus();
    let keyboard = effective_keyboard(paths, None);
    let cached_isos = discover_isos(paths);
    let tracked_tools = TryState::load(paths);

    let out = TryDoctorOutput {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        qemu_installed,
        ovmf_found,
        virt_viewer_installed,
        default_viewer,
        accel,
        host_ram_mb: total_ram,
        recommended_ram_mb: recommended_try_ram_mb(total_ram),
        host_cpus: cpus,
        recommended_cpus: recommended_try_cpus(cpus),
        keyboard,
        cached_isos,
        tracked_tools,
    };

    if json {
        return print_json(&out);
    }

    println!("kanso-try doctor ({}/{})", out.os, out.arch);
    println!(
        "  QEMU:         {}",
        if out.qemu_installed {
            "ready"
        } else {
            "missing"
        }
    );
    println!(
        "  UEFI (OVMF):  {}",
        if out.ovmf_found { "ready" } else { "missing" }
    );
    println!(
        "  Viewer:       {:?}{}",
        out.default_viewer,
        if out.virt_viewer_installed {
            " (virt-viewer installed)"
        } else {
            ""
        }
    );
    println!(
        "  Acceleration: {} ({})",
        out.accel.backend,
        if out.accel.available {
            "active"
        } else {
            "software fallback"
        }
    );
    println!(
        "  Keyboard:     {} ({})",
        keyboard_label(&out.keyboard),
        out.keyboard
    );
    println!(
        "  Live memory:  {} RAM · {} CPUs",
        format_ram_label(out.recommended_ram_mb),
        out.recommended_cpus
    );
    if let Some(iso) = out.cached_isos.first() {
        println!(
            "  Cached ISO:   {} ({})",
            iso.file_name,
            format_bytes(iso.size_bytes)
        );
    } else {
        println!("  Cached ISO:   none yet (downloads on first launch)");
    }
    if let Some(ref msg) = out.accel.message {
        println!();
        println!("Note: {msg}");
        if let Some(ref cmd) = out.accel.fix_command {
            println!("  {cmd}");
        }
    }
    Ok(())
}

/// Launch Kanso OS Live directly from the ISO (zero virtual disk, zero leftover files),
/// attaching a temporary `CIDATA` `kanso-try-live` marker so Kanso OS skips the installer menu
/// and applies the user's keyboard layout automatically.
#[allow(clippy::too_many_arguments)]
pub fn launch_live_with_hook<F>(
    ovmf_code: &Path,
    ovmf_vars_src: &Path,
    iso: &Path,
    keyboard: &str,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
    fullscreen: bool,
    requested_viewer: ViewerMode,
    dry_run: bool,
    on_started: F,
) -> Result<()>
where
    F: FnOnce(u32, Option<u16>, ResolvedViewer),
{
    let (width, height) = validate_resolution(resolution)?;
    let viewer = resolve_host_viewer(requested_viewer)?;
    let spice_port = if viewer == ResolvedViewer::Spice {
        Some(pick_free_port()?)
    } else {
        None
    };
    let qmp_port = if dry_run { None } else { pick_free_port().ok() };

    let tmp_dir = TempSessionDir::create()?;
    let tmp_vars = tmp_dir.path().join("OVMF_VARS.fd");
    fs::copy(ovmf_vars_src, &tmp_vars).with_context(|| {
        format!(
            "failed to copy UEFI vars from {} to {}",
            ovmf_vars_src.display(),
            tmp_vars.display()
        )
    })?;

    let cidata_iso = tmp_dir.path().join("cidata.iso");
    write_try_live_cidata_iso(&cidata_iso, keyboard)?;

    let spec = QemuLaunchSpec {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        kvm_available: check_kvm_state() == HostKvmState::Available,
        title: "Kanso OS Live".to_string(),
        cpus,
        ram_mb,
        width,
        height,
        ovmf_code: ovmf_code.to_path_buf(),
        ovmf_vars: tmp_vars,
        iso_path: iso.to_path_buf(),
        fullscreen,
        viewer,
        spice_port,
        cidata_iso_path: Some(cidata_iso),
        qmp_port,
    };

    if dry_run {
        print_dry_run(&spec);
        return Ok(());
    }

    println!();
    println!("Starting Kanso OS Live (temporary session — nothing on your PC changes):");
    print_friendly_launch_summary(&spec, keyboard);
    exec_qemu_with_hook(&spec, |pid, qmp| on_started(pid, qmp, viewer))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn launch_live(
    ovmf_code: &Path,
    ovmf_vars_src: &Path,
    iso: &Path,
    keyboard: &str,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
    fullscreen: bool,
    requested_viewer: ViewerMode,
    dry_run: bool,
) -> Result<()> {
    launch_live_with_hook(
        ovmf_code,
        ovmf_vars_src,
        iso,
        keyboard,
        ram_mb,
        cpus,
        resolution,
        fullscreen,
        requested_viewer,
        dry_run,
        |_, _, _| {},
    )
}

fn print_friendly_launch_summary(spec: &QemuLaunchSpec, keyboard: &str) {
    let display_label = match spec.viewer {
        ResolvedViewer::Spice => "SPICE + remote-viewer (live resize & clipboard)",
        ResolvedViewer::Gtk => "QEMU GTK (top View/Machine bar)",
        ResolvedViewer::Cocoa => "QEMU Cocoa (macOS menu bar)",
        ResolvedViewer::Sdl => "QEMU SDL",
    };
    println!(
        "  Resources:  {} RAM · {} CPUs · {}x{} ({display_label})",
        format_ram_label(spec.ram_mb),
        spec.cpus,
        spec.width,
        spec.height
    );
    println!(
        "  Keyboard:   {} ({})",
        keyboard_label(keyboard),
        normalize_keyboard(keyboard)
    );
    println!();
    println!("  Window & escape controls:");
    match spec.viewer {
        ResolvedViewer::Spice => {
            println!("    Fullscreen & Exit:   Click [ ] or Shift+F11 (hover top edge to exit; avoid Alt+F10)");
            println!("    Shut down cleanly:   Close the window (×) or click Stop in the launcher");
            println!("    Release mouse/keys:  Shift+F12 (or move cursor out of window)");
        }
        ResolvedViewer::Gtk => {
            println!("    Fullscreen & Exit:   Ctrl+Alt+F (or View / Machine in windowed top bar)");
            println!("    Release mouse/keys:  Ctrl+Alt+G");
        }
        ResolvedViewer::Cocoa => {
            println!(
                "    Fullscreen & Exit:   Hover top edge for the macOS menu bar, or Ctrl+Cmd+F"
            );
            println!("    Release mouse/keys:  Ctrl+Alt+G");
        }
        ResolvedViewer::Sdl => {
            println!("    Fullscreen & Exit:   Ctrl+Alt+F");
            println!("    Release mouse/keys:  Ctrl+Alt+G");
        }
    }
    println!();
    println!("  Try in Kanso OS:");
    for (keys, desc) in KANSO_SHORTCUTS {
        println!("    {:<16} {desc}", keys);
    }
}

/// Render a copy-pasteable shell preview of the QEMU command for a given launch spec.
pub fn render_qemu_command(spec: &QemuLaunchSpec) -> (String, Vec<String>) {
    let (args, warnings) = build_qemu_args(spec);
    let rendered = args
        .iter()
        .map(|arg| {
            if arg.chars().any(|c| {
                c.is_whitespace() || matches!(c, '(' | ')' | '\'' | '"' | '$' | '&' | ';' | '|')
            }) {
                shell_quote(arg)
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (format!("qemu-system-x86_64 {rendered}"), warnings)
}

fn print_dry_run(spec: &QemuLaunchSpec) {
    let (cmd, warnings) = render_qemu_command(spec);
    for w in warnings {
        println!("warning: {w}");
    }
    println!("Dry run — QEMU command that would be executed:");
    println!("{cmd}");
}

/// Send a single QMP command to a running `kanso-try` QEMU instance on loopback TCP.
pub fn send_qmp_command(qmp_port: u16, command_json: &str) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let addr = format!("127.0.0.1:{qmp_port}")
        .to_socket_addrs()?
        .next()
        .context("invalid QMP loopback address")?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .with_context(|| format!("failed to connect to QMP on 127.0.0.1:{qmp_port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    stream.write_all(b"{\"execute\":\"qmp_capabilities\"}\n")?;
    line.clear();
    let _ = reader.read_line(&mut line)?;
    stream.write_all(format!("{command_json}\n").as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn wait_for_tcp_port(
    port: u16,
    timeout: Duration,
    child: &mut std::process::Child,
) -> Result<bool> {
    let addr = format!("127.0.0.1:{port}")
        .to_socket_addrs()?
        .next()
        .context("invalid loopback address")?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!("QEMU exited early with status {:?}", status.code());
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    Ok(false)
}

fn stop_qemu_gracefully(qemu: &mut std::process::Child, qmp_port: Option<u16>) {
    if qemu.try_wait().ok().flatten().is_some() {
        return;
    }
    if let Some(port) = qmp_port {
        let _ = send_qmp_command(port, "{\"execute\":\"system_powerdown\"}");
    }
    let shutdown_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < shutdown_deadline {
        if qemu.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let _ = qemu.kill();
    let _ = qemu.wait();
}

pub fn exec_qemu_with_hook<F>(spec: &QemuLaunchSpec, on_started: F) -> Result<()>
where
    F: FnOnce(u32, Option<u16>),
{
    let qemu_bin = find_qemu_tool("qemu-system-x86_64")
        .context("QEMU (qemu-system-x86_64) was not found. Install QEMU and try again.")?;
    let (args, warnings) = build_qemu_args(spec);
    for w in warnings {
        println!("Note: {w}");
    }

    let mut qemu = Command::new(&qemu_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("failed to launch qemu-system-x86_64")?;

    let qemu_pid = qemu.id();
    on_started(qemu_pid, spec.qmp_port);

    if spec.viewer == ResolvedViewer::Spice {
        let port = spec.spice_port.unwrap_or(5930);
        if !wait_for_tcp_port(port, Duration::from_secs(8), &mut qemu)? {
            let _ = qemu.kill();
            let _ = qemu.wait();
            bail!("timed out waiting for SPICE server on 127.0.0.1:{port}");
        }

        let viewer_bin = find_remote_viewer()
            .context("`remote-viewer` (from `virt-viewer`) was not found. Install Virt-Viewer and try again.")?;
        let mut viewer_args = vec![
            "--title".to_string(),
            spec.title.clone(),
            "--hotkeys=release-cursor=shift+f12,toggle-fullscreen=shift+f11".to_string(),
        ];
        if spec.fullscreen {
            viewer_args.push("--full-screen".to_string());
        }
        viewer_args.push(format!("spice://127.0.0.1:{port}"));

        let mut viewer = Command::new(&viewer_bin)
            .args(&viewer_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to launch remote-viewer")?;

        let viewer_status = viewer
            .wait()
            .context("failed waiting for remote-viewer window")?;
        stop_qemu_gracefully(&mut qemu, spec.qmp_port);
        if !viewer_status.success() {
            bail!(
                "remote-viewer exited with status {:?}",
                viewer_status.code()
            );
        }
        return Ok(());
    }

    let status = qemu.wait().context("failed waiting for QEMU window")?;
    if !status.success() {
        bail!("QEMU exited with status {:?}", status.code());
    }
    Ok(())
}

/// Remove `bin_dir` from the Windows User `Path` environment variable if present.
#[cfg(target_os = "windows")]
fn remove_from_windows_user_path(bin_dir: &Path) -> bool {
    if !command_exists("powershell") {
        return false;
    }
    let dir_str = bin_dir.display().to_string();
    let script = r#"
$target = $env:KANSO_UNINSTALL_DIR.TrimEnd('\')
$current = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $current) { exit 2 }
$parts = $current.Split(';', [System.StringSplitOptions]::RemoveEmptyEntries)
$filtered = $parts | Where-Object { $_.TrimEnd('\').ToLowerInvariant() -ne $target.ToLowerInvariant() }
if ($filtered.Count -eq $parts.Count) { exit 2 }
[Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
exit 0
"#;
    Command::new("powershell")
        .env("KANSO_UNINSTALL_DIR", dir_str)
        .args(["-NoProfile", "-Command", script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn remove_from_windows_user_path(_bin_dir: &Path) -> bool {
    false
}

/// On Windows, running `.exe` binaries cannot be unlinked in place; schedule a tiny self-delete
/// command that removes the binary and its empty parent directory right after exit.
#[cfg(target_os = "windows")]
fn schedule_windows_self_delete(bin_path: &Path) {
    let exe = bin_path.display().to_string().replace('"', "");
    let parent = bin_path
        .parent()
        .map(|p| p.display().to_string().replace('"', ""))
        .unwrap_or_default();
    let cmd = if parent.is_empty() {
        format!("ping 127.0.0.1 -n 3 > NUL & del /F /Q \"{exe}\"")
    } else {
        format!("ping 127.0.0.1 -n 3 > NUL & del /F /Q \"{exe}\" & rmdir \"{parent}\" 2>NUL")
    };
    let _ = Command::new("cmd")
        .args(["/C", &cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(not(target_os = "windows"))]
fn schedule_windows_self_delete(_bin_path: &Path) {}

pub fn uninstall_with_paths(
    paths: &TryPaths,
    args: &TryUninstallArgs,
    json: bool,
    interactive: bool,
    use_gui_elevation: bool,
) -> Result<TryUninstallSummary> {
    let state = TryState::load(paths);
    let cached_isos = discover_isos_in_dirs(&[(paths.iso_dir(), "kanso-try cache")]);
    let iso_bytes: u64 = cached_isos.iter().map(|i| i.size_bytes).sum();
    let installed_bin = paths.installed_bin();
    let tracked_removal = detect_tracked_tool_removal_plan(&state);

    if interactive && !args.yes && !args.dry_run && !json {
        println!("This will cleanly remove kanso-try from your system:");
        if !cached_isos.is_empty() && !args.keep_iso {
            println!(
                "  - Cached Kanso OS ISO ({}) in {}",
                format_bytes(iso_bytes),
                paths.iso_dir().display()
            );
        }
        if paths.cache_dir.exists() {
            println!("  - {}", paths.cache_dir.display());
        }
        if paths.config_dir.exists() {
            println!("  - {}", paths.config_dir.display());
        }
        if installed_bin.exists() {
            println!("  - {}", installed_bin.display());
        }
        if cfg!(windows) {
            println!("  - User PATH entry ({})", paths.bin_dir.display());
        }
        if !prompt_yes_no("Proceed with uninstalling kanso-try?", true)? {
            println!("Uninstall cancelled.");
            return Ok(TryUninstallSummary {
                dry_run: args.dry_run,
                removed_isos: Vec::new(),
                kept_isos: Vec::new(),
                removed_paths: Vec::new(),
                path_cleaned: false,
                deps_uninstall_attempted: false,
                actions: Vec::new(),
                saved_log: None,
            });
        }
    }

    let remove_isos = if cached_isos.is_empty() || args.keep_iso {
        false
    } else if args.remove_iso || args.yes || !interactive || args.dry_run {
        true
    } else {
        prompt_yes_no(
            &format!(
                "Remove cached Kanso OS ISO ({}) to free disk space?",
                format_bytes(iso_bytes)
            ),
            true,
        )?
    };

    let mut summary = TryUninstallSummary {
        dry_run: args.dry_run,
        removed_isos: Vec::new(),
        kept_isos: Vec::new(),
        removed_paths: Vec::new(),
        path_cleaned: false,
        deps_uninstall_attempted: false,
        actions: Vec::new(),
        saved_log: None,
    };

    let prefix = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };

    // 1. Optional removal of tools that kanso-try installed (runs before deleting state.json)
    let dep_plan: Option<InstallPlan> = if args.keep_deps {
        None
    } else if let Some(plan) = tracked_removal {
        Some(plan)
    } else if args.remove_deps {
        // Explicit CLI `--remove-deps` fallback even if QEMU predated kanso-try.
        detect_qemu_removal_plan().map(|p| {
            let (program, rest) = p
                .command
                .split_first()
                .map(|(h, t)| (h.clone(), t.to_vec()))
                .unwrap_or_default();
            InstallPlan {
                label: p.label.to_string(),
                display_command: p.command.join(" "),
                program,
                args: rest,
            }
        })
    } else {
        None
    };

    if let Some(plan) = dep_plan {
        let should_remove = if args.dry_run {
            false
        } else if args.remove_deps {
            true
        } else if !interactive || args.yes || json {
            false
        } else {
            println!();
            println!("kanso-try installed {} on this PC:", plan.label);
            println!("  {}", plan.display_command);
            prompt_yes_no(&format!("Also remove {}?", plan.label), false)?
        };

        if should_remove {
            summary.deps_uninstall_attempted = true;
            record_uninstall_action(
                &mut summary.actions,
                format!("uninstalled {} ({})", plan.label, plan.display_command),
                json,
            );
            let (prog, cmd_args) = if use_gui_elevation {
                gui_install_command(&plan)
            } else {
                (plan.program.clone(), plan.args.clone())
            };
            let _ = Command::new(&prog)
                .args(&cmd_args)
                .stdin(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .stdout(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .stderr(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .status();
        }
    }

    // 2. Remove config directory
    if paths.config_dir.exists() {
        if !args.dry_run {
            let _ = fs::remove_dir_all(&paths.config_dir);
        }
        record_uninstall_action(
            &mut summary.actions,
            format!("{prefix} dir {}", paths.config_dir.display()),
            json,
        );
        summary
            .removed_paths
            .push(paths.config_dir.display().to_string());
    }

    // 3. Cached ISOs
    if remove_isos {
        for iso in &cached_isos {
            if !args.dry_run {
                let _ = fs::remove_file(&iso.path);
                let sidecar = sidecar_sha256_path(&iso.path);
                if sidecar.exists() {
                    let _ = fs::remove_file(&sidecar);
                }
            }
            record_uninstall_action(
                &mut summary.actions,
                format!("{prefix} ISO {}", iso.path.display()),
                json,
            );
            summary.removed_isos.push(iso.path.display().to_string());
            summary.removed_paths.push(iso.path.display().to_string());
        }
    } else {
        for iso in &cached_isos {
            record_uninstall_action(
                &mut summary.actions,
                format!("kept ISO {}", iso.path.display()),
                json,
            );
            summary.kept_isos.push(iso.path.display().to_string());
        }
    }

    // 4. Cache directory (remove entirely when removing ISOs or when no ISOs remain)
    if paths.cache_dir.exists() && (remove_isos || cached_isos.is_empty()) {
        if !args.dry_run {
            let _ = fs::remove_dir_all(&paths.cache_dir);
        }
        record_uninstall_action(
            &mut summary.actions,
            format!("{prefix} dir {}", paths.cache_dir.display()),
            json,
        );
        summary
            .removed_paths
            .push(paths.cache_dir.display().to_string());
    }

    // 5. Windows User PATH cleanup
    if cfg!(windows) && !args.dry_run && remove_from_windows_user_path(&paths.bin_dir) {
        summary.path_cleaned = true;
        record_uninstall_action(
            &mut summary.actions,
            format!("removed {} from User PATH", paths.bin_dir.display()),
            json,
        );
    }

    // 6. Installed binary
    if installed_bin.exists() {
        if !args.dry_run && fs::remove_file(&installed_bin).is_err() {
            schedule_windows_self_delete(&installed_bin);
        }
        record_uninstall_action(
            &mut summary.actions,
            format!("{prefix} file {}", installed_bin.display()),
            json,
        );
        summary
            .removed_paths
            .push(installed_bin.display().to_string());
    }

    // 7. Optional uninstall audit log
    if let Some(ref log_path) = args.save_log {
        write_audit_log("kanso-try", log_path, summary.dry_run, &summary.actions)?;
        summary.saved_log = Some(log_path.display().to_string());
    }

    Ok(summary)
}

fn run_uninstall(paths: &TryPaths, args: &TryUninstallArgs, json: bool) -> Result<()> {
    let summary = uninstall_with_paths(paths, args, json, !json, false)?;
    if json {
        return print_json(&summary);
    }
    if args.dry_run {
        println!("Dry run complete. No files were removed.");
    } else if !summary.actions.is_empty() {
        println!("kanso-try has been cleanly uninstalled.");
    }
    Ok(())
}

fn record_uninstall_action(actions: &mut Vec<String>, entry: String, json: bool) {
    if !json {
        println!("  [uninstall] {entry}");
    }
    actions.push(entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(os: &str, arch: &str, kvm: bool, viewer: ResolvedViewer) -> QemuLaunchSpec {
        QemuLaunchSpec {
            os: os.to_string(),
            arch: arch.to_string(),
            kvm_available: kvm,
            title: "Kanso OS Live".to_string(),
            cpus: 4,
            ram_mb: 4096,
            width: 1920,
            height: 1080,
            ovmf_code: PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
            ovmf_vars: PathBuf::from("/tmp/OVMF_VARS.fd"),
            iso_path: PathBuf::from("/tmp/kanso-os-0.1.0-beta.2-x86_64.iso"),
            fullscreen: false,
            viewer,
            spice_port: None,
            cidata_iso_path: Some(PathBuf::from("/tmp/cidata.iso")),
            qmp_port: None,
        }
    }

    #[test]
    fn qemu_args_keep_i915_safety_visual_menubar_and_try_live_cidata() {
        let (args, warnings) =
            build_qemu_args(&sample_spec("linux", "x86_64", true, ResolvedViewer::Gtk));
        assert!(warnings.is_empty());

        // Hardware acceleration on Linux KVM
        assert!(args.contains(&"-enable-kvm".to_string()));
        assert!(args.windows(2).any(|w| w == ["-machine", "q35,accel=kvm"]));
        assert!(args.windows(2).any(|w| w == ["-cpu", "host"]));

        // Memory ballooning enabled
        assert!(args.windows(2).any(|w| w == ["-device", "virtio-balloon"]));

        // Seamless pointer + USB keyboard
        assert!(args.windows(2).any(|w| w == ["-device", "usb-ehci"]));
        assert!(args.windows(2).any(|w| w == ["-device", "usb-tablet"]));
        assert!(args.windows(2).any(|w| w == ["-device", "usb-kbd"]));

        // Intel i915-safe graphics (NEVER virtio-vga-gl or gtk,gl=on) + visible menubar
        assert!(args
            .windows(2)
            .any(|w| w == ["-device", "virtio-vga,edid=on,xres=1920,yres=1080"]));
        assert!(args.windows(2).any(|w| w == ["-vga", "none"]));
        assert!(args.windows(2).any(|w| {
            w == [
                "-display",
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on",
            ]
        }));
        assert!(!args.iter().any(|a| a.contains("virtio-vga-gl")));
        assert!(!args.iter().any(|a| a.contains("gl=on")));

        // Try-live CIDATA CD-ROM attached on ide-cd
        assert!(args
            .windows(2)
            .any(|w| w == ["-device", "ide-cd,drive=cidata"]));

        // Audio + NAT networking
        assert!(args.windows(2).any(|w| w == ["-device", "ich9-intel-hda"]));
        assert!(args.windows(2).any(|w| w == ["-netdev", "user,id=net0"]));
    }

    #[test]
    fn qemu_args_configure_spice_vdagent_and_fullscreen() {
        let mut spec = sample_spec("linux", "x86_64", true, ResolvedViewer::Spice);
        spec.spice_port = Some(5932);
        spec.fullscreen = true;
        let (args, _) = build_qemu_args(&spec);
        assert!(args.iter().any(|a| a.contains("port=5932,addr=127.0.0.1")));
        assert!(args
            .windows(2)
            .any(|w| w == ["-chardev", "spicevmc,id=vdagent,name=vdagent"]));
        assert!(args.windows(2).any(|w| w == ["-display", "none"]));
    }

    #[test]
    fn viewer_selection_prefers_top_bar_viewer_per_platform() {
        // Linux: SPICE -> GTK -> SDL
        assert_eq!(
            resolve_viewer_mode("linux", ViewerMode::Auto, true, true, true, false).unwrap(),
            ResolvedViewer::Spice
        );
        assert_eq!(
            resolve_viewer_mode("linux", ViewerMode::Auto, false, true, true, false).unwrap(),
            ResolvedViewer::Gtk
        );
        assert_eq!(
            resolve_viewer_mode("linux", ViewerMode::Auto, false, false, false, false).unwrap(),
            ResolvedViewer::Sdl
        );

        // Windows: SPICE (hover fullscreen bar + live resize) -> GTK -> SDL fallback
        assert_eq!(
            resolve_viewer_mode("windows", ViewerMode::Auto, true, true, true, false).unwrap(),
            ResolvedViewer::Spice
        );
        assert_eq!(
            resolve_viewer_mode("windows", ViewerMode::Auto, false, true, true, false).unwrap(),
            ResolvedViewer::Gtk
        );
        assert_eq!(
            resolve_viewer_mode("windows", ViewerMode::Auto, false, false, false, false).unwrap(),
            ResolvedViewer::Sdl
        );

        // macOS: Cocoa (native menu bar) -> SDL fallback
        assert_eq!(
            resolve_viewer_mode("macos", ViewerMode::Auto, false, false, false, true).unwrap(),
            ResolvedViewer::Cocoa
        );
        assert_eq!(
            resolve_viewer_mode("macos", ViewerMode::Auto, false, false, false, false).unwrap(),
            ResolvedViewer::Sdl
        );
    }

    #[test]
    fn accel_presets_match_host_platforms() {
        let (win_args, win_warn) = build_qemu_args(&sample_spec(
            "windows",
            "x86_64",
            false,
            ResolvedViewer::Gtk,
        ));
        assert!(win_warn.is_empty());
        assert!(win_args
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=whpx"]));
        assert!(win_args.windows(2).any(|w| {
            w == [
                "-display",
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on",
            ]
        }));

        let (mac_x86, mac_x86_warn) = build_qemu_args(&sample_spec(
            "macos",
            "x86_64",
            false,
            ResolvedViewer::Cocoa,
        ));
        assert!(mac_x86_warn.is_empty());
        assert!(mac_x86
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=hvf"]));
        assert!(mac_x86.windows(2).any(|w| w == ["-display", "cocoa"]));

        let (mac_arm, mac_arm_warn) = build_qemu_args(&sample_spec(
            "macos",
            "aarch64",
            false,
            ResolvedViewer::Cocoa,
        ));
        assert!(!mac_arm_warn.is_empty());
        assert!(mac_arm
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=tcg"]));
    }

    #[test]
    fn recommended_resources_balance_host_headroom() {
        assert_eq!(recommended_try_ram_mb(Some(4_096)), 2048);
        assert_eq!(recommended_try_ram_mb(Some(8_192)), 4096);
        assert_eq!(recommended_try_ram_mb(Some(16_384)), 4096);
        assert_eq!(recommended_try_ram_mb(Some(32_768)), 6144);
        assert_eq!(recommended_try_cpus(2), 2);
        assert_eq!(recommended_try_cpus(8), 4);
        assert_eq!(recommended_try_cpus(16), 4);
    }

    #[test]
    fn parses_pages_release_js_and_github_releases() {
        let js = r#"
const LATEST = {
  version: "0.1.0-beta.2",
  url: "/downloads/kanso-os-0.1.0-beta.2-x86_64.iso",
  sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  size: "1.9 GB"
};
"#;
        let rel = parse_pages_release_js(js, PAGES_ORIGIN).unwrap();
        assert_eq!(rel.version, "0.1.0-beta.2");
        assert_eq!(
            rel.iso_url,
            "https://kanso-os.pages.dev/downloads/kanso-os-0.1.0-beta.2-x86_64.iso"
        );
        assert_eq!(rel.size_label.as_deref(), Some("1.9 GB"));

        let gh = r#"[
          {
            "tag_name": "v0.2.0",
            "draft": false,
            "assets": [
              {"name": "kanso-os-0.2.0-x86_64.iso", "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso", "size": 2147483648},
              {"name": "kanso-os-0.2.0-x86_64.iso.sha256", "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso.sha256"}
            ]
          }
        ]"#;
        let rel = parse_github_releases_json(gh).unwrap();
        assert_eq!(rel.version, "0.2.0");
        assert_eq!(rel.file_name, "kanso-os-0.2.0-x86_64.iso");
        assert!(rel.sha256_url.is_some());
    }

    #[test]
    fn tracks_installed_tools_and_uninstalls_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = TryPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
            bin_dir: tmp.path().join("bin"),
            downloads_dir: tmp.path().join("downloads"),
        };
        fs::create_dir_all(paths.iso_dir()).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let iso = paths.iso_dir().join("kanso-os-0.1.0-x86_64.iso");
        fs::write(&iso, vec![0u8; 4096]).unwrap();
        fs::write(paths.installed_bin(), b"bin").unwrap();

        let state = TryState {
            installed_qemu: false,
            installed_virt_viewer: false,
            installed_packages: Vec::new(),
            keyboard: Some("de".into()),
        };
        state.save(&paths).unwrap();
        assert_eq!(TryState::load(&paths).keyboard.as_deref(), Some("de"));
        assert!(detect_tracked_tool_removal_plan(&state).is_none());

        // Dry run keeps everything intact
        let dry = uninstall_with_paths(
            &paths,
            &TryUninstallArgs {
                yes: true,
                dry_run: true,
                keep_deps: true,
                ..Default::default()
            },
            true,
            false,
            false,
        )
        .unwrap();
        assert!(dry.dry_run);
        assert!(iso.exists());
        assert!(paths.installed_bin().exists());

        // Real clean uninstall removes ISO, cache, config, and binary
        let real = uninstall_with_paths(
            &paths,
            &TryUninstallArgs {
                yes: true,
                keep_deps: true,
                ..Default::default()
            },
            true,
            false,
            false,
        )
        .unwrap();
        assert!(!real.dry_run);
        assert_eq!(real.removed_isos.len(), 1);
        assert!(!iso.exists());
        assert!(!paths.cache_dir.exists());
        assert!(!paths.config_dir.exists());
        assert!(!paths.installed_bin().exists());
    }

    #[test]
    fn discover_isos_reuses_kanso_lab_cache_without_claiming_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_base = tmp.path().join("cache");
        let try_paths = TryPaths {
            config_dir: tmp.path().join("config").join("kanso-try"),
            cache_dir: cache_base.join("kanso-try"),
            bin_dir: tmp.path().join("bin"),
            downloads_dir: tmp.path().join("downloads"),
        };
        let lab_iso_dir = cache_base.join("kanso-lab").join("vm").join("iso");
        fs::create_dir_all(&lab_iso_dir).unwrap();
        let lab_iso = lab_iso_dir.join("kanso-os-0.1.1-x86_64.iso");
        fs::write(&lab_iso, vec![0u8; 8192]).unwrap();

        let found = discover_isos(&try_paths);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, lab_iso);
        assert_eq!(found[0].source_label, "kanso-lab cache");

        // kanso-try uninstall / reclaimable_bytes must NOT claim or delete kanso-lab's ISO.
        assert_eq!(reclaimable_bytes(&try_paths), 0);
    }

    #[test]
    fn formats_friendly_curl_http_and_network_errors() {
        let e503 = format_curl_download_error(
            Some(22),
            "curl: (22) The requested URL returned error: 503",
        );
        assert!(e503.contains("HTTP 503"));
        assert!(e503.contains("try again later"));

        let e404 = format_curl_download_error(
            Some(22),
            "curl: (22) The requested URL returned error: 404",
        );
        assert!(e404.contains("HTTP 404"));
        assert!(e404.contains("try again later"));

        let offline = format_curl_download_error(Some(6), "Could not resolve host");
        assert!(offline.contains("internet connection"));
    }

    #[test]
    fn parses_qemu_spice_help_regardless_of_exit_code() {
        assert!(parse_qemu_spice_help(
            "spice options:\n  addr=<str>\n  port=<num>\n",
            ""
        ));
        assert!(!parse_qemu_spice_help(
            "",
            "qemu-system-x86_64: -spice: invalid option\n"
        ));
        assert!(!parse_qemu_spice_help("", ""));
    }
}
