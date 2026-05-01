use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

// ── Top-level config ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct Config {
    pub image: ImageConfig,
    /// Legacy single-user format (`[user]`). Prefer `[[users]]` instead.
    #[serde(default)]
    pub user: Option<UserConfig>,
    /// Preferred multi-user format (`[[users]]`).
    #[serde(default)]
    pub users: Vec<UserConfig>,
    #[serde(default)]
    pub sudo: SudoConfig,
    pub packages: PackagesConfig,
    pub boot_firmware: Option<BootFirmwareConfig>,
    pub services: Option<ServicesConfig>,
    pub network: Option<NetworkConfig>,
    pub publish: Option<PublishConfig>,
    /// SPEC-compatible kernel override (optional, takes precedence over board.toml)
    pub kernel: Option<KernelOverride>,
    /// SPEC-compatible uboot override (optional, takes precedence over board.toml)
    pub uboot: Option<UbootOverride>,
}

// ── [image] ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ImageConfig {
    pub board: String,
    pub alpine_version: String,
    pub output: Option<String>,
    pub image_size_mib: u32,
    #[serde(default = "default_rootfs_type")]
    pub rootfs_type: String,
    pub hostname: String,
    pub timezone: String,
    #[serde(default = "default_locale")]
    pub locale: String,
}

fn default_rootfs_type() -> String { "ext4".into() }
fn default_locale() -> String { "C.UTF-8".into() }

impl ImageConfig {
    pub fn output_filename(&self) -> String {
        let date = today();
        match &self.output {
            Some(t) => t
                .replace("{board}", &self.board)
                .replace("{version}", &self.alpine_version)
                .replace("{date}", &date),
            None => format!("alpine-{}-{}.img", self.board, self.alpine_version),
        }
    }
}

fn today() -> String {
    chrono::Local::now().format("%Y%m%d").to_string()
}

// ── [user] ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct UserConfig {
    pub name: String,
    pub password_hash: Option<String>,
    pub password_plain: Option<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub ssh_keys: Vec<String>,
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default)]
    pub primary: Option<bool>,
}

fn default_shell() -> String { "/bin/ash".into() }

impl Config {
    /// Canonical user: first primary from `[[users]]`, else first `[[users]]` entry, else `[user]` legacy.
    pub fn effective_user(&self) -> Option<&UserConfig> {
        self.users.iter().find(|u| u.primary.unwrap_or(false))
            .or_else(|| self.users.first())
            .or_else(|| self.user.as_ref())
    }
}

// ── [sudo] ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct SudoConfig {
    #[serde(default = "bool_true")]
    pub use_doas: bool,
    #[serde(default = "bool_true")]
    pub require_password: bool,
    #[serde(default)]
    pub extra_rules: Vec<String>,
}

fn bool_true() -> bool { true }

// ── [packages] ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct PackagesConfig {
    #[serde(default)]
    pub base: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub system: Vec<String>,
    #[serde(default)]
    pub extra: Vec<String>,
    /// SPEC-compatible flat list
    #[serde(default)]
    pub install: Vec<String>,
    /// [packages.repositories] sub-table: name = "url"
    pub repositories: Option<HashMap<String, String>>,
}

impl PackagesConfig {
    /// All packages merged and deduped.
    pub fn all_packages(&self) -> Vec<String> {
        let mut pkgs: Vec<String> = Vec::new();
        pkgs.extend(self.base.clone());
        pkgs.extend(self.network.clone());
        pkgs.extend(self.system.clone());
        pkgs.extend(self.extra.clone());
        pkgs.extend(self.install.clone());
        pkgs.sort_unstable();
        pkgs.dedup();
        pkgs
    }

    /// Repository URLs from [packages.repositories].
    pub fn repository_urls(&self) -> Vec<String> {
        self.repositories
            .as_ref()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

// ── [boot_firmware] ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct BootFirmwareConfig {
    pub base_url: Option<String>,
}

// ── [services] ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ServicesConfig {
    #[serde(default)]
    pub enable: Vec<String>,
}

// ── [network] ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct NetworkConfig {
    pub interfaces: Option<HashMap<String, toml::Value>>,
    pub dns: Option<DnsConfig>,
}

#[derive(Debug, Deserialize)]
pub struct DnsConfig {
    #[serde(default)]
    pub nameservers: Vec<String>,
}

