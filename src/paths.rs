use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const SANDBOX_IMAGE: &str = "ghcr.io/zennbuilds/kanso-lab/sandbox:latest";
pub const SANDBOX_IMAGE_SCHEMA: &str = "2";
pub const SANDBOX_PREFIX: &str = "kanso-lab-sandbox-";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LabConfig {
    pub sandbox_enabled: bool,
    pub vm_enabled: bool,
    pub installed_version: String,
    #[serde(default)]
    pub skill_dir: Option<PathBuf>,
}

impl Default for LabConfig {
    fn default() -> Self {
        Self {
            sandbox_enabled: true,
            vm_enabled: false,
            installed_version: env!("CARGO_PKG_VERSION").to_string(),
            skill_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmLease {
    pub name: String,
    pub pid: u32,
    pub ssh_port: u16,
    pub vnc_port: u16,
    pub ssh_user: String,
    pub ram_mb: u32,
    pub cpus: u32,
    pub qmp_port: u16,
    #[serde(default)]
    pub qga_port: u16,
    #[serde(default)]
    pub resolution: Option<String>,
    pub overlay_disk: PathBuf,
    pub ovmf_vars: PathBuf,
    pub iso_path: Option<PathBuf>,
    #[serde(default)]
    pub live_mode: bool,
    #[serde(default)]
    pub repo_path: Option<PathBuf>,
    #[serde(default)]
    pub ttl_mins: Option<u64>,
    pub created_unix: u64,
    #[serde(default)]
    pub last_used_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenMeta {
    pub iso_name: String,
    pub disk_gb: u32,
    pub created_unix: u64,
    pub qga_ready: bool,
    pub autologin_ready: bool,
    pub unattended: bool,
}

#[derive(Debug, Clone)]
pub struct LabPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub skill_dir: PathBuf,
}

pub fn default_bin_dir(home: &Path, app_name: &str) -> PathBuf {
    if cfg!(windows) {
        dirs::data_local_dir()
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join(app_name)
            .join("bin")
    } else {
        home.join(".local").join("bin")
    }
}

impl LabPaths {
    pub fn resolve() -> Result<Self> {
        let home = dirs::home_dir().context("could not determine user home directory")?;
        let config_base = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
        let cache_base = dirs::cache_dir().unwrap_or_else(|| home.join(".cache"));
        let bin_dir = default_bin_dir(&home, "kanso-lab");

        Ok(Self {
            config_dir: config_base.join("kanso-lab"),
            cache_dir: cache_base.join("kanso-lab"),
            bin_dir,
            skill_dir: home.join(".agents").join("skills").join("kanso-lab"),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    pub fn captures_dir(&self) -> PathBuf {
        self.cache_dir.join("captures")
    }

    pub fn docker_context_dir(&self) -> PathBuf {
        self.cache_dir.join("docker-context")
    }

    pub fn vm_dir(&self) -> PathBuf {
        self.cache_dir.join("vm")
    }

    pub fn vm_golden_dir(&self) -> PathBuf {
        self.vm_dir().join("golden")
    }

    pub fn vm_golden_disk(&self) -> PathBuf {
        self.vm_golden_dir().join("base.qcow2")
    }

    pub fn vm_golden_ovmf_vars(&self) -> PathBuf {
        self.vm_golden_dir().join("OVMF_VARS.fd")
    }

    pub fn vm_golden_meta(&self) -> PathBuf {
        self.vm_golden_dir().join("meta.json")
    }

    pub fn vm_golden_install_log(&self) -> PathBuf {
        self.vm_golden_dir().join("install.log")
    }

    pub fn vm_iso_dir(&self) -> PathBuf {
        self.vm_dir().join("iso")
    }

    pub fn vm_leases_dir(&self) -> PathBuf {
        self.vm_dir().join("leases")
    }

    pub fn vm_instances_dir(&self) -> PathBuf {
        self.vm_dir().join("instances")
    }

    pub fn vm_ssh_key(&self) -> PathBuf {
        self.vm_dir().join("id_ed25519")
    }

    pub fn load_config(&self) -> Result<Option<LabConfig>> {
        let path = self.config_file();
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: LabConfig = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        Ok(Some(cfg))
    }

    pub fn save_config(&self, cfg: &LabConfig) -> Result<()> {
        fs::create_dir_all(&self.config_dir)?;
        let raw = serde_json::to_string_pretty(cfg)? + "\n";
        fs::write(self.config_file(), raw)?;
        Ok(())
    }
}

/// Validate sandbox/VM instance names so they are safe for Docker names and filenames.
pub fn validate_name(name: &str) -> Result<String> {
    if name.is_empty() || name.len() > 48 {
        bail!("name must be 1..=48 characters (got {:?})", name);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!(
            "invalid name {:?}: only ASCII letters, digits, '-', and '_' are allowed",
            name
        );
    }
    if !name.chars().next().unwrap().is_ascii_alphanumeric() {
        bail!("name {:?} must start with a letter or digit", name);
    }
    Ok(name.to_string())
}

pub fn container_name(name: &str) -> Result<String> {
    let clean = validate_name(name)?;
    Ok(format!("{SANDBOX_PREFIX}{clean}"))
}

pub fn validate_resolution(res: &str) -> Result<(u32, u32)> {
    let Some((w_str, h_str)) = res.split_once('x') else {
        bail!(
            "invalid resolution {:?}: expected WIDTHxHEIGHT (e.g. 1280x800)",
            res
        );
    };
    let w: u32 = w_str
        .parse()
        .with_context(|| format!("invalid width in resolution {:?}", res))?;
    let h: u32 = h_str
        .parse()
        .with_context(|| format!("invalid height in resolution {:?}", res))?;
    if !(320..=7680).contains(&w) || !(240..=4320).contains(&h) {
        bail!(
            "resolution {}x{} out of supported range (320x240 .. 7680x4320)",
            w,
            h
        );
    }
    Ok((w, h))
}

pub fn default_capture_path(paths: &LabPaths, prefix: &str, name: &str) -> Result<PathBuf> {
    fs::create_dir_all(paths.captures_dir())?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(paths
        .captures_dir()
        .join(format!("{prefix}-{name}-{ts}.png")))
}

pub fn resolve_repo_root(repo: Option<&Path>) -> Result<PathBuf> {
    let candidate = match repo {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir().context("could not determine current directory")?,
    };
    let abs = fs::canonicalize(&candidate)
        .with_context(|| format!("repository path does not exist: {}", candidate.display()))?;
    if !abs.join("scripts").is_dir() || !abs.join("themes").is_dir() {
        bail!(
            "{} does not look like a kanso-os repository (expected scripts/ and themes/ directories)",
            abs.display()
        );
    }
    Ok(abs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names_strictly() {
        assert_eq!(validate_name("feature-1_a").unwrap(), "feature-1_a");
        assert!(validate_name("").is_err());
        assert!(validate_name("../escape").is_err());
        assert!(validate_name("-leading-dash").is_err());
        assert!(validate_name("has space").is_err());
    }

    #[test]
    fn validates_resolutions() {
        assert_eq!(validate_resolution("1280x800").unwrap(), (1280, 800));
        assert_eq!(validate_resolution("1920x1080").unwrap(), (1920, 1080));
        assert!(validate_resolution("1280").is_err());
        assert!(validate_resolution("100x100").is_err());
        assert!(validate_resolution("99999x1080").is_err());
    }

    #[test]
    fn builds_container_name() {
        assert_eq!(
            container_name("agent-1").unwrap(),
            "kanso-lab-sandbox-agent-1"
        );
    }

    #[test]
    fn config_roundtrip_and_repo_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = LabPaths {
            config_dir: tmp.path().join("cfg"),
            cache_dir: tmp.path().join("cache"),
            bin_dir: tmp.path().join("bin"),
            skill_dir: tmp.path().join("skill"),
        };
        assert!(paths.load_config().unwrap().is_none());
        let cfg = LabConfig {
            sandbox_enabled: true,
            vm_enabled: true,
            installed_version: "0.1.0".into(),
            skill_dir: Some(paths.skill_dir.clone()),
        };
        paths.save_config(&cfg).unwrap();
        let loaded = paths.load_config().unwrap().unwrap();
        assert!(loaded.sandbox_enabled);
        assert!(loaded.vm_enabled);

        assert!(resolve_repo_root(Some(tmp.path())).is_err());
        fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        fs::create_dir_all(tmp.path().join("themes")).unwrap();
        assert!(resolve_repo_root(Some(tmp.path())).is_ok());
    }

    #[test]
    fn vm_lease_serializes_qmp_port() {
        let lease = VmLease {
            name: "win-test".into(),
            pid: 4242,
            ssh_port: 2222,
            vnc_port: 5901,
            ssh_user: "kanso".into(),
            ram_mb: 4096,
            cpus: 2,
            qmp_port: 4444,
            qga_port: 4445,
            resolution: Some("1280x800".into()),
            overlay_disk: PathBuf::from("overlay.qcow2"),
            ovmf_vars: PathBuf::from("OVMF_VARS.fd"),
            iso_path: None,
            live_mode: false,
            repo_path: None,
            ttl_mins: Some(120),
            created_unix: 1_700_000_000,
            last_used_unix: 1_700_000_000,
        };
        let json = serde_json::to_string(&lease).unwrap();
        assert!(json.contains("\"qmp_port\":4444"));
        assert!(!json.contains("qmp_socket"));

        let decoded: VmLease = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.qmp_port, 4444);
        assert_eq!(decoded.name, "win-test");
        assert_eq!(decoded.ssh_port, 2222);
    }
}
