// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::info;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::alpine::download_file;
use crate::board::GenericBoard;
use crate::checksum::verify_sha256;
use crate::chroot::{apk_add, run_in_chroot, setup_chroot};
use crate::cmd::run_streaming;
use crate::config::Config;

/// Output of the kernel phase — passed into rootfs assembly.
pub struct KernelArtifacts {
    /// Kernel version string, e.g. "6.1.75"
    pub version: String,
    /// vmlinuz binary
    pub vmlinuz: PathBuf,
    /// Directory containing DTB files
    pub dtb_dir: PathBuf,
    /// modules.tar.gz (firmware mode) or None
    pub modules_tar: Option<PathBuf>,
    /// Pre-built .apk that contains everything (build/apk mode) — extract into rootfs
    pub apk_path: Option<PathBuf>,
}

/// Firmware manifest (kernel.mode = "firmware")
#[derive(Debug, Deserialize)]
struct FirmwareManifest {
    meta: FirmwareManifestMeta,
    checksums: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct FirmwareManifestMeta {
    board: String,
    kernel_version: String,
    build_date: String,
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Phase 3: prepare kernel artifacts according to config.
pub fn prepare_kernel(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
    minirootfs: &Path,
    alpine_version: &str,
    extra_repos: &[String],
    delete_chroot: bool,
    kernel_completed: bool,
) -> Result<KernelArtifacts> {
    // Determine mode
    let mode = kernel_mode(config);
    info!("[3/7] KERNEL — mode: {}", mode);

    match mode {
        "build" => build_kernel(workdir, config, board, minirootfs, alpine_version, extra_repos, delete_chroot, kernel_completed),
        "apk" => download_kernel_apk(workdir, config, board),
        "firmware" => fetch_firmware(workdir, config, board),
        other => bail!("Unknown kernel mode: {}", other),
    }
}

fn kernel_mode<'a>(config: &'a Config) -> &'a str {
    if let Some(ref ko) = config.kernel {
        return ko.mode.as_str();
    }
    if let Some(ref bf) = config.boot_firmware {
        if bf.base_url.is_some() {
            return "firmware";
        }
    }
    "build"
}

// ── Build mode ────────────────────────────────────────────────────────────────

