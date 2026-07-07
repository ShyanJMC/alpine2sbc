// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::info;
use std::path::{Path, PathBuf};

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

/// Public entry for prebuilt-only fetch — call from phase 2 prefetch in
/// parallel with the minirootfs download. Skips minirootfs/chroot setup
/// entirely since prebuilt mode doesn't need a chroot.
pub fn download_uboot_prebuilt(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
) -> Result<Vec<PathBuf>> {
    download_prebuilt(workdir, config, board)
}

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
            let _ = std::fs::remove_file(&dest);
        } else {
            info!("Cached U-Boot found (no checksum configured) — skipping download");
            return Ok(vec![dest]);
        }
    }

    // Retry-backed (curl) with checksum verify — transient HTTP errors get
    // exponential backoff; permanent (404/403) bail immediately.
    let spec = crate::retry::DownloadSpec {
        url: url.to_string(),
        dest: dest.clone(),
        expected_sha256: sha256.map(|s| s.to_string()),
        description: format!("U-Boot prebuilt {}", filename),
        retry: crate::retry::RetryConfig::default(),
        resumable: true,
    };
    crate::retry::download_with_retry(&spec)
        .with_context(|| format!("Failed to download U-Boot prebuilt: {}", url))?;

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
    // py3-libfdt required: binman adds tools/ to sys.path; tools/libfdt/ (C sources only,
    // no __init__.py) is shadowed as an empty namespace package by Python 3. py3-libfdt
    // installs site-packages/libfdt.py (a real file) which Python finds first and which
    // defines QUIET_NOTFOUND = 1 (required by tools/dtoc/fdt.py at the BINMAN step).
    // swig excluded: SWIG 4.3 would regenerate pylibfdt_wrap.c with incompatible 3-arg API.
    apk_add(&chroot_dir, &["bash", "gcc", "make", "bison", "flex", "python3", "python3-dev", "py3-setuptools", "py3-pip", "py3-libfdt", "git", "openssl-dev", "util-linux-dev", "gnutls-dev"])?;
    // py3-pyelftools not packaged in Alpine edge; install via pip (binman needs it for ELF parsing)
    run_in_chroot(&chroot_dir, "pip install --break-system-packages pyelftools")
        .context("Failed to install pyelftools via pip")?;
    // Confirm the import actually resolves — pip exit 0 on a transient network
    // glitch can leave the module half-installed and surface much later inside
    // binman as a cryptic `ModuleNotFoundError: elftools` during U-Boot build.
    run_in_chroot(&chroot_dir, "python3 -c 'import elftools'")
        .context("pyelftools installed but `import elftools` failed inside chroot — pip likely produced a partial install")?;

    // setuptools >= 82 dropped pkg_resources (used by tools/binman/control.py).
    // Write a minimal shim to whichever site-packages exists in the chroot.
    write_pkg_resources_shim(&chroot_dir)?;

    // Clone U-Boot — sentinel records cloned tag so a config bump triggers
    // a reclone instead of silently building the old tree against the new
    // defconfig. `.git` alone is not enough: a stale checkout passes that
    // test and produces u-boot built against the wrong sources.
    let uboot_dir = chroot_dir.join("build/uboot");
    let uboot_sentinel = uboot_dir.join(".uboot_tag");
    let uboot_needs_clone = !uboot_dir.join(".git").exists()
        || std::fs::read_to_string(&uboot_sentinel)
            .map(|s| s.trim() != tag)
            .unwrap_or(true);
    if uboot_needs_clone {
        if uboot_dir.exists() {
            info!("U-Boot tree present but tag drift detected — wiping {} for reclone", uboot_dir.display());
            std::fs::remove_dir_all(&uboot_dir)
                .with_context(|| format!("wipe stale uboot dir {}", uboot_dir.display()))?;
        }
        info!("Cloning U-Boot {} tag {}", source, tag);
        run_in_chroot(
            &chroot_dir,
            &format!("git clone --depth 1 --branch '{}' '{}' /build/uboot", tag, source),
        )
        .context("Failed to clone U-Boot source")?;
        std::fs::write(&uboot_sentinel, tag)
            .with_context(|| format!("write {}", uboot_sentinel.display()))?;
        record_uboot_git_head(&uboot_dir, &workdir.join(".uboot_commit"));
    } else {
        info!("U-Boot source already cloned at tag {} — skipping", tag);
    }

    // Clone rkbin if needed — same sentinel pattern, keyed on rkbin_branch.
    if let Some(rkbin) = rkbin_source {
        let rkbin_branch = board.toml.uboot
            .as_ref()
            .and_then(|u| u.rkbin_branch.as_deref())
            .unwrap_or("master");
        let rkbin_dir = chroot_dir.join("build/rkbin");
        let rkbin_sentinel = rkbin_dir.join(".rkbin_branch");
        let rkbin_needs_clone = !rkbin_dir.join(".git").exists()
            || std::fs::read_to_string(&rkbin_sentinel)
                .map(|s| s.trim() != rkbin_branch)
                .unwrap_or(true);
        if rkbin_needs_clone {
            if rkbin_dir.exists() {
                info!("rkbin tree present but branch drift detected — wiping {} for reclone", rkbin_dir.display());
                std::fs::remove_dir_all(&rkbin_dir)
                    .with_context(|| format!("wipe stale rkbin dir {}", rkbin_dir.display()))?;
            }
            info!("Cloning rkbin branch {}", rkbin_branch);
            run_in_chroot(
                &chroot_dir,
                &format!("git clone --depth 1 --branch '{}' '{}' /build/rkbin", rkbin_branch, rkbin),
            )
            .context("Failed to clone rkbin")?;
            std::fs::write(&rkbin_sentinel, rkbin_branch)
                .with_context(|| format!("write {}", rkbin_sentinel.display()))?;
            record_uboot_git_head(&rkbin_dir, &workdir.join(".rkbin_commit"));
        } else {
            info!("rkbin already cloned at branch {} — skipping", rkbin_branch);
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
             mkdir -p scripts/dtc/pylibfdt && :> scripts/dtc/pylibfdt/Makefile && \
             make {defconfig} && \
             :> scripts/dtc/pylibfdt/Makefile && \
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
            "cd /build/uboot && mkdir -p scripts/dtc/pylibfdt && :> scripts/dtc/pylibfdt/Makefile && make {defconfig} && :> scripts/dtc/pylibfdt/Makefile && make -j$(nproc)",
            defconfig = defconfig,
        )
    };
    info!("Building U-Boot with defconfig: {}", defconfig);
    crate::guard::bail_if_aborted()?;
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

