use anyhow::{bail, Context, Result};
use log::info;
use std::path::Path;

// ── Flash config ──────────────────────────────────────────────────────────────

pub struct FlashInput<'a> {
    pub image_path: &'a Path,
    pub device: &'a Path,
    pub verify_only: bool,
    pub force_not_removable: bool,
    pub image_size_bytes: Option<u64>,
    pub uboot_offset_bytes: Option<u64>,
}

// ── Pre-flash safety checks ───────────────────────────────────────────────────

pub fn preflight_flash(input: &FlashInput) -> Result<()> {
    let dev = input.device;

    // Device must exist
    if !dev.exists() {
        bail!("Device '{}' does not exist.", dev.display());
    }

    // Must be a block device
    let meta = std::fs::metadata(dev)
        .with_context(|| format!("Cannot stat device: {}", dev.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_block_device() {
            bail!("'{}' is not a block device.", dev.display());
        }
    }

    // Check removable (Linux only)
    #[cfg(target_os = "linux")]
    if !input.force_not_removable {
        let dev_name = dev.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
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

    // Check not mounted
    check_not_mounted(dev)?;

    Ok(())
}

fn check_not_mounted(dev: &Path) -> Result<()> {
    let dev_str = dev.to_string_lossy();
    let out = std::process::Command::new("lsblk")
        .args(["-no", "MOUNTPOINT", dev.to_str().unwrap_or("")])
        .output()
        .context("lsblk not found — cannot check mounts")?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mounted: Vec<&str> = stdout.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    if !mounted.is_empty() {
        bail!(
            "Device '{}' has mounted partitions: {}\nUnmount them before flashing.",
            dev_str, mounted.join(", ")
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
    let line = stdin.lock().lines().next()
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

    // Determine if we need privilege escalation
    let need_root = !is_root();
    let dd_prefix: Vec<&str> = if need_root {
        eprintln!("Flashing requires root. Prompting for doas/sudo...");
        if which_available("doas") {
            vec!["doas"]
        } else {
            vec!["sudo"]
        }
    } else {
        vec![]
    };

    // xzcat image | dd of=device bs=4M status=progress conv=fsync
    let image_str = image.to_string_lossy();
    let dev_str = dev.to_string_lossy();

    let xzcat_child = std::process::Command::new("xzcat")
        .arg(image_str.as_ref())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("Failed to spawn xzcat — is xz-utils installed?")?;

    let mut dd_cmd = std::process::Command::new(if dd_prefix.is_empty() { "dd" } else { dd_prefix[0] });
    if !dd_prefix.is_empty() { dd_cmd.arg("dd"); }
    dd_cmd.args([
        &format!("of={}", dev_str),
        "bs=4M",
        "status=progress",
        "conv=fsync",
    ])
    .stdin(xzcat_child.stdout.context("xzcat stdout missing")?)
    .stderr(std::process::Stdio::inherit());

    let status = dd_cmd.status().context("Failed to run dd")?;
    if !status.success() {
        bail!("dd failed with exit code {:?}", status.code());
    }

    // Sync
    let _ = std::process::Command::new("sync").status();
    info!("Flash complete: {}", dev.display());
    Ok(())
}

// ── Post-flash verification ───────────────────────────────────────────────────

pub fn verify_flash(input: &FlashInput) -> Result<()> {
    let dev = input.device;

    // Verify partition table
    let out = std::process::Command::new("sfdisk")
        .args(["-l", dev.to_str().unwrap_or("")])
        .output()
        .context("sfdisk not found")?;
    if !out.status.success() {
        bail!("sfdisk -l failed on {} — partition table may be corrupt", dev.display());
    }
    info!("Partition table OK: {}", dev.display());

    // Check U-Boot magic at expected offset
    if let Some(offset) = input.uboot_offset_bytes {
        let magic = read_device_bytes(dev, offset, 4)?;
        let is_rksd = magic == b"RKSD";
        let is_rkbo = magic == b"RKBO";
        if !is_rksd && !is_rkbo {
            bail!(
                "U-Boot magic not found at offset {} in {} (got {:02x?}). \
                 The device may not have been flashed correctly.",
                offset, dev.display(), magic
            );
        }
        info!("U-Boot magic OK at offset {}", offset);
    }

    println!("Flash verified successfully.");
    print_next_steps();
    Ok(())
}

fn read_device_bytes(dev: &Path, offset: u64, count: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(dev)
        .with_context(|| format!("Cannot open device: {}", dev.display()))?;
    f.seek(SeekFrom::Start(offset))
        .with_context(|| format!("Cannot seek to offset {}", offset))?;
    let mut buf = vec![0u8; count];
    f.read_exact(&mut buf).context("Cannot read device")?;
    Ok(buf)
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

fn is_root() -> bool {
    #[cfg(unix)]
    { unsafe { libc::geteuid() == 0 } }
    #[cfg(not(unix))]
    { false }
}

fn which_available(cmd: &str) -> bool {
    std::process::Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
