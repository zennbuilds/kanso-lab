use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Directories synced from a local `kanso-os` repository checkout into sandbox/VM environments.
pub const RUNTIME_SYNC_DIRS: &[&str] = &[
    "scripts",
    "themes",
    "settings",
    "packages",
    "assets/shell/icons",
    "assets/icons",
    "assets/brand",
    "configs",
    "system",
    ".agents/skills",
];

/// Individual files synced from a local `kanso-os` repository checkout.
pub const RUNTIME_SYNC_FILES: &[&str] = &[
    "VERSION",
    "native/shell/charging-rail.json",
    "native/shell/src/config/scroll_edges.css",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub size: u64,
    pub hash: u64,
    pub executable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncManifest {
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Debug, Clone)]
pub struct SyncDelta {
    pub changed: Vec<(String, PathBuf, bool)>,
    pub removed: Vec<String>,
    pub unchanged: usize,
    pub manifest: SyncManifest,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| matches!(ext, "sh" | "py"))
    }
}

fn should_skip_component(name: &str) -> bool {
    matches!(
        name,
        ".git" | "__pycache__" | ".ruff_cache" | ".pytest_cache" | "node_modules" | "target"
    ) || name.ends_with(".pyc")
        || name.ends_with(".pyo")
}

fn walk_dir_collect(
    repo_root: &Path,
    cur_dir: &Path,
    out: &mut BTreeMap<String, (PathBuf, FileEntry)>,
) -> Result<()> {
    let entries = match fs::read_dir(cur_dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if should_skip_component(name) {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            walk_dir_collect(repo_root, &path, out)?;
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(repo_root) else {
                continue;
            };
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let data = match fs::read(&path) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let entry = FileEntry {
                size: data.len() as u64,
                hash: fnv1a_64(&data),
                executable: is_executable(&path),
            };
            out.insert(rel_posix, (path, entry));
        }
    }
    Ok(())
}

/// Scan the runtime files in a `kanso-os` checkout and compute an incremental delta against `prev`.
pub fn compute_sync_delta(
    repo_root: &Path,
    prev: Option<&SyncManifest>,
    include_wallpapers: bool,
) -> Result<SyncDelta> {
    let mut current: BTreeMap<String, (PathBuf, FileEntry)> = BTreeMap::new();

    for rel_dir in RUNTIME_SYNC_DIRS {
        let dir = repo_root.join(rel_dir);
        if dir.is_dir() {
            walk_dir_collect(repo_root, &dir, &mut current)?;
        }
    }
    if include_wallpapers {
        let wp = repo_root.join("assets/wallpapers");
        if wp.is_dir() {
            walk_dir_collect(repo_root, &wp, &mut current)?;
        }
    }
    for rel_file in RUNTIME_SYNC_FILES {
        let path = repo_root.join(rel_file);
        if path.is_file() {
            if let Ok(data) = fs::read(&path) {
                let entry = FileEntry {
                    size: data.len() as u64,
                    hash: fnv1a_64(&data),
                    executable: is_executable(&path),
                };
                current.insert((*rel_file).to_string(), (path, entry));
            }
        }
    }

    let empty = SyncManifest::default();
    let prev_map = &prev.unwrap_or(&empty).files;

    let mut changed = Vec::new();
    let mut unchanged = 0usize;
    let mut manifest = SyncManifest::default();

    for (rel, (abs, entry)) in current {
        let is_same = prev_map.get(&rel) == Some(&entry);
        if is_same {
            unchanged += 1;
        } else {
            changed.push((rel.clone(), abs, entry.executable));
        }
        manifest.files.insert(rel, entry);
    }

    let mut removed = Vec::new();
    for old_rel in prev_map.keys() {
        if !manifest.files.contains_key(old_rel) {
            removed.push(old_rel.clone());
        }
    }

    Ok(SyncDelta {
        changed,
        removed,
        unchanged,
        manifest,
    })
}

pub fn load_manifest(path: &Path) -> Option<SyncManifest> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_manifest(path: &Path, manifest: &SyncManifest) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let raw = serde_json::to_string(manifest)?;
    fs::write(path, raw)?;
    Ok(())
}

