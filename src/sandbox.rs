use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::cli::{MouseButton, SandboxCommand};
use crate::grid::overlay_grid_png;
use crate::paths::{
    container_name, default_capture_path, resolve_repo_root, validate_name, validate_resolution,
    LabPaths, SANDBOX_IMAGE, SANDBOX_PREFIX,
};
use crate::util::{
    combo_to_wtype_args, command_exists, print_json, run_capture, run_checked, shell_quote,
};

const EMBEDDED_DOCKERFILE: &str = include_str!("../docker/Dockerfile.sandbox");
const EMBEDDED_ENTRYPOINT: &str = include_str!("../docker/entrypoint.sh");
const EMBEDDED_WL_POINTER: &str = include_str!("../docker/wl_pointer.c");

#[derive(Debug, Serialize)]
pub struct SandboxInfo {
    pub name: String,
    pub container: String,
    pub status: String,
    pub resolution: Option<String>,
}

pub fn run(paths: &LabPaths, action: &SandboxCommand, json: bool) -> Result<()> {
    ensure_docker_ready()?;
    match action {
        SandboxCommand::Build { no_cache, context } => {
            build_image(paths, *no_cache, context.as_deref(), json)
        }
        SandboxCommand::Start {
            name,
            repo,
            resolution,
            rebuild,
        } => start(paths, name, repo.as_deref(), resolution, *rebuild, json),
        SandboxCommand::Sync { name, repo } => sync(name, repo.as_deref(), json),
        SandboxCommand::Exec { name, detach, cmd } => exec_cmd(name, *detach, cmd, json),
        SandboxCommand::State { name } => state(name, json),
        SandboxCommand::Screenshot { name, out, grid } => {
            screenshot(paths, name, out.as_deref(), *grid, json)
        }
        SandboxCommand::Click {
            name,
            x,
            y,
            button,
            double,
        } => click(name, *x, *y, *button, *double, json),
        SandboxCommand::Scroll { name, x, y, delta } => scroll(name, *x, *y, *delta, json),
        SandboxCommand::Key { name, combo } => send_key(name, combo, json),
        SandboxCommand::Type { name, text } => type_text(name, text, json),
        SandboxCommand::Stop { name, all } => stop(name.as_deref(), *all, json),
        SandboxCommand::List => list(json),
    }
}

fn ensure_docker_ready() -> Result<()> {
    if !command_exists("docker") {
        bail!("`docker` CLI not found on PATH. Install Docker (or Colima/OrbStack/Docker Desktop) first.");
    }
    let out = run_capture("docker", &["info", "--format", "{{.ServerVersion}}"])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("Docker daemon is not reachable: {}", stderr.trim());
    }
    Ok(())
}

pub fn build_image(
    paths: &LabPaths,
    no_cache: bool,
    custom_context: Option<&Path>,
    json: bool,
) -> Result<()> {
    let ctx_dir = if let Some(dir) = custom_context {
        dir.to_path_buf()
    } else {
        let dir = paths.docker_context_dir();
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("Dockerfile.sandbox"), EMBEDDED_DOCKERFILE)?;
        fs::write(dir.join("entrypoint.sh"), EMBEDDED_ENTRYPOINT)?;
        fs::write(dir.join("wl_pointer.c"), EMBEDDED_WL_POINTER)?;
        dir
    };

    let dockerfile = ctx_dir.join("Dockerfile.sandbox");
    if !dockerfile.is_file() {
        bail!("Dockerfile.sandbox not found in {}", ctx_dir.display());
    }

    let mut cmd = Command::new("docker");
    cmd.args(["build", "-t", SANDBOX_IMAGE, "-f"]);
    cmd.arg(&dockerfile);
    if cfg!(target_os = "linux") {
        cmd.args(["--network", "host"]);
    }
    if no_cache {
        cmd.arg("--no-cache");
    }
    cmd.arg(&ctx_dir);

    if json {
        let out = cmd.output().context("failed to run docker build")?;
        if !out.status.success() {
            bail!(
                "docker build failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return print_json(&serde_json::json!({
            "image": SANDBOX_IMAGE,
            "built": true
        }));
    }

    let status = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to run docker build")?;
    if !status.success() {
        bail!("docker build failed with exit code {:?}", status.code());
    }
    Ok(())
}

