// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use indicatif::{ProgressBar, ProgressStyle};
use log::{debug, info, warn};
use std::io::IsTerminal;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ── CI / terminal detection ───────────────────────────────────────────────────

pub fn is_ci() -> bool {
    std::env::var("CI").is_ok()
        || std::env::var("GITHUB_ACTIONS").is_ok()
        || std::env::var("GITLAB_CI").is_ok()
        || std::env::var("JENKINS_URL").is_ok()
        || std::env::var("BUILDKITE").is_ok()
        || std::env::var("CIRCLECI").is_ok()
}

pub fn is_interactive() -> bool {
    !is_ci() && std::io::stderr().is_terminal()
}

// ── Kernel progress parser ────────────────────────────────────────────────────

/// Parse `[  42%] Building C object ...` → Some(42)
pub fn parse_make_percent(line: &str) -> Option<u32> {
    let line = line.trim_start();
    if !line.starts_with('[') { return None; }
    let close = line.find(']')?;
    let inner = line[1..close].trim();
    inner.strip_suffix('%')?.trim().parse().ok()
}

// ── KernelProgress ────────────────────────────────────────────────────────────

pub struct KernelProgress {
    bar: Option<ProgressBar>,
    highest: AtomicU32,
    last_line: Mutex<String>,
    interactive: bool,
}

impl KernelProgress {
    pub fn new() -> Self {
        let interactive = is_interactive();
        let bar = if interactive {
            let b = ProgressBar::new(100);
            b.set_style(
                ProgressStyle::with_template(
                    "[{elapsed_precise}] [{bar:40.cyan/blue}] {pos:>3}% | ETA {eta} | {msg}",
                )
                .unwrap()
                .progress_chars("=>-"),
            );
            b.set_message("starting...");
            Some(b)
        } else {
            None
        };
        KernelProgress {
            bar,
            highest: AtomicU32::new(0),
            last_line: Mutex::new(String::new()),
            interactive,
        }
    }

    /// Call for every output line from make. Logs all lines at DEBUG level.
    pub fn update(&self, line: &str) {
        debug!("{}", line);

        if let Some(pct) = parse_make_percent(line) {
            let prev = self.highest.fetch_max(pct, Ordering::Relaxed);
            if pct > prev {
                // Store last non-percent line as message (trimmed build object path)
                let msg = summarize_make_line(line);
                if let Ok(mut ll) = self.last_line.lock() {
                    *ll = msg.clone();
                }
                if let Some(b) = &self.bar {
                    b.set_position(pct as u64);
                    b.set_message(msg);
                } else {
                    // CI: print every 10%
                    if pct % 10 == 0 {
                        info!("Kernel build: {}%", pct);
                    }
                }
            }
        } else if !line.trim().is_empty() {
            // Non-progress line: update message only
            if let Some(b) = &self.bar {
                let msg = summarize_make_line(line);
                b.set_message(msg);
            }
        }
    }

    pub fn finish(&self, success: bool) {
        if let Some(b) = &self.bar {
            if success {
                b.finish_with_message("done");
            } else {
                b.abandon_with_message("FAILED");
            }
        }
        notify_completion(success);
    }
}

fn summarize_make_line(line: &str) -> String {
    // `[42%] Building C object drivers/net/foo.c.o` → `drivers/net/foo.c.o`
    if let Some(bracket_end) = line.find(']') {
        let rest = line[bracket_end + 1..].trim();
        // Drop verb (Building/Linking/...) keep path
        let parts: Vec<&str> = rest.splitn(3, ' ').collect();
        if parts.len() >= 3 {
            return parts[2].to_string();
        }
        return rest.to_string();
    }
    line.trim().to_string()
}

// ── Completion notification ───────────────────────────────────────────────────

fn notify_completion(success: bool) {
    // Bell character for terminal notification
    if is_interactive() {
        eprint!("\x07");
    }
    // Signal files for external monitoring scripts
    let signal = if success { "BUILD_COMPLETE" } else { "BUILD_FAILED" };
    let _ = std::fs::write(signal, "");
}

// ── Watchdog thread ───────────────────────────────────────────────────────────

