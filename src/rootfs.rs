use anyhow::{Context, Result};
use log::info;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::alpine::write_apk_repositories;
use crate::board::GenericBoard;
use crate::chroot::{extract_tarball, run_in_chroot};
use crate::cmd::run_streaming;
use crate::config::Config;
use crate::kernel::KernelArtifacts;
use crate::template::TemplateVars;

/// Phase 5: assemble the rootfs tree in `rootfs_dir`.
pub fn assemble_rootfs(
    workdir: &Path,
    config: &Config,
    board: &GenericBoard,
    kernel: &KernelArtifacts,
    minirootfs: &Path,
    alpine_version: &str,
) -> Result<PathBuf> {
    info!("[5/7] ROOTFS — assembling in {}/rootfs", workdir.display());
    let rootfs = workdir.join("rootfs");

    // Clean and extract base rootfs
    if rootfs.exists() {
        std::fs::remove_dir_all(&rootfs)?;
    }
    extract_tarball(minirootfs, &rootfs)?;

    // 1. Install kernel artifacts
    install_kernel(&rootfs, config, board, kernel)?;

    // 2. Copy board boot files
    copy_board_boot_files(&rootfs, board)?;

    // 3. Render extlinux.conf
    write_extlinux_conf(&rootfs, config, board, kernel)?;

    // 4. Configure system files
    configure_system_files(&rootfs, config, board, alpine_version)?;

    // 5. Enter chroot, install packages, create user, enable services
    configure_via_chroot(&rootfs, config, board, kernel, alpine_version)?;

    // 6. Clean APK cache
    let cache_dir = rootfs.join("var/cache/apk");
    if cache_dir.exists() {
        for entry in std::fs::read_dir(&cache_dir)? {
            let entry = entry?;
            std::fs::remove_file(entry.path()).ok();
        }
    }

    info!("Rootfs ready: {}", rootfs.display());
    Ok(rootfs)
}

// ── 1. Install kernel ─────────────────────────────────────────────────────────

fn install_kernel(rootfs: &Path, config: &Config, board: &GenericBoard, kernel: &KernelArtifacts) -> Result<()> {
    if let Some(ref apk_path) = kernel.apk_path {
        // APK contains vmlinuz + modules + dtbs — extract it directly into rootfs
        run_streaming(
            "tar",
            &["-xzf", apk_path.to_str().unwrap(), "-C", rootfs.to_str().unwrap()],
            None,
        )
        .context("Failed to extract kernel APK into rootfs")?;
    } else {
        // Firmware mode: copy vmlinuz + dtbs, extract modules
        let boot_dir = rootfs.join("boot");
        std::fs::create_dir_all(&boot_dir)?;

        let vmlinuz_dest = boot_dir.join(format!("vmlinuz-{}", board.name()));
        std::fs::copy(&kernel.vmlinuz, &vmlinuz_dest)
            .with_context(|| format!("Cannot copy vmlinuz: {}", kernel.vmlinuz.display()))?;

        // DTBs
        let dtbs_dest = boot_dir.join("dtbs").join(board.name());
        std::fs::create_dir_all(&dtbs_dest)?;
        copy_dir_all(&kernel.dtb_dir, &dtbs_dest)?;

        // Modules — tarball was created with `tar -C kernel-modules .` so it contains
        // ./lib/modules/VERSION/... — extract directly into rootfs, not into lib/modules.
        if let Some(ref tar) = kernel.modules_tar {
            run_streaming(
                "tar",
                &["-xzf", tar.to_str().unwrap(), "-C", rootfs.to_str().unwrap()],
                None,
            )
            .context("Failed to extract modules.tar.gz")?;
        }
    }
    Ok(())
}

// ── 2. Board boot files ───────────────────────────────────────────────────────

fn copy_board_boot_files(rootfs: &Path, board: &GenericBoard) -> Result<()> {
    let boot_dir = rootfs.join("boot");
    std::fs::create_dir_all(&boot_dir)?;
    for src in board.boot_files() {
        let dest = boot_dir.join(src.file_name().unwrap());
        std::fs::copy(&src, &dest)
            .with_context(|| format!("Cannot copy boot file {} -> {}", src.display(), dest.display()))?;
    }
    Ok(())
}

