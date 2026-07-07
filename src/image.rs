// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::info;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::board::{GenericBoard, PartitionsConfig};
use crate::checksum::sha256_file;
use crate::cmd::run;

/// Phase 6: create the raw .img, partition it, populate it, write bootloader.
/// Returns path to the final compressed image.
pub fn create_image(
    workdir: &Path,
    config: &crate::config::Config,
    board: &GenericBoard,
    rootfs_dir: &Path,
    uboot_blobs: &[PathBuf],
) -> Result<PathBuf> {
    let output_dir = workdir.join("output");
    std::fs::create_dir_all(&output_dir)?;

    let img_name = config.image.output_filename();
    let img_path = output_dir.join(&img_name);
    let size_mib = config.image.image_size_mib;
    let parts = board.partitions();

    info!("[6/7] IMAGE — creating {}MiB image: {}", size_mib, img_path.display());

    // 1. Create sparse image file
    crate::guard::bail_if_aborted()?;
    let size_arg = format!("{}M", size_mib);
    let img_str = img_path.to_str().context("Non-UTF8 image path")?;
    run("truncate", &["-s", size_arg.as_str(), img_str], None).context("truncate failed")?;

    // 2. Write partition table
    write_partition_table(&img_path, &parts, size_mib)?;

    // 3. Populate boot partition (vfat)
    populate_boot_partition(workdir, &img_path, &parts, rootfs_dir, board)?;

    // 4. Populate rootfs partition
    //
    // `user_name` threads through so populate_rootfs_partition can chown the user's
    // home directory *inside the ext4 image* via `debugfs set_inode_field`.
    // create_user_direct (src/rootfs.rs) runs on the host, so `std::fs::create_dir_all`
    // stamps the build-user's UID/GID (e.g. 1000 of whoever ran the tool) onto
    // /home/<user>/. mke2fs -d copies those host uids straight into the inode table.
    // On the booted target, UID 1000 belongs to our created user — but only by luck.
    // When host UID ≠ target UID the user cannot write their own home, and `sshd`'s
    // default `StrictModes yes` rejects `~/.ssh/authorized_keys` because the file is
    // not owned by the logging-in user — SSH key login fails at first boot with no
    // clear error. Rewriting the inodes after mke2fs keeps the rootfs owned by
    // root:root everywhere except /home/<user>.
    let user_name = config.effective_user().map(|u| u.name.as_str());
    populate_rootfs_partition(
        workdir,
        &img_path,
        &parts,
        rootfs_dir,
        config.image.rootfs_type.as_str(),
        size_mib,
        &board.toml.boot.root_part_label,
        user_name,
    )?;

    // 5. Write U-Boot blobs
    board.write_bootloader(&img_path, uboot_blobs).context("Failed to write bootloader")?;

    // 5b. Verify the raw image is structurally sound before we burn 30+ s of
    // xz -9 -T0 on it. Catches: silent dd truncation, GPT corruption, missing
    // U-Boot magic at expected offset (idbloader truncated by a partial
    // build), broken FAT BPB on /boot, ext4 superblock missing on /. All
    // failure classes that produce a green-build-then-bricked-board outcome.
    let uboot_offset_kib = parts.uboot_offset_kib.unwrap_or(32);
    crate::verify::verify_image(
        &img_path,
        board.name(),
        uboot_offset_kib,
        size_mib,
        board.soc(),
        &parts,
    )
    .context("raw image structural verification failed")?
    .into_result()
    .context("raw image has corrupt partition table or boot blobs")?;

    // 6. Compress
    info!("Compressing image with xz…");
    crate::guard::bail_if_aborted()?;
    run("xz", &["-9", "-T0", "-k", "-f", img_str], None).context("xz compression failed")?;
    let xz_path = PathBuf::from(format!("{}.xz", img_path.display()));

    // 7. SHA-256
    let sha = sha256_file(&xz_path)?;
    let xz_name = xz_path.file_name().unwrap().to_string_lossy();
    let sha_path = PathBuf::from(format!("{}.sha256", xz_path.display()));
    std::fs::write(&sha_path, format!("{}  {}\n", sha, xz_name))
        .context("Failed to write .sha256 file")?;

    // 8. Build report — minimal Markdown alongside the image. Captures what
    // the operator needs to publish or audit a build without scrolling through
    // the build log: board, image size, SHA-256, partition layout, kernel
    // cmdline, package set. We don't go through docgen.rs's BuildDocInput
    // (which depends on the unwired BuildLock infrastructure) — emit a hand-
    // rolled summary so the output ships today, not after state.rs lands.
    let report_path = PathBuf::from(format!("{}.md", xz_path.display()));
    let parts_table: String = parts
        .parts
        .iter()
        .map(|p| {
            format!(
                "| `{}` | {} | {} | {} MiB | `{}` |\n",
                p.label, p.mountpoint, p.filesystem,
                if p.size_mib == 0 { "fill".to_string() } else { p.size_mib.to_string() },
                p.part_type,
            )
        })
        .collect();
    let report = format!(
        "# {board} image\n\
         \n\
         **File**: `{file}`  \n\
         **SHA-256**: `{sha}`  \n\
         **Size**: {mib} MiB (uncompressed)  \n\
         **SoC**: `{soc}` ({arch})  \n\
         **Hostname**: `{hn}`  \n\
         **Timezone**: `{tz}`  \n\
         **Alpine**: `{alpine}`  \n\
         \n\
         ## Boot\n\n\
         - **Loader**: `{loader}`\n\
         - **Console**: `{console}`\n\
         - **Extra cmdline**: `{extra}`\n\
         - **Root partition label**: `{root_label}`\n\
         \n\
         ## Partition layout\n\n\
         | Label | Mountpoint | Filesystem | Size | Type GUID/alias |\n\
         |---|---|---|---|---|\n\
         {parts}\
         \n\
         ## Flash\n\n\
         ```sh\n\
         xzcat {file} | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync\n\
         sudo sync\n\
         ```\n\
         \n\
         Verify the SHA-256 against `{file}.sha256` before flashing.\n",
        board = board.display_name(),
        file = xz_name,
        sha = sha,
        mib = size_mib,
        soc = board.soc(),
        arch = board.toml.board.arch,
        hn = config.image.hostname,
        tz = config.image.timezone,
        alpine = config.image.alpine_version,
        loader = board.toml.boot.loader,
        console = board.toml.boot.console,
        extra = board.toml.boot.extra_cmdline.as_deref().unwrap_or(""),
        root_label = board.toml.boot.root_part_label,
        parts = parts_table,
    );
    std::fs::write(&report_path, report)
        .with_context(|| format!("Cannot write build report: {}", report_path.display()))?;
    info!("Build report: {}", report_path.display());

    // 9. Optionally sign the compressed image with minisign. Operator opts in
    // by either:
    //   - placing a key at ~/.config/alpine-sbc-builder/minisign.key (default
    //     location consulted by signing::SigningConfig::resolve_key_path), OR
    //   - exporting SBC_SIGNING_KEY=/path/to/key.
    // If neither is set the function logs a warning and returns Ok(None) — no
    // signing, build still succeeds. Password lives in env SBC_SIGNING_PASSWORD
    // (consumed via the Secret<T> wrapper so it never reaches Debug logs).
    // Skipping signing on absence (rather than failing) lets dev builds run
    // without ceremony; release builds set the env vars in CI.
    let signing_cfg = crate::signing::SigningConfig::default();
    let trusted_comment = crate::signing::build_trusted_comment(
        board.name(),
        None, // variant — unwired today
        None, // kernel version — not threaded through create_image yet
    );
    if let Err(e) = crate::signing::sign_image(&xz_path, &signing_cfg, &trusted_comment, false) {
        log::warn!("Image signing skipped due to error: {}", e);
    }

    info!("Image complete: {}", xz_path.display());
    info!("SHA-256: {}", sha);
    Ok(xz_path)
}

