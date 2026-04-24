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
    let size_arg = format!("{}M", size_mib);
    let img_str = img_path.to_str().context("Non-UTF8 image path")?;
    run("truncate", &["-s", size_arg.as_str(), img_str], None).context("truncate failed")?;

    // 2. Write partition table
    write_partition_table(&img_path, &parts, size_mib)?;

    // 3. Populate boot partition (vfat)
    populate_boot_partition(workdir, &img_path, &parts, rootfs_dir, board)?;

    // 4. Populate rootfs partition
    populate_rootfs_partition(
        workdir,
        &img_path,
        &parts,
        rootfs_dir,
        config.image.rootfs_type.as_str(),
        size_mib,
    )?;

    // 5. Write U-Boot blobs
    board.write_bootloader(&img_path, uboot_blobs).context("Failed to write bootloader")?;

    // 6. Compress
    info!("Compressing image with xz…");
    run("xz", &["-9", "-T0", "-k", "-f", img_str], None).context("xz compression failed")?;
    let xz_path = PathBuf::from(format!("{}.xz", img_path.display()));

    // 7. SHA-256
    let sha = sha256_file(&xz_path)?;
    let xz_name = xz_path.file_name().unwrap().to_string_lossy();
    let sha_path = PathBuf::from(format!("{}.sha256", xz_path.display()));
    std::fs::write(&sha_path, format!("{}  {}\n", sha, xz_name))
        .context("Failed to write .sha256 file")?;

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
        script.push_str(&format!(
            "start={start}, size={size}, type={t}, name=\"{label}\"\n",
            start = start_sector,
            size = size_sectors,
            t = type_uuid,
            label = part.label,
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
    // FAT stores the volume label uppercase (11-char 8.3 convention). Use the board's
    // partition label uppercased so it stays in sync with generate_fstab(), which
    // uppercases vfat LABEL= entries — a case mismatch makes /boot fail to mount and
    // silently strands apk kernel upgrades on a stale partition.
    let fat_label: String = boot_part
        .label
        .to_ascii_uppercase()
        .chars()
        .take(11)
        .collect();
    run("mkfs.vfat", &["-n", &fat_label, "-C", boot_img_str, size_str.as_str()], None)
        .context("mkfs.vfat failed")?;

    if boot_src.exists() {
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
        if extlinux_src.exists() {
            run("mmd", &["-i", boot_img_str, "::extlinux"], None).ok();
            copy_into_vfat(&boot_img, &extlinux_src, "::extlinux/")?;
        }

        // Copy only the board-specific DTB — the full dtbs/ tree can be 100+ MiB
        let dts = board.dts().unwrap_or(board.name());
        let dtb_file = format!("{}.dtb", dts);
        let dtb_src = boot_src.join("dtbs").join(board.name()).join(&dtb_file);
        if dtb_src.exists() {
            let dtb_dir_vfat = format!("::dtbs/{}", board.name());
            run("mmd", &["-i", boot_img_str, "::dtbs"], None).ok();
            run("mmd", &["-i", boot_img_str, dtb_dir_vfat.as_str()], None).ok();
            let dest = format!("::dtbs/{}/{}", board.name(), dtb_file);
            let src_str = dtb_src.to_str().context("Non-UTF8 dtb path")?;
            run("mcopy", &["-i", boot_img_str, src_str, dest.as_str()], None)
                .with_context(|| format!("mcopy failed for {}", dtb_src.display()))?;
        } else {
            info!("Board DTB not found at {} — skipping vfat DTB copy", dtb_src.display());
        }
    }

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
        let dest = if prefix.is_empty() {
            format!("::{}", name)
        } else {
            format!("{}{}", prefix, name)
        };

        if entry.file_type()?.is_dir() {
            let mkdir_dest = format!("::{}", name);
            run("mmd", &["-i", vfat_str, mkdir_dest.as_str()], None).ok();
            let sub = format!("::{}/", name);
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
            // -b 1024 locks block size to 1KiB so `size_blocks_str` (our KiB count) is
            // interpreted correctly; Alpine's mke2fs.conf defaults to 4096, which would
            // create a rootfs 4× too large and overflow the partition.
            let result = run(
                "mke2fs",
                &[
                    "-t",
                    fs_type,
                    "-b",
                    "1024",
                    "-L",
                    "rootfs",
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
