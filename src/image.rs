use anyhow::{bail, Context, Result};
use log::info;
use std::io::Write;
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
    populate_boot_partition(workdir, &img_path, &parts, rootfs_dir)?;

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
    run("xz", &["-9", "-T0", img_str], None).context("xz compression failed")?;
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
        script.push_str("first-lba: 2048\n");
    }

    let sector_size: u64 = 512;
    let total_sectors = total_mib as u64 * 1024 * 1024 / sector_size;
    let mut start_sector: u64 = 2048;

    // How much space goes to the fill partition?
    let fixed_sectors: u64 = parts
        .parts
        .iter()
        .filter(|p| p.size_mib > 0)
        .map(|p| p.size_mib * 1024 * 1024 / sector_size)
        .sum();
    let fill_sectors = total_sectors.saturating_sub(start_sector + fixed_sectors);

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
) -> Result<()> {
    let boot_part = parts
        .parts
        .iter()
        .find(|p| p.mountpoint == "/boot")
        .context("No /boot partition in board.toml")?;

    let size_kib = boot_part.size_mib * 1024;
    let boot_img = workdir.join("boot.img");
    let boot_src = rootfs_dir.join("boot");

    // Create vfat image
    let size_str = size_kib.to_string();
    let boot_img_str = boot_img.to_str().context("Non-UTF8 boot.img path")?;
    run("mkfs.vfat", &["-n", "BOOT", "-C", boot_img_str, size_str.as_str()], None)
        .context("mkfs.vfat failed")?;

    if boot_src.exists() {
        copy_into_vfat(&boot_img, &boot_src, "")?;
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

    let boot_mib: u64 = parts
        .parts
        .iter()
        .filter(|p| p.mountpoint != "/")
        .map(|p| p.size_mib)
        .sum();
    let size_mib = if rootfs_part.size_mib == 0 {
        (total_mib as u64).saturating_sub(boot_mib).saturating_sub(2)
    } else {
        rootfs_part.size_mib
    };
    let size_blocks = size_mib * 1024; // 1KiB blocks

    let rootfs_img = workdir.join("rootfs.img");
    let rootfs_img_str = rootfs_img.to_str().context("Non-UTF8 rootfs.img path")?;
    let rootfs_dir_str = rootfs_dir.to_str().context("Non-UTF8 rootfs dir path")?;
    let size_blocks_str = size_blocks.to_string();

    match fs_type {
        "ext4" | "ext3" | "ext2" => {
            run(
                "mke2fs",
                &[
                    "-t",
                    fs_type,
                    "-L",
                    "rootfs",
                    "-d",
                    rootfs_dir_str,
                    rootfs_img_str,
                    size_blocks_str.as_str(),
                ],
                None,
            )
            .context("mke2fs -d failed")?;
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
    let mut current: u64 = 2048;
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
