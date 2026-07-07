// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::info;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ── Flash config ──────────────────────────────────────────────────────────────

pub struct FlashInput<'a> {
    pub image_path: &'a Path,
    pub device: &'a Path,
    pub verify_only: bool,
    pub force_not_removable: bool,
    pub image_size_bytes: Option<u64>,
    pub uboot_offset_bytes: Option<u64>,
}

// ── Privilege escalation ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Escalator {
    None,
    Doas,
    Sudo,
    Su,
}

impl Escalator {
    /// Pick an escalator. `None` if `need_root` is false.
    /// Order: doas → sudo → su (doas first; simpler, common on OpenBSD/Alpine).
    pub fn detect(need_root: bool) -> Result<Self> {
        if !need_root {
            return Ok(Self::None);
        }
        if which_in_path("doas") {
            return Ok(Self::Doas);
        }
        if which_in_path("sudo") {
            return Ok(Self::Sudo);
        }
        if which_in_path("su") {
            return Ok(Self::Su);
        }
        bail!(
            "No privilege escalation tool found (doas, sudo, or su). \
             Re-run as root or install one of these tools."
        );
    }

    /// Build a `Command` that runs `shell_cmd` through `sh -c`, wrapped in the escalator.
    pub fn shell(&self, shell_cmd: &str) -> Command {
        match self {
            Self::None => {
                let mut c = Command::new("sh");
                c.args(["-c", shell_cmd]);
                c
            }
            Self::Doas => {
                let mut c = Command::new("doas");
                c.args(["sh", "-c", shell_cmd]);
                c
            }
            Self::Sudo => {
                let mut c = Command::new("sudo");
                c.args(["sh", "-c", shell_cmd]);
                c
            }
            // `su -c 'CMD'` execs CMD via the target user's shell.
            Self::Su => {
                let mut c = Command::new("su");
                c.args(["-c", shell_cmd]);
                c
            }
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::None => "direct",
            Self::Doas => "doas",
            Self::Sudo => "sudo",
            Self::Su => "su",
        }
    }
}

// ── Pre-flash safety checks ───────────────────────────────────────────────────

