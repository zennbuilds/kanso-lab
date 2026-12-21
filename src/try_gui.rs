use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};

use crate::cidata::{normalize_keyboard, SUPPORTED_KEYBOARDS};
use crate::doctor::{find_ovmf_pair, find_qemu_tool, find_remote_viewer};
use crate::try_vm::{
    check_host_accel, detect_missing_tools_install_plan, detect_tracked_tool_removal_plan,
    discover_isos, download_iso_release_with_progress, effective_keyboard, gui_install_command,
    host_cpus, launch_live_with_hook, qemu_has_spice, reclaimable_bytes, recommended_try_cpus,
    recommended_try_ram_mb, record_installed_tools, resolve_host_viewer,
    resolve_latest_iso_release, send_qmp_command, uninstall_with_paths, DownloadProgress,
    HostAccelStatus, InstallPlan, IsoRelease, ResolvedViewer, ToolSnapshot, TryPaths, TryState,
    TryUninstallArgs, ViewerMode, DEFAULT_RESOLUTION, KANSO_DOWNLOAD_URL, KANSO_SHORTCUTS,
};
#[cfg(target_os = "linux")]
use crate::util::command_exists;
use crate::util::{format_bytes, host_ram_mb};

/// Official Kanso OS logo (`kanso-os/assets/brand/kanso-logo.svg`), served at `/icon.svg`.
pub const KANSO_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512" width="512" height="512" role="img" aria-label="Kanso OS">
  <title>Kanso OS</title>
  <rect x="24" y="24" width="464" height="464" rx="112" ry="112" fill="#14161b" stroke="#383d48" stroke-width="10"/>
  <polygon fill="#f4f6fa" points="124,116 202,116 202,396 124,396"/>
  <polygon fill="#f4f6fa" points="228,116 396,116 228,284"/>
  <polygon fill="#f4f6fa" points="304,242 396,334 396,396 322,396 242,316"/>
</svg>
"##;

#[derive(Debug, Args, Default, Clone)]
pub struct GuiArgs {
    /// Port to bind the local launcher server on 127.0.0.1 (0 picks a free port)
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// Print the launcher URL without automatically opening a browser window
    #[arg(long)]
    pub no_open: bool,
}

