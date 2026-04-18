use anyhow::{bail, Context, Result};
use log::info;
use std::path::{Path, PathBuf};

use crate::alpine::download_file;
use crate::board::GenericBoard;
use crate::checksum::verify_sha256;
use crate::chroot::{apk_add, run_in_chroot, setup_chroot};
use crate::config::Config;

/// Phase 4: prepare U-Boot blob(s). Returns vec of blob paths.
/// For single-blob boards: vec![blob].
/// For two-stage Rockchip: vec![idbloader.img, u-boot.itb].
pub fn prepare_uboot(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
    minirootfs: &Path,
    alpine_version: &str,
    extra_repos: &[String],
) -> Result<Vec<PathBuf>> {
    let mode = uboot_mode(config, board);
    info!("[4/7] UBOOT — mode: {}", mode);

    match mode {
        "prebuilt" => download_prebuilt(workdir, config, board),
        "build" => build_uboot(workdir, config, board, minirootfs, alpine_version, extra_repos),
        other => bail!("Unknown uboot mode: {}", other),
    }
}

fn uboot_mode<'a>(config: &'a Config, board: &'a GenericBoard) -> &'a str {
    if let Some(ref uo) = config.uboot {
        return uo.mode.as_str();
    }
    // board.toml: if [uboot] has url = prebuilt, else build
    if let Some(ref bu) = board.toml.uboot {
        if bu.url.is_some() {
            return "prebuilt";
        }
    }
    "build"
}

// ── Prebuilt ──────────────────────────────────────────────────────────────────

fn download_prebuilt(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
) -> Result<Vec<PathBuf>> {
    // URL comes from config.toml [uboot] or board.toml [uboot].url
    let (url, sha256) = if let Some(ref uo) = config.uboot {
        (
            uo.url.as_deref().context("uboot.mode=prebuilt requires uboot.url")?,
            uo.sha256.as_deref(),
        )
    } else if let Some(ref bu) = board.toml.uboot {
        (
            bu.url.as_deref().context("uboot.mode=prebuilt: no URL in board.toml [uboot]")?,
            bu.sha256.as_deref(),
        )
    } else {
        bail!("uboot.mode=prebuilt but no URL configured in config.toml or board.toml");
    };

    let dl_dir = workdir.join("download");
    let filename = url.rsplit('/').next().unwrap_or("u-boot.bin");
    let dest = dl_dir.join(filename);

    if dest.exists() {
        if let Some(hash) = sha256 {
            if verify_sha256(&dest, hash).is_ok() {
                info!("Cached U-Boot prebuilt OK — skipping download");
                return Ok(vec![dest]);
            }
            info!("Cached U-Boot checksum mismatch — re-downloading");
        } else {
            info!("Cached U-Boot found (no checksum configured) — skipping download");
            return Ok(vec![dest]);
        }
    }

    download_file(url, &dest)
        .with_context(|| format!("Failed to download U-Boot prebuilt: {}", url))?;

    if let Some(hash) = sha256 {
        verify_sha256(&dest, hash).context("U-Boot prebuilt checksum verification failed")?;
    }

    info!("U-Boot prebuilt ready: {}", dest.display());
    Ok(vec![dest])
}

// ── Build ─────────────────────────────────────────────────────────────────────

fn build_uboot(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
    minirootfs: &Path,
    alpine_version: &str,
    extra_repos: &[String],
) -> Result<Vec<PathBuf>> {
    // Source config: config.toml [uboot.build] > board.toml [uboot]
    let (source, tag, defconfig, rkbin_source) =
        if let Some(ref uo) = config.uboot {
            if let Some(ref b) = uo.build {
                (b.source.as_str(), b.tag.as_str(), b.defconfig.as_str(), b.rkbin_source.as_deref())
            } else {
                bail!("uboot.mode=build but [uboot.build] is missing");
            }
        } else if let Some(ref bu) = board.toml.uboot {
            (
                bu.source.as_deref().context("board.toml [uboot].source required for build")?,
                bu.tag.as_deref().context("board.toml [uboot].tag required for build")?,
                bu.defconfig.as_deref().context("board.toml [uboot].defconfig required for build")?,
                bu.rkbin_source.as_deref(),
            )
        } else {
            bail!("uboot.mode=build but no source info in config.toml or board.toml");
        };

    let chroot_dir = workdir.join("chroot");
    let uboot_build = chroot_dir.join("build/uboot");

    // Reuse chroot if already set up; otherwise set up fresh
    if !chroot_dir.join("etc/alpine-release").exists() {
        setup_chroot(&chroot_dir, minirootfs, alpine_version, extra_repos)?;
    }
    apk_add(&chroot_dir, &["gcc", "make", "bison", "flex", "python3", "swig", "git", "openssl-dev"])?;

    // Clone U-Boot
    info!("Cloning U-Boot {} tag {}", source, tag);
    run_in_chroot(
        &chroot_dir,
        &format!("git clone --depth 1 --branch '{}' '{}' /build/uboot", tag, source),
    )
    .context("Failed to clone U-Boot source")?;

    // Clone rkbin if needed
    if let Some(rkbin) = rkbin_source {
        let rkbin_branch = board.toml.uboot
            .as_ref()
            .and_then(|u| u.rkbin_branch.as_deref())
            .unwrap_or("master");
        info!("Cloning rkbin");
        run_in_chroot(
            &chroot_dir,
            &format!("git clone --depth 1 --branch '{}' '{}' /build/rkbin", rkbin_branch, rkbin),
        )
        .context("Failed to clone rkbin")?;
    }

    // Build
    let build_cmd = format!(
        "cd /build/uboot && make {} -j$(nproc) && \
         make RKBIN_PATH=/build/rkbin idbloader.img u-boot.itb",
        defconfig
    );
    info!("Building U-Boot with defconfig: {}", defconfig);
    run_in_chroot(&chroot_dir, &build_cmd).context("U-Boot build failed")?;

    // Collect blobs
    let idbloader = chroot_dir.join("build/uboot/idbloader.img");
    let itb = chroot_dir.join("build/uboot/u-boot.itb");

    if idbloader.exists() && itb.exists() {
        Ok(vec![idbloader, itb])
    } else if idbloader.exists() {
        Ok(vec![idbloader])
    } else {
        // Fallback: look for any .bin
        let bin = chroot_dir.join(format!("build/uboot/u-boot-{}.bin", board.name()));
        if bin.exists() {
            Ok(vec![bin])
        } else {
            bail!("U-Boot build finished but no output blobs found in {}", chroot_dir.join("build/uboot").display())
        }
    }
}
