// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::path::Path;
use std::time::Duration;

// ── RetryConfig ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub backoff_factor: f64,
    pub max_delay: Duration,
    pub jitter: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        RetryConfig {
            max_attempts: 3,
            initial_delay: Duration::from_secs(2),
            backoff_factor: 2.0,
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryConfig {
    pub fn for_ci() -> Self {
        RetryConfig {
            max_attempts: 5,
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
            ..Default::default()
        }
    }

    pub fn for_git() -> Self {
        RetryConfig {
            max_attempts: 3,
            initial_delay: Duration::from_secs(10),
            backoff_factor: 3.0,
            max_delay: Duration::from_secs(300),
            jitter: true,
        }
    }

    fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let base = self.initial_delay.as_secs_f64()
            * self.backoff_factor.powi(attempt as i32);
        let capped = base.min(self.max_delay.as_secs_f64());
        let actual = if self.jitter {
            // Deterministic jitter: mix attempt number and current time nanos
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos();
            let factor = 0.75 + ((nanos as u64 ^ (attempt as u64 * 0x517cc1b727220a95)) % 1000) as f64 / 2000.0;
            capped * factor
        } else {
            capped
        };
        Duration::from_secs_f64(actual)
    }
}

// ── HTTP error classification ─────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum ErrorKind { Permanent, Transient, Unknown }

fn classify_http_status(code: u16) -> ErrorKind {
    match code {
        200..=299 => ErrorKind::Transient, // not an error, shouldn't happen here
        400 | 401 | 403 | 404 | 405 | 410 | 507 | 508 => ErrorKind::Permanent,
        408 | 409 | 429 | 500 | 502 | 503 | 504 => ErrorKind::Transient,
        _ => ErrorKind::Unknown,
    }
}

fn is_permanent_git_error(msg: &str) -> bool {
    [
        "Repository not found",
        "Authentication failed",
        "Permission denied",
        "fatal: bad object",
        "fatal: couldn't find remote ref",
    ]
    .iter()
    .any(|pat| msg.contains(pat))
}

fn is_permanent_apk_error(msg: &str) -> bool {
    [
        "No such package",
        "package not found",
        "unsatisfiable constraints",
    ]
    .iter()
    .any(|pat| msg.contains(pat))
}

// ── Mirror list for Alpine ─────────────────────────────────────────────────────

pub const ALPINE_MIRRORS: &[&str] = &[
    "https://dl-cdn.alpinelinux.org/alpine",
    "https://mirror.aarnet.edu.au/pub/alpine",
    "https://ftp.halifax.rwth-aachen.de/alpine",
    "https://mirrors.tuna.tsinghua.edu.cn/alpine",
    "https://mirror.leaseweb.com/alpine",
];

// ── DownloadSpec ──────────────────────────────────────────────────────────────

pub struct DownloadSpec {
    pub url: String,
    pub dest: std::path::PathBuf,
    pub expected_sha256: Option<String>,
    pub description: String,
    pub retry: RetryConfig,
    pub resumable: bool,
}

// ── download_with_retry ───────────────────────────────────────────────────────

pub fn download_with_retry(spec: &DownloadSpec) -> Result<()> {
    // Check cache
    if spec.dest.exists() {
        if let Some(ref expected) = spec.expected_sha256 {
            if crate::checksum::verify_sha256(&spec.dest, expected).is_ok() {
                info!("Using cached: {} (checksum OK)", spec.dest.display());
                return Ok(());
            }
            warn!("Cached file checksum mismatch — re-downloading");
            let _ = std::fs::remove_file(&spec.dest);
        } else {
            info!("Using cached: {} (no checksum configured)", spec.dest.display());
            return Ok(());
        }
    }

    let safe_url = crate::secret::sanitize_url_for_log(&spec.url);
    let mut last_error = String::new();

    for attempt in 0..spec.retry.max_attempts {
        if attempt > 0 {
            let delay = spec.retry.delay_for_attempt(attempt);
            warn!(
                "Download attempt {}/{} failed — retrying in {:.1}s: {}",
                attempt, spec.retry.max_attempts, delay.as_secs_f64(), last_error
            );
            std::thread::sleep(delay);
        }

        let mut curl_args = vec![
            "--location".to_string(),
            "--silent".to_string(),
            "--show-error".to_string(),
            "--fail".to_string(),
            "--connect-timeout".to_string(), "30".to_string(),
            "--max-time".to_string(), "3600".to_string(),
            "--retry".to_string(), "0".to_string(),
            "--user-agent".to_string(), format!("alpine2sbc/{}", env!("CARGO_PKG_VERSION")),
            "--output".to_string(), spec.dest.to_string_lossy().to_string(),
        ];

        if spec.resumable && spec.dest.exists() {
            curl_args.push("--continue-at".to_string());
            curl_args.push("-".to_string());
        }

        curl_args.push(spec.url.clone());

        let result = crate::cmd::run("curl", &curl_args, None);
        match result {
            Ok(_) => {
                // Verify checksum
                if let Some(ref expected) = spec.expected_sha256 {
                    match crate::checksum::verify_sha256(&spec.dest, expected) {
                        Ok(_) => {
                            info!("Download complete: {}", spec.description);
                            return Ok(());
                        }
                        Err(e) => {
                            warn!("Checksum mismatch (possible corruption) — retrying: {}", e);
                            let _ = std::fs::remove_file(&spec.dest);
                            last_error = format!("checksum: {}", e);
                            continue;
                        }
                    }
                }
                info!("Download complete: {}", spec.description);
                return Ok(());
            }
            Err(e) => {
                last_error = e.to_string();
                // Try to extract HTTP status from curl output
                if let Some(code) = extract_http_code(&last_error) {
                    if classify_http_status(code) == ErrorKind::Permanent {
                        bail!(
                            "Permanent HTTP {} error downloading {}: {}",
                            code, safe_url, last_error
                        );
                    }
                }
            }
        }
    }

    bail!(
        "Download failed after {} attempts: {}\nURL: {}\nCheck network connectivity.",
        spec.retry.max_attempts, last_error, safe_url
    )
}

