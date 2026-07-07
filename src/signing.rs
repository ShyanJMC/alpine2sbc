// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::path::{Path, PathBuf};

use crate::secret::SecretString;

// ── Signing config ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct SigningConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When true AND `enabled`, a missing key is a hard build failure
    /// instead of a warn-and-skip. Default false preserves the dev-build
    /// fast path: unsigned image, build still succeeds.
    #[serde(default)]
    pub required: bool,
    pub key_env: Option<String>,
    pub key_path: Option<String>,
    pub password_env: Option<String>,
}

fn default_true() -> bool { true }

impl SigningConfig {
    pub fn resolve_key_path(&self) -> Option<PathBuf> {
        // env var takes priority
        if let Some(ref env) = self.key_env {
            if let Ok(val) = std::env::var(env) {
                return Some(PathBuf::from(val));
            }
        }
        if let Some(ref p) = self.key_path {
            let expanded = expand_tilde(p);
            return Some(PathBuf::from(expanded));
        }
        // Default location
        dirs_default_key()
    }

    pub fn resolve_password(&self) -> Option<SecretString> {
        let env = self.password_env.as_deref().unwrap_or("SBC_SIGNING_PASSWORD");
        std::env::var(env).ok().map(crate::secret::Secret::new)
    }
}

fn expand_tilde(s: &str) -> String {
    if s.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{}/{}", home, &s[2..]);
        }
    }
    s.to_string()
}

fn dirs_default_key() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("alpine-sbc-builder")
            .join("minisign.key")
    })
}

// ── Sign an image ─────────────────────────────────────────────────────────────

/// Sign `image_path` → `image_path.minisig`. Returns path to .minisig or None if skipped.
pub fn sign_image(
    image_path: &Path,
    config: &SigningConfig,
    trusted_comment: &str,
    dry_run: bool,
) -> Result<Option<PathBuf>> {
    if !config.enabled {
        info!("Signing disabled in config — skipping");
        return Ok(None);
    }

    let key_path = match config.resolve_key_path() {
        Some(p) if p.exists() => p,
        Some(p) => {
            if config.required {
                bail!(
                    "Signing key not found at '{}' and [signing].required=true — refusing to ship unsigned image. \
                     Set SBC_SIGNING_KEY or configure [signing].key_path.",
                    p.display()
                );
            }
            warn!(
                "Signing key not found at '{}' — skipping image signing. \
                 Set SBC_SIGNING_KEY or configure [signing].key_path.",
                p.display()
            );
            return Ok(None);
        }
        None => {
            if config.required {
                bail!("[signing].required=true but no signing key path could be resolved (no env var, no key_path, no default).");
            }
            warn!("No signing key configured — skipping image signing.");
            return Ok(None);
        }
    };

    let sig_path = sig_path_for(image_path);

    if dry_run {
        println!("[DRY-RUN] Would sign: {} → {}", image_path.display(), sig_path.display());
        println!("  Key: {}", key_path.display());
        println!("  Comment: {}", trusted_comment);
        return Ok(Some(sig_path));
    }

    let password = config.resolve_password();

    // Use `minisign` binary: minisign -S -s key -m file -t "comment" -x sig
    // Password via stdin if provided (never as arg).
    let mut args = vec![
        "-S".to_string(),
        "-s".to_string(), key_path.to_string_lossy().to_string(),
        "-m".to_string(), image_path.to_string_lossy().to_string(),
        "-t".to_string(), trusted_comment.to_string(),
        "-x".to_string(), sig_path.to_string_lossy().to_string(),
    ];

    if password.is_some() {
        args.push("-W".to_string()); // read password from stdin
    }

    let mut cmd = std::process::Command::new("minisign");
    cmd.args(&args)
       .env_clear()
       .stdin(std::process::Stdio::piped())
       .stdout(std::process::Stdio::inherit())
       .stderr(std::process::Stdio::inherit());

    let mut child = cmd.spawn()
        .with_context(|| "Failed to spawn minisign — is it installed?")?;

    if let Some(pwd) = password {
        use std::io::Write;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(pwd.expose().as_bytes())
                .context("Failed to write password to minisign stdin")?;
        }
    }

    let status = child.wait().context("minisign process error")?;
    if !status.success() {
        bail!("minisign failed with exit code {:?}", status.code());
    }

    info!("Image signed: {}", sig_path.display());
    Ok(Some(sig_path))
}

// ── Verify an image ───────────────────────────────────────────────────────────

/// Verify `image_path` against `.minisig` using any public key in `keys_dir`.
pub fn verify_image_signature(image_path: &Path, keys_dir: &Path) -> Result<()> {
    let sig_path = sig_path_for(image_path);
    if !sig_path.exists() {
        bail!("Signature file not found: {}", sig_path.display());
    }

    let sig_data = std::fs::read(&sig_path)
        .with_context(|| format!("Cannot read signature: {}", sig_path.display()))?;
    let image_data = std::fs::read(image_path)
        .with_context(|| format!("Cannot read image: {}", image_path.display()))?;

    let sig = minisign_verify::Signature::decode(&String::from_utf8_lossy(&sig_data))
        .map_err(|e| anyhow::anyhow!("Cannot parse signature: {}", e))?;

    let pub_keys = collect_public_keys(keys_dir)?;
    if pub_keys.is_empty() {
        bail!("No public keys found in {}", keys_dir.display());
    }

    let mut last_err = String::new();
    for (path, key) in &pub_keys {
        match key.verify(&image_data, &sig, false) {
            Ok(_) => {
                info!("Signature valid (key: {})", path.display());
                info!("Trusted comment: {}", sig.trusted_comment());
                return Ok(());
            }
            Err(e) => { last_err = e.to_string(); }
        }
    }

    bail!(
        "Signature verification failed against all {} key(s) in {}.\nLast error: {}",
        pub_keys.len(), keys_dir.display(), last_err
    )
}

fn collect_public_keys(keys_dir: &Path) -> Result<Vec<(PathBuf, minisign_verify::PublicKey)>> {
    let mut keys = vec![];
    if !keys_dir.exists() {
        return Ok(keys);
    }
    for entry in std::fs::read_dir(keys_dir)
        .with_context(|| format!("Cannot read keys directory: {}", keys_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("pub") {
            let content = std::fs::read_to_string(&path)
                .with_context(|| format!("Cannot read public key: {}", path.display()))?;
            match minisign_verify::PublicKey::from_base64(&content.trim()) {
                Ok(key) => keys.push((path, key)),
                Err(e) => warn!("Skipping invalid public key {}: {}", path.display(), e),
            }
        }
    }
    Ok(keys)
}

pub fn sig_path_for(image_path: &Path) -> PathBuf {
    let mut p = image_path.to_path_buf();
    let ext = p.extension()
        .map(|e| format!("{}.minisig", e.to_string_lossy()))
        .unwrap_or_else(|| "minisig".to_string());
    p.set_extension(ext);
    p
}

/// Build the trusted comment string embedded in the signature.
pub fn build_trusted_comment(
    board: &str,
    variant: Option<&str>,
    kernel_version: Option<&str>,
) -> String {
    let mut parts = vec![
        format!("alpine-sbc-builder v{}", env!("CARGO_PKG_VERSION")),
        format!("board={}", board),
    ];
    if let Some(v) = variant {
        parts.push(format!("variant={}", v));
    }
    if let Some(kv) = kernel_version {
        parts.push(format!("kernel={}", kv));
    }
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    parts.push(format!("date={}", date));
    parts.join(" | ")
}