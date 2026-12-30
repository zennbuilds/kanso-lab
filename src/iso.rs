use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::util::{command_exists, format_bytes, free_disk_bytes, run_checked};

pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/zennbuilds/kanso-os/releases?per_page=10";
pub const PAGES_ORIGIN: &str = "https://kanso-os.pages.dev";
pub const PAGES_RELEASE_JS_URL: &str = "https://kanso-os.pages.dev/release.js";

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

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    pub phase: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub message: String,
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

fn format_curl_download_error(exit_code: Option<i32>, stderr: &str) -> String {
    let trimmed = stderr.trim();
    for code in [503u16, 502, 504] {
        let needle = format!("error: {code}");
        if trimmed.contains(&needle) {
            return format!(
                "The Kanso OS download server is temporarily unavailable (HTTP {code}). Please try again later."
            );
        }
    }
    if trimmed.contains("error: 404") {
        return "The Kanso OS download file was not found on the server (HTTP 404).".to_string();
    }
    if matches!(exit_code, Some(6) | Some(7)) {
        return "Could not reach the Kanso OS download server. Check your internet connection."
            .to_string();
    }
    if trimmed.is_empty() {
        format!("Download failed (curl exit {:?}).", exit_code)
    } else {
        format!("Download failed: {trimmed}")
    }
}

fn download_file_fallback(url: &str, dest: &Path) -> Result<()> {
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
    let _ = (url, dest);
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
        if let Some((k, v)) = line.trim().split_once(':') {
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

/// Download (or reuse a verified cached copy of) a Kanso OS ISO release into `iso_dir`.
pub fn download_iso_release_to_dir<F>(
    iso_dir: &Path,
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
    fs::create_dir_all(iso_dir)?;
    let final_path = iso_dir.join(&release.file_name);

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
    check_free_space_for_download(iso_dir, bytes_total)?;
    let part_path = iso_dir.join(format!("{}.part", release.file_name));

    if !command_exists("curl") {
        on_progress(DownloadProgress {
            phase: "downloading".into(),
            bytes_done: 0,
            bytes_total,
            message: format!("Downloading Kanso OS {}...", release.version),
        });
        download_file_fallback(&release.iso_url, &part_path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sha256_text_with_matching_filename() {
        let h1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let h2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let text = format!("{h1}  other.iso\n{h2} *kanso-os-0.1.2-x86_64.iso\n");
        assert_eq!(
            parse_sha256_text(&text, Some("kanso-os-0.1.2-x86_64.iso")).as_deref(),
            Some(h2)
        );
    }

    #[test]
    fn parses_pages_and_github_releases() {
        let js = r#"
const LATEST = {
  version: "0.1.2",
  url: "/downloads/kanso-os-0.1.2-x86_64.iso",
  sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  size: "5.1 GB"
};
"#;
        let rel = parse_pages_release_js(js, PAGES_ORIGIN).unwrap();
        assert_eq!(rel.version, "0.1.2");
        assert_eq!(
            rel.iso_url,
            "https://kanso-os.pages.dev/downloads/kanso-os-0.1.2-x86_64.iso"
        );

        let gh = r#"[{
            "tag_name": "v0.2.0",
            "draft": false,
            "assets": [
              {"name": "kanso-os-0.2.0-x86_64.iso", "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso", "size": 2147483648},
              {"name": "kanso-os-0.2.0-x86_64.iso.sha256", "browser_download_url": "https://github.com/zennbuilds/kanso-os/releases/download/v0.2.0/kanso-os-0.2.0-x86_64.iso.sha256"}
            ]
        }]"#;
        let rel = parse_github_releases_json(gh).unwrap();
        assert_eq!(rel.version, "0.2.0");
        assert!(rel.sha256_url.is_some());
    }

    #[test]
    fn discovers_kanso_isos_in_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("kanso-os-0.1.2-x86_64.iso");
        let noise = tmp.path().join("ubuntu.iso");
        fs::write(&iso, vec![0u8; 1024]).unwrap();
        fs::write(&noise, vec![0u8; 1024]).unwrap();
        let found = discover_isos_in_dirs(&[(tmp.path().to_path_buf(), "cache")]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file_name, "kanso-os-0.1.2-x86_64.iso");
    }
}
