use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::apps::{
    format_app_cmd, parse_batch_steps, parse_mouse_button, resolve_kanso_app, BatchStep,
};
use crate::budget::{BudgetLock, ResourceBudget, SANDBOX_EST_RAM_MB};
use crate::cli::{MouseButton, SandboxCommand};
use crate::grid::{crop_png, diff_png, overlay_grid_png, parse_crop_rect, DiffReport};
use crate::paths::{
    container_name, default_capture_path, resolve_repo_root, validate_name, validate_resolution,
    LabPaths, SANDBOX_IMAGE, SANDBOX_IMAGE_SCHEMA, SANDBOX_PREFIX,
};
use crate::sync::{build_ustar_archive, compute_sync_delta};
use crate::util::{
    combo_to_wtype_args, command_exists, print_json, run_capture, run_checked, shell_quote,
};
use crate::vm;

const EMBEDDED_DOCKERFILE: &str = include_str!("../docker/Dockerfile.sandbox");
const EMBEDDED_ENTRYPOINT: &str = include_str!("../docker/entrypoint.sh");
const EMBEDDED_WL_POINTER: &str = include_str!("../docker/wl_pointer.c");
const EMBEDDED_UI_TREE: &str = include_str!("../docker/ui_tree.py");

#[derive(Debug, Clone, Serialize)]
pub struct SandboxInfo {
    pub name: String,
    pub container: String,
    pub status: String,
    pub running: bool,
    pub resolution: Option<String>,
    pub repo: Option<String>,
    pub mount_mode: Option<String>,
    pub ram_mb: Option<u32>,
    pub ttl_mins: Option<u64>,
    pub created_unix: Option<u64>,
}

/// On Apple Silicon / arm64 hosts, pass `--platform linux/amd64` since `archlinux:base` is amd64.
fn docker_platform_args() -> &'static [&'static str] {
    if cfg!(target_arch = "aarch64") {
        &["--platform", "linux/amd64"]
    } else {
        &[]
    }
}

