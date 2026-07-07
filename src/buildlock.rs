// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

// ── Build lock structures ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockMeta {
    pub builder_version: String,
    pub generated_at: String,
    pub config_hash: String,
    pub board: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlpineLock {
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apkindex_main_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apkindex_community_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apkindex_retrieved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KernelLock {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub armbian_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UbootLock {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// U-Boot source repository (mode=build) — e.g. https://github.com/u-boot/u-boot.git
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Tag / branch passed to git (e.g. v2024.10)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Resolved commit SHA after clone — pins the exact tree so two builds
    /// against the same moving branch produce identical bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// rkbin source (when present) for Rockchip BL31 + DDR blobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rkbin_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rkbin_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rkbin_commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PackagesLock {
    /// package_name → installed version
    pub installed: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImageLock {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildLock {
    pub meta: LockMeta,
    #[serde(default)]
    pub alpine: AlpineLock,
    #[serde(default)]
    pub kernel: KernelLock,
    #[serde(default)]
    pub uboot: UbootLock,
    #[serde(default)]
    pub packages: PackagesLock,
    #[serde(default)]
    pub image: ImageLock,
}

impl BuildLock {
    pub fn new(board: &str, variant: Option<&str>, config_hash: &str) -> Self {
        BuildLock {
            meta: LockMeta {
                builder_version: env!("CARGO_PKG_VERSION").to_string(),
                generated_at: crate::state::now_iso(),
                config_hash: config_hash.to_string(),
                board: board.to_string(),
                variant: variant.map(str::to_string),
            },
            alpine: AlpineLock::default(),
            kernel: KernelLock::default(),
            uboot: UbootLock::default(),
            packages: PackagesLock::default(),
            image: ImageLock::default(),
        }
    }

    pub fn load(project_dir: &Path) -> Result<Self> {
        let path = lock_path(project_dir);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read build.lock: {}", path.display()))?;
        toml::from_str(&content)
            .with_context(|| format!("Cannot parse build.lock: {}", path.display()))
    }

    pub fn save(&self, project_dir: &Path) -> Result<()> {
        let path = lock_path(project_dir);
        let tmp = project_dir.join("build.lock.tmp");
        let content = toml::to_string_pretty(self).context("Failed to serialize build.lock")?;
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("Cannot create build.lock.tmp: {}", tmp.display()))?;
            f.write_all(content.as_bytes())?;
            f.flush()?;
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("Cannot write build.lock: {}", path.display()))
    }

    /// Verify the lock is compatible with current config.
    /// Returns list of discrepancies (empty = compatible).
    pub fn check_compatibility(&self, board: &str, variant: Option<&str>) -> Vec<String> {
        let mut issues = vec![];
        if self.meta.board != board {
            issues.push(format!(
                "board mismatch: lock='{}' config='{}'", self.meta.board, board
            ));
        }
        if self.meta.variant.as_deref() != variant {
            issues.push(format!(
                "variant mismatch: lock={:?} config={:?}", self.meta.variant, variant
            ));
        }
        issues
    }
}

fn lock_path(project_dir: &Path) -> PathBuf { project_dir.join("build.lock") }

pub fn lock_exists(project_dir: &Path) -> bool { lock_path(project_dir).exists() }

// ── Kernel config hash ────────────────────────────────────────────────────────

/// Normalize and hash a kernel .config for reproducibility tracking.
/// Filters to CONFIG_ lines only, sorts, then SHA-256s.
pub fn hash_kernel_config(config_content: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut lines: Vec<&str> = config_content
        .lines()
        .filter(|l| l.starts_with("CONFIG_"))
        .collect();
    lines.sort_unstable();
    let normalized = lines.join("\n");
    format!("sha256:{}", hex::encode(Sha256::digest(normalized.as_bytes())))
}

// ── APK installed packages parser ─────────────────────────────────────────────

/// Parse `/lib/apk/db/installed` format (key: value blocks separated by blank lines).
/// Returns a map of package_name → version.
pub fn parse_apk_installed(content: &str) -> HashMap<String, String> {
    let mut packages = HashMap::new();
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    for line in content.lines() {
        if line.is_empty() {
            if let (Some(name), Some(ver)) = (current_name.take(), current_version.take()) {
                packages.insert(name, ver);
            }
        } else if let Some(rest) = line.strip_prefix("P:") {
            current_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("V:") {
            current_version = Some(rest.trim().to_string());
        }
    }
    // Handle last block without trailing blank line
    if let (Some(name), Some(ver)) = (current_name, current_version) {
        packages.insert(name, ver);
    }
    packages
}

/// Read installed packages from a rootfs.
pub fn read_installed_packages(rootfs: &Path) -> Result<HashMap<String, String>> {
    let db = rootfs.join("lib/apk/db/installed");
    if !db.exists() {
        return Ok(HashMap::new());
    }
    let content = std::fs::read_to_string(&db)
        .with_context(|| format!("Cannot read APK database: {}", db.display()))?;
    Ok(parse_apk_installed(&content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_kernel_config_stable() {
        let cfg = "CONFIG_ARM64=y\nCONFIG_SMP=y\n# comment\n\nCONFIG_ARM64=y\n";
        let h1 = hash_kernel_config(cfg);
        let h2 = hash_kernel_config(cfg);
        assert_eq!(h1, h2);
        assert!(h1.starts_with("sha256:"));
    }

    #[test]
    fn hash_kernel_config_ignores_comments_and_blanks() {
        let a = "CONFIG_FOO=y\n# comment\n\nCONFIG_BAR=m\n";
        let b = "CONFIG_BAR=m\nCONFIG_FOO=y\n";
        assert_eq!(hash_kernel_config(a), hash_kernel_config(b));
    }

    #[test]
    fn parse_apk_installed_basic() {
        let db = "P:busybox\nV:1.37.0-r0\n\nP:alpine-base\nV:3.22.0-r0\n\n";
        let pkgs = parse_apk_installed(db);
        assert_eq!(pkgs.get("busybox").map(|s| s.as_str()), Some("1.37.0-r0"));
        assert_eq!(pkgs.get("alpine-base").map(|s| s.as_str()), Some("3.22.0-r0"));
    }

    #[test]
    fn parse_apk_installed_no_trailing_blank() {
        let db = "P:foo\nV:1.0.0-r0";
        let pkgs = parse_apk_installed(db);
        assert_eq!(pkgs.get("foo").map(|s| s.as_str()), Some("1.0.0-r0"));
    }

    #[test]
    fn parse_apk_installed_ignores_other_fields() {
        let db = "P:pkg\nA:x86_64\nV:2.0-r1\nS:12345\n\n";
        let pkgs = parse_apk_installed(db);
        assert_eq!(pkgs.get("pkg").map(|s| s.as_str()), Some("2.0-r1"));
        assert_eq!(pkgs.len(), 1);
    }

    #[test]
    fn buildlock_check_compatibility_same() {
        let lock = BuildLock::new("myboard", Some("plus"), "sha256:abc");
        let issues = lock.check_compatibility("myboard", Some("plus"));
        assert!(issues.is_empty());
    }

    #[test]
    fn buildlock_check_compatibility_board_mismatch() {
        let lock = BuildLock::new("myboard", None, "sha256:abc");
        let issues = lock.check_compatibility("otherboard", None);
        assert!(!issues.is_empty());
        assert!(issues[0].contains("board mismatch"));
    }

    #[test]
    fn buildlock_check_variant_mismatch() {
        let lock = BuildLock::new("board", Some("plus"), "sha256:abc");
        let issues = lock.check_compatibility("board", Some("lite"));
        assert!(issues.iter().any(|i| i.contains("variant mismatch")));
    }
}

// ── Validation for --locked mode ──────────────────────────────────────────────

pub fn validate_locked_mode(lock: &BuildLock, board: &str, variant: Option<&str>) -> Result<()> {
    let issues = lock.check_compatibility(board, variant);
    if !issues.is_empty() {
        bail!(
            "--locked mode: build.lock is incompatible with current config.toml:\n{}\n\n\
             Options:\n  1. Revert config.toml changes.\n  2. Run without --locked to update the lock.\n  \
             3. Delete build.lock to start fresh.",
            issues.iter().map(|i| format!("  - {}", i)).collect::<Vec<_>>().join("\n")
        );
    }
    Ok(())
}