fn build_kernel(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
    minirootfs: &Path,
    alpine_version: &str,
    extra_repos: &[String],
    delete_chroot: bool,
    kernel_completed: bool,
) -> Result<KernelArtifacts> {
    // Kernel source from config.kernel.build or board.toml [kernel]
    let (source, branch, defconfig, fragments) = if let Some(ref ko) = config.kernel {
        if let Some(ref b) = ko.build {
            (b.source.as_str(), b.branch.as_str(), b.defconfig.as_str(), b.config_fragments.clone())
        } else {
            bail!("kernel.mode=build but [kernel.build] is missing");
        }
    } else if let Some(ref bk) = board.toml.kernel {
        (
            bk.source.as_deref().context("board.toml [kernel].source is required for build mode")?,
            bk.branch.as_deref().context("board.toml [kernel].branch is required for build mode")?,
            bk.defconfig.as_deref().context("board.toml [kernel].defconfig is required for build mode")?,
            bk.config_fragments.clone(),
        )
    } else {
        bail!("kernel.mode=build but no kernel source found in config.toml or board.toml");
    };

    let chroot_dir = workdir.join("chroot");
    let kern_src_dir = chroot_dir.join("build/kernel-src");
    let modules_dir  = chroot_dir.join("build/kernel-modules");
    let modules_tar  = workdir.join("kernel-modules.tar.gz");

    // `fresh` triggers full setup + clone + defconfig. Force it whenever the
    // state machine doesn't already mark the kernel phase as completed: a
    // crashed prior run may have left a half-cloned kern_src_dir that passes
    // the fs-presence check but lacks the trees `make` needs. Belt-and-braces
    // with the existing fs checks so a manually-deleted chroot still recovers.
    let fresh = delete_chroot
        || !chroot_dir.exists()
        || !kern_src_dir.exists()
        || !kernel_completed;

    if fresh {
        // 1. Set up chroot with build tools (no abuild needed — we call make directly)
        let makedepends = &[
            "bash", "bc", "bison", "elfutils-dev", "findutils", "flex", "gcc", "gmp-dev",
            "installkernel", "linux-headers", "make", "mpc1-dev", "mpfr-dev",
            "musl-dev", "openssl-dev", "pahole", "perl", "python3", "sed", "xz", "zstd",
        ];
        setup_chroot(&chroot_dir, minirootfs, alpine_version, extra_repos)?;
        apk_add(&chroot_dir, makedepends)?;

        // 2. Clone kernel on HOST (native git — qemu-aarch64 fails on 280 MB pack files)
        info!("Cloning kernel source (host git): {} ({})", source, branch);
        run_streaming(
            "git",
            &[
                "clone", "--depth", "1",
                "--branch", branch,
                source,
                kern_src_dir.to_str().context("Non-UTF8 kernel src path")?,
            ],
            None,
        )
        .context("Failed to clone kernel source")?;

        // Capture commit SHA so build.lock pins the exact tree even when the
        // upstream branch ref later rebases. Sidecar file lets main.rs surface
        // it without threading another return value through phase boundaries.
        record_git_head(&kern_src_dir, &workdir.join(".kernel_commit"))?;

        // 3. Generate base defconfig
        info!("Generating defconfig: {}", defconfig);
        run_in_chroot(
            &chroot_dir,
            &format!("cd /build/kernel-src && make ARCH=arm64 {}", defconfig),
        )
        .context("Failed to generate kernel defconfig")?;

    } else {
        info!("Resuming existing chroot at {} — skipping setup/clone/defconfig (use -d to start fresh)", chroot_dir.display());
    }

    // Always re-apply config fragments before building.
    // merge_config.sh -m is idempotent — safe on both fresh and resumed builds.
    // This ensures fragment changes (e.g. disabling a driver) take effect without -d.
    if !fragments.is_empty() {
        info!("Applying {} config fragment(s)…", fragments.len());
        for frag in &fragments {
            if let Some(src) = board.resolve_fragment(frag) {
                let basename = std::path::Path::new(frag)
                    .file_name()
                    .with_context(|| format!("Fragment path has no filename: {}", frag))?;
                let dest = kern_src_dir.join(basename);
                std::fs::copy(&src, &dest)
                    .with_context(|| format!("Failed to copy fragment {}", frag))?;
                run_in_chroot(
                    &chroot_dir,
                    &format!(
                        "cd /build/kernel-src && scripts/kconfig/merge_config.sh -m .config {}",
                        basename.to_string_lossy()
                    ),
                )
                .with_context(|| format!("Failed to apply config fragment {}", frag))?;
            } else {
                log::warn!("Config fragment '{}' not found in board dir — skipping", frag);
            }
        }
        run_in_chroot(&chroot_dir, "cd /build/kernel-src && make ARCH=arm64 olddefconfig")
            .context("olddefconfig failed")?;
        // Purge stale .ko files so modpost doesn't process modules disabled by this
        // fragment run. Modules disabled via CONFIG_X=n won't be re-linked, so any
        // .ko left over from a previous fragment iteration would still be picked up
        // by modpost as an undefined-symbol target. This was the source of the
        // `iommu_get_dma_cookie [rknpu.ko] undefined` error before the fragment
        // had the correct ROCKCHIP_RKNPU=n entry.
        run_in_chroot(&chroot_dir, "find /build/kernel-src -name '*.ko' -delete")
            .context("Failed to purge stale .ko files")?;
    }

    // Podman kernel-feature audit. The user's package list (`config.packages`)
    // controls whether the image carries podman; if it does, the kernel must
    // expose USER_NS / CGROUP_V2 / OVERLAY / VETH / namespace + seccomp +
    // netfilter symbols, otherwise `podman run` fails at runtime with cryptic
    // `OCI runtime create failed: cannot setup uid map` etc. Catch the
    // mismatch at kernel-build time, after fragments + olddefconfig settled,
    // so a config drift in the Armbian defconfig doesn't ship a broken image.
    let wants_podman = config.packages.all_packages().iter().any(|p|
        p == "podman" || p == "fuse-overlayfs" || p == "slirp4netns" || p == "crun"
    );
    if wants_podman {
        let kconfig_path = kern_src_dir.join(".config");
        if kconfig_path.exists() {
            let kconfig = std::fs::read_to_string(&kconfig_path)
                .with_context(|| format!("Cannot read {}", kconfig_path.display()))?;
            let missing = crate::hardening::check_podman_kernel_features(&kconfig);
            if !missing.is_empty() {
                log::warn!(
                    "Podman is in the package set but the kernel .config is missing required symbols:\n{}\n\
                     Add the missing symbols to a board boot/*.config fragment and rebuild.",
                    missing.join("\n")
                );
            }
        }
    }

    // No early-return when Image + modules tarball already exist.
    //
    // Previously this branch checked `image_path.exists() && modules_tar.exists()`
    // and returned `KernelArtifacts` straight from disk, on the theory that "if
    // the kernel is already built, skip the build". That theory is wrong: it
    // skips before `make` runs, so KBuild's `fixdep` never gets a chance to
    // notice that .config or fragment files changed, and a fragment edit
    // (e.g. flipping CONFIG_R8169 from `# is not set` to `=m`) silently does
    // not take effect on the next `build`. The operator only sees the
    // "Kernel already built — skipping" line and trusts a tree that does not
    // contain the symbol they just enabled.
    //
    // KBuild itself is the right incrementality mechanism. Running `make
    // -j$(nproc) Image modules dtbs` on an up-to-date tree is a stat-walk
    // (a few seconds, no compilation) and on a stale tree it rebuilds only
    // the objects whose CONFIG_* deps actually changed. Modules_install +
    // tarball regen run unconditionally too — cheap (a few seconds) and
    // means a `=m`→`=n` flip cannot leak the prior .ko into the tarball
    // (combined with the modules-staging wipe in step 6 below).

    // Optional: inject a ramoops reserved-memory node into the board's DTS
    // before `make dtbs` so kernel panics survive a warm reset and end up in
    // /sys/fs/pstore on next boot. Boards opt in by shipping a
    // boot/ramoops-overlay.dts file; absent file = no-op for that board.
    apply_ramoops_overlay(&kern_src_dir, board)?;

    // 5. Build kernel image, modules, and DTBs
    info!("Building kernel (this will take a while)…");
    crate::guard::bail_if_aborted()?;
    run_in_chroot(
        &chroot_dir,
        "cd /build/kernel-src && make ARCH=arm64 -j$(nproc) Image modules dtbs",
    )
    .context("Kernel build failed")?;

    // 6. Install modules into a staging dir, then tar them up.
    //
    // Wipe the staging dir BEFORE modules_install. `make modules_install`
    // writes new .ko files into INSTALL_MOD_PATH but does NOT remove
    // orphans from a prior run. If a fragment edit flips a module from
    // =m to =n (or =m to =y), the new build emits no .ko for that driver,
    // but the prior .ko is still in /build/kernel-modules/, gets tarred,
    // installed into the rootfs, and either:
    //   - loads against a kernel that no longer exports its symbols
    //     (modprobe error or worse, oops at runtime), or
    //   - shadows the new built-in with a stale module of the same name.
    // Without this wipe, the only safe path after a fragment edit is
    // `build -d` (delete the whole chroot). With it, plain `build` reuses
    // the kernel-src tree (KBuild handles config drift via fixdep) but
    // still gets a clean modules tarball.
    crate::guard::bail_if_aborted()?;
    if modules_dir.exists() {
        std::fs::remove_dir_all(&modules_dir)
            .with_context(|| format!("wipe stale modules staging dir {}", modules_dir.display()))?;
    }
    std::fs::create_dir_all(&modules_dir)?;
    run_in_chroot(
        &chroot_dir,
        "cd /build/kernel-src && make ARCH=arm64 INSTALL_MOD_PATH=/build/kernel-modules INSTALL_MOD_STRIP=1 modules_install",
    )
    .context("modules_install failed")?;

    crate::guard::bail_if_aborted()?;
    run_streaming(
        "tar",
        &["-czf", modules_tar.to_str().unwrap(), "-C", modules_dir.to_str().unwrap(), "."],
        None,
    )
    .context("Failed to create modules tarball")?;

    // Detect version from the modules_install output — the only place
    // the real `make kernelrelease` landed on disk. mkinitfs needs the
    // exact string; a stale hardcoded value produces an empty initramfs
    // that panics at "unable to mount root fs".
    let version = detect_kernel_version(&modules_dir.join("lib/modules"))
        .context("Cannot detect kernel version from modules_install output")?;
    info!("Detected kernel version: {}", version);

    let vmlinuz = kern_src_dir.join("arch/arm64/boot/Image");
    let dtb_dir = kern_src_dir.join("arch/arm64/boot/dts/rockchip");

    // Defensive: `make` exit 0 does not guarantee Image / dtbs landed
    // (defconfig name mismatch, fragment disabling ARCH_ARM64 etc).
    // Catch here so phase 5 doesn't fail with a misleading "missing file" error.
    if !vmlinuz.is_file() {
        bail!(
            "Kernel build finished but Image is missing: {}\n\
             Fix: check defconfig name resolves to an arm64 target and CONFIG_ARM64=y is not disabled by a fragment.",
            vmlinuz.display()
        );
    }
    if !dtb_dir.is_dir() {
        bail!(
            "Kernel build finished but DTB directory is missing: {}\n\
             Fix: confirm CONFIG_ARCH_ROCKCHIP=y and that `make dtbs` ran without errors.",
            dtb_dir.display()
        );
    }
    if !modules_tar.is_file() {
        bail!(
            "Kernel build finished but modules tarball is missing: {}\n\
             Fix: tar step may have failed silently — re-run with `build -d`.",
            modules_tar.display()
        );
    }

    Ok(KernelArtifacts {
        version,
        vmlinuz,
        dtb_dir,
        modules_tar: Some(modules_tar),
        apk_path: None,
    })
}

