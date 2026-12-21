use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use serde::Serialize;

pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn run_capture(program: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn `{program}`"))?;
    Ok(output)
}

pub fn run_checked(program: &str, args: &[&str]) -> Result<String> {
    let output = run_capture(program, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!(
            "`{} {}` failed (exit {:?}): {}",
            program,
            args.join(" "),
            output.status.code(),
            detail
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn command_exists(name: &str) -> bool {
    which::which(name).is_ok()
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("failed to bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

/// Bind an available loopback TCP port `>= min_port` (falling back to scanning a bounded range).
pub fn pick_free_port_at_least(min_port: u16) -> Result<u16> {
    let end = min_port.saturating_add(100);
    for port in min_port..=end {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok(listener.local_addr()?.port());
        }
    }
    bail!("could not find a free loopback TCP port in range {min_port}..={end}")
}

/// Return available disk space in bytes on the filesystem containing `path` (or its closest existing parent).
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }

    #[cfg(unix)]
    {
        let out = Command::new("df")
            .args(["-kP", &probe.display().to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let data_line = text.lines().nth(1)?;
        let cols: Vec<&str> = data_line.split_whitespace().collect();
        let avail_kb: u64 = cols.get(3)?.parse().ok()?;
        Some(avail_kb.saturating_mul(1024))
    }

    #[cfg(target_os = "windows")]
    {
        let root = probe.to_string_lossy().to_string();
        let out = Command::new("powershell")
            .env("KANSO_DISK_PROBE", root)
            .args([
                "-NoProfile",
                "-Command",
                "$p = (Resolve-Path -LiteralPath $env:KANSO_DISK_PROBE).Path; $d = (Get-Item -LiteralPath $p).PSDrive; if ($d) { $d.Free }",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        None
    }
}

/// Format MiB RAM nicely without truncating non-integer gigabytes (e.g. `2560` -> `"2.5 GB"`).
pub fn format_ram_label(ram_mb: u32) -> String {
    if ram_mb.is_multiple_of(1024) {
        format!("{} GB", ram_mb / 1024)
    } else if ram_mb >= 1024 {
        format!("{:.1} GB", f64::from(ram_mb) / 1024.0)
    } else {
        format!("{ram_mb} MB")
    }
}

/// Detect total host RAM in MiB without heavy platform crates.
pub fn host_ram_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    {
        let out = Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(bytes / (1024 * 1024))
    }

    #[cfg(target_os = "windows")]
    {
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(bytes / (1024 * 1024))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Detect currently available host RAM in MiB without heavy platform crates.
pub fn host_available_ram_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    {
        let out = Command::new("vm_stat").output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let page_size: u64 = text
            .lines()
            .next()
            .and_then(|l| l.split("page size of ").nth(1))
            .and_then(|s| s.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(4096);
        let mut pages = 0u64;
        for line in text.lines() {
            if line.starts_with("Pages free:")
                || line.starts_with("Pages inactive:")
                || line.starts_with("Pages speculative:")
            {
                if let Some(val) = line
                    .split(':')
                    .nth(1)
                    .and_then(|s| s.trim().trim_end_matches('.').parse::<u64>().ok())
                {
                    pages = pages.saturating_add(val);
                }
            }
        }
        Some((pages.saturating_mul(page_size)) / (1024 * 1024))
    }

    #[cfg(target_os = "windows")]
    {
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(kb / 1024)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Recommended maximum concurrent KVM VMs given host total RAM and per-VM RAM.
/// Reserves at least 4 GiB for the host OS.
pub fn recommended_max_vms(total_ram_mb: u64, per_vm_mb: u32) -> usize {
    let reserve_mb = 4096u64;
    if total_ram_mb <= reserve_mb || per_vm_mb == 0 {
        return 1;
    }
    let usable = total_ram_mb - reserve_mb;
    let count = (usable / u64::from(per_vm_mb)) as usize;
    count.max(1)
}

/// Recommended maximum parallel lightweight sandboxes (~350 MiB each).
pub fn recommended_max_sandboxes(total_ram_mb: u64) -> usize {
    let reserve_mb = 2048u64;
    if total_ram_mb <= reserve_mb {
        return 2;
    }
    let usable = total_ram_mb - reserve_mb;
    ((usable / 400) as usize).clamp(2, 16)
}

/// Check if a process ID is currently alive.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
    }
}

/// Convert a human-friendly key combo like `Super+Shift+Return` or `Escape`
/// into `wtype` arguments.
pub fn combo_to_wtype_args(combo: &str) -> Result<Vec<String>> {
    let parts: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("empty key combo");
    }

    let mut modifiers: Vec<&str> = Vec::new();
    let mut keys: Vec<String> = Vec::new();

    for (idx, raw) in parts.iter().enumerate() {
        let lower = raw.to_ascii_lowercase();
        let is_last = idx + 1 == parts.len();
        let mapped_mod = match lower.as_str() {
            "ctrl" | "control" => Some("ctrl"),
            "alt" | "meta" => Some("alt"),
            "shift" => Some("shift"),
            "super" | "logo" | "win" | "cmd" => Some("logo"),
            _ => None,
        };

        if let Some(m) = mapped_mod {
            if is_last && keys.is_empty() && modifiers.is_empty() {
                // Pressing a lone modifier key (e.g. Super)
                keys.push(match m {
                    "logo" => "Super_L".to_string(),
                    "ctrl" => "Control_L".to_string(),
                    "alt" => "Alt_L".to_string(),
                    "shift" => "Shift_L".to_string(),
                    _ => unreachable!(),
                });
            } else {
                modifiers.push(m);
            }
        } else {
            keys.push(normalize_xkb_key(raw));
        }
    }

    if keys.is_empty() {
        bail!("key combo {:?} contains only modifiers", combo);
    }

    let mut args = Vec::new();
    for m in &modifiers {
        args.push("-M".to_string());
        args.push((*m).to_string());
    }
    for k in &keys {
        args.push("-k".to_string());
        args.push(k.clone());
    }
    for m in modifiers.iter().rev() {
        args.push("-m".to_string());
        args.push((*m).to_string());
    }
    Ok(args)
}

fn normalize_xkb_key(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Return".to_string(),
        "esc" | "escape" => "Escape".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "space".to_string(),
        "backspace" | "bs" => "BackSpace".to_string(),
        "delete" | "del" => "Delete".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "pageup" | "pgup" => "Page_Up".to_string(),
        "pagedown" | "pgdn" => "Page_Down".to_string(),
        "comma" => "comma".to_string(),
        "period" | "dot" => "period".to_string(),
        "slash" => "slash".to_string(),
        _ => raw.to_string(),
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    let answer = prompt_line(&format!("{prompt} {suffix}: "))?;
    if answer.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_shell_args() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("it's ok"), "'it'\\''s ok'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn converts_key_combos() {
        assert_eq!(combo_to_wtype_args("Escape").unwrap(), vec!["-k", "Escape"]);
        assert_eq!(
            combo_to_wtype_args("Super+Return").unwrap(),
            vec!["-M", "logo", "-k", "Return", "-m", "logo"]
        );
        assert_eq!(
            combo_to_wtype_args("Ctrl+Shift+t").unwrap(),
            vec!["-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"]
        );
        assert_eq!(combo_to_wtype_args("Super").unwrap(), vec!["-k", "Super_L"]);
        assert!(combo_to_wtype_args("").is_err());
    }

    #[test]
    fn computes_ram_concurrency_limits() {
        assert_eq!(recommended_max_vms(16384, 4096), 3);
        assert_eq!(recommended_max_vms(8192, 4096), 1);
        assert_eq!(recommended_max_vms(32768, 4096), 7);
        assert!(recommended_max_sandboxes(16384) >= 8);
    }

    #[test]
    fn picks_free_port_at_least_threshold_and_formats_ram() {
        let port = pick_free_port_at_least(5900).unwrap();
        assert!(port >= 5900);
        // Occupy a port and confirm pick_free_port_at_least skips it.
        let occupied = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let next = pick_free_port_at_least(port).unwrap();
        assert_ne!(next, port);
        assert!(next > port);
        drop(occupied);

        assert_eq!(format_ram_label(4096), "4 GB");
        assert_eq!(format_ram_label(6144), "6 GB");
        assert_eq!(format_ram_label(2560), "2.5 GB");
        assert_eq!(format_ram_label(512), "512 MB");

        let tmp = tempfile::tempdir().unwrap();
        let free = free_disk_bytes(tmp.path());
        #[cfg(unix)]
        assert!(free.unwrap() > 0);
        #[cfg(not(unix))]
        let _ = free;
    }
}
