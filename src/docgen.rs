// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::buildlock::BuildLock;

// ── Hardware status ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct HardwareStatus {
    #[serde(flatten)]
    pub items: HashMap<String, String>,
    #[serde(default)]
    pub notes: String,
}

// ── Build doc inputs ──────────────────────────────────────────────────────────

pub struct BuildDocInput<'a> {
    pub lock: &'a BuildLock,
    pub board_display: &'a str,
    pub soc: &'a str,
    pub arch: &'a str,
    pub hardware_status: Option<&'a HardwareStatus>,
    pub hostname: &'a str,
    pub timezone: &'a str,
    pub users: &'a [String],
    pub services_enabled: &'a [String],
    pub base_packages: &'a [String],
    pub extra_packages: &'a [String],
    pub image_path: &'a Path,
    pub image_sha256: Option<&'a str>,
    pub minisig_path: Option<&'a Path>,
    pub build_host: &'a str,
    pub build_duration_secs: u64,
    pub kernel_fragments: &'a [String],
    pub firstboot_actions: &'a [String],
}

// ── Markdown generator ────────────────────────────────────────────────────────

pub fn generate_build_doc(input: &BuildDocInput) -> String {
    let mut out = String::with_capacity(4096);
    let lock = input.lock;
    let img_name = input.image_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "image.img.xz".to_string());
    let board_variant = match lock.meta.variant.as_deref() {
        Some(v) => format!("{} ({})", input.board_display, v),
        None => input.board_display.to_string(),
    };

    out.push_str(&format!("# Alpine SBC Image — {}\n\n", board_variant));

    // ── Build metadata ────────────────────────────────────────────────────────
    out.push_str("## Build Metadata\n\n");
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Builder version | `{}` |\n", lock.meta.builder_version));
    out.push_str(&format!("| Generated at | `{}` |\n", lock.meta.generated_at));
    out.push_str(&format!("| Build host | `{}` |\n", input.build_host));
    out.push_str(&format!("| Build duration | `{}m {}s` |\n",
        input.build_duration_secs / 60, input.build_duration_secs % 60));
    out.push_str(&format!("| Config hash | `{}` |\n\n", lock.meta.config_hash));

    // ── Hardware ──────────────────────────────────────────────────────────────
    out.push_str("## Hardware\n\n");
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Board | {} |\n", input.board_display));
    out.push_str(&format!("| SoC | `{}` |\n", input.soc));
    out.push_str(&format!("| Architecture | `{}` |\n\n", input.arch));

    if let Some(hw) = input.hardware_status {
        out.push_str("### Hardware Status\n\n");
        out.push_str("| Component | Status |\n|---|---|\n");
        let mut items: Vec<_> = hw.items.iter().collect();
        items.sort_by_key(|(k, _)| k.as_str());
        for (component, status) in items {
            let emoji = match status.as_str() {
                "verified" => "✅",
                "broken"   => "❌",
                "partial"  => "⚠️",
                _          => "❔",
            };
            out.push_str(&format!("| {} | {} {} |\n", component, emoji, status));
        }
        if !hw.notes.is_empty() {
            out.push_str(&format!("\n> **Notes:** {}\n", hw.notes.trim()));
        }
        out.push('\n');
    }

    // ── Kernel ────────────────────────────────────────────────────────────────
    out.push_str("## Kernel\n\n");
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Mode | `{}` |\n", lock.kernel.mode));
    if let Some(v) = &lock.kernel.kernel_version {
        out.push_str(&format!("| Version | `{}` |\n", v));
    }
    if let Some(b) = &lock.kernel.branch {
        out.push_str(&format!("| Branch | `{}` |\n", b));
    }
    if let Some(c) = &lock.kernel.commit {
        out.push_str(&format!("| Commit | `{}` |\n", c));
    }
    if let Some(f) = &lock.kernel.armbian_family {
        out.push_str(&format!("| Armbian family | `{}` |\n", f));
    }
    if let Some(h) = &lock.kernel.config_hash {
        out.push_str(&format!("| Config hash | `{}` |\n", h));
    }
    if !input.kernel_fragments.is_empty() {
        out.push_str(&format!("| Config fragments | `{}` |\n",
            input.kernel_fragments.join("`, `")));
    }
    out.push('\n');

    // ── Software ──────────────────────────────────────────────────────────────
    out.push_str("## Software\n\n");
    out.push_str(&format!("**Alpine version:** `{}`\n\n", lock.alpine.version));

    if !input.base_packages.is_empty() {
        out.push_str("### Base packages\n\n");
        package_table(&mut out, input.base_packages, &lock.packages.installed);
    }
    if !input.extra_packages.is_empty() {
        out.push_str("### Extra packages\n\n");
        package_table(&mut out, input.extra_packages, &lock.packages.installed);
    }
    if !lock.packages.installed.is_empty() {
        out.push_str("### All installed (including dependencies)\n\n");
        out.push_str("<details><summary>Expand</summary>\n\n");
        out.push_str("| Package | Version |\n|---|---|\n");
        let mut pkgs: Vec<_> = lock.packages.installed.iter().collect();
        pkgs.sort_by_key(|(k, _)| k.as_str());
        for (name, ver) in pkgs {
            out.push_str(&format!("| `{}` | `{}` |\n", name, ver));
        }
        out.push_str("\n</details>\n\n");
    }

    // ── Configuration ─────────────────────────────────────────────────────────
    out.push_str("## Configuration\n\n");
    out.push_str("| Field | Value |\n|---|---|\n");
    out.push_str(&format!("| Hostname | `{}` |\n", input.hostname));
    out.push_str(&format!("| Timezone | `{}` |\n", input.timezone));
    if !input.users.is_empty() {
        out.push_str(&format!("| Users | `{}` |\n", input.users.join("`, `")));
    }
    if !input.services_enabled.is_empty() {
        out.push_str(&format!("| Services | `{}` |\n",
            input.services_enabled.join("`, `")));
    }
    out.push('\n');

    // ── Flash instructions ────────────────────────────────────────────────────
    out.push_str("## Flashing\n\n");
    out.push_str("**SD card:**\n```bash\n");
    out.push_str(&format!("xzcat {} | sudo dd of=/dev/sdX bs=4M status=progress conv=fsync\n",
        img_name));
    out.push_str("```\n\n**eMMC (via USB):**\n```bash\n");
    out.push_str(&format!("xzcat {} | sudo dd of=/dev/mmcblk0 bs=4M status=progress conv=fsync\n",
        img_name));
    out.push_str("```\n\n");

    // ── Checksums ─────────────────────────────────────────────────────────────
    out.push_str("## Checksums\n\n");
    if let Some(sha) = &lock.image.output_sha256 {
        out.push_str(&format!("| File | SHA-256 |\n|---|---|\n| `{}` | `{}` |\n\n",
            img_name, sha));
    } else if let Some(sha) = input.image_sha256 {
        out.push_str(&format!("| File | SHA-256 |\n|---|---|\n| `{}` | `{}` |\n\n",
            img_name, sha));
    }
    if let Some(sig) = input.minisig_path {
        out.push_str(&format!("Signature: `{}`\n\n",
            sig.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    }

    // ── Firstboot ─────────────────────────────────────────────────────────────
    if !input.firstboot_actions.is_empty() {
        out.push_str("## First Boot\n\nActions performed on first boot:\n\n");
        for action in input.firstboot_actions {
            out.push_str(&format!("- {}\n", action));
        }
        out.push('\n');
    }

    out
}

fn package_table(out: &mut String, packages: &[String], installed: &HashMap<String, String>) {
    out.push_str("| Package | Installed version |\n|---|---|\n");
    for pkg in packages {
        let ver = installed.get(pkg).map(|s| s.as_str()).unwrap_or("—");
        out.push_str(&format!("| `{}` | `{}` |\n", pkg, ver));
    }
    out.push('\n');
}

// ── Doc output path ───────────────────────────────────────────────────────────

pub fn doc_path_for_image(image_path: &Path) -> PathBuf {
    let stem = image_path.file_stem()
        .and_then(|s| {
            let s = s.to_string_lossy();
            // Strip .img from .img.xz
            if s.ends_with(".img") {
                Some(s[..s.len()-4].to_string())
            } else {
                Some(s.to_string())
            }
        })
        .unwrap_or_else(|| "image".to_string());
    image_path.with_file_name(format!("{}.md", stem))
}

// ── Index generator ───────────────────────────────────────────────────────────

pub struct IndexEntry {
    pub board: String,
    pub variant: Option<String>,
    pub kernel_version: Option<String>,
    pub alpine_version: String,
    pub date: String,
    pub sha256: Option<String>,
    pub filename: String,
}

pub fn generate_index(entries: &[IndexEntry]) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("# Alpine SBC Images\n\n");
    out.push_str("| Board | Variant | Kernel | Alpine | Date | SHA-256 |\n");
    out.push_str("|-------|---------|--------|--------|------|---------|\n");
    for e in entries {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            e.board,
            e.variant.as_deref().unwrap_or("—"),
            e.kernel_version.as_deref().unwrap_or("—"),
            e.alpine_version,
            e.date,
            e.sha256.as_deref().map(|s| &s[..s.len().min(16)]).unwrap_or("—"),
        ));
    }
    out
}

