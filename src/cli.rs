use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::budget::DEFAULT_VM_RAM_MB;

#[derive(Debug, Parser)]
#[command(
    name = "kanso-lab",
    version,
    about = "Fast, parallel headless Wayland sandbox and zero-touch VM harness for Kanso OS development"
)]
pub struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Interactive setup to enable headless Wayland Sandbox, VM, or both (and install the agent skill)
    Setup(SetupArgs),
    /// Check host readiness (Docker, KVM/WHPX/HVF, QEMU, OVMF, host RAM, sandbox schema, skill)
    Doctor,
    /// Show unified fleet status: host RAM budget, remaining parallel slots, active sandboxes and VMs
    Status,
    /// Reclaim crashed VM leases, exited sandboxes, and workloads idle past their TTL
    Prune(PruneArgs),
    /// Lightweight headless Wayland + GTK4 + AT-SPI2 sandboxes (fast, parallel, cross-platform)
    Sandbox {
        #[command(subcommand)]
        action: SandboxCommand,
    },
    /// Zero-touch official-ISO virtual machines (Linux KVM, Windows WHPX, Intel macOS HVF)
    Vm {
        #[command(subcommand)]
        action: VmCommand,
    },
    /// Cleanly remove all Kanso Lab containers, VMs, images, files, skill, and optionally dependencies
    Uninstall(UninstallArgs),
}

