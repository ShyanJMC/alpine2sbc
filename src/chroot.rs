// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::{debug, info};
use std::path::{Path, PathBuf};

use crate::cmd::{run_streaming, run_streaming_capture, which};

/// Chroot executor: tries bwrap first, then proot, then errors.
pub enum ChrootMethod {
    Bwrap,
    Proot,
}

impl ChrootMethod {
    pub fn detect() -> Option<Self> {
        if which("bwrap") { return Some(ChrootMethod::Bwrap); }
        if which("proot") { return Some(ChrootMethod::Proot); }
        None
    }

    #[allow(dead_code)]
    pub fn name(&self) -> &str {
        match self { ChrootMethod::Bwrap => "bwrap", ChrootMethod::Proot => "proot" }
    }
}

/// Extract a tarball into `dest_dir` (creates it if needed).
pub fn extract_tarball(tarball: &Path, dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("Cannot create dir: {}", dest_dir.display()))?;
    run_streaming(
        "tar",
        &[
            "-xzf",
            tarball.to_str().context("Non-UTF8 tarball path")?,
            "-C",
            dest_dir.to_str().context("Non-UTF8 dest path")?,
        ],
        None,
    )
    .with_context(|| format!("Failed to extract {} into {}", tarball.display(), dest_dir.display()))
}

/// Copy qemu-aarch64-static into the chroot so aarch64 binaries can execute.
pub fn install_qemu_static(chroot_dir: &Path, qemu_bin: &str) -> Result<()> {
    let qemu_src = PathBuf::from("/usr/bin").join(qemu_bin);
    if !qemu_src.exists() {
        bail!(
            "QEMU static binary not found: {}\n\
             Install it with: sudo apt install qemu-user-static",
            qemu_src.display()
        );
    }
    let dest_dir = chroot_dir.join("usr/bin");
    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("Cannot create {}", dest_dir.display()))?;
    let qemu_dest = dest_dir.join(qemu_bin);
    std::fs::copy(&qemu_src, &qemu_dest)
        .with_context(|| format!("Failed to copy {} -> {}", qemu_src.display(), qemu_dest.display()))?;
    Ok(())
}

/// Run a shell command inside the aarch64 chroot using bwrap or proot.
/// `sh_cmd` is passed to `sh -c` inside the chroot.
pub fn run_in_chroot(chroot_dir: &Path, sh_cmd: &str) -> Result<()> {
    debug!("chroot[{}]: {}", chroot_dir.display(), sh_cmd);
    let method = ChrootMethod::detect().ok_or_else(|| {
        anyhow::anyhow!(
            "No rootless chroot method found.\n\
             Install bwrap: sudo apt install bubblewrap\n\
             Or proot:      sudo apt install proot"
        )
    })?;

    // Alpine keeps apk in /sbin; non-login sh -c won't include /sbin in PATH.
    // Unset TMPDIR: host value may point to a path that doesn't exist inside the chroot.
    let full_cmd = format!("unset TMPDIR; export PATH=/usr/sbin:/usr/bin:/sbin:/bin; {}", sh_cmd);

    match method {
        ChrootMethod::Bwrap => run_bwrap(chroot_dir, &full_cmd),
        ChrootMethod::Proot => run_proot(chroot_dir, &full_cmd),
    }
}

fn run_bwrap(chroot_dir: &Path, sh_cmd: &str) -> Result<()> {
    let root = chroot_dir.to_str().context("Non-UTF8 chroot path")?;
    run_streaming_capture(
        "bwrap",
        &[
            "--bind", root, "/",
            "--dev", "/dev",
            "--proc", "/proc",
            "--ro-bind", "/sys", "/sys",
            "--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf",
            "--tmpfs", "/tmp",
            "--tmpfs", "/run",
            "--unshare-all",
            "--share-net",
            "--",
            "/usr/bin/qemu-aarch64-static",
            "/bin/sh", "-c", sh_cmd,
        ],
        None,
    )
}

fn run_proot(chroot_dir: &Path, sh_cmd: &str) -> Result<()> {
    let root = chroot_dir.to_str().context("Non-UTF8 chroot path")?;
    run_streaming(
        "proot",
        &[
            "-S", root,
            "-q", "/usr/bin/qemu-aarch64-static",
            "/bin/sh", "-c", sh_cmd,
        ],
        None,
    )
}

/// Set up a fresh chroot from an Alpine minirootfs tarball.
/// Extracts the tarball, installs qemu-static, writes APK repos.
pub fn setup_chroot(
    chroot_dir: &Path,
    minirootfs: &Path,
    alpine_version: &str,
    extra_repos: &[String],
) -> Result<()> {
    info!("Setting up chroot in {}", chroot_dir.display());

    if chroot_dir.exists() {
        std::fs::remove_dir_all(chroot_dir)
            .with_context(|| format!("Failed to clean chroot dir: {}", chroot_dir.display()))?;
    }

    extract_tarball(minirootfs, chroot_dir)?;
    install_qemu_static(chroot_dir, "qemu-aarch64-static")?;
    crate::alpine::write_apk_repositories(chroot_dir, alpine_version, extra_repos)?;

    // Initial apk update inside chroot
    run_in_chroot(chroot_dir, "apk update")
        .context("apk update failed inside chroot")?;

    Ok(())
}

/// Run apk add inside chroot.
pub fn apk_add(chroot_dir: &Path, packages: &[&str]) -> Result<()> {
    if packages.is_empty() { return Ok(()); }
    let cmd = format!("apk add --no-cache {}", packages.join(" "));
    run_in_chroot(chroot_dir, &cmd)
        .with_context(|| format!("apk add failed: {}", packages.join(" ")))
}