// ── Ramoops DTS overlay ───────────────────────────────────────────────────────

/// If the board ships a `boot/ramoops-overlay.dts`, append it to the board's
/// top-level DTS in the kernel source tree before `make dtbs`. The standard
/// `&{/path}` augmentation syntax extends an existing node; on RK3588 the
/// reserved-memory node is defined in rk3588.dtsi, so the append produces a
/// merged tree without redeclaring address/size cells.
///
/// Idempotent: skips if a `ramoops@` token is already present in the DTS,
/// which is what allows resumed builds (`!fresh`) to re-enter without
/// double-injecting the node and tripping a dtc duplicate-node error.
fn apply_ramoops_overlay(kern_src_dir: &Path, board: &GenericBoard) -> Result<()> {
    let overlay_file = board.boot_dir().join("ramoops-overlay.dts");
    if !overlay_file.exists() {
        return Ok(());
    }

    let dtb_rel = board
        .toml
        .firmware
        .as_ref()
        .and_then(|f| f.dtb_path.as_deref())
        .context("[firmware].dtb_path must be set for ramoops overlay injection")?;
    // dtb_path is "rockchip/rk3588-orangepi-5-plus.dtb" → DTS at the same
    // relative path with .dts extension under arch/arm64/boot/dts/.
    let dts_rel = dtb_rel
        .strip_suffix(".dtb")
        .with_context(|| format!("[firmware].dtb_path must end in .dtb, got {}", dtb_rel))?;
    let dts_path = kern_src_dir.join(format!("arch/arm64/boot/dts/{}.dts", dts_rel));
    if !dts_path.exists() {
        bail!(
            "Cannot append ramoops overlay: DTS not found at {}. Kernel tree may use a different layout for this board's source.",
            dts_path.display()
        );
    }

    let existing = std::fs::read_to_string(&dts_path)
        .with_context(|| format!("read {}", dts_path.display()))?;
    if existing.contains("ramoops@") {
        info!(
            "ramoops node already present in {}; skipping overlay append",
            dts_path.display()
        );
        return Ok(());
    }

    let overlay = std::fs::read_to_string(&overlay_file)
        .with_context(|| format!("read {}", overlay_file.display()))?;

    let mut combined = existing;
    if !combined.ends_with('\n') {
        combined.push('\n');
    }
    combined.push('\n');
    combined.push_str(&overlay);
    std::fs::write(&dts_path, combined)
        .with_context(|| format!("write {}", dts_path.display()))?;

    info!(
        "Appended ramoops overlay to {}",
        dts_path.display()
    );
    Ok(())
}