/// Pack a list of `(rel_posix_path, host_path, executable)` entries into a portable POSIX USTAR
/// tar archive in memory (zero external `tar` binary needed on Linux, Windows, or macOS).
pub fn build_ustar_archive(entries: &[(String, PathBuf, bool)]) -> Result<Vec<u8>> {
    let mut archive = Vec::new();
    for (rel, host_path, executable) in entries {
        let data = fs::read(host_path)
            .with_context(|| format!("failed to read {} for sync", host_path.display()))?;
        let mode = if *executable { 0o755u32 } else { 0o644u32 };
        append_ustar_entry(&mut archive, rel, &data, mode)?;
    }
    // End-of-archive marker: two 512-byte zero blocks.
    archive.extend_from_slice(&[0u8; 1024]);
    Ok(archive)
}

fn split_ustar_path(path: &str) -> Result<(String, String)> {
    if path.len() <= 100 {
        return Ok((String::new(), path.to_string()));
    }
    // Split at a '/' so prefix <= 155 and name <= 100.
    for (idx, ch) in path.char_indices() {
        if ch == '/' {
            let prefix = &path[..idx];
            let name = &path[idx + 1..];
            if prefix.len() <= 155 && !name.is_empty() && name.len() <= 100 {
                return Ok((prefix.to_string(), name.to_string()));
            }
        }
    }
    anyhow::bail!("path too long for USTAR archive: {path}");
}

fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len() - 1;
    let formatted = format!("{val:0width$o}");
    let bytes = formatted.as_bytes();
    let start = bytes.len().saturating_sub(width);
    dst[..width].copy_from_slice(&bytes[start..]);
    dst[width] = 0;
}

fn append_ustar_entry(out: &mut Vec<u8>, rel_path: &str, data: &[u8], mode: u32) -> Result<()> {
    let (prefix, name) = split_ustar_path(rel_path)?;
    let mut header = [0u8; 512];
    header[0..name.len()].copy_from_slice(name.as_bytes());
    write_octal(&mut header[100..108], u64::from(mode));
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], data.len() as u64);
    write_octal(&mut header[136..148], 1_700_000_000);
    header[148..156].fill(b' ');
    header[156] = b'0'; // regular file
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }

    let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    let cksum_str = format!("{cksum:06o}\0 ");
    header[148..156].copy_from_slice(cksum_str.as_bytes());

    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    let rem = data.len() % 512;
    if rem != 0 {
        out.extend_from_slice(&vec![0u8; 512 - rem]);
    }
    Ok(())
}

