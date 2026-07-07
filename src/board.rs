// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

// ── Arch ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    Aarch64,
}

impl Arch {
    pub fn alpine_arch(&self) -> &str {
        match self { Arch::Aarch64 => "aarch64" }
    }
    #[allow(dead_code)]
    pub fn qemu_binary(&self) -> &str {
        match self { Arch::Aarch64 => "qemu-aarch64-static" }
    }
    #[allow(dead_code)]
    pub fn linux_arch(&self) -> &str {
        match self { Arch::Aarch64 => "arm64" }
    }
    #[allow(dead_code)]
    pub fn cross_triple(&self) -> &str {
        match self { Arch::Aarch64 => "aarch64-linux-musl" }
    }
}

impl Default for Arch {
    fn default() -> Self { Arch::Aarch64 }
}

// ── board.toml structs ────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct BoardToml {
    pub board: BoardInfo,
    pub kernel: Option<KernelBoardConfig>,
    pub uboot: Option<UbootBoardConfig>,
    pub firmware: Option<FirmwareBoardConfig>,
    pub boot: BootBoardConfig,
    pub network: Option<NetworkBoardConfig>,
    pub partitions: Option<PartitionsConfig>,
}

#[derive(Debug, Deserialize)]
pub struct BoardInfo {
    pub name: String,
    pub display_name: String,
    pub soc: String,
    pub arch: String,
    pub dts: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct KernelBoardConfig {
    pub source: Option<String>,
    pub branch: Option<String>,
    pub defconfig: Option<String>,
    #[serde(default)]
    pub config_fragments: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct UbootBoardConfig {
    pub source: Option<String>,
    pub tag: Option<String>,
    pub defconfig: Option<String>,
    pub rkbin_source: Option<String>,
    pub rkbin_branch: Option<String>,
    /// Prebuilt binary URL (takes precedence over source if set)
    pub url: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct FirmwareBoardConfig {
    pub dtb_path: Option<String>,
    #[serde(default)]
    pub spi_flash: bool,
    #[serde(default)]
    pub emmc_boot: bool,
    #[serde(default)]
    pub boot_files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct BootBoardConfig {
    pub loader: String,
    pub console: String,
    pub root_part_label: String,
    pub extra_cmdline: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct NetworkBoardConfig {
    #[serde(default)]
    pub default_interfaces: Vec<String>,
    /// Interfaces brought up on cable-insertion only — no DHCP timeout blocks boot.
    #[serde(default)]
    pub hotplug_interfaces: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PartitionsConfig {
    pub scheme: String,
    pub uboot_offset_kib: Option<u64>,
    pub uboot_itb_offset_kib: Option<u64>,
    /// LBA where the first partition starts; must be after all bootloader blobs.
    pub first_part_offset_kib: Option<u64>,
    pub parts: Vec<PartitionEntry>,
}

impl PartitionsConfig {
    /// First partition start in 512-byte sectors.
    ///
    /// Default 16384 KiB (= 16 MiB). Must match the `first_part_offset_kib` default
    /// in `write_bootloader()` — otherwise a board.toml that declares `[partitions]`
    /// but omits the field gets an sfdisk layout starting at 1 MiB (old default)
    /// while bootloader writes u-boot.itb at 8192 KiB. The first partition then
    /// overlaps the u-boot.itb blob → either dd silently trashes the partition's
    /// superblock, or the partition write clobbers u-boot.itb → board doesn't boot.
    pub fn first_lba(&self) -> u64 {
        self.first_part_offset_kib.unwrap_or(16384) * 2
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PartitionEntry {
    pub label: String,
    #[serde(rename = "type")]
    pub part_type: String,
    pub filesystem: String,
    pub size_mib: u64,
    pub mountpoint: String,
}

// ── GenericBoard ──────────────────────────────────────────────────────────────

/// Loaded board with its definition and directory on disk.
pub struct GenericBoard {
    pub toml: BoardToml,
    pub board_dir: PathBuf,
}

impl GenericBoard {
    pub fn load(boards_dir: &Path, board_name: &str) -> Result<Self> {
        // Primary location: boards/{board}/board.toml
        // Fallback: boards/{board}/boot/board.toml (legacy)
        let primary = boards_dir.join(board_name).join("board.toml");
        let fallback = boards_dir.join(board_name).join("boot").join("board.toml");

        let path = if primary.exists() {
            primary
        } else if fallback.exists() {
            log::warn!(
                "board.toml found in boot/ subdirectory — preferred location is boards/{}/board.toml",
                board_name
            );
            fallback
        } else {
            bail!(
                "No board.toml found for '{}'. Checked:\n  {}\n  {}",
                board_name,
                primary.display(),
                boards_dir.join(board_name).join("boot").join("board.toml").display()
            );
        };

        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read board config: {}", path.display()))?;
        let toml: BoardToml = toml::from_str(&content)
            .with_context(|| format!("Cannot parse board config: {}", path.display()))?;

        if toml.board.name != board_name {
            bail!(
                "Board name mismatch: directory '{}' but board.toml says '{}'",
                board_name,
                toml.board.name
            );
        }

        Ok(GenericBoard {
            toml,
            board_dir: boards_dir.join(board_name),
        })
    }

    pub fn name(&self) -> &str { &self.toml.board.name }
    pub fn display_name(&self) -> &str { &self.toml.board.display_name }
    pub fn soc(&self) -> &str { &self.toml.board.soc }

    pub fn arch(&self) -> Arch {
        match self.toml.board.arch.as_str() {
            "aarch64" => Arch::Aarch64,
            other => {
                log::warn!("Unknown arch '{}', defaulting to aarch64", other);
                Arch::Aarch64
            }
        }
    }

    pub fn dts(&self) -> Option<&str> {
        self.toml.board.dts.as_deref()
    }

    /// Effective partition layout — uses board.toml [partitions] or Rockchip defaults.
    pub fn partitions(&self) -> PartitionsConfig {
        self.toml.partitions.clone().unwrap_or_else(|| PartitionsConfig {
            scheme: "gpt".into(),
            uboot_offset_kib: Some(32),
            uboot_itb_offset_kib: Some(8192),
            first_part_offset_kib: Some(16384),
            parts: vec![
                PartitionEntry {
                    label: "boot".into(),
                    part_type: "esp".into(),
                    filesystem: "vfat".into(),
                    size_mib: 128,
                    mountpoint: "/boot".into(),
                },
                PartitionEntry {
                    label: "rootfs".into(),
                    part_type: "linux".into(),
                    filesystem: "ext4".into(),
                    size_mib: 0,
                    mountpoint: "/".into(),
                },
            ],
        })
    }

    /// Directory that holds boot blobs and kernel config fragments.
    pub fn boot_dir(&self) -> PathBuf { self.board_dir.join("boot") }

    /// Resolve a kernel config fragment filename to its full path.
    /// Checks board_dir first, then board_dir/boot/.
    pub fn resolve_fragment(&self, name: &str) -> Option<PathBuf> {
        let direct = self.board_dir.join(name);
        if direct.exists() { return Some(direct); }
        let in_boot = self.board_dir.join("boot").join(name);
        if in_boot.exists() { return Some(in_boot); }
        None
    }

    /// Board-specific boot files to copy verbatim into /boot on the image.
    pub fn boot_files(&self) -> Vec<PathBuf> {
        let boot_dir = self.boot_dir();
        let extra: Vec<String> = self
            .toml
            .firmware
            .as_ref()
            .map(|f| f.boot_files.clone())
            .unwrap_or_default();

        extra
            .into_iter()
            .map(|f| boot_dir.join(f))
            .filter(|p| p.exists())
            .collect()
    }

    /// Write bootloader blob(s) into the raw image at board-defined offsets.
    pub fn write_bootloader(&self, image_path: &Path, uboot_blobs: &[PathBuf]) -> Result<()> {
        use crate::cmd::run;
        let parts = self.partitions();
        let offset = parts.uboot_offset_kib.unwrap_or(32);
        let itb_offset = parts.uboot_itb_offset_kib.unwrap_or(8192);
        let first_part = parts.first_part_offset_kib.unwrap_or(16384);

        // Guard rails: refuse to silently corrupt the image. idbloader must fit before
        // the u-boot.itb offset, and u-boot.itb must fit before the first partition.
        let idbloader_budget_kib = itb_offset.saturating_sub(offset);
        let itb_budget_kib = first_part.saturating_sub(itb_offset);

        let blob_size_kib = |p: &Path| -> Result<u64> {
            let meta = std::fs::metadata(p)
                .with_context(|| format!("stat U-Boot blob: {}", p.display()))?;
            Ok(meta.len().div_ceil(1024))
        };

        match uboot_blobs {
            [] => bail!("write_bootloader: no U-Boot blobs provided"),
            [single] => {
                let size_kib = blob_size_kib(single)?;
                if size_kib > idbloader_budget_kib {
                    bail!(
                        "U-Boot blob '{}' is {} KiB but the window at offset {} KiB is only {} KiB (next blob/partition at {} KiB). \
                         Increase board.partitions.uboot_itb_offset_kib or shrink the blob.",
                        single.display(), size_kib, offset, idbloader_budget_kib, itb_offset
                    );
                }
                run(
                    "dd",
                    &[
                        format!("if={}", single.display()),
                        format!("of={}", image_path.display()),
                        format!("seek={}", offset * 2), // KiB → 512B sectors
                        "conv=notrunc".into(),
                    ],
                    None,
                )?;
            }
            [idbloader, itb, ..] => {
                let idb_size_kib = blob_size_kib(idbloader)?;
                if idb_size_kib > idbloader_budget_kib {
                    bail!(
                        "idbloader '{}' is {} KiB but the window at offset {} KiB is only {} KiB (u-boot.itb at {} KiB). \
                         Increase board.partitions.uboot_itb_offset_kib or rebuild with a smaller idbloader.",
                        idbloader.display(), idb_size_kib, offset, idbloader_budget_kib, itb_offset
                    );
                }
                let itb_size_kib = blob_size_kib(itb)?;
                if itb_size_kib > itb_budget_kib {
                    bail!(
                        "u-boot.itb '{}' is {} KiB but the window at offset {} KiB is only {} KiB (first partition at {} KiB). \
                         Increase board.partitions.first_part_offset_kib or rebuild U-Boot with fewer features.",
                        itb.display(), itb_size_kib, itb_offset, itb_budget_kib, first_part
                    );
                }
                run(
                    "dd",
                    &[
                        format!("if={}", idbloader.display()),
                        format!("of={}", image_path.display()),
                        format!("seek={}", offset * 2),
                        "conv=notrunc".into(),
                    ],
                    None,
                )?;
                run(
                    "dd",
                    &[
                        format!("if={}", itb.display()),
                        format!("of={}", image_path.display()),
                        format!("seek={}", itb_offset * 2),
                        "conv=notrunc".into(),
                    ],
                    None,
                )?;
            }
        }
        Ok(())
    }
}

// ── Board discovery ───────────────────────────────────────────────────────────

/// Find the boards/ directory relative to CWD or the executable.
pub fn find_boards_dir() -> PathBuf {
    // Try CWD first
    let cwd_boards = PathBuf::from("boards");
    if cwd_boards.exists() {
        return cwd_boards;
    }
    // Try relative to executable
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join("boards");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("boards")
}

/// List all available board names (directory names under boards/).
pub fn list_boards(boards_dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(boards_dir)
        .with_context(|| format!("Cannot read boards directory: {}", boards_dir.display()))?
    {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            // Only include if it has a board.toml
            let has_toml = entry.path().join("board.toml").exists()
                || entry.path().join("boot").join("board.toml").exists();
            if has_toml {
                names.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    names.sort();
    Ok(names)
}