/// Returns true when the current process appears to have a graphical desktop session.
pub fn has_graphical_display() -> bool {
    if cfg!(target_os = "windows") || cfg!(target_os = "macos") {
        return true;
    }
    if std::env::var_os("SSH_CONNECTION").is_some()
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
    {
        return false;
    }
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[derive(Debug, Clone, Serialize)]
struct JobState {
    kind: String,
    active: bool,
    phase: String,
    message: String,
    bytes_done: u64,
    bytes_total: Option<u64>,
    percent: Option<u8>,
    speed_bps: Option<u64>,
    eta_secs: Option<u64>,
    error: Option<String>,
}

impl Default for JobState {
    fn default() -> Self {
        Self {
            kind: "idle".to_string(),
            active: false,
            phase: "idle".to_string(),
            message: String::new(),
            bytes_done: 0,
            bytes_total: None,
            percent: None,
            speed_bps: None,
            eta_secs: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RunningSession {
    pid: u32,
    qmp_port: Option<u16>,
    viewer: ResolvedViewer,
    started_unix: u64,
    keyboard: String,
    ram_mb: u32,
    cpus: u32,
}

#[derive(Debug, Clone, Serialize)]
struct KeyboardOption {
    code: &'static str,
    label: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct ShortcutItem {
    keys: &'static str,
    desc: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct GuiStatusSnapshot {
    os: String,
    arch: String,
    qemu_ready: bool,
    ovmf_ready: bool,
    tools_ready: bool,
    viewer_ready: bool,
    virt_viewer_installed: bool,
    default_viewer: ResolvedViewer,
    install_plan: Option<InstallPlan>,
    tracked_removal: Option<InstallPlan>,
    accel: HostAccelStatus,
    recommended_ram_mb: u32,
    recommended_cpus: u32,
    keyboard: String,
    keyboards: Vec<KeyboardOption>,
    shortcuts: Vec<ShortcutItem>,
    download_url: &'static str,
    cached_iso_name: Option<String>,
    cached_iso_size_label: Option<String>,
    reclaimable_bytes: u64,
    reclaimable_label: String,
    latest_release: Option<IsoRelease>,
    job: JobState,
    running: Option<RunningSession>,
    session_completed: bool,
    uninstalled: bool,
}

struct ServerState {
    paths: TryPaths,
    token: String,
    job: Mutex<JobState>,
    running: Mutex<Option<RunningSession>>,
    latest_release: Mutex<Option<IsoRelease>>,
    session_completed: AtomicBool,
    uninstalled: AtomicBool,
    last_heartbeat: Mutex<Instant>,
    client_seen: AtomicBool,
    client_closed: Mutex<Option<Instant>>,
    shutdown: AtomicBool,
}

#[derive(Debug, Deserialize)]
struct LaunchRequest {
    keyboard: Option<String>,
    ram_mb: Option<u32>,
    cpus: Option<u32>,
    viewer: Option<ViewerMode>,
    fullscreen: Option<bool>,
    local_iso: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KeyboardRequest {
    keyboard: String,
}

#[derive(Debug, Deserialize)]
struct UninstallRequest {
    remove_deps: Option<bool>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn fallback_session_bytes() -> [u8; 24] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id() as u128;
    let mut seed = nanos ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15_u128;
    let mut out = [0u8; 24];
    for b in &mut out {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *b = (seed & 0xff) as u8;
    }
    out
}

fn generate_session_token() -> String {
    #[cfg(unix)]
    let buf = {
        let mut raw = [0u8; 24];
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut raw).is_ok() {
                raw
            } else {
                fallback_session_bytes()
            }
        } else {
            fallback_session_bytes()
        }
    };
    #[cfg(not(unix))]
    let buf = fallback_session_bytes();

    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn build_snapshot(state: &ServerState) -> GuiStatusSnapshot {
    let qemu_ready = find_qemu_tool("qemu-system-x86_64").is_some();
    let ovmf_ready = find_ovmf_pair().is_some();
    let tools_ready = qemu_ready && ovmf_ready;
    let virt_viewer_installed = find_remote_viewer().is_some();
    let wants_virt_viewer = cfg!(any(target_os = "linux", target_os = "windows"));
    let viewer_ready = if wants_virt_viewer {
        virt_viewer_installed || (tools_ready && !qemu_has_spice())
    } else {
        true
    };
    let default_viewer = resolve_host_viewer(ViewerMode::Auto).unwrap_or(ResolvedViewer::Sdl);
    let install_plan = if tools_ready && viewer_ready {
        None
    } else {
        detect_missing_tools_install_plan(!tools_ready, !viewer_ready)
    };
    let saved_state = TryState::load(&state.paths);
    let tracked_removal = detect_tracked_tool_removal_plan(&saved_state);
    let keyboard = effective_keyboard(&state.paths, None);
    let isos = discover_isos(&state.paths);
    let cached = isos.first();
    let bytes = reclaimable_bytes(&state.paths);
    let latest_release = state.latest_release.lock().unwrap().clone();

    GuiStatusSnapshot {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        qemu_ready,
        ovmf_ready,
        tools_ready,
        viewer_ready,
        virt_viewer_installed,
        default_viewer,
        install_plan,
        tracked_removal,
        accel: check_host_accel(),
        recommended_ram_mb: recommended_try_ram_mb(host_ram_mb()),
        recommended_cpus: recommended_try_cpus(host_cpus()),
        keyboard,
        keyboards: SUPPORTED_KEYBOARDS
            .iter()
            .map(|(code, label)| KeyboardOption { code, label })
            .collect(),
        shortcuts: KANSO_SHORTCUTS
            .iter()
            .map(|(keys, desc)| ShortcutItem { keys, desc })
            .collect(),
        download_url: KANSO_DOWNLOAD_URL,
        cached_iso_name: cached.map(|i| i.file_name.clone()),
        cached_iso_size_label: cached.map(|i| format_bytes(i.size_bytes)),
        reclaimable_bytes: bytes,
        reclaimable_label: format_bytes(bytes),
        latest_release,
        job: state.job.lock().unwrap().clone(),
        running: state.running.lock().unwrap().clone(),
        session_completed: state.session_completed.load(Ordering::Relaxed),
        uninstalled: state.uninstalled.load(Ordering::Relaxed),
    }
}

/// Open the launcher URL in a clean standalone app window (Edge/Chrome/Chromium `--app=`)
/// when available, falling back to the user's default browser.
pub fn open_launcher_window(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let app_arg = format!("--app={url}");
        let candidates = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        for exe in candidates {
            if std::path::Path::new(exe).is_file()
                && Command::new(exe)
                    .args([&app_arg, "--window-size=540,680"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return;
            }
        }
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "linux")]
    {
        let app_arg = format!("--app={url}");
        for browser in [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "brave",
            "microsoft-edge",
        ] {
            if command_exists(browser)
                && Command::new(browser)
                    .args([&app_arg, "--window-size=540,680"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return;
            }
        }
        if command_exists("xdg-open") {
            let _ = Command::new("xdg-open")
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    #[cfg(target_os = "macos")]
    {
        let app_arg = format!("--app={url}");
        for exe in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            if std::path::Path::new(exe).is_file()
                && Command::new(exe)
                    .args([&app_arg, "--window-size=540,680"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
            {
                return;
            }
        }
        let _ = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

pub fn run(paths: &TryPaths, args: &GuiArgs) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", args.port))
        .with_context(|| format!("failed to bind launcher UI on 127.0.0.1:{}", args.port))?;
    listener
        .set_nonblocking(true)
        .context("failed to set non-blocking mode on launcher listener")?;
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}/");

    let state = Arc::new(ServerState {
        paths: paths.clone(),
        token: generate_session_token(),
        job: Mutex::new(JobState::default()),
        running: Mutex::new(None),
        latest_release: Mutex::new(None),
        session_completed: AtomicBool::new(false),
        uninstalled: AtomicBool::new(false),
        last_heartbeat: Mutex::new(Instant::now()),
        client_seen: AtomicBool::new(false),
        client_closed: Mutex::new(None),
        shutdown: AtomicBool::new(false),
    });

    // Fetch latest release size/version metadata in the background so the welcome card opens instantly.
    {
        let bg = Arc::clone(&state);
        std::thread::spawn(move || {
            if let Ok(rel) = resolve_latest_iso_release() {
                *bg.latest_release.lock().unwrap() = Some(rel);
            }
        });
    }

    println!("Try Kanso OS launcher ready at {url}");
    if !args.no_open {
        open_launcher_window(&url);
    }

    while !state.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let st = Arc::clone(&state);
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &st, port);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(60));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(120));
            }
        }

        // Auto-exit cleanly once the UI tab closes (5s grace for page reloads) and no VM/job is active.
        let busy = state.job.lock().unwrap().active || state.running.lock().unwrap().is_some();
        if !busy && !args.no_open && state.client_seen.load(Ordering::Relaxed) {
            if let Some(closed_at) = *state.client_closed.lock().unwrap() {
                if closed_at.elapsed() >= Duration::from_secs(5) {
                    break;
                }
            }
            if state.last_heartbeat.lock().unwrap().elapsed() >= Duration::from_secs(20) {
                break;
            }
        }
    }

    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    let n = reader.read_line(&mut first)?;
    if n == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_string();
    let path = parts[1].split('?').next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0).min(1024 * 1024);
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn write_json<T: Serialize>(stream: &mut TcpStream, status: &str, value: &T) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    write_response(stream, status, "application/json; charset=utf-8", &body)
}

fn is_valid_host_header(headers: &HashMap<String, String>, port: u16) -> bool {
    match headers.get("host") {
        Some(h) => {
            h == &format!("127.0.0.1:{port}")
                || h == &format!("localhost:{port}")
                || h == "127.0.0.1"
                || h == "localhost"
        }
        None => true,
    }
}

fn is_authorized(headers: &HashMap<String, String>, expected_token: &str) -> bool {
    headers
        .get("x-kanso-token")
        .is_some_and(|t| t == expected_token)
}

fn handle_connection(mut stream: TcpStream, state: &Arc<ServerState>, port: u16) -> Result<()> {
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };

    if !is_valid_host_header(&req.headers, port) {
        return write_response(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            b"Forbidden host",
        );
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            state.client_seen.store(true, Ordering::Relaxed);
            *state.client_closed.lock().unwrap() = None;
            *state.last_heartbeat.lock().unwrap() = Instant::now();
            let html = INDEX_HTML.replace("__KANSO_SESSION_TOKEN__", &state.token);
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            )
        }
        ("GET", "/icon.svg") => write_response(
            &mut stream,
            "200 OK",
            "image/svg+xml; charset=utf-8",
            KANSO_ICON_SVG.as_bytes(),
        ),
        ("GET", "/api/status") => {
            state.client_seen.store(true, Ordering::Relaxed);
            *state.client_closed.lock().unwrap() = None;
            *state.last_heartbeat.lock().unwrap() = Instant::now();
            let snap = build_snapshot(state);
            write_json(&mut stream, "200 OK", &snap)
        }
        ("POST", "/api/bye") => {
            *state.client_closed.lock().unwrap() = Some(Instant::now());
            write_response(&mut stream, "204 No Content", "text/plain", b"")
        }
        ("POST", _) if !is_authorized(&req.headers, &state.token) => write_json(
            &mut stream,
            "403 Forbidden",
            &serde_json::json!({ "error": "Invalid session token" }),
        ),
        ("POST", "/api/keyboard") => {
            let payload: KeyboardRequest = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        "400 Bad Request",
                        &serde_json::json!({ "error": format!("Invalid request: {e}") }),
                    );
                }
            };
            let norm = normalize_keyboard(&payload.keyboard);
            let mut saved = TryState::load(&state.paths);
            saved.keyboard = Some(norm.clone());
            let _ = saved.save(&state.paths);
            write_json(
                &mut stream,
                "200 OK",
                &serde_json::json!({ "keyboard": norm }),
            )
        }
        ("POST", "/api/install-tools") => {
            if state.job.lock().unwrap().active {
                return write_json(
                    &mut stream,
                    "409 Conflict",
                    &serde_json::json!({ "error": "Another task is already running." }),
                );
            }
            let missing_core =
                find_qemu_tool("qemu-system-x86_64").is_none() || find_ovmf_pair().is_none();
            let missing_vv = cfg!(any(target_os = "linux", target_os = "windows"))
                && find_remote_viewer().is_none()
                && (missing_core || qemu_has_spice());
            let Some(plan) = detect_missing_tools_install_plan(missing_core, missing_vv) else {
                return write_json(
                    &mut stream,
                    "400 Bad Request",
                    &serde_json::json!({ "error": "No automatic package installer was detected on this system." }),
                );
            };
            start_install_tools_job(Arc::clone(state), plan, missing_core);
            write_json(
                &mut stream,
                "202 Accepted",
                &serde_json::json!({ "ok": true }),
            )
        }
        ("POST", "/api/launch") => {
            if state.job.lock().unwrap().active || state.running.lock().unwrap().is_some() {
                return write_json(
                    &mut stream,
                    "409 Conflict",
                    &serde_json::json!({ "error": "Kanso OS is already preparing or running." }),
                );
            }
            let payload: LaunchRequest =
                serde_json::from_slice(&req.body).unwrap_or(LaunchRequest {
                    keyboard: None,
                    ram_mb: None,
                    cpus: None,
                    viewer: None,
                    fullscreen: None,
                    local_iso: None,
                });
            start_launch_job(Arc::clone(state), payload);
            write_json(
                &mut stream,
                "202 Accepted",
                &serde_json::json!({ "ok": true }),
            )
        }
        ("POST", "/api/stop") => {
            let running = state.running.lock().unwrap().clone();
            if let Some(sess) = running {
                if let Some(qmp) = sess.qmp_port {
                    let _ = send_qmp_command(qmp, "{\"execute\":\"system_powerdown\"}");
                }
                write_json(&mut stream, "200 OK", &serde_json::json!({ "ok": true }))
            } else {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &serde_json::json!({ "error": "Kanso OS is not currently running." }),
                )
            }
        }
        ("POST", "/api/force-stop") => {
            let running = state.running.lock().unwrap().clone();
            if let Some(sess) = running {
                let mut stopped = false;
                if let Some(qmp) = sess.qmp_port {
                    stopped = send_qmp_command(qmp, "{\"execute\":\"quit\"}").is_ok();
                }
                if !stopped {
                    kill_pid(sess.pid);
                }
                write_json(&mut stream, "200 OK", &serde_json::json!({ "ok": true }))
            } else {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &serde_json::json!({ "error": "Kanso OS is not currently running." }),
                )
            }
        }
        ("POST", "/api/uninstall") => {
            if state.job.lock().unwrap().active || state.running.lock().unwrap().is_some() {
                return write_json(
                    &mut stream,
                    "409 Conflict",
                    &serde_json::json!({ "error": "Stop Kanso OS before uninstalling." }),
                );
            }
            let payload: UninstallRequest =
                serde_json::from_slice(&req.body).unwrap_or(UninstallRequest {
                    remove_deps: Some(false),
                });
            start_uninstall_job(Arc::clone(state), payload.remove_deps.unwrap_or(false));
            write_json(
                &mut stream,
                "202 Accepted",
                &serde_json::json!({ "ok": true }),
            )
        }
        ("POST", "/api/clear-error") => {
            let mut job = state.job.lock().unwrap();
            if !job.active {
                job.error = None;
                job.phase = "idle".to_string();
                job.kind = "idle".to_string();
            }
            write_json(&mut stream, "200 OK", &serde_json::json!({ "ok": true }))
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", b"Not found"),
    }
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Strip ANSI escape sequences from package-manager output lines.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Extract a clean progress status line and optional percentage (0..=100) from
/// `pacman`, `apt-get`, `dnf`, `zypper`, `winget`, or `brew` output.
pub fn parse_installer_progress_line(raw: &str) -> Option<(String, Option<u8>)> {
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Ignore pure spinner frames (e.g. "-", "\", "|", "/").
    if matches!(trimmed, "-" | "\\" | "|" | "/") {
        return None;
    }

    // Parse explicit percentage like "68%" or " 68 %".
    let mut percent: Option<u8> = None;
    let bytes = trimmed.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%' {
            let mut end = i;
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let mut start = end;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            if start < end {
                if let Ok(val) = trimmed[start..end].parse::<u8>() {
                    if val <= 100 {
                        percent = Some(val);
                    }
                }
            }
        }
    }

    // Fallback: parse pacman-style step ratio like "(2/5)".
    if percent.is_none() {
        if let (Some(lp), Some(rp)) = (trimmed.find('('), trimmed.find(')')) {
            if lp < rp {
                if let Some((a, b)) = trimmed[lp + 1..rp].split_once('/') {
                    if let (Ok(done), Ok(total)) =
                        (a.trim().parse::<u64>(), b.trim().parse::<u64>())
                    {
                        if let Some(p) = done.saturating_mul(100).checked_div(total) {
                            if done <= total {
                                percent = Some(p.min(100) as u8);
                            }
                        }
                    }
                }
            }
        }
    }

    let label = trimmed
        .chars()
        .filter(|c| !matches!(c, '█' | '▒' | '░' | '▓' | '■' | '□' | '▁'..='▇'))
        .collect::<String>();
    let compact = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return percent.map(|p| (format!("Downloading ({p}%)..."), Some(p)));
    }
    let truncated = if compact.chars().count() > 72 {
        let mut s: String = compact.chars().take(69).collect();
        s.push_str("...");
        s
    } else {
        compact
    };
    Some((truncated, percent))
}

