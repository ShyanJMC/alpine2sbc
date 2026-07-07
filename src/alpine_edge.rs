// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::path::Path;

// ── Alpine version helpers ────────────────────────────────────────────────────

pub fn validate_alpine_version(version: &str) -> Result<()> {
    if version == "edge" { return Ok(()); }
    // Must match \d+\.\d+ (no 'v' prefix)
    let parts: Vec<&str> = version.splitn(2, '.').collect();
    if parts.len() == 2
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && parts[1].chars().all(|c| c.is_ascii_digit())
    {
        return Ok(());
    }
    bail!(
        "Invalid alpine_version '{}'. Must be 'edge' or a version like '3.21'.",
        version
    )
}

pub fn is_edge(version: &str) -> bool { version == "edge" }

/// Emit informational warning for edge usage.
pub fn warn_if_edge(version: &str) {
    if is_edge(version) {
        warn!(
            "Using Alpine edge. Builds may have limited long-term reproducibility. \
             Use `--update-lock` and commit build.lock to pin the APKINDEX snapshot."
        );
    }
}

// ── latest-releases.yaml parser ───────────────────────────────────────────────

const RELEASES_URL_EDGE: &str =
    "https://dl-cdn.alpinelinux.org/alpine/edge/releases/aarch64/latest-releases.yaml";

fn releases_url_stable(version: &str) -> String {
    format!(
        "https://dl-cdn.alpinelinux.org/alpine/v{}/releases/aarch64/latest-releases.yaml",
        version
    )
}

pub struct AlpineRelease {
    pub filename: String,
    pub sha256: String,
    pub url: String,
}

/// Find the minirootfs entry in latest-releases.yaml content.
pub fn parse_latest_releases(yaml: &str, alpine_version: &str) -> Option<AlpineRelease> {
    // The YAML is a list of release objects. We scan for flavor = "minirootfs".
    // Parse manually since we don't want a YAML dep.
    let mut in_minirootfs = false;
    let mut filename = String::new();
    let mut sha256 = String::new();

    for line in yaml.lines() {
        let line = line.trim();
        if line.starts_with("- flavor:") || (line.starts_with("flavor:") && line.contains("minirootfs")) {
            in_minirootfs = line.contains("minirootfs");
        } else if line.starts_with("flavor:") {
            in_minirootfs = line.contains("minirootfs");
        }
        if in_minirootfs {
            if let Some(v) = line.strip_prefix("file:").map(str::trim) {
                filename = v.trim_matches('"').to_string();
            }
            if let Some(v) = line.strip_prefix("sha256:").map(str::trim) {
                sha256 = v.trim_matches('"').to_string();
            }
        }
        if in_minirootfs && !filename.is_empty() && !sha256.is_empty() {
            break;
        }
    }

    if filename.is_empty() { return None; }

    let base = if alpine_version == "edge" {
        "https://dl-cdn.alpinelinux.org/alpine/edge/releases/aarch64".to_string()
    } else {
        format!("https://dl-cdn.alpinelinux.org/alpine/v{}/releases/aarch64", alpine_version)
    };

    Some(AlpineRelease {
        url: format!("{}/{}", base, filename),
        filename,
        sha256,
    })
}

/// Download and parse latest-releases.yaml to find the current minirootfs.
pub fn fetch_latest_minirootfs(alpine_version: &str) -> Result<AlpineRelease> {
    let url = if alpine_version == "edge" {
        RELEASES_URL_EDGE.to_string()
    } else {
        releases_url_stable(alpine_version)
    };

    info!("Fetching Alpine release info: {}", url);
    let out = std::process::Command::new("curl")
        .args(["--silent", "--fail", "--location", "--max-time", "30", &url])
        .output()
        .context("curl not found")?;

    if !out.status.success() {
        bail!("Cannot fetch Alpine releases from: {}", url);
    }

    let yaml = String::from_utf8_lossy(&out.stdout);
    parse_latest_releases(&yaml, alpine_version)
        .with_context(|| format!("Cannot find minirootfs entry in Alpine releases for version '{}'", alpine_version))
}

// ── APKINDEX snapshot ─────────────────────────────────────────────────────────

pub struct ApkindexSnapshot {
    pub main_sha256: String,
    pub community_sha256: String,
    pub retrieved_at: String,
}

