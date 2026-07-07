// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::debug;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

static INFO_LOG: OnceLock<Mutex<File>> = OnceLock::new();
static ERROR_LOG: OnceLock<Mutex<File>> = OnceLock::new();

pub fn init_logs() -> Result<()> {
    std::fs::create_dir_all("logs").context("create logs/")?;
    let info = OpenOptions::new()
        .create(true)
        .append(true)
        .open("logs/info.log")
        .context("open logs/info.log")?;
    let error = OpenOptions::new()
        .create(true)
        .append(true)
        .open("logs/error.log")
        .context("open logs/error.log")?;
    let _ = INFO_LOG.set(Mutex::new(info));
    let _ = ERROR_LOG.set(Mutex::new(error));
    Ok(())
}

fn ts() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string()
}

// Both file-loggers funnel through redact_log_line so secrets never reach disk.
// `secret::redact_log_line` matches a curated set of high-signal patterns
// (`$6$`/`$5$` shadow hashes, `BEGIN OPENSSH`, `Authorization: Bearer`,
// `ghp_`/`AKIA…` API tokens) and replaces the whole line with a redaction
// notice. Side-channel risk: a tool could print `password=hunter2` and we
// won't catch it (hunter2 doesn't match a known secret pattern). For known-
// shape secrets — which is what `apk add openssl-passwd` and chpasswd output
// onto stderr — coverage is full.
fn log_info(line: &str) {
    if let Some(m) = INFO_LOG.get() {
        if let Ok(mut f) = m.lock() {
            let safe = crate::secret::redact_log_line(line);
            let _ = writeln!(f, "[{}] {}", ts(), safe);
        }
    }
}

fn log_error(line: &str) {
    if let Some(m) = ERROR_LOG.get() {
        if let Ok(mut f) = m.lock() {
            let safe = crate::secret::redact_log_line(line);
            let _ = writeln!(f, "[{}] {}", ts(), safe);
        }
    }
}

/// Run a command, stream all stdout+stderr to terminal, log to files. Fail on non-zero exit.
pub fn run<S: AsRef<OsStr>>(program: &str, args: &[S], cwd: Option<&Path>) -> Result<String> {
    let args_str: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().to_string())
        .collect();
    let cmd_display = format!("$ {} {}", program, args_str.join(" "));
    debug!("{}", cmd_display);
    log_info(&cmd_display);

    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let output = cmd
        .output()
        .with_context(|| format!("Failed to spawn: {} {}", program, args_str.join(" ")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    for line in stdout.lines() {
        println!("{}", line);
        log_info(line);
    }
    for line in stderr.lines() {
        eprintln!("{}", line);
        log_error(line);
    }

    if !output.status.success() {
        bail!(
            "Command failed: {} {}\nExit code: {:?}",
            program,
            args_str.join(" "),
            output.status.code(),
        );
    }

    Ok(stdout)
}

/// Streams stdout+stderr to terminal in real-time and logs to files.
pub fn run_streaming<S: AsRef<OsStr>>(program: &str, args: &[S], cwd: Option<&Path>) -> Result<()> {
    let args_str: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().to_string())
        .collect();
    let cmd_display = format!("$ {} {}", program, args_str.join(" "));
    debug!("{}", cmd_display);
    log_info(&cmd_display);

    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn: {} {}", program, args_str.join(" ")))?;

    let stdout = child.stdout.take().expect("stdout pipe");
    let stderr = child.stderr.take().expect("stderr pipe");

    let t_out = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            println!("{}", line);
            log_info(&line);
        }
    });

    let t_err = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("{}", line);
            log_error(&line);
        }
    });

    let status = child
        .wait()
        .with_context(|| format!("Failed to wait: {} {}", program, args_str.join(" ")))?;
    t_out.join().ok();
    t_err.join().ok();

    if !status.success() {
        bail!(
            "Command failed: {} {}\nExit code: {:?}",
            program,
            args_str.join(" "),
            status.code()
        );
    }

    Ok(())
}

/// Streams stdout+stderr to terminal in real-time, logs to files, keeps rolling 200-line buffer.
/// On failure, includes the buffer tail in the error.
pub fn run_streaming_capture<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    cwd: Option<&Path>,
) -> Result<()> {
    let args_str: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().to_string())
        .collect();
    let cmd_display = format!("$ {} {}", program, args_str.join(" "));
    debug!("{}", cmd_display);
    log_info(&cmd_display);

    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn: {} {}", program, args_str.join(" ")))?;

    let buf: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(200)));

    let stdout = child.stdout.take().expect("stdout pipe");
    let stderr = child.stderr.take().expect("stderr pipe");

    let buf_out = buf.clone();
    let t_out = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            println!("{}", line);
            log_info(&line);
            let mut b = buf_out.lock().unwrap();
            if b.len() == 200 {
                b.pop_front();
            }
            b.push_back(line);
        }
    });

    let buf_err = buf.clone();
    let t_err = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("{}", line);
            log_error(&line);
            let mut b = buf_err.lock().unwrap();
            if b.len() == 200 {
                b.pop_front();
            }
            b.push_back(format!("[stderr] {}", line));
        }
    });

    let status = child
        .wait()
        .with_context(|| format!("Failed to wait: {} {}", program, args_str.join(" ")))?;
    t_out.join().ok();
    t_err.join().ok();

    if !status.success() {
        let b = buf.lock().unwrap();
        let tail = b.iter().cloned().collect::<Vec<_>>().join("\n");
        bail!(
            "Command failed: {} {}\nExit code: {:?}\n--- last {} lines ---\n{}",
            program,
            args_str.join(" "),
            status.code(),
            b.len(),
            tail,
        );
    }

    Ok(())
}

/// Returns true if `program` is found in PATH.
pub fn which(program: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {}", program)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Returns the full path of `program` from PATH, or None.
#[allow(dead_code)]
pub fn which_path(program: &str) -> Option<String> {
    Command::new("sh")
        .args(["-c", &format!("command -v {}", program)])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
}