fn read_stream_chunks<R: Read>(reader: R, mut on_line: impl FnMut(&str)) {
    let mut buf = [0u8; 512];
    let mut pending = Vec::new();
    let mut reader = reader;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !pending.is_empty() {
                            let s = String::from_utf8_lossy(&pending);
                            on_line(&s);
                            pending.clear();
                        }
                    } else if pending.len() < 4096 {
                        pending.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        let s = String::from_utf8_lossy(&pending);
        on_line(&s);
    }
}

/// Convert verbose package-manager failures into short, actionable messages.
pub fn format_installer_error(raw: &str, plan: &InstallPlan) -> String {
    let lower = raw.to_ascii_lowercase();
    if plan.label.contains("Arch Linux")
        && (lower.contains("failed retrieving file") || lower.contains("error: 404"))
    {
        return format!(
            "Your Arch package database is out of date (mirrors returned 404 for older package versions). Run `sudo pacman -Syu` in your terminal to refresh it, then try again — or install directly with:\n{}",
            plan.display_command
        );
    }
    if lower.contains("dismissed")
        || lower.contains("authentication agent")
        || lower.contains("not authorized")
    {
        return "Permission request was cancelled. Click the button again to retry, or run the command manually in your terminal.".to_string();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!(
            "Installer did not finish. You can also run this command manually:\n{}",
            plan.display_command
        );
    }
    if trimmed.chars().count() > 400 {
        let mut s: String = trimmed.chars().take(397).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_string()
    }
}

fn start_install_tools_job(state: Arc<ServerState>, plan: InstallPlan, require_core_tools: bool) {
    {
        let mut job = state.job.lock().unwrap();
        *job = JobState {
            kind: "install_tools".to_string(),
            active: true,
            phase: "installing".to_string(),
            message: format!("Installing tools via {}...", plan.label),
            ..Default::default()
        };
    }

    std::thread::spawn(move || {
        let before = ToolSnapshot::capture();
        let (prog, cmd_args) = gui_install_command(&plan);
        let spawned = Command::new(&prog)
            .args(&cmd_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();

        let err_msg = match spawned {
            Ok(mut child) => {
                let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                let stdout_handle = child.stdout.take().map(|out| {
                    let st = Arc::clone(&state);
                    std::thread::spawn(move || {
                        read_stream_chunks(out, |line| {
                            if let Some((msg, pct)) = parse_installer_progress_line(line) {
                                let mut job = st.job.lock().unwrap();
                                job.message = msg;
                                if let Some(p) = pct {
                                    job.percent = Some(p);
                                }
                            }
                        });
                    })
                });
                let stderr_handle = child.stderr.take().map(|err| {
                    let st = Arc::clone(&state);
                    let lines = Arc::clone(&stderr_lines);
                    std::thread::spawn(move || {
                        read_stream_chunks(err, |line| {
                            if let Some((msg, pct)) = parse_installer_progress_line(line) {
                                let mut buf = lines.lock().unwrap();
                                if buf.len() >= 12 {
                                    buf.remove(0);
                                }
                                buf.push(msg.clone());
                                let mut job = st.job.lock().unwrap();
                                job.message = msg;
                                if let Some(p) = pct {
                                    job.percent = Some(p);
                                }
                            }
                        });
                    })
                });

                let status = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }

                match status {
                    Ok(st) if st.success() => {
                        let _ = record_installed_tools(&state.paths, before);
                        if !require_core_tools
                            || (find_qemu_tool("qemu-system-x86_64").is_some()
                                && find_ovmf_pair().is_some())
                        {
                            None
                        } else {
                            Some("Installation finished, but QEMU or UEFI firmware was not detected yet. Try reopening kanso-try.".to_string())
                        }
                    }
                    Ok(st) => {
                        let tail = stderr_lines.lock().unwrap().join("\n");
                        if st.code() == Some(126) || st.code() == Some(127) {
                            Some(format_installer_error("authentication dismissed", &plan))
                        } else {
                            Some(format_installer_error(&tail, &plan))
                        }
                    }
                    Err(e) => Some(format!(
                        "Could not wait for installer ({e}). Run manually: {}",
                        plan.display_command
                    )),
                }
            }
            Err(e) => Some(format!(
                "Could not run installer ({e}). Run manually: {}",
                plan.display_command
            )),
        };

        let mut job = state.job.lock().unwrap();
        job.active = false;
        if let Some(err) = err_msg {
            job.phase = "error".to_string();
            job.error = Some(err);
        } else {
            job.phase = "idle".to_string();
            job.message = "Tools installed.".to_string();
        }
    });
}

