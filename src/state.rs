// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

// ── Phase status ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PhaseStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
}

impl Default for PhaseStatus {
    fn default() -> Self { PhaseStatus::Pending }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PhaseState {
    pub status: PhaseStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<HashMap<String, String>>,
}

// ── Phases table ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Phases {
    pub validate: PhaseState,
    pub prepare: PhaseState,
    pub kernel: PhaseState,
    pub uboot: PhaseState,
    pub rootfs: PhaseState,
    pub image: PhaseState,
    pub publish: PhaseState,
}

// ── History (for ETA estimation) ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PhaseHistory {
    pub recent_durations_secs: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct History {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<PhaseHistory>,
}

// ── Top-level build state ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateMeta {
    pub builder_version: String,
    pub config_hash: String,
    pub board: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    pub started_at: String,
    pub last_updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildState {
    pub meta: StateMeta,
    pub phases: Phases,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<History>,
}

impl BuildState {
    pub fn new(board: &str, variant: Option<&str>, config_hash: &str) -> Self {
        let now = now_iso();
        BuildState {
            meta: StateMeta {
                builder_version: env!("CARGO_PKG_VERSION").to_string(),
                config_hash: config_hash.to_string(),
                board: board.to_string(),
                variant: variant.map(str::to_string),
                started_at: now.clone(),
                last_updated_at: now,
            },
            phases: Phases::default(),
            history: None,
        }
    }

    pub fn load(workdir: &Path) -> Result<Self> {
        let path = state_path(workdir);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read state file: {}", path.display()))?;
        toml::from_str(&content)
            .with_context(|| format!("Cannot parse state file: {}", path.display()))
    }

    pub fn save(&mut self, workdir: &Path) -> Result<()> {
        self.meta.last_updated_at = now_iso();
        let path = state_path(workdir);
        let tmp = workdir.join(".state.toml.tmp");
        let content = toml::to_string_pretty(self).context("Failed to serialize state")?;
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("Cannot create tmp state: {}", tmp.display()))?;
            f.write_all(content.as_bytes())?;
            f.flush()?;
            // sync_all so the bytes are durable BEFORE the rename. Without
            // this, a power loss between rename and the kernel flushing the
            // tmp file leaves a rename-target pointing at a zero-length
            // inode — `--resume` then crashes parsing empty TOML, or worse,
            // skips a phase it has not actually completed.
            f.sync_all()
                .with_context(|| format!("Failed to fsync state tmp: {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("Cannot rename state tmp: {}", path.display()))
    }

    pub fn phase_mut(&mut self, name: &str) -> Option<&mut PhaseState> {
        match name {
            "validate" => Some(&mut self.phases.validate),
            "prepare"  => Some(&mut self.phases.prepare),
            "kernel"   => Some(&mut self.phases.kernel),
            "uboot"    => Some(&mut self.phases.uboot),
            "rootfs"   => Some(&mut self.phases.rootfs),
            "image"    => Some(&mut self.phases.image),
            "publish"  => Some(&mut self.phases.publish),
            _ => None,
        }
    }

    pub fn phase(&self, name: &str) -> Option<&PhaseState> {
        match name {
            "validate" => Some(&self.phases.validate),
            "prepare"  => Some(&self.phases.prepare),
            "kernel"   => Some(&self.phases.kernel),
            "uboot"    => Some(&self.phases.uboot),
            "rootfs"   => Some(&self.phases.rootfs),
            "image"    => Some(&self.phases.image),
            "publish"  => Some(&self.phases.publish),
            _ => None,
        }
    }

    pub fn is_completed(&self, phase: &str) -> bool {
        self.phase(phase).map(|p| p.status == PhaseStatus::Completed).unwrap_or(false)
    }

    pub fn mark_running(&mut self, phase: &str, workdir: &Path) -> Result<()> {
        if let Some(p) = self.phase_mut(phase) {
            p.status = PhaseStatus::Running;
            p.started_at = Some(now_iso());
            p.error = None;
        }
        self.save(workdir)
    }

    pub fn mark_completed(&mut self, phase: &str, workdir: &Path) -> Result<()> {
        if let Some(p) = self.phase_mut(phase) {
            let duration = p.started_at.as_ref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|start| {
                    (chrono::Utc::now() - start.with_timezone(&chrono::Utc))
                        .num_seconds()
                        .max(0) as u64
                });
            p.status = PhaseStatus::Completed;
            p.completed_at = Some(now_iso());
            p.duration_secs = duration;
            if let Some(d) = duration {
                if phase == "kernel" {
                    self.record_kernel_duration(d);
                }
            }
        }
        self.save(workdir)
    }

