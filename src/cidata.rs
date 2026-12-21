use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use serde::Serialize;

const SECTOR_SIZE: usize = 2048;

/// Keyboard layouts supported by Kanso OS Live (`kanso_installer.state.KEYBOARD_LAYOUTS`).
pub const SUPPORTED_KEYBOARDS: &[(&str, &str)] = &[
    ("us", "English (US)"),
    ("uk", "English (UK)"),
    ("de", "German (DE)"),
    ("fr", "French (FR)"),
    ("es", "Spanish (ES)"),
    ("it", "Italian (IT)"),
    ("pt", "Portuguese (PT)"),
    ("br", "Portuguese (BR)"),
    ("nl", "Dutch (NL)"),
    ("se", "Swedish (SE)"),
    ("no", "Norwegian (NO)"),
    ("dk", "Danish (DK)"),
    ("pl", "Polish (PL)"),
    ("jp", "Japanese (JP)"),
    ("us-colemak", "English (Colemak)"),
    ("us-dvorak", "English (Dvorak)"),
];

/// Normalize a keyboard layout code against the supported Kanso OS layouts (falling back to `"us"`).
pub fn normalize_keyboard(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "us".to_string();
    }
    if SUPPORTED_KEYBOARDS.iter().any(|(code, _)| *code == lower) {
        return lower;
    }
    // Map common XKB / locale aliases to Kanso OS layout codes.
    match lower.as_str() {
        "gb" | "en-gb" | "en_gb" => "uk".to_string(),
        "en" | "en-us" | "en_us" => "us".to_string(),
        "de-de" | "de_de" | "de-at" | "de_at" | "de-ch" | "de_ch" | "de-latin1" => "de".to_string(),
        "fr-fr" | "fr_fr" | "fr-be" | "fr_be" | "fr-ca" | "fr_ca" => "fr".to_string(),
        "es-es" | "es_es" | "es-mx" | "es_mx" => "es".to_string(),
        "it-it" | "it_it" => "it".to_string(),
        "pt-pt" | "pt_pt" => "pt".to_string(),
        "pt-br" | "pt_br" => "br".to_string(),
        "nl-nl" | "nl_nl" => "nl".to_string(),
        "sv" | "sv-se" | "sv_se" => "se".to_string(),
        "nb" | "nn" | "nb-no" | "nb_no" | "no-no" => "no".to_string(),
        "da" | "da-dk" | "da_dk" => "dk".to_string(),
        "pl-pl" | "pl_pl" => "pl".to_string(),
        "ja" | "ja-jp" | "ja_jp" | "jp106" => "jp".to_string(),
        "colemak" => "us-colemak".to_string(),
        "dvorak" => "us-dvorak".to_string(),
        other => {
            // Try base prefix before '-', '_', or '.' (e.g. "de_DE.UTF-8" -> "de").
            let base = other.split(['-', '_', '.']).next().unwrap_or("").trim();
            if SUPPORTED_KEYBOARDS.iter().any(|(code, _)| *code == base) {
                base.to_string()
            } else {
                "us".to_string()
            }
        }
    }
}

pub fn keyboard_label(code: &str) -> &'static str {
    let norm = normalize_keyboard(code);
    SUPPORTED_KEYBOARDS
        .iter()
        .find(|(c, _)| *c == norm)
        .map(|(_, label)| *label)
        .unwrap_or("English (US)")
}

