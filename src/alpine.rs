// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::checksum::{parse_sha256_file, verify_sha256};
use crate::retry::{download_with_retry, DownloadSpec, RetryConfig};

fn alpine_cdn_base(version: &str) -> String {
    if version == "edge" {
        "https://dl-cdn.alpinelinux.org/alpine/edge".to_string()
    } else {
        format!("https://dl-cdn.alpinelinux.org/alpine/v{}", version)
    }
}

/// URL for a versioned minirootfs tarball.
fn minirootfs_url(version: &str, arch: &str) -> String {
    let name = format!("alpine-minirootfs-{}.0-{}.tar.gz", version, arch);
    format!("{}/releases/{}/{}", alpine_cdn_base(version), arch, name)
}

fn minirootfs_sha256_url(version: &str, arch: &str) -> String {
    format!("{}.sha256", minirootfs_url(version, arch))
}

/// Download a URL to `dest`, overwriting it. Returns bytes written.
///
/// Uses `retry::download_with_retry` (curl-backed, exponential backoff,
/// permanent-vs-transient HTTP error classification). Forces a fresh fetch
/// each call by clearing `dest` first — callers that want cache-aware
/// download should call retry::download_with_retry directly with a
/// checksum, since download_with_retry skips existing files.
pub fn download_file(url: &str, dest: &Path) -> Result<u64> {
    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    let spec = DownloadSpec {
        url: url.to_string(),
        dest: dest.to_path_buf(),
        expected_sha256: None,
        description: dest
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| url.to_string()),
        retry: RetryConfig::default(),
        resumable: false,
    };
    download_with_retry(&spec)?;
    let bytes = std::fs::metadata(dest)
        .with_context(|| format!("Cannot stat downloaded file: {}", dest.display()))?
        .len();
    Ok(bytes)
}

/// For Alpine edge, fetch latest-releases.yaml and return (tarball_filename, sha256_hex).
fn resolve_edge_release(arch: &str) -> Result<(String, String)> {
    let yaml_url = format!(
        "https://dl-cdn.alpinelinux.org/alpine/edge/releases/{}/latest-releases.yaml",
        arch
    );
    info!("Resolving Alpine edge release from {}", yaml_url);
    let client = reqwest::blocking::Client::builder()
        .user_agent("alpine2sbc/0.1")
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build HTTP client")?;
    // 3-attempt retry with exponential backoff (2s, 4s) — the YAML is small
    // (a few KiB) so curl-backed download_with_retry would be overkill; a
    // bare reqwest loop is enough.
    let mut body: Option<String> = None;
    let mut last_err: Option<String> = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            let delay = Duration::from_secs(2u64 << (attempt - 1));
            warn!(
                "latest-releases.yaml fetch attempt {}/3 failed — retrying in {:?}: {}",
                attempt, delay, last_err.as_deref().unwrap_or("?")
            );
            std::thread::sleep(delay);
        }
        match client.get(&yaml_url).send().and_then(|r| r.error_for_status()) {
            Ok(resp) => match resp.text() {
                Ok(t) => { body = Some(t); break; }
                Err(e) => last_err = Some(e.to_string()),
            },
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    let body = body.with_context(|| format!(
        "Failed to fetch {} after retries: {}",
        yaml_url, last_err.as_deref().unwrap_or("?")
    ))?;

    // Parse YAML manually. Format: bare `-` starts each block,
    // `flavor: alpine-minirootfs` identifies the right one.
    let mut in_block = false;
    let mut is_minirootfs = false;
    let mut filename: Option<String> = None;
    let mut sha256: Option<String> = None;

    for line in body.lines() {
        let t = line.trim();
        if t == "-" {
            // New block — return if previous block was the one we want
            if is_minirootfs && filename.is_some() && sha256.is_some() {
                break;
            }
            in_block = true;
            is_minirootfs = false;
            filename = None;
            sha256 = None;
            continue;
        }
        if in_block {
            if t == "flavor: alpine-minirootfs" {
                is_minirootfs = true;
            }
            if let Some(f) = t.strip_prefix("file: ") {
                filename = Some(f.trim_matches('"').to_string());
            }
            if let Some(h) = t.strip_prefix("sha256: ") {
                sha256 = Some(h.trim_matches('"').to_string());
            }
        }
    }

    if is_minirootfs {
        if let (Some(f), Some(h)) = (filename, sha256) {
            return Ok((f, h));
        }
    }
    bail!("Could not parse minirootfs info from {}", yaml_url)
}

