// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::Result;
use log::warn;
use std::path::Path;

use crate::board::{GenericBoard, PartitionsConfig};

// ── ValidationReport ──────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct ValidationReport {
    pub errors: Vec<ValidationError>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
    pub fix: String,
}

impl ValidationReport {
    fn error(&mut self, field: impl Into<String>, msg: impl Into<String>, fix: impl Into<String>) {
        self.errors.push(ValidationError {
            field: field.into(),
            message: msg.into(),
            fix: fix.into(),
        });
    }
    fn warn(&mut self, msg: impl Into<String>) { self.warnings.push(msg.into()); }
    pub fn is_ok(&self) -> bool { self.errors.is_empty() }

    pub fn into_result(self) -> Result<()> {
        for w in &self.warnings { warn!("board.toml: {}", w); }
        if !self.errors.is_empty() {
            anyhow::bail!(
                "Board validation failed with {} error(s):\n{}",
                self.errors.len(),
                self.errors.iter().map(|e| format!(
                    "  [{field}] {msg}\n    Fix: {fix}",
                    field = e.field, msg = e.message, fix = e.fix
                )).collect::<Vec<_>>().join("\n")
            );
        }
        Ok(())
    }
}

// ── Known SOCs and arches ─────────────────────────────────────────────────────

const KNOWN_SOCS: &[&str] = &[
    "rk3588", "rk3588s", "rk3566", "rk3568", "rk3399", "rk3328",
    "h616", "h618", "sun50i-h6",
];

const KNOWN_ARCHES: &[&str] = &["aarch64"];

const KNOWN_BAUDS: &[u32] = &[
    9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1500000, 3000000,
];

const KNOWN_CONSOLE_PREFIXES: &[&str] = &[
    "ttyS", "ttyAMA", "ttyFIQ", "ttymxc", "ttyUSB", "ttyACM", "hvc",
];

// ── Static validation ─────────────────────────────────────────────────────────

pub fn validate_board_static(board: &GenericBoard) -> ValidationReport {
    let mut r = ValidationReport::default();
    let toml = &board.toml;

    // board.name
    let name = &toml.board.name;
    if name.is_empty() {
        r.error("board.name", "Must not be empty", "Set a non-empty board name");
    } else if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        r.error("board.name",
            format!("'{}' contains invalid characters", name),
            "Use only [a-z0-9_-] in board.name");
    }

    // board.soc
    let soc = &toml.board.soc;
    if !KNOWN_SOCS.contains(&soc.as_str()) {
        r.warn(format!(
            "board.soc '{}' is not in the known SoC list {:?} — U-Boot magic check will be skipped",
            soc, KNOWN_SOCS
        ));
    }

    // board.arch
    let arch = &toml.board.arch;
    if !KNOWN_ARCHES.contains(&arch.as_str()) {
        r.error("board.arch",
            format!("'{}' is not a supported arch", arch),
            format!("Use one of: {:?}", KNOWN_ARCHES));
    }

    // kernel.dts
    if let Some(ref k) = toml.kernel {
        if let Some(ref dts) = k.defconfig {
            if dts.contains('/') {
                r.error("kernel.dts", "Must not contain slashes", "Use just the DTS base name");
            }
        }
    }
    if let Some(ref dts) = toml.board.dts {
        if dts.ends_with(".dtb") || dts.ends_with(".dts") {
            r.error("kernel.dts",
                "Must not include file extension",
                "Remove .dtb/.dts suffix — the builder adds it automatically");
        }
        if !dts.contains(soc.as_str()) && !soc.is_empty() {
            r.warn(format!("kernel.dts '{}' doesn't start with SoC name '{}'", dts, soc));
        }
    }

    // boot.console
    let console = &toml.boot.console;
    let parts: Vec<&str> = console.splitn(2, ',').collect();
    if parts.len() == 2 {
        let device = parts[0];
        let baud: u32 = parts[1].parse().unwrap_or(0);
        if baud == 0 || !KNOWN_BAUDS.contains(&baud) {
            r.error("boot.console",
                format!("baud rate {} is not a standard value", baud),
                format!("Use one of: {:?}", KNOWN_BAUDS));
        }
        if !KNOWN_CONSOLE_PREFIXES.iter().any(|p| device.starts_with(p)) {
            r.warn(format!("boot.console device '{}' has an unusual prefix", device));
        }
    } else {
        r.error("boot.console",
            "Must be in format 'device,baud'",
            "Example: ttyS2,1500000");
    }

    // boot.extra_cmdline — must not contain reserved params
    if let Some(ref extra) = toml.boot.extra_cmdline {
        for reserved in &["root=", "rootwait", "rootfstype=", "init="] {
            if extra.contains(reserved) {
                r.error("boot.extra_cmdline",
                    format!("Must not contain '{}' — the builder adds it", reserved),
                    format!("Remove '{}' from extra_cmdline", reserved));
            }
        }
    }

    // boot.root_part_label must match a partition label
    let root_label = &toml.boot.root_part_label;
    if let Some(ref parts) = toml.partitions {
        let label_exists = parts.parts.iter().any(|p| &p.label == root_label);
        if !label_exists {
            r.error("boot.root_part_label",
                format!("'{}' does not match any partition label", root_label),
                "Set root_part_label to one of the partition labels");
        }
    }

    // Partition scheme
    if let Some(ref parts) = toml.partitions {
        validate_partitions(parts, soc, &mut r);
    }

    r
}

