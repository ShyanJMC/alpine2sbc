// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

// ── Hook types ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HookKind {
    PreBuild,
    PostValidate,
    PostKernel,
    PreRootfs,
    InRootfs,
    PreInitramfs,
    PostImage,
    OnSuccess,
    OnFailure,
}

impl HookKind {
    pub fn name(&self) -> &str {
        match self {
            HookKind::PreBuild       => "pre_build",
            HookKind::PostValidate   => "post_validate",
            HookKind::PostKernel     => "post_kernel",
            HookKind::PreRootfs      => "pre_rootfs",
            HookKind::InRootfs       => "in_rootfs",
            HookKind::PreInitramfs   => "pre_initramfs",
            HookKind::PostImage      => "post_image",
            HookKind::OnSuccess      => "on_success",
            HookKind::OnFailure      => "on_failure",
        }
    }

    pub fn runs_in_chroot(&self) -> bool {
        matches!(self, HookKind::InRootfs | HookKind::PreInitramfs)
    }

    pub fn default_timeout(&self) -> Duration {
        if self.runs_in_chroot() {
            Duration::from_secs(1800)
        } else {
            Duration::from_secs(300)
        }
    }
}

// ── Hook execution context ────────────────────────────────────────────────────

pub struct HookContext<'a> {
    pub board: &'a str,
    pub variant: Option<&'a str>,
    pub board_display: &'a str,
    pub soc: &'a str,
    pub alpine_version: &'a str,
    pub workdir: &'a Path,
    pub config_path: &'a Path,
    pub dry_run: bool,
    pub phase: &'a str,
    // Phase-specific extras
    pub extras: HashMap<&'a str, String>,
}

impl<'a> HookContext<'a> {
    pub fn base_env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("SBC_BUILDER_VERSION".into(), env!("CARGO_PKG_VERSION").to_string()),
            ("SBC_BOARD".into(), self.board.to_string()),
            ("SBC_VARIANT".into(), self.variant.unwrap_or("").to_string()),
            ("SBC_BOARD_DISPLAY".into(), self.board_display.to_string()),
            ("SBC_SOC".into(), self.soc.to_string()),
            ("SBC_ALPINE_VERSION".into(), self.alpine_version.to_string()),
            ("SBC_WORKDIR".into(), self.workdir.to_string_lossy().to_string()),
            ("SBC_CONFIG".into(), self.config_path.to_string_lossy().to_string()),
            ("SBC_DRY_RUN".into(), if self.dry_run { "1" } else { "0" }.to_string()),
            ("SBC_PHASE".into(), self.phase.to_string()),
        ];
        for (k, v) in &self.extras {
            env.push((k.to_string(), v.clone()));
        }
        env
    }
}

// ── Hook output file ──────────────────────────────────────────────────────────

pub struct HookOutput {
    /// For post_kernel: path to a signed APK if the hook produced one
    pub signed_kernel_apk: Option<PathBuf>,
}