/// Resolve HEAD of a git checkout and write the full SHA to `sidecar`.
/// Non-fatal: a missing `git` binary or detached repo logs a warning and
/// leaves the sidecar absent — build.lock then records `commit = None`.
fn record_uboot_git_head(repo: &Path, sidecar: &Path) {
    use std::process::Command;
    let out = Command::new("git")
        .args(["-C", repo.to_str().unwrap_or(""), "rev-parse", "HEAD"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if let Err(e) = std::fs::write(sidecar, &sha) {
                log::warn!("could not write {}: {}", sidecar.display(), e);
            }
        }
        Ok(o) => log::warn!(
            "git rev-parse HEAD failed for {}: {}",
            repo.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => log::warn!("could not invoke git rev-parse for {}: {}", repo.display(), e),
    }
}

/// Minimal pkg_resources shim body. setuptools >= 82.0 dropped pkg_resources;
/// binman uses resource_string + resource_listdir.
const PKG_RESOURCES_SHIM: &str = concat!(
    "import importlib, os as _os\n",
    "def _d(pkg):\n",
    "    for i in range(len(str(pkg).split('.')),0,-1):\n",
    "        p='.'.join(str(pkg).split('.')[:i])\n",
    "        try:\n",
    "            m=importlib.import_module(p)\n",
    "            d=getattr(m,'__path__',None)\n",
    "            if d: return d[0]\n",
    "            f=getattr(m,'__file__',None)\n",
    "            if f: return _os.path.dirname(f)\n",
    "        except ImportError: pass\n",
    "    raise ImportError(pkg)\n",
    "def resource_string(pkg,name):\n",
    "    with open(_os.path.join(_d(pkg),name),'rb') as f: return f.read()\n",
    "def resource_listdir(pkg,name):\n",
    "    return _os.listdir(_os.path.join(_d(pkg),name))\n",
);

/// Write a minimal pkg_resources shim into the chroot's site-packages.
/// Rewrite if existing file's bytes do not match — a truncated or stale shim
/// from a crashed prior run would otherwise survive existence-only checks
/// and fail later inside binman with a confusing ImportError.
fn write_pkg_resources_shim(chroot_dir: &Path) -> Result<()> {
    let site_packages = std::fs::read_dir(chroot_dir.join("usr/lib"))
        .context("Failed to read chroot /usr/lib")?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("python"))
        .map(|e| e.path().join("site-packages"))
        .find(|p| p.is_dir())
        .context("No Python site-packages dir found in chroot")?;

    let shim = site_packages.join("pkg_resources.py");
    if let Ok(existing) = std::fs::read(&shim) {
        if existing == PKG_RESOURCES_SHIM.as_bytes() {
            return Ok(());
        }
        info!("pkg_resources shim content drift detected — rewriting {}", shim.display());
    }
    std::fs::write(&shim, PKG_RESOURCES_SHIM)
        .with_context(|| format!("Failed to write pkg_resources shim to {}", shim.display()))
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
