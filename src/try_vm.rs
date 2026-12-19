use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};

use crate::doctor::find_ovmf_pair;
use crate::paths::{default_bin_dir, validate_name, validate_resolution};
use crate::uninstall::{detect_qemu_removal_plan, write_audit_log};
use crate::util::{
    command_exists, expand_tilde, format_bytes, host_ram_mb, print_json, prompt_line,
    prompt_yes_no, run_checked, shell_quote,
};

pub const DEFAULT_VM_NAME: &str = "kanso-os";
pub const DEFAULT_DISK_GB: u32 = 25;
pub const MIN_DISK_GB: u32 = 12;
pub const MAX_DISK_GB: u32 = 500;
pub const DEFAULT_RESOLUTION: &str = "1440x900";
pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/zennbuilds/kanso-os/releases?per_page=10";
pub const PAGES_ORIGIN: &str = "https://kanso-os.pages.dev";
pub const PAGES_RELEASE_JS_URL: &str = "https://kanso-os.pages.dev/release.js";

#[derive(Debug, Parser)]
#[command(
    name = "kanso-try",
    version,
    about = "Try Kanso OS live or install it into a smooth, persistent virtual machine"
)]
pub struct TryCli {
    /// Emit machine-readable JSON output (for non-interactive subcommands)
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<TryCommand>,
}

