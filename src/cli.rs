use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "kanso-lab",
    version,
    about = "Lightweight headless Wayland sandbox and hardware-accelerated VM harness for Kanso OS development"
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
    /// Check host readiness (Docker, KVM/WHPX/HVF, QEMU, OVMF, host RAM, installed skill)
    Doctor,
    /// Lightweight headless Wayland + GTK4 container sandboxes (fast, parallel, cross-platform)
    Sandbox {
        #[command(subcommand)]
        action: SandboxCommand,
    },
    /// Official-ISO virtual machines (Linux KVM, Windows WHPX, Intel macOS HVF)
    Vm {
        #[command(subcommand)]
        action: VmCommand,
    },
    /// Cleanly remove all Kanso Lab containers, VMs, images, files, skill, and optionally dependencies
    Uninstall(UninstallArgs),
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
        /// Optional custom directory containing Dockerfile.sandbox, entrypoint.sh, and wl_pointer.c
        #[arg(long)]
        context: Option<PathBuf>,
    },
    /// Start a named headless Wayland sandbox container
    Start {
        /// Unique sandbox name (alphanumeric, '-', '_')
        name: String,
        /// Optional local kanso-os repository to sync immediately after startup
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Virtual monitor resolution (e.g. 1280x800, 1920x1080)
        #[arg(long, default_value = "1280x800")]
        resolution: String,
        /// Rebuild the sandbox image before starting
        #[arg(long)]
        rebuild: bool,
    },
    /// Sync a local kanso-os checkout into a running sandbox's packaged paths
    Sync {
        /// Running sandbox name
        name: String,
        /// Path to the kanso-os repository (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Run a command inside the sandbox's live Wayland + D-Bus session
    Exec {
        /// Running sandbox name
        name: String,
        /// Run in background and return immediately
        #[arg(long)]
        detach: bool,
        /// Command and arguments to execute
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect live Wayland outputs, windows, and focused window as JSON
    State {
        /// Running sandbox name
        name: String,
    },
    /// Capture a PNG screenshot of the headless display via grim
    Screenshot {
        /// Running sandbox name
        name: String,
        /// Output PNG path (defaults to cache/captures/<name>-<timestamp>.png)
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Draw a 100px coordinate grid and labels onto the saved PNG
        #[arg(long)]
        grid: bool,
    },
    /// Click at pixel coordinates (x, y) via native Wayland virtual pointer
    Click {
        /// Running sandbox name
        name: String,
        x: u32,
        y: u32,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        /// Perform a double-click
        #[arg(long)]
        double: bool,
    },
    /// Scroll vertically at pixel coordinates (x, y)
    Scroll {
        /// Running sandbox name
        name: String,
        x: u32,
        y: u32,
        /// Vertical scroll delta (positive = down, negative = up)
        #[arg(allow_hyphen_values = true)]
        delta: f64,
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
    /// Initialize the golden VM base image from an official Kanso OS ISO
    Init {
        /// Path to a downloaded kanso-os-*.iso file
        #[arg(long)]
        iso: PathBuf,
        /// Golden disk size in GiB
        #[arg(long, default_value_t = 24)]
        disk_gb: u32,
        /// RAM in MiB during initial installation
        #[arg(long, default_value_t = 4096)]
        ram_mb: u32,
        /// vCPU count during initial installation
        #[arg(long, default_value_t = 4)]
        cpus: u32,
        /// Open a local SDL window (uses safe virtio-vga without GTK GL) instead of headless VNC
        #[arg(long)]
        gui: bool,
        /// Overwrite an existing golden image
        #[arg(long)]
        force: bool,
        /// Fall back to software TCG emulation if hardware acceleration is unavailable (slow)
        #[arg(long)]
        allow_tcg: bool,
    },
    /// Claim an isolated disposable VM (CoW overlay from golden image, or direct live ISO)
    Claim {
        /// Unique lease name (alphanumeric, '-', '_')
        name: String,
        /// RAM in MiB for this VM
        #[arg(long, default_value_t = 4096)]
        ram_mb: u32,
        /// vCPU count for this VM
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        /// Optional live ISO path to boot instead of the installed golden disk
        #[arg(long)]
        iso: Option<PathBuf>,
        /// SSH username inside the guest
        #[arg(long, default_value = "kanso")]
        ssh_user: String,
        /// Override host RAM concurrency guard
        #[arg(long)]
        force: bool,
        /// Fall back to software TCG emulation if hardware acceleration is unavailable (slow)
        #[arg(long)]
        allow_tcg: bool,
    },
    /// Sync a local kanso-os checkout into a claimed VM over SSH
    Sync {
        /// Claimed VM name
        name: String,
        /// Path to the kanso-os repository (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Run a command inside a claimed VM over SSH
    Exec {
        /// Claimed VM name
        name: String,
        /// Command and arguments to execute
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect live Hyprland state inside a claimed VM
    State {
        /// Claimed VM name
        name: String,
    },
    /// Capture a PNG screenshot from a claimed VM (Wayland grim, with QMP fallback)
    Screenshot {
        /// Claimed VM name
        name: String,
        /// Output PNG path
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Draw a 100px coordinate grid and labels onto the saved PNG
        #[arg(long)]
        grid: bool,
    },
    /// Click at pixel coordinates (x, y) inside a claimed VM
    Click {
        /// Claimed VM name
        name: String,
        x: u32,
        y: u32,
        #[arg(long, value_enum, default_value = "left")]
        button: MouseButton,
        #[arg(long)]
        double: bool,
    },
    /// Send a key combo inside a claimed VM
    Key {
        /// Claimed VM name
        name: String,
        combo: String,
    },
    /// Type text inside a claimed VM
    Type {
        /// Claimed VM name
        name: String,
        text: String,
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