// ── Partition table ───────────────────────────────────────────────────────────

fn write_partition_table(img: &Path, parts: &PartitionsConfig, total_mib: u32) -> Result<()> {
    let mut script = String::new();
    script.push_str(&format!("label: {}\n", parts.scheme.to_lowercase()));
    if parts.scheme.eq_ignore_ascii_case("gpt") {
        script.push_str(&format!("first-lba: {}\n", parts.first_lba()));
    }

    let sector_size: u64 = 512;
    let total_sectors = total_mib as u64 * 1024 * 1024 / sector_size;
    let first_lba = parts.first_lba();
    let mut start_sector: u64 = first_lba;

    // How much space goes to the fill partition?
    let fixed_sectors: u64 = parts
        .parts
        .iter()
        .filter(|p| p.size_mib > 0)
        .map(|p| p.size_mib * 1024 * 1024 / sector_size)
        .sum();
    // GPT reserves 33 sectors at the end (32 backup partition entries + 1 backup header)
    let gpt_tail: u64 = if parts.scheme.eq_ignore_ascii_case("gpt") { 33 } else { 0 };
    let fill_sectors = total_sectors.saturating_sub(first_lba + fixed_sectors + gpt_tail);

    for part in &parts.parts {
        let size_sectors = if part.size_mib == 0 { fill_sectors } else { part.size_mib * 1024 * 1024 / sector_size };
        let type_uuid = partition_type_uuid(&part.part_type);
        // Set the GPT LegacyBIOSBootable attribute on the /boot partition. Several
        // U-Boot distro_bootcmd configurations only scan partitions with this bit
        // set; without it the loader silently skips the partition and drops to the
        // U-Boot prompt. The bit is harmless on configurations that ignore it.
        let attrs = if part.mountpoint == "/boot" {
            ", attrs=\"LegacyBIOSBootable\""
        } else {
            ""
        };
        script.push_str(&format!(
            "start={start}, size={size}, type={t}, name=\"{label}\"{attrs}\n",
            start = start_sector,
            size = size_sectors,
            t = type_uuid,
            label = part.label,
            attrs = attrs,
        ));
        start_sector += size_sectors;
    }

    info!("sfdisk script:\n{}", script);

    let mut child = std::process::Command::new("sfdisk")
        .arg(img)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("Failed to spawn sfdisk")?;
    child.stdin.as_mut().unwrap().write_all(script.as_bytes())?;
    let status = child.wait().context("sfdisk wait failed")?;
    if !status.success() {
        bail!("sfdisk failed with exit code {:?}", status.code());
    }
    Ok(())
}