fn validate_partitions(parts: &PartitionsConfig, soc: &str, r: &mut ValidationReport) {
    // scheme
    match parts.scheme.as_str() {
        "gpt" | "mbr" => {}
        other => r.error("partitions.scheme",
            format!("'{}' must be 'gpt' or 'mbr'", other),
            "Set scheme = 'gpt' or 'mbr'"),
    }
    if parts.scheme == "mbr" && soc.starts_with("rk") {
        r.error("partitions.scheme",
            "Rockchip bootrom requires GPT partitioning",
            "Set scheme = 'gpt'");
    }

    // uboot_offset_kib
    let uboot_offset = parts.uboot_offset_kib.unwrap_or(0);
    if uboot_offset == 0 {
        r.error("partitions.uboot_offset_kib", "Must be > 0", "Set uboot_offset_kib to 32 or 64");
    }
    if soc.starts_with("rk") && uboot_offset != 32 {
        r.warn(format!(
            "partitions.uboot_offset_kib = {} — standard for RK3588 is 32 KiB",
            uboot_offset
        ));
    }
    if uboot_offset * 1024 % 512 != 0 {
        r.error("partitions.uboot_offset_kib",
            "Offset must be aligned to 512-byte sectors",
            "Ensure uboot_offset_kib * 1024 is divisible by 512");
    }

    // Layout overlap detection
    validate_partition_layout(parts, r);

    // Partition semantics
    let mut root_count = 0usize;
    let mut fill_count = 0usize;
    let mut labels: std::collections::HashSet<&str> = Default::default();
    let mut mountpoints: std::collections::HashSet<&str> = Default::default();

    for (i, p) in parts.parts.iter().enumerate() {
        let field = format!("partitions.parts[{}]", i);

        if p.size_mib == 0 { fill_count += 1; }
        if p.mountpoint == "/" { root_count += 1; }

        if !labels.insert(p.label.as_str()) {
            r.error(&field, format!("Duplicate label '{}'", p.label), "Use unique labels");
        }
        if !mountpoints.insert(p.mountpoint.as_str()) {
            r.error(&field, format!("Duplicate mountpoint '{}'", p.mountpoint), "Use unique mountpoints");
        }

        if p.part_type == "esp" && p.filesystem != "vfat" {
            r.error(&field, "ESP partition must use 'vfat' filesystem", "Set filesystem = 'vfat'");
        }
        if (p.part_type == "swap" || p.mountpoint == "swap") && p.filesystem != "swap" && p.filesystem != "none" {
            r.error(&field, "Swap partition should use filesystem = 'swap' or 'none'",
                "Set filesystem = 'swap'");
        }
        if p.part_type == "esp" && p.size_mib < 64 {
            r.warn(format!("ESP partition '{}' is {} MiB — may not fit kernel + DTBs + initramfs",
                p.label, p.size_mib));
        }
        if p.size_mib > 0 && p.size_mib % 1 != 0 {
            r.warn(format!("Partition '{}' is not 1 MiB aligned — suboptimal on eMMC/SD", p.label));
        }
    }

    if fill_count > 1 {
        r.error("partitions.parts", "More than one partition with size_mib = 0 (fill)",
            "Only one partition can be a fill partition");
    }
    if root_count == 0 {
        r.error("partitions.parts", "No partition with mountpoint = '/'",
            "Add a root partition with mountpoint = '/'");
    }
    if root_count > 1 {
        r.error("partitions.parts", "More than one partition with mountpoint = '/'",
            "Only one partition can be the root");
    }
}

