// SPDX-License-Identifier: AGPL-3.0-or-later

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
    #[allow(dead_code)]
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
    expected_consoles: &[&str],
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

    // Boot-chain wiring: PID 1 → busybox → /etc/inittab → openrc runlevels.
    //
    // Each link in this chain has failed at least once on this codebase, with
    // the symptoms ranging from "kernel panic — no working init" to "login:
    // appears with zero services started". Failure modes silenced by ordinary
    // file-existence checks:
    //   * /sbin/init replaced by an apk upgrade with something other than the
    //     busybox symlink → kernel falls through to "no working init".
    //   * /etc/inittab missing the openrc lines (e.g. someone edits the
    //     write_inittab template and drops a line) → busybox-init falls back
    //     to its hardcoded default (askfirst /bin/sh + getty) → "directly to
    //     login screen, openrc never ran" — exactly the perceived symptom.
    //   * /etc/runlevels/{sysinit,boot,default} dir empty → openrc command
    //     succeeds but starts nothing — networking, sshd, firewall all silent.
    verify_boot_chain(rootfs, &mut r);

    // First-boot service symlink. If the rootfs ships /etc/init.d/firstboot
    // and /usr/local/sbin/firstboot.sh but the runlevel symlink is missing
    // (e.g. apk reset /etc/runlevels during a hook), the rootfs partition
    // never resizes past its build-time 2 GiB and the GPT backup-header
    // repair never runs. Silent failure on the booted board.
    //
    // Use symlink_metadata, NOT exists(): the symlink target
    // `/etc/init.d/firstboot` is an absolute path that resolves against the
    // *host* root at build time, so exists() always dereferences to a missing
    // file and reports a false positive. symlink_metadata stats the link
    // itself — exactly what install_firstboot creates.
    let firstboot_link = rootfs.join("etc/runlevels/default/firstboot");
    if firstboot_link.symlink_metadata().is_err() {
        r.error(
            "/etc/runlevels/default/firstboot symlink missing — rootfs will not auto-expand \
             on first boot and GPT backup header will stay broken",
        );
    }

    // /etc/resolv.conf populated. Empty file means apk/curl/dns inside the
    // image fail until NetworkManager or the operator writes one — the
    // configure phase always writes operator-configured nameservers + four
    // public anycasts, so an empty file here means the writer silently
    // no-op'd (e.g. config carried an empty [network.dns] *and* the public
    // fallback was disabled).
    let resolv = rootfs.join("etc/resolv.conf");
    match std::fs::metadata(&resolv) {
        Ok(m) if m.len() > 0 => {}
        Ok(_) => r.error("/etc/resolv.conf is empty — DNS will fail until manually populated"),
        Err(_) => r.error("/etc/resolv.conf missing — DNS resolution will fail"),
    }

    // securetty must list every console device the board can possibly use to
    // accept a login (busybox-login refuses root on tty NOT in securetty).
    // The build-time writer (`ensure_securetty`) takes board.console + every
    // `console=<dev>` token in extra_cmdline; verify it actually landed.
    if !expected_consoles.is_empty() {
        let securetty = rootfs.join("etc/securetty");
        match std::fs::read_to_string(&securetty) {
            Ok(content) => {
                for dev in expected_consoles {
                    let present = content.lines().any(|l| l.trim() == *dev);
                    if !present {
                        r.error(format!(
                            "/etc/securetty missing `{}` — login on this console will be refused",
                            dev
                        ));
                    }
                }
            }
            Err(_) => r.error("/etc/securetty missing — every console login will be refused"),
        }
    }

    // Inode estimate
    check_inode_estimate(rootfs, image_size_mib, &mut r);

    Ok(r)
}