// ── APK mode ──────────────────────────────────────────────────────────────────

fn download_kernel_apk(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
) -> Result<KernelArtifacts> {
    let apk_cfg = config
        .kernel
        .as_ref()
        .and_then(|k| k.apk.as_ref())
        .context("kernel.mode=apk but [kernel.apk] is missing")?;

    let pkg_url = format!("{}/{}.apk", apk_cfg.repository, apk_cfg.package);
    let dl_dir = workdir.join("download");
    let apk_path = dl_dir.join(format!("{}.apk", apk_cfg.package));

    download_file(&pkg_url, &apk_path)
        .with_context(|| format!("Failed to download kernel APK: {}", pkg_url))?;

    let extract_dir = workdir.join("kernel-artifacts");
    std::fs::create_dir_all(&extract_dir)?;
    run_streaming(
        "tar",
        &["-xzf", apk_path.to_str().unwrap(), "-C", extract_dir.to_str().unwrap()],
        None,
    )?;

    // Detect kernel version from installed modules directory
    let version = detect_kernel_version(&extract_dir.join("lib/modules"))
        .unwrap_or_else(|| "unknown".into());

    Ok(KernelArtifacts {
        version,
        vmlinuz: extract_dir.join(format!("boot/vmlinuz-{}", board.name())),
        dtb_dir: extract_dir.join(format!("boot/dtbs/{}", board.name())),
        modules_tar: None,
        apk_path: Some(apk_path),
    })
}