fn read_hook_output(workdir: &Path, phase: &str) -> Option<HookOutput> {
    let path = workdir.join("hook-output").join(format!("{}.toml", phase));
    if !path.exists() { return None; }
    let content = std::fs::read_to_string(&path).ok()?;
    let table: toml::Value = toml::from_str(&content).ok()?;
    Some(HookOutput {
        signed_kernel_apk: table
            .get("kernel")
            .and_then(|k| k.get("signed_apk"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from),
    })
}

// ── Run a host hook ───────────────────────────────────────────────────────────

pub fn run_host_hook(
    script_path: &Path,
    kind: &HookKind,
    ctx: &HookContext,
    timeout: Option<Duration>,
    dry_run: bool,
) -> Result<Option<HookOutput>> {
    if dry_run {
        println!("[DRY-RUN] Would execute hook: {}", script_path.display());
        println!("  With environment:");
        for (k, v) in ctx.base_env() {
            println!("    {}={}", k, v);
        }
        return Ok(None);
    }

    info!("Running hook: {} ({})", kind.name(), script_path.display());

    let timeout = timeout.unwrap_or_else(|| kind.default_timeout());
    let workdir = ctx.config_path.parent().unwrap_or(ctx.workdir);

    // Only pass safe env vars + SBC_* vars
    let env = ctx.base_env();

    let mut child = Command::new(script_path)
        .current_dir(workdir)
        .env_clear()
        .envs(crate::secret::SAFE_ENV_VARS.iter().filter_map(|k| {
            std::env::var(k).ok().map(|v| (*k, v))
        }))
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("Failed to spawn hook: {}", script_path.display()))?;

    // Wait with timeout
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(s) => break s,
            None => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    // Give 5s for clean exit after SIGTERM, then SIGKILL
                    std::thread::sleep(Duration::from_secs(5));
                    let _ = child.kill();
                    bail!(
                        "Hook '{}' timed out after {}s",
                        script_path.display(), timeout.as_secs()
                    );
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    };

    match status.code() {
        Some(0) => {
            info!("Hook {} completed successfully", kind.name());
            Ok(read_hook_output(ctx.workdir, kind.name()))
        }
        Some(2) => {
            warn!("Hook {} returned exit code 2 (non-fatal warning) — continuing", kind.name());
            Ok(None)
        }
        Some(126) => bail!("Hook '{}' is not executable", script_path.display()),
        Some(127) => bail!("Hook '{}' not found or interpreter missing", script_path.display()),
        Some(code) => bail!("Hook '{}' failed with exit code {}", script_path.display(), code),
        None => bail!("Hook '{}' killed by signal", script_path.display()),
    }
}

// ── Run a chroot hook ─────────────────────────────────────────────────────────

pub fn run_chroot_hook(
    script_path: &Path,
    kind: &HookKind,
    chroot_dir: &Path,
    ctx: &HookContext,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        println!("[DRY-RUN] Would execute chroot hook: {}", script_path.display());
        return Ok(());
    }

    let script_name = script_path
        .file_name()
        .context("Hook has no filename")?
        .to_string_lossy();

    // Copy script into chroot
    let chroot_script = chroot_dir.join("tmp").join(script_name.as_ref());
    std::fs::create_dir_all(chroot_dir.join("tmp"))?;
    std::fs::copy(script_path, &chroot_script)
        .with_context(|| format!("Cannot copy hook script into chroot: {}", script_path.display()))?;

    // Make executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&chroot_script, std::fs::Permissions::from_mode(0o755))?;
    }

    let env_str = ctx.base_env()
        .iter()
        .map(|(k, v)| format!("export {}='{}'; ", k, v.replace('\'', "'\\''")))
        .collect::<String>();

    let cmd = format!("{} /tmp/{}", env_str, script_name);
    let result = crate::chroot::run_in_chroot(chroot_dir, &cmd);

    // Remove script from chroot
    let _ = std::fs::remove_file(&chroot_script);

    result.with_context(|| format!("Chroot hook '{}' failed", kind.name()))
}

// ── Validate hooks at Phase 1 ────────────────────────────────────────────────

pub fn validate_hooks(hooks: &HashMap<HookKind, PathBuf>) -> Result<()> {
    let mut errors: Vec<String> = vec![];

    for (kind, path) in hooks {
        if !path.exists() {
            errors.push(format!("  hooks.{}: '{}' does not exist", kind.name(), path.display()));
            continue;
        }

        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("  hooks.{}: cannot stat '{}': {}", kind.name(), path.display(), e));
                continue;
            }
        };

        if meta.len() == 0 {
            errors.push(format!("  hooks.{}: '{}' is empty", kind.name(), path.display()));
            continue;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                errors.push(format!(
                    "  hooks.{}: '{}' is not executable (chmod +x)",
                    kind.name(), path.display()
                ));
            }
        }

        // Check for shebang
        let content = std::fs::read_to_string(path).unwrap_or_default();
        if !content.starts_with("#!") {
            errors.push(format!(
                "  hooks.{}: '{}' has no shebang line (#!/bin/sh, etc.)",
                kind.name(), path.display()
            ));
        }
    }

    if !errors.is_empty() {
        bail!(
            "Hook validation failed:\n{}\n\nFix these issues before the build starts.",
            errors.join("\n")
        );
    }
    Ok(())
}