fn start_launch_job(state: Arc<ServerState>, req: LaunchRequest) {
    state.session_completed.store(false, Ordering::Relaxed);
    {
        let mut job = state.job.lock().unwrap();
        *job = JobState {
            kind: "launch".to_string(),
            active: true,
            phase: "checking".to_string(),
            message: "Preparing Kanso OS Live...".to_string(),
            ..Default::default()
        };
    }

    std::thread::spawn(move || {
        let res = run_launch_pipeline(&state, req);
        *state.running.lock().unwrap() = None;
        let mut job = state.job.lock().unwrap();
        job.active = false;
        match res {
            Ok(()) => {
                job.phase = "idle".to_string();
                job.error = None;
                state.session_completed.store(true, Ordering::Relaxed);
            }
            Err(err) => {
                job.phase = "error".to_string();
                job.error = Some(format!("{err:#}"));
            }
        }
    });
}

fn run_launch_pipeline(state: &Arc<ServerState>, req: LaunchRequest) -> Result<()> {
    let (ovmf_code, ovmf_vars_src) =
        find_ovmf_pair().context("UEFI firmware (OVMF) was not found. Complete setup first.")?;
    if find_qemu_tool("qemu-system-x86_64").is_none() {
        bail!("QEMU was not found. Complete setup first.");
    }

    let keyboard = effective_keyboard(&state.paths, req.keyboard.as_deref());
    {
        let mut saved = TryState::load(&state.paths);
        saved.keyboard = Some(keyboard.clone());
        let _ = saved.save(&state.paths);
    }

    let ram_mb = req
        .ram_mb
        .unwrap_or_else(|| recommended_try_ram_mb(host_ram_mb()));
    let cpus = req
        .cpus
        .unwrap_or_else(|| recommended_try_cpus(host_cpus()));
    let viewer = req.viewer.unwrap_or(ViewerMode::Auto);
    let fullscreen = req.fullscreen.unwrap_or(false);

    // 1. Resolve ISO (local override -> cached -> download latest)
    let iso_path = if let Some(custom) = req.local_iso.as_deref().filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(custom.trim());
        if !p.is_file() {
            bail!("Local ISO file not found: {}", p.display());
        }
        p
    } else if let Some(existing) = discover_isos(&state.paths).into_iter().next() {
        existing.path
    } else {
        let release = match state.latest_release.lock().unwrap().clone() {
            Some(r) => r,
            None => {
                let r = resolve_latest_iso_release()?;
                *state.latest_release.lock().unwrap() = Some(r.clone());
                r
            }
        };

        let started_at = Instant::now();
        download_iso_release_with_progress(&state.paths, &release, |prog: DownloadProgress| {
            let elapsed = started_at.elapsed().as_secs_f64();
            let speed_bps = if prog.phase == "downloading" && elapsed >= 0.8 && prog.bytes_done > 0
            {
                Some((prog.bytes_done as f64 / elapsed) as u64)
            } else {
                None
            };
            let percent = prog.bytes_total.and_then(|total| {
                prog.bytes_done
                    .saturating_mul(100)
                    .checked_div(total)
                    .map(|p| p.min(100) as u8)
            });
            let eta_secs = match (prog.bytes_total, speed_bps) {
                (Some(total), Some(spd)) => total
                    .checked_sub(prog.bytes_done)
                    .filter(|&rem| rem > 0)
                    .and_then(|rem| rem.checked_div(spd)),
                _ => None,
            };

            let mut job = state.job.lock().unwrap();
            job.phase = prog.phase;
            job.message = prog.message;
            job.bytes_done = prog.bytes_done;
            job.bytes_total = prog.bytes_total;
            job.percent = percent;
            job.speed_bps = speed_bps;
            job.eta_secs = eta_secs;
        })?
    };

    // 2. Launch Kanso OS Live directly into the desktop
    {
        let mut job = state.job.lock().unwrap();
        job.phase = "starting".to_string();
        job.message = "Opening Kanso OS Live...".to_string();
        job.percent = None;
    }

    let st_for_hook = Arc::clone(state);
    let kb_for_hook = keyboard.clone();
    launch_live_with_hook(
        &ovmf_code,
        &ovmf_vars_src,
        &iso_path,
        &keyboard,
        ram_mb,
        cpus,
        DEFAULT_RESOLUTION,
        fullscreen,
        viewer,
        false,
        move |pid, qmp_port, resolved_viewer| {
            *st_for_hook.running.lock().unwrap() = Some(RunningSession {
                pid,
                qmp_port,
                viewer: resolved_viewer,
                started_unix: now_unix(),
                keyboard: kb_for_hook,
                ram_mb,
                cpus,
            });
            let mut job = st_for_hook.job.lock().unwrap();
            job.active = false;
            job.phase = "running".to_string();
            job.message = "Kanso OS is running.".to_string();
        },
    )
}

fn start_uninstall_job(state: Arc<ServerState>, remove_deps: bool) {
    {
        let mut job = state.job.lock().unwrap();
        *job = JobState {
            kind: "uninstall".to_string(),
            active: true,
            phase: "uninstalling".to_string(),
            message: "Cleaning up Kanso Try...".to_string(),
            ..Default::default()
        };
    }

    std::thread::spawn(move || {
        let args = TryUninstallArgs {
            yes: true,
            dry_run: false,
            keep_iso: false,
            remove_iso: true,
            keep_deps: !remove_deps,
            remove_deps,
            save_log: None,
        };
        let res = uninstall_with_paths(&state.paths, &args, true, false, true);
        let mut job = state.job.lock().unwrap();
        job.active = false;
        match res {
            Ok(_) => {
                job.phase = "idle".to_string();
                job.error = None;
                state.uninstalled.store(true, Ordering::Relaxed);
                // Let the UI poll the completion screen cleanly, then exit the local server.
                let st_exit = Arc::clone(&state);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(4));
                    st_exit.shutdown.store(true, Ordering::Relaxed);
                });
            }
            Err(err) => {
                job.phase = "error".to_string();
                job.error = Some(format!("{err:#}"));
            }
        }
    });
}

