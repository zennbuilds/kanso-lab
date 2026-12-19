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

/// Build a compliant ISO9660 + Rock Ridge volume labeled `CIDATA` containing a single file
/// with zero external dependencies (works identically on Linux, Windows, and macOS).
pub fn build_cidata_iso_bytes(
    volume_label: &str,
    file_name: &str,
    iso9660_name: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let path_table_le_lba: u32 = 18;
    let path_table_be_lba: u32 = 19;
    let root_dir_lba: u32 = 20;
    let file_lba: u32 = 21;

    let file_sectors = payload.len().div_ceil(SECTOR_SIZE).max(1) as u32;
    let total_sectors = file_lba + file_sectors;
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
    write_str_a(&mut pvd[318..446], "KANSO-TRY");
    write_str_a(&mut pvd[446..574], "KANSO-TRY");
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

    let mut file_su = Vec::new();
    file_su.extend_from_slice(&rr_px(0o100444, 1, 0, 0));
    file_su.extend_from_slice(&rr_nm(file_name));
    let file_rec = build_dir_record(file_lba, payload.len() as u32, 0x00, iso9660_name, &file_su);

    let root_off = (root_dir_lba as usize) * SECTOR_SIZE;
    let mut cur = root_off;
    iso[cur..cur + dot_rec.len()].copy_from_slice(&dot_rec);
    cur += dot_rec.len();
    iso[cur..cur + dotdot_rec.len()].copy_from_slice(&dotdot_rec);
    cur += dotdot_rec.len();
    iso[cur..cur + file_rec.len()].copy_from_slice(&file_rec);

    // Sector 21..: file payload
    let data_off = (file_lba as usize) * SECTOR_SIZE;
    iso[data_off..data_off + payload.len()].copy_from_slice(payload);

    iso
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
}