#[derive(Debug, clap::Args)]
pub struct PruneArgs {
    /// Also stop/release running sandboxes or VMs idle longer than this many minutes (0 = use each workload's TTL)
    #[arg(long)]
    pub max_idle_mins: Option<u64>,
    /// Reclaim only dead/stale leases and exited containers (do not stop running workloads)
    #[arg(long)]
    pub stale_only: bool,
    /// Print what would be reclaimed without making changes
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct SetupArgs {
    /// Enable headless Wayland container sandboxes
    #[arg(long)]
    pub sandbox: bool,
    /// Enable full virtual machines (Linux KVM / Windows WHPX / Intel macOS HVF)
    #[arg(long)]
    pub vm: bool,
    /// Enable both sandbox and VM
    #[arg(long)]
    pub both: bool,
    /// Custom directory to install the kanso-lab agent skill into (default: ~/.agents/skills/kanso-lab)
    #[arg(long)]
    pub skill_dir: Option<PathBuf>,
    /// Skip installing the agent skill file
    #[arg(long, conflicts_with = "skill_dir")]
    pub no_skill: bool,
    /// Skip building/pulling the Docker sandbox image during setup
    #[arg(long)]
    pub skip_build: bool,
    /// Non-interactive mode (accept defaults when flags are provided)
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Subcommand)]
pub enum SandboxCommand {
    /// Build the kanso-lab-sandbox container image
    Build {
        /// Pass --no-cache to docker build
        #[arg(long)]
        no_cache: bool,
        /// Optional custom directory containing Dockerfile.sandbox, entrypoint.sh, wl_pointer.c, and ui_tree.py
        #[arg(long)]
        context: Option<PathBuf>,
    },
    /// Start a named headless Wayland sandbox container
    Start {
        /// Unique sandbox name (alphanumeric, '-', '_')
        name: String,
        /// Optional local kanso-os repository (bind-mounted read-only by default for 0ms live edits)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Copy repository files into the container instead of bind-mounting (for remote Docker daemons)
        #[arg(long)]
        copy: bool,
        /// Virtual monitor resolution (e.g. 1280x800, 1920x1080)
        #[arg(long, default_value = "1280x800")]
        resolution: String,
        /// Container memory cap in MiB (protects host when running many parallel sandboxes)
        #[arg(long, default_value_t = 1024)]
        ram_mb: u32,
        /// Optional CPU quota per container (e.g. 2.0)
        #[arg(long)]
        cpus: Option<f32>,
        /// Idle TTL in minutes before `kanso-lab prune` may reclaim this sandbox
        #[arg(long, default_value_t = 120)]
        ttl_mins: u64,
        /// Initial Kanso OS theme ID (e.g. sea_glass, cloud, dot, y2k)
        #[arg(long)]
        theme: Option<String>,
        /// Initial theme mode (dark or light)
        #[arg(long)]
        mode: Option<String>,
        /// Rebuild the sandbox image before starting
        #[arg(long)]
        rebuild: bool,
        /// Override host RAM budget guard
        #[arg(long)]
        force: bool,
    },
    /// Sync or refresh a local kanso-os checkout inside a running sandbox
    Sync {
        /// Running sandbox name
        name: String,
        /// Path to the kanso-os repository (defaults to container's bound repo or current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Launch a Kanso OS app (`settings`, `store`, `welcome`, `apps`, `commands`, `themes`, `power`, `clipboard`, `wallpaper`)
    Launch {
        /// Running sandbox name
        name: String,
        /// Kanso OS app name
        app: String,
        /// Initial Settings page (when launching `settings`, e.g. appearance, shell, displays, power)
        #[arg(long)]
        page: Option<String>,
        /// Do not wait for the app window to appear before returning
        #[arg(long)]
        no_wait: bool,
        /// Timeout in seconds when waiting for the app window
        #[arg(long, default_value_t = 12)]
        timeout: u64,
        /// Extra arguments passed to the launched app
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a command inside the sandbox's live Wayland + D-Bus + AT-SPI2 session
    Exec {
        /// Running sandbox name
        name: String,
        /// Run in background and return immediately
        #[arg(long)]
        detach: bool,
        /// Working directory inside the container
        #[arg(long)]
        cwd: Option<String>,
        /// Command and arguments to execute
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect live Wayland outputs, windows, focused window, and active theme as JSON
    State {
        /// Running sandbox name
        name: String,
    },
    /// Inspect the live GTK4 AT-SPI2 accessibility widget tree with exact screen coordinates
    UiTree {
        /// Running sandbox name
        name: String,
        /// Filter widgets by case-insensitive substring on name/text/description
        #[arg(long)]
        query: Option<String>,
        /// Filter widgets by role (e.g. button, toggle, switch, entry, label, slider)
        #[arg(long)]
        role: Option<String>,
        /// Filter by application or window name
        #[arg(long)]
        app: Option<String>,
        /// Include non-interactive containers and hidden nodes
        #[arg(long)]
        all: bool,
        /// Maximum number of widgets to return
        #[arg(long, default_value_t = 250)]
        max_nodes: u32,
    },
    /// Wait deterministically for a window, UI widget text, visual animation settle, or delay
    Wait {
        /// Running sandbox name
        name: String,
        /// Wait until a window matching this app_id or title substring appears
        #[arg(long)]
        window: Option<String>,
        /// Wait until an AT-SPI2 widget matching this text substring appears
        #[arg(long)]
        text: Option<String>,
        /// Wait until two consecutive display frames are identical (skips mid-transition frames)
        #[arg(long)]
        stable: bool,
        /// Extra settle pause in milliseconds after condition is met (or standalone sleep)
        #[arg(long, default_value_t = 0)]
        ms: u64,
        /// Timeout in seconds
        #[arg(long, default_value_t = 15)]
        timeout: u64,
    },
    /// Capture a PNG screenshot (supports coordinate grid, window/region crop, and baseline pixel diff)
    Screenshot {
        /// Running sandbox name
        name: String,
        /// Output PNG path (defaults to cache/captures/<name>-<timestamp>.png)
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Draw a 100px coordinate grid and labels onto the saved PNG
        #[arg(long)]
        grid: bool,
        /// Crop to X,Y,W,H rectangle (in pixels)
        #[arg(long)]
        crop: Option<String>,
        /// Auto-crop to the first window whose app_id or title contains this substring
        #[arg(long)]
        window: Option<String>,
        /// Compare against a baseline PNG and report pixel diff metrics
        #[arg(long)]
        diff: Option<PathBuf>,
        /// Optional path to write a visual diff PNG highlighting changed pixels
        #[arg(long)]
        diff_out: Option<PathBuf>,
    },
    /// Click at pixel coordinates (x, y) or semantically by AT-SPI2 widget text (`--text`)
    Click {
        /// Running sandbox name
        name: String,
        /// X coordinate (omit when using --text)
        x: Option<u32>,
        /// Y coordinate (omit when using --text)
        y: Option<u32>,
        /// Find widget via AT-SPI2 matching this text and click its center
        #[arg(long)]
        text: Option<String>,
        /// Narrow `--text` match by AT-SPI2 role (e.g. button, switch, tab)
        #[arg(long)]
        role: Option<String>,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        /// Perform a double-click
        #[arg(long)]
        double: bool,
    },
    /// Move pointer to pixel coordinates (x, y) without clicking (for hover/tooltips)
    Move {
        /// Running sandbox name
        name: String,
        x: u32,
        y: u32,
    },
    /// Drag pointer smoothly from (x1, y1) to (x2, y2) (for sliders, layout rearrangement, selection)
    Drag {
        /// Running sandbox name
        name: String,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        /// Interpolation steps along the drag path
        #[arg(long, default_value_t = 12)]
        steps: u32,
    },
    /// Scroll vertically (and optionally horizontally) at pixel coordinates (x, y)
    Scroll {
        /// Running sandbox name
        name: String,
        x: u32,
        y: u32,
        /// Vertical scroll delta (positive = down, negative = up)
        #[arg(allow_hyphen_values = true)]
        delta: f64,
        /// Optional horizontal scroll delta
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        horizontal: f64,
    },
    /// Send a key or shortcut combo (e.g. Escape, Return, Super+Return, Ctrl+Shift+T)
    Key {
        /// Running sandbox name
        name: String,
        combo: String,
    },
    /// Type literal text into the focused window via wtype
    Type {
        /// Running sandbox name
        name: String,
        text: String,
    },
    /// Execute a multi-step JSON UI workflow in a single invocation
    Batch {
        /// Running sandbox name
        name: String,
        /// JSON file containing a step array or `{"steps": [...]}`
        #[arg(long, conflicts_with = "steps")]
        file: Option<PathBuf>,
        /// Inline JSON string containing a step array or `{"steps": [...]}`
        #[arg(long, conflicts_with = "file")]
        steps: Option<String>,
    },
    /// Switch Kanso OS theme and/or dark/light mode inside the sandbox
    Theme {
        /// Running sandbox name
        name: String,
        /// Theme ID (e.g. sea_glass, cloud, dot, y2k, catppuccin_mocha)
        theme: String,
        /// Optional appearance mode (`dark` or `light`)
        #[arg(long)]
        mode: Option<String>,
    },
    /// Read captured app logs, compositor log, or AT-SPI2 log inside the sandbox
    Logs {
        /// Running sandbox name
        name: String,
        /// Specific app log name (e.g. settings, store, welcome)
        #[arg(long)]
        app: Option<String>,
        /// Show headless Sway compositor log
        #[arg(long)]
        compositor: bool,
        /// Number of trailing lines to show
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },
    /// Run Kanso OS Python unit tests, metadata checks, and/or ruff lints inside the Arch sandbox
    Test {
        /// Running sandbox name
        name: String,
        /// unittest filename pattern (default: test_*.py)
        #[arg(long, default_value = "test_*.py")]
        pattern: String,
        /// Also run `ruff check` on scripts and tests
        #[arg(long)]
        ruff: bool,
        /// Also run `project_metadata.py --check`
        #[arg(long)]
        release_check: bool,
    },
    /// Close running apps and reset sandbox user preferences/theme state without recreating container
    Reset {
        /// Running sandbox name
        name: String,
    },
    /// Stop and remove one or all sandboxes
    Stop {
        /// Sandbox name to stop (omit when using --all)
        name: Option<String>,
        /// Stop and remove all kanso-lab sandboxes
        #[arg(long)]
        all: bool,
    },
    /// List active sandboxes
    List,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn as_str(&self) -> &'static str {
        match self {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum VmCommand {
    /// Initialize the golden VM base image from an official Kanso OS ISO (zero-touch unattended by default)
    Init {
        /// Path to a local kanso-os-*.iso file (omit to auto-discover or download the latest official ISO)
        #[arg(long, conflicts_with = "iso_url")]
        iso: Option<PathBuf>,
        /// Direct HTTPS URL to download and verify a Kanso OS ISO from
        #[arg(long, conflicts_with = "iso")]
        iso_url: Option<String>,
        /// Golden disk size in GiB
        #[arg(long, default_value_t = 24)]
        disk_gb: u32,
        /// RAM in MiB during initial installation
        #[arg(long, default_value_t = 4096)]
        ram_mb: u32,
        /// vCPU count during initial installation
        #[arg(long, default_value_t = 4)]
        cpus: u32,
        /// Run manual interactive install (VNC/SDL) instead of zero-touch CIDATA autoinstall
        #[arg(long)]
        interactive: bool,
        /// Open a local SDL window (implies --interactive)
        #[arg(long)]
        gui: bool,
        /// Skip the post-install QGA finalize boot (autologin + idle-lock disable + kanso-ui-tree)
        #[arg(long)]
        skip_finalize: bool,
        /// Keep the downloaded installer ISO cached after the golden image is built (deleted by default)
        #[arg(long)]
        keep_iso: bool,
        /// Maximum minutes to wait for unattended installation to power off
        #[arg(long, default_value_t = 25)]
        timeout_mins: u64,
        /// Overwrite an existing golden image
        #[arg(long)]
        force: bool,
        /// Fall back to software TCG emulation if hardware acceleration is unavailable (slow)
        #[arg(long)]
        allow_tcg: bool,
    },
    /// Claim an isolated disposable VM (instant CoW overlay from golden image, or direct live ISO)
    Claim {
        /// Unique lease name (alphanumeric, '-', '_')
        name: String,
        /// RAM in MiB for this VM (default 2048 MiB with virtio-balloon + zram for high parallelism)
        #[arg(long, default_value_t = DEFAULT_VM_RAM_MB)]
        ram_mb: u32,
        /// vCPU count for this VM
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        /// Virtual display resolution (e.g. 1280x800, 1440x900)
        #[arg(long, default_value = "1280x800")]
        resolution: String,
        /// Optional live ISO path to boot instead of the installed golden disk
        #[arg(long)]
        iso: Option<PathBuf>,
        /// When booting `--iso`, attach CIDATA `kanso-try-live` to skip the installer and boot the Live desktop
        #[arg(long)]
        live: bool,
        /// Optional local kanso-os repository to sync once the VM is ready (implies --wait)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Wait until QEMU Guest Agent (or SSH) is ready before returning
        #[arg(long)]
        wait: bool,
        /// Wait until the Hyprland desktop compositor is also ready (implies --wait)
        #[arg(long)]
        wait_desktop: bool,
        /// Timeout in seconds when waiting for VM boot readiness
        #[arg(long, default_value_t = 120)]
        boot_timeout: u64,
        /// If host RAM budget is currently full, wait up to this many seconds for a VM slot to free up
        #[arg(long, default_value_t = 0)]
        wait_slot: u64,
        /// Idle TTL in minutes before `kanso-lab prune` may reclaim this VM
        #[arg(long, default_value_t = 120)]
        ttl_mins: u64,
        /// SSH/desktop username inside the guest
        #[arg(long, default_value = "kanso")]
        ssh_user: String,
        /// Override host RAM budget guard
        #[arg(long)]
        force: bool,
        /// Fall back to software TCG emulation if hardware acceleration is unavailable (slow)
        #[arg(long)]
        allow_tcg: bool,
    },
    /// Wait deterministically until a claimed VM's guest agent, Hyprland desktop, or window is ready
    Wait {
        /// Claimed VM name
        name: String,
        /// Wait until Hyprland compositor socket is active
        #[arg(long)]
        desktop: bool,
        /// Wait until a Hyprland client matching this class/title substring appears
        #[arg(long)]
        window: Option<String>,
        /// Wait until an AT-SPI2 widget matching this text appears
        #[arg(long)]
        text: Option<String>,
        /// Timeout in seconds
        #[arg(long, default_value_t = 90)]
        timeout: u64,
    },
    /// Incrementally sync a local kanso-os checkout into a claimed VM (QGA primary, SSH fallback)
    Sync {
        /// Claimed VM name
        name: String,
        /// Path to the kanso-os repository (defaults to lease's repo or current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Include large 4K wallpapers from assets/wallpapers/
        #[arg(long)]
        with_wallpapers: bool,
        /// Reload Hyprland config (`hyprctl reload`) after applying files
        #[arg(long)]
        reload: bool,
    },
    /// Launch a Kanso OS app inside a claimed VM's Hyprland session
    Launch {
        /// Claimed VM name
        name: String,
        /// Kanso OS app name (`settings`, `store`, `welcome`, `apps`, `commands`, `themes`, `power`, `clipboard`, `wallpaper`)
        app: String,
        /// Initial Settings page (when launching `settings`)
        #[arg(long)]
        page: Option<String>,
        /// Do not wait for the app window to appear before returning
        #[arg(long)]
        no_wait: bool,
        /// Timeout in seconds when waiting for the app window
        #[arg(long, default_value_t = 15)]
        timeout: u64,
        /// Extra arguments passed to the launched app
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a command inside a claimed VM (via QGA primary, SSH fallback)
    Exec {
        /// Claimed VM name
        name: String,
        /// Run as root instead of the desktop user
        #[arg(long)]
        root: bool,
        /// Run in background and return immediately
        #[arg(long)]
        detach: bool,
        /// Command timeout in seconds
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Command and arguments to execute
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect live Hyprland monitors, clients, layers, active window, and config errors
    State {
        /// Claimed VM name
        name: String,
    },
    /// Inspect the live GTK4 AT-SPI2 accessibility widget tree inside a claimed VM
    UiTree {
        /// Claimed VM name
        name: String,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 250)]
        max_nodes: u32,
    },
    /// Capture a PNG screenshot from a claimed VM (Wayland grim with automatic QMP framebuffer fallback)
    Screenshot {
        /// Claimed VM name
        name: String,
        /// Output PNG path
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Draw a 100px coordinate grid and labels onto the saved PNG
        #[arg(long)]
        grid: bool,
        /// Crop to X,Y,W,H rectangle (in pixels)
        #[arg(long)]
        crop: Option<String>,
        /// Auto-crop to the first Hyprland window whose class/title contains this substring
        #[arg(long)]
        window: Option<String>,
        /// Compare against a baseline PNG and report pixel diff metrics
        #[arg(long)]
        diff: Option<PathBuf>,
        /// Optional path to write a visual diff PNG highlighting changed pixels
        #[arg(long)]
        diff_out: Option<PathBuf>,
    },
    /// Click at pixel coordinates (x, y) or by AT-SPI2 widget text (`--text`) using QMP HID
    Click {
        /// Claimed VM name
        name: String,
        x: Option<u32>,
        y: Option<u32>,
        /// Find widget via AT-SPI2 matching this text and click its center
        #[arg(long)]
        text: Option<String>,
        /// Narrow `--text` match by AT-SPI2 role
        #[arg(long)]
        role: Option<String>,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        #[arg(long)]
        double: bool,
    },
    /// Move pointer to pixel coordinates (x, y) inside a claimed VM
    Move {
        /// Claimed VM name
        name: String,
        x: u32,
        y: u32,
    },
    /// Drag pointer smoothly from (x1, y1) to (x2, y2) inside a claimed VM
    Drag {
        /// Claimed VM name
        name: String,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        #[arg(long, default_value_t = 12)]
        steps: u32,
    },
    /// Scroll at pixel coordinates (x, y) inside a claimed VM
    Scroll {
        /// Claimed VM name
        name: String,
        x: u32,
        y: u32,
        #[arg(allow_hyphen_values = true)]
        delta: f64,
    },
    /// Send a hardware HID key combo via QMP (works in installer TUI, greeter, and Hyprland)
    Key {
        /// Claimed VM name
        name: String,
        combo: String,
    },
    /// Type text inside a claimed VM (`wtype` in Hyprland with QMP HID ASCII fallback)
    Type {
        /// Claimed VM name
        name: String,
        text: String,
    },
    /// Execute a multi-step JSON UI workflow in a single invocation
    Batch {
        /// Claimed VM name
        name: String,
        #[arg(long, conflicts_with = "steps")]
        file: Option<PathBuf>,
        #[arg(long, conflicts_with = "file")]
        steps: Option<String>,
    },
    /// Inspect guest logs (app logs, systemd journal unit, QEMU log, or Hyprland configerrors)
    Logs {
        /// Claimed VM name
        name: String,
        /// App log name under /tmp/kanso-lab-logs/<app>.log
        #[arg(long)]
        app: Option<String>,
        /// Systemd unit to query via journalctl (e.g. greetd, kanso-shell)
        #[arg(long)]
        journal: Option<String>,
        /// Show QEMU stdout/stderr log
        #[arg(long)]
        qemu: bool,
        /// Number of trailing lines to return
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },
    /// Reset a claimed VM to a fresh clean CoW overlay from golden base without releasing its slot
    Reset {
        /// Claimed VM name
        name: String,
        /// Wait until guest agent is ready after reset
        #[arg(long)]
        wait: bool,
        /// Wait until Hyprland desktop is ready after reset (implies --wait)
        #[arg(long)]
        wait_desktop: bool,
        /// Timeout in seconds when waiting
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Shut down and delete one or all claimed VMs
    Release {
        /// Claimed VM name (omit when using --all)
        name: Option<String>,
        /// Release all active VM leases
        #[arg(long)]
        all: bool,
    },
    /// List active VM leases and golden image status
    List,
}

#[derive(Debug, clap::Args)]
pub struct UninstallArgs {
    /// Non-interactive mode: remove kanso-lab data without prompting
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Keep system dependencies (Docker/QEMU) without prompting
    #[arg(long, conflicts_with = "remove_deps")]
    pub keep_deps: bool,
    /// Also attempt to uninstall system dependencies (Docker/QEMU)
    #[arg(long, conflicts_with = "keep_deps")]
    pub remove_deps: bool,
    /// Save the uninstall audit log to this path without prompting
    #[arg(long)]
    pub save_log: Option<PathBuf>,
    /// Print what would be removed without making changes
    #[arg(long)]
    pub dry_run: bool,
}