const INDEX_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Try Kanso OS</title>
<link rel="icon" type="image/svg+xml" href="/icon.svg" />
<style>
  :root {
    --bg: #f2f5fa;
    --surface: #ffffff;
    --surface-2: #edf1f7;
    --text: #14161b;
    --muted: #5a6272;
    --accent: #1361b6;
    --accent-btn: #1361b6;
    --accent-hover: #0f4f96;
    --accent-soft: rgba(19, 97, 182, 0.10);
    --border: rgba(20, 22, 27, 0.09);
    --border-strong: rgba(20, 22, 27, 0.16);
    --ok: #1f7a53;
    --warn: #9a5b13;
    --warn-bg: rgba(154, 91, 19, 0.08);
    --danger: #c63636;
    --danger-bg: rgba(198, 54, 54, 0.09);
    --shadow: 0 18px 46px -22px rgba(20, 22, 27, 0.22), 0 2px 6px rgba(20, 22, 27, 0.04);
    --radius: 20px;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #0b0e14;
      --surface: #131720;
      --surface-2: #1a202d;
      --text: #f0f3f8;
      --muted: #8f99ad;
      --accent: #8bc6ff;
      --accent-btn: #1c6ec9;
      --accent-hover: #257de0;
      --accent-soft: rgba(139, 198, 255, 0.12);
      --border: rgba(240, 243, 248, 0.09);
      --border-strong: rgba(240, 243, 248, 0.16);
      --ok: #47c288;
      --warn: #e0a448;
      --warn-bg: rgba(224, 164, 72, 0.12);
      --danger: #f06a6a;
      --danger-bg: rgba(240, 106, 106, 0.12);
      --shadow: 0 22px 54px -20px rgba(0, 0, 0, 0.65), 0 0 0 1px rgba(255, 255, 255, 0.04);
    }
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0;
    padding: 0;
    min-height: 100%;
    background: var(--bg);
    color: var(--text);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, Helvetica, Arial, sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  body {
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px 16px;
  }
  .shell {
    width: 100%;
    max-width: 456px;
  }
  .card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
    padding: 32px 28px 26px;
  }
  .brand {
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    margin-bottom: 24px;
  }
  .logo {
    width: 58px;
    height: 58px;
    border-radius: 15px;
    margin-bottom: 14px;
    display: block;
    box-shadow: 0 8px 20px -10px rgba(20, 22, 27, 0.45);
  }
  h1 {
    margin: 0 0 6px;
    font-size: 22px;
    font-weight: 650;
    letter-spacing: -0.02em;
    line-height: 1.2;
  }
  .sub {
    margin: 0;
    color: var(--muted);
    font-size: 14px;
    line-height: 1.5;
    max-width: 350px;
  }
  .meta-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    background: var(--surface-2);
    border: 1px solid var(--border);
    border-radius: 13px;
    padding: 11px 14px;
    margin-bottom: 18px;
    font-size: 13px;
  }
  .meta-pill {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--muted);
    white-space: nowrap;
  }
  .dot-ok {
    width: 8px;
    height: 8px;
    border-radius: 999px;
    background: var(--ok);
    flex-shrink: 0;
  }
  .dl-icon {
    width: 15px;
    height: 15px;
    color: var(--accent);
    flex-shrink: 0;
    display: block;
  }
  .dot-live {
    width: 9px;
    height: 9px;
    border-radius: 999px;
    background: var(--ok);
    box-shadow: 0 0 0 4px rgba(31, 122, 83, 0.18);
    flex-shrink: 0;
  }
  .kb-wrap {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--muted);
    font-size: 12.5px;
  }
  .kb-select {
    background: var(--surface);
    color: var(--text);
    border: 1px solid var(--border-strong);
    border-radius: 8px;
    padding: 5px 10px;
    font-size: 12.5px;
    font-weight: 500;
    cursor: pointer;
  }
  .btn {
    width: 100%;
    border: 0;
    border-radius: 12px;
    padding: 13px 18px;
    font-size: 15px;
    font-weight: 600;
    cursor: pointer;
    transition: background 0.14s ease, transform 0.08s ease, border-color 0.14s ease;
    text-decoration: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
  }
  .btn:active { transform: translateY(1px); }
  .btn:disabled { opacity: 0.55; cursor: not-allowed; transform: none; }
  .btn-primary {
    background: var(--accent-btn);
    color: #ffffff;
  }
  .btn-primary:hover:not(:disabled) { background: var(--accent-hover); }
  .btn-secondary {
    background: var(--surface-2);
    color: var(--text);
    border: 1px solid var(--border);
  }
  .btn-secondary:hover:not(:disabled) { border-color: var(--border-strong); }
  .btn-danger {
    background: var(--danger-bg);
    color: var(--danger);
    border: 1px solid transparent;
  }
  .btn-danger:hover:not(:disabled) { border-color: var(--danger); }
  .btn-danger-solid {
    background: var(--danger);
    color: #ffffff;
  }
  .btn-stack {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .btn-row {
    display: flex;
    gap: 10px;
  }
  .btn-row > * { flex: 1; }
  .notice {
    background: var(--warn-bg);
    color: var(--warn);
    border-radius: 12px;
    padding: 11px 13px;
    font-size: 12.5px;
    line-height: 1.45;
    margin-bottom: 16px;
  }
  .notice code, .cmd-box {
    display: block;
    margin-top: 7px;
    padding: 7px 9px;
    border-radius: 8px;
    background: var(--surface-2);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px;
    word-break: break-all;
  }
  .error-box {
    background: var(--danger-bg);
    color: var(--danger);
    border-radius: 12px;
    padding: 13px 14px;
    font-size: 13px;
    line-height: 1.45;
    margin-bottom: 18px;
    word-break: break-word;
    max-height: 180px;
    overflow-y: auto;
  }
  .progress-track {
    width: 100%;
    height: 8px;
    border-radius: 999px;
    background: var(--surface-2);
    overflow: hidden;
    margin: 14px 0 10px;
  }
  .progress-fill {
    height: 100%;
    background: var(--accent-btn);
    border-radius: 999px;
    transition: width 0.25s ease;
  }
  .progress-fill.indeterminate {
    width: 36%;
    animation: slide 1.25s ease-in-out infinite;
  }
  @keyframes slide {
    0% { transform: translateX(-110%); }
    100% { transform: translateX(300%); }
  }
  .progress-meta {
    display: flex;
    justify-content: space-between;
    font-size: 12.5px;
    color: var(--muted);
  }
  .running-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 18px;
  }
  .running-title {
    display: flex;
    align-items: center;
    gap: 10px;
    font-weight: 650;
    font-size: 17px;
  }
  .timer {
    font-variant-numeric: tabular-nums;
    font-size: 13px;
    color: var(--muted);
    background: var(--surface-2);
    padding: 4px 10px;
    border-radius: 999px;
  }
  .section-label {
    font-size: 11px;
    font-weight: 650;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--muted);
    margin: 0 0 8px;
  }
  .tips-group {
    background: var(--surface-2);
    border: 1px solid var(--border);
    border-radius: 13px;
    padding: 12px 14px;
    margin-bottom: 14px;
  }
  .tip-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 5px 0;
    font-size: 13px;
  }
  .tip-row + .tip-row {
    border-top: 1px solid var(--border);
  }
  .tip-desc {
    color: var(--muted);
    text-align: right;
  }
  kbd {
    display: inline-block;
    padding: 2px 7px;
    font-size: 11.5px;
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-weight: 600;
    color: var(--text);
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    white-space: nowrap;
  }
  .footer {
    display: flex;
    justify-content: center;
    align-items: center;
    gap: 14px;
    margin-top: 14px;
    font-size: 12.5px;
    color: var(--muted);
  }
  .link-btn {
    background: none;
    border: 0;
    padding: 0;
    color: var(--muted);
    font-size: 12.5px;
    cursor: pointer;
    text-decoration: none;
  }
  .link-btn:hover { color: var(--text); text-decoration: underline; }
  .link-btn.danger:hover { color: var(--danger); }
  .modal-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(11, 14, 20, 0.55);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 16px;
    z-index: 20;
  }
  .modal {
    width: 100%;
    max-width: 420px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 18px;
    box-shadow: var(--shadow);
    padding: 24px;
  }
  .modal h2 {
    margin: 0 0 8px;
    font-size: 18px;
    font-weight: 650;
  }
  .modal p {
    margin: 0 0 16px;
    font-size: 13.5px;
    color: var(--muted);
    line-height: 1.5;
  }
  .field {
    margin-bottom: 14px;
  }
  .field label {
    display: block;
    font-size: 12.5px;
    font-weight: 600;
    color: var(--muted);
    margin-bottom: 6px;
  }
  .field select, .field input[type="text"] {
    width: 100%;
    padding: 9px 11px;
    border-radius: 10px;
    border: 1px solid var(--border-strong);
    background: var(--surface-2);
    color: var(--text);
    font-size: 13.5px;
  }
  .check-row {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    font-size: 13px;
    color: var(--text);
    background: var(--surface-2);
    border: 1px solid var(--border);
    border-radius: 11px;
    padding: 11px 12px;
    margin-bottom: 16px;
    cursor: pointer;
  }
  .check-row input { margin-top: 2px; }
  .check-sub {
    display: block;
    font-size: 12px;
    color: var(--muted);
    margin-top: 2px;
  }
  .list-clean {
    margin: 0 0 16px;
    padding: 0 0 0 18px;
    font-size: 13px;
    color: var(--muted);
    line-height: 1.65;
  }
  details {
    margin-top: 12px;
    font-size: 12.5px;
    color: var(--muted);
  }
  summary { cursor: pointer; }
  .hidden { display: none !important; }