fn apkindex_url(alpine_version: &str, repo: &str) -> String {
    if alpine_version == "edge" {
        format!(
            "https://dl-cdn.alpinelinux.org/alpine/edge/{}/aarch64/APKINDEX.tar.gz",
            repo
        )
    } else {
        format!(
            "https://dl-cdn.alpinelinux.org/alpine/v{}/{}/aarch64/APKINDEX.tar.gz",
            alpine_version, repo
        )
    }
}

/// Download APKINDEX for main and community, compute SHA-256, cache to chroot.
pub fn fetch_and_pin_apkindex(
    alpine_version: &str,
    chroot_dir: &Path,
) -> Result<ApkindexSnapshot> {
    let cache_dir = chroot_dir.join("var/cache/apk");
    std::fs::create_dir_all(&cache_dir)
        .context("Cannot create APK cache dir")?;

    let mut main_sha256 = String::new();
    let mut community_sha256 = String::new();

    for (repo, sha_out) in [("main", &mut main_sha256), ("community", &mut community_sha256)] {
        let url = apkindex_url(alpine_version, repo);
        let dest = cache_dir.join(format!("APKINDEX-{}.tar.gz", repo));

        let status = std::process::Command::new("curl")
            .args(["--silent", "--fail", "--location", "--max-time", "60",
                   "--output", dest.to_str().unwrap_or(""), &url])
            .status()
            .context("curl not found")?;

        if !status.success() {
            bail!("Cannot download APKINDEX for {} from: {}", repo, url);
        }

        *sha_out = crate::checksum::sha256_file(&dest)
            .with_context(|| format!("Cannot hash APKINDEX for {}", repo))?;
        info!("APKINDEX {} sha256: {}", repo, sha_out);
    }

    let retrieved_at = chrono::Utc::now().to_rfc3339();
    Ok(ApkindexSnapshot { main_sha256, community_sha256, retrieved_at })
}

/// Verify pinned APKINDEX matches lock. Returns error if mismatch.
pub fn verify_apkindex_snapshot(
    alpine_version: &str,
    expected_main: &str,
    expected_community: &str,
    chroot_dir: &Path,
) -> Result<()> {
    let snapshot = fetch_and_pin_apkindex(alpine_version, chroot_dir)?;

    if snapshot.main_sha256 != expected_main {
        bail!(
            "--locked mode: APKINDEX main SHA-256 mismatch.\n\
             Expected: {}\n\
             Got:      {}\n\
             Alpine edge may have published a new snapshot. \
             Run without --locked to update build.lock.",
            expected_main, snapshot.main_sha256
        );
    }
    if snapshot.community_sha256 != expected_community {
        bail!(
            "--locked mode: APKINDEX community SHA-256 mismatch.\n\
             Expected: {}\n\
             Got:      {}\n\
             Alpine edge may have published a new snapshot. \
             Run without --locked to update build.lock.",
            expected_community, snapshot.community_sha256
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_edge() {
        assert!(validate_alpine_version("edge").is_ok());
    }

    #[test]
    fn validate_stable_version() {
        assert!(validate_alpine_version("3.21").is_ok());
        assert!(validate_alpine_version("3.22").is_ok());
    }

    #[test]
    fn validate_rejects_v_prefix() {
        assert!(validate_alpine_version("v3.21").is_err());
    }

    #[test]
    fn validate_rejects_single_number() {
        assert!(validate_alpine_version("3").is_err());
    }

    #[test]
    fn validate_rejects_random_string() {
        assert!(validate_alpine_version("latest").is_err());
    }

    #[test]
    fn parse_releases_finds_minirootfs() {
        let yaml = r#"
- flavor: minirootfs
  file: "alpine-minirootfs-20250417-aarch64.tar.gz"
  sha256: "abc123def456"
  arch: aarch64
- flavor: virt
  file: "alpine-virt-20250417-aarch64.iso"
  sha256: "000"
"#;
        let r = parse_latest_releases(yaml, "edge").unwrap();
        assert_eq!(r.filename, "alpine-minirootfs-20250417-aarch64.tar.gz");
        assert_eq!(r.sha256, "abc123def456");
        assert!(r.url.contains("edge"));
    }

    #[test]
    fn apkindex_url_edge() {
        let url = apkindex_url("edge", "main");
        assert!(url.contains("/edge/main/"));
    }

    #[test]
    fn apkindex_url_stable() {
        let url = apkindex_url("3.21", "community");
        assert!(url.contains("/v3.21/community/"));
    }
}