/// Shell snippet that deploys synced files from `/workspace` into Kanso OS packaged paths
/// (used identically in sandbox copy-mode and inside guest VMs).
pub fn vm_apply_synced_files_script(removed: &[String]) -> String {
    let mut script = String::from(
        "set -e\n\
         mkdir -p /usr/lib/kanso/scripts /usr/lib/kanso/libexec /usr/lib/kanso/themes \
                  /usr/share/kanso/themes /usr/share/kanso/settings /usr/share/kanso/manifests \
                  /usr/share/kanso/catalog /usr/share/kanso/shell/icons /usr/share/kanso/icons \
                  /usr/share/kanso/brand /usr/share/kanso/agent-skills /usr/share/icons/hicolor/scalable/status \
                  /usr/share/icons/hicolor/scalable/apps\n",
    );

    // Clean removed files inside staging dir before copying.
    for rel in removed {
        let quoted = crate::util::shell_quote(&format!("/tmp/kanso-os-sync/{rel}"));
        script.push_str(&format!("rm -f {quoted}\n"));
    }

    script.push_str(
        r#"
SRC=/tmp/kanso-os-sync
if [ -d "$SRC/scripts" ]; then
  cp -a "$SRC/scripts/." /usr/lib/kanso/scripts/
fi
if [ -d "$SRC/scripts/system" ]; then
  cp -a "$SRC/scripts/system/." /usr/lib/kanso/libexec/
fi
if [ -d "$SRC/themes" ]; then
  cp -a "$SRC/themes/." /usr/share/kanso/themes/
fi
if [ -d "$SRC/settings" ]; then
  cp -a "$SRC/settings/." /usr/share/kanso/settings/
fi
if [ -d "$SRC/packages" ]; then
  cp -a "$SRC/packages/." /usr/share/kanso/manifests/
  if [ -f "$SRC/packages/kanso-catalog.json" ]; then
    cp -f "$SRC/packages/kanso-catalog.json" /usr/share/kanso/catalog/kanso-catalog.json
  fi
fi
if [ -d "$SRC/assets/shell/icons" ]; then
  cp -a "$SRC/assets/shell/icons/." /usr/share/kanso/shell/icons/
  for ic in "$SRC/assets/shell/icons"/kanso-*.svg; do
    [ -f "$ic" ] && cp -f "$ic" /usr/share/icons/hicolor/scalable/status/
  done
fi
if [ -d "$SRC/assets/icons" ]; then
  cp -a "$SRC/assets/icons/." /usr/share/kanso/icons/
fi
if [ -d "$SRC/assets/brand" ]; then
  cp -a "$SRC/assets/brand/." /usr/share/kanso/brand/
  [ -f "$SRC/assets/brand/kanso-logo.svg" ] && cp -f "$SRC/assets/brand/kanso-logo.svg" /usr/share/icons/hicolor/scalable/apps/kanso.svg
fi
if [ -f "$SRC/VERSION" ]; then
  cp -f "$SRC/VERSION" /usr/share/kanso/VERSION
fi
if [ -f "$SRC/native/shell/charging-rail.json" ]; then
  cp -f "$SRC/native/shell/charging-rail.json" /usr/share/kanso/shell/charging-rail.json
fi
if [ -f "$SRC/native/shell/src/config/scroll_edges.css" ]; then
  cp -f "$SRC/native/shell/src/config/scroll_edges.css" /usr/share/kanso/shell/scroll_edges.css
fi
"#,
    );
    script
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_incremental_delta_and_packs_valid_ustar() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("scripts/__pycache__")).unwrap();
        fs::create_dir_all(tmp.path().join("themes/sea_glass")).unwrap();
        fs::write(tmp.path().join("scripts/app.py"), b"print('v1')\n").unwrap();
        fs::write(tmp.path().join("scripts/__pycache__/app.pyc"), b"junk").unwrap();
        fs::write(
            tmp.path().join("themes/sea_glass/palette.toml"),
            b"name='sea'\n",
        )
        .unwrap();
        fs::write(tmp.path().join("VERSION"), b"0.1.1\n").unwrap();

        let d1 = compute_sync_delta(tmp.path(), None, false).unwrap();
        assert_eq!(d1.changed.len(), 3);
        assert!(d1.removed.is_empty());
        assert_eq!(d1.unchanged, 0);
        assert!(!d1
            .manifest
            .files
            .contains_key("scripts/__pycache__/app.pyc"));

        // Verify generated USTAR archive extracts cleanly with system `tar` if available.
        let tar_bytes = build_ustar_archive(&d1.changed).unwrap();
        assert_eq!(tar_bytes.len() % 512, 0);
        if which::which("tar").is_ok() {
            let out_dir = tmp.path().join("extracted");
            fs::create_dir_all(&out_dir).unwrap();
            let tar_file = tmp.path().join("sync.tar");
            fs::write(&tar_file, &tar_bytes).unwrap();
            let st = std::process::Command::new("tar")
                .args([
                    "-xf",
                    &tar_file.display().to_string(),
                    "-C",
                    &out_dir.display().to_string(),
                ])
                .status()
                .unwrap();
            assert!(st.success());
            assert_eq!(
                fs::read_to_string(out_dir.join("scripts/app.py")).unwrap(),
                "print('v1')\n"
            );
            assert_eq!(
                fs::read_to_string(out_dir.join("themes/sea_glass/palette.toml")).unwrap(),
                "name='sea'\n"
            );
        }

        // Second pass with no changes -> 0 changed files!
        let d2 = compute_sync_delta(tmp.path(), Some(&d1.manifest), false).unwrap();
        assert!(d2.changed.is_empty());
        assert!(d2.removed.is_empty());
        assert_eq!(d2.unchanged, 3);

        // Edit one file and remove another -> delta reports only those two.
        fs::write(tmp.path().join("scripts/app.py"), b"print('v2')\n").unwrap();
        fs::remove_file(tmp.path().join("VERSION")).unwrap();
        let d3 = compute_sync_delta(tmp.path(), Some(&d1.manifest), false).unwrap();
        assert_eq!(d3.changed.len(), 1);
        assert_eq!(d3.changed[0].0, "scripts/app.py");
        assert_eq!(d3.removed, vec!["VERSION"]);
        assert_eq!(d3.unchanged, 1);
    }
}