pub fn preflight_flash(input: &FlashInput) -> Result<()> {
    let dev = input.device;

    if !dev.exists() {
        bail!("Device '{}' does not exist.", dev.display());
    }

    let meta = std::fs::metadata(dev)
        .with_context(|| format!("Cannot stat device: {}", dev.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_block_device() {
            bail!("'{}' is not a block device.", dev.display());
        }
    }

    #[cfg(target_os = "linux")]
    if !input.force_not_removable {
        let dev_name = dev.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let removable_path = format!("/sys/block/{}/removable", dev_name);
        if let Ok(val) = std::fs::read_to_string(&removable_path) {
            if val.trim() != "1" {
                bail!(
                    "'{}' does not appear to be a removable device. \
                     Use --force-not-removable if you are sure.",
                    dev.display()
                );
            }
        }
    }

    check_not_mounted(dev)?;
    Ok(())
}

fn check_not_mounted(dev: &Path) -> Result<()> {
    let dev_str = dev.to_string_lossy();
    let out = Command::new("lsblk")
        .args(["-no", "MOUNTPOINT", dev.to_str().unwrap_or("")])
        .output()
        .context("lsblk not found — cannot check mounts")?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mounted: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    if !mounted.is_empty() {
        bail!(
            "Device '{}' has mounted partitions: {}\nUnmount them before flashing.",
            dev_str,
            mounted.join(", ")
        );
    }
    Ok(())
}

// ── Confirmation prompt ───────────────────────────────────────────────────────

pub fn print_flash_info(input: &FlashInput, board_display: Option<&str>) {
    println!();
    if let Some(board) = board_display {
        println!("Board:   {}", board);
    }
    println!("Image:   {}", input.image_path.display());
    println!("Device:  {}", input.device.display());
    println!();
    eprintln!(
        "\x1b[1;31mWARNING: This will ERASE ALL DATA on {}.\x1b[0m",
        input.device.display()
    );
    println!("Type the device name to confirm: ");
}

pub fn confirm_device(expected: &Path) -> Result<()> {
    use std::io::BufRead;
    let stdin = std::io::stdin();
    let line = stdin
        .lock()
        .lines()
        .next()
        .context("No input")?
        .context("IO error reading confirmation")?;
    if line.trim() != expected.to_string_lossy() {
        bail!("Device name does not match — aborting.");
    }
    Ok(())
}

// ── Flash execution ───────────────────────────────────────────────────────────

pub fn do_flash(input: &FlashInput) -> Result<()> {
    let image = input.image_path;
    let dev = input.device;

    // Need privilege if current process cannot write the device.
    let need_root = !can_write(dev);
    let esc = Escalator::detect(need_root)?;
    if esc != Escalator::None {
        eprintln!(
            "Flashing requires elevated privileges — using: {}",
            esc.label()
        );
    }

    // Build one shell pipeline; escalator wraps the whole command so the
    // password prompt (if any) reaches the user's TTY without racing the pipe.
    let shell_cmd = format!(
        "xzcat {} | dd of={} bs=4M status=progress conv=fsync",
        shell_quote(&image.display().to_string()),
        shell_quote(&dev.display().to_string()),
    );

    let mut cmd = esc.shell(&shell_cmd);
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let status = cmd.status().context("Failed to run flash pipeline")?;
    if !status.success() {
        bail!("Flash failed with exit code {:?}", status.code());
    }

    // Sync — escalate too; `sync` on a specific device otherwise needs write access.
    let mut sync_cmd = esc.shell("sync");
    let _ = sync_cmd.status();

    info!("Flash complete: {}", dev.display());
    Ok(())
}

// ── Post-flash verification ───────────────────────────────────────────────────

pub fn verify_flash(input: &FlashInput) -> Result<()> {
    let dev = input.device;

    // Reading raw sectors on a block device typically needs root.
    let need_root = !can_read(dev);
    let esc = Escalator::detect(need_root)?;

    // Partition table
    let sfdisk_out = esc
        .shell(&format!(
            "sfdisk -l {}",
            shell_quote(&dev.display().to_string())
        ))
        .output()
        .context("sfdisk not found")?;
    if !sfdisk_out.status.success() {
        bail!(
            "sfdisk -l failed on {} — partition table may be corrupt\n{}",
            dev.display(),
            String::from_utf8_lossy(&sfdisk_out.stderr)
        );
    }
    info!("Partition table OK: {}", dev.display());

    // U-Boot magic at expected offset
    if let Some(offset) = input.uboot_offset_bytes {
        let magic = read_device_bytes(&esc, dev, offset, 4)?;
        // RK33xx era → RKSD/RKBO. RK35xx (3568/3576/3588) → RKNS or RK35.
        // Same set as src/verify.rs::verify_image — keep them in sync; a
        // truncated idbloader would otherwise pass the post-flash check on
        // RK3588 boards (RKNS missing) and the operator would only find out
        // at first power-on.
        let valid = matches!(magic.as_slice(), b"RKSD" | b"RKBO" | b"RKNS" | b"RK35");
        if !valid {
            bail!(
                "U-Boot magic not found at offset {} in {} (got {:02x?}). \
                 The device may not have been flashed correctly.",
                offset,
                dev.display(),
                magic
            );
        }
        info!("U-Boot magic OK at offset {}", offset);
    }

    println!("Flash verified successfully.");
    print_next_steps();
    Ok(())
}

/// Read `count` bytes at `offset` from a block device, escalating if needed.
fn read_device_bytes(esc: &Escalator, dev: &Path, offset: u64, count: usize) -> Result<Vec<u8>> {
    if *esc == Escalator::None {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(dev)
            .with_context(|| format!("Cannot open device: {}", dev.display()))?;
        f.seek(SeekFrom::Start(offset))
            .with_context(|| format!("Cannot seek to offset {}", offset))?;
        let mut buf = vec![0u8; count];
        f.read_exact(&mut buf).context("Cannot read device")?;
        return Ok(buf);
    }

    // Use dd via the escalator; output on stdout, errors on stderr.
    let shell_cmd = format!(
        "dd if={} bs=1 skip={} count={} status=none",
        shell_quote(&dev.display().to_string()),
        offset,
        count
    );
    let mut cmd = esc.shell(&shell_cmd);
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .context("Failed to read device via escalator")?;
    if !out.status.success() {
        bail!(
            "dd read failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if out.stdout.len() < count {
        bail!(
            "Short read: got {} bytes, expected {}",
            out.stdout.len(),
            count
        );
    }
    Ok(out.stdout.into_iter().take(count).collect())
}

fn print_next_steps() {
    println!();
    println!("Next steps:");
    println!("  1. Insert the media into your board.");
    println!("  2. Connect the serial console (see board documentation for baud rate).");
    println!("  3. Power on the board.");
    println!("  4. First boot takes ~30 seconds (SSH key generation).");
    println!("  5. Find the IP via your router's DHCP leases or the serial console.");
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn can_access(path: &Path, mode: i32) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c.as_ptr(), mode) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        false
    }
}

fn can_write(path: &Path) -> bool {
    if is_root() {
        return true;
    }
    #[cfg(unix)]
    {
        can_access(path, libc::W_OK)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn can_read(path: &Path) -> bool {
    if is_root() {
        return true;
    }
    #[cfg(unix)]
    {
        can_access(path, libc::R_OK)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Scan `$PATH` for an executable. Avoids depending on an external `which` binary.
fn which_in_path(cmd: &str) -> bool {
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate: PathBuf = Path::new(dir).join(cmd);
        if candidate.is_file() && is_executable(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        true
    }
}

/// Quote a string for safe inclusion in a `sh -c` command line.
/// Wraps in single quotes; any embedded single-quote becomes `'\''`.
fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_plain() {
        assert_eq!(shell_quote("/dev/sda"), "'/dev/sda'");
    }

    #[test]
    fn quote_with_single_quote() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn quote_with_spaces() {
        assert_eq!(shell_quote("/tmp/my file"), "'/tmp/my file'");
    }

    #[test]
    fn detect_none_when_not_needed() {
        assert_eq!(Escalator::detect(false).unwrap(), Escalator::None);
    }
}