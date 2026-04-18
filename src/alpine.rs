use anyhow::{bail, Context, Result};
use log::info;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::checksum::{parse_sha256_file, verify_sha256};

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
pub fn download_file(url: &str, dest: &Path) -> Result<u64> {
    info!("Downloading {}", url);
    let client = reqwest::blocking::Client::builder()
        .user_agent("alpine2sbc/0.1")
        .build()
        .context("Failed to build HTTP client")?;
    let mut resp = client
        .get(url)
        .send()
        .with_context(|| format!("HTTP GET failed: {}", url))?;
    if !resp.status().is_success() {
        bail!("HTTP {} for URL: {}", resp.status(), url);
    }
    let mut file =
        std::fs::File::create(dest).with_context(|| format!("Cannot create: {}", dest.display()))?;
    let n = resp
        .copy_to(&mut file)
        .with_context(|| format!("Error writing download to: {}", dest.display()))?;
    Ok(n)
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
        .build()
        .context("Failed to build HTTP client")?;
    let body = client
        .get(&yaml_url)
        .send()
        .with_context(|| format!("HTTP GET failed: {}", yaml_url))?
        .text()
        .context("Failed to read latest-releases.yaml")?;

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

    let url = minirootfs_url(alpine_version, arch);
    download_file(&url, &tarball_path)
        .with_context(|| format!("Failed to download Alpine {} minirootfs", alpine_version))?;
    verify_sha256(&tarball_path, &expected_hash)
        .context("Alpine minirootfs checksum verification failed")?;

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
    }

    let url = format!(
        "https://dl-cdn.alpinelinux.org/alpine/edge/releases/{}/{}",
        arch, tarball_name
    );
    download_file(&url, &tarball_path)
        .context("Failed to download Alpine edge minirootfs")?;
    verify_sha256(&tarball_path, &expected_hash)
        .context("Alpine edge minirootfs checksum verification failed")?;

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