fn validate_partition_layout(parts: &PartitionsConfig, r: &mut ValidationReport) {
    let uboot_start = parts.uboot_offset_kib.unwrap_or(0);
    // Approximate U-Boot size: 8 MiB (8192 KiB) max
    let uboot_end = uboot_start + 8192;
    let uboot_itb_start = parts.uboot_itb_offset_kib.unwrap_or(0);
    let uboot_itb_end = if uboot_itb_start > 0 { uboot_itb_start + 16384 } else { 0 };

    // GPT header: [0, 17 KiB)
    let gpt_start = 0u64;
    let gpt_end = 17u64;

    // First partition start (default 32 MiB for Rockchip)
    let first_part_start = 32 * 1024u64; // 32768 KiB

    let mut cursor = first_part_start;
    for (i, p) in parts.parts.iter().enumerate() {
        if p.size_mib == 0 { continue; } // fill partition — skip overlap check
        let part_start = cursor;
        let part_end = cursor + p.size_mib as u64 * 1024;

        // Check U-Boot overlap
        if ranges_overlap(part_start, part_end, uboot_start, uboot_end) {
            r.error(
                format!("partitions.parts[{}]", i),
                format!("Partition '{}' ({}-{} KiB) overlaps U-Boot region ({}-{} KiB)",
                    p.label, part_start, part_end, uboot_start, uboot_end),
                "Increase uboot_offset_kib or move the partition later"
            );
        }
        if uboot_itb_end > 0 && ranges_overlap(part_start, part_end, uboot_itb_start, uboot_itb_end) {
            r.error(
                format!("partitions.parts[{}]", i),
                format!("Partition '{}' overlaps U-Boot ITB region ({}-{} KiB)",
                    p.label, uboot_itb_start, uboot_itb_end),
                "Adjust partition layout to avoid U-Boot ITB region"
            );
        }
        // GPT overlap
        if ranges_overlap(part_start, part_end, gpt_start, gpt_end) {
            r.error(
                format!("partitions.parts[{}]", i),
                format!("Partition '{}' overlaps GPT header region (0-17 KiB)", p.label),
                "Move first partition start past 17 KiB"
            );
        }

        cursor = part_end;
    }
}

fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

// ── Dynamic validation against kernel tree ────────────────────────────────────

pub fn validate_board_dynamic(board: &GenericBoard, kernel_tree: &Path) -> ValidationReport {
    let mut r = ValidationReport::default();

    // DTS exists in kernel tree
    if let Some(dts) = &board.toml.board.dts {
        let dts_file = format!("{}.dts", dts);
        let dts_path = find_dts_file(kernel_tree, &dts_file);
        match dts_path {
            Some(found) => {
                // Verify DTS is referenced in Makefile
                let makefile_dir = found.parent().unwrap_or(kernel_tree);
                let makefile = makefile_dir.join("Makefile");
                if makefile.exists() {
                    let mf = std::fs::read_to_string(&makefile).unwrap_or_default();
                    let dtb_target = format!("{}.dtb", dts);
                    if !mf.contains(&dtb_target) {
                        r.warn(format!(
                            "DTS '{}' not found in its Makefile — 'make dtbs' may not build it",
                            dts
                        ));
                    }
                }
            }
            None => {
                // Suggest similar names using Levenshtein distance
                let suggestions = find_similar_dts(kernel_tree, dts, 3, 5);
                let sug_str = if suggestions.is_empty() {
                    String::new()
                } else {
                    format!(" Did you mean one of: {}?", suggestions.join(", "))
                };
                r.error("kernel.dts",
                    format!("DTS file '{}.dts' not found in kernel tree.{}", dts, sug_str),
                    "Check the DTS name in board.toml or run 'find arch/arm64/boot/dts -name *.dts'");
            }
        }
    }

    // Defconfig exists
    if let Some(ref k) = board.toml.kernel {
        if let Some(ref defconfig) = k.defconfig {
            let defconfig_path = kernel_tree.join("arch/arm64/configs").join(defconfig);
            if !defconfig_path.exists() {
                let available: Vec<String> = std::fs::read_dir(
                    kernel_tree.join("arch/arm64/configs")
                )
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with("_defconfig"))
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
                r.error("kernel.defconfig",
                    format!("'{}' not found in arch/arm64/configs/", defconfig),
                    format!("Available defconfigs: {}", available.join(", ")));
            }
        }
    }

    // merge_config.sh exists
    let merge_script = kernel_tree.join("scripts/kconfig/merge_config.sh");
    if !merge_script.exists() {
        r.error("kernel tree",
            "scripts/kconfig/merge_config.sh not found",
            "Ensure the kernel tree is complete and not a shallow clone missing scripts/");
    }

    r
}

fn find_dts_file(kernel_tree: &Path, filename: &str) -> Option<std::path::PathBuf> {
    let dts_root = kernel_tree.join("arch/arm64/boot/dts");
    find_file_recursive(&dts_root, filename)
}