fn partition_type_uuid(part_type: &str) -> &str {
    match part_type {
        "esp" => "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
        "swap" => "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F",
        _ => "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    }
}

// ── Boot partition (vfat) ─────────────────────────────────────────────────────

fn populate_boot_partition(
    workdir: &Path,
    img: &Path,
    parts: &PartitionsConfig,
    rootfs_dir: &Path,
    board: &GenericBoard,
) -> Result<()> {
    let boot_part = parts
        .parts
        .iter()
        .find(|p| p.mountpoint == "/boot")
        .context("No /boot partition in board.toml")?;

    let size_kib = boot_part.size_mib * 1024;
    let boot_img = workdir.join("boot.img");
    let boot_src = rootfs_dir.join("boot");

    // Create vfat image — remove stale file first; mkfs.vfat -C refuses to overwrite
    if boot_img.exists() {
        std::fs::remove_file(&boot_img).context("remove stale boot.img")?;
    }
    let size_str = size_kib.to_string();
    let boot_img_str = boot_img.to_str().context("Non-UTF8 boot.img path")?;
    // FAT stores the volume label uppercase (11-byte 8.3 convention). Use the board's
    // partition label uppercased so it stays in sync with generate_fstab(), which
    // uppercases vfat LABEL= entries — a case mismatch makes /boot fail to mount and
    // silently strands apk kernel upgrades on a stale partition. Byte-safe truncation
    // (not chars().take) so a multi-byte UTF-8 label isn't split mid-codepoint and
    // desynced from the on-disk label.
    let fat_label: String = crate::rootfs::truncate_fat_label(&boot_part.label);
    // Force FAT32 with a 1 KiB cluster. Default auto-detection picks FAT16 for
    // partitions under ~260 MiB, and older U-Boot FAT drivers handle FAT32 more
    // reliably than FAT16 (especially wrt. long filenames / extlinux subdirs).
    // The explicit `-s 2` (2 sectors/cluster = 1 KiB) keeps the cluster count
    // above FAT32's 65525 minimum: at default `-s 8` on a 128 MiB partition
    // mkfs.vfat produces ~32 K clusters, which is below the spec and causes some
    // U-Boot FAT drivers (and fsck.vfat on verify) to reject the filesystem.
    // 1 KiB clusters → ~131 K clusters, safely inside FAT32 range.
    run(
        "mkfs.vfat",
        &["-F", "32", "-s", "2", "-n", &fat_label, "-C", boot_img_str, size_str.as_str()],
        None,
    )
    .context("mkfs.vfat failed")?;

    // Hard-fail when /boot in the staging rootfs is missing or empty. Prior to this
    // check populate_boot_partition silently produced a populated-only-with-DTB FAT
    // image: U-Boot loaded extlinux.conf successfully, then refused to boot the LABEL
    // with "no kernel" because vmlinuz-<board> wasn't on the partition. The build
    // reported success, the flashed board sat at the U-Boot prompt. Convert the
    // silent gap into an explicit pre-flight: vmlinuz, initramfs, and the
    // extlinux.conf path that U-Boot's pxe_utils consults must all exist on the host
    // staging tree before mcopy runs.
    if !boot_src.exists() {
        bail!(
            "Rootfs has no /boot directory at {} — image cannot boot. \
             Check that install_kernel and mkinitfs both ran successfully.",
            boot_src.display()
        );
    }
    let vmlinuz_src = boot_src.join(format!("vmlinuz-{}", board.name()));
    if !vmlinuz_src.exists() {
        bail!(
            "Kernel image missing at {} — extlinux.conf's KERNEL line will fail in \
             U-Boot. Verify install_kernel placed vmlinuz-{} in the rootfs /boot.",
            vmlinuz_src.display(),
            board.name()
        );
    }
    let initramfs_src = boot_src.join(format!("initramfs-{}", board.name()));
    if !initramfs_src.exists() {
        bail!(
            "Initramfs missing at {} — extlinux.conf's INITRD line will fail in \
             U-Boot. Check that mkinitfs ran inside the chroot and produced \
             initramfs-{}.",
            initramfs_src.display(),
            board.name()
        );
    }
    let extlinux_conf = boot_src.join("extlinux/extlinux.conf");
    if !extlinux_conf.exists() {
        bail!(
            "extlinux.conf missing at {} — U-Boot pxe_utils will refuse to boot \
             without a config file on the FAT partition. Check write_extlinux_conf.",
            extlinux_conf.display()
        );
    }

    // Copy top-level files only (vmlinuz-*, initramfs-*, etc.) — skip subdirs
    for entry in std::fs::read_dir(&boot_src).context("read boot dir")? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let name = entry.file_name().to_string_lossy().to_string();
            let src_str = entry.path().to_str().context("Non-UTF8 boot file")?.to_string();
            let dest = format!("::{}", name);
            run("mcopy", &["-i", boot_img_str, src_str.as_str(), dest.as_str()], None)
                .with_context(|| format!("mcopy failed for boot/{}", name))?;
        }
    }

    // Copy extlinux/ directory
    let extlinux_src = boot_src.join("extlinux");
    run("mmd", &["-i", boot_img_str, "::extlinux"], None).ok();
    copy_into_vfat(&boot_img, &extlinux_src, "::extlinux/")?;

    // Copy only the board-specific DTB — the full dtbs/ tree can be 100+ MiB.
    // A missing DTB is an unconditional boot failure: extlinux.conf carries an
    // `FDT /dtbs/<board>/<dts>.dtb` line and U-Boot's pxe_utils refuses to boot
    // the LABEL when the FDT path is unreachable on the FAT partition. The
    // earlier silent `info!` skip masked this — image build "succeeded" but the
    // flashed board dropped to U-Boot prompt with "Skipping ...: failed to load
    // fdt". Hard-fail with a clear message instead.
    let dts = board.dts().unwrap_or(board.name());
    let dtb_file = format!("{}.dtb", dts);
    let dtb_src = boot_src.join("dtbs").join(board.name()).join(&dtb_file);
    if !dtb_src.exists() {
        bail!(
            "Board DTB not found at {} — extlinux.conf references this path and \
             U-Boot will refuse to boot without it. Check that kernel.dtb_dir \
             (arch/arm64/boot/dts/<vendor>) actually contains '{}.dtb' after \
             the kernel build.",
            dtb_src.display(),
            dts
        );
    }
    let dtb_dir_vfat = format!("::dtbs/{}", board.name());
    run("mmd", &["-i", boot_img_str, "::dtbs"], None).ok();
    run("mmd", &["-i", boot_img_str, dtb_dir_vfat.as_str()], None).ok();
    let dest = format!("::dtbs/{}/{}", board.name(), dtb_file);
    let src_str = dtb_src.to_str().context("Non-UTF8 dtb path")?;
    run("mcopy", &["-i", boot_img_str, src_str, dest.as_str()], None)
        .with_context(|| format!("mcopy failed for {}", dtb_src.display()))?;

    // dd boot.img into image at correct offset
    let offset = partition_offset_sectors(parts, "/boot")?;
    dd_into_image(&boot_img, img, offset)?;
    Ok(())
}