pub fn run(paths: &LabPaths, action: &SandboxCommand, json_out: bool) -> Result<()> {
    ensure_docker_ready()?;
    match action {
        SandboxCommand::Build { no_cache, context } => {
            build_image(paths, *no_cache, context.as_deref(), json_out)
        }
        SandboxCommand::Start {
            name,
            repo,
            copy,
            resolution,
            ram_mb,
            cpus,
            ttl_mins,
            theme,
            mode,
            rebuild,
            force,
        } => start(
            paths,
            name,
            repo.as_deref(),
            *copy,
            resolution,
            *ram_mb,
            *cpus,
            *ttl_mins,
            theme.as_deref(),
            mode.as_deref(),
            *rebuild,
            *force,
            json_out,
        ),
        SandboxCommand::Sync { name, repo } => sync(name, repo.as_deref(), json_out),
        SandboxCommand::Launch {
            name,
            app,
            page,
            no_wait,
            timeout,
            args,
        } => launch_app(
            name,
            app,
            page.as_deref(),
            *no_wait,
            *timeout,
            args,
            json_out,
        ),
        SandboxCommand::Exec {
            name,
            detach,
            cwd,
            cmd,
        } => exec_cmd(name, *detach, cwd.as_deref(), cmd, json_out),
        SandboxCommand::State { name } => state(name, json_out),
        SandboxCommand::UiTree {
            name,
            query,
            role,
            app,
            all,
            max_nodes,
        } => ui_tree(
            name,
            query.as_deref(),
            role.as_deref(),
            app.as_deref(),
            *all,
            *max_nodes,
            json_out,
        ),
        SandboxCommand::Wait {
            name,
            window,
            text,
            stable,
            ms,
            timeout,
        } => wait_cmd(
            name,
            window.as_deref(),
            text.as_deref(),
            *stable,
            *ms,
            *timeout,
            json_out,
        ),
        SandboxCommand::Screenshot {
            name,
            out,
            grid,
            crop,
            window,
            diff,
            diff_out,
        } => screenshot(
            paths,
            name,
            out.as_deref(),
            *grid,
            crop.as_deref(),
            window.as_deref(),
            diff.as_deref(),
            diff_out.as_deref(),
            json_out,
        ),
        SandboxCommand::Click {
            name,
            x,
            y,
            text,
            role,
            button,
            double,
        } => click(
            name,
            *x,
            *y,
            text.as_deref(),
            role.as_deref(),
            *button,
            *double,
            json_out,
        ),
        SandboxCommand::Move { name, x, y } => move_pointer(name, *x, *y, json_out),
        SandboxCommand::Drag {
            name,
            x1,
            y1,
            x2,
            y2,
            button,
            steps,
        } => drag(name, *x1, *y1, *x2, *y2, *button, *steps, json_out),
        SandboxCommand::Scroll {
            name,
            x,
            y,
            delta,
            horizontal,
        } => scroll(name, *x, *y, *delta, *horizontal, json_out),
        SandboxCommand::Key { name, combo } => send_key(name, combo, json_out),
        SandboxCommand::Type { name, text } => type_text(name, text, json_out),
        SandboxCommand::Batch { name, file, steps } => {
            batch(paths, name, file.as_deref(), steps.as_deref(), json_out)
        }
        SandboxCommand::Theme { name, theme, mode } => {
            set_theme(name, theme, mode.as_deref(), json_out)
        }
        SandboxCommand::Logs {
            name,
            app,
            compositor,
            tail,
        } => logs(name, app.as_deref(), *compositor, *tail, json_out),
        SandboxCommand::Test {
            name,
            pattern,
            ruff,
            release_check,
        } => run_tests(name, pattern, *ruff, *release_check, json_out),
        SandboxCommand::Reset { name } => reset_sandbox(name, json_out),
        SandboxCommand::Stop { name, all } => stop(name.as_deref(), *all, json_out),
        SandboxCommand::List => list(json_out),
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

pub fn image_schema_version() -> Option<String> {
    let out = run_capture(
        "docker",
        &[
            "image",
            "inspect",
            "--format",
            "{{index .Config.Labels \"org.kanso.lab.schema\"}}",
            SANDBOX_IMAGE,
        ],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() || s == "<no value>" {
        Some("1".to_string())
    } else {
        Some(s)
    }
}

pub fn build_image(
    paths: &LabPaths,
    no_cache: bool,
    custom_context: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    let ctx_dir = if let Some(dir) = custom_context {
        dir.to_path_buf()
    } else {
        let dir = paths.docker_context_dir();
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("Dockerfile.sandbox"), EMBEDDED_DOCKERFILE)?;
        fs::write(dir.join("entrypoint.sh"), EMBEDDED_ENTRYPOINT)?;
        fs::write(dir.join("wl_pointer.c"), EMBEDDED_WL_POINTER)?;
        fs::write(dir.join("ui_tree.py"), EMBEDDED_UI_TREE)?;
        dir
    };

    let dockerfile = ctx_dir.join("Dockerfile.sandbox");
    if !dockerfile.is_file() {
        bail!("Dockerfile.sandbox not found in {}", ctx_dir.display());
    }

    let mut cmd = Command::new("docker");
    cmd.arg("build");
    cmd.args(docker_platform_args());
    cmd.args(["-t", SANDBOX_IMAGE, "-f"]);
    cmd.arg(&dockerfile);
    if cfg!(target_os = "linux") {
        cmd.args(["--network", "host"]);
    }
    if no_cache {
        cmd.arg("--no-cache");
    }
    cmd.arg(&ctx_dir);

    if json_out {
        let out = cmd.output().context("failed to run docker build")?;
        if !out.status.success() {
            bail!(
                "docker build failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return print_json(&json!({
            "image": SANDBOX_IMAGE,
            "schema": SANDBOX_IMAGE_SCHEMA,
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

pub fn pull_or_build_image(paths: &LabPaths, json_out: bool) -> Result<()> {
    if !json_out {
        println!("Pulling prebuilt sandbox image ({SANDBOX_IMAGE})...");
    }
    let mut cmd = Command::new("docker");
    cmd.arg("pull");
    cmd.args(docker_platform_args());
    cmd.arg(SANDBOX_IMAGE);
    let status = cmd
        .stdin(Stdio::null())
        .stdout(if json_out {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stderr(if json_out {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .status();
    if matches!(status, Ok(s) if s.success()) {
        return Ok(());
    }
    if !json_out {
        println!("Prebuilt image unavailable; falling back to local `docker build`...");
    }
    build_image(paths, false, None, json_out)
}

#[allow(clippy::too_many_arguments)]
fn start(
    paths: &LabPaths,
    name: &str,
    repo: Option<&Path>,
    copy_mode: bool,
    resolution: &str,
    ram_mb: u32,
    cpus: Option<f32>,
    ttl_mins: u64,
    theme: Option<&str>,
    mode: Option<&str>,
    rebuild: bool,
    force: bool,
    json_out: bool,
) -> Result<()> {
    let clean = validate_name(name)?;
    let (w, h) = validate_resolution(resolution)?;
    let cname = container_name(&clean)?;
    let resolved_repo = match repo {
        Some(p) => Some(resolve_repo_root(Some(p))?),
        None => None,
    };

    if rebuild {
        build_image(paths, false, None, json_out)?;
    } else if !image_exists() {
        pull_or_build_image(paths, json_out)?;
    }

    let _lock = BudgetLock::acquire(paths, Duration::from_secs(10))?;

    if !force {
        let running_sandboxes = list_containers()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.running && s.name != clean)
            .count();
        let active_vms: Vec<(u32, u32)> = vm::load_leases_fast(paths)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.running)
            .map(|s| (s.lease.ram_mb, s.lease.pid))
            .collect();
        let budget = ResourceBudget::from_host(running_sandboxes, &active_vms);
        budget.check_fit(SANDBOX_EST_RAM_MB, "sandbox")?;
    }

    // Replace any existing stopped or running container with the same name.
    let _ = run_capture("docker", &["rm", "-f", &cname]);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mount_mode = match (&resolved_repo, copy_mode) {
        (Some(_), false) => "bind",
        (Some(_), true) => "copy",
        (None, _) => "none",
    };

    let res_env = format!("KANSO_LAB_RESOLUTION={w}x{h}");
    let mem_arg = format!("--memory={}m", ram_mb.max(256));
    let label_name = format!("kanso.lab.name={clean}");
    let label_res = format!("kanso.lab.resolution={w}x{h}");
    let label_ram = format!("kanso.lab.ram_mb={ram_mb}");
    let label_ttl = format!("kanso.lab.ttl_mins={ttl_mins}");
    let label_created = format!("kanso.lab.created_unix={now}");
    let label_mount = format!("kanso.lab.mount_mode={mount_mode}");
    let label_repo = format!(
        "kanso.lab.repo={}",
        resolved_repo
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );

    let mut run_args: Vec<String> = vec!["run".into(), "-d".into(), "--init".into()];
    for p in docker_platform_args() {
        run_args.push((*p).to_string());
    }
    run_args.extend([
        "--name".into(),
        cname.clone(),
        mem_arg,
        "--shm-size=128m".into(),
        "--pids-limit=512".into(),
        "--label".into(),
        "kanso.lab.role=sandbox".into(),
        "--label".into(),
        label_name,
        "--label".into(),
        label_res,
        "--label".into(),
        label_ram,
        "--label".into(),
        label_ttl,
        "--label".into(),
        label_created,
        "--label".into(),
        label_mount,
        "--label".into(),
        label_repo,
        "-e".into(),
        res_env,
    ]);
    if let Some(c) = cpus {
        if c > 0.0 {
            run_args.push(format!("--cpus={c:.2}"));
        }
    }
    if let (Some(ref rp), false) = (&resolved_repo, copy_mode) {
        run_args.push("--mount".into());
        run_args.push(format!(
            "type=bind,source={},target=/workspace,readonly",
            rp.display()
        ));
    }
    run_args.push(SANDBOX_IMAGE.into());

    let arg_refs: Vec<&str> = run_args.iter().map(String::as_str).collect();
    run_checked("docker", &arg_refs)?;

    // Wait inside a single `docker exec` loop (50ms intervals) instead of spawning dozens of processes.
    let wait_out = run_capture(
        "docker",
        &[
            "exec",
            &cname,
            "bash",
            "-c",
            "for _ in $(seq 1 400); do [ -f /tmp/kanso-runtime/ready ] && exit 0; sleep 0.05; done; exit 1",
        ],
    )?;
    if !wait_out.status.success() {
        let logs = run_capture("docker", &["logs", "--tail", "80", &cname])?;
        let _ = run_capture("docker", &["rm", "-f", &cname]);
        bail!(
            "headless Wayland sandbox `{clean}` failed to become ready:\n{}{}",
            String::from_utf8_lossy(&logs.stdout),
            String::from_utf8_lossy(&logs.stderr)
        );
    }

    if let Some(ref repo_path) = resolved_repo {
        if copy_mode {
            stream_repo_into_container(&cname, repo_path)?;
        }
        wire_workspace_links_and_seed(&cname)?;
    }

    if theme.is_some() || mode.is_some() {
        let chosen_theme = theme.unwrap_or("sea_glass");
        let _ = apply_theme_inner(&cname, chosen_theme, mode);
    }

    let info = SandboxInfo {
        name: clean,
        container: cname,
        status: "running".to_string(),
        running: true,
        resolution: Some(format!("{w}x{h}")),
        repo: resolved_repo.map(|p| p.display().to_string()),
        mount_mode: Some(mount_mode.to_string()),
        ram_mb: Some(ram_mb),
        ttl_mins: Some(ttl_mins),
        created_unix: Some(now),
    };
    if json_out {
        print_json(&info)
    } else {
        println!(
            "Sandbox `{}` started ({}, mount={}, container `{}`)",
            info.name,
            info.resolution.as_deref().unwrap_or("1280x800"),
            mount_mode,
            info.container
        );
        Ok(())
    }
}

/// Stream runtime files into `/workspace` in a SINGLE `docker exec -i ... tar -xf -` call.
fn stream_repo_into_container(cname: &str, repo_root: &Path) -> Result<()> {
    let delta = compute_sync_delta(repo_root, None, false)?;
    let tar_bytes = build_ustar_archive(&delta.changed)?;

    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            cname,
            "bash",
            "-c",
            "rm -rf /workspace/* /workspace/.agents && mkdir -p /workspace && tar -xf - -C /workspace",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn docker exec tar receiver")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&tar_bytes)
            .context("failed to stream tar archive into sandbox")?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "failed to unpack repository into sandbox: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Wire `/workspace` (whether read-only bind mount or copied) into Kanso OS packaged paths,
/// install Kanso symbolic/app icons into user hicolor theme, seed wallpaper stubs, and seed
/// authentic Sea Glass dark theme state + user preferences in ONE single container invocation.
fn wire_workspace_links_and_seed(cname: &str) -> Result<()> {
    let script = r#"
set -e
link_path() {
  local src="$1" dst="$2"
  if [ -e "$src" ]; then
    mkdir -p "$(dirname "$dst")"
    rm -rf "$dst"
    ln -s "$src" "$dst"
  fi
}

link_path /workspace/scripts /usr/lib/kanso/scripts
link_path /workspace/scripts/system /usr/lib/kanso/libexec
link_path /workspace/themes /usr/share/kanso/themes
link_path /workspace/settings /usr/share/kanso/settings
link_path /workspace/packages /usr/share/kanso/manifests
link_path /workspace/packages/kanso-catalog.json /usr/share/kanso/catalog/kanso-catalog.json
link_path /workspace/assets/shell/icons /usr/share/kanso/shell/icons
link_path /workspace/assets/icons /usr/share/kanso/icons
link_path /workspace/assets/brand /usr/share/kanso/brand
link_path /workspace/VERSION /usr/share/kanso/VERSION
link_path /workspace/.agents/skills /usr/share/kanso/agent-skills
link_path /workspace/native/shell/charging-rail.json /usr/share/kanso/shell/charging-rail.json
link_path /workspace/native/shell/src/config/scroll_edges.css /usr/share/kanso/shell/scroll_edges.css

# Wallpapers: symlink real gallery if populated, otherwise seed lightweight offline stubs.
mkdir -p /usr/share/kanso/assets
if [ -f /workspace/assets/wallpapers/sea-glass-platform-dark.png ]; then
  link_path /workspace/assets/wallpapers /usr/share/kanso/wallpapers
else
  rm -rf /usr/share/kanso/wallpapers
  mkdir -p /usr/share/kanso/wallpapers
  if [ -f /workspace/scripts/fetch_wallpapers.py ]; then
    python3 /workspace/scripts/fetch_wallpapers.py --seed-test-stubs --dest /usr/share/kanso/wallpapers >/dev/null 2>&1 || true
  fi
fi
rm -rf /usr/share/kanso/assets/wallpapers
ln -s ../wallpapers /usr/share/kanso/assets/wallpapers

# Install Kanso symbolic and app icons into user hicolor theme so GTK4 resolves `kanso-*-symbolic`.
ICON_STATUS="$HOME/.local/share/icons/hicolor/scalable/status"
ICON_APPS="$HOME/.local/share/icons/hicolor/scalable/apps"
mkdir -p "$ICON_STATUS" "$ICON_APPS"
if [ -d /workspace/assets/shell/icons ]; then
  for ic in /workspace/assets/shell/icons/kanso-*.svg; do
    [ -f "$ic" ] && ln -sf "$ic" "$ICON_STATUS/$(basename "$ic")"
  done
fi
[ -f /workspace/assets/brand/kanso-logo.svg ] && ln -sf /workspace/assets/brand/kanso-logo.svg "$ICON_APPS/kanso.svg"
[ -f /workspace/assets/brand/kanso-logo-symbolic.svg ] && ln -sf /workspace/assets/brand/kanso-logo-symbolic.svg "$ICON_APPS/kanso-symbolic.svg"
if [ -d /workspace/configs/kanso/.local/share/icons/hicolor/scalable/apps ]; then
  for ic in /workspace/configs/kanso/.local/share/icons/hicolor/scalable/apps/*.svg; do
    [ -f "$ic" ] && ln -sf "$ic" "$ICON_APPS/$(basename "$ic")"
  done
fi
if [ ! -f "$HOME/.local/share/icons/hicolor/index.theme" ] && [ -f /usr/share/icons/hicolor/index.theme ]; then
  cp /usr/share/icons/hicolor/index.theme "$HOME/.local/share/icons/hicolor/index.theme"
fi

# Seed clean /etc/skel-style user configs (hypr, kanshi, kitty, mimeapps) so Settings pages
# (Appearance, Input, Power, Displays, Default apps) have real config files to read/write.
if [ -d /workspace/configs/hypr/.config/hypr ] && [ ! -f "$HOME/.config/hypr/hyprland.conf" ]; then
  mkdir -p "$HOME/.config/hypr"
  cp -a /workspace/configs/hypr/.config/hypr/. "$HOME/.config/hypr/"
  for hf in "$HOME/.config/hypr"/*.lua "$HOME/.config/hypr"/*.conf; do
    [ -f "$hf" ] || continue
    sed -i \
      -e 's|\$HOME/\.local/share/kanso/source/scripts/|/usr/lib/kanso/scripts/|g' \
      -e 's|~/\.local/share/kanso/source/scripts/|/usr/lib/kanso/scripts/|g' \
      "$hf" 2>/dev/null || true
  done
fi
if [ -d /workspace/configs/kanshi/.config/kanshi ] && [ ! -f "$HOME/.config/kanshi/config" ]; then
  mkdir -p "$HOME/.config/kanshi"
  cp -a /workspace/configs/kanshi/.config/kanshi/. "$HOME/.config/kanshi/"
  printf '# Managed by Settings; automatic profiles resumed.\n' > "$HOME/.config/kanshi/kanso-settings.conf"
fi
if [ -d /workspace/configs/kitty/.config/kitty ] && [ ! -d "$HOME/.config/kitty" ]; then
  mkdir -p "$HOME/.config/kitty"
  cp -a /workspace/configs/kitty/.config/kitty/. "$HOME/.config/kitty/"
fi
if [ -f /workspace/settings/mimeapps-defaults.list ] && [ ! -f "$HOME/.config/mimeapps.list" ]; then
  cp /workspace/settings/mimeapps-defaults.list "$HOME/.config/mimeapps.list"
fi

# Seed authentic Sea Glass dark state and preferences if not already present.
STATE="$HOME/.local/state/kanso"
mkdir -p "$HOME/.config/kanso" "$STATE" "$HOME/.config/gtk-4.0" "$HOME/.config/gtk-3.0" "$HOME/.config/hypr"
if [ ! -f "$STATE/.managed-by-kanso" ]; then
  printf 'This directory is managed by kanso.\n' > "$STATE/.managed-by-kanso"
fi
touch "$STATE/hyprland-settings.lua" "$STATE/hyprland-motion.lua"
if [ -f /usr/share/kanso/themes/sea_glass/hyprland.lua ] && [ ! -f "$STATE/hyprland-theme.lua" ]; then
  cp /usr/share/kanso/themes/sea_glass/hyprland.lua "$STATE/hyprland-theme.lua"
fi
if [ -f /usr/share/kanso/themes/sea_glass/kittycolors.conf ] && [ ! -f "$STATE/kitty-theme.conf" ]; then
  cp /usr/share/kanso/themes/sea_glass/kittycolors.conf "$STATE/kitty-theme.conf"
fi
if [ ! -f "$HOME/.config/kanso/preferences.json" ] && [ -f /usr/share/kanso/settings/defaults.json ]; then
  cp /usr/share/kanso/settings/defaults.json "$HOME/.config/kanso/preferences.json"
fi
if [ ! -f "$STATE/gtk-apps-theme.json" ] && [ -f /usr/share/kanso/themes/sea_glass/palette.toml ]; then
  python3 - <<'PYSEED'
import json, tomllib
from pathlib import Path
home = Path.home()
state = home / ".local/state/kanso"
pal_path = Path("/usr/share/kanso/themes/sea_glass/palette.toml")
pal = dict(tomllib.loads(pal_path.read_text(encoding="utf-8"))["styling"]["palette"])
pal["surface_opacity"] = 0.7
pal["theme"] = "sea_glass"
pal["material"] = "sea_glass"
(state / "gtk-apps-theme.json").write_text(json.dumps(pal) + "\n", encoding="utf-8")
(state / "active-theme").write_text("sea_glass\n", encoding="utf-8")
(state / "appearance-mode").write_text("dark\n", encoding="utf-8")
wp = Path("/usr/share/kanso/wallpapers/sea-glass-platform-dark.png")
if wp.is_file():
    (state / "wallpaper-source").write_text(str(wp) + "\n", encoding="utf-8")
    (state / "current-wallpaper").write_bytes(wp.read_bytes())
PYSEED
fi
for d in "$HOME/.config/gtk-3.0" "$HOME/.config/gtk-4.0"; do
  if [ ! -f "$d/settings.ini" ]; then
    printf '[Settings]\ngtk-application-prefer-dark-theme=1\ngtk-icon-theme-name=Adwaita\ngtk-theme-name=Adwaita-dark\ngtk-font-name=Inter 10\n' > "$d/settings.ini"
  fi
done
date +%s > /tmp/kanso-runtime/last_used
"#;
    run_checked("docker", &["exec", cname, "bash", "-lc", script])?;
    Ok(())
}

fn inspect_label(cname: &str, key: &str) -> Option<String> {
    let fmt = format!("{{{{index .Config.Labels {:?}}}}}", key);
    let out = run_capture("docker", &["inspect", "-f", &fmt, cname]).ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if v.is_empty() || v == "<no value>" {
        None
    } else {
        Some(v)
    }
}

fn sync(name: &str, repo: Option<&Path>, json_out: bool) -> Result<()> {
    let clean = validate_name(name)?;
    let cname = container_name(&clean)?;
    let mount_mode = inspect_label(&cname, "kanso.lab.mount_mode").unwrap_or_default();
    let bound_repo = inspect_label(&cname, "kanso.lab.repo");

    let (mode_used, synced_from) = if mount_mode == "bind" && repo.is_none() {
        // Read-only bind mount is already live; just refresh icons/stubs/state links.
        wire_workspace_links_and_seed(&cname)?;
        (
            "bind-refresh",
            bound_repo.unwrap_or_else(|| "/workspace".to_string()),
        )
    } else if mount_mode == "bind" {
        let req = resolve_repo_root(repo)?;
        if bound_repo.as_deref() == Some(req.to_string_lossy().as_ref()) {
            wire_workspace_links_and_seed(&cname)?;
            ("bind-refresh", req.display().to_string())
        } else {
            bail!(
                "sandbox `{clean}` is bind-mounted to {} (restart with `--repo {}` or `--copy` to switch repos)",
                bound_repo.unwrap_or_default(),
                req.display()
            );
        }
    } else {
        let repo_root = resolve_repo_root(repo)?;
        stream_repo_into_container(&cname, &repo_root)?;
        wire_workspace_links_and_seed(&cname)?;
        ("copy-tar", repo_root.display().to_string())
    };

    if json_out {
        print_json(&json!({
            "name": clean,
            "mode": mode_used,
            "synced_from": synced_from,
            "ok": true
        }))
    } else {
        println!("Synced sandbox `{clean}` ({mode_used}: {synced_from})");
        Ok(())
    }
}

fn sandbox_exec_raw(cname: &str, script: &str, detach: bool) -> Result<std::process::Output> {
    let wrapped = format!(
        "source /tmp/kanso-runtime/session.env && date +%s > /tmp/kanso-runtime/last_used 2>/dev/null; {script}"
    );
    let mut args = vec!["exec"];
    if detach {
        args.push("-d");
    }
    args.extend([cname, "bash", "-lc", &wrapped]);
    run_capture("docker", &args)
}

fn exec_cmd(
    name: &str,
    detach: bool,
    cwd: Option<&str>,
    cmd: &[String],
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let joined = cmd
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let script = match cwd {
        Some(dir) => format!("cd {} && {joined}", shell_quote(dir)),
        None => joined,
    };

    let out = sandbox_exec_raw(&cname, &script, detach)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(1);

    if json_out {
        print_json(&json!({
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

fn query_state_json(cname: &str) -> Result<Value> {
    let py = r#"python3 - <<'PY'
import json, os, subprocess
from pathlib import Path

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
state_dir = Path.home() / ".local/state/kanso"
theme = (state_dir / "active-theme").read_text().strip() if (state_dir / "active-theme").is_file() else None
mode = (state_dir / "appearance-mode").read_text().strip() if (state_dir / "appearance-mode").is_file() else None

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
    "theme": theme,
    "mode": mode,
}))
PY"#;
    let out = sandbox_exec_raw(cname, py, false)?;
    if !out.status.success() {
        bail!(
            "failed to query sandbox state: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    serde_json::from_slice(&out.stdout)
        .context("failed to parse compositor state JSON from sandbox")
}

fn state(name: &str, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let val = query_state_json(&cname)?;
    if json_out {
        return print_json(&val);
    }

    let outputs = val["outputs"].as_array().map(|a| a.len()).unwrap_or(0);
    let windows = val["windows"].as_array().cloned().unwrap_or_default();
    let theme = val["theme"].as_str().unwrap_or("-");
    let mode = val["mode"].as_str().unwrap_or("-");
    println!(
        "Sandbox `{name}`: {outputs} output(s), {} window(s), theme={theme}/{mode}",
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

fn query_ui_tree_json(
    cname: &str,
    query: Option<&str>,
    role: Option<&str>,
    app: Option<&str>,
    all: bool,
    max_nodes: u32,
    activate: bool,
) -> Result<Value> {
    let mut cmd = format!("kanso-ui-tree --max-nodes {max_nodes}");
    if let Some(q) = query {
        cmd.push_str(&format!(" --query {}", shell_quote(q)));
    }
    if let Some(r) = role {
        cmd.push_str(&format!(" --role {}", shell_quote(r)));
    }
    if let Some(a) = app {
        cmd.push_str(&format!(" --app {}", shell_quote(a)));
    }
    if all {
        cmd.push_str(" --all");
    }
    if activate {
        cmd.push_str(" --activate");
    }
    let out = sandbox_exec_raw(cname, &cmd, false)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "kanso-ui-tree failed (rebuild sandbox image with `kanso-lab sandbox build` if outdated): {stderr}{stdout}"
        );
    }
    serde_json::from_slice(&out.stdout).context("failed to parse AT-SPI2 UI tree JSON")
}

fn ui_tree(
    name: &str,
    query: Option<&str>,
    role: Option<&str>,
    app: Option<&str>,
    all: bool,
    max_nodes: u32,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let val = query_ui_tree_json(&cname, query, role, app, all, max_nodes, false)?;
    if json_out {
        return print_json(&val);
    }
    let nodes = val["nodes"].as_array().cloned().unwrap_or_default();
    println!(
        "UI tree for sandbox `{name}` ({} widget(s){}):",
        nodes.len(),
        if val["truncated"].as_bool().unwrap_or(false) {
            ", truncated"
        } else {
            ""
        }
    );
    for n in &nodes {
        let role = n["role"].as_str().unwrap_or("");
        let label = n["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| n["text"].as_str())
            .unwrap_or("");
        if let Some(c) = n["center"].as_array() {
            println!(
                "  [{role}] {:?} center=({}, {})",
                label,
                c[0].as_i64().unwrap_or(0),
                c[1].as_i64().unwrap_or(0)
            );
        } else {
            println!("  [{role}] {:?}", label);
        }
    }
    Ok(())
}

fn find_window_match<'a>(state_val: &'a Value, needle: &str) -> Option<&'a Value> {
    let low = needle.to_ascii_lowercase();
    state_val["windows"].as_array()?.iter().find(|w| {
        let app_id = w["app_id"].as_str().unwrap_or("").to_ascii_lowercase();
        let title = w["title"].as_str().unwrap_or("").to_ascii_lowercase();
        app_id.contains(&low) || title.contains(&low)
    })
}

fn wait_inner(
    cname: &str,
    window: Option<&str>,
    text: Option<&str>,
    stable: bool,
    ms: u64,
    timeout_secs: u64,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut matched_window: Option<Value> = None;
    let mut matched_widget: Option<Value> = None;

    if window.is_some() || text.is_some() {
        loop {
            let win_ok = match window {
                Some(needle) => {
                    let st = query_state_json(cname)?;
                    if let Some(w) = find_window_match(&st, needle) {
                        matched_window = Some(w.clone());
                        true
                    } else {
                        false
                    }
                }
                None => true,
            };
            let text_ok = if win_ok {
                match text {
                    Some(needle) => {
                        let tree =
                            query_ui_tree_json(cname, Some(needle), None, None, false, 10, false)?;
                        if let Some(first) = tree["nodes"].as_array().and_then(|a| a.first()) {
                            matched_widget = Some(first.clone());
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                }
            } else {
                false
            };

            if win_ok && text_ok {
                break;
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out after {}s waiting for window={:?} text={:?}",
                    timeout_secs,
                    window,
                    text
                );
            }
            thread::sleep(Duration::from_millis(120));
        }
    }

    let mut settled_frames = 0u32;
    if stable {
        let mut prev_png: Option<Vec<u8>> = None;
        loop {
            let cap = sandbox_exec_raw(cname, "grim -", false)?;
            if cap.status.success() && !cap.stdout.is_empty() {
                if let Some(ref prev) = prev_png {
                    if let Ok((rep, _)) = diff_png(prev, &cap.stdout, 1, false) {
                        if rep.identical {
                            settled_frames += 1;
                            break;
                        }
                    }
                }
                prev_png = Some(cap.stdout);
                settled_frames += 1;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(160));
        }
    }

    if ms > 0 {
        thread::sleep(Duration::from_millis(ms));
    }

    Ok(json!({
        "ok": true,
        "window": matched_window,
        "widget": matched_widget,
        "stable": stable,
        "settled_frames": settled_frames,
        "settled_ms": ms,
    }))
}

fn wait_cmd(
    name: &str,
    window: Option<&str>,
    text: Option<&str>,
    stable: bool,
    ms: u64,
    timeout: u64,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let res = wait_inner(&cname, window, text, stable, ms, timeout)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Wait condition satisfied in sandbox `{name}`.");
        Ok(())
    }
}

fn launch_app(
    name: &str,
    app: &str,
    page: Option<&str>,
    no_wait: bool,
    timeout: u64,
    extra_args: &[String],
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let spec = resolve_kanso_app(app, page, extra_args)?;
    let log_path = format!("/tmp/kanso-runtime/logs/{}.log", spec.log_name);
    let cmd_str = format_app_cmd(&spec.argv);
    let launch_script = format!(
        "mkdir -p /tmp/kanso-runtime/logs && nohup {cmd_str} > {log} 2>&1 < /dev/null & echo $!",
        log = shell_quote(&log_path)
    );
    let out = sandbox_exec_raw(&cname, &launch_script, false)?;
    if !out.status.success() {
        bail!(
            "failed to launch `{}`: {}",
            spec.id,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let pid: u32 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);

    let mut mapped_window: Option<Value> = None;
    let is_layer_shell_app = matches!(
        spec.id,
        "apps" | "commands" | "themes" | "power" | "clipboard" | "wallpaper"
    );
    if !no_wait {
        let deadline = Instant::now() + Duration::from_secs(timeout.max(1));
        loop {
            let st = query_state_json(&cname)?;
            if let Some(w) = find_window_match(&st, spec.window_hint).or_else(|| {
                st["windows"].as_array().and_then(|arr| {
                    arr.iter()
                        .find(|w| w["pid"].as_u64() == Some(u64::from(pid)))
                })
            }) {
                mapped_window = Some(w.clone());
                // Short settle so GTK finishes its first paint frame.
                thread::sleep(Duration::from_millis(180));
                break;
            }
            // Layer-shell surfaces (themes, launcher, clipboard, wallpaper) appear in AT-SPI2
            // rather than Sway's XDG toplevel tree, so detect them cleanly without waiting for timeout.
            if is_layer_shell_app {
                if let Ok(tree) = query_ui_tree_json(&cname, None, None, None, false, 8, false) {
                    if tree["count"].as_u64().unwrap_or(0) > 0 {
                        thread::sleep(Duration::from_millis(150));
                        break;
                    }
                }
            }
            // Check if process exited early (crash or layer-shell single-instance handoff).
            if pid > 0 {
                let alive = sandbox_exec_raw(&cname, &format!("kill -0 {pid} 2>/dev/null"), false)?;
                if !alive.status.success() {
                    // Check once more if it handed off to an existing GApplication window.
                    let st2 = query_state_json(&cname)?;
                    if let Some(w) = find_window_match(&st2, spec.window_hint) {
                        mapped_window = Some(w.clone());
                        break;
                    }
                    let log_out = sandbox_exec_raw(
                        &cname,
                        &format!("tail -n 60 {}", shell_quote(&log_path)),
                        false,
                    )?;
                    bail!(
                        "app `{}` (PID {pid}) exited before mapping a window. Log ({log_path}):\n{}",
                        spec.id,
                        String::from_utf8_lossy(&log_out.stdout)
                    );
                }
            }
            if Instant::now() >= deadline {
                let log_out = sandbox_exec_raw(
                    &cname,
                    &format!("tail -n 40 {}", shell_quote(&log_path)),
                    false,
                )?;
                bail!(
                    "timed out waiting for `{}` window in sandbox `{name}`. Log:\n{}",
                    spec.id,
                    String::from_utf8_lossy(&log_out.stdout)
                );
            }
            thread::sleep(Duration::from_millis(120));
        }
    }

    if json_out {
        print_json(&json!({
            "name": name,
            "app": spec.id,
            "pid": pid,
            "log_path": log_path,
            "window": mapped_window,
        }))
    } else {
        println!(
            "Launched `{}` in sandbox `{name}` (PID {pid}, log {log_path})",
            spec.id
        );
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn screenshot_inner(
    paths: &LabPaths,
    clean_name: &str,
    cname: &str,
    out_path: Option<&Path>,
    grid: bool,
    crop: Option<&str>,
    window: Option<&str>,
    diff_baseline: Option<&Path>,
    diff_out: Option<&Path>,
) -> Result<(PathBuf, usize, Option<DiffReport>)> {
    let dest: PathBuf = match out_path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            p.to_path_buf()
        }
        None => default_capture_path(paths, "sandbox", clean_name)?,
    };

    let out = sandbox_exec_raw(cname, "grim -", false)?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!(
            "grim failed in sandbox `{clean_name}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let mut png_bytes = out.stdout;

    if let Some(win_needle) = window {
        let st = query_state_json(cname)?;
        let Some(w) = find_window_match(&st, win_needle) else {
            bail!(
                "no window matching {:?} found for --window crop",
                win_needle
            );
        };
        let x = w["at"][0].as_u64().unwrap_or(0) as u32;
        let y = w["at"][1].as_u64().unwrap_or(0) as u32;
        let ww = w["size"][0].as_u64().unwrap_or(0) as u32;
        let hh = w["size"][1].as_u64().unwrap_or(0) as u32;
        if ww > 0 && hh > 0 {
            png_bytes = crop_png(&png_bytes, x, y, ww, hh)?;
        }
    } else if let Some(rect_str) = crop {
        let (x, y, w, h) = parse_crop_rect(rect_str)?;
        png_bytes = crop_png(&png_bytes, x, y, w, h)?;
    }

    let diff_report = if let Some(base_path) = diff_baseline {
        let base_bytes = fs::read(base_path)
            .with_context(|| format!("failed to read baseline PNG {}", base_path.display()))?;
        let (report, visual) = diff_png(&base_bytes, &png_bytes, 2, diff_out.is_some())?;
        if let (Some(dp), Some(vis_bytes)) = (diff_out, visual) {
            if let Some(parent) = dp.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(dp, vis_bytes)?;
        }
        Some(report)
    } else {
        None
    };

    let final_bytes = if grid {
        overlay_grid_png(&png_bytes)?
    } else {
        png_bytes
    };
    fs::write(&dest, &final_bytes)
        .with_context(|| format!("failed to write screenshot to {}", dest.display()))?;

    Ok((dest, final_bytes.len(), diff_report))
}

#[allow(clippy::too_many_arguments)]
fn screenshot(
    paths: &LabPaths,
    name: &str,
    out_path: Option<&Path>,
    grid: bool,
    crop: Option<&str>,
    window: Option<&str>,
    diff_baseline: Option<&Path>,
    diff_out: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    let clean = validate_name(name)?;
    let cname = container_name(&clean)?;
    let (dest, bytes_len, diff_report) = screenshot_inner(
        paths,
        &clean,
        &cname,
        out_path,
        grid,
        crop,
        window,
        diff_baseline,
        diff_out,
    )?;

    if json_out {
        print_json(&json!({
            "name": clean,
            "path": dest.display().to_string(),
            "bytes": bytes_len,
            "grid": grid,
            "diff": diff_report,
        }))
    } else {
        println!("{}", dest.display());
        if let Some(ref rep) = diff_report {
            println!(
                "Diff vs baseline: {} changed pixel(s) ({:.2}%), identical={}",
                rep.changed_pixels, rep.diff_percent, rep.identical
            );
        }
        Ok(())
    }
}

fn resolve_semantic_target(
    cname: &str,
    text: &str,
    role: Option<&str>,
) -> Result<(u32, u32, Value)> {
    let tree = query_ui_tree_json(cname, Some(text), role, None, false, 50, false)?;
    let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
    if nodes.is_empty() {
        bail!("no visible UI widget found matching text={text:?} role={role:?}");
    }
    // Prefer exact-name actionable widgets with valid screen center coordinates.
    let text_low = text.trim().to_ascii_lowercase();
    let best = nodes
        .iter()
        .filter(|n| n.get("center").and_then(Value::as_array).is_some())
        .max_by_key(|n| {
            let name_low = n["name"].as_str().unwrap_or("").trim().to_ascii_lowercase();
            let has_actions = n["actions"]
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            let exact = name_low == text_low;
            let interactive_role = matches!(
                n["role"].as_str().unwrap_or(""),
                "push button"
                    | "toggle button"
                    | "switch"
                    | "check box"
                    | "radio button"
                    | "list item"
                    | "page tab"
                    | "menu item"
                    | "entry"
                    | "text"
                    | "combo box"
            );
            (exact, has_actions, interactive_role)
        })
        .cloned();

    let Some(chosen) = best else {
        bail!(
            "matched widget for {text:?} has no screen coordinates (found {} node(s))",
            nodes.len()
        );
    };
    let cx = chosen["center"][0].as_u64().unwrap_or(0) as u32;
    let cy = chosen["center"][1].as_u64().unwrap_or(0) as u32;
    Ok((cx, cy, chosen))
}

#[allow(clippy::too_many_arguments)]
fn click_inner(
    cname: &str,
    x: Option<u32>,
    y: Option<u32>,
    text: Option<&str>,
    role: Option<&str>,
    button: MouseButton,
    double: bool,
) -> Result<Value> {
    let (tx, ty, matched_widget) = if let Some(label) = text {
        let (cx, cy, w) = resolve_semantic_target(cname, label, role)?;
        (cx, cy, Some(w))
    } else if let (Some(px), Some(py)) = (x, y) {
        (px, py, None)
    } else {
        bail!("provide pixel coordinates `<x> <y>` or `--text <label>`");
    };

    let action = if double { "double-click" } else { "click" };
    // Uses $KANSO_LAB_WIDTH/$KANSO_LAB_HEIGHT already in session.env (single docker exec!).
    let script = format!(
        "kanso-wl-pointer {action} {tx} {ty} \"${{KANSO_LAB_WIDTH:-1280}}\" \"${{KANSO_LAB_HEIGHT:-800}}\" {}",
        button.as_str()
    );
    let out = sandbox_exec_raw(cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer {action} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(json!({
        "action": action,
        "x": tx,
        "y": ty,
        "button": button.as_str(),
        "widget": matched_widget,
    }))
}

#[allow(clippy::too_many_arguments)]
fn click(
    name: &str,
    x: Option<u32>,
    y: Option<u32>,
    text: Option<&str>,
    role: Option<&str>,
    button: MouseButton,
    double: bool,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let res = click_inner(&cname, x, y, text, role, button, double)?;
    if json_out {
        print_json(&res)
    } else {
        println!(
            "Sent {} ({}) at ({}, {})",
            res["action"].as_str().unwrap_or("click"),
            button.as_str(),
            res["x"].as_u64().unwrap_or(0),
            res["y"].as_u64().unwrap_or(0)
        );
        Ok(())
    }
}

fn move_pointer_inner(cname: &str, x: u32, y: u32) -> Result<Value> {
    let script = format!(
        "kanso-wl-pointer move {x} {y} \"${{KANSO_LAB_WIDTH:-1280}}\" \"${{KANSO_LAB_HEIGHT:-800}}\""
    );
    let out = sandbox_exec_raw(cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer move failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(json!({ "action": "move", "x": x, "y": y }))
}

fn move_pointer(name: &str, x: u32, y: u32, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let res = move_pointer_inner(&cname, x, y)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Moved pointer to ({x}, {y})");
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn drag_inner(
    cname: &str,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    button: MouseButton,
    steps: u32,
) -> Result<Value> {
    let script = format!(
        "kanso-wl-pointer drag {x1} {y1} {x2} {y2} \"${{KANSO_LAB_WIDTH:-1280}}\" \"${{KANSO_LAB_HEIGHT:-800}}\" {} {steps}",
        button.as_str()
    );
    let out = sandbox_exec_raw(cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer drag failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(json!({
        "action": "drag",
        "from": [x1, y1],
        "to": [x2, y2],
        "button": button.as_str(),
        "steps": steps,
    }))
}

#[allow(clippy::too_many_arguments)]
fn drag(
    name: &str,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
    button: MouseButton,
    steps: u32,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let res = drag_inner(&cname, x1, y1, x2, y2, button, steps)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Dragged ({x1}, {y1}) -> ({x2}, {y2})");
        Ok(())
    }
}

fn scroll_inner(cname: &str, x: u32, y: u32, delta: f64, horizontal: f64) -> Result<Value> {
    let script = format!(
        "kanso-wl-pointer scroll {x} {y} \"${{KANSO_LAB_WIDTH:-1280}}\" \"${{KANSO_LAB_HEIGHT:-800}}\" {delta} {horizontal}"
    );
    let out = sandbox_exec_raw(cname, &script, false)?;
    if !out.status.success() {
        bail!(
            "pointer scroll failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(json!({ "action": "scroll", "x": x, "y": y, "delta": delta, "horizontal": horizontal }))
}

fn scroll(name: &str, x: u32, y: u32, delta: f64, horizontal: f64, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let res = scroll_inner(&cname, x, y, delta, horizontal)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Scrolled ({delta}, {horizontal}) at ({x}, {y})");
        Ok(())
    }
}

fn send_key_inner(cname: &str, combo: &str) -> Result<Value> {
    let wtype_args = combo_to_wtype_args(combo)?;
    let cmd_str = format!(
        "wtype {}",
        wtype_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let out = sandbox_exec_raw(cname, &cmd_str, false)?;
    if !out.status.success() {
        bail!("wtype key failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(json!({ "action": "key", "combo": combo }))
}

fn send_key(name: &str, combo: &str, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let res = send_key_inner(&cname, combo)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Sent key `{combo}`");
        Ok(())
    }
}

fn type_text_inner(cname: &str, text: &str) -> Result<Value> {
    let cmd_str = format!("wtype -- {}", shell_quote(text));
    let out = sandbox_exec_raw(cname, &cmd_str, false)?;
    if !out.status.success() {
        bail!(
            "wtype text failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(json!({ "action": "type", "length": text.chars().count() }))
}

fn type_text(name: &str, text: &str, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let res = type_text_inner(&cname, text)?;
    if json_out {
        print_json(&res)
    } else {
        println!("Typed {} character(s)", text.chars().count());
        Ok(())
    }
}

fn apply_theme_inner(cname: &str, theme: &str, mode: Option<&str>) -> Result<Value> {
    let eff_mode = match mode {
        Some(m) => {
            let lower = m.trim().to_ascii_lowercase();
            if lower != "dark" && lower != "light" {
                bail!("invalid mode {m:?} (expected `dark` or `light`)");
            }
            lower
        }
        None => "dark".to_string(),
    };

    // Compile and apply the requested Kanso OS theme directly via theme_engine.py without
    // requiring KDE Plasma (kwriteconfig6) inside the lean headless GTK4 sandbox.
    let py = format!(
        r#"python3 - {theme_arg} {mode_arg} <<'PYTHEME'
import json, sys, tomllib
from pathlib import Path

sys.path.insert(0, "/usr/lib/kanso/scripts")
import theme_engine

raw_theme = sys.argv[1]
mode = sys.argv[2]
theme_id = theme_engine.normalize_theme_id(raw_theme)
tdir = theme_engine.theme_directory(theme_id)
if tdir is None or not tdir.is_dir():
    sys.stderr.write(f"unknown theme: {{raw_theme}}\n")
    sys.exit(1)

pal_file = tdir / ("palette-light.toml" if mode == "light" and (tdir / "palette-light.toml").is_file() else "palette.toml")
if not pal_file.is_file():
    sys.stderr.write(f"palette file missing in {{tdir}}\n")
    sys.exit(1)

doc = tomllib.loads(pal_file.read_text(encoding="utf-8"))
pal = dict(doc.get("styling", {{}}).get("palette", {{}}))
pal["surface_opacity"] = 0.7
pal["theme"] = theme_id
pal["material"] = theme_id

home = Path.home()
state = home / ".local/state/kanso"
state.mkdir(parents=True, exist_ok=True)
(state / ".managed-by-kanso").write_text("This directory is managed by kanso.\n", encoding="utf-8")
(state / "gtk-apps-theme.json").write_text(json.dumps(pal) + "\n", encoding="utf-8")
(state / "active-theme").write_text(f"{{theme_id}}\n", encoding="utf-8")
(state / "appearance-mode").write_text(f"{{mode}}\n", encoding="utf-8")

wp = theme_engine.theme_wallpaper(tdir, mode)
if wp is not None and wp.is_file():
    (state / "wallpaper-source").write_text(str(wp) + "\n", encoding="utf-8")
    (state / "current-wallpaper").write_bytes(wp.read_bytes())

prefer_dark = "0" if mode == "light" else "1"
gtk_theme = "Adwaita" if mode == "light" else "Adwaita-dark"
for dname in ("gtk-3.0", "gtk-4.0"):
    d = home / ".config" / dname
    d.mkdir(parents=True, exist_ok=True)
    (d / "settings.ini").write_text(
        f"[Settings]\ngtk-application-prefer-dark-theme={{prefer_dark}}\ngtk-icon-theme-name=Adwaita\ngtk-theme-name={{gtk_theme}}\ngtk-font-name=Inter 10\n",
        encoding="utf-8",
    )

prefs_path = home / ".config/kanso/preferences.json"
if prefs_path.is_file():
    prefs = json.loads(prefs_path.read_text(encoding="utf-8"))
    prefs.setdefault("appearance", {{}}).update(theme=theme_id, mode=mode)
    prefs_path.write_text(json.dumps(prefs, indent=2) + "\n", encoding="utf-8")

print(json.dumps({{"theme": theme_id, "mode": mode, "palette": str(pal_file), "ok": True}}))
PYTHEME"#,
        theme_arg = shell_quote(theme),
        mode_arg = shell_quote(&eff_mode),
    );
    let out = sandbox_exec_raw(cname, &py, false)?;
    if !out.status.success() {
        bail!(
            "theme switch failed: {}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
    }
    serde_json::from_slice(&out.stdout).context("failed to parse theme switch result")
}

fn set_theme(name: &str, theme: &str, mode: Option<&str>, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    let res = apply_theme_inner(&cname, theme, mode)?;
    if json_out {
        print_json(&res)
    } else {
        println!(
            "Switched sandbox `{name}` theme to `{theme}`{}",
            mode.map(|m| format!(" ({m})")).unwrap_or_default()
        );
        Ok(())
    }
}

fn batch(
    paths: &LabPaths,
    name: &str,
    file: Option<&Path>,
    steps_inline: Option<&str>,
    json_out: bool,
) -> Result<()> {
    let clean = validate_name(name)?;
    let cname = container_name(&clean)?;
    let raw = if let Some(path) = file {
        fs::read_to_string(path)
            .with_context(|| format!("failed to read batch file {}", path.display()))?
    } else if let Some(s) = steps_inline {
        s.to_string()
    } else {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    };

    let steps = parse_batch_steps(&raw).context("failed to parse batch steps JSON")?;
    let mut results = Vec::with_capacity(steps.len());
    for (idx, step) in steps.into_iter().enumerate() {
        let res = match step {
            BatchStep::Click {
                x,
                y,
                text,
                role,
                button,
                double,
            } => click_inner(
                &cname,
                x,
                y,
                text.as_deref(),
                role.as_deref(),
                parse_mouse_button(&button)?,
                double,
            )?,
            BatchStep::Move { x, y } => move_pointer_inner(&cname, x, y)?,
            BatchStep::Drag {
                x1,
                y1,
                x2,
                y2,
                button,
                steps,
            } => drag_inner(&cname, x1, y1, x2, y2, parse_mouse_button(&button)?, steps)?,
            BatchStep::Scroll {
                x,
                y,
                delta,
                horizontal,
            } => scroll_inner(&cname, x, y, delta, horizontal)?,
            BatchStep::Key { combo } => send_key_inner(&cname, &combo)?,
            BatchStep::Type { text } => type_text_inner(&cname, &text)?,
            BatchStep::Wait {
                window,
                text,
                stable,
                ms,
                timeout,
            } => wait_inner(
                &cname,
                window.as_deref(),
                text.as_deref(),
                stable,
                ms,
                timeout,
            )?,
            BatchStep::Screenshot {
                out,
                grid,
                crop,
                window,
                diff,
            } => {
                let (dest, bytes, rep) = screenshot_inner(
                    paths,
                    &clean,
                    &cname,
                    out.as_deref().map(Path::new),
                    grid,
                    crop.as_deref(),
                    window.as_deref(),
                    diff.as_deref().map(Path::new),
                    None,
                )?;
                json!({
                    "action": "screenshot",
                    "path": dest.display().to_string(),
                    "bytes": bytes,
                    "grid": grid,
                    "diff": rep,
                })
            }
            BatchStep::UiTree { query, role } => query_ui_tree_json(
                &cname,
                query.as_deref(),
                role.as_deref(),
                None,
                false,
                100,
                false,
            )?,
            BatchStep::State => query_state_json(&cname)?,
            BatchStep::Theme { theme, mode } => apply_theme_inner(&cname, &theme, mode.as_deref())?,
            BatchStep::Exec { cmd } => {
                let joined = cmd
                    .iter()
                    .map(|s| shell_quote(s))
                    .collect::<Vec<_>>()
                    .join(" ");
                let out = sandbox_exec_raw(&cname, &joined, false)?;
                json!({
                    "action": "exec",
                    "exit_code": out.status.code().unwrap_or(1),
                    "stdout": String::from_utf8_lossy(&out.stdout),
                    "stderr": String::from_utf8_lossy(&out.stderr),
                })
            }
        };
        results.push(json!({ "step": idx, "result": res }));
    }

    if json_out {
        print_json(&json!({ "name": clean, "steps_run": results.len(), "results": results }))
    } else {
        println!(
            "Completed {} batch step(s) in sandbox `{clean}`.",
            results.len()
        );
        Ok(())
    }
}

fn logs(
    name: &str,
    app: Option<&str>,
    compositor: bool,
    tail: usize,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let script = if compositor {
        format!("tail -n {tail} /tmp/kanso-runtime/compositor.log 2>/dev/null || true")
    } else if let Some(app_name) = app {
        let clean_app = validate_name(app_name)?;
        format!(
            "tail -n {tail} {} 2>/dev/null || echo '(no log for {clean_app})'",
            shell_quote(&format!("/tmp/kanso-runtime/logs/{clean_app}.log"))
        )
    } else {
        format!(
            "for f in /tmp/kanso-runtime/logs/*.log /tmp/kanso-runtime/compositor.log; do \
               [ -f \"$f\" ] || continue; \
               echo \"=== $(basename \"$f\") ===\"; \
               tail -n {tail} \"$f\"; \
             done"
        )
    };
    let out = sandbox_exec_raw(&cname, &script, false)?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    if json_out {
        print_json(&json!({
            "name": name,
            "app": app,
            "compositor": compositor,
            "log": text,
        }))
    } else {
        print!("{text}");
        Ok(())
    }
}

fn run_tests(
    name: &str,
    pattern: &str,
    ruff: bool,
    release_check: bool,
    json_out: bool,
) -> Result<()> {
    let cname = container_name(name)?;
    let mut parts = vec![format!(
        "cd /workspace && unset KANSO_PACKAGED && python3 scripts/run_tests.py --pattern {}",
        shell_quote(pattern)
    )];
    if release_check {
        parts.push(
            "cd /workspace && unset KANSO_PACKAGED && python3 scripts/project_metadata.py --check"
                .to_string(),
        );
    }
    if ruff {
        parts.push(
            "cd /workspace && ruff check --cache-dir /tmp/kanso-ruff-cache scripts tests"
                .to_string(),
        );
    }
    let script = parts.join(" && ");
    let out = sandbox_exec_raw(&cname, &script, false)?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let code = out.status.code().unwrap_or(1);

    if json_out {
        print_json(&json!({
            "name": name,
            "pattern": pattern,
            "ruff": ruff,
            "release_check": release_check,
            "exit_code": code,
            "ok": out.status.success(),
            "stdout": stdout,
            "stderr": stderr,
        }))?;
        if !out.status.success() {
            bail!("sandbox tests failed with exit code {code}");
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
        bail!("sandbox tests failed with exit code {code}");
    }
    Ok(())
}

fn reset_sandbox(name: &str, json_out: bool) -> Result<()> {
    let cname = container_name(name)?;
    // Close all Sway windows and clean user state while keeping the compositor + AT-SPI2 alive.
    let reset_script = r#"
swaymsg '[all] kill' >/dev/null 2>&1 || true
rm -rf "$HOME/.config/kanso" "$HOME/.local/state/kanso" "$HOME/.config/hypr" "$HOME/.config/kanshi" /tmp/kanso-runtime/logs/*
"#;
    let _ = sandbox_exec_raw(&cname, reset_script, false)?;
    wire_workspace_links_and_seed(&cname)?;

    if json_out {
        print_json(&json!({ "name": name, "reset": true }))
    } else {
        println!("Reset sandbox `{name}` user state and closed all windows.");
        Ok(())
    }
}

pub fn sandbox_last_used_unix(cname: &str) -> Option<u64> {
    let out = run_capture(
        "docker",
        &["exec", cname, "cat", "/tmp/kanso-runtime/last_used"],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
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
            "{{.Names}}\t{{.State}}\t{{.Status}}\t{{.Label \"kanso.lab.resolution\"}}\t{{.Label \"kanso.lab.repo\"}}\t{{.Label \"kanso.lab.mount_mode\"}}\t{{.Label \"kanso.lab.ram_mb\"}}\t{{.Label \"kanso.lab.ttl_mins\"}}\t{{.Label \"kanso.lab.created_unix\"}}",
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
        let state_str = cols.get(1).copied().unwrap_or("");
        let running = state_str.eq_ignore_ascii_case("running");
        let status = cols.get(2).copied().unwrap_or("").to_string();
        let opt_str = |idx: usize| -> Option<String> {
            cols.get(idx)
                .copied()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        items.push(SandboxInfo {
            name: short,
            container: cname,
            status,
            running,
            resolution: opt_str(3),
            repo: opt_str(4),
            mount_mode: opt_str(5),
            ram_mb: opt_str(6).and_then(|s| s.parse().ok()),
            ttl_mins: opt_str(7).and_then(|s| s.parse().ok()),
            created_unix: opt_str(8).and_then(|s| s.parse().ok()),
        });
    }
    Ok(items)
}

fn stop(name: Option<&str>, all: bool, json_out: bool) -> Result<()> {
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

    if json_out {
        print_json(&json!({ "stopped": removed }))
    } else if removed.is_empty() {
        println!("No sandboxes running.");
        Ok(())
    } else {
        println!("Stopped sandbox(es): {}", removed.join(", "));
        Ok(())
    }
}

fn list(json_out: bool) -> Result<()> {
    let items = list_containers()?;
    if json_out {
        return print_json(&items);
    }
    if items.is_empty() {
        println!("No sandboxes found. Start one with: kanso-lab sandbox start <name>");
        return Ok(());
    }
    for item in items {
        println!(
            "  {:<20} {:<11} {:<6} {}",
            item.name,
            item.resolution.as_deref().unwrap_or("-"),
            item.mount_mode.as_deref().unwrap_or("-"),
            item.status
        );
    }
    Ok(())
}