fn image_exists() -> bool {
    run_capture("docker", &["image", "inspect", SANDBOX_IMAGE])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn pull_or_build_image(paths: &LabPaths, json: bool) -> Result<()> {
    if !json {
        println!("Pulling prebuilt sandbox image ({SANDBOX_IMAGE})...");
    }
    let status = Command::new("docker")
        .args(["pull", SANDBOX_IMAGE])
        .stdin(Stdio::null())
        .stdout(if json {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stderr(if json {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .status();
    if matches!(status, Ok(s) if s.success()) {
        return Ok(());
    }
    if !json {
        println!("Prebuilt image unavailable; falling back to local `docker build`...");
    }
    build_image(paths, false, None, json)
}

fn start(
    paths: &LabPaths,
    name: &str,
    repo: Option<&Path>,
    resolution: &str,
    rebuild: bool,
    json: bool,
) -> Result<()> {
    let clean = validate_name(name)?;
    let (w, h) = validate_resolution(resolution)?;
    let cname = container_name(&clean)?;

    if rebuild {
        build_image(paths, false, None, json)?;
    } else if !image_exists() {
        pull_or_build_image(paths, json)?;
    }

    // Replace any existing stopped or running container with the same name.
    let _ = run_capture("docker", &["rm", "-f", &cname]);

    let res_env = format!("KANSO_LAB_RESOLUTION={w}x{h}");
    let label_name = format!("kanso.lab.name={clean}");
    let label_res = format!("kanso.lab.resolution={w}x{h}");

    run_checked(
        "docker",
        &[
            "run",
            "-d",
            "--name",
            &cname,
            "--shm-size=512m",
            "--label",
            "kanso.lab.role=sandbox",
            "--label",
            &label_name,
            "--label",
            &label_res,
            "-e",
            &res_env,
            SANDBOX_IMAGE,
        ],
    )?;

    // Wait up to 25 seconds for headless Hyprland to signal readiness.
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let ready = run_capture(
            "docker",
            &["exec", &cname, "test", "-f", "/tmp/kanso-runtime/ready"],
        )?;
        if ready.status.success() {
            break;
        }
        let running = run_capture("docker", &["inspect", "-f", "{{.State.Running}}", &cname])?;
        if String::from_utf8_lossy(&running.stdout).trim() != "true" {
            let logs = run_capture("docker", &["logs", "--tail", "60", &cname])?;
            let _ = run_capture("docker", &["rm", "-f", &cname]);
            bail!(
                "sandbox `{clean}` exited during startup:\n{}{}",
                String::from_utf8_lossy(&logs.stdout),
                String::from_utf8_lossy(&logs.stderr)
            );
        }
        if Instant::now() >= deadline {
            let logs = run_capture("docker", &["logs", "--tail", "60", &cname])?;
            bail!(
                "timed out waiting for headless Hyprland in `{clean}`:\n{}{}",
                String::from_utf8_lossy(&logs.stdout),
                String::from_utf8_lossy(&logs.stderr)
            );
        }
        thread::sleep(Duration::from_millis(150));
    }

    if let Some(repo_path) = repo {
        sync_into_container(&cname, repo_path)?;
    }

    let info = SandboxInfo {
        name: clean,
        container: cname,
        status: "running".to_string(),
        resolution: Some(format!("{w}x{h}")),
    };
    if json {
        print_json(&info)
    } else {
        println!(
            "Sandbox `{}` started ({}, container `{}`)",
            info.name,
            info.resolution.as_deref().unwrap_or("1280x800"),
            info.container
        );
        Ok(())
    }
}

fn sync(name: &str, repo: Option<&Path>, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let repo_root = resolve_repo_root(repo)?;
    sync_into_container(&cname, &repo_root)?;

    if json {
        print_json(&serde_json::json!({
            "name": name,
            "synced_from": repo_root.display().to_string(),
            "ok": true
        }))
    } else {
        println!("Synced {} into sandbox `{}`", repo_root.display(), name);
        Ok(())
    }
}

fn sync_into_container(cname: &str, repo: &Path) -> Result<()> {
    let repo_root = resolve_repo_root(Some(repo))?;

    // Copy checkout directories into packaged locations inside the container.
    let copies: &[(&str, &str)] = &[
        ("scripts", "/usr/lib/kanso/scripts"),
        ("themes", "/usr/share/kanso/themes"),
        ("settings", "/usr/share/kanso/settings"),
        ("assets/shell/icons", "/usr/share/kanso/shell/icons"),
        ("assets/icons", "/usr/share/kanso/icons"),
        ("assets/brand", "/usr/share/kanso/brand"),
    ];

    for (rel_src, dst) in copies {
        let src = repo_root.join(rel_src);
        if src.is_dir() {
            let src_contents = format!("{}/.", src.display());
            let dst_spec = format!("{cname}:{dst}");
            run_checked("docker", &["exec", cname, "mkdir", "-p", dst])?;
            run_checked("docker", &["cp", &src_contents, &dst_spec])?;
        }
    }

    let single_files: &[(&str, &str)] = &[
        ("VERSION", "/usr/share/kanso/VERSION"),
        (
            "packages/kanso-catalog.json",
            "/usr/share/kanso/catalog/kanso-catalog.json",
        ),
        (
            "native/shell/charging-rail.json",
            "/usr/share/kanso/shell/charging-rail.json",
        ),
        (
            "native/shell/src/config/scroll_edges.css",
            "/usr/share/kanso/shell/scroll_edges.css",
        ),
    ];

    for (rel_src, dst) in single_files {
        let src = repo_root.join(rel_src);
        if src.is_file() {
            if let Some(parent) = Path::new(dst).parent() {
                run_checked(
                    "docker",
                    &["exec", cname, "mkdir", "-p", &parent.display().to_string()],
                )?;
            }
            let src_s = src.display().to_string();
            let dst_spec = format!("{cname}:{dst}");
            run_checked("docker", &["cp", &src_s, &dst_spec])?;
        }
    }

    // Seed clean user preferences if missing so Settings / Theme apps launch immediately.
    let setup_script = r#"
set -e
mkdir -p "$HOME/.config/kanso" "$HOME/.local/state/kanso" "$HOME/.config/gtk-4.0" "$HOME/.config/gtk-3.0"
if [ ! -f "$HOME/.config/kanso/preferences.json" ] && [ -f /usr/share/kanso/settings/defaults.json ]; then
  cp /usr/share/kanso/settings/defaults.json "$HOME/.config/kanso/preferences.json"
fi
for d in "$HOME/.config/gtk-3.0" "$HOME/.config/gtk-4.0"; do
  if [ ! -f "$d/settings.ini" ]; then
    printf '[Settings]\ngtk-icon-theme-name=Adwaita\n' > "$d/settings.ini"
  fi
done
"#;
    run_checked("docker", &["exec", cname, "bash", "-lc", setup_script])?;
    Ok(())
}

fn sandbox_exec_raw(cname: &str, script: &str, detach: bool) -> Result<std::process::Output> {
    let wrapped = format!("source /tmp/kanso-runtime/session.env && {script}");
    let mut args = vec!["exec"];
    if detach {
        args.push("-d");
    }
    args.extend([cname, "bash", "-lc", &wrapped]);
    run_capture("docker", &args)
}

fn exec_cmd(name: &str, detach: bool, cmd: &[String], json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let joined = cmd
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");

    let out = sandbox_exec_raw(&cname, &joined, detach)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(1);

    if json {
        print_json(&serde_json::json!({
            "exit_code": code,
            "detached": detach,
            "stdout": stdout,
            "stderr": stderr,
        }))?;
        if !out.status.success() {
            bail!("command exited with status {code}");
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
        bail!("sandbox exec exited with status {code}");
    }
    Ok(())
}

fn state(name: &str, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let py = r#"python3 - <<'PY'
import json, subprocess

def sjson(cmd):
    p = subprocess.run(["swaymsg", "-t", cmd], capture_output=True, text=True)
    if p.returncode != 0 or not p.stdout.strip():
        return None
    try:
        return json.loads(p.stdout)
    except Exception:
        return None

outputs = sjson("get_outputs") or []
tree = sjson("get_tree") or {}
windows = []
active_window = None

def walk(node):
    global active_window
    if not isinstance(node, dict):
        return
    if node.get("type") in ("con", "floating_con") and (node.get("app_id") or node.get("pid")):
        rect = node.get("rect") or {}
        entry = {
            "id": node.get("id"),
            "app_id": node.get("app_id") or "",
            "title": node.get("name") or "",
            "pid": node.get("pid"),
            "focused": bool(node.get("focused")),
            "floating": node.get("type") == "floating_con",
            "at": [rect.get("x", 0), rect.get("y", 0)],
            "size": [rect.get("width", 0), rect.get("height", 0)],
        }
        windows.append(entry)
        if entry["focused"]:
            active_window = entry
    for child in (node.get("nodes") or []) + (node.get("floating_nodes") or []):
        walk(child)

walk(tree)
print(json.dumps({
    "outputs": [
        {
            "name": o.get("name"),
            "width": (o.get("rect") or {}).get("width", 0),
            "height": (o.get("rect") or {}).get("height", 0),
            "active": bool(o.get("active")),
        }
        for o in outputs
    ],
    "windows": windows,
    "active_window": active_window,
}))
PY"#;
    let out = sandbox_exec_raw(&cname, py, false)?;
    if !out.status.success() {
        bail!(
            "failed to query sandbox state: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .context("failed to parse compositor state JSON from sandbox")?;
    if json {
        return print_json(&val);
    }

    let outputs = val["outputs"].as_array().map(|a| a.len()).unwrap_or(0);
    let windows = val["windows"].as_array().cloned().unwrap_or_default();
    println!(
        "Sandbox `{name}`: {outputs} output(s), {} window(s)",
        windows.len()
    );
    for w in &windows {
        let title = w["title"].as_str().unwrap_or("");
        let app_id = w["app_id"].as_str().unwrap_or("");
        let at = &w["at"];
        let size = &w["size"];
        println!(
            "  - [{}] {:?} at ({}, {}) size {}x{}",
            app_id,
            title,
            at[0].as_i64().unwrap_or(0),
            at[1].as_i64().unwrap_or(0),
            size[0].as_i64().unwrap_or(0),
            size[1].as_i64().unwrap_or(0),
        );
    }
    Ok(())
}

fn monitor_dimensions(cname: &str) -> Result<(u32, u32)> {
    let out = sandbox_exec_raw(cname, "swaymsg -t get_outputs", false)?;
    if !out.status.success() {
        return Ok((1280, 800));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    if let Some(m) = val.as_array().and_then(|a| a.first()) {
        let w = m["rect"]["width"].as_u64().unwrap_or(1280) as u32;
        let h = m["rect"]["height"].as_u64().unwrap_or(800) as u32;
        if w > 0 && h > 0 {
            return Ok((w, h));
        }
    }
    Ok((1280, 800))
}

fn screenshot(
    paths: &LabPaths,
    name: &str,
    out_path: Option<&Path>,
    grid: bool,
    json: bool,
) -> Result<()> {
    let clean = validate_name(name)?;
    let cname = container_name(&clean)?;
    let dest: PathBuf = match out_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            p.to_path_buf()
        }
        None => default_capture_path(paths, "sandbox", &clean)?,
    };

    let out = sandbox_exec_raw(&cname, "grim -", false)?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!(
            "grim failed in sandbox `{clean}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let bytes = if grid {
        overlay_grid_png(&out.stdout)?
    } else {
        out.stdout
    };
    fs::write(&dest, &bytes)
        .with_context(|| format!("failed to write screenshot to {}", dest.display()))?;

    if json {
        print_json(&serde_json::json!({
            "name": clean,
            "path": dest.display().to_string(),
            "bytes": bytes.len(),
            "grid": grid,
        }))
    } else {
        println!("{}", dest.display());
        Ok(())
    }
}

fn click(name: &str, x: u32, y: u32, button: MouseButton, double: bool, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let (w, h) = monitor_dimensions(&cname)?;
    let action = if double { "double-click" } else { "click" };
    let script = format!(
        "kanso-wl-pointer {action} {x} {y} {w} {h} {}",
        button.as_str()
    );
    let out = sandbox_exec_raw(&cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer {action} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if json {
        print_json(&serde_json::json!({
            "action": action,
            "x": x,
            "y": y,
            "button": button.as_str(),
            "monitor": [w, h]
        }))
    } else {
        println!("Sent {action} ({}) at ({x}, {y})", button.as_str());
        Ok(())
    }
}

fn scroll(name: &str, x: u32, y: u32, delta: f64, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let (w, h) = monitor_dimensions(&cname)?;
    let script = format!("kanso-wl-pointer scroll {x} {y} {w} {h} {delta}");
    let out = sandbox_exec_raw(&cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer scroll failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if json {
        print_json(&serde_json::json!({ "action": "scroll", "x": x, "y": y, "delta": delta }))
    } else {
        println!("Scrolled {delta} at ({x}, {y})");
        Ok(())
    }
}

fn send_key(name: &str, combo: &str, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let wtype_args = combo_to_wtype_args(combo)?;
    let cmd_str = format!(
        "wtype {}",
        wtype_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let out = sandbox_exec_raw(&cname, &cmd_str, false)?;
    if !out.status.success() {
        bail!("wtype key failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    if json {
        print_json(&serde_json::json!({ "action": "key", "combo": combo }))
    } else {
        println!("Sent key `{combo}`");
        Ok(())
    }
}

fn type_text(name: &str, text: &str, json: bool) -> Result<()> {
    let cname = container_name(name)?;
    let cmd_str = format!("wtype -- {}", shell_quote(text));
    let out = sandbox_exec_raw(&cname, &cmd_str, false)?;
    if !out.status.success() {
        bail!(
            "wtype text failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if json {
        print_json(&serde_json::json!({ "action": "type", "length": text.len() }))
    } else {
        println!("Typed {} character(s)", text.chars().count());
        Ok(())
    }
}

pub fn list_containers() -> Result<Vec<SandboxInfo>> {
    let out = run_capture(
        "docker",
        &[
            "ps",
            "-a",
            "--filter",
            "label=kanso.lab.role=sandbox",
            "--format",
            "{{.Names}}\t{{.Status}}\t{{.Label \"kanso.lab.resolution\"}}",
        ],
    )?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let cname = cols.first().copied().unwrap_or("").to_string();
        let short = cname
            .strip_prefix(SANDBOX_PREFIX)
            .unwrap_or(&cname)
            .to_string();
        let status = cols.get(1).copied().unwrap_or("").to_string();
        let res = cols
            .get(2)
            .copied()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        items.push(SandboxInfo {
            name: short,
            container: cname,
            status,
            resolution: res,
        });
    }
    Ok(items)
}

fn stop(name: Option<&str>, all: bool, json: bool) -> Result<()> {
    let mut removed = Vec::new();
    if all {
        for item in list_containers()? {
            let _ = run_capture("docker", &["rm", "-f", &item.container]);
            removed.push(item.name);
        }
    } else if let Some(n) = name {
        let clean = validate_name(n)?;
        let cname = container_name(&clean)?;
        run_checked("docker", &["rm", "-f", &cname])?;
        removed.push(clean);
    } else {
        bail!("specify a sandbox <name> or pass --all");
    }

    if json {
        print_json(&serde_json::json!({ "stopped": removed }))
    } else if removed.is_empty() {
        println!("No sandboxes running.");
        Ok(())
    } else {
        println!("Stopped sandbox(es): {}", removed.join(", "));
        Ok(())
    }
}

fn list(json: bool) -> Result<()> {
    let items = list_containers()?;
    if json {
        return print_json(&items);
    }
    if items.is_empty() {
        println!("No sandboxes found. Start one with: kanso-lab sandbox start <name>");
        return Ok(());
    }
    for item in items {
        println!(
            "  {:<20} {:<12} {}",
            item.name,
            item.resolution.as_deref().unwrap_or("-"),
            item.status
        );
    }
    Ok(())
}