/// Parse a generated `.md` file back into an IndexEntry (best-effort).
pub fn parse_doc_for_index(path: &Path) -> Option<IndexEntry> {
    let content = std::fs::read_to_string(path).ok()?;
    let filename = path.file_name()?.to_string_lossy().to_string();
    let mut board = String::new();
    let mut variant = None;
    let mut kernel_version = None;
    let mut alpine_version = String::from("—");
    let mut sha256 = None;
    let mut date = String::from("—");

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("| Board | ") {
            board = rest.trim_end_matches(" |").trim().to_string();
        } else if let Some(rest) = line.strip_prefix("| Alpine version:** `") {
            alpine_version = rest.trim_end_matches("` ").trim().to_string();
        } else if let Some(rest) = line.strip_prefix("| Version | `") {
            kernel_version = Some(rest.trim_end_matches("` |").trim().to_string());
        } else if let Some(rest) = line.strip_prefix("| Generated at | `") {
            date = rest[..10.min(rest.len())].to_string();
        } else if line.starts_with("| `") && line.contains("SHA-256") {
            // checksum table row
        } else if let Some(rest) = line.strip_prefix("**Alpine version:** `") {
            alpine_version = rest.trim_end_matches('`').to_string();
        }
        // SHA-256 row: `| \`filename\` | \`sha256\` |`
        if line.starts_with("| `") && line.matches('`').count() == 4 {
            let parts: Vec<&str> = line.split('`').collect();
            if parts.len() >= 5 && parts[3].len() >= 32 {
                sha256 = Some(parts[3].to_string());
            }
        }
    }

    // variant from filename: alpine-board-variant-date.md
    let stem = filename.strip_suffix(".md").unwrap_or(&filename);
    let parts: Vec<&str> = stem.splitn(5, '-').collect();
    if parts.len() >= 4 && parts[0] == "alpine" {
        // Try to detect date pattern at the end
        if parts.last().map(|p| p.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) {
            if parts.len() >= 5 {
                variant = Some(parts[3].to_string());
            }
        }
    }

    Some(IndexEntry { board, variant, kernel_version, alpine_version, date, sha256, filename })
}