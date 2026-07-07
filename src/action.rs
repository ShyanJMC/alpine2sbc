// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::Result;
use std::path::PathBuf;

use crate::secret::{CommandArg, SecretString};

// ── Action enum ───────────────────────────────────────────────────────────────

/// Represents a single atomic operation the builder can perform.
/// In dry-run mode, actions are described rather than executed.
#[derive(Debug)]
pub enum Action {
    CreateDir { path: PathBuf },
    RemoveDir { path: PathBuf },
    CopyFile { src: PathBuf, dst: PathBuf },
    WriteFile { path: PathBuf, content_preview: String, content: Vec<u8> },
    ExtractTar { archive: PathBuf, dest: PathBuf, strip_components: u32 },
    Download { url: String, dest: PathBuf, expected_sha256: Option<String>, cache_hit: bool },
    RunCommand {
        program: String,
        args: Vec<CommandArg>,
        env: Vec<(String, CommandArg)>,
        cwd: Option<PathBuf>,
        description: String,
    },
    RunInChroot { chroot_root: PathBuf, command: String, description: String },
    RunInChrootWithStdin {
        chroot_root: PathBuf,
        command: String,
        stdin_content: SecretString,
        description: String,
    },
    CreateImageFile { path: PathBuf, size_mib: u32 },
    WritePartitionTable { image: PathBuf, sfdisk_script: String },
    WriteAtOffset { image: PathBuf, source: PathBuf, offset_bytes: u64, description: String },
    PopulatePartition {
        image: PathBuf,
        source_dir: PathBuf,
        offset_bytes: u64,
        size_bytes: u64,
        filesystem: String,
        label: String,
    },
    Compress { input: PathBuf, output: PathBuf, algorithm: String },
    Publish { files: Vec<PathBuf>, destination: String, method: String },
    Note { message: String },
    Section { title: String, actions: Vec<Action> },
}

impl Action {
    /// Human-readable description for dry-run output.
    pub fn describe(&self) -> String {
        match self {
            Action::CreateDir { path } =>
                format!("Create directory: {}", path.display()),
            Action::RemoveDir { path } =>
                format!("Remove directory: {}", path.display()),
            Action::CopyFile { src, dst } =>
                format!("Copy {} → {}", src.display(), dst.display()),
            Action::WriteFile { path, content_preview, .. } =>
                format!("Write file: {} ({})", path.display(), content_preview),
            Action::ExtractTar { archive, dest, strip_components } =>
                format!("Extract {} → {} (strip={})", archive.display(), dest.display(), strip_components),
            Action::Download { url, dest, cache_hit, .. } => {
                let cached = if *cache_hit { " [cached]" } else { "" };
                let safe_url = crate::secret::sanitize_url_for_log(url);
                format!("Download {}{} → {}", safe_url, cached, dest.display())
            }
            Action::RunCommand { program, args, description, .. } => {
                let args_str: Vec<&str> = args.iter().map(|a| a.as_display_str()).collect();
                format!("Run: {} {} ({})", program, args_str.join(" "), description)
            }
            Action::RunInChroot { command, description, .. } =>
                format!("Chroot: {} ({})", command, description),
            Action::RunInChrootWithStdin { command, description, .. } =>
                format!("Chroot (stdin): {} ({})", command, description),
            Action::CreateImageFile { path, size_mib } =>
                format!("Create image: {} ({} MiB)", path.display(), size_mib),
            Action::WritePartitionTable { image, .. } =>
                format!("Write partition table: {}", image.display()),
            Action::WriteAtOffset { image, source, offset_bytes, description } =>
                format!("Write {} at offset {} in {} ({})",
                    source.display(), offset_bytes, image.display(), description),
            Action::PopulatePartition { image, filesystem, label, offset_bytes, .. } =>
                format!("Populate {} partition '{}' at offset {} in {}",
                    filesystem, label, offset_bytes, image.display()),
            Action::Compress { input, output, algorithm } =>
                format!("Compress {} → {} ({})", input.display(), output.display(), algorithm),
            Action::Publish { files, destination, method } =>
                format!("Publish {} file(s) to {} via {}", files.len(), destination, method),
            Action::Note { message } => message.clone(),
            Action::Section { title, .. } => format!("=== {} ===", title),
        }
    }
}

// ── Phase trait ───────────────────────────────────────────────────────────────

/// A build phase that can plan its work and execute it.
pub trait Phase {
    fn name(&self) -> &str;
    fn plan(&self) -> Result<Vec<Action>>;
}

// ── ActionExecutor ────────────────────────────────────────────────────────────

pub struct ActionExecutor {
    pub dry_run: bool,
}

impl ActionExecutor {
    pub fn new(dry_run: bool) -> Self { ActionExecutor { dry_run } }

    /// Print the dry-run plan for a list of actions.
    pub fn print_plan(&self, actions: &[Action], indent: usize) {
        let pad = "  ".repeat(indent);
        for action in actions {
            match action {
                Action::Section { title, actions: sub } => {
                    println!("{}[{}]", pad, title);
                    self.print_plan(sub, indent + 1);
                }
                Action::Download { cache_hit: true, .. } => {
                    let style = console::Style::new().dim();
                    println!("{}{}", pad, style.apply_to(action.describe()));
                }
                _ => {
                    println!("{}{}", pad, action.describe());
                }
            }
        }
    }

    /// Print a dry-run summary.
    pub fn print_summary(kernel_mode: &str, image_size_mib: u32) {
        println!();
        println!("=== Dry-Run Summary ===");
        let time_est = match kernel_mode {
            "build" => "60–120 minutes (kernel build)",
            "apk" | "firmware" => "5–15 minutes",
            _ => "unknown",
        };
        println!("  Estimated time: {}", time_est);
        println!("  Estimated disk: ~{} GiB (build) + {} MiB (image)",
            if kernel_mode == "build" { 8 } else { 2 },
            image_size_mib
        );
    }
}