fn find_file_recursive(dir: &Path, filename: &str) -> Option<std::path::PathBuf> {
    if !dir.is_dir() { return None; }
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let ft = entry.file_type().ok()?;
        if ft.is_dir() {
            if let Some(found) = find_file_recursive(&entry.path(), filename) {
                return Some(found);
            }
        } else if entry.file_name().to_string_lossy() == filename {
            return Some(entry.path());
        }
    }
    None
}

fn find_similar_dts(kernel_tree: &Path, target: &str, max_results: usize, max_dist: usize) -> Vec<String> {
    let dts_root = kernel_tree.join("arch/arm64/boot/dts");
    let mut candidates: Vec<(usize, String)> = vec![];
    collect_dts_names(&dts_root, &mut candidates, target, max_dist);
    candidates.sort_by_key(|(d, _)| *d);
    candidates.into_iter().take(max_results).map(|(_, n)| n).collect()
}

fn collect_dts_names(dir: &Path, out: &mut Vec<(usize, String)>, target: &str, max_dist: usize) {
    if !dir.is_dir() { return; }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let ft = match entry.file_type() { Ok(f) => f, Err(_) => continue };
        if ft.is_dir() {
            collect_dts_names(&entry.path(), out, target, max_dist);
        } else {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(base) = name.strip_suffix(".dts") {
                let d = levenshtein(target, base);
                if d <= max_dist {
                    out.push((d, base.to_string()));
                }
            }
        }
    }
}

// ── Levenshtein distance (inline, ~15 lines) ──────────────────────────────────

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in 0..=m { dp[i][0] = i; }
    for j in 0..=n { dp[0][j] = j; }
    for i in 1..=m {
        for j in 1..=n {
            dp[i][j] = if a[i-1] == b[j-1] {
                dp[i-1][j-1]
            } else {
                1 + dp[i-1][j].min(dp[i][j-1]).min(dp[i-1][j-1])
            };
        }
    }
    dp[m][n]
}

// ── Board boot file validation ────────────────────────────────────────────────

pub fn validate_board_boot_files(board: &GenericBoard) -> ValidationReport {
    let mut r = ValidationReport::default();
    let boot_dir = board.boot_dir();

    let declared: Vec<&str> = board.toml.firmware.as_ref()
        .map(|f| f.boot_files.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();

    for file in &declared {
        let path = boot_dir.join(file);
        if !path.exists() {
            r.error("firmware.boot_files",
                format!("Declared boot file '{}' not found in {}", file, boot_dir.display()),
                "Add the file or remove it from boot_files");
        } else {
            // Check DTB magic
            if file.ends_with(".dtb") {
                if let Ok(bytes) = read_bytes_at_start(&path, 4) {
                    if bytes != [0xd0, 0x0d, 0xfe, 0xed] {
                        r.error("firmware.boot_files",
                            format!("'{}' does not have valid DTB magic (D0 0D FE ED)", file),
                            "Verify the DTB file is not corrupted");
                    }
                }
            }
        }
    }

    // Undeclared files in boot/ that won't be copied
    if boot_dir.exists() {
        for entry in std::fs::read_dir(&boot_dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !declared.contains(&name.as_str()) && !name.ends_with(".config") {
                r.warn(format!(
                    "boot/{} exists but is not in firmware.boot_files — it won't be copied to the image",
                    name
                ));
            }
        }
    }

    r
}

fn read_bytes_at_start(path: &Path, n: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levenshtein_equal_strings() {
        assert_eq!(levenshtein("abc", "abc"), 0);
    }

    #[test]
    fn levenshtein_empty_and_nonempty() {
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", ""), 3);
    }

    #[test]
    fn levenshtein_single_substitution() {
        assert_eq!(levenshtein("cat", "bat"), 1);
    }

    #[test]
    fn levenshtein_insertion_deletion() {
        assert_eq!(levenshtein("rk3588", "rk3588s"), 1);
    }

    #[test]
    fn ranges_no_overlap() {
        assert!(!ranges_overlap(0, 100, 200, 300));
    }

    #[test]
    fn ranges_overlap_detected() {
        assert!(ranges_overlap(0, 200, 100, 300));
    }

    #[test]
    fn ranges_adjacent_no_overlap() {
        assert!(!ranges_overlap(0, 100, 100, 200));
    }

    #[test]
    fn validation_report_accumulates() {
        let mut r = ValidationReport::default();
        r.error("field1", "first error", "fix it");
        r.error("field2", "second error", "fix it");
        assert_eq!(r.errors.len(), 2);
        assert!(!r.is_ok());
    }

    #[test]
    fn validation_report_warnings_no_error() {
        let mut r = ValidationReport::default();
        r.warn("just a warning");
        assert!(r.is_ok());
        assert_eq!(r.warnings.len(), 1);
    }
}