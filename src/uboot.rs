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

    // Reuse chroot if already set up; otherwise set up fresh
    if !chroot_dir.join("etc/alpine-release").exists() {
        setup_chroot(&chroot_dir, minirootfs, alpine_version, extra_repos)?;
    }
    // swig excluded: it causes SWIG 4.3 to regenerate libfdt_wrap.c with an
    // inconsistent API (3-arg declaration, 2-arg calls). pylibfdt is disabled
    // below via scripts/config; swig is not needed for the U-Boot binary.
    apk_add(&chroot_dir, &["gcc", "make", "bison", "flex", "python3", "python3-dev", "py3-setuptools", "git", "openssl-dev"])?;

    // Clone U-Boot (skip if already present from a previous run)
    if !chroot_dir.join("build/uboot/.git").exists() {
        info!("Cloning U-Boot {} tag {}", source, tag);
        run_in_chroot(
            &chroot_dir,
            &format!("git clone --depth 1 --branch '{}' '{}' /build/uboot", tag, source),
        )
        .context("Failed to clone U-Boot source")?;
    } else {
        info!("U-Boot source already cloned — skipping");
    }

    // Clone rkbin if needed (skip if already present)
    if let Some(rkbin) = rkbin_source {
        if !chroot_dir.join("build/rkbin/.git").exists() {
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
        } else {
            info!("rkbin already cloned — skipping");
        }
    }

    // Build — U-Boot produces idbloader.img + u-boot.itb + u-boot-rockchip.bin
    // as regular build outputs, not as make targets. Pass BL31 and ROCKCHIP_TPL
    // (not RKBIN_PATH) so the Rockchip-specific Makefile rules can find the blobs.
    let soc = board.soc().to_lowercase();
    let build_cmd = if rkbin_source.is_some() {
        let (bl31_cmd, tpl_cmd) = rockchip_rkbin_cmds(&soc);
        format!(
            "cd /build/uboot && \
             make {defconfig} && \
             scripts/config --disable PYLIBFDT && make olddefconfig && \
             BL31=$({bl31}) && \
             ROCKCHIP_TPL=$({tpl}) && \
             [ -n \"$BL31\" ] || {{ echo 'BL31 blob not found in rkbin'; exit 1; }} && \
             [ -n \"$ROCKCHIP_TPL\" ] || {{ echo 'ROCKCHIP_TPL blob not found in rkbin'; exit 1; }} && \
             make -j$(nproc) BL31=$BL31 ROCKCHIP_TPL=$ROCKCHIP_TPL",
            defconfig = defconfig,
            bl31 = bl31_cmd,
            tpl = tpl_cmd,
        )
    } else {
        format!(
            "cd /build/uboot && make {defconfig} && \
             scripts/config --disable PYLIBFDT && make olddefconfig && \
             make -j$(nproc)",
            defconfig = defconfig,
        )
    };
    info!("Building U-Boot with defconfig: {}", defconfig);
    run_in_chroot(&chroot_dir, &build_cmd).context("U-Boot build failed")?;

    // Collect output blobs
    let uboot_dir = chroot_dir.join("build/uboot");
    let idbloader = uboot_dir.join("idbloader.img");
    let itb       = uboot_dir.join("u-boot.itb");
    let combined  = uboot_dir.join("u-boot-rockchip.bin");

    if idbloader.exists() && itb.exists() {
        Ok(vec![idbloader, itb])
    } else if combined.exists() {
        Ok(vec![combined])
    } else {
        bail!("U-Boot build finished but no output blobs found in {}", uboot_dir.display())
    }
}

/// Return `find` shell commands that resolve BL31 and ROCKCHIP_TPL blobs inside /build/rkbin.
/// Each returned string is meant to be used as `$(<cmd>)` in a shell — it prints the blob path.
/// For SoCs that need no TPL (rk3399), the second element is an empty string.
fn rockchip_rkbin_cmds(soc: &str) -> (String, String) {
    if soc.starts_with("rk3588") {
        (
            "find /build/rkbin/bin/rk35 -name 'rk3588_bl31_v*.elf' | sort -V | tail -1".into(),
            "find /build/rkbin/bin/rk35 -name 'rk3588_ddr_*v*.bin' ! -name '*eyescan*' | sort -V | tail -1".into(),
        )
    } else if soc.starts_with("rk3566") || soc.starts_with("rk3568") {
        (
            "find /build/rkbin/bin/rk35 -name 'rk3568_bl31_v*.elf' | sort -V | tail -1".into(),
            "find /build/rkbin/bin/rk35 -name 'rk3566_ddr_*v*.bin' ! -name '*eyescan*' | sort -V | tail -1".into(),
        )
    } else if soc.starts_with("rk3399") {
        (
            "find /build/rkbin/bin/rk33 -name 'rk3399_bl31_v*.elf' | sort -V | tail -1".into(),
            String::new(), // rk3399 SPL handles DRAM init; no TPL blob needed
        )
    } else {
        (
            format!("find /build/rkbin/bin/rk35 -name '{}_bl31_v*.elf' | sort -V | tail -1", soc),
            format!("find /build/rkbin/bin/rk35 -name '{}_ddr_*v*.bin' ! -name '*eyescan*' | sort -V | tail -1", soc),
        )
    }
}