// ── [publish] ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct PublishConfig {
    pub method: String,
    pub github: Option<GithubPublishConfig>,
    pub rsync: Option<RsyncPublishConfig>,
    pub s3: Option<S3PublishConfig>,
    pub local: Option<LocalPublishConfig>,
}

#[derive(Debug, Deserialize)]
pub struct GithubPublishConfig {
    pub repo: String,
    pub token_env: String,
    pub tag_pattern: String,
}

#[derive(Debug, Deserialize)]
pub struct RsyncPublishConfig {
    pub dest: String,
}

#[derive(Debug, Deserialize)]
pub struct S3PublishConfig {
    pub bucket: String,
    pub prefix: Option<String>,
    pub region: String,
}

#[derive(Debug, Deserialize)]
pub struct LocalPublishConfig {
    pub path: String,
}

// ── SPEC-compatible [kernel] override ─────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct KernelOverride {
    pub mode: String,
    pub build: Option<KernelBuildOverride>,
    pub apk: Option<KernelApkOverride>,
    pub firmware: Option<KernelFirmwareOverride>,
}

#[derive(Debug, Deserialize)]
pub struct KernelBuildOverride {
    pub source: String,
    pub branch: String,
    pub defconfig: String,
    #[serde(default)]
    pub config_fragments: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct KernelApkOverride {
    pub package: String,
    pub repository: String,
}

#[derive(Debug, Deserialize)]
pub struct KernelFirmwareOverride {
    pub url: Option<String>,
    pub path: Option<String>,
}

// ── SPEC-compatible [uboot] override ─────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct UbootOverride {
    pub mode: String,
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub build: Option<UbootBuildOverride>,
}

#[derive(Debug, Deserialize)]
pub struct UbootBuildOverride {
    pub source: String,
    pub tag: String,
    pub defconfig: String,
    pub rkbin_source: Option<String>,
}

// ── Load + validate ───────────────────────────────────────────────────────────

pub fn load_config(path: &Path) -> Result<Config> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    toml::from_str(&content)
        .with_context(|| format!("Failed to parse config file: {}", path.display()))
}

pub fn validate_config(config: &Config) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();

    if config.image.board.is_empty() {
        errors.push("image.board is required".into());
    }
    if config.image.alpine_version.is_empty() {
        errors.push("image.alpine_version is required".into());
    }
    if config.image.image_size_mib < 512 {
        errors.push("image.image_size_mib must be >= 512".into());
    }
    if config.image.hostname.is_empty() {
        errors.push("image.hostname is required".into());
    }
    if config.image.timezone.is_empty() {
        errors.push("image.timezone is required".into());
    }
    match config.effective_user() {
        None => errors.push("At least one user must be configured via [[users]] or [user]".into()),
        Some(u) => {
            if u.name.is_empty() {
                errors.push("user.name is required".into());
            }
            if u.password_hash.is_none() && u.password_plain.is_none() {
                errors.push("user.password_hash or user.password_plain is required".into());
            }
        }
    }
    match config.image.rootfs_type.as_str() {
        "ext4" | "f2fs" | "btrfs" => {}
        other => errors.push(format!("image.rootfs_type '{}' must be ext4, f2fs, or btrfs", other)),
    }

    if let Some(ref ko) = config.kernel {
        match ko.mode.as_str() {
            "build" if ko.build.is_none() => {
                errors.push("kernel.mode=build requires [kernel.build] section".into())
            }
            "apk" if ko.apk.is_none() => {
                errors.push("kernel.mode=apk requires [kernel.apk] section".into())
            }
            "firmware" if ko.firmware.is_none() => {
                errors.push("kernel.mode=firmware requires [kernel.firmware] section".into())
            }
            "build" | "apk" | "firmware" => {}
            other => errors.push(format!("kernel.mode '{}' must be build, apk, or firmware", other)),
        }
    }

    if let Some(ref uo) = config.uboot {
        match uo.mode.as_str() {
            "prebuilt" if uo.url.is_none() => {
                errors.push("uboot.mode=prebuilt requires uboot.url".into())
            }
            "build" if uo.build.is_none() => {
                errors.push("uboot.mode=build requires [uboot.build] section".into())
            }
            "build" | "prebuilt" => {}
            other => errors.push(format!("uboot.mode '{}' must be build or prebuilt", other)),
        }
    }

    if !errors.is_empty() {
        bail!(
            "Configuration validation failed:\n{}",
            errors.iter().map(|e| format!("  - {}", e)).collect::<Vec<_>>().join("\n")
        );
    }
    Ok(())
}