#[cfg(target_os = "linux")]
fn parse_kv_file(path: &str, key: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == key {
                let cleaned = v
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim();
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    None
}

/// Best-effort host keyboard layout detection across Linux, Windows, and macOS.
/// Always returns a valid Kanso OS keyboard code (falling back to `"us"`).
pub fn detect_host_keyboard() -> String {
    #[cfg(target_os = "linux")]
    {
        // On pure X11 (not Wayland/XWayland), setxkbmap reflects the active session layout.
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            if let Ok(out) = Command::new("setxkbmap").arg("-query").output() {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let mut layout: Option<String> = None;
                    let mut variant: Option<String> = None;
                    for line in text.lines() {
                        if let Some(rest) = line.strip_prefix("layout:") {
                            layout = rest.trim().split(',').next().map(|s| s.trim().to_string());
                        } else if let Some(rest) = line.strip_prefix("variant:") {
                            variant = rest.trim().split(',').next().map(|s| s.trim().to_string());
                        }
                    }
                    if let Some(l) = layout.filter(|s| !s.is_empty()) {
                        if let Some(v) = variant.filter(|s| !s.is_empty()) {
                            let combined = format!("{l}-{v}");
                            if SUPPORTED_KEYBOARDS.iter().any(|(c, _)| *c == combined) {
                                return combined;
                            }
                        }
                        return normalize_keyboard(&l);
                    }
                }
            }
        }
        // Systemd / Arch / Debian keyboard configuration (works reliably on Wayland & Hyprland).
        if let Some(kb) = parse_kv_file("/etc/vconsole.conf", "XKBLAYOUT") {
            return normalize_keyboard(&kb);
        }
        if let Some(kb) = parse_kv_file("/etc/default/keyboard", "XKBLAYOUT") {
            return normalize_keyboard(&kb);
        }
        if let Some(kb) = parse_kv_file("/etc/vconsole.conf", "KEYMAP") {
            return normalize_keyboard(&kb);
        }
        if let Ok(out) = Command::new("localectl").arg("status").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed
                        .strip_prefix("X11 Layout:")
                        .or_else(|| trimmed.strip_prefix("VC Keymap:"))
                    {
                        let first = rest.trim().split(',').next().unwrap_or("").trim();
                        if !first.is_empty() && first != "(unset)" {
                            return normalize_keyboard(first);
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(out) = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-WinUserLanguageList | Select-Object -First 1 -ExpandProperty LanguageTag)",
            ])
            .output()
        {
            if out.status.success() {
                let tag = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !tag.is_empty() {
                    return normalize_keyboard(&tag);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("defaults")
            .args(["read", "-g", "AppleLocale"])
            .output()
        {
            if out.status.success() {
                let locale = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !locale.is_empty() {
                    return normalize_keyboard(&locale);
                }
            }
        }
    }

    if let Ok(lang) = std::env::var("LANG") {
        let stripped = lang.split('.').next().unwrap_or("");
        if !stripped.is_empty() && !stripped.eq_ignore_ascii_case("c") && stripped != "POSIX" {
            return normalize_keyboard(stripped);
        }
    }

    "us".to_string()
}

#[derive(Debug, Clone, Serialize)]
struct TryLiveDirective {
    mode: &'static str,
    keyboard: String,
}

fn write_both_u16(dst: &mut [u8], val: u16) {
    dst[0..2].copy_from_slice(&val.to_le_bytes());
    dst[2..4].copy_from_slice(&val.to_be_bytes());
}

fn write_both_u32(dst: &mut [u8], val: u32) {
    dst[0..4].copy_from_slice(&val.to_le_bytes());
    dst[4..8].copy_from_slice(&val.to_be_bytes());
}

fn write_str_a(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn rr_px(mode: u32, nlink: u32, uid: u32, gid: u32) -> Vec<u8> {
    let mut out = vec![0u8; 44];
    out[0] = b'P';
    out[1] = b'X';
    out[2] = 44;
    out[3] = 1;
    write_both_u32(&mut out[4..12], mode);
    write_both_u32(&mut out[12..20], nlink);
    write_both_u32(&mut out[20..28], uid);
    write_both_u32(&mut out[28..36], gid);
    write_both_u32(&mut out[36..44], 1);
    out
}

fn rr_nm(name: &str) -> Vec<u8> {
    let nb = name.as_bytes();
    let mut out = Vec::with_capacity(5 + nb.len());
    out.push(b'N');
    out.push(b'M');
    out.push((5 + nb.len()) as u8);
    out.push(1);
    out.push(0); // flags: full name in single NM entry
    out.extend_from_slice(nb);
    out
}

fn rr_sp() -> [u8; 7] {
    [b'S', b'P', 7, 1, 0xbe, 0xef, 0]
}

fn rr_er() -> Vec<u8> {
    let ext_id = b"RRIP_1991A";
    let ext_des = b"POSIX file system semantics";
    let ext_src = b"IEEE P1282";
    let total = 8 + ext_id.len() + ext_des.len() + ext_src.len();
    debug_assert!(total < 160);
    let mut out = Vec::with_capacity(total);
    out.push(b'E');
    out.push(b'R');
    out.push(total as u8);
    out.push(1);
    out.push(ext_id.len() as u8);
    out.push(ext_des.len() as u8);
    out.push(ext_src.len() as u8);
    out.push(1); // extension version
    out.extend_from_slice(ext_id);
    out.extend_from_slice(ext_des);
    out.extend_from_slice(ext_src);
    out
}

fn build_dir_record(lba: u32, size: u32, flags: u8, id: &[u8], system_use: &[u8]) -> Vec<u8> {
    let id_len = id.len();
    let pad_len = usize::from(id_len.is_multiple_of(2));
    let mut len = 33 + id_len + pad_len + system_use.len();
    let su_pad = usize::from(!len.is_multiple_of(2));
    len += su_pad;

    let mut rec = vec![0u8; len];
    rec[0] = len as u8;
    rec[1] = 0;
    write_both_u32(&mut rec[2..10], lba);
    write_both_u32(&mut rec[10..18], size);
    // Recording date/time (2026-01-01 00:00:00 UTC)
    rec[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    rec[25] = flags;
    rec[26] = 0;
    rec[27] = 0;
    write_both_u16(&mut rec[28..32], 1);
    rec[32] = id_len as u8;
    rec[33..33 + id_len].copy_from_slice(id);
    let su_start = 33 + id_len + pad_len;
    rec[su_start..su_start + system_use.len()].copy_from_slice(system_use);
    rec
}

/// Single file entry to pack into the root directory of a generated `CIDATA` ISO.
pub struct CidataFile<'a> {
    pub rock_ridge_name: &'a str,
    pub iso9660_name: &'a [u8],
    pub payload: &'a [u8],
}

/// Build a compliant ISO9660 + Rock Ridge volume labeled `volume_label` containing one or more
/// files with zero external dependencies (works identically on Linux, Windows, and macOS).
pub fn build_cidata_iso_files(volume_label: &str, files: &[CidataFile<'_>]) -> Vec<u8> {
    let path_table_le_lba: u32 = 18;
    let path_table_be_lba: u32 = 19;
    let root_dir_lba: u32 = 20;
    let first_file_lba: u32 = 21;

    let mut file_lbas = Vec::with_capacity(files.len());
    let mut next_lba = first_file_lba;
    for f in files {
        file_lbas.push(next_lba);
        let sectors = f.payload.len().div_ceil(SECTOR_SIZE).max(1) as u32;
        next_lba += sectors;
    }

    let total_sectors = next_lba.max(first_file_lba + 1);
    let mut iso = vec![0u8; (total_sectors as usize) * SECTOR_SIZE];

    // Sector 16: Primary Volume Descriptor (ECMA-119)
    let pvd = &mut iso[16 * SECTOR_SIZE..17 * SECTOR_SIZE];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    write_str_a(&mut pvd[8..40], "KANSO");
    write_str_a(&mut pvd[40..72], volume_label);
    write_both_u32(&mut pvd[80..88], total_sectors);
    write_both_u16(&mut pvd[120..124], 1);
    write_both_u16(&mut pvd[124..128], 1);
    write_both_u16(&mut pvd[128..132], SECTOR_SIZE as u16);
    write_both_u32(&mut pvd[132..140], 10);
    pvd[140..144].copy_from_slice(&path_table_le_lba.to_le_bytes());
    pvd[148..152].copy_from_slice(&path_table_be_lba.to_be_bytes());

    let root_record_pvd = build_dir_record(root_dir_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]);
    debug_assert_eq!(root_record_pvd.len(), 34);
    pvd[156..190].copy_from_slice(&root_record_pvd);

    write_str_a(&mut pvd[190..318], "");
    write_str_a(&mut pvd[318..446], "KANSO-LAB");
    write_str_a(&mut pvd[446..574], "KANSO-LAB");
    write_str_a(&mut pvd[574..702], "");
    pvd[813..830].copy_from_slice(b"2026010100000000\0");
    pvd[830..847].copy_from_slice(b"2026010100000000\0");
    pvd[847..864].copy_from_slice(b"0000000000000000\0");
    pvd[864..881].copy_from_slice(b"0000000000000000\0");
    pvd[881] = 1;

    // Sector 17: Volume Descriptor Set Terminator
    let term = &mut iso[17 * SECTOR_SIZE..18 * SECTOR_SIZE];
    term[0] = 0xff;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    // Sector 18: Path Table (LE)
    let pt_le = &mut iso[(path_table_le_lba as usize) * SECTOR_SIZE..];
    pt_le[0] = 1;
    pt_le[1] = 0;
    pt_le[2..6].copy_from_slice(&root_dir_lba.to_le_bytes());
    pt_le[6..8].copy_from_slice(&1u16.to_le_bytes());
    pt_le[8] = 0;

    // Sector 19: Path Table (BE)
    let pt_be = &mut iso[(path_table_be_lba as usize) * SECTOR_SIZE..];
    pt_be[0] = 1;
    pt_be[1] = 0;
    pt_be[2..6].copy_from_slice(&root_dir_lba.to_be_bytes());
    pt_be[6..8].copy_from_slice(&1u16.to_be_bytes());
    pt_be[8] = 0;

    // Sector 20: Root Directory with Rock Ridge SP + ER + PX + NM entries
    let mut dot_su = Vec::new();
    dot_su.extend_from_slice(&rr_sp());
    dot_su.extend_from_slice(&rr_px(0o040555, 2, 0, 0));
    dot_su.extend_from_slice(&rr_er());
    let dot_rec = build_dir_record(root_dir_lba, SECTOR_SIZE as u32, 0x02, &[0], &dot_su);

    let dotdot_su = rr_px(0o040555, 2, 0, 0);
    let dotdot_rec = build_dir_record(root_dir_lba, SECTOR_SIZE as u32, 0x02, &[1], &dotdot_su);

    let root_off = (root_dir_lba as usize) * SECTOR_SIZE;
    let mut cur = root_off;
    iso[cur..cur + dot_rec.len()].copy_from_slice(&dot_rec);
    cur += dot_rec.len();
    iso[cur..cur + dotdot_rec.len()].copy_from_slice(&dotdot_rec);
    cur += dotdot_rec.len();

    for (f, &lba) in files.iter().zip(file_lbas.iter()) {
        let mut file_su = Vec::new();
        file_su.extend_from_slice(&rr_px(0o100444, 1, 0, 0));
        file_su.extend_from_slice(&rr_nm(f.rock_ridge_name));
        let file_rec =
            build_dir_record(lba, f.payload.len() as u32, 0x00, f.iso9660_name, &file_su);
        debug_assert!(cur + file_rec.len() <= root_off + SECTOR_SIZE);
        iso[cur..cur + file_rec.len()].copy_from_slice(&file_rec);
        cur += file_rec.len();

        let data_off = (lba as usize) * SECTOR_SIZE;
        iso[data_off..data_off + f.payload.len()].copy_from_slice(f.payload);
    }

    iso
}

/// Build a compliant ISO9660 + Rock Ridge volume labeled `CIDATA` containing a single file
/// with zero external dependencies (works identically on Linux, Windows, and macOS).
pub fn build_cidata_iso_bytes(
    volume_label: &str,
    file_name: &str,
    iso9660_name: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    build_cidata_iso_files(
        volume_label,
        &[CidataFile {
            rock_ridge_name: file_name,
            iso9660_name,
            payload,
        }],
    )
}

/// Write a tiny `CIDATA` ISO containing the `kanso-try-live` marker and keyboard layout
/// so Kanso OS boots straight into the Live desktop without showing the installer TUI menu.
pub fn write_try_live_cidata_iso(dest: &Path, keyboard: &str) -> Result<()> {
    let directive = TryLiveDirective {
        mode: "try_live",
        keyboard: normalize_keyboard(keyboard),
    };
    let mut payload =
        serde_json::to_vec(&directive).context("failed to serialize try-live marker")?;
    payload.push(b'\n');
    let bytes = build_cidata_iso_bytes("CIDATA", "kanso-try-live", b"KANSO_TR.;1", &payload);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, &bytes)
        .with_context(|| format!("failed to write try-live cidata image {}", dest.display()))?;
    Ok(())
}

/// Unattended Kanso OS NoCloud autoinstall parameters for zero-touch `kanso-lab vm init`.
#[derive(Debug, Clone)]
pub struct AutoinstallConfig {
    pub username: String,
    pub password: String,
    pub hostname: String,
    pub keyboard: String,
    pub timezone: String,
    pub ssh_authorized_keys: Vec<String>,
}

impl Default for AutoinstallConfig {
    fn default() -> Self {
        Self {
            username: "kanso".to_string(),
            password: "kanso".to_string(),
            hostname: "kanso-lab".to_string(),
            keyboard: "us".to_string(),
            timezone: "UTC".to_string(),
            ssh_authorized_keys: Vec::new(),
        }
    }
}

/// Build the `kanso-install.json` payload matching Kanso OS's official NoCloud cidata schema.
pub fn build_autoinstall_json(cfg: &AutoinstallConfig) -> serde_json::Value {
    serde_json::json!({
        "kanso": {
            "keyboard": normalize_keyboard(&cfg.keyboard),
            "timezone": cfg.timezone,
            "locale": "en_US.UTF-8",
            "hostname": cfg.hostname,
            "user": {
                "full_name": "Kanso Lab",
                "username": cfg.username,
                "password": cfg.password,
                "ssh_authorized_keys": cfg.ssh_authorized_keys,
            },
            "firmware": "uefi",
            "disk": {
                "target": "/dev/vda",
                "mode": "full_disk",
            },
            "security": {
                "luks_enabled": false,
            },
            "qemu_guest_agent": true,
            "ssh_authorized_keys": cfg.ssh_authorized_keys,
            "post_install_action": "poweroff",
        }
    })
}

/// Write a pure-Rust `CIDATA` ISO containing `kanso-install.json` and `meta-data` for
/// zero-touch unattended installation of the official Kanso OS ISO with `qemu-guest-agent`.
pub fn write_autoinstall_cidata_iso(dest: &Path, cfg: &AutoinstallConfig) -> Result<()> {
    let mut install_json = serde_json::to_vec_pretty(&build_autoinstall_json(cfg))
        .context("failed to serialize autoinstall cidata JSON")?;
    install_json.push(b'\n');
    let meta = format!(
        "instance-id: kanso-lab-golden\nlocal-hostname: {}\n",
        cfg.hostname
    );
    let bytes = build_cidata_iso_files(
        "CIDATA",
        &[
            CidataFile {
                rock_ridge_name: "kanso-install.json",
                iso9660_name: b"KANSO_IN.JSO;1",
                payload: &install_json,
            },
            CidataFile {
                rock_ridge_name: "meta-data",
                iso9660_name: b"META_DAT.;1",
                payload: meta.as_bytes(),
            },
        ],
    );
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, &bytes).with_context(|| {
        format!(
            "failed to write autoinstall cidata image {}",
            dest.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_keyboard_codes_and_locale_aliases() {
        assert_eq!(normalize_keyboard("us"), "us");
        assert_eq!(normalize_keyboard("DE"), "de");
        assert_eq!(normalize_keyboard("gb"), "uk");
        assert_eq!(normalize_keyboard("de_DE.UTF-8"), "de");
        assert_eq!(normalize_keyboard("pt-BR"), "br");
        assert_eq!(normalize_keyboard("sv_SE"), "se");
        assert_eq!(normalize_keyboard("ja-JP"), "jp");
        assert_eq!(normalize_keyboard("us-colemak"), "us-colemak");
        assert_eq!(normalize_keyboard("unknown-layout"), "us");
    }

    #[test]
    fn builds_valid_try_live_cidata_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("try-live.iso");
        write_try_live_cidata_iso(&iso_path, "de").unwrap();

        let bytes = fs::read(&iso_path).unwrap();
        assert!(bytes.len() >= 22 * SECTOR_SIZE);
        assert_eq!(&bytes[16 * SECTOR_SIZE + 1..16 * SECTOR_SIZE + 6], b"CD001");
        let label =
            std::str::from_utf8(&bytes[16 * SECTOR_SIZE + 40..16 * SECTOR_SIZE + 46]).unwrap();
        assert_eq!(label, "CIDATA");
        assert_eq!(&bytes[17 * SECTOR_SIZE], &0xff);

        if which::which("xorriso").is_err() {
            return;
        }

        let ls = Command::new("xorriso")
            .args(["-indev", &iso_path.display().to_string(), "-ls", "/"])
            .output()
            .unwrap();
        let ls_stdout = String::from_utf8_lossy(&ls.stdout);
        let ls_stderr = String::from_utf8_lossy(&ls.stderr);
        assert!(ls.status.success(), "xorriso -ls failed: {ls_stderr}");
        assert!(
            ls_stdout.contains("kanso-try-live"),
            "expected kanso-try-live in {ls_stdout:?}"
        );
        assert!(
            ls_stderr.contains("'CIDATA'"),
            "expected CIDATA volume id in {ls_stderr:?}"
        );

        let extracted = tmp.path().join("marker.json");
        let ex = Command::new("xorriso")
            .args([
                "-osirrox",
                "on",
                "-indev",
                &iso_path.display().to_string(),
                "-extract",
                "/kanso-try-live",
                &extracted.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(
            ex.status.success(),
            "xorriso extract failed: {}",
            String::from_utf8_lossy(&ex.stderr)
        );
        let text = fs::read_to_string(&extracted).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["mode"], "try_live");
        assert_eq!(parsed["keyboard"], "de");
    }

    #[test]
    fn builds_valid_multifile_autoinstall_cidata_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("autoinstall.iso");
        let cfg = AutoinstallConfig {
            ssh_authorized_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest kanso-lab".into()],
            ..Default::default()
        };
        write_autoinstall_cidata_iso(&iso_path, &cfg).unwrap();

        let bytes = fs::read(&iso_path).unwrap();
        assert!(bytes.len() >= 23 * SECTOR_SIZE);
        assert_eq!(&bytes[16 * SECTOR_SIZE + 1..16 * SECTOR_SIZE + 6], b"CD001");

        if which::which("xorriso").is_err() {
            return;
        }

        let ls = Command::new("xorriso")
            .args(["-indev", &iso_path.display().to_string(), "-ls", "/"])
            .output()
            .unwrap();
        let ls_stdout = String::from_utf8_lossy(&ls.stdout);
        assert!(ls.status.success());
        assert!(ls_stdout.contains("kanso-install.json"), "{ls_stdout:?}");
        assert!(ls_stdout.contains("meta-data"), "{ls_stdout:?}");

        let extracted = tmp.path().join("kanso-install.json");
        let ex = Command::new("xorriso")
            .args([
                "-osirrox",
                "on",
                "-indev",
                &iso_path.display().to_string(),
                "-extract",
                "/kanso-install.json",
                &extracted.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(ex.status.success());
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&extracted).unwrap()).unwrap();
        assert_eq!(parsed["kanso"]["qemu_guest_agent"], true);
        assert_eq!(parsed["kanso"]["post_install_action"], "poweroff");
        assert_eq!(parsed["kanso"]["firmware"], "uefi");
        assert_eq!(parsed["kanso"]["user"]["username"], "kanso");
        assert_eq!(
            parsed["kanso"]["ssh_authorized_keys"][0],
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest kanso-lab"
        );
    }
}