// ── Firmware mode ─────────────────────────────────────────────────────────────

fn fetch_firmware(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
) -> Result<KernelArtifacts> {
    let fw_dir = workdir.join("firmware");
    std::fs::create_dir_all(&fw_dir)?;

    // Resolve firmware source
    let base_url: Option<String> = config
        .kernel
        .as_ref()
        .and_then(|k| k.firmware.as_ref())
        .and_then(|f| f.url.clone())
        .or_else(|| {
            config
                .boot_firmware
                .as_ref()
                .and_then(|bf| bf.base_url.clone())
        });

    let local_path: Option<PathBuf> = config
        .kernel
        .as_ref()
        .and_then(|k| k.firmware.as_ref())
        .and_then(|f| f.path.as_ref())
        .map(PathBuf::from);

    if let Some(url) = base_url {
        download_firmware_from_url(&fw_dir, &url, board)?;
    } else if let Some(path) = local_path {
        copy_firmware_from_path(&fw_dir, &path, board)?;
    } else {
        bail!(
            "kernel.mode=firmware but no firmware URL or path configured.\n\
             Set boot_firmware.base_url or kernel.firmware.url in config.toml"
        );
    }

    // Parse and verify manifest
    let manifest_path = fw_dir.join("manifest.toml");
    let manifest_str = std::fs::read_to_string(&manifest_path)
        .context("Cannot read firmware manifest.toml")?;
    let manifest: FirmwareManifest = toml::from_str(&manifest_str)
        .context("Cannot parse firmware manifest.toml")?;

    for (rel_path, checksum) in &manifest.checksums {
        let file_path = fw_dir.join(rel_path);
        verify_sha256(&file_path, checksum)
            .with_context(|| format!("Firmware checksum failed: {}", rel_path))?;
    }

    info!(
        "Firmware verified: board={} kernel={}",
        manifest.meta.board, manifest.meta.kernel_version
    );

    Ok(KernelArtifacts {
        version: manifest.meta.kernel_version,
        vmlinuz: fw_dir.join("vmlinuz"),
        dtb_dir: fw_dir.join("dtbs"),
        modules_tar: Some(fw_dir.join("modules.tar.gz")),
        apk_path: None,
    })
}

fn download_firmware_from_url(fw_dir: &Path, base_url: &str, board: &GenericBoard) -> Result<()> {
    let base = base_url.trim_end_matches('/');
    let files = ["manifest.toml", "vmlinuz", "modules.tar.gz"];
    for file in &files {
        let url = format!("{}/{}", base, file);
        let dest = fw_dir.join(file);
        download_file(&url, &dest)?;
    }
    // DTBs directory
    let dtb_dir = fw_dir.join("dtbs");
    std::fs::create_dir_all(&dtb_dir)?;
    if let Some(dtb_path) = board.toml.firmware.as_ref().and_then(|f| f.dtb_path.as_ref()) {
        let url = format!("{}/dtbs/{}", base, dtb_path);
        let dtb_file = dtb_dir.join(dtb_path.split('/').last().unwrap_or("board.dtb"));
        download_file(&url, &dtb_file)?;
    }
    Ok(())
}

fn copy_firmware_from_path(fw_dir: &Path, src: &Path, _board: &GenericBoard) -> Result<()> {
    if !src.exists() {
        bail!("Firmware path does not exist: {}", src.display());
    }
    copy_dir_all(src, fw_dir)
        .with_context(|| format!("Failed to copy firmware from {}", src.display()))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Resolve HEAD of a git checkout and write the full SHA to `sidecar`.
/// Non-fatal: a missing `git` binary or detached repo logs a warning and
/// leaves the sidecar absent — build.lock will then carry `commit = None`,
/// which is honest about what we know rather than failing the build.
fn record_git_head(repo: &Path, sidecar: &Path) -> Result<()> {
    use std::process::Command;
    let out = Command::new("git")
        .args(["-C", repo.to_str().unwrap_or(""), "rev-parse", "HEAD"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            std::fs::write(sidecar, &sha)
                .with_context(|| format!("write {}", sidecar.display()))?;
        }
        Ok(o) => {
            log::warn!(
                "git rev-parse HEAD failed for {}: {}",
                repo.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Err(e) => log::warn!("could not invoke git rev-parse for {}: {}", repo.display(), e),
    }
    Ok(())
}

fn detect_kernel_version(modules_dir: &Path) -> Option<String> {
    std::fs::read_dir(modules_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            std::fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}