</style>
</head>
<body>
  <div class="shell">
    <main id="app" class="card" aria-live="polite">
      <div class="brand">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>Try Kanso OS</h1>
        <p class="sub">Loading...</p>
      </div>
    </main>
    <footer id="footer" class="footer"></footer>
  </div>
  <div id="modal-root" class="hidden"></div>

<script>
const TOKEN = "__KANSO_SESSION_TOKEN__";
let state = null;
let modal = null; // null | "advanced" | "uninstall"
let advanced = { ram_mb: null, cpus: null, viewer: "auto", fullscreen: false, local_iso: "" };
let removeDepsChecked = false;
let skipViewerPrompt = false;
let stoppingSent = false;
let lastScreenKey = "";

function esc(v) {
  return String(v ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function fmtBytes(b) {
  if (!b || b <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let n = b, i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return (i >= 2 ? n.toFixed(1) : Math.round(n)) + " " + units[i];
}

function fmtDuration(secs) {
  const s = Math.max(0, Math.floor(secs));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return String(m).padStart(2, "0") + ":" + String(r).padStart(2, "0");
}

async function apiPost(path, body) {
  const res = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Kanso-Token": TOKEN },
    body: JSON.stringify(body || {})
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || "Request failed");
  return data;
}

function escapeHints(viewer) {
  if (viewer === "spice") {
    return [
      ["[ ] or Shift + F11", "Fullscreen with hover bar (not Alt+F10)"],
      ["Close window (×)", "Shuts down Kanso OS cleanly"],
      ["Shift + F12", "Release mouse & keys"]
    ];
  }
  if (viewer === "cocoa") {
    return [
      ["Hover top edge", "Slide down macOS menu bar (Exit / Quit)"],
      ["Ctrl + Cmd + F", "Toggle fullscreen"],
      ["Ctrl + Alt + G", "Release mouse & keys"]
    ];
  }
  if (viewer === "sdl") {
    return [
      ["Ctrl + Alt + F", "Exit or toggle fullscreen"],
      ["Ctrl + Alt + G", "Release mouse & keys"]
    ];
  }
  return [
    ["Ctrl + Alt + F", "Exit or toggle fullscreen"],
    ["Ctrl + Alt + G", "Release mouse & keys"],
    ["Top bar → View / Machine", "Fullscreen or Quit (windowed)"]
  ];
}

function render() {
  if (!state) return;
  const app = document.getElementById("app");
  const footer = document.getElementById("footer");

  // Uninstalled completion screen
  if (state.uninstalled) {
    app.innerHTML = `
      <div class="brand" style="margin-bottom:0">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>All clean</h1>
        <p class="sub">Kanso Try and its cached image have been removed from your PC. You can close this window.</p>
      </div>
    `;
    footer.innerHTML = "";
    closeModal();
    return;
  }

  // Error screen
  if (state.job && state.job.error && !state.job.active) {
    app.innerHTML = `
      <div class="brand">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>Something went wrong</h1>
        <p class="sub">Nothing on your PC was changed.</p>
      </div>
      <div class="error-box">${esc(state.job.error)}</div>
      <button class="btn btn-primary" onclick="clearError()">Try again</button>
    `;
    footer.innerHTML = "";
    return;
  }

  // Active background job (installing tools, downloading, verifying, starting, uninstalling)
  if (state.job && state.job.active) {
    const j = state.job;
    const isDl = j.phase === "downloading" && j.bytes_total;
    const pct = j.percent != null ? j.percent : null;
    const title =
      j.kind === "install_tools" ? "Installing tools" :
      j.kind === "uninstall" ? "Cleaning up" :
      j.phase === "verifying" ? "Verifying download" :
      j.phase === "starting" ? "Opening Kanso OS" :
      "Downloading Kanso OS";
    const sub = j.kind === "uninstall"
      ? "Removing Kanso Try files..."
      : "Your files and current OS stay completely untouched.";
    const leftMeta = isDl ? `${fmtBytes(j.bytes_done)} / ${fmtBytes(j.bytes_total)}` : (j.message || "Working...");
    const rightParts = [];
    if (pct != null) rightParts.push(pct + "%");
    if (j.speed_bps) rightParts.push(fmtBytes(j.speed_bps) + "/s");
    if (j.eta_secs != null) rightParts.push(fmtDuration(j.eta_secs) + " left");
    const rightMeta = rightParts.join(" · ");

    const jobKey = `job:${j.kind}:${j.phase}`;
    if (lastScreenKey !== jobKey) {
      lastScreenKey = jobKey;
      app.innerHTML = `
        <div class="brand">
          <img class="logo" src="/icon.svg" alt="Kanso OS" />
          <h1 id="job-title">${esc(title)}</h1>
          <p class="sub" id="job-sub">${esc(sub)}</p>
        </div>
        <div class="progress-track">
          <div class="progress-fill" id="job-fill"></div>
        </div>
        <div class="progress-meta">
          <span id="job-left">${esc(leftMeta)}</span>
          <span id="job-right">${esc(rightMeta)}</span>
        </div>
      `;
    }
    // Update progress bar & text in place so indeterminate CSS animation never resets on poll().
    const fillEl = document.getElementById("job-fill");
    const leftEl = document.getElementById("job-left");
    const rightEl = document.getElementById("job-right");
    if (fillEl) {
      if (pct == null) {
        if (!fillEl.classList.contains("indeterminate")) {
          fillEl.classList.add("indeterminate");
          fillEl.style.width = "";
        }
      } else {
        fillEl.classList.remove("indeterminate");
        fillEl.style.width = pct + "%";
      }
    }
    if (leftEl) leftEl.textContent = leftMeta;
    if (rightEl) rightEl.textContent = rightMeta;
    footer.innerHTML = "";
    return;
  }

  // Running screen (escape controls FIRST, then Kanso OS quick tips)
  if (state.running) {
    const r = state.running;
    const elapsed = Math.max(0, Math.floor(Date.now() / 1000) - r.started_unix);
    const escapes = escapeHints(r.viewer);
    app.innerHTML = `
      <div class="running-head">
        <div class="running-title">
          <span class="dot-live"></span>
          <span>Kanso OS is running</span>
        </div>
        <span class="timer" id="live-timer">${fmtDuration(elapsed)}</span>
      </div>

      <div class="section-label">Window &amp; escape controls</div>
      <div class="tips-group">
        ${escapes.map(([k, d]) => `
          <div class="tip-row">
            <kbd>${esc(k)}</kbd>
            <span class="tip-desc">${esc(d)}</span>
          </div>
        `).join("")}
      </div>

      <div class="section-label">Try in Kanso OS</div>
      <div class="tips-group">
        ${(state.shortcuts || []).map(s => `
          <div class="tip-row">
            <kbd>${esc(s.keys)}</kbd>
            <span class="tip-desc">${esc(s.desc)}</span>
          </div>
        `).join("")}
      </div>

      <div class="btn-row">
        <button class="btn btn-secondary" onclick="stopVm()" ${stoppingSent ? "disabled" : ""}>
          ${stoppingSent ? "Stopping..." : "Stop Kanso OS"}
        </button>
        ${stoppingSent ? `<button class="btn btn-danger" onclick="forceStopVm()">Force stop</button>` : ""}
      </div>
    `;
    footer.innerHTML = "";
    return;
  }

  stoppingSent = false;

  // Step 1: Setup screen (QEMU/OVMF missing, OR Virt-Viewer missing on Linux/Windows)
  if (!state.tools_ready || (!state.viewer_ready && !skipViewerPrompt)) {
    const plan = state.install_plan;
    const viewerOnly = state.tools_ready && !state.viewer_ready;
    const heading = viewerOnly ? "Add the display viewer" : "One quick step";
    const subtitle = viewerOnly
      ? "Install Virt-Viewer for a hover fullscreen bar (Exit Fullscreen / Close), live window resizing, and clipboard sharing."
      : (state.os === "linux" || state.os === "windows"
          ? "Kanso OS opens in a temporary window using QEMU and Virt-Viewer (for fullscreen exit bar and live resizing). Nothing on your PC is changed."
          : "Kanso OS opens in a temporary window using QEMU. Nothing on your PC is changed.");
    const btnText = viewerOnly ? "Install Virt-Viewer" : "Install tools";
    app.innerHTML = `
      <div class="brand">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>${esc(heading)}</h1>
        <p class="sub">${esc(subtitle)}</p>
      </div>
      ${plan ? `
        <div class="btn-stack">
          <button class="btn btn-primary" onclick="installTools()">${esc(btnText)}</button>
          ${viewerOnly ? `<button class="btn btn-secondary" onclick="skipViewer()">Skip and use basic window</button>` : ""}
        </div>
        <details>
          <summary>Show command</summary>
          <div class="cmd-box">${esc(plan.display_command)}</div>
        </details>
      ` : `
        <div class="notice">
          ${viewerOnly
            ? "Install Virt-Viewer for a hover fullscreen bar and live resizing, or continue with the basic window."
            : "Please install QEMU and UEFI firmware (OVMF), then click Check again."}
        </div>
        <div class="btn-stack">
          <button class="btn btn-primary" onclick="poll()">Check again</button>
          ${viewerOnly ? `<button class="btn btn-secondary" onclick="skipViewer()">Continue with basic window</button>` : ""}
        </div>
      `}
    `;
    footer.innerHTML = `<button class="link-btn danger" onclick="openModal('uninstall')">Uninstall Kanso Try</button>`;
    return;
  }

  // Wrap-up screen (shown after a Live session finishes)
  if (state.session_completed) {
    const uninstallLabel = state.reclaimable_bytes > 0
      ? `Uninstall & free ${state.reclaimable_label}`
      : "Uninstall Kanso Try";
    app.innerHTML = `
      <div class="brand">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>Thanks for trying Kanso OS</h1>
        <p class="sub">Your temporary session has ended and nothing on your PC was changed.</p>
      </div>
      <div class="btn-stack">
        <button class="btn btn-primary" onclick="launchVm()">Try again</button>
        <a class="btn btn-secondary" href="${esc(state.download_url)}" target="_blank" rel="noopener">Download Kanso OS</a>
        <button class="btn btn-danger" onclick="openModal('uninstall')">${esc(uninstallLabel)}</button>
      </div>
    `;
    footer.innerHTML = `<button class="link-btn" onclick="openModal('advanced')">Advanced</button>`;
    return;
  }

  // Welcome screen (1-click launch + inline keyboard selector)
  const readyText = state.cached_iso_size_label
    ? `Ready (${state.cached_iso_size_label} cached)`
    : (state.latest_release && state.latest_release.size_label
        ? `Downloads ${state.latest_release.size_label} once`
        : "Downloads latest Live ISO once");

  const kbOptions = (state.keyboards || [])
    .map(k => `<option value="${esc(k.code)}" ${k.code === state.keyboard ? "selected" : ""}>${esc(k.label)}</option>`)
    .join("");

  const accelNotice = state.accel && !state.accel.available && state.accel.message ? `
    <div class="notice">
      ${esc(state.accel.message)}
      ${state.accel.fix_command ? `<code>${esc(state.accel.fix_command)}</code>` : ""}
    </div>
  ` : "";

  const screenKey = `welcome:${readyText}:${state.keyboard}:${Boolean(accelNotice)}`;
  if (screenKey !== lastScreenKey) {
    lastScreenKey = screenKey;
    app.innerHTML = `
      <div class="brand">
        <img class="logo" src="/icon.svg" alt="Kanso OS" />
        <h1>Try Kanso OS</h1>
        <p class="sub">Opens a live Kanso OS desktop in a window. Nothing on your PC is changed.</p>
      </div>

      <div class="meta-row">
        <div class="meta-pill">
          ${state.cached_iso_size_label
            ? `<span class="dot-ok"></span>`
            : `<svg class="dl-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M8 2.25v7.5"/><path d="M5 7.25 8 10.25l3-3"/><path d="M2.75 12.75h10.5"/></svg>`}
          <span>${esc(readyText)}</span>
        </div>
        <label class="kb-wrap">
          <span>Keyboard</span>
          <select class="kb-select" aria-label="Keyboard layout" onchange="setKeyboard(this.value)">
            ${kbOptions}
          </select>
        </label>
      </div>

      ${accelNotice}

      <button class="btn btn-primary" onclick="launchVm()">Try Kanso OS</button>
    `;
  }

  const uninstallText = state.reclaimable_bytes > 0
    ? `Uninstall Kanso Try (${state.reclaimable_label})`
    : "Uninstall Kanso Try";
  footer.innerHTML = `
    <button class="link-btn" onclick="openModal('advanced')">Advanced</button>
    <span>·</span>
    <button class="link-btn danger" onclick="openModal('uninstall')">${esc(uninstallText)}</button>
  `;
}

function renderModal() {
  const root = document.getElementById("modal-root");
  if (!modal || !state) {
    root.className = "hidden";
    root.innerHTML = "";
    return;
  }
  root.className = "modal-backdrop";

  if (modal === "advanced") {
    const curRam = advanced.ram_mb || state.recommended_ram_mb;
    const curCpus = advanced.cpus || state.recommended_cpus;
    root.innerHTML = `
      <div class="modal" role="dialog" aria-modal="true" aria-label="Advanced settings">
        <h2>Advanced settings</h2>
        <p>Defaults are tuned automatically for your PC. Adjust only if needed.</p>
        <div class="field">
          <label for="adv-ram">Memory (RAM)</label>
          <select id="adv-ram">
            ${[2048, 4096, 6144, 8192].map(v => `<option value="${v}" ${curRam === v ? "selected" : ""}>${v / 1024} GB${v === state.recommended_ram_mb ? " (Recommended)" : ""}</option>`).join("")}
          </select>
        </div>
        <div class="field">
          <label for="adv-cpus">CPU cores</label>
          <select id="adv-cpus">
            ${[2, 4, 6, 8].map(v => `<option value="${v}" ${curCpus === v ? "selected" : ""}>${v} cores${v === state.recommended_cpus ? " (Recommended)" : ""}</option>`).join("")}
          </select>
        </div>
        <div class="field">
          <label for="adv-viewer">Display window</label>
          <select id="adv-viewer">
            <option value="auto" ${advanced.viewer === "auto" ? "selected" : ""}>Auto (${esc(state.default_viewer.toUpperCase())})</option>
            <option value="spice" ${advanced.viewer === "spice" ? "selected" : ""}>SPICE (virt-viewer)</option>
            <option value="gtk" ${advanced.viewer === "gtk" ? "selected" : ""}>QEMU GTK (top bar)</option>
            <option value="cocoa" ${advanced.viewer === "cocoa" ? "selected" : ""}>QEMU Cocoa (macOS)</option>
            <option value="sdl" ${advanced.viewer === "sdl" ? "selected" : ""}>QEMU SDL</option>
          </select>
        </div>
        <div class="field">
          <label for="adv-iso">Local ISO file (optional)</label>
          <input id="adv-iso" type="text" placeholder="Leave blank to use official Kanso OS ISO" value="${esc(advanced.local_iso)}" />
        </div>
        <label class="check-row">
          <input id="adv-fs" type="checkbox" ${advanced.fullscreen ? "checked" : ""} />
          <span>Start in fullscreen</span>
        </label>
        <div class="btn-row">
          <button class="btn btn-secondary" onclick="closeModal()">Cancel</button>
          <button class="btn btn-primary" onclick="saveAdvanced()">Save</button>
        </div>
      </div>
    `;
    return;
  }

  if (modal === "uninstall") {
    const removal = state.tracked_removal;
    root.innerHTML = `
      <div class="modal" role="dialog" aria-modal="true" aria-label="Uninstall Kanso Try">
        <h2>Uninstall Kanso Try?</h2>
        <p>This cleanly removes everything Kanso Try placed on your PC:</p>
        <ul class="list-clean">
          ${state.cached_iso_size_label ? `<li>Cached Kanso OS ISO (${esc(state.cached_iso_size_label)})</li>` : ""}
          <li>The <code>kanso-try</code> launcher and cache folder</li>
          ${state.os === "windows" ? "<li>The PATH entry added for kanso-try</li>" : ""}
        </ul>
        ${removal ? `
          <label class="check-row">
            <input id="rm-deps" type="checkbox" ${removeDepsChecked ? "checked" : ""} onchange="removeDepsChecked = this.checked" />
            <span>
              Also remove ${esc(removal.label)}
              <span class="check-sub">Installed by Kanso Try (${esc(removal.display_command)})</span>
            </span>
          </label>
        ` : ""}
        <div class="btn-row">
          <button class="btn btn-secondary" onclick="closeModal()">Cancel</button>
          <button class="btn btn-danger-solid" onclick="confirmUninstall()">Uninstall</button>
        </div>
      </div>
    `;
  }
}

function openModal(kind) {
  modal = kind;
  renderModal();
}

function closeModal() {
  modal = null;
  renderModal();
}

function saveAdvanced() {
  advanced.ram_mb = Number(document.getElementById("adv-ram").value);
  advanced.cpus = Number(document.getElementById("adv-cpus").value);
  advanced.viewer = document.getElementById("adv-viewer").value;
  advanced.local_iso = document.getElementById("adv-iso").value.trim();
  advanced.fullscreen = document.getElementById("adv-fs").checked;
  closeModal();
}

async function setKeyboard(code) {
  try {
    await apiPost("/api/keyboard", { keyboard: code });
    if (state) state.keyboard = code;
  } catch (e) { console.error(e); }
}

async function installTools() {
  lastScreenKey = "";
  try { await apiPost("/api/install-tools"); poll(); } catch (e) { alert(e.message); }
}

function skipViewer() {
  skipViewerPrompt = true;
  lastScreenKey = "";
  render();
}

async function launchVm() {
  lastScreenKey = "";
  stoppingSent = false;
  try {
    await apiPost("/api/launch", {
      keyboard: state ? state.keyboard : null,
      ram_mb: advanced.ram_mb,
      cpus: advanced.cpus,
      viewer: advanced.viewer,
      fullscreen: advanced.fullscreen,
      local_iso: advanced.local_iso || null
    });
    poll();
  } catch (e) { alert(e.message); }
}

async function stopVm() {
  stoppingSent = true;
  render();
  try { await apiPost("/api/stop"); } catch (e) { console.error(e); }
}

async function forceStopVm() {
  try { await apiPost("/api/force-stop"); } catch (e) { console.error(e); }
}

async function confirmUninstall() {
  const rm = removeDepsChecked;
  closeModal();
  lastScreenKey = "";
  try { await apiPost("/api/uninstall", { remove_deps: rm }); poll(); } catch (e) { alert(e.message); }
}

async function clearError() {
  lastScreenKey = "";
  try { await apiPost("/api/clear-error"); poll(); } catch (e) { console.error(e); }
}

async function poll() {
  try {
    const res = await fetch("/api/status", { cache: "no-store" });
    if (!res.ok) return;
    state = await res.json();
    render();
  } catch (_) {}
}

window.addEventListener("beforeunload", () => {
  try { navigator.sendBeacon("/api/bye"); } catch (_) {}
});

setInterval(poll, 700);
poll();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_hex_session_tokens() {
        let t1 = generate_session_token();
        let t2 = generate_session_token();
        assert_eq!(t1.len(), 48);
        assert!(t1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t1, t2);
    }

    #[test]
    fn enforces_loopback_host_and_csrf_token() {
        let mut headers = HashMap::new();
        headers.insert("host".into(), "127.0.0.1:4321".into());
        assert!(is_valid_host_header(&headers, 4321));
        assert!(!is_valid_host_header(&headers, 9999));

        headers.insert("host".into(), "evil.example:4321".into());
        assert!(!is_valid_host_header(&headers, 4321));

        assert!(!is_authorized(&headers, "secret"));
        headers.insert("x-kanso-token".into(), "secret".into());
        assert!(is_authorized(&headers, "secret"));
    }

    #[test]
    fn embeds_official_kanso_logo_and_clean_html() {
        assert!(KANSO_ICON_SVG.contains("<svg"));
        assert!(KANSO_ICON_SVG.contains("Kanso OS"));
        assert!(INDEX_HTML.contains("__KANSO_SESSION_TOKEN__"));
        assert!(INDEX_HTML.contains("/icon.svg"));
        assert!(INDEX_HTML.contains("Try Kanso OS"));
        assert!(INDEX_HTML.contains("Window &amp; escape controls"));
        assert!(INDEX_HTML.contains("Try in Kanso OS"));
        assert!(INDEX_HTML.contains("Thanks for trying Kanso OS"));
    }

    #[test]
    fn parses_installer_progress_lines_across_package_managers() {
        assert_eq!(
            parse_installer_progress_line("virt-viewer-11.0-3  64%"),
            Some(("virt-viewer-11.0-3 64%".into(), Some(64)))
        );
        assert_eq!(
            parse_installer_progress_line("(2/4) installing spice-gtk"),
            Some(("(2/4) installing spice-gtk".into(), Some(50)))
        );
        assert_eq!(
            parse_installer_progress_line("\x1b[32m  ██████░░ 82%\x1b[0m"),
            Some(("82%".into(), Some(82)))
        );
        assert_eq!(parse_installer_progress_line("-"), None);
        assert_eq!(parse_installer_progress_line("   "), None);
    }

    #[test]
    fn formats_stale_arch_mirror_404_error_clearly() {
        let plan = InstallPlan {
            label: "Arch Linux (pacman)".into(),
            display_command: "sudo pacman -S --needed --noconfirm virt-viewer".into(),
            program: "sudo".into(),
            args: vec![],
        };
        let huge = "error: failed retrieving file 'spice-gtk-0.43-2-x86_64.pkg.tar.zst' : The requested URL returned error: 404 ".repeat(20);
        let msg = format_installer_error(&huge, &plan);
        assert!(msg.contains("sudo pacman -Syu"));
        assert!(msg.len() < 300);
    }
}