// ── 3. extlinux.conf ──────────────────────────────────────────────────────────

fn write_extlinux_conf(
    rootfs: &Path,
    config: &Config,
    board: &GenericBoard,
    kernel: &KernelArtifacts,
) -> Result<()> {
    let extlinux_dir = rootfs.join("boot/extlinux");
    std::fs::create_dir_all(&extlinux_dir)?;

    let tmpl = std::fs::read_to_string("templates/extlinux.conf.in")
        .context("Cannot read templates/extlinux.conf.in")?;

    let dts = board.dts().unwrap_or(board.name());
    let console = &board.toml.boot.console;
    let extra = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    let root_label = &board.toml.boot.root_part_label;

    let content = TemplateVars::new()
        .set("BOARD_DISPLAY_NAME", board.display_name())
        .set("BOARD_NAME", board.name())
        .set("DTB_FILE", dts)
        .set("ROOT_LABEL", root_label)
        .set("CONSOLE", &format!("console={}", console))
        .set("EXTRA_CMDLINE", extra)
        .render(&tmpl);

    // Wrap with DEFAULT / TIMEOUT header
    let final_conf = format!("DEFAULT alpine\nTIMEOUT 30\n\nLABEL alpine\n    {}", content.replace('\n', "\n    ").trim_end());

    let conf_path = extlinux_dir.join("extlinux.conf");
    std::fs::write(&conf_path, final_conf)
        .with_context(|| format!("Cannot write extlinux.conf: {}", conf_path.display()))?;
    Ok(())
}

// ── 4. System files ───────────────────────────────────────────────────────────

fn configure_system_files(
    rootfs: &Path,
    config: &Config,
    board: &GenericBoard,
    alpine_version: &str,
) -> Result<()> {
    // /etc/hostname
    write_file(rootfs, "etc/hostname", &format!("{}\n", config.image.hostname))?;

    // /etc/hosts
    write_file(
        rootfs,
        "etc/hosts",
        &format!(
            "127.0.0.1   localhost\n\
             ::1         localhost\n\
             127.0.1.1   {hn} {hn}\n",
            hn = config.image.hostname
        ),
    )?;

    // /etc/localtime symlink
    let tz_link = rootfs.join("etc/localtime");
    if tz_link.exists() || tz_link.is_symlink() { std::fs::remove_file(&tz_link).ok(); }
    std::os::unix::fs::symlink(
        format!("/usr/share/zoneinfo/{}", config.image.timezone),
        &tz_link,
    )
    .with_context(|| format!("Cannot create /etc/localtime symlink for tz={}", config.image.timezone))?;

    // /etc/apk/repositories
    let extra_repos = config.packages.repository_urls();
    write_apk_repositories(rootfs, alpine_version, &extra_repos)?;

    // /etc/fstab
    let fstab = generate_fstab(board);
    write_file(rootfs, "etc/fstab", &fstab)?;

    // /etc/resolv.conf
    let ns = config
        .network
        .as_ref()
        .and_then(|n| n.dns.as_ref())
        .map(|d| d.nameservers.as_slice())
        .unwrap_or(&[]);
    if !ns.is_empty() {
        let resolv: String = ns.iter().map(|s| format!("nameserver {}\n", s)).collect();
        write_file(rootfs, "etc/resolv.conf", &resolv)?;
    }

    // /etc/network/interfaces
    let ifaces = generate_interfaces(config, board);
    write_file(rootfs, "etc/network/interfaces", &ifaces)?;

    Ok(())
}

fn generate_fstab(board: &GenericBoard) -> String {
    let mut lines = String::from("# <device>   <mountpoint>   <fstype>   <options>   <dump>   <pass>\n");
    for part in board.partitions().parts {
        lines.push_str(&format!(
            "LABEL={label}   {mp}   {fs}   defaults   0   {pass}\n",
            label = part.label,
            mp = part.mountpoint,
            fs = part.filesystem,
            pass = if part.mountpoint == "/" { "1" } else { "2" },
        ));
    }
    lines
}