pub struct Watchdog {
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl Watchdog {
    /// Start watchdog. Warns at warn_mins, cancels (sets cancelled) at cancel_mins.
    pub fn start(
        warn_mins: u64,
        cancel_mins: u64,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();

        let thread = std::thread::spawn(move || {
            let start = Instant::now();
            let warn_at = Duration::from_secs(warn_mins * 60);
            let cancel_at = Duration::from_secs(cancel_mins * 60);
            let mut warned = false;

            loop {
                std::thread::sleep(Duration::from_secs(30));
                if stop2.load(Ordering::Relaxed) { break; }
                let elapsed = start.elapsed();
                if !warned && elapsed >= warn_at {
                    warn!(
                        "Kernel build running for {}min — expected to finish within {}min",
                        warn_mins, cancel_mins
                    );
                    warned = true;
                }
                if elapsed >= cancel_at {
                    warn!("Kernel build exceeded {}min limit — cancelling", cancel_mins);
                    cancelled.store(true, Ordering::Relaxed);
                    break;
                }
            }
        });

        Watchdog { thread: Some(thread), stop }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ── Disk monitor thread ───────────────────────────────────────────────────────

pub struct DiskMonitor {
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl DiskMonitor {
    pub fn start(workdir: &Path, cancelled: Arc<AtomicBool>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let path = workdir.to_path_buf();

        let thread = std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(60));
                if stop2.load(Ordering::Relaxed) { break; }

                let free = free_bytes(&path);
                let free_mib = free / (1024 * 1024);
                let gib_2 = 2 * 1024;
                let mib_500 = 500;

                if free_mib < mib_500 {
                    warn!("Critical: <500 MiB free on workdir — cancelling build");
                    cancelled.store(true, Ordering::Relaxed);
                    break;
                } else if free_mib < gib_2 {
                    warn!("Warning: <2 GiB free on workdir ({} MiB remaining)", free_mib);
                }
            }
        });

        DiskMonitor { thread: Some(thread), stop }
    }
}

impl Drop for DiskMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn free_bytes(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        let c_path = CString::new(path.to_string_lossy().as_ref()).unwrap_or_default();
        let mut stat: MaybeUninit<libc::statvfs> = MaybeUninit::uninit();
        let ret = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
        if ret == 0 {
            let s = unsafe { stat.assume_init() };
            return (s.f_bavail as u64) * (s.f_frsize as u64);
        }
    }
    u64::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_percent_basic() {
        assert_eq!(parse_make_percent("[  42%] Building C object foo.c.o"), Some(42));
    }

    #[test]
    fn parse_percent_100() {
        assert_eq!(parse_make_percent("[100%] Linking CXX executable main"), Some(100));
    }

    #[test]
    fn parse_percent_not_make_line() {
        assert_eq!(parse_make_percent("make: Entering directory '/build'"), None);
    }

    #[test]
    fn parse_percent_ld_line() {
        assert_eq!(parse_make_percent("  CC      drivers/foo.o"), None);
    }

    #[test]
    fn summarize_strips_verb() {
        let s = summarize_make_line("[42%] Building C object drivers/net/foo.c.o");
        assert_eq!(s, "drivers/net/foo.c.o");
    }

    #[test]
    fn summarize_no_bracket_returns_trimmed() {
        let s = summarize_make_line("  Entering directory");
        assert_eq!(s, "Entering directory");
    }
}

// ── Phase progress bar ────────────────────────────────────────────────────────

pub struct PhaseBar {
    bar: Option<ProgressBar>,
}

impl PhaseBar {
    pub fn new(total_phases: u64, current: u64, label: &str) -> Self {
        if !is_interactive() {
            return PhaseBar { bar: None };
        }
        let b = ProgressBar::new(total_phases);
        b.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] Phase {pos}/{len}: {msg}",
            )
            .unwrap(),
        );
        b.set_position(current);
        b.set_message(label.to_string());
        PhaseBar { bar: Some(b) }
    }

    pub fn finish(&self) {
        if let Some(b) = &self.bar {
            b.finish();
        }
    }
}