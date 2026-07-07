// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::warn;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

// ── kernel-info.json structures ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelInfoFile {
    pub schema_version: u32,
    pub metadata: KernelInfoMeta,
    pub kernel_families: HashMap<String, KernelFamily>,
    #[serde(default)]
    pub boards_to_families: HashMap<String, BoardFamilyMap>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelInfoMeta {
    pub first_retrieved: String,
    pub last_retrieved: String,
    #[serde(default)]
    pub armbian_build_commit: String,
    #[serde(default)]
    pub sources_checked: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelFamily {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub source_url: String,
    pub branch: String,
    pub head_commit: String,
    pub kernel_version: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub patches_dir: String,
    pub first_seen: String,
    pub last_seen: String,
    #[serde(default)]
    pub last_upstream_update: String,
    #[serde(default)]
    pub supported_socs: Vec<String>,
    #[serde(default)]
    pub compatible_boards: Vec<String>,
    #[serde(default = "default_active")]
    pub status: String,
}

fn default_active() -> String { "active".to_string() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardFamilyMap {
    pub armbian_board_name: String,
    pub family: String,
    #[serde(default)]
    pub csc_level: String,
    pub last_verified: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub retrieved_at: String,
    #[serde(default)]
    pub changes: HashMap<String, FamilyChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FamilyChange {
    #[serde(rename = "type")]
    pub change_type: String,
    #[serde(default)]
    pub old_commit: String,
    #[serde(default)]
    pub new_commit: String,
    #[serde(default)]
    pub old_version: String,
    #[serde(default)]
    pub new_version: String,
}

// ── Load / save ───────────────────────────────────────────────────────────────

pub fn load_kernel_info(path: &Path) -> Result<KernelInfoFile> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read kernel-info.json: {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("Cannot parse kernel-info.json: {}", path.display()))
}

pub fn save_kernel_info(info: &KernelInfoFile, path: &Path) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(info)
        .context("Cannot serialize kernel-info.json")?;
    std::fs::write(&tmp, content)
        .with_context(|| format!("Cannot write kernel-info.json.tmp: {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("Cannot rename to kernel-info.json: {}", path.display()))
}

// ── Family resolution from config ─────────────────────────────────────────────

pub struct ResolvedKernelFamily<'a> {
    pub family: &'a KernelFamily,
    pub source_url: &'a str,
    pub branch: &'a str,
    pub commit: &'a str,
}

pub fn resolve_kernel_family<'a>(
    info: &'a KernelInfoFile,
    family_name: &str,
    board_soc: &str,
) -> Result<ResolvedKernelFamily<'a>> {
    let family = info.kernel_families.get(family_name)
        .with_context(|| {
            let available: Vec<&str> = info.kernel_families.keys().map(|k| k.as_str()).collect();
            format!(
                "Kernel family '{}' not found in kernel-info.json. \
                 Available families: {}\n\
                 Run `alpine-sbc-builder retrieve-kernel-information` to update.",
                family_name, available.join(", ")
            )
        })?;

    if family.status == "deprecated" {
        warn!(
            "Kernel family '{}' is deprecated. Consider switching to an active family.",
            family_name
        );
    }

    if !family.supported_socs.is_empty() && !family.supported_socs.iter().any(|s| s == board_soc) {
        bail!(
            "Kernel family '{}' does not support SoC '{}'. \
             Supported SoCs: {}. Compatible boards: {}",
            family_name, board_soc,
            family.supported_socs.join(", "),
            family.compatible_boards.join(", ")
        );
    }

    Ok(ResolvedKernelFamily {
        family,
        source_url: &family.source_url,
        branch: &family.branch,
        commit: &family.head_commit,
    })
}