fn verify_boot_chain(rootfs: &Path, r: &mut VerifyReport) {
    // /sbin/init must resolve to /bin/busybox. Two valid forms in practice:
    // a relative symlink (`../bin/busybox`) or an absolute one (`/bin/busybox`).
    // We accept either; what matters is the eventual on-disk target is the
    // busybox binary, since that's the only PID 1 we install.
    let init = rootfs.join("sbin/init");
    match std::fs::read_link(&init) {
        Ok(target) => {
            let s = target.to_string_lossy();
            let resolves_to_busybox = s.ends_with("bin/busybox") || s == "/bin/busybox";
            if !resolves_to_busybox {
                r.error(format!(
                    "/sbin/init points to '{}' instead of busybox — kernel will panic with \
                     'no working init found' or fall through to a non-functional PID 1",
                    s
                ));
            }
        }
        Err(_) => {
            // Plain file is OK only if it actually IS the busybox binary; we
            // don't try to compare bytes here. Most likely an apk regression.
            if !init.exists() {
                r.error("/sbin/init missing — kernel will panic at handover");
            } else {
                r.warn("/sbin/init is not a symlink — expected '/bin/busybox'");
            }
        }
    }

    // inittab must drive openrc through all three runlevels. Match by action
    // keyword + `openrc <runlevel>` substring so both the stock form
    // (`::sysinit:/sbin/openrc sysinit`) and our traced wrapper
    // (`::sysinit:/bin/sh -c '... /sbin/openrc sysinit ...'`) are accepted.
    let inittab = rootfs.join("etc/inittab");
    if let Ok(content) = std::fs::read_to_string(&inittab) {
        let needed: &[(&str, &str, &str)] = &[
            ("::sysinit:", "openrc sysinit", "openrc sysinit runlevel"),
            ("::wait:",    "openrc boot",    "openrc boot runlevel"),
            ("::wait:",    "openrc default", "openrc default runlevel"),
        ];
        for (action, invocation, label) in needed {
            let present = content
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.starts_with('#'))
                .any(|l| l.starts_with(action) && l.contains(invocation));
            if !present {
                r.error(format!(
                    "/etc/inittab missing line for {} (action `{}`, must invoke `{}`) — \
                     busybox-init will fall back to its hardcoded default \
                     (no openrc, no networking, no sshd)",
                    label, action, invocation
                ));
            }
        }
        // At least one getty must respawn or the box is unloggable even when
        // the rest of init is healthy.
        let has_getty = content.lines().any(|l| l.contains("respawn:/sbin/getty"));
        if !has_getty {
            r.error("/etc/inittab has no respawn:/sbin/getty line — no console login possible");
        }
    } else {
        r.error("/etc/inittab unreadable");
    }

    // openrc reads /etc/runlevels/<level>/ for which init scripts to start.
    // Empty dir → openrc command succeeds but starts nothing. Each runlevel
    // must contain at least one symlink for the chain to be meaningful.
    for level in &["sysinit", "boot", "default"] {
        let dir = rootfs.join(format!("etc/runlevels/{}", level));
        let count = std::fs::read_dir(&dir)
            .map(|it| it.flatten().count())
            .unwrap_or(0);
        if count == 0 {
            r.error(format!(
                "/etc/runlevels/{} is empty — openrc {} runlevel will start no services",
                level, level
            ));
        }
    }
}