fn download_versioned_minirootfs(
    download_dir: &Path,
    alpine_version: &str,
    arch: &str,
) -> Result<PathBuf> {
    let tarball_name = format!("alpine-minirootfs-{}.0-{}.tar.gz", alpine_version, arch);
    let tarball_path = download_dir.join(&tarball_name);

    let sha256_url = minirootfs_sha256_url(alpine_version, arch);
    let sha256_path = download_dir.join(format!("{}.sha256", tarball_name));
    download_file(&sha256_url, &sha256_path)
        .with_context(|| format!("Failed to download SHA256 for Alpine {}", alpine_version))?;
    let sha256_content = std::fs::read_to_string(&sha256_path)
        .context("Failed to read downloaded .sha256 file")?;
    let expected_hash = parse_sha256_file(&sha256_content)
        .context("Malformed .sha256 file from Alpine CDN")?;

    if tarball_path.exists() {
        info!("Checking cached minirootfs checksum…");
        if verify_sha256(&tarball_path, &expected_hash).is_ok() {
            info!("Cached minirootfs OK — skipping download");
            return Ok(tarball_path);
        }
        info!("Cached minirootfs checksum mismatch — re-downloading");
    }

    // Mirror fallback: try dl-cdn first, then fall back through the
    // ALPINE_MIRRORS list. Versioned releases are stable across mirrors —
    // the SHA-256 we just fetched applies regardless of which mirror serves
    // the tarball, so a failed dl-cdn doesn't block the build.
    let path_suffix = format!(
        "v{}/releases/{}/{}",
        alpine_version, arch, tarball_name
    );
    crate::retry::download_alpine_with_mirrors(
        &path_suffix,
        &tarball_path,
        &expected_hash,
        &format!("Alpine {} minirootfs", alpine_version),
    )
    .with_context(|| format!("Failed to download Alpine {} minirootfs", alpine_version))?;

    info!("Alpine {} minirootfs ready: {}", alpine_version, tarball_path.display());
    Ok(tarball_path)
}

fn download_edge_minirootfs(download_dir: &Path, arch: &str) -> Result<PathBuf> {
    let (tarball_name, expected_hash) = resolve_edge_release(arch)?;
    let tarball_path = download_dir.join(&tarball_name);

    if tarball_path.exists() {
        info!("Checking cached edge minirootfs checksum…");
        if verify_sha256(&tarball_path, &expected_hash).is_ok() {
            info!("Cached edge minirootfs OK — skipping download");
            return Ok(tarball_path);
        }
        info!("Cached edge minirootfs checksum mismatch — re-downloading");
        let _ = std::fs::remove_file(&tarball_path);
    }

    // Edge tarballs are not mirrored consistently — the YAML pin we just
    // resolved came from dl-cdn, and other mirrors may carry a different
    // (lagging) edge build. Use single-mirror retry; checksum mismatch
    // would catch any divergence anyway.
    let url = format!(
        "https://dl-cdn.alpinelinux.org/alpine/edge/releases/{}/{}",
        arch, tarball_name
    );
    let spec = DownloadSpec {
        url,
        dest: tarball_path.clone(),
        expected_sha256: Some(expected_hash),
        description: format!("Alpine edge minirootfs ({})", arch),
        retry: RetryConfig::default(),
        resumable: true,
    };
    download_with_retry(&spec)
        .context("Failed to download Alpine edge minirootfs")?;

    info!("Alpine edge minirootfs ready: {}", tarball_path.display());
    Ok(tarball_path)
}

/// Download Alpine minirootfs into `download_dir`, verify checksum, return path.
/// Skips download if file is already cached and checksum matches.
pub fn download_minirootfs(
    download_dir: &Path,
    alpine_version: &str,
    arch: &str,
) -> Result<PathBuf> {
    if alpine_version == "edge" {
        download_edge_minirootfs(download_dir, arch)
    } else {
        download_versioned_minirootfs(download_dir, alpine_version, arch)
    }
}

/// Write APK repositories file for use inside a chroot/rootfs.
/// Generates standard Alpine main+community repos plus any custom repos.
pub fn write_apk_repositories(
    rootfs_dir: &Path,
    alpine_version: &str,
    extra_repos: &[String],
) -> Result<()> {
    let repos_path = rootfs_dir.join("etc/apk/repositories");
    std::fs::create_dir_all(repos_path.parent().unwrap())
        .context("Failed to create /etc/apk directory")?;

    let base = alpine_cdn_base(alpine_version);
    let mut content = format!(
        "{base}/main\n\
         {base}/community\n",
    );
    for repo in extra_repos {
        content.push_str(repo);
        content.push('\n');
    }

    let mut f = std::fs::File::create(&repos_path)
        .with_context(|| format!("Cannot create: {}", repos_path.display()))?;
    f.write_all(content.as_bytes())
        .context("Failed to write /etc/apk/repositories")?;
    Ok(())
}