fn generate_interfaces(config: &Config, board: &GenericBoard) -> String {
    let mut out = String::from("auto lo\niface lo inet loopback\n\n");
    let default_ifaces = board
        .toml
        .network
        .as_ref()
        .map(|n| n.default_interfaces.as_slice())
        .unwrap_or(&[]);

    if let Some(ref net) = config.network {
        if let Some(ref ifaces) = net.interfaces {
            for (iface, mode) in ifaces {
                match mode.as_str() {
                    Some("dhcp") => {
                        out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                    }
                    _ => {
                        // Static or complex — best effort
                        out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                    }
                }
            }
        }
    } else {
        // Default: DHCP on all board interfaces
        for iface in default_ifaces {
            out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
        }
    }
    out
}

// ── 5. Chroot configuration ───────────────────────────────────────────────────

fn configure_via_chroot(
    rootfs: &Path,
    config: &Config,
    board: &GenericBoard,
    kernel: &KernelArtifacts,
    alpine_version: &str,
) -> Result<()> {
    use crate::chroot::install_qemu_static;
    install_qemu_static(rootfs, "qemu-aarch64-static")?;

    // apk update
    run_in_chroot(rootfs, "apk update")?;

    // Install all packages
    let pkgs = config.packages.all_packages();
    if !pkgs.is_empty() {
        let pkg_str = pkgs.join(" ");
        run_in_chroot(rootfs, &format!("apk add --no-cache {}", pkg_str))
            .context("Package installation failed")?;
    }

    // doas or sudo
    let use_doas = config.sudo.use_doas;
    if use_doas {
        run_in_chroot(rootfs, "apk add --no-cache doas").ok();
    } else {
        run_in_chroot(rootfs, "apk add --no-cache sudo").ok();
    }

    // Create user, set password, add to groups — done on host to avoid bwrap single-UID
    // mapping: adduser chowns /home to the new UID which isn't mapped → EPERM inside bwrap.
    let user = config.effective_user().context("No user configured in [[users]] or [user]")?;
    create_user_direct(rootfs, user).context("Failed to create user")?;

    // Privilege escalation config
    if use_doas {
        let permit = if config.sudo.require_password { "permit" } else { "permit nopass" };
        let doas_dir = rootfs.join("etc/doas.d");
        std::fs::create_dir_all(&doas_dir)?;
        write_file(rootfs, "etc/doas.d/wheel.conf", &format!("{} :wheel\n", permit))?;
        for rule in &config.sudo.extra_rules {
            append_file(rootfs, "etc/doas.d/wheel.conf", &format!("{}\n", rule))?;
        }
    } else {
        let nopasswd = if config.sudo.require_password { "" } else { " NOPASSWD:" };
        write_file(
            rootfs,
            "etc/sudoers.d/wheel",
            &format!("%wheel ALL=(ALL){} ALL\n", nopasswd),
        )?;
    }

    // Enable services
    let svcs = config.services.as_ref().map(|s| s.enable.as_slice()).unwrap_or(&[]);
    for svc in svcs {
        run_in_chroot(rootfs, &format!("rc-update add '{}' default", svc)).ok();
    }

    // Generate initramfs
    info!("Generating initramfs inside rootfs chroot…");
    run_in_chroot(
        rootfs,
        &format!(
            "mkinitfs -b / -o /boot/initramfs-{board} {ver}",
            board = board.name(),
            ver = kernel.version
        ),
    )
    .context("mkinitfs failed")?;

    // Remove qemu-aarch64-static from final rootfs
    let qemu_path = rootfs.join("usr/bin/qemu-aarch64-static");
    if qemu_path.exists() {
        std::fs::remove_file(&qemu_path).ok();
    }

    Ok(())
}

// ── User creation (host-side) ─────────────────────────────────────────────────

