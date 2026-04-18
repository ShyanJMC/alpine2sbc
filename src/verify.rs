use anyhow::{Context, Result};
use log::{info, warn};
use std::io::Read;
use std::path::Path;

// ── Verification report ───────────────────────────────────────────────────────

pub struct VerifyReport {
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl VerifyReport {
    fn new() -> Self { VerifyReport { errors: vec![], warnings: vec![] } }
    fn error(&mut self, msg: impl Into<String>) { self.errors.push(msg.into()); }
    fn warn(&mut self, msg: impl Into<String>) { self.warnings.push(msg.into()); }
    pub fn is_ok(&self) -> bool { self.errors.is_empty() }

    pub fn emit(&self) {
        for w in &self.warnings { warn!("VERIFY: {}", w); }
        for e in &self.errors   { log::error!("VERIFY: {}", e); }
    }

    pub fn into_result(self) -> Result<()> {
        self.emit();
        if !self.errors.is_empty() {
            anyhow::bail!(
                "Image verification failed with {} error(s):\n{}",
                self.errors.len(),
                self.errors.iter().map(|e| format!("  - {}", e)).collect::<Vec<_>>().join("\n")
            );
        }
        Ok(())
    }
}

// ── Layer 1: logical verification on rootfs dir ───────────────────────────────

pub fn verify_rootfs(
    rootfs: &Path,
    board_name: &str,
    kernel_version: &str,
    dts_name: Option<&str>,
    image_size_mib: u32,
) -> Result<VerifyReport> {
    info!("Verifying rootfs (logical layer)…");
    let mut r = VerifyReport::new();

    // vmlinuz
    let vmlinuz = rootfs.join(format!("boot/vmlinuz-{}", board_name));
    if !vmlinuz.exists() {
        r.error(format!("Missing boot/vmlinuz-{}", board_name));
    } else if let Ok(bytes) = read_bytes(&vmlinuz, 0x40) {
        // ARM64 kernel magic: "MZ" at offset 0, "ARM\x64" at offset 0x38
        let has_mz = bytes.get(0..2) == Some(b"MZ");
        let has_arm64 = bytes.get(0x38..0x3c) == Some(b"ARMd");
        if !has_mz || !has_arm64 {
            r.error(format!("boot/vmlinuz-{} does not have valid ARM64 magic", board_name));
        }
    }

    // DTB
    if let Some(dts) = dts_name {
        let dtb = rootfs.join(format!("boot/dtbs/{}/{}.dtb", board_name, dts));
        if !dtb.exists() {
            r.error(format!("Missing DTB: boot/dtbs/{}/{}.dtb", board_name, dts));
        } else if let Ok(bytes) = read_bytes(&dtb, 4) {
            let magic = [0xd0, 0x0d, 0xfe, 0xed];
            if bytes.as_slice() != &magic {
                r.error(format!("DTB has invalid magic: boot/dtbs/{}/{}.dtb", board_name, dts));
            }
        }
    }

    // initramfs
    let initramfs = rootfs.join(format!("boot/initramfs-{}", board_name));
    if !initramfs.exists() {
        r.error(format!("Missing boot/initramfs-{}", board_name));
    } else {
        let size = std::fs::metadata(&initramfs).map(|m| m.len()).unwrap_or(0);
        if size < 512 * 1024 {
            r.warn(format!("initramfs-{} is very small ({} bytes) — may be incomplete", board_name, size));
        }
    }

    // extlinux.conf
    let extlinux = rootfs.join("boot/extlinux/extlinux.conf");
    if !extlinux.exists() {
        r.error("Missing boot/extlinux/extlinux.conf");
    } else {
        verify_extlinux_paths(&extlinux, rootfs, &mut r);
    }

    // modules.dep
    let modules_dep = rootfs.join(format!("lib/modules/{}/modules.dep", kernel_version));
    if !modules_dep.exists() {
        r.warn(format!("lib/modules/{}/modules.dep not found — depmod may not have run", kernel_version));
    }

    // Essential binaries/files
    for rel in &["bin/busybox", "sbin/openrc", "etc/inittab", "etc/hostname",
                 "etc/fstab", "etc/apk/repositories"] {
        if !rootfs.join(rel).exists() {
            r.error(format!("Missing essential file: {}", rel));
        }
    }

    // Inode estimate
    check_inode_estimate(rootfs, image_size_mib, &mut r);

    Ok(r)
}

fn verify_extlinux_paths(extlinux: &Path, rootfs: &Path, r: &mut VerifyReport) {
    let content = match std::fs::read_to_string(extlinux) {
        Ok(c) => c,
        Err(_) => { r.error("Cannot read extlinux.conf"); return; }
    };
    for line in content.lines() {
        let t = line.trim();
        for prefix in &["KERNEL ", "INITRD ", "FDT "] {
            if let Some(path_str) = t.strip_prefix(prefix) {
                let p = path_str.trim().trim_start_matches('/');
                if !rootfs.join(p).exists() {
                    r.error(format!("extlinux.conf references missing file: /{}", p));
                }
            }
        }
    }
}

fn check_inode_estimate(rootfs: &Path, image_size_mib: u32, r: &mut VerifyReport) {
    let file_count = count_files(rootfs).unwrap_or(0);
    // mke2fs default: ~1 inode per 16KB of rootfs space
    let rootfs_mib = image_size_mib.saturating_sub(256); // rough: subtract boot + overhead
    let estimated_inodes = (rootfs_mib as u64 * 1024 * 1024) / (16 * 1024);
    if estimated_inodes > 0 && file_count * 100 / estimated_inodes > 80 {
        r.warn(format!(
            "Inode usage may exceed 80%: {} files, ~{} inodes estimated",
            file_count, estimated_inodes
        ));
    }
}

fn count_files(dir: &Path) -> Result<u64> {
    let mut count = 0u64;
    for entry in walkdir_simple(dir)? { let _ = entry; count += 1; }
    Ok(count)
}

fn walkdir_simple(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    let mut out = vec![];
    if !dir.is_dir() { return Ok(out); }
    for e in std::fs::read_dir(dir).context("readdir")?.flatten() {
        let ty = e.file_type()?;
        if ty.is_dir() {
            out.extend(walkdir_simple(&e.path())?);
        } else {
            out.push(e);
        }
    }
    Ok(out)
}

fn read_bytes(path: &Path, n: usize) -> Result<Vec<u8>> {
    let mut f = std::fs::File::open(path).context("open")?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
    Ok(buf)
}

// ── Layer 2: structural verification on the raw .img ─────────────────────────

pub fn verify_image(
    image_path: &Path,
    board_name: &str,
    uboot_offset_kib: u64,
    expected_size_mib: u32,
    soc_family: &str,
) -> Result<VerifyReport> {
    info!("Verifying image structure (structural layer)…");
    let mut r = VerifyReport::new();

    // Image size
    let actual_size = std::fs::metadata(image_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let expected_bytes = expected_size_mib as u64 * 1024 * 1024;
    if actual_size < expected_bytes {
        r.error(format!(
            "Image truncated: expected {} bytes, got {}",
            expected_bytes, actual_size
        ));
    }

    // sfdisk --verify
    match crate::cmd::run("sfdisk", &["--verify", image_path.to_str().unwrap_or("")], None) {
        Ok(_) => {}
        Err(e) => r.error(format!("sfdisk --verify failed: {}", e)),
    }

    // sfdisk --json to check partition count/types
    match crate::cmd::run("sfdisk", &["--json", image_path.to_str().unwrap_or("")], None) {
        Ok(json) => verify_sfdisk_json(&json, &mut r),
        Err(e)   => r.warn(format!("sfdisk --json failed: {}", e)),
    }

    // U-Boot magic at offset
    let uboot_offset_bytes = uboot_offset_kib * 1024;
    if let Ok(bytes) = read_bytes_at(image_path, uboot_offset_bytes, 4) {
        let magic_ok = match soc_family {
            s if s.starts_with("rockchip") => {
                bytes == b"RKSD" || bytes == b"RKBO"
            }
            _ => true, // unknown SoC — skip magic check
        };
        if !magic_ok {
            r.error(format!(
                "No valid U-Boot magic at offset {} KiB (found {:?})",
                uboot_offset_kib, bytes
            ));
        }
    }

    // FAT signature on boot partition (first partition, after GPT header at 1 MiB by default)
    // Check BPB signature at bytes 510-511 of the partition
    let boot_part_offset = 32 * 1024 * 1024u64; // 32 MiB default first partition start
    if let Ok(bytes) = read_bytes_at(image_path, boot_part_offset + 510, 2) {
        if bytes != [0x55, 0xaa] {
            r.warn("Boot partition may not have valid FAT signature (0x55AA)");
        }
    }

    // ext4 superblock magic on rootfs partition
    // rootfs is after boot (128 MiB) + first partition start (32 MiB)
    let rootfs_offset = boot_part_offset + 128 * 1024 * 1024;
    // ext4 superblock is at 1024 bytes into the partition, magic at offset 56
    if let Ok(bytes) = read_bytes_at(image_path, rootfs_offset + 1024 + 56, 2) {
        if bytes != [0x53, 0xef] {
            r.warn("Rootfs partition may not have valid ext4 superblock magic (0x53EF)");
        }
    }

    // e2fsck on rootfs partition
    let rootfs_offset_sectors = rootfs_offset / 512;
    let e2fsck_result = crate::cmd::run(
        "e2fsck",
        &[
            "-n", "-f",
            &format!("-E"),
            &format!("offset={}", rootfs_offset),
            image_path.to_str().unwrap_or(""),
        ],
        None,
    );
    match e2fsck_result {
        Ok(_) => {}
        Err(e) => {
            // e2fsck returns 1 for correctable errors, 0 for clean
            let msg = e.to_string();
            if msg.contains("clean") {
                // clean despite non-zero exit — OK
            } else {
                r.warn(format!("e2fsck reported issues on rootfs partition: {}", msg));
            }
        }
    }
    let _ = rootfs_offset_sectors; // suppress unused warning

    Ok(r)
}

fn verify_sfdisk_json(json: &str, r: &mut VerifyReport) {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => { r.warn("Cannot parse sfdisk --json output"); return; }
    };
    let parts = match v.pointer("/partitiontable/partitions").and_then(|p| p.as_array()) {
        Some(p) => p,
        None    => { r.warn("No partitions found in sfdisk output"); return; }
    };
    if parts.len() < 2 {
        r.error(format!("Expected at least 2 partitions, found {}", parts.len()));
    }
}

fn read_bytes_at(path: &Path, offset: u64, n: usize) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).context("open image")?;
    f.seek(SeekFrom::Start(offset)).context("seek")?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
    Ok(buf)
}
