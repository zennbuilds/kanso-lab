use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::budget::ResourceBudget;
use crate::cli::PruneArgs;
use crate::paths::{GoldenMeta, LabPaths};
use crate::sandbox::{self, SandboxInfo};
use crate::util::{command_exists, print_json, run_capture};
use crate::vm::{self, VmLeaseStatus};

#[derive(Debug, Serialize)]
struct FleetStatus {
    budget: ResourceBudget,
    golden_vm_ready: bool,
    golden_meta: Option<GoldenMeta>,
    sandboxes: Vec<SandboxInfo>,
    vms: Vec<VmLeaseStatus>,
}

#[derive(Debug, Serialize)]
struct PruneReport {
    dry_run: bool,
    removed_sandboxes: Vec<String>,
    removed_vms: Vec<String>,
    removed_orphan_dirs: Vec<String>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn run_status(paths: &LabPaths, json_out: bool) -> Result<()> {
    let sandboxes = if command_exists("docker") {
        sandbox::list_containers().unwrap_or_default()
    } else {
        Vec::new()
    };
    let vms = vm::load_leases(paths).unwrap_or_default();

    let running_sandboxes = sandboxes.iter().filter(|s| s.running).count();
    let running_vm_rams: Vec<u32> = vms
        .iter()
        .filter(|v| v.running)
        .map(|v| v.lease.ram_mb)
        .collect();
    let budget = ResourceBudget::from_host(running_sandboxes, &running_vm_rams);
    let golden_vm_ready = paths.vm_golden_disk().is_file() && paths.vm_golden_ovmf_vars().is_file();
    let golden_meta = vm::load_golden_meta(paths);

    let report = FleetStatus {
        budget,
        golden_vm_ready,
        golden_meta,
        sandboxes,
        vms,
    };

    if json_out {
        return print_json(&report);
    }

    println!("Kanso Lab Fleet Status");
    if let Some(total) = report.budget.host_total_ram_mb {
        let avail_str = report
            .budget
            .host_available_ram_mb
            .map(|a| format!(", {:.1} GiB available", a as f64 / 1024.0))
            .unwrap_or_default();
        println!(
            "  Host:       {:.1} GiB RAM{avail_str}, {} CPUs",
            total as f64 / 1024.0,
            report.budget.host_cpus
        );
        println!(
            "  Committed:  {} MiB ({} sandbox(es), {} VM(s)) — remaining headroom: {} sandbox(es) or {} VM(s) @ 2 GiB",
            report.budget.total_committed_mb,
            report.budget.active_sandboxes,
            report.budget.active_vms,
            report.budget.available_sandbox_slots,
            report.budget.available_vm_slots_2gb,
        );
    }
    println!(
        "  Golden VM:  {}",
        if report.golden_vm_ready {
            "ready"
        } else {
            "not initialized (run `kanso-lab vm init`)"
        }
    );
    println!();

    println!("Sandboxes ({}):", report.sandboxes.len());
    if report.sandboxes.is_empty() {
        println!("  (none)");
    } else {
        for sb in &report.sandboxes {
            println!(
                "  {:<20} {:<10} {:<6} {:<11} {}",
                sb.name,
                if sb.running { "running" } else { "stopped" },
                sb.mount_mode.as_deref().unwrap_or("-"),
                sb.resolution.as_deref().unwrap_or("-"),
                sb.repo.as_deref().unwrap_or("-"),
            );
        }
    }
    println!();

    println!("VMs ({}):", report.vms.len());
    if report.vms.is_empty() {
        println!("  (none)");
    } else {
        for v in &report.vms {
            println!(
                "  {:<20} {:<8} QGA={:<4} {} MiB  PID={:<7} QMP={}",
                v.lease.name,
                if v.running { "running" } else { "dead" },
                if v.qga_ready { "ok" } else { "-" },
                v.lease.ram_mb,
                v.lease.pid,
                v.lease.qmp_port,
            );
        }
    }
    Ok(())
}

pub fn run_prune(paths: &LabPaths, args: &PruneArgs, json_out: bool) -> Result<()> {
    let now = now_unix();
    let mut report = PruneReport {
        dry_run: args.dry_run,
        removed_sandboxes: Vec::new(),
        removed_vms: Vec::new(),
        removed_orphan_dirs: Vec::new(),
    };

    // 1. Sandboxes: remove stopped/exited containers, plus idle running containers past TTL.
    if command_exists("docker") {
        for sb in sandbox::list_containers().unwrap_or_default() {
            let mut should_remove = !sb.running;
            if !should_remove && !args.stale_only {
                let effective_ttl = match args.max_idle_mins {
                    Some(0) | None => sb.ttl_mins.unwrap_or(120),
                    Some(m) => m,
                };
                if effective_ttl > 0 {
                    let last = sandbox::sandbox_last_used_unix(&sb.container)
                        .or(sb.created_unix)
                        .unwrap_or(now);
                    let idle_mins = now.saturating_sub(last) / 60;
                    if idle_mins >= effective_ttl {
                        should_remove = true;
                    }
                }
            }
            if should_remove {
                if !args.dry_run {
                    let _ = run_capture("docker", &["rm", "-f", &sb.container]);
                }
                report.removed_sandboxes.push(sb.name);
            }
        }
    }

    // 2. VM leases: remove dead PID leases, plus idle running VMs past TTL.
    let mut active_names = std::collections::HashSet::new();
    for st in vm::load_leases_fast(paths).unwrap_or_default() {
        let mut should_remove = !st.running;
        if !should_remove && !args.stale_only {
            let effective_ttl = match args.max_idle_mins {
                Some(0) | None => st.lease.ttl_mins.unwrap_or(120),
                Some(m) => m,
            };
            if effective_ttl > 0 {
                let last = if st.lease.last_used_unix > 0 {
                    st.lease.last_used_unix
                } else {
                    st.lease.created_unix
                };
                let idle_mins = now.saturating_sub(last) / 60;
                if idle_mins >= effective_ttl {
                    should_remove = true;
                }
            }
        }
        if should_remove {
            if !args.dry_run {
                vm::terminate_lease(paths, &st.lease);
            }
            report.removed_vms.push(st.lease.name);
        } else {
            active_names.insert(st.lease.name);
        }
    }

    // 3. Orphan VM instance directories without a matching lease file.
    if paths.vm_instances_dir().is_dir() {
        if let Ok(entries) = fs::read_dir(paths.vm_instances_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !active_names.contains(dir_name)
                    && !report.removed_vms.iter().any(|n| n == dir_name)
                {
                    if !args.dry_run {
                        let _ = fs::remove_dir_all(&path);
                    }
                    report.removed_orphan_dirs.push(dir_name.to_string());
                }
            }
        }
    }

    if json_out {
        return print_json(&report);
    }

    let verb = if args.dry_run {
        "Would prune"
    } else {
        "Pruned"
    };
    if report.removed_sandboxes.is_empty()
        && report.removed_vms.is_empty()
        && report.removed_orphan_dirs.is_empty()
    {
        println!("Nothing to prune (all active workloads are healthy and within TTL).");
    } else {
        println!(
            "{verb}: {} sandbox(es), {} VM(s), {} orphan instance dir(s).",
            report.removed_sandboxes.len(),
            report.removed_vms.len(),
            report.removed_orphan_dirs.len(),
        );
    }
    Ok(())
}