fn copy_into_vfat(vfat_img: &Path, src_dir: &Path, prefix: &str) -> Result<()> {
    let vfat_str = vfat_img.to_str().context("Non-UTF8 vfat path")?;
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        // `prefix` is already an mtools-style path starting with "::" (e.g. "::extlinux/").
        // For nested dirs we must extend that prefix, not reset back to the vfat root,
        // or files in `foo/bar/` land as `::bar/…` instead of `::foo/bar/…`.
        let dest = if prefix.is_empty() {
            format!("::{}", name)
        } else {
            format!("{}{}", prefix, name)
        };

        if entry.file_type()?.is_dir() {
            run("mmd", &["-i", vfat_str, dest.as_str()], None).ok();
            let sub = format!("{}/", dest);
            copy_into_vfat(vfat_img, &entry.path(), &sub)?;
        } else {
            let src_str = entry
                .path()
                .to_str()
                .context("Non-UTF8 source path")?
                .to_string();
            run("mcopy", &["-i", vfat_str, src_str.as_str(), dest.as_str()], None)
                .with_context(|| format!("mcopy failed for: {}", entry.path().display()))?;
        }
    }
    Ok(())
}

// ── Rootfs partition (ext4) ───────────────────────────────────────────────────

fn populate_rootfs_partition(
    workdir: &Path,
    img: &Path,
    parts: &PartitionsConfig,
    rootfs_dir: &Path,
    fs_type: &str,
    total_mib: u32,
    rootfs_label: &str,
    user_name: Option<&str>,
) -> Result<()> {
    let rootfs_part = parts
        .parts
        .iter()
        .find(|p| p.mountpoint == "/")
        .context("No rootfs partition (mountpoint='/') in board.toml")?;

    let sector_size: u64 = 512;
    let size_blocks = if rootfs_part.size_mib == 0 {
        let total_sectors = total_mib as u64 * 1024 * 1024 / sector_size;
        let fixed_sectors: u64 = parts
            .parts
            .iter()
            .filter(|p| p.mountpoint != "/" && p.size_mib > 0)
            .map(|p| p.size_mib * 1024 * 1024 / sector_size)
            .sum();
        let gpt_tail: u64 = if parts.scheme.eq_ignore_ascii_case("gpt") { 33 } else { 0 };
        let fill_sectors = total_sectors
            .saturating_sub(parts.first_lba() + fixed_sectors + gpt_tail);
        fill_sectors / 2 // sectors → 1KiB blocks (512B sectors × 2 = 1KiB)
    } else {
        rootfs_part.size_mib * 1024
    };

    let rootfs_img = workdir.join("rootfs.img");
    if rootfs_img.exists() {
        std::fs::remove_file(&rootfs_img).context("remove stale rootfs.img")?;
    }
    let rootfs_img_str = rootfs_img.to_str().context("Non-UTF8 rootfs.img path")?;
    let rootfs_dir_str = rootfs_dir.to_str().context("Non-UTF8 rootfs dir path")?;
    let size_blocks_str = size_blocks.to_string();

    match fs_type {
        "ext4" | "ext3" | "ext2" => {
            // Some Alpine files (e.g. bbsuid) have mode 0111 — no read bit.
            // mke2fs -d fails to open them. Temporarily add read/exec, then fix
            // the ext4 inodes back to the correct mode with debugfs.
            let patches = patch_unreadable_files(rootfs_dir)?;
            crate::guard::bail_if_aborted()?;
            // -b 1024 locks block size to 1KiB so `size_blocks_str` (our KiB count) is
            // interpreted correctly; Alpine's mke2fs.conf defaults to 4096, which would
            // create a rootfs 4× too large and overflow the partition.
            // Ext4 volume label is max 16 bytes. mke2fs silently truncates longer
            // labels, which then desyncs from /etc/fstab (see truncate_ext_label in
            // src/rootfs.rs) and `root=LABEL=<full>` in extlinux.conf. Truncate here
            // so the label on disk, in fstab, and on the kernel command line are
            // byte-for-byte equal. Byte-safe (not chars().take) so multi-byte UTF-8
            // doesn't land on a half-codepoint and silently desync.
            let trunc_label: String = crate::rootfs::truncate_ext_label(rootfs_label);
            // -O ^orphan_file disables the ext4 orphan_file feature. e2fsprogs >= 1.47
            // enables it by default, but its on-disk inode sizing interacts badly with
            // a 1KiB block size + small-image + offline `-d` populate: the kernel mount
            // path checks the orphan_file inode size against expected bounds and rejects
            // with `EXT4-fs: orphan file too big: <bytes>` → `mount failed`. The feature
            // is a perf optimization for parallel unlink, not load-bearing for boot;
            // dropping it makes the image mountable on every kernel that supports ext4.
            let result = run(
                "mke2fs",
                &[
                    "-t",
                    fs_type,
                    "-b",
                    "1024",
                    "-O",
                    "^orphan_file",
                    "-L",
                    trunc_label.as_str(),
                    "-d",
                    rootfs_dir_str,
                    rootfs_img_str,
                    size_blocks_str.as_str(),
                ],
                None,
            );
            restore_host_modes(&patches);
            result.context("mke2fs -d failed")?;
            restore_image_modes(&rootfs_img, rootfs_dir, &patches)
                .context("debugfs mode restore failed")?;
            // Reset every inode in the image to root:root. mke2fs -d reads the host
            // staging tree and stamps the *host* uid/gid (typically the non-root
            // builder, e.g. 1000:1000) into the ext4 inode table. On the target
            // that breaks three load-bearing things simultaneously:
            //   1. setuid binaries (/bin/busybox, /usr/bin/doas, /usr/bin/sudo,
            //      /bin/mount, /sbin/bbsuid) — the setuid bit grants EUID=owner,
            //      and owner=1000 means no root escalation. `doas <cmd>` silently
            //      runs as the unprivileged host-builder UID mapped to whoever
            //      happens to exist at UID 1000 on the target (usually the admin
            //      user we just created). Privilege escalation is completely
            //      broken — tool looks like it "works" but never actually elevates.
            //   2. ownership checks in login/PAM/sshd — /etc/shadow not owned by
            //      root, /etc/ssh/sshd_config not owned by root. Alpine's login
            //      pam stack warns about bad ownership and some PAM modules fail
            //      closed.
            //   3. service files under /etc/init.d/ not root-owned — OpenRC's
            //      `rc` refuses to execute an init script that's world-writable
            //      or owned by a non-root user when RC_VERBOSE is on; under
            //      default settings it silently skips them.
            // We sif uid/gid=0 on every inode, then chown_user_home_in_image
            // runs after and overrides the /home/<user>/ subtree back to the
            // real user's uid/gid.
            chown_image_to_root(&rootfs_img, rootfs_dir)
                .context("debugfs chown-to-root failed")?;
            // Restore non-zero ownership recorded by apk DB (e.g. shadow gid=42
            // on /usr/sbin/unix_chkpwd, wheel gid=10 on /usr/bin/crontab).
            // chown_image_to_root just flattened everything to 0:0; PAM/login
            // refuse to honour setgid binaries whose gid no longer matches the
            // group that holds /etc/shadow read access. Mode bits are also
            // re-applied here as a belt-and-braces measure in case mke2fs -d
            // didn't preserve a host-side chmod (some e2fsprogs versions
            // mishandle suid bits when the host process can't satisfy
            // CAP_FSETID for non-owned uid mappings).
            apply_apk_overrides_in_image(&rootfs_img, rootfs_dir)
                .context("debugfs apply apk-DB ownership/mode overrides")?;
            // Fix ownership of /home/<user> inside the ext4 image. See the comment
            // in create_image() for the full rationale — short version: host UID
            // leaks into target inodes, breaks sshd StrictModes + write perms.
            if let Some(name) = user_name {
                chown_user_home_in_image(&rootfs_img, rootfs_dir, name)
                    .context("debugfs chown of /home failed")?;
            }
        }
        other => bail!(
            "rootfs_type '{}' not supported for offline creation. Use ext4.",
            other
        ),
    }

    let offset = partition_offset_sectors(parts, "/")?;
    dd_into_image(&rootfs_img, img, offset)?;
    Ok(())
}