#[derive(Debug, Subcommand)]
pub enum TryCommand {
    /// Start Kanso OS live or launch/create a persistent VM
    Start(StartArgs),
    /// List saved Kanso OS VMs and downloaded ISO files
    List,
    /// Delete a saved persistent VM so you can start fresh
    Reset(ResetArgs),
    /// Cleanly remove Kanso OS VMs, files, optional ISOs, binary, and optionally QEMU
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
    /// Boot straight into the live desktop (zero permanent disk space)
    #[arg(long, conflicts_with = "install")]
    pub live: bool,
    /// Install & keep Kanso OS in a persistent virtual machine
    #[arg(long, conflicts_with = "live")]
    pub install: bool,
    /// Name for the persistent VM (default: kanso-os)
    #[arg(long)]
    pub vm: Option<String>,
    /// Virtual disk size in GB for a new persistent VM (thin-provisioned; default: 25)
    #[arg(long)]
    pub disk_gb: Option<u32>,
    /// RAM in MB for the VM (auto-tuned from host RAM if omitted)
    #[arg(long)]
    pub ram_mb: Option<u32>,
    /// CPU core count for the VM (auto-tuned from host CPUs if omitted)
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Screen resolution as WIDTHxHEIGHT (default: 1440x900)
    #[arg(long)]
    pub resolution: Option<String>,
    /// Start the VM window in fullscreen mode
    #[arg(long)]
    pub fullscreen: bool,
    /// Show the launch plan and QEMU command without starting the VM
    #[arg(long)]
    pub dry_run: bool,
    /// Accept defaults without interactive prompts where possible
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ResetArgs {
    /// Name of the saved persistent VM to delete
    pub name: Option<String>,
    /// Delete all saved persistent VMs
    #[arg(long)]
    pub all: bool,
    /// Skip confirmation prompt
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct TryUninstallArgs {
    /// Skip confirmation prompts (keeps downloaded ISOs and QEMU unless opted in)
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
    /// Skip prompting to uninstall QEMU
    #[arg(long, conflicts_with = "remove_deps")]
    pub keep_deps: bool,
    /// Also uninstall QEMU without prompting (use with caution)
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

    pub fn vms_dir(&self) -> PathBuf {
        self.cache_dir.join("vms")
    }

    pub fn vm_dir(&self, name: &str) -> PathBuf {
        self.vms_dir().join(name)
    }

    pub fn vm_meta_file(&self, name: &str) -> PathBuf {
        self.vm_dir(name).join("vm.json")
    }

    pub fn installed_bin(&self) -> PathBuf {
        self.bin_dir.join(if cfg!(windows) {
            "kanso-try.exe"
        } else {
            "kanso-try"
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedVm {
    pub name: String,
    pub disk_gb: u32,
    pub ram_mb: u32,
    pub cpus: u32,
    pub resolution: String,
    pub disk_path: PathBuf,
    pub ovmf_vars_path: PathBuf,
    pub installer_iso: Option<PathBuf>,
    pub installed: bool,
    pub created_unix: u64,
    pub last_launched_unix: u64,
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub disk_path: Option<PathBuf>,
    pub iso_path: Option<PathBuf>,
    /// When both `disk_path` and `iso_path` are set, prefer booting from the ISO first
    /// (used for explicit `--iso` repair/reinstall overrides on existing VMs).
    pub boot_iso_first: bool,
    /// Launch the QEMU window in fullscreen mode.
    pub fullscreen: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryListOutput {
    pub vms: Vec<SavedVmSummary>,
    pub isos: Vec<DiscoveredIso>,
    pub iso_cache_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SavedVmSummary {
    #[serde(flatten)]
    pub vm: SavedVm,
    pub actual_disk_bytes: u64,
    pub disk_exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryUninstallSummary {
    pub dry_run: bool,
    pub removed_vms: Vec<String>,
    pub removed_isos: Vec<String>,
    pub kept_isos: Vec<String>,
    pub removed_paths: Vec<String>,
    pub qemu_uninstall_attempted: bool,
    pub actions: Vec<String>,
    pub saved_log: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostKvmState {
    Available,
    Missing,
    PermissionDenied,
    NotApplicable,
}

pub fn run(cli: &TryCli) -> Result<()> {
    let paths = TryPaths::resolve()?;
    match &cli.command {
        None => run_interactive(&paths),
        Some(TryCommand::Start(args)) => run_start(&paths, args, cli.json),
        Some(TryCommand::List) => run_list(&paths, cli.json),
        Some(TryCommand::Reset(args)) => run_reset(&paths, args, cli.json),
        Some(TryCommand::Uninstall(args)) => run_uninstall(&paths, args, cli.json),
    }
}

pub fn recommended_try_ram_mb(host_ram_mb: Option<u64>) -> u32 {
    match host_ram_mb {
        Some(total) if total >= 24_576 => 8192,
        Some(total) if total >= 12_288 => 6144,
        Some(total) if total >= 6_144 => 4096,
        Some(_) => 2048,
        None => 4096,
    }
}

pub fn recommended_try_cpus(available: usize) -> u32 {
    if available <= 2 {
        available.max(1) as u32
    } else {
        (available / 2).clamp(2, 8) as u32
    }
}

pub fn validate_disk_gb(disk_gb: u32) -> Result<u32> {
    if !(MIN_DISK_GB..=MAX_DISK_GB).contains(&disk_gb) {
        bail!(
            "disk size {} GB is out of supported range ({MIN_DISK_GB}..={MAX_DISK_GB} GB)",
            disk_gb
        );
    }
    Ok(disk_gb)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn host_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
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
    // QEMU option values treat ',' as a key=value delimiter; double commas escape literal commas.
    path.display().to_string().replace(',', ",,")
}

/// Build smooth, desktop-ready QEMU arguments with seamless pointer, USB keyboard,
/// crisp resolution, Intel i915-safe rendering (`virtio-vga` with `gl=off`, never
/// `virtio-vga-gl` or `gtk,gl=on`), and working audio.
pub fn build_qemu_args(spec: &QemuLaunchSpec) -> (Vec<String>, Vec<String>) {
    let (accel_args, warnings) = build_accel_args(&spec.os, &spec.arch, spec.kvm_available);
    let mut args = Vec::with_capacity(48);

    args.push("-name".to_string());
    args.push(spec.title.clone());
    args.extend(accel_args);

    args.push("-smp".to_string());
    args.push(spec.cpus.to_string());
    args.push("-m".to_string());
    args.push(format!("{}M", spec.ram_mb));

    // UEFI firmware (read-only code + per-VM writable vars copy).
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

    if let Some(ref disk) = spec.disk_path {
        args.push("-drive".to_string());
        args.push(format!(
            "file={},if=virtio,format=qcow2,discard=unmap",
            qemu_opt_path(disk)
        ));
    }

    match (&spec.disk_path, &spec.iso_path, spec.boot_iso_first) {
        (None, Some(iso), _) => {
            args.push("-boot".to_string());
            args.push("order=d".to_string());
            args.push("-cdrom".to_string());
            args.push(iso.display().to_string());
        }
        (Some(_), Some(iso), false) => {
            // Blank persistent disk falls through to the ISO; once installed, in-session reboot
            // boots straight into the installed Kanso OS from the hard disk.
            args.push("-boot".to_string());
            args.push("order=cd,menu=on".to_string());
            args.push("-cdrom".to_string());
            args.push(iso.display().to_string());
        }
        (Some(_), Some(iso), true) => {
            args.push("-boot".to_string());
            args.push("order=dc,menu=on".to_string());
            args.push("-cdrom".to_string());
            args.push(iso.display().to_string());
        }
        (Some(_), None, _) => {
            args.push("-boot".to_string());
            args.push("order=c,menu=on".to_string());
        }
        (None, None, _) => {}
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
    // On Linux, use GTK with gl=off + zoom-to-fit=on: avoids sdl2-compat/SDL3 Wayland keyboard
    // issues, keeps Ctrl+Alt+F and View -> Full Screen working, and avoids stealing host hotkeys
    // until Ctrl+Alt+G is pressed.
    let display_arg = if spec.os == "linux" {
        if spec.fullscreen {
            "gtk,gl=off,zoom-to-fit=on,full-screen=on".to_string()
        } else {
            "gtk,gl=off,zoom-to-fit=on".to_string()
        }
    } else {
        "sdl".to_string()
    };
    args.extend([
        "-device".to_string(),
        format!(
            "virtio-vga,edid=on,xres={},yres={}",
            spec.width, spec.height
        ),
        "-vga".to_string(),
        "none".to_string(),
        "-display".to_string(),
        display_arg,
    ]);
    if spec.fullscreen && spec.os != "linux" {
        args.push("-full-screen".to_string());
    }

    // Audio support.
    args.extend([
        "-device".to_string(),
        "ich9-intel-hda".to_string(),
        "-device".to_string(),
        "hda-duplex".to_string(),
    ]);

    // Zero-config NAT internet access inside the VM.
    args.extend([
        "-netdev".to_string(),
        "user,id=net0".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=net0".to_string(),
    ]);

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
    discover_isos_in_dirs(&[
        (paths.downloads_dir.clone(), "Downloads"),
        (paths.iso_dir(), "kanso-try cache"),
    ])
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

/// Parse the GitHub Releases API JSON array and return the newest non-draft release
/// that directly hosts a `*.iso` asset (preferring `x86_64`).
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

/// Parse `https://kanso-os.pages.dev/release.js` to discover the official R2-hosted ISO.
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

fn resolve_latest_iso_release() -> Result<IsoRelease> {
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
        // Exit code 33 indicates HTTP range resume failed (e.g. server rejected Range or stale .part).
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
            bail!("download failed (curl exit {:?})", retry.code());
        }
        bail!("download failed (curl exit {:?})", status.code());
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
        if command_exists("certutil") {
            let out = run_checked("certutil", &["-hashfile", &path_str, "SHA256"])?;
            for line in out.lines() {
                let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                if is_valid_sha256_hex(&compact) {
                    return Ok(compact.to_ascii_lowercase());
                }
            }
        }
    }

    bail!("no SHA-256 checksum tool found (`sha256sum`, `shasum`, or PowerShell `Get-FileHash`)");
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

    // Resolve expected checksum before starting the large download when a .sha256 URL is given.
    let expected_sha = match (&release.sha256, &release.sha256_url) {
        (Some(hash), _) => Some(hash.clone()),
        (None, Some(sha_url)) => fetch_text_url(sha_url)
            .ok()
            .and_then(|txt| parse_sha256_text(&txt, Some(&release.file_name))),
        (None, None) => None,
    };

    if final_path.is_file() {
        if let Some(ref expected) = expected_sha {
            println!(
                "Found cached {}, verifying checksum...",
                final_path.display()
            );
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
    println!("  Saving to: {}", final_path.display());

    let part_path = paths.iso_dir().join(format!("{}.part", release.file_name));
    download_file_with_progress(&release.iso_url, &part_path)?;

    if let Some(ref expected) = expected_sha {
        println!("Verifying SHA-256 checksum...");
        let actual = compute_sha256(&part_path)?;
        if actual != *expected {
            let _ = fs::remove_file(&part_path);
            bail!(
                "SHA-256 checksum mismatch for {}!\n  expected: {expected}\n  actual:   {actual}\nThe corrupted download was deleted. Please try again.",
                release.file_name
            );
        }
        println!("  [ok] SHA-256 verified ({})", &actual[..12]);
        fs::rename(&part_path, &final_path)?;
        let _ = fs::write(
            sidecar_sha256_path(&final_path),
            format!("{actual}  {}\n", release.file_name),
        );
    } else {
        fs::rename(&part_path, &final_path)?;
        println!("  [warn] No .sha256 checksum was published for this URL; skipped verification.");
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

pub fn detect_qemu_install_plan() -> Option<InstallPlan> {
    #[cfg(target_os = "linux")]
    {
        if command_exists("pacman") {
            return Some(InstallPlan {
                label: "Arch Linux (pacman)".to_string(),
                display_command: "sudo pacman -S --needed qemu-desktop edk2-ovmf".to_string(),
                program: "sudo".to_string(),
                args: vec!["pacman", "-S", "--needed", "qemu-desktop", "edk2-ovmf"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
        if command_exists("apt-get") {
            return Some(InstallPlan {
                label: "Debian / Ubuntu (apt)".to_string(),
                display_command:
                    "sudo apt-get update && sudo apt-get install -y qemu-system-x86 qemu-system-gui qemu-utils ovmf"
                        .to_string(),
                program: "sh".to_string(),
                args: vec![
                    "-c",
                    "sudo apt-get update && sudo apt-get install -y qemu-system-x86 qemu-system-gui qemu-utils ovmf",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
            });
        }
        if command_exists("dnf") {
            return Some(InstallPlan {
                label: "Fedora (dnf)".to_string(),
                display_command:
                    "sudo dnf install -y qemu-system-x86 qemu-ui-gtk qemu-ui-sdl qemu-img edk2-ovmf"
                        .to_string(),
                program: "sudo".to_string(),
                args: vec![
                    "dnf",
                    "install",
                    "-y",
                    "qemu-system-x86",
                    "qemu-ui-gtk",
                    "qemu-ui-sdl",
                    "qemu-img",
                    "edk2-ovmf",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if command_exists("brew") {
            return Some(InstallPlan {
                label: "macOS (Homebrew)".to_string(),
                display_command: "brew install qemu".to_string(),
                program: "brew".to_string(),
                args: vec!["install", "qemu"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            return Some(InstallPlan {
                label: "Windows (winget)".to_string(),
                display_command: "winget install --id SoftwareFreedomConservancy.QEMU --exact"
                    .to_string(),
                program: "winget".to_string(),
                args: vec![
                    "install",
                    "--id",
                    "SoftwareFreedomConservancy.QEMU",
                    "--exact",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
            });
        }
    }

    None
}

fn ensure_vm_dependencies(interactive: bool) -> Result<(PathBuf, PathBuf)> {
    let missing_qemu = !command_exists("qemu-system-x86_64");
    let missing_img = !command_exists("qemu-img");
    let ovmf = find_ovmf_pair();

    if !missing_qemu && !missing_img {
        if let Some(pair) = ovmf {
            return Ok(pair);
        }
    }

    let mut missing_items = Vec::new();
    if missing_qemu {
        missing_items.push("QEMU (qemu-system-x86_64)");
    }
    if missing_img {
        missing_items.push("qemu-img");
    }
    if ovmf.is_none() {
        missing_items.push("UEFI firmware (OVMF / edk2)");
    }

    println!();
    println!("Missing requirement(s): {}", missing_items.join(", "));
    if let Some(plan) = detect_qemu_install_plan() {
        println!("Install command for {}:", plan.label);
        println!("  {}", plan.display_command);
        if interactive && prompt_yes_no("Run this install command now?", false)? {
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
            if command_exists("qemu-system-x86_64") && command_exists("qemu-img") {
                if let Some(pair) = find_ovmf_pair() {
                    println!("  [ok] Required VM tools are ready.");
                    return Ok(pair);
                }
            }
            bail!(
                "install finished, but QEMU or UEFI firmware was not detected in PATH yet. Restart your terminal and run `kanso-try` again."
            );
        }
        bail!(
            "please install the missing tools with:\n  {}\nthen run `kanso-try` again.",
            plan.display_command
        );
    }

    bail!(
        "please install QEMU (with SDL display support) and OVMF/edk2 UEFI firmware, then run `kanso-try` again."
    );
}

fn print_host_notices() {
    match check_kvm_state() {
        HostKvmState::PermissionDenied => {
            println!();
            println!("Note: /dev/kvm exists, but your user cannot access it yet.");
            println!("For full hardware speed, add yourself to the kvm group and log back in:");
            println!("  sudo usermod -aG kvm \"$USER\"");
        }
        HostKvmState::Missing => {
            println!();
            println!("Note: /dev/kvm was not detected. Enable VT-x / AMD-V in BIOS/UEFI for smooth hardware speed.");
        }
        HostKvmState::Available | HostKvmState::NotApplicable => {}
    }
}

pub fn list_saved_vms(paths: &TryPaths) -> Vec<SavedVmSummary> {
    let dir = paths.vms_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut vms = Vec::new();
    for entry in entries.flatten() {
        let meta_path = entry.path().join("vm.json");
        let Ok(raw) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(vm) = serde_json::from_str::<SavedVm>(&raw) else {
            continue;
        };
        let disk_meta = fs::metadata(&vm.disk_path).ok();
        let disk_exists = disk_meta.is_some();
        let actual_disk_bytes = disk_meta.map(|m| m.len()).unwrap_or(0);
        vms.push(SavedVmSummary {
            vm,
            actual_disk_bytes,
            disk_exists,
        });
    }
    vms.sort_by(|a, b| {
        b.vm.last_launched_unix
            .cmp(&a.vm.last_launched_unix)
            .then_with(|| a.vm.name.cmp(&b.vm.name))
    });
    vms
}

fn save_vm_meta(paths: &TryPaths, vm: &SavedVm) -> Result<()> {
    let dir = paths.vm_dir(&vm.name);
    fs::create_dir_all(&dir)?;
    let raw = serde_json::to_string_pretty(vm)? + "\n";
    fs::write(paths.vm_meta_file(&vm.name), raw)?;
    Ok(())
}

fn load_vm_meta(paths: &TryPaths, name: &str) -> Result<Option<SavedVm>> {
    let clean = validate_name(name)?;
    let meta_path = paths.vm_meta_file(&clean);
    if !meta_path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&meta_path)
        .with_context(|| format!("failed to read {}", meta_path.display()))?;
    let vm: SavedVm = serde_json::from_str(&raw)
        .with_context(|| format!("invalid metadata in {}", meta_path.display()))?;
    Ok(Some(vm))
}

struct NewVmSpec<'a> {
    name: &'a str,
    disk_gb: u32,
    ram_mb: u32,
    cpus: u32,
    resolution: &'a str,
    ovmf_vars_src: &'a Path,
    installer_iso: &'a Path,
}

fn create_persistent_vm(paths: &TryPaths, spec: NewVmSpec<'_>) -> Result<SavedVm> {
    let clean = validate_name(spec.name)?;
    let disk_gb = validate_disk_gb(spec.disk_gb)?;
    validate_resolution(spec.resolution)?;

    let vm_dir = paths.vm_dir(&clean);
    fs::create_dir_all(&vm_dir)?;
    let disk_path = vm_dir.join("disk.qcow2");
    let ovmf_vars_path = vm_dir.join("OVMF_VARS.fd");

    run_checked(
        "qemu-img",
        &[
            "create",
            "-f",
            "qcow2",
            &disk_path.display().to_string(),
            &format!("{disk_gb}G"),
        ],
    )?;
    fs::copy(spec.ovmf_vars_src, &ovmf_vars_path)?;

    let ts = now_unix();
    let vm = SavedVm {
        name: clean,
        disk_gb,
        ram_mb: spec.ram_mb,
        cpus: spec.cpus,
        resolution: spec.resolution.to_string(),
        disk_path,
        ovmf_vars_path,
        installer_iso: Some(spec.installer_iso.to_path_buf()),
        installed: false,
        created_unix: ts,
        last_launched_unix: ts,
    };
    save_vm_meta(paths, &vm)?;
    Ok(vm)
}

fn strip_surrounding_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        if (bytes[0] == b'"' && bytes[trimmed.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[trimmed.len() - 1] == b'\'')
        {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}

fn prompt_iso_interactive(paths: &TryPaths) -> Result<PathBuf> {
    let found = discover_isos(paths);
    println!();
    println!("Step 1 — Choose a Kanso OS ISO:");
    if !found.is_empty() {
        for (idx, iso) in found.iter().enumerate() {
            let check_badge = if iso.has_sha256_sidecar {
                " [verified]"
            } else {
                ""
            };
            println!(
                "  [{}] {} ({}) — {}{}",
                idx + 1,
                iso.file_name,
                format_bytes(iso.size_bytes),
                iso.source_label,
                check_badge
            );
        }
    } else {
        println!(
            "  (No kanso-os-*.iso found in {} or {})",
            paths.downloads_dir.display(),
            paths.iso_dir().display()
        );
    }
    println!("  [D] Download the latest official Kanso OS ISO automatically");
    println!("  [P] Enter a custom path to an ISO file");
    println!();

    let default_choice = if found.is_empty() { "D" } else { "1" };
    loop {
        let choice = prompt_line(&format!("Select ISO (default {default_choice}): "))?;
        let effective = if choice.is_empty() {
            default_choice.to_string()
        } else {
            choice
        };

        if effective.eq_ignore_ascii_case("d") {
            let release = resolve_latest_iso_release()?;
            return download_iso_release(paths, &release);
        }
        if effective.eq_ignore_ascii_case("p") {
            let raw = prompt_line("ISO file path: ")?;
            let cleaned = strip_surrounding_quotes(&raw);
            if cleaned.is_empty() {
                println!("Please enter a file path.");
                continue;
            }
            let expanded = expand_tilde(cleaned);
            match fs::canonicalize(&expanded) {
                Ok(abs) if abs.is_file() => return Ok(abs),
                _ => println!("File not found: {}", expanded.display()),
            }
            continue;
        }
        if let Ok(num) = effective.parse::<usize>() {
            if num >= 1 && num <= found.len() {
                return Ok(found[num - 1].path.clone());
            }
        }
        println!("Please enter a valid choice from the list above.");
    }
}

fn prompt_resolution_interactive(default_res: &str) -> Result<String> {
    println!();
    println!("Screen resolution:");
    println!("  [1] 1280x800  (compact laptop)");
    println!("  [2] 1440x900  (recommended crisp default)");
    println!("  [3] 1600x1000 (roomy laptop)");
    println!("  [4] 1920x1080 (Full HD)");
    println!("  [5] Custom WIDTHxHEIGHT");

    loop {
        let choice = prompt_line(&format!("Resolution [1-5] (default {default_res}): "))?;
        match choice.as_str() {
            "" => return Ok(default_res.to_string()),
            "1" => return Ok("1280x800".to_string()),
            "2" => return Ok("1440x900".to_string()),
            "3" => return Ok("1600x1000".to_string()),
            "4" => return Ok("1920x1080".to_string()),
            "5" => {
                let raw = prompt_line("Enter WIDTHxHEIGHT (e.g. 2560x1440): ")?;
                match validate_resolution(&raw) {
                    Ok(_) => return Ok(raw),
                    Err(err) => println!("{err}"),
                }
            }
            other => println!("Invalid choice {:?}. Enter 1-5.", other),
        }
    }
}

fn prompt_disk_gb_interactive() -> Result<u32> {
    println!();
    println!("How much virtual disk space should we reserve? (Default: {DEFAULT_DISK_GB} GB)");
    println!("It is thin-provisioned — it only uses real disk space as files are written inside Kanso OS.");
    loop {
        let raw = prompt_line(&format!(
            "Disk size in GB [{MIN_DISK_GB}-{MAX_DISK_GB}] (default {DEFAULT_DISK_GB}): "
        ))?;
        if raw.is_empty() {
            return Ok(DEFAULT_DISK_GB);
        }
        let stripped = raw
            .trim_end_matches(|c: char| {
                c.eq_ignore_ascii_case(&'g') || c.eq_ignore_ascii_case(&'b')
            })
            .trim();
        match stripped
            .parse::<u32>()
            .ok()
            .and_then(|n| validate_disk_gb(n).ok())
        {
            Some(gb) => return Ok(gb),
            None => println!("Please enter a number between {MIN_DISK_GB} and {MAX_DISK_GB}."),
        }
    }
}

fn run_interactive(paths: &TryPaths) -> Result<()> {
    println!("Try Kanso OS");
    println!("Run Kanso OS safely in a virtual machine — nothing on your main drive changes.");

    let (ovmf_code, ovmf_vars_src) = ensure_vm_dependencies(true)?;
    print_host_notices();

    let saved = list_saved_vms(paths);
    if !saved.is_empty() {
        println!();
        println!("Your saved Kanso OS VMs:");
        for (idx, item) in saved.iter().enumerate() {
            let status = if item.vm.installed {
                "installed"
            } else {
                "installer ready"
            };
            println!(
                "  [{}] {} — {} ({} used of {} GB)",
                idx + 1,
                item.vm.name,
                status,
                format_bytes(item.actual_disk_bytes),
                item.vm.disk_gb
            );
        }
        println!();
        println!("Other options:");
        println!("  [L] Try Live (uses zero permanent disk space)");
        println!("  [N] Install & Keep a new persistent VM");
        println!("  [R] Reset / delete a saved VM");
        println!("  [U] Uninstall kanso-try");
        println!();

        loop {
            let choice = prompt_line("Selection (default 1): ")?;
            let effective = if choice.is_empty() {
                "1".to_string()
            } else {
                choice
            };

            if effective.eq_ignore_ascii_case("l") {
                return launch_live_interactive(paths, &ovmf_code, &ovmf_vars_src);
            }
            if effective.eq_ignore_ascii_case("n") {
                return launch_new_persistent_interactive(paths, &ovmf_code, &ovmf_vars_src);
            }
            if effective.eq_ignore_ascii_case("r") {
                return run_reset(
                    paths,
                    &ResetArgs {
                        name: None,
                        all: false,
                        yes: false,
                    },
                    false,
                );
            }
            if effective.eq_ignore_ascii_case("u") {
                return run_uninstall(
                    paths,
                    &TryUninstallArgs {
                        yes: false,
                        dry_run: false,
                        keep_iso: false,
                        remove_iso: false,
                        keep_deps: false,
                        remove_deps: false,
                        save_log: None,
                    },
                    false,
                );
            }
            if let Ok(num) = effective.parse::<usize>() {
                if num >= 1 && num <= saved.len() {
                    let vm = saved[num - 1].vm.clone();
                    return launch_saved_vm(paths, vm, &ovmf_code, None, false, false, true);
                }
            }
            println!("Please enter a valid choice from the menu.");
        }
    }

    let iso = prompt_iso_interactive(paths)?;
    println!();
    println!("Step 2 — Choose how to run Kanso OS:");
    println!(
        "  [1] Try Live       — Boot straight into the live desktop (zero permanent disk space)"
    );
    println!("  [2] Install & Keep — Create a persistent VM so your apps and settings stay saved");
    println!();

    loop {
        let mode = prompt_line("Mode [1/2] (default 1): ")?;
        match mode.as_str() {
            "" | "1" => {
                let ram_mb = recommended_try_ram_mb(host_ram_mb());
                let cpus = recommended_try_cpus(host_cpus());
                return launch_live(
                    &ovmf_code,
                    &ovmf_vars_src,
                    &iso,
                    ram_mb,
                    cpus,
                    DEFAULT_RESOLUTION,
                    false,
                    false,
                );
            }
            "2" => {
                let disk_gb = prompt_disk_gb_interactive()?;
                let resolution = prompt_resolution_interactive(DEFAULT_RESOLUTION)?;
                let ram_mb = recommended_try_ram_mb(host_ram_mb());
                let cpus = recommended_try_cpus(host_cpus());
                let vm = create_persistent_vm(
                    paths,
                    NewVmSpec {
                        name: DEFAULT_VM_NAME,
                        disk_gb,
                        ram_mb,
                        cpus,
                        resolution: &resolution,
                        ovmf_vars_src: &ovmf_vars_src,
                        installer_iso: &iso,
                    },
                )?;
                return launch_saved_vm(paths, vm, &ovmf_code, Some(&iso), false, false, true);
            }
            other => println!("Invalid choice {:?}. Enter 1 or 2.", other),
        }
    }
}

fn launch_live_interactive(paths: &TryPaths, ovmf_code: &Path, ovmf_vars_src: &Path) -> Result<()> {
    let iso = prompt_iso_interactive(paths)?;
    let ram_mb = recommended_try_ram_mb(host_ram_mb());
    let cpus = recommended_try_cpus(host_cpus());
    launch_live(
        ovmf_code,
        ovmf_vars_src,
        &iso,
        ram_mb,
        cpus,
        DEFAULT_RESOLUTION,
        false,
        false,
    )
}

fn launch_new_persistent_interactive(
    paths: &TryPaths,
    ovmf_code: &Path,
    ovmf_vars_src: &Path,
) -> Result<()> {
    let iso = prompt_iso_interactive(paths)?;
    let name = loop {
        let raw = prompt_line(&format!("Name for this VM (default {DEFAULT_VM_NAME}): "))?;
        let candidate = if raw.is_empty() {
            DEFAULT_VM_NAME.to_string()
        } else {
            raw
        };
        match validate_name(&candidate) {
            Ok(clean) => {
                if paths.vm_meta_file(&clean).is_file() {
                    println!("A VM named `{clean}` already exists. Choose a different name or reset it first.");
                    continue;
                }
                break clean;
            }
            Err(err) => println!("{err}"),
        }
    };
    let disk_gb = prompt_disk_gb_interactive()?;
    let resolution = prompt_resolution_interactive(DEFAULT_RESOLUTION)?;
    let ram_mb = recommended_try_ram_mb(host_ram_mb());
    let cpus = recommended_try_cpus(host_cpus());
    let vm = create_persistent_vm(
        paths,
        NewVmSpec {
            name: &name,
            disk_gb,
            ram_mb,
            cpus,
            resolution: &resolution,
            ovmf_vars_src,
            installer_iso: &iso,
        },
    )?;
    launch_saved_vm(paths, vm, ovmf_code, Some(&iso), false, false, true)
}

fn resolve_iso_for_start(paths: &TryPaths, args: &StartArgs) -> Result<PathBuf> {
    if let Some(ref iso) = args.iso {
        let expanded = expand_tilde(&iso.display().to_string());
        return fs::canonicalize(&expanded)
            .with_context(|| format!("ISO file not found: {}", expanded.display()));
    }
    if let Some(ref url) = args.iso_url {
        return download_from_direct_url(paths, url);
    }
    if args.yes {
        let found = discover_isos(paths);
        if let Some(first) = found.first() {
            return Ok(first.path.clone());
        }
        let release = resolve_latest_iso_release()?;
        return download_iso_release(paths, &release);
    }
    prompt_iso_interactive(paths)
}

fn run_start(paths: &TryPaths, args: &StartArgs, json: bool) -> Result<()> {
    let interactive = !args.yes && !json && !args.dry_run;
    let (ovmf_code, ovmf_vars_src) = if args.dry_run {
        find_ovmf_pair()
            .unwrap_or_else(|| (PathBuf::from("OVMF_CODE.fd"), PathBuf::from("OVMF_VARS.fd")))
    } else {
        ensure_vm_dependencies(interactive)?
    };

    if !json {
        print_host_notices();
    }

    let ram_mb = args
        .ram_mb
        .unwrap_or_else(|| recommended_try_ram_mb(host_ram_mb()));
    let cpus = args
        .cpus
        .unwrap_or_else(|| recommended_try_cpus(host_cpus()));
    let resolution = args
        .resolution
        .clone()
        .unwrap_or_else(|| DEFAULT_RESOLUTION.to_string());
    validate_resolution(&resolution)?;

    if args.live {
        let iso = resolve_iso_for_start(paths, args)?;
        return launch_live(
            &ovmf_code,
            &ovmf_vars_src,
            &iso,
            ram_mb,
            cpus,
            &resolution,
            args.fullscreen,
            args.dry_run,
        );
    }

    let vm_name = validate_name(args.vm.as_deref().unwrap_or(DEFAULT_VM_NAME))?;
    if let Some(mut existing) = load_vm_meta(paths, &vm_name)? {
        if !args.install {
            if args.ram_mb.is_some() {
                existing.ram_mb = ram_mb;
            }
            if args.cpus.is_some() {
                existing.cpus = cpus;
            }
            if args.resolution.is_some() {
                existing.resolution = resolution;
            }
            let override_iso = if args.iso.is_some() || args.iso_url.is_some() {
                Some(resolve_iso_for_start(paths, args)?)
            } else {
                None
            };
            return launch_saved_vm(
                paths,
                existing,
                &ovmf_code,
                override_iso.as_deref(),
                args.fullscreen,
                args.dry_run,
                interactive,
            );
        }
        bail!(
            "persistent VM `{vm_name}` already exists. Run `kanso-try start --vm {vm_name}` to launch it, or `kanso-try reset {vm_name}` to start over."
        );
    }

    if args.install || args.disk_gb.is_some() || args.vm.is_some() {
        let iso = resolve_iso_for_start(paths, args)?;
        let disk_gb = if let Some(gb) = args.disk_gb {
            validate_disk_gb(gb)?
        } else if interactive {
            prompt_disk_gb_interactive()?
        } else {
            DEFAULT_DISK_GB
        };
        if args.dry_run {
            let (width, height) = validate_resolution(&resolution)?;
            let spec = QemuLaunchSpec {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                kvm_available: check_kvm_state() == HostKvmState::Available,
                title: format!("Kanso OS - {vm_name}"),
                cpus,
                ram_mb,
                width,
                height,
                ovmf_code,
                ovmf_vars: paths.vm_dir(&vm_name).join("OVMF_VARS.fd"),
                disk_path: Some(paths.vm_dir(&vm_name).join("disk.qcow2")),
                iso_path: Some(iso),
                boot_iso_first: false,
                fullscreen: args.fullscreen,
            };
            print_dry_run(&spec);
            return Ok(());
        }
        let vm = create_persistent_vm(
            paths,
            NewVmSpec {
                name: &vm_name,
                disk_gb,
                ram_mb,
                cpus,
                resolution: &resolution,
                ovmf_vars_src: &ovmf_vars_src,
                installer_iso: &iso,
            },
        )?;
        return launch_saved_vm(
            paths,
            vm,
            &ovmf_code,
            Some(&iso),
            args.fullscreen,
            false,
            interactive,
        );
    }

    // No mode flag passed: default to Live mode when --iso/--yes is supplied.
    let iso = resolve_iso_for_start(paths, args)?;
    launch_live(
        &ovmf_code,
        &ovmf_vars_src,
        &iso,
        ram_mb,
        cpus,
        &resolution,
        args.fullscreen,
        args.dry_run,
    )
}

struct EphemeralDir(PathBuf);

impl EphemeralDir {
    fn create(prefix: &str) -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create temporary folder {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for EphemeralDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_live(
    ovmf_code: &Path,
    ovmf_vars_src: &Path,
    iso: &Path,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
    fullscreen: bool,
    dry_run: bool,
) -> Result<()> {
    let (width, height) = validate_resolution(resolution)?;

    // Ephemeral directory holds a temporary copy of OVMF_VARS.fd so zero permanent disk state remains.
    let tmp_dir = if dry_run {
        None
    } else {
        Some(EphemeralDir::create("kanso-try-live-")?)
    };
    let vars_copy = match &tmp_dir {
        Some(dir) => {
            let p = dir.path().join("OVMF_VARS.fd");
            fs::copy(ovmf_vars_src, &p)?;
            p
        }
        None => ovmf_vars_src.to_path_buf(),
    };

    let spec = QemuLaunchSpec {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        kvm_available: check_kvm_state() == HostKvmState::Available,
        title: "Kanso OS (Live)".to_string(),
        cpus,
        ram_mb,
        width,
        height,
        ovmf_code: ovmf_code.to_path_buf(),
        ovmf_vars: vars_copy,
        disk_path: None,
        iso_path: Some(iso.to_path_buf()),
        boot_iso_first: true,
        fullscreen,
    };

    if dry_run {
        print_dry_run(&spec);
        return Ok(());
    }

    println!();
    println!("Starting Kanso OS Live (zero permanent disk space):");
    print_friendly_launch_summary(&spec, None);
    exec_qemu(&spec)?;
    println!();
    println!("Live session ended.");
    println!("Run `kanso-try` in your terminal anytime to launch again (or `kanso-try uninstall` to remove).");
    Ok(())
}

fn launch_saved_vm(
    paths: &TryPaths,
    mut vm: SavedVm,
    ovmf_code: &Path,
    override_iso: Option<&Path>,
    fullscreen: bool,
    dry_run: bool,
    interactive: bool,
) -> Result<()> {
    let (width, height) = validate_resolution(&vm.resolution)?;
    let (iso_path, boot_iso_first) = if let Some(iso) = override_iso {
        (Some(iso.to_path_buf()), vm.installed)
    } else if !vm.installed {
        (vm.installer_iso.clone().filter(|p| p.is_file()), false)
    } else {
        (None, false)
    };

    if !vm.installed && iso_path.is_none() {
        bail!(
            "VM `{}` has not finished installing yet, and its installer ISO is no longer available. Pass `--iso <path>` or run `kanso-try reset {}`.",
            vm.name,
            vm.name
        );
    }

    let spec = QemuLaunchSpec {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        kvm_available: check_kvm_state() == HostKvmState::Available,
        title: format!("Kanso OS - {}", vm.name),
        cpus: vm.cpus,
        ram_mb: vm.ram_mb,
        width,
        height,
        ovmf_code: ovmf_code.to_path_buf(),
        ovmf_vars: vm.ovmf_vars_path.clone(),
        disk_path: Some(vm.disk_path.clone()),
        iso_path: iso_path.clone(),
        boot_iso_first,
        fullscreen,
    };

    if dry_run {
        print_dry_run(&spec);
        return Ok(());
    }

    vm.last_launched_unix = now_unix();
    save_vm_meta(paths, &vm)?;

    let actual_bytes = fs::metadata(&vm.disk_path).map(|m| m.len()).unwrap_or(0);
    println!();
    println!("Starting Kanso OS (`{}`):", vm.name);
    print_friendly_launch_summary(
        &spec,
        Some(&format!(
            "{} used of {} GB (thin-provisioned)",
            format_bytes(actual_bytes),
            vm.disk_gb
        )),
    );
    if !vm.installed {
        println!("Tip: Run the Kanso OS installer inside the window. After installation finishes and you reboot, Kanso OS will start from the virtual disk.");
    }

    exec_qemu(&spec)?;

    if !vm.installed && interactive {
        let disk_bytes_after = fs::metadata(&vm.disk_path).map(|m| m.len()).unwrap_or(0);
        let looks_installed = disk_bytes_after > 500 * 1024 * 1024;
        println!();
        if prompt_yes_no(
            "Did you finish installing Kanso OS? Detach the installer ISO so next time boots straight into your system?",
            looks_installed,
        )? {
            vm.installed = true;
            save_vm_meta(paths, &vm)?;
            println!(
                "Saved! Anytime you want to open `{}`, just run `kanso-try` in your terminal (or `kanso-try start --vm {}`).",
                vm.name, vm.name
            );
        } else {
            println!(
                "Keeping the installer ISO attached. Run `kanso-try` anytime in your terminal to pick up where you left off."
            );
        }
    } else {
        println!();
        println!(
            "Kanso OS (`{}`) closed. Run `kanso-try` anytime in your terminal to boot back into it.",
            vm.name
        );
    }

    Ok(())
}

fn print_friendly_launch_summary(spec: &QemuLaunchSpec, storage_label: Option<&str>) {
    let display_label = if spec.os == "linux" {
        "GTK window"
    } else {
        "SDL window"
    };
    println!(
        "  Memory & CPU: {} GB RAM, {} CPU cores",
        spec.ram_mb / 1024,
        spec.cpus
    );
    println!(
        "  Display:      {}x{} ({display_label})",
        spec.width, spec.height
    );
    if let Some(storage) = storage_label {
        println!("  Storage:      {storage}");
    } else {
        println!("  Storage:      None (live session)");
    }
    println!("  Audio:        Enabled");
    if spec.os == "linux" {
        println!("  Fullscreen:   Ctrl+Alt+F (or View -> Full Screen)");
        println!(
            "  OS hotkeys:   Ctrl+Alt+G sends Super/OS keys into Kanso OS (press again to release)"
        );
    } else {
        println!("  Fullscreen:   Ctrl+Alt+F");
        println!("  OS hotkeys:   Ctrl+Alt+G toggles keyboard grab for VM shortcuts");
    }
}

fn print_dry_run(spec: &QemuLaunchSpec) {
    let (args, warnings) = build_qemu_args(spec);
    for w in warnings {
        println!("warning: {w}");
    }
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
    println!("Dry run — QEMU command that would be executed:");
    println!("qemu-system-x86_64 {rendered}");
}

fn exec_qemu(spec: &QemuLaunchSpec) -> Result<()> {
    let (args, warnings) = build_qemu_args(spec);
    for w in warnings {
        println!("Note: {w}");
    }

    let status = Command::new("qemu-system-x86_64")
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to launch qemu-system-x86_64")?;

    if !status.success() {
        if cfg!(target_os = "windows") {
            eprintln!("Hint: If acceleration failed on Windows, enable \"Windows Hypervisor Platform\" in Windows Features and reboot.");
        } else if cfg!(target_os = "linux") {
            eprintln!("Hint: If the QEMU GTK display is unavailable, install `qemu-desktop` (Arch), `qemu-system-gui` (Debian/Ubuntu), or `qemu-ui-gtk` (Fedora).");
        }
        bail!("Kanso OS VM exited with status {:?}", status.code());
    }
    Ok(())
}

fn run_list(paths: &TryPaths, json: bool) -> Result<()> {
    let vms = list_saved_vms(paths);
    let isos = discover_isos(paths);
    let output = TryListOutput {
        vms,
        isos,
        iso_cache_dir: paths.iso_dir().display().to_string(),
    };

    if json {
        return print_json(&output);
    }

    println!("Saved Kanso OS VMs:");
    if output.vms.is_empty() {
        println!("  (none — run `kanso-try` to try live or install one)");
    } else {
        for item in &output.vms {
            let state = if item.vm.installed {
                "installed"
            } else {
                "installer pending"
            };
            println!(
                "  - {} [{}] — {} used of {} GB ({} MB RAM, {} CPUs, {})",
                item.vm.name,
                state,
                format_bytes(item.actual_disk_bytes),
                item.vm.disk_gb,
                item.vm.ram_mb,
                item.vm.cpus,
                item.vm.resolution
            );
        }
    }

    println!();
    println!("Discovered Kanso OS ISOs:");
    if output.isos.is_empty() {
        println!(
            "  (none in {} or {})",
            paths.downloads_dir.display(),
            paths.iso_dir().display()
        );
    } else {
        for iso in &output.isos {
            let verified = if iso.has_sha256_sidecar {
                " [verified]"
            } else {
                ""
            };
            println!(
                "  - {} ({}) — {}{}",
                iso.path.display(),
                format_bytes(iso.size_bytes),
                iso.source_label,
                verified
            );
        }
    }

    Ok(())
}

fn run_reset(paths: &TryPaths, args: &ResetArgs, json: bool) -> Result<()> {
    let saved = list_saved_vms(paths);
    if saved.is_empty() {
        if json {
            return print_json(&serde_json::json!({ "removed": [] }));
        }
        println!("No saved Kanso OS VMs to reset.");
        return Ok(());
    }

    let targets: Vec<SavedVmSummary> = if args.all {
        saved
    } else if let Some(ref name) = args.name {
        let clean = validate_name(name)?;
        match saved.into_iter().find(|s| s.vm.name == clean) {
            Some(found) => vec![found],
            None => bail!("no saved VM named `{clean}` (run `kanso-try list` to see saved VMs)"),
        }
    } else if args.yes || json {
        bail!("specify a VM name or `--all` when running non-interactively");
    } else {
        println!("Which saved VM should be deleted?");
        for (idx, item) in saved.iter().enumerate() {
            println!(
                "  [{}] {} ({} used of {} GB)",
                idx + 1,
                item.vm.name,
                format_bytes(item.actual_disk_bytes),
                item.vm.disk_gb
            );
        }
        let choice = prompt_line("VM number (or blank to cancel): ")?;
        if choice.is_empty() {
            println!("Reset cancelled.");
            return Ok(());
        }
        let idx: usize = choice
            .parse()
            .ok()
            .filter(|&n| n >= 1 && n <= saved.len())
            .context("invalid selection")?;
        vec![saved[idx - 1].clone()]
    };

    if !args.yes && !json {
        println!("This will permanently delete:");
        for item in &targets {
            println!(
                "  - {} ({})",
                item.vm.name,
                paths.vm_dir(&item.vm.name).display()
            );
        }
        if !prompt_yes_no("Proceed with deleting the selected VM(s)?", false)? {
            println!("Reset cancelled.");
            return Ok(());
        }
    }

    let mut removed = Vec::new();
    for item in targets {
        let dir = paths.vm_dir(&item.vm.name);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        if !json {
            println!("Deleted VM `{}`.", item.vm.name);
        }
        removed.push(item.vm.name);
    }

    if json {
        return print_json(&serde_json::json!({ "removed": removed }));
    }
    Ok(())
}

pub fn uninstall_with_paths(
    paths: &TryPaths,
    args: &TryUninstallArgs,
    json: bool,
    interactive: bool,
) -> Result<TryUninstallSummary> {
    let saved_vms = list_saved_vms(paths);
    let cached_isos = discover_isos_in_dirs(&[(paths.iso_dir(), "kanso-try cache")]);
    let iso_bytes: u64 = cached_isos.iter().map(|i| i.size_bytes).sum();
    let installed_bin = paths.installed_bin();

    if interactive && !args.yes && !args.dry_run && !json {
        println!("This will remove Kanso OS Try (`kanso-try`) data from your system:");
        for item in &saved_vms {
            println!(
                "  - VM `{}` ({})",
                item.vm.name,
                format_bytes(item.actual_disk_bytes)
            );
        }
        if paths.config_dir.exists() {
            println!("  - {}", paths.config_dir.display());
        }
        if paths.vms_dir().exists() {
            println!("  - {}", paths.vms_dir().display());
        }
        if installed_bin.exists() {
            println!("  - {}", installed_bin.display());
        }
        if !cached_isos.is_empty() {
            println!(
                "  - Optional: {} downloaded ISO file(s) ({}) in {}",
                cached_isos.len(),
                format_bytes(iso_bytes),
                paths.iso_dir().display()
            );
        }
        if !prompt_yes_no("Proceed with uninstalling kanso-try?", false)? {
            println!("Uninstall cancelled.");
            return Ok(TryUninstallSummary {
                dry_run: args.dry_run,
                removed_vms: Vec::new(),
                removed_isos: Vec::new(),
                kept_isos: Vec::new(),
                removed_paths: Vec::new(),
                qemu_uninstall_attempted: false,
                actions: Vec::new(),
                saved_log: None,
            });
        }
    }

    let remove_isos = if cached_isos.is_empty() {
        false
    } else if args.remove_iso {
        true
    } else if args.keep_iso || args.dry_run {
        // Under --dry-run without --keep-iso, show ISOs as would-be-removed only when opted in;
        // otherwise explicitly report them in kept_isos / optional line.
        false
    } else if interactive && !args.yes && !json {
        prompt_yes_no(
            &format!(
                "Also delete downloaded Kanso OS ISO file(s) ({})?",
                format_bytes(iso_bytes)
            ),
            false,
        )?
    } else {
        false
    };

    let mut summary = TryUninstallSummary {
        dry_run: args.dry_run,
        removed_vms: Vec::new(),
        removed_isos: Vec::new(),
        kept_isos: Vec::new(),
        removed_paths: Vec::new(),
        qemu_uninstall_attempted: false,
        actions: Vec::new(),
        saved_log: None,
    };

    let prefix = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };

    // 1. Saved persistent VMs
    for item in saved_vms {
        let dir = paths.vm_dir(&item.vm.name);
        if dir.exists() {
            if !args.dry_run {
                let _ = fs::remove_dir_all(&dir);
            }
            record_uninstall_action(
                &mut summary.actions,
                format!("{prefix} VM {} ({})", item.vm.name, dir.display()),
                json,
            );
            summary.removed_vms.push(item.vm.name);
            summary.removed_paths.push(dir.display().to_string());
        }
    }

    // 2. Remove remaining vms/ dir, config dir, and non-iso cache entries
    for p in [paths.vms_dir(), paths.config_dir.clone()] {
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
        record_uninstall_action(
            &mut summary.actions,
            format!("{prefix} {kind} {}", p.display()),
            json,
        );
        summary.removed_paths.push(p.display().to_string());
    }

    // Remove any leftover cache entries except iso/ (handled explicitly below).
    if let Ok(entries) = fs::read_dir(&paths.cache_dir) {
        let iso_dir = paths.iso_dir();
        let vms_dir = paths.vms_dir();
        for entry in entries.flatten() {
            let p = entry.path();
            if p == iso_dir || p == vms_dir {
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
            record_uninstall_action(
                &mut summary.actions,
                format!("{prefix} {kind} {}", p.display()),
                json,
            );
            summary.removed_paths.push(p.display().to_string());
        }
    }

    // 3. Downloaded ISOs (optional)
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
        let iso_dir = paths.iso_dir();
        if iso_dir.exists() {
            if !args.dry_run {
                let _ = fs::remove_dir_all(&iso_dir);
            }
            record_uninstall_action(
                &mut summary.actions,
                format!("{prefix} dir {}", iso_dir.display()),
                json,
            );
            summary.removed_paths.push(iso_dir.display().to_string());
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

    // Remove cache_dir itself when removing ISOs or when no ISOs remain.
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

    // 4. Installed binary
    if installed_bin.exists() {
        if !args.dry_run {
            let _ = fs::remove_file(&installed_bin);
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

    // 5. Optional QEMU removal prompt — offered even if QEMU was already present before kanso-try.
    if let Some(qemu_plan) = detect_qemu_removal_plan() {
        if !args.keep_deps && !args.dry_run {
            let should_remove = if args.remove_deps {
                true
            } else if !interactive || args.yes || json {
                false
            } else {
                println!();
                println!(
                    "Detected {} on your system (whether installed for kanso-try or already present beforehand):",
                    qemu_plan.label
                );
                println!("  {}", qemu_plan.command.join(" "));
                prompt_yes_no(
                    "Do you also want to uninstall QEMU from your system?",
                    false,
                )?
            };

            if should_remove {
                summary.qemu_uninstall_attempted = true;
                let cmd_line = qemu_plan.command.join(" ");
                record_uninstall_action(
                    &mut summary.actions,
                    format!(
                        "ran dependency uninstall ({}): {}",
                        qemu_plan.label, cmd_line
                    ),
                    json,
                );
                if let Some((prog, rest)) = qemu_plan.command.split_first() {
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

    // 6. Optional uninstall log export
    if let Some(ref log_path) = args.save_log {
        write_audit_log("kanso-try", log_path, summary.dry_run, &summary.actions)?;
        summary.saved_log = Some(log_path.display().to_string());
    } else if interactive && !args.dry_run && !args.yes && !json && !summary.actions.is_empty() {
        println!();
        if prompt_yes_no("Save the uninstall log to a file?", false)? {
            let default_log = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("kanso-try-uninstall.log");
            let entered = prompt_line(&format!("Log file path [{}]: ", default_log.display()))?;
            let dest = if entered.is_empty() {
                default_log
            } else {
                expand_tilde(&entered)
            };
            write_audit_log("kanso-try", &dest, summary.dry_run, &summary.actions)?;
            println!("Saved uninstall log to {}", dest.display());
            summary.saved_log = Some(dest.display().to_string());
        }
    }

    Ok(summary)
}

fn run_uninstall(paths: &TryPaths, args: &TryUninstallArgs, json: bool) -> Result<()> {
    let summary = uninstall_with_paths(paths, args, json, !json)?;
    if json {
        return print_json(&summary);
    }

    if args.dry_run {
        println!("Dry run complete. No files were removed.");
    } else if !summary.actions.is_empty() {
        println!("kanso-try has been cleanly uninstalled.");
        let installed_bin = paths.installed_bin();
        if cfg!(windows) && installed_bin.exists() {
            println!(
                "Note: Windows locks running executables. Delete {} manually after this command exits.",
                installed_bin.display()
            );
        }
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

    fn sample_spec(os: &str, arch: &str, kvm: bool) -> QemuLaunchSpec {
        QemuLaunchSpec {
            os: os.to_string(),
            arch: arch.to_string(),
            kvm_available: kvm,
            title: "Kanso OS (Live)".to_string(),
            cpus: 4,
            ram_mb: 4096,
            width: 1440,
            height: 900,
            ovmf_code: PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
            ovmf_vars: PathBuf::from("/tmp/OVMF_VARS.fd"),
            disk_path: None,
            iso_path: Some(PathBuf::from("/tmp/kanso-os-0.1.0-beta.2-x86_64.iso")),
            boot_iso_first: true,
            fullscreen: false,
        }
    }

    #[test]
    fn qemu_args_have_seamless_mouse_safe_gpu_and_audio() {
        let (args, warnings) = build_qemu_args(&sample_spec("linux", "x86_64", true));
        assert!(warnings.is_empty());

        // Hardware acceleration on Linux KVM
        assert!(args.contains(&"-enable-kvm".to_string()));
        assert!(args.windows(2).any(|w| w == ["-machine", "q35,accel=kvm"]));
        assert!(args.windows(2).any(|w| w == ["-cpu", "host"]));

        // Seamless pointer + USB keyboard
        assert!(args.windows(2).any(|w| w == ["-device", "usb-ehci"]));
        assert!(args.windows(2).any(|w| w == ["-device", "usb-tablet"]));
        assert!(args.windows(2).any(|w| w == ["-device", "usb-kbd"]));

        // Crisp native aspect ratio & Intel i915-safe graphics (NEVER virtio-vga-gl or gtk,gl=on)
        assert!(args
            .windows(2)
            .any(|w| w == ["-device", "virtio-vga,edid=on,xres=1440,yres=900"]));
        assert!(args.windows(2).any(|w| w == ["-vga", "none"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-display", "gtk,gl=off,zoom-to-fit=on"]));
        assert!(!args.iter().any(|a| a.contains("virtio-vga-gl")));
        assert!(!args.iter().any(|a| a.contains("gtk,gl=on")));
        assert!(!args.iter().any(|a| a.contains("gl=on")));

        // Fullscreen flag on Linux sets full-screen=on on GTK display
        let mut fs_spec = sample_spec("linux", "x86_64", true);
        fs_spec.fullscreen = true;
        let (fs_args, _) = build_qemu_args(&fs_spec);
        assert!(fs_args
            .windows(2)
            .any(|w| w == ["-display", "gtk,gl=off,zoom-to-fit=on,full-screen=on"]));

        // Working audio
        assert!(args.windows(2).any(|w| w == ["-device", "ich9-intel-hda"]));
        assert!(args.windows(2).any(|w| w == ["-device", "hda-duplex"]));

        // Live mode uses zero disk drive
        assert!(!args.iter().any(|a| a.contains("format=qcow2")));
        assert!(args.windows(2).any(|w| w == ["-boot", "order=d"]));
    }

    #[test]
    fn qemu_args_windows_whpx_and_macos_presets() {
        let (win_args, win_warn) = build_qemu_args(&sample_spec("windows", "x86_64", false));
        assert!(win_warn.is_empty());
        assert!(win_args
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=whpx"]));
        assert!(win_args
            .windows(2)
            .any(|w| w == ["-cpu", "max,l3-cache=off"]));
        assert!(win_args.windows(2).any(|w| w == ["-display", "sdl"]));
        assert!(!win_args.iter().any(|a| a.contains("virtio-vga-gl")));

        let mut win_fs = sample_spec("windows", "x86_64", false);
        win_fs.fullscreen = true;
        let (win_fs_args, _) = build_qemu_args(&win_fs);
        assert!(win_fs_args.contains(&"-full-screen".to_string()));

        let (intel_mac, intel_warn) = build_qemu_args(&sample_spec("macos", "x86_64", false));
        assert!(intel_warn.is_empty());
        assert!(intel_mac
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=hvf"]));

        let (arm_mac, arm_warn) = build_qemu_args(&sample_spec("macos", "aarch64", false));
        assert!(!arm_warn.is_empty());
        assert!(arm_warn[0].contains("Apple Silicon"));
        assert!(arm_mac
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=tcg"]));
    }

    #[test]
    fn qemu_args_persistent_install_and_relaunch() {
        let mut install_spec = sample_spec("linux", "x86_64", true);
        install_spec.disk_path = Some(PathBuf::from("/tmp/kanso-os/disk.qcow2"));
        install_spec.boot_iso_first = false;
        let (install_args, _) = build_qemu_args(&install_spec);
        assert!(install_args
            .windows(2)
            .any(|w| w == ["-boot", "order=cd,menu=on"]));
        assert!(install_args
            .iter()
            .any(|a| a.contains("format=qcow2,discard=unmap")));
        assert!(install_args.contains(&"-cdrom".to_string()));

        install_spec.iso_path = None;
        let (relaunch_args, _) = build_qemu_args(&install_spec);
        assert!(relaunch_args
            .windows(2)
            .any(|w| w == ["-boot", "order=c,menu=on"]));
        assert!(!relaunch_args.contains(&"-cdrom".to_string()));
    }

    #[test]
    fn discovers_and_deduplicates_kanso_isos() {
        let tmp = tempfile::tempdir().unwrap();
        let downloads = tmp.path().join("Downloads");
        let cache = tmp.path().join("iso");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let iso1 = downloads.join("kanso-os-0.1.0-beta.1-x86_64.iso");
        let iso2 = cache.join("kanso-os-0.1.0-beta.2-x86_64.iso");
        let unrelated = downloads.join("ubuntu-24.04.iso");
        fs::write(&iso1, b"beta1").unwrap();
        fs::write(&iso2, b"beta2").unwrap();
        fs::write(sidecar_sha256_path(&iso2), b"abc").unwrap();
        fs::write(&unrelated, b"other").unwrap();

        let found = discover_isos_in_dirs(&[
            (downloads.clone(), "Downloads"),
            (downloads, "Downloads-dup"),
            (cache, "kanso-try cache"),
        ]);

        assert_eq!(found.len(), 2);
        let names: HashSet<&str> = found.iter().map(|i| i.file_name.as_str()).collect();
        assert!(names.contains("kanso-os-0.1.0-beta.1-x86_64.iso"));
        assert!(names.contains("kanso-os-0.1.0-beta.2-x86_64.iso"));
        let beta2 = found
            .iter()
            .find(|i| i.file_name.contains("beta.2"))
            .unwrap();
        assert!(beta2.has_sha256_sidecar);
    }

    #[test]
    fn parses_pages_release_js_and_github_releases() {
        let js = r#"
window.kansoRelease = {
  url: new URL("/download/kanso-os-0.1.0-beta.1-x86_64.iso", location.href).href,
  sha256: "8b590f391fed4ae3457ca14eb4c6aa0a48d987d087ba74c448b635b9eb0e5b24",
  version: "0.1.0-beta.1",
  size: "5.44 GB",
};
"#;
        let parsed = parse_pages_release_js(js, PAGES_ORIGIN).unwrap();
        assert_eq!(
            parsed.iso_url,
            "https://kanso-os.pages.dev/download/kanso-os-0.1.0-beta.1-x86_64.iso"
        );
        assert_eq!(
            parsed.sha256.as_deref(),
            Some("8b590f391fed4ae3457ca14eb4c6aa0a48d987d087ba74c448b635b9eb0e5b24")
        );
        assert_eq!(parsed.version, "0.1.0-beta.1");
        assert_eq!(parsed.size_label.as_deref(), Some("5.44 GB"));

        let gh = serde_json::json!([
            {
                "tag_name": "v0.2.0",
                "draft": false,
                "assets": [
                    {
                        "name": "kanso-os-0.2.0-x86_64.iso",
                        "size": 5_000_000_000u64,
                        "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso"
                    },
                    {
                        "name": "kanso-os-0.2.0-x86_64.iso.sha256",
                        "size": 96u64,
                        "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso.sha256"
                    }
                ]
            }
        ])
        .to_string();
        let gh_rel = parse_github_releases_json(&gh).unwrap();
        assert_eq!(gh_rel.version, "0.2.0");
        assert_eq!(gh_rel.file_name, "kanso-os-0.2.0-x86_64.iso");
        assert!(gh_rel.sha256_url.is_some());

        // Release with only packages + .sha256 (no .iso asset) returns None so we fall back to pages.dev
        let no_iso = serde_json::json!([
            {
                "tag_name": "v0.1.0-beta.2",
                "draft": false,
                "assets": [
                    {
                        "name": "kanso-os-0.1.0-beta.2-x86_64.iso.sha256",
                        "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.1.0-beta.2/kanso-os-0.1.0-beta.2-x86_64.iso.sha256"
                    }
                ]
            }
        ])
        .to_string();
        assert!(parse_github_releases_json(&no_iso).is_none());
    }

    #[test]
    fn parses_sha256_formats_and_validates_disk_sizes() {
        let sum = "dab2fbc7b315fd1108bf4b9cb605693d2bd6affcb6bf9c61205020198e7f8c33";
        let text = format!("{sum}  kanso-os-0.1.0-beta.2-x86_64.iso\n");
        assert_eq!(
            parse_sha256_text(&text, Some("kanso-os-0.1.0-beta.2-x86_64.iso")).as_deref(),
            Some(sum)
        );
        assert_eq!(parse_sha256_text(sum, None).as_deref(), Some(sum));
        assert!(parse_sha256_text("not-a-hash file.iso", None).is_none());

        assert_eq!(validate_disk_gb(25).unwrap(), 25);
        assert!(validate_disk_gb(5).is_err());
        assert!(validate_disk_gb(1000).is_err());

        assert_eq!(recommended_try_ram_mb(Some(32768)), 8192);
        assert_eq!(recommended_try_ram_mb(Some(16384)), 6144);
        assert_eq!(recommended_try_ram_mb(Some(8192)), 4096);
        assert_eq!(recommended_try_ram_mb(Some(4096)), 2048);
        assert_eq!(recommended_try_ram_mb(None), 4096);
    }

    #[test]
    fn uninstall_dry_run_and_keep_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = TryPaths {
            config_dir: tmp.path().join("cfg"),
            cache_dir: tmp.path().join("cache"),
            bin_dir: tmp.path().join("bin"),
            downloads_dir: tmp.path().join("Downloads"),
        };
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::create_dir_all(paths.iso_dir()).unwrap();
        fs::create_dir_all(paths.vm_dir("kanso-os")).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();

        let iso = paths.iso_dir().join("kanso-os-0.1.0-beta.2-x86_64.iso");
        fs::write(&iso, b"iso-bytes").unwrap();
        fs::write(paths.installed_bin(), b"bin").unwrap();
        let vm = SavedVm {
            name: "kanso-os".into(),
            disk_gb: 25,
            ram_mb: 4096,
            cpus: 4,
            resolution: "1440x900".into(),
            disk_path: paths.vm_dir("kanso-os").join("disk.qcow2"),
            ovmf_vars_path: paths.vm_dir("kanso-os").join("OVMF_VARS.fd"),
            installer_iso: Some(iso.clone()),
            installed: true,
            created_unix: 1,
            last_launched_unix: 1,
        };
        fs::write(&vm.disk_path, b"disk").unwrap();
        save_vm_meta(&paths, &vm).unwrap();

        let dry = uninstall_with_paths(
            &paths,
            &TryUninstallArgs {
                yes: true,
                dry_run: true,
                keep_iso: false,
                remove_iso: false,
                keep_deps: true,
                remove_deps: false,
                save_log: None,
            },
            true,
            false,
        )
        .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.removed_vms, vec!["kanso-os"]);
        assert_eq!(dry.kept_isos.len(), 1);
        assert!(paths.vm_dir("kanso-os").exists());
        assert!(iso.exists());
        assert!(paths.installed_bin().exists());

        let log_path = tmp.path().join("uninstall.log");
        let real = uninstall_with_paths(
            &paths,
            &TryUninstallArgs {
                yes: true,
                dry_run: false,
                keep_iso: true,
                remove_iso: false,
                keep_deps: true,
                remove_deps: false,
                save_log: Some(log_path.clone()),
            },
            true,
            false,
        )
        .unwrap();
        assert!(!paths.vm_dir("kanso-os").exists());
        assert!(!paths.config_dir.exists());
        assert!(!paths.installed_bin().exists());
        assert!(iso.exists(), "keep_iso must preserve downloaded ISO");
        assert!(real.saved_log.is_some());
        let log_text = fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains("kanso-try uninstall log"));
        assert!(log_text.contains("kept ISO"));
    }

    #[test]
    fn escapes_commas_in_qemu_paths_and_validates_iso_urls() {
        assert_eq!(
            qemu_opt_path(Path::new("/tmp/a,b/disk.qcow2")),
            "/tmp/a,,b/disk.qcow2"
        );
        assert_eq!(
            iso_filename_from_url("https://example.com/dl/kanso-os-1.0-x86_64.iso?token=123")
                .unwrap(),
            "kanso-os-1.0-x86_64.iso"
        );
        assert!(iso_filename_from_url("https://example.com/dl/not-an-iso.zip").is_err());
    }
}