fn create_user_direct(rootfs: &Path, user: &crate::config::UserConfig) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Find next UID >= 1000
    let passwd_path = rootfs.join("etc/passwd");
    let passwd_content = std::fs::read_to_string(&passwd_path).context("read etc/passwd")?;
    let uid: u32 = passwd_content
        .lines()
        .filter_map(|l| l.split(':').nth(2)?.parse::<u32>().ok())
        .filter(|&u| u >= 1000)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1000);
    let gid = uid;

    // Append primary group
    append_file(rootfs, "etc/group",
        &format!("{}:x:{}:{}\n", user.name, gid, user.name))?;

    // Add to wheel + extra groups
    let mut memberships = vec!["wheel".to_string()];
    memberships.extend(user.groups.iter().filter(|g| *g != "wheel").cloned());
    add_user_to_groups(rootfs, &user.name, &memberships)?;

    // Append passwd entry
    append_file(rootfs, "etc/passwd",
        &format!("{}:x:{}:{}::/home/{}:{}\n",
            user.name, uid, gid, user.name, user.shell))?;

    // Append shadow entry
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() / 86400;
    let hash = if let Some(ref h) = user.password_hash {
        h.clone()
    } else if let Some(ref plain) = user.password_plain {
        hash_password_host(plain).unwrap_or_else(|e| {
            log::warn!("Cannot hash password ({e}) — account locked");
            "!".to_string()
        })
    } else {
        "!".to_string()
    };
    append_file(rootfs, "etc/shadow",
        &format!("{}:{}:{}:0:99999:7:::\n", user.name, hash, days))?;

    // Home directory
    let home = rootfs.join(format!("home/{}", user.name));
    std::fs::create_dir_all(&home)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o750))?;

    // SSH authorized_keys
    if !user.ssh_keys.is_empty() {
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&ssh_dir)?;
        std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700))?;
        let auth_keys = ssh_dir.join("authorized_keys");
        let content: String = user.ssh_keys.iter().map(|k| format!("{}\n", k)).collect();
        std::fs::write(&auth_keys, content)?;
        std::fs::set_permissions(&auth_keys, std::fs::Permissions::from_mode(0o600))?;
    }

    Ok(())
}

/// Append `username` to the member list of each named group in `/etc/group`.
fn add_user_to_groups(rootfs: &Path, username: &str, groups: &[String]) -> Result<()> {
    let group_path = rootfs.join("etc/group");
    let content = std::fs::read_to_string(&group_path).context("read etc/group")?;
    let new_content: String = content.lines().map(|line| {
        let name = line.split(':').next().unwrap_or("");
        if groups.iter().any(|g| g == name) {
            let last = line.rfind(':').unwrap_or(line.len());
            let members = &line[last + 1..];
            if members.split(',').any(|m| m == username) {
                return line.to_string();
            }
            if members.is_empty() {
                format!("{}:{}", &line[..last], username)
            } else {
                format!("{}:{},{}", &line[..last], members, username)
            }
        } else {
            line.to_string()
        }
    }).collect::<Vec<_>>().join("\n");
    let new_content = if new_content.ends_with('\n') { new_content } else { new_content + "\n" };
    std::fs::write(&group_path, new_content)?;
    Ok(())
}

/// Hash a plaintext password using `openssl passwd -6 -stdin` (SHA-512 crypt).
fn hash_password_host(password: &str) -> Result<String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let mut child = Command::new("openssl")
        .args(["passwd", "-6", "-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn openssl passwd")?;
    if let Some(mut stdin) = child.stdin.take() {
        write!(stdin, "{}", password)?;
    }
    let out = child.wait_with_output().context("openssl passwd")?;
    anyhow::ensure!(out.status.success(), "openssl passwd failed");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ── File helpers ──────────────────────────────────────────────────────────────

fn write_file(rootfs: &Path, rel: &str, content: &str) -> Result<()> {
    let path = rootfs.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content)
        .with_context(|| format!("Cannot write {}", path.display()))
}

fn append_file(rootfs: &Path, rel: &str, content: &str) -> Result<()> {
    let path = rootfs.join(rel);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("Cannot open for append: {}", path.display()))?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            std::fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}