// ── Permission patching for mke2fs -d ────────────────────────────────────────

/// Walk rootfs, temporarily add read bits to files mke2fs can't open.
/// Returns (path, original_mode) for each patched entry.
fn patch_unreadable_files(rootfs: &Path) -> Result<Vec<(PathBuf, u32)>> {
    let mut patches = Vec::new();
    let mut stack = vec![rootfs.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("read_dir {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("symlink_metadata {}", path.display()))?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let mode = meta.permissions().mode();
            if meta.is_dir() {
                let need = mode | 0o500; // owner r+x to list and traverse
                if need != mode {
                    patches.push((path.clone(), mode));
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(need))?;
                }
                stack.push(path);
            } else {
                let need = mode | 0o400; // owner read
                if need != mode {
                    patches.push((path.clone(), mode));
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(need))?;
                }
            }
        }
    }
    Ok(patches)
}

/// Restore original permissions on the host filesystem (best-effort, no error).
fn restore_host_modes(patches: &[(PathBuf, u32)]) {
    for (path, mode) in patches {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode));
    }
}

/// Rewrite uid/gid on every inode under `/home/<user>/` inside the ext4 image so
/// the account created by create_user_direct (src/rootfs.rs) actually owns its
/// home directory on the booted target. Without this, mke2fs -d preserves the
/// host build-user's UID/GID on the inodes (host runs as e.g. 1000; inside the
/// image that UID may belong to a different account or to nobody at all), which
/// breaks two things that both read like "SSH login suddenly stopped working":
///   1. User cannot write /home/<user>/.foo — shell rc files, history, tmp.
///   2. sshd with StrictModes=yes (Alpine default) rejects
///      /home/<user>/.ssh/authorized_keys because the file is not owned by the
///      user trying to log in. The error is silent client-side and only shows
///      up in /var/log/messages as "Authentication refused: bad ownership".
///
/// We resolve the target UID/GID by parsing the rootfs's /etc/passwd: that file
/// was appended by create_user_direct with the same UID we want baked into the
/// inodes — keeping the two in sync avoids hard-coding 1000.
fn chown_user_home_in_image(image: &Path, rootfs_dir: &Path, username: &str) -> Result<()> {
    let passwd_path = rootfs_dir.join("etc/passwd");
    let passwd = std::fs::read_to_string(&passwd_path)
        .with_context(|| format!("read {}", passwd_path.display()))?;
    let (uid, gid) = passwd
        .lines()
        .find_map(|line| {
            let mut f = line.split(':');
            let name = f.next()?;
            if name != username {
                return None;
            }
            let _x = f.next()?; // password placeholder
            let uid = f.next()?.parse::<u32>().ok()?;
            let gid = f.next()?.parse::<u32>().ok()?;
            Some((uid, gid))
        })
        .with_context(|| format!("user '{}' not in {}", username, passwd_path.display()))?;
    // Username looked sane enough to reach here. Reject pathological values anyway
    // so a malicious config can't inject debugfs commands via a user name with
    // embedded newlines / quotes / spaces.
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("refusing to chown: user name '{}' has non-portable chars", username);
    }
    let home = rootfs_dir.join(format!("home/{}", username));
    if !home.exists() {
        return Ok(());
    }
    // Collect target inode paths (image-relative, i.e. "/home/user/.bashrc") by
    // walking the on-host staging tree. Symlinks are followed only for
    // descent decisions via symlink_metadata() so we don't chown the target of a
    // stray symlink, but we do chown the symlink's own inode (lchown semantics).
    let mut cmds = String::new();
    let mut stack = vec![home.clone()];
    while let Some(dir) = stack.pop() {
        // chown the dir itself
        let rel = dir.strip_prefix(rootfs_dir).unwrap();
        let img_path = format!("/{}", rel.to_string_lossy());
        cmds.push_str(&format!("sif \"{}\" uid {}\n", img_path, uid));
        cmds.push_str(&format!("sif \"{}\" gid {}\n", img_path, gid));
        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("read_dir {}", dir.display()))?
        {
            let entry = entry?;
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p)
                .with_context(|| format!("lstat {}", p.display()))?;
            let rel = p.strip_prefix(rootfs_dir).unwrap();
            let img_path = format!("/{}", rel.to_string_lossy());
            cmds.push_str(&format!("sif \"{}\" uid {}\n", img_path, uid));
            cmds.push_str(&format!("sif \"{}\" gid {}\n", img_path, gid));
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(p);
            }
        }
    }
    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let mut child = std::process::Command::new("debugfs")
        .args(["-w", img_str, "-f", "/dev/stdin"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn debugfs for chown")?;
    child.stdin.as_mut().unwrap().write_all(cmds.as_bytes())?;
    let out = child.wait_with_output().context("debugfs chown wait")?;
    if !out.status.success() {
        bail!(
            "debugfs chown failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Walk the whole staging rootfs and issue `sif <path> uid 0` + `sif <path> gid 0`
/// for every inode, resetting ownership to root:root inside the ext4 image. The
/// caller must run the /home/<user> override AFTER this so the user's home keeps
/// the account uid/gid.
///
/// Skips symlinks to avoid chasing broken links (debugfs `sif` takes the symlink's
/// own inode via namei; we just don't recurse into symlinked dirs). Mtab entries
/// that don't exist on disk (e.g. `/proc`, `/sys`) aren't in the staging tree so
/// they're naturally skipped.
fn chown_image_to_root(image: &Path, rootfs_dir: &Path) -> Result<()> {
    use std::io::BufWriter;
    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let mut child = std::process::Command::new("debugfs")
        .args(["-w", img_str, "-f", "/dev/stdin"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn debugfs for root chown")?;
    {
        let mut w = BufWriter::new(child.stdin.take().unwrap());
        // Root dir itself — not enumerated by the walk below.
        writeln!(w, "sif / uid 0")?;
        writeln!(w, "sif / gid 0")?;
        let mut stack = vec![rootfs_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)
                .with_context(|| format!("read_dir {}", dir.display()))?
            {
                let entry = entry?;
                let p = entry.path();
                let meta = std::fs::symlink_metadata(&p)
                    .with_context(|| format!("lstat {}", p.display()))?;
                let rel = p.strip_prefix(rootfs_dir).unwrap();
                let img_path = format!("/{}", rel.to_string_lossy());
                writeln!(w, "sif \"{}\" uid 0", img_path)?;
                writeln!(w, "sif \"{}\" gid 0", img_path)?;
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    stack.push(p);
                }
            }
        }
    }
    let out = child.wait_with_output().context("debugfs root-chown wait")?;
    if !out.status.success() {
        bail!(
            "debugfs chown-to-root failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Re-apply apk-DB-recorded ownership (and mode permission bits) to inodes
/// inside the ext4 image. Runs AFTER `chown_image_to_root` (which sif's every
/// inode to 0:0) so the small set of files that need a non-zero gid (shadow
/// 42, wheel 10, …) get their correct ownership back.
///
/// `set_inode_field <path> mode <oct>` with the apk's 12-bit permission word
/// would zero the S_IFREG/S_IFDIR file-type bits in i_mode and corrupt the
/// inode. Use the `set_inode_field <path> i_mode` form is identical — there
/// is no debugfs command that masks-and-merges. Instead we OR the file-type
/// in by reading the existing mode out of the staging tree (which mirrors
/// the on-disk inode for everything we care about: regular files vs. dirs).
/// For directories the apk override is rare enough we accept reading the
/// host mode bits.
fn apply_apk_overrides_in_image(image: &Path, rootfs_dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let overrides = crate::rootfs::parse_apk_overrides(rootfs_dir)?;
    if overrides.is_empty() {
        return Ok(());
    }
    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let mut script = String::new();
    let mut count = 0usize;
    for (rel, uid, gid, mode) in &overrides {
        let host_path = rootfs_dir.join(rel);
        let meta = match std::fs::symlink_metadata(&host_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let img_path = format!("/{}", rel);
        // Always restore uid/gid (cheap, idempotent vs chown_image_to_root).
        script.push_str(&format!("sif \"{}\" uid {}\n", img_path, uid));
        script.push_str(&format!("sif \"{}\" gid {}\n", img_path, gid));
        // i_mode = (host_type_bits & 0o170000) | apk_mode_perms
        let host_mode = meta.permissions().mode();
        let type_bits = host_mode & 0o170000;
        let full_mode = type_bits | (mode & 0o7777);
        script.push_str(&format!(
            "set_inode_field \"{}\" mode 0x{:04x}\n",
            img_path, full_mode
        ));
        count += 1;
    }
    if count == 0 {
        return Ok(());
    }
    let mut child = std::process::Command::new("debugfs")
        .args(["-w", img_str, "-f", "/dev/stdin"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn debugfs for apk-overrides")?;
    child.stdin.as_mut().unwrap().write_all(script.as_bytes())?;
    let out = child.wait_with_output().context("debugfs apk-overrides wait")?;
    if !out.status.success() {
        bail!(
            "debugfs apk-overrides failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Use debugfs to write correct modes back into the ext4 image inodes.
fn restore_image_modes(image: &Path, rootfs_dir: &Path, patches: &[(PathBuf, u32)]) -> Result<()> {
    if patches.is_empty() {
        return Ok(());
    }
    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let mut cmds = String::new();
    for (host_path, original_mode) in patches {
        let rel = host_path
            .strip_prefix(rootfs_dir)
            .with_context(|| format!("path not under rootfs: {}", host_path.display()))?;
        let img_path = format!("/{}", rel.to_string_lossy());
        cmds.push_str(&format!("set_inode_field {} mode 0x{:04x}\n", img_path, original_mode));
    }
    let mut child = std::process::Command::new("debugfs")
        .args(["-w", img_str, "-f", "/dev/stdin"])
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("Failed to spawn debugfs (install e2fsprogs)")?;
    child.stdin.as_mut().unwrap().write_all(cmds.as_bytes())?;
    let output = child.wait_with_output().context("debugfs wait failed")?;
    if !output.status.success() {
        bail!("debugfs failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}

// ── Shared helpers ────────────────────────────────────────────────────────────

fn dd_into_image(src: &Path, img: &Path, offset_sectors: u64) -> Result<()> {
    let if_arg = format!("if={}", src.display());
    let of_arg = format!("of={}", img.display());
    let seek_arg = format!("seek={}", offset_sectors);
    run(
        "dd",
        &[if_arg.as_str(), of_arg.as_str(), seek_arg.as_str(), "conv=notrunc"],
        None,
    )
    .with_context(|| {
        format!(
            "dd {} -> {} at sector {} failed",
            src.display(),
            img.display(),
            offset_sectors
        )
    })?;
    Ok(())
}

/// Starting LBA (512B sectors) for the partition at `mountpoint`.
fn partition_offset_sectors(parts: &PartitionsConfig, mountpoint: &str) -> Result<u64> {
    let sector_size: u64 = 512;
    let mut current: u64 = parts.first_lba();
    for part in &parts.parts {
        if part.mountpoint == mountpoint {
            return Ok(current);
        }
        if part.size_mib == 0 {
            bail!("fill partition before target '{}' — reorder partitions", mountpoint);
        }
        current += part.size_mib * 1024 * 1024 / sector_size;
    }
    bail!("Partition '{}' not found in board partition list", mountpoint)
}