/// Warn if kernel-info.json is stale (older than threshold_days).
pub fn warn_if_stale(info: &KernelInfoFile, threshold_days: u64) {
    use chrono::{DateTime, Utc};
    if let Ok(last) = info.metadata.last_retrieved.parse::<DateTime<Utc>>() {
        let age = Utc::now().signed_duration_since(last);
        if age.num_days() > threshold_days as i64 {
            warn!(
                "kernel-info.json was last updated {} day(s) ago. \
                 Run `alpine-sbc-builder retrieve-kernel-information` to refresh.",
                age.num_days()
            );
        }
    }
}

// ── Armbian conf parser ───────────────────────────────────────────────────────

/// Parse a shell-style `VAR=value` file (Armbian .conf format).
/// Handles: VAR=value, VAR="value", VAR='value', comments, blank lines.
pub fn parse_armbian_conf(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() { continue; }
        if let Some(eq) = line.find('=') {
            let key = line[..eq].trim().to_string();
            let raw_val = line[eq+1..].trim();
            let val = raw_val
                .strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                .or_else(|| raw_val.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(raw_val)
                .to_string();
            map.insert(key, val);
        }
    }
    map
}

/// Parse kernel version from `Makefile` content (first 2KB sufficient).
pub fn parse_kernel_version(makefile: &str) -> Option<String> {
    let mut version = None;
    let mut patchlevel = None;
    let mut sublevel = None;
    let mut extraversion = String::new();

    for line in makefile.lines().take(20) {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("VERSION =").map(str::trim) {
            version = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("PATCHLEVEL =").map(str::trim) {
            patchlevel = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("SUBLEVEL =").map(str::trim) {
            sublevel = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("EXTRAVERSION =").map(str::trim) {
            extraversion = v.to_string();
        }
    }

    let v = version?;
    let p = patchlevel?;
    let s = sublevel?;
    Some(format!("{}.{}.{}{}", v, p, s, extraversion))
}

/// Fetch HEAD commit for a git branch using `git ls-remote`.
pub fn fetch_head_commit(source_url: &str, branch: &str) -> Result<String> {
    let refspec = format!("refs/heads/{}", branch);
    let out = std::process::Command::new("git")
        .args(["ls-remote", source_url, &refspec])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("git ls-remote failed")?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(2, '\t').collect();
        if parts.len() == 2 && parts[1].trim() == refspec {
            return Ok(parts[0].trim().to_string());
        }
    }
    bail!("Could not find branch '{}' in remote '{}'", branch, source_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_armbian_conf_basic() {
        let content = "KERNELSOURCE=\"https://github.com/armbian/linux-rockchip.git\"\nKERNELBRANCH='branch:rk-6.1-rkr4'\n# comment\nARCH=arm64\n";
        let map = parse_armbian_conf(content);
        assert_eq!(map.get("KERNELSOURCE").map(|s| s.as_str()),
            Some("https://github.com/armbian/linux-rockchip.git"));
        assert_eq!(map.get("KERNELBRANCH").map(|s| s.as_str()),
            Some("branch:rk-6.1-rkr4"));
        assert_eq!(map.get("ARCH").map(|s| s.as_str()), Some("arm64"));
    }

    #[test]
    fn parse_kernel_version_from_makefile() {
        let mf = "VERSION = 6\nPATCHLEVEL = 1\nSUBLEVEL = 75\nEXTRAVERSION = \nNAME = Hurr durr I'ma ninja\n";
        assert_eq!(parse_kernel_version(mf), Some("6.1.75".to_string()));
    }

    #[test]
    fn parse_kernel_version_with_extra() {
        let mf = "VERSION = 6\nPATCHLEVEL = 12\nSUBLEVEL = 3\nEXTRAVERSION = -rc2\n";
        assert_eq!(parse_kernel_version(mf), Some("6.12.3-rc2".to_string()));
    }

    #[test]
    fn parse_kernel_version_missing_returns_none() {
        let mf = "# Linux kernel Makefile\nobj-y += init/\n";
        assert_eq!(parse_kernel_version(mf), None);
    }
}