fn verify_extlinux_paths(extlinux: &Path, rootfs: &Path, r: &mut VerifyReport) {
    let content = match std::fs::read_to_string(extlinux) {
        Ok(c) => c,
        Err(_) => { r.error("Cannot read extlinux.conf"); return; }
    };
    // KERNEL/INITRD/FDT paths in extlinux.conf are absolute from the FAT
    // partition root, which on the staging tree corresponds to `rootfs/boot/`
    // (the directory whose contents get mcopy'd into the FAT image — see
    // populate_boot_partition in src/image.rs). Resolving against `rootfs/`
    // directly would look at `rootfs/vmlinuz-…` and `rootfs/dtbs/…` — paths
    // that DO NOT exist in the staging tree — so every extlinux line would
    // report a missing-file error and abort the build before image assembly.
    // Indented LABEL bodies emitted by write_extlinux_conf get matched after
    // trim() too.
    let boot = rootfs.join("boot");
    for line in content.lines() {
        let t = line.trim();
        for prefix in &["KERNEL ", "INITRD ", "FDT "] {
            if let Some(path_str) = t.strip_prefix(prefix) {
                let p = path_str.trim().trim_start_matches('/');
                if !boot.join(p).exists() {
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
    _board_name: &str,
    uboot_offset_kib: u64,
    expected_size_mib: u32,
    soc_family: &str,
    parts: &crate::board::PartitionsConfig,
) -> Result<VerifyReport> {
    info!("Verifying image structure (structural layer)…");
    let mut r = VerifyReport::new();

    // Image size — strict.
    let actual_size = std::fs::metadata(image_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let expected_bytes = expected_size_mib as u64 * 1024 * 1024;
    if actual_size < expected_bytes {
        r.error(format!(
            "Image truncated: expected {} bytes ({} MiB), got {} bytes (short by {} bytes)",
            expected_bytes, expected_size_mib,
            actual_size,
            expected_bytes.saturating_sub(actual_size)
        ));
    }
    // Partition end must fit within image. Catches a config-time mistake where
    // sum(partition.size_mib) > image_size_mib — sfdisk would silently round
    // the last partition or fail "outside specified range" with a non-actionable
    // error. This check fires first with the exact overrun in MiB.
    let sec_size: u64 = 512;
    let mut last_end_sectors: u64 = parts.first_lba();
    for p in &parts.parts {
        if p.size_mib == 0 { break; }
        last_end_sectors += p.size_mib * 1024 * 1024 / sec_size;
    }
    let last_end_bytes = last_end_sectors * sec_size;
    if last_end_bytes > expected_bytes {
        r.error(format!(
            "Partition table overruns image: last partition ends at byte {} ({} MiB), \
             image is {} bytes ({} MiB). Increase image_size_mib or shrink partitions.",
            last_end_bytes, last_end_bytes / (1024 * 1024),
            expected_bytes, expected_size_mib,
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
        // board.toml ships `soc = "rk3588"` (or rk3399, rk3568, …), not the literal
        // string "rockchip" — the previous match arm tested `starts_with("rockchip")`
        // and silently skipped the magic check on every Rockchip board, so a
        // truncated idbloader.img (the canonical first-boot failure) sailed past
        // verification. Match both the family prefix `rk` and the explicit
        // "rockchip" alias so callers can pass either.
        //
        // Magic strings actually emitted by Rockchip's mkimage / U-Boot tools.fit:
        //   RKSD — SD card boot loader (legacy / rk3399 era)
        //   RKBO — eMMC boot loader (rk33xx)
        //   RKNS — Naneng-PHY series (rk3568, rk3588, rk3576) — what U-Boot v2024.10
        //          puts in idbloader.img for RK3588. The previous list rejected this
        //          and produced a false-positive "No valid U-Boot magic" error on
        //          every successful rk3588 build.
        //   RK35 — alternate header on some flash images
        let magic_ok = match soc_family {
            s if s.starts_with("rk") || s.starts_with("rockchip") => {
                bytes == b"RKSD" || bytes == b"RKBO" || bytes == b"RKNS" || bytes == b"RK35"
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

    // FAT + ext4 magic checks must use the actual partition offsets from
    // board.toml, not a hardcoded "32 MiB / 128 MiB" guess. The original
    // values matched no real layout we ship: rk3588 boards default to a
    // 16 MiB first-partition LBA with a 256 MiB /boot, so the FAT signature
    // check landed inside the U-Boot itb blob (always !=0x55AA → spurious
    // warn) and the ext4 magic check landed somewhere in the middle of the
    // /boot FAT (also missed → spurious warn). Worse, e2fsck ran against
    // an offset that never contained an ext4 superblock; on a real corrupted
    // rootfs the tool either errored "no valid superblock" (overwriting the
    // signal that mattered) or, if the offset happened to land on stale
    // ext4 metadata from a prior build, reported "clean" against garbage
    // and let a broken image pass verification. Compute offsets from the
    // partition layout we just wrote.
    //
    // STRICT mode: a missing magic is a HARD error, not a warning. A bad
    // magic byte = unbootable image; the build silently passing was the
    // worst of all worlds — green CI, bricked board on first flash.
    let sector_size: u64 = 512;
    let boot_part_offset = parts
        .parts
        .iter()
        .find(|p| p.mountpoint == "/boot")
        .map(|_| parts.first_lba() * sector_size)
        .unwrap_or(parts.first_lba() * sector_size);
    match read_bytes_at(image_path, boot_part_offset + 510, 2) {
        Ok(bytes) if bytes == [0x55, 0xaa] => {}
        Ok(bytes) => r.error(format!(
            "Boot partition FAT signature missing at byte offset 0x{:x} ({} dec) — \
             expected 0x55AA, got {:02x?}. Image will not boot.",
            boot_part_offset + 510,
            boot_part_offset + 510,
            bytes,
        )),
        Err(e) => r.error(format!(
            "Cannot read boot partition signature at byte offset 0x{:x}: {}",
            boot_part_offset + 510, e
        )),
    }

    // Rootfs offset = first_lba + sum of all preceding fixed partitions.
    let mut rootfs_offset_sectors: Option<u64> = None;
    let mut acc: u64 = parts.first_lba();
    for p in &parts.parts {
        if p.mountpoint == "/" {
            rootfs_offset_sectors = Some(acc);
            break;
        }
        if p.size_mib == 0 {
            // fill partition before /  → can't compute offset; bail without warn
            break;
        }
        acc += p.size_mib * 1024 * 1024 / sector_size;
    }

    if let Some(rfs_sec) = rootfs_offset_sectors {
        let rootfs_offset = rfs_sec * sector_size;
        let sb_offset = rootfs_offset + 1024 + 56;
        match read_bytes_at(image_path, sb_offset, 2) {
            Ok(bytes) if bytes == [0x53, 0xef] => {}
            Ok(bytes) => r.error(format!(
                "Rootfs ext4 superblock magic missing at byte offset 0x{:x} ({} dec) — \
                 expected 0x53EF, got {:02x?}. Rootfs partition is corrupt or unwritten.",
                sb_offset, sb_offset, bytes,
            )),
            Err(e) => r.error(format!(
                "Cannot read rootfs superblock at byte offset 0x{:x}: {}",
                sb_offset, e
            )),
        }
        // No e2fsck call here. `e2fsck -E offset=BYTES` looks plausible from the
        // mke2fs / tune2fs interface but `offset` is NOT one of e2fsck's documented
        // extended options (the valid set is ea_ver/fragcheck/journal_only/discard/
        // nodiscard/optimize_extents/no_optimize_extents/inode_count_fullmap/
        // no_inode_count_fullmap/readahead_kb/bmap2extent/unshare_blocks/fixes_only/
        // check_encoding). Calling it produced "Opción extendida desconocida: offset"
        // and a non-zero exit, which the prior code interpreted as "rootfs has
        // issues" — false positive on every build. Targeting an offset properly
        // would need `losetup -o OFFSET` (root) or `mount -o loop,offset=` (root),
        // both incompatible with the rootless design. The ext4 superblock magic
        // check above (right offset, right bytes) catches the failure mode that
        // matters: dd truncation. Anything subtler than that needs a real fsck on
        // the flashed device.
        let _ = rootfs_offset; // suppress unused-variable lint
    }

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