fn extract_http_code(error_msg: &str) -> Option<u16> {
    // curl shows "The requested URL returned error: 404"
    if let Some(pos) = error_msg.rfind("error: ") {
        let rest = &error_msg[pos + 7..];
        rest.split_whitespace().next()?.parse().ok()
    } else {
        None
    }
}

// ── Alpine mirror fallback download ──────────────────────────────────────────

/// Try downloading from multiple Alpine mirrors. Fail immediately on checksum mismatch
/// (indicates tampering, not a transient error).
pub fn download_alpine_with_mirrors(
    path_suffix: &str,
    dest: &Path,
    expected_sha256: &str,
    description: &str,
) -> Result<()> {
    for mirror in ALPINE_MIRRORS {
        let url = format!("{}/{}", mirror, path_suffix);
        let safe = crate::secret::sanitize_url_for_log(&url);
        info!("Trying mirror: {}", safe);

        let spec = DownloadSpec {
            url: url.clone(),
            dest: dest.to_path_buf(),
            expected_sha256: Some(expected_sha256.to_string()),
            description: description.to_string(),
            retry: RetryConfig::default(),
            resumable: false,
        };

        match download_with_retry(&spec) {
            Ok(_) => return Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("checksum") {
                    bail!(
                        "Checksum mismatch from mirror {} — aborting (possible MITM attack). {}",
                        safe, msg
                    );
                }
                warn!("Mirror {} failed: {}", safe, msg);
                if dest.exists() { let _ = std::fs::remove_file(dest); }
            }
        }
    }
    bail!(
        "All Alpine mirrors failed for: {}. Check network connectivity.",
        description
    )
}

// ── git clone with retry ──────────────────────────────────────────────────────

pub fn git_clone_with_retry(
    url: &str,
    branch: &str,
    dest: &Path,
    retry: &RetryConfig,
) -> Result<()> {
    use crate::cmd::run_streaming;

    let safe_url = crate::secret::sanitize_url_for_log(url);
    let git_env: &[(&str, &str)] = &[
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o StrictHostKeyChecking=no"),
    ];

    let mut last_error = String::new();

    for attempt in 0..retry.max_attempts {
        if attempt > 0 {
            let delay = retry.delay_for_attempt(attempt);
            warn!(
                "git clone attempt {}/{} failed — retrying in {:.1}s",
                attempt, retry.max_attempts, delay.as_secs_f64()
            );
            std::thread::sleep(delay);

            // Remove partial clone before retry
            if dest.exists() {
                let _ = std::fs::remove_dir_all(dest);
            }
        }

        // Set env vars for this git invocation
        let args = [
            "clone", "--depth", "1", "--branch", branch, url,
            dest.to_str().context("Non-UTF8 dest path")?,
        ];

        let result = run_streaming("git", &args, None);
        match result {
            Ok(_) => {
                info!("git clone complete: {}", safe_url);
                return Ok(());
            }
            Err(e) => {
                last_error = e.to_string();
                if is_permanent_git_error(&last_error) {
                    bail!("Permanent git error cloning {}: {}", safe_url, last_error);
                }
            }
        }
    }

    let _ = git_env; // used conceptually but cmd::run_streaming doesn't expose env yet
    bail!(
        "git clone failed after {} attempts: {}\nRepo: {}",
        retry.max_attempts, last_error, safe_url
    )
}