    pub fn mark_failed(&mut self, phase: &str, error: &str, workdir: &Path) -> Result<()> {
        if let Some(p) = self.phase_mut(phase) {
            p.status = PhaseStatus::Failed;
            p.failed_at = Some(now_iso());
            p.error = Some(error.to_string());
        }
        self.save(workdir)
    }

    /// Treat `running` phases as failed on resume (process died mid-phase).
    pub fn recover_running_phases(&mut self) {
        for phase in &["validate", "prepare", "kernel", "uboot", "rootfs", "image", "publish"] {
            if let Some(p) = self.phase_mut(phase) {
                if p.status == PhaseStatus::Running {
                    p.status = PhaseStatus::Failed;
                    p.error = Some("Interrupted (process died)".to_string());
                }
            }
        }
    }

    /// Invalidate phases downstream of changed config fields.
    pub fn invalidate_for_changes(&mut self, changed_fields: &[&str]) {
        let mut inv: std::collections::HashSet<&str> = Default::default();
        for f in changed_fields {
            match *f {
                "kernel.build.branch" | "kernel.build.commit" | "kernel.mode" => {
                    inv.extend(&["kernel", "rootfs", "image"]);
                }
                s if s.starts_with("uboot") => { inv.extend(&["uboot", "image"]); }
                s if s.starts_with("packages") => { inv.extend(&["rootfs", "image"]); }
                s if s.starts_with("user") || s.starts_with("sudo")
                    || s.starts_with("services") || s.starts_with("network") => {
                    inv.extend(&["rootfs", "image"]);
                }
                "image.image_size_mib" => { inv.insert("image"); }
                "image.hostname" | "image.timezone" => { inv.extend(&["rootfs", "image"]); }
                s if s.starts_with("publish") => { inv.insert("publish"); }
                _ => {}
            }
        }
        for phase in &inv {
            if let Some(p) = self.phase_mut(phase) {
                if p.status == PhaseStatus::Completed {
                    p.status = PhaseStatus::Pending;
                    p.completed_at = None;
                    p.failed_at = None;
                    p.error = None;
                }
            }
        }
    }

    pub fn estimated_kernel_duration_secs(&self) -> Option<u64> {
        self.history.as_ref()?.kernel.as_ref().map(|h| median(&h.recent_durations_secs))
    }

    fn record_kernel_duration(&mut self, secs: u64) {
        let hist = self.history.get_or_insert(History::default());
        let ph = hist.kernel.get_or_insert(PhaseHistory::default());
        ph.recent_durations_secs.push(secs);
        if ph.recent_durations_secs.len() > 5 {
            ph.recent_durations_secs.remove(0);
        }
    }
}

fn median(v: &[u64]) -> u64 {
    if v.is_empty() { return 0; }
    let mut s = v.to_vec();
    s.sort_unstable();
    let m = s.len() / 2;
    if s.len() % 2 == 0 { (s[m - 1] + s[m]) / 2 } else { s[m] }
}

fn state_path(workdir: &Path) -> PathBuf { workdir.join(".state.toml") }

pub fn state_exists(workdir: &Path) -> bool { state_path(workdir).exists() }

pub fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

// ── WorkdirLock ───────────────────────────────────────────────────────────────

pub struct WorkdirLock {
    path: PathBuf,
}

impl WorkdirLock {
    pub fn acquire(workdir: &Path) -> Result<Self> {
        let path = workdir.join(".lock");
        if path.exists() {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            let pid: u32 = content.trim().parse().unwrap_or(0);
            if pid > 0 && Path::new(&format!("/proc/{}", pid)).exists() {
                bail!(
                    "Workdir '{}' is locked by PID {}.\n\
                     Another build may be running. If not, delete '{}' manually.",
                    workdir.display(), pid, path.display()
                );
            }
            let _ = std::fs::remove_file(&path);
        }
        std::fs::write(&path, std::process::id().to_string())
            .with_context(|| format!("Cannot write workdir lock: {}", path.display()))?;
        Ok(WorkdirLock { path })
    }
}

impl Drop for WorkdirLock {
    fn drop(&mut self) {
        if self.path.exists() {
            if let Err(e) = std::fs::remove_file(&self.path) {
                log::error!(
                    "Failed to remove workdir lock '{}': {}. Delete manually.",
                    self.path.display(), e
                );
            }
        }
    }
}

// ── Config hashing ─────────────────────────────────────────────────────────────

/// SHA-256 of concatenated config files (config.toml + board.toml + optional variant.toml).
pub fn hash_config_files(paths: &[&Path]) -> Result<String> {
    let mut hasher = Sha256::new();
    for path in paths {
        if path.exists() {
            let mut f = std::fs::File::open(path)
                .with_context(|| format!("Cannot open for hashing: {}", path.display()))?;
            let mut buf = [0u8; 65536];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 { break; }
                hasher.update(&buf[..n]);
            }
        }
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}