// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

// ── Signal handling ───────────────────────────────────────────────────────────

static SHUTDOWN_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

pub fn shutdown_requested() -> bool {
    SHUTDOWN_FLAG.get()
        .map(|f| f.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Hard-bail if SIGINT/SIGTERM was raised. Cheap to call between long
/// subprocesses (kernel `make`, `xz -9 -T0`, mke2fs walk, dd into image).
/// Lets the caller fail fast with a clean error instead of leaving a half-
/// partitioned image on disk because the foreground process group caught
/// the signal and the Rust side never noticed.
pub fn bail_if_aborted() -> anyhow::Result<()> {
    if shutdown_requested() {
        anyhow::bail!("Build aborted by signal (SIGINT/SIGTERM).");
    }
    Ok(())
}

/// Install SIGTERM and SIGINT handlers that set the global shutdown flag.
/// Safe to call once at startup.
pub fn install_signal_handlers() {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::flag;
    let flag_arc = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&flag_arc))
        .expect("Failed to register SIGTERM handler");
    flag::register(SIGINT, Arc::clone(&flag_arc))
        .expect("Failed to register SIGINT handler");
    // Store in global — ignore if already initialized (safe to call twice)
    let _ = SHUTDOWN_FLAG.set(flag_arc);
}

// ── TempDir ───────────────────────────────────────────────────────────────────

/// RAII guard that creates and deletes a temporary directory.
/// Call `.persist()` to keep the directory after the guard is dropped.
pub struct TempDir {
    path: Option<PathBuf>,
}

impl TempDir {
    pub fn new(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        let path = parent.join(format!("{}_{}", prefix, std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(TempDir { path: Some(path) })
    }

    pub fn path(&self) -> &Path { self.path.as_deref().expect("TempDir already persisted") }

    pub fn persist(mut self) -> PathBuf { self.path.take().expect("already persisted") }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            if p.exists() {
                if let Err(e) = std::fs::remove_dir_all(p) {
                    log::error!(
                        "Failed to remove temp dir '{}': {}. Remove manually: rm -rf '{}'",
                        p.display(), e, p.display()
                    );
                }
            }
        }
    }
}

// ── TempFile ──────────────────────────────────────────────────────────────────

pub struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    pub fn new(parent: &Path, name: &str) -> Self {
        TempFile { path: Some(parent.join(name)) }
    }

    pub fn path(&self) -> &Path { self.path.as_deref().expect("TempFile already persisted") }

    pub fn persist(mut self) -> PathBuf { self.path.take().expect("already persisted") }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            if p.exists() {
                if let Err(e) = std::fs::remove_file(p) {
                    log::error!(
                        "Failed to remove temp file '{}': {}. Remove manually.",
                        p.display(), e
                    );
                }
            }
        }
    }
}

// ── ChrootEnv ─────────────────────────────────────────────────────────────────

/// RAII guard for a bwrap chroot directory.
/// On drop: removes the qemu-aarch64-static binary (if present) and the full directory.
pub struct ChrootEnv {
    path: Option<PathBuf>,
}

impl ChrootEnv {
    pub fn new(path: PathBuf) -> Self { ChrootEnv { path: Some(path) } }
    pub fn path(&self) -> &Path { self.path.as_deref().expect("ChrootEnv already released") }
    pub fn release(mut self) -> PathBuf { self.path.take().expect("already released") }
}

impl Drop for ChrootEnv {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            // Remove qemu static binary from chroot
            let qemu = p.join("usr/bin/qemu-aarch64-static");
            if qemu.exists() { let _ = std::fs::remove_file(&qemu); }

            if p.exists() {
                if let Err(e) = std::fs::remove_dir_all(p) {
                    log::error!(
                        "Failed to remove chroot dir '{}': {}. Remove manually: rm -rf '{}'",
                        p.display(), e, p.display()
                    );
                }
            }
        }
    }
}

// ── ImageFile ─────────────────────────────────────────────────────────────────

/// RAII guard for a partially-assembled .img file.
/// If `.finalize()` is not called, the file is deleted on drop.
pub struct ImageFile {
    path: Option<PathBuf>,
}

impl ImageFile {
    pub fn new(path: PathBuf) -> Self { ImageFile { path: Some(path) } }
    pub fn path(&self) -> &Path { self.path.as_deref().expect("ImageFile already finalized") }

    /// Mark the image as complete — it will NOT be deleted on drop.
    pub fn finalize(mut self) -> PathBuf { self.path.take().expect("already finalized") }
}

impl Drop for ImageFile {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            if p.exists() {
                log::warn!(
                    "Build failed — removing partial image '{}'. If you want to inspect it, \
                     cancel deletion with Ctrl-C.",
                    p.display()
                );
                if let Err(e) = std::fs::remove_file(p) {
                    log::error!(
                        "Failed to remove partial image '{}': {}. Remove manually.",
                        p.display(), e
                    );
                }
            }
        }
    }
}