// ── apk add with retry ────────────────────────────────────────────────────────

pub fn apk_add_with_retry(chroot_dir: &Path, packages: &[&str], retry: &RetryConfig) -> Result<()> {
    let pkg_list = packages.join(" ");
    let mut last_error = String::new();

    for attempt in 0..retry.max_attempts {
        if attempt > 0 {
            let delay = retry.delay_for_attempt(attempt);
            warn!(
                "apk add attempt {}/{} failed — clearing cache and retrying in {:.1}s",
                attempt, retry.max_attempts, delay.as_secs_f64()
            );
            std::thread::sleep(delay);
            // Clean APK cache to avoid stale index
            let cache = chroot_dir.join("var/cache/apk");
            if cache.exists() {
                for e in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }

        let cmd = format!("apk add --no-cache --no-progress {}", pkg_list);
        let result = crate::chroot::run_in_chroot(chroot_dir, &cmd);
        match result {
            Ok(_) => return Ok(()),
            Err(e) => {
                last_error = e.to_string();
                if is_permanent_apk_error(&last_error) {
                    bail!(
                        "Package not found: {}\n{}\nCheck that repositories are configured correctly.",
                        pkg_list, last_error
                    );
                }
            }
        }
    }

    bail!(
        "apk add failed after {} attempts for packages: {}\n{}",
        retry.max_attempts, pkg_list, last_error
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_404_is_permanent() {
        assert_eq!(classify_http_status(404), ErrorKind::Permanent);
    }

    #[test]
    fn http_503_is_transient() {
        assert_eq!(classify_http_status(503), ErrorKind::Transient);
    }

    #[test]
    fn http_429_is_transient() {
        assert_eq!(classify_http_status(429), ErrorKind::Transient);
    }

    #[test]
    fn http_403_is_permanent() {
        assert_eq!(classify_http_status(403), ErrorKind::Permanent);
    }

    #[test]
    fn git_repo_not_found_permanent() {
        assert!(is_permanent_git_error("fatal: Repository not found"));
    }

    #[test]
    fn git_network_error_not_permanent() {
        assert!(!is_permanent_git_error("Connection timed out"));
    }

    #[test]
    fn apk_no_such_package_permanent() {
        assert!(is_permanent_apk_error("ERROR: No such package: foobar"));
    }

    #[test]
    fn apk_unsatisfiable_permanent() {
        assert!(is_permanent_apk_error("unsatisfiable constraints"));
    }

    #[test]
    fn apk_network_error_not_permanent() {
        assert!(!is_permanent_apk_error("fetch failed: connection refused"));
    }

    #[test]
    fn backoff_increases_with_attempt() {
        let cfg = RetryConfig { jitter: false, ..Default::default() };
        let d0 = cfg.delay_for_attempt(0);
        let d1 = cfg.delay_for_attempt(1);
        let d2 = cfg.delay_for_attempt(2);
        assert!(d1 > d0, "attempt 1 delay must exceed attempt 0");
        assert!(d2 > d1, "attempt 2 delay must exceed attempt 1");
    }

    #[test]
    fn backoff_capped_at_max() {
        let cfg = RetryConfig {
            jitter: false,
            max_delay: Duration::from_secs(10),
            ..Default::default()
        };
        let d = cfg.delay_for_attempt(100);
        assert!(d <= Duration::from_secs(10) + Duration::from_millis(1));
    }

    #[test]
    fn extract_http_code_from_curl_msg() {
        let msg = "The requested URL returned error: 404 Not Found";
        assert_eq!(super::extract_http_code(msg), Some(404));
    }

    #[test]
    fn extract_http_code_none_when_missing() {
        assert_eq!(super::extract_http_code("Connection refused"), None);
    }
}

// ── Network preflight check ───────────────────────────────────────────────────

/// HEAD-check all URLs the build will need. Collect all failures before bailing.
pub fn preflight_check_urls(urls: &[(&str, &str)]) -> Result<()> {
    let mut failures: Vec<String> = vec![];

    for (url, description) in urls {
        let safe = crate::secret::sanitize_url_for_log(url);
        let result = crate::cmd::run(
            "curl",
            &[
                "--head", "--silent", "--fail",
                "--connect-timeout", "10",
                "--max-time", "15",
                *url,
            ],
            None,
        );
        match result {
            Ok(_) => info!("Network OK: {} ({})", safe, description),
            Err(e) => {
                failures.push(format!("  - {} ({}): {}", safe, description, e));
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "Network preflight failed — cannot reach required URLs:\n{}\n\
             Check your network connection and DNS resolution.",
            failures.join("\n")
        );
    }
    Ok(())
}