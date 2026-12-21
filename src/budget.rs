use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::paths::LabPaths;
use crate::util::{host_available_ram_mb, host_ram_mb, pid_alive};

/// Conservative estimated resident RAM (MiB) per running headless Wayland sandbox.
pub const SANDBOX_EST_RAM_MB: u64 = 200;
/// Default VM RAM (MiB) for parallel agent VMs (paired with virtio-balloon + zram).
pub const DEFAULT_VM_RAM_MB: u32 = 2048;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LockPayload {
    pid: u32,
    acquired_unix: u64,
}

/// Cross-platform atomic lockfile guard preventing concurrent agent races during VM/sandbox allocation.
pub struct BudgetLock {
    path: PathBuf,
}

impl BudgetLock {
    pub fn acquire(paths: &LabPaths, timeout: Duration) -> Result<Self> {
        fs::create_dir_all(&paths.cache_dir)?;
        let path = paths.cache_dir.join("budget.lock");
        let deadline = Instant::now() + timeout;

        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    let payload = LockPayload {
                        pid: std::process::id(),
                        acquired_unix: now_unix(),
                    };
                    let _ = f.write_all(
                        serde_json::to_string(&payload)
                            .unwrap_or_default()
                            .as_bytes(),
                    );
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_lock_stale(&path) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out waiting for Kanso Lab concurrency lock ({})",
                            path.display()
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to acquire lockfile {}", path.display()));
                }
            }
        }
    }
}

impl Drop for BudgetLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn is_lock_stale(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(payload) = serde_json::from_str::<LockPayload>(&raw) else {
        // Corrupt or empty lock older than 5 seconds is considered stale.
        return fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > Duration::from_secs(5));
    };
    if !pid_alive(payload.pid) {
        return true;
    }
    now_unix().saturating_sub(payload.acquired_unix) > 45
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Read resident memory (MiB) of a running process on Linux via `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn pid_rss_mb(pid: u32) -> Option<u64> {
    let raw = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn pid_rss_mb(_pid: u32) -> Option<u64> {
    None
}

/// Estimate committed VM RAM that QEMU has not yet faulted into host RSS.
/// Prevents parallel burst-claims from overcommitting live `MemAvailable` before pages fault in,
/// without double-subtracting RAM that has already been deducted from `MemAvailable`.
fn unfaulted_vm_ram_mb(active_vms: &[(u32, u32)]) -> u64 {
    active_vms
        .iter()
        .map(|&(ram_mb, pid)| {
            pid_rss_mb(pid)
                .map(|rss| u64::from(ram_mb).saturating_sub(rss))
                .unwrap_or(0)
        })
        .sum()
}

/// Compute how much host RAM (MiB) to keep reserved for the host OS & developer tools.
pub fn host_reserve_mb(total_ram_mb: u64) -> u64 {
    let pct = (total_ram_mb as f64 * 0.15).round() as u64;
    pct.clamp(2048, 4096).min(total_ram_mb / 2)
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceBudget {
    pub host_total_ram_mb: Option<u64>,
    pub host_available_ram_mb: Option<u64>,
    pub host_reserve_mb: Option<u64>,
    pub host_cpus: usize,
    pub active_sandboxes: usize,
    pub committed_sandbox_mb: u64,
    pub active_vms: usize,
    pub committed_vm_mb: u64,
    pub total_committed_mb: u64,
    pub remaining_budget_mb: Option<u64>,
    pub available_sandbox_slots: usize,
    pub available_vm_slots_2gb: usize,
    pub available_vm_slots_4gb: usize,
}

impl ResourceBudget {
    pub fn compute(
        host_total_ram_mb: Option<u64>,
        host_available_ram_mb: Option<u64>,
        host_cpus: usize,
        active_sandboxes: usize,
        active_vm_ram_mbs: &[u32],
    ) -> Self {
        Self::compute_with_unfaulted(
            host_total_ram_mb,
            host_available_ram_mb,
            host_cpus,
            active_sandboxes,
            active_vm_ram_mbs,
            0,
        )
    }

    pub fn compute_with_unfaulted(
        host_total_ram_mb: Option<u64>,
        host_available_ram_mb: Option<u64>,
        host_cpus: usize,
        active_sandboxes: usize,
        active_vm_ram_mbs: &[u32],
        unfaulted_vm_mb: u64,
    ) -> Self {
        let committed_sandbox_mb = (active_sandboxes as u64) * SANDBOX_EST_RAM_MB;
        let committed_vm_mb: u64 = active_vm_ram_mbs.iter().map(|&m| u64::from(m)).sum();
        let total_committed_mb = committed_sandbox_mb.saturating_add(committed_vm_mb);

        let reserve = host_total_ram_mb.map(host_reserve_mb);
        let remaining_budget_mb = host_total_ram_mb.map(|total| {
            let res = reserve.unwrap_or(2048);
            let total_rem = total.saturating_sub(res).saturating_sub(total_committed_mb);
            match host_available_ram_mb {
                Some(avail) => {
                    let live_rem = avail.saturating_sub(res).saturating_sub(unfaulted_vm_mb);
                    total_rem.min(live_rem)
                }
                None => total_rem,
            }
        });

        let rem = remaining_budget_mb.unwrap_or(4096);
        let available_sandbox_slots = ((rem / SANDBOX_EST_RAM_MB) as usize).min(32);
        let available_vm_slots_2gb = (rem / u64::from(DEFAULT_VM_RAM_MB)) as usize;
        let available_vm_slots_4gb = (rem / 4096) as usize;

        Self {
            host_total_ram_mb,
            host_available_ram_mb,
            host_reserve_mb: reserve,
            host_cpus,
            active_sandboxes,
            committed_sandbox_mb,
            active_vms: active_vm_ram_mbs.len(),
            committed_vm_mb,
            total_committed_mb,
            remaining_budget_mb,
            available_sandbox_slots,
            available_vm_slots_2gb,
            available_vm_slots_4gb,
        }
    }

    /// Build a live host budget from active sandboxes and active VMs (`(ram_mb, pid)` pairs).
    pub fn from_host(active_sandboxes: usize, active_vms: &[(u32, u32)]) -> Self {
        let cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2);
        let vm_rams: Vec<u32> = active_vms.iter().map(|&(ram, _)| ram).collect();
        let unfaulted = unfaulted_vm_ram_mb(active_vms);
        Self::compute_with_unfaulted(
            host_ram_mb(),
            host_available_ram_mb(),
            cpus,
            active_sandboxes,
            &vm_rams,
            unfaulted,
        )
    }

    /// Check whether allocating `requested_mb` fits safely within the unified RAM budget.
    pub fn check_fit(&self, requested_mb: u64, kind: &str) -> Result<()> {
        let Some(total) = self.host_total_ram_mb else {
            return Ok(());
        };
        let Some(rem) = self.remaining_budget_mb else {
            return Ok(());
        };
        // Always allow at least 1 VM or sandbox if nothing else is running (except extreme low-RAM hosts).
        if self.active_vms == 0 && self.active_sandboxes == 0 {
            return Ok(());
        }
        if requested_mb <= rem {
            return Ok(());
        }
        let avail_note = self
            .host_available_ram_mb
            .map(|a| format!(", {:.1} GiB currently available", a as f64 / 1024.0))
            .unwrap_or_default();
        bail!(
            "RAM budget guard: cannot allocate {} MiB for {kind} (host {:.1} GiB total{avail_note}, {} MiB committed across {} VM(s) + {} sandbox(es), {} MiB remaining budget). Release/stop idle workloads, pass `--wait-slot <secs>`, or pass `--force`.",
            requested_mb,
            total as f64 / 1024.0,
            self.total_committed_mb,
            self.active_vms,
            self.active_sandboxes,
            rem,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_unified_budget_for_mixed_sandboxes_and_vms() {
        // 16 GiB host with 10 GiB currently available: reserve = 2458 MiB, live_rem = 7542 MiB.
        let b = ResourceBudget::compute(Some(16384), Some(10000), 8, 4, &[2048, 2048]);
        assert_eq!(b.committed_sandbox_mb, 800);
        assert_eq!(b.committed_vm_mb, 4096);
        assert_eq!(b.total_committed_mb, 4896);
        assert_eq!(b.remaining_budget_mb, Some(7542));
        assert_eq!(b.available_vm_slots_2gb, 3);
        assert!(b.check_fit(2048, "VM").is_ok());

        // Busy 16 GiB desktop (8.6 GiB available, 0 VMs running): caps at 3 x 2 GiB VMs instead of 6.
        let busy_host = ResourceBudget::compute(Some(15650), Some(8800), 12, 0, &[]);
        assert_eq!(busy_host.available_vm_slots_2gb, 3);

        // Burst-claim protection: 3 newly spawned VMs with ~5.8 GiB unfaulted RAM block a 4th VM immediately.
        let burst = ResourceBudget::compute_with_unfaulted(
            Some(15650),
            Some(8700),
            12,
            0,
            &[2048, 2048, 2048],
            5800,
        );
        assert_eq!(burst.available_vm_slots_2gb, 0);
        assert!(burst.check_fit(2048, "VM").is_err());

        // Overcommitted 16 GiB host with 6 x 2 GiB VMs + 8 sandboxes -> rejects another 2 GiB VM.
        let full = ResourceBudget::compute(
            Some(16384),
            Some(1500),
            8,
            8,
            &[2048, 2048, 2048, 2048, 2048, 2048],
        );
        assert!(full.check_fit(2048, "VM").is_err());
    }

    #[test]
    fn lock_acquires_releases_and_reclaims_stale_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = LabPaths {
            config_dir: tmp.path().join("cfg"),
            cache_dir: tmp.path().join("cache"),
            bin_dir: tmp.path().join("bin"),
            skill_dir: tmp.path().join("skill"),
        };

        {
            let _guard = BudgetLock::acquire(&paths, Duration::from_secs(1)).unwrap();
            assert!(paths.cache_dir.join("budget.lock").is_file());
            // Second acquire while live PID holds lock should time out cleanly.
            assert!(BudgetLock::acquire(&paths, Duration::from_millis(120)).is_err());
        }
        assert!(!paths.cache_dir.join("budget.lock").exists());

        // Simulate a dead-PID stale lock and confirm instant reclamation.
        fs::create_dir_all(&paths.cache_dir).unwrap();
        fs::write(
            paths.cache_dir.join("budget.lock"),
            r#"{"pid":999999,"acquired_unix":1}"#,
        )
        .unwrap();
        let _reclaimed = BudgetLock::acquire(&paths, Duration::from_secs(1)).unwrap();
    }
}
