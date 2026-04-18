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

        // Modules
        if let Some(ref tar) = kernel.modules_tar {
            let modules_dir = rootfs.join("lib/modules");
            std::fs::create_dir_all(&modules_dir)?;
            run_streaming(
                "tar",
                &["-xzf", tar.to_str().unwrap(), "-C", modules_dir.to_str().unwrap()],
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

    // Create user
    let user = config.effective_user().context("No user configured in [[users]] or [user]")?;
    run_in_chroot(
        rootfs,
        &format!(
            "adduser -D -s '{}' -G wheel '{}'",
            user.shell, user.name
        ),
    )
    .context("Failed to create user")?;

    // Set password via temp file to avoid exposing credentials in logs
    let chpasswd_tmp = rootfs.join("tmp/.chpasswd");
    if let Some(ref hash) = user.password_hash {
        std::fs::write(&chpasswd_tmp, format!("{}:{}", user.name, hash))
            .context("Failed to write chpasswd temp file")?;
        run_in_chroot(rootfs, "chpasswd -e < /tmp/.chpasswd && rm -f /tmp/.chpasswd")
            .context("Failed to set password hash")?;
    } else if let Some(ref plain) = user.password_plain {
        std::fs::write(&chpasswd_tmp, format!("{}:{}", user.name, plain))
            .context("Failed to write chpasswd temp file")?;
        run_in_chroot(rootfs, "chpasswd < /tmp/.chpasswd && rm -f /tmp/.chpasswd")
            .context("Failed to set plaintext password")?;
    }

    // Extra groups
    for group in &user.groups {
        if group != "wheel" {
            run_in_chroot(rootfs, &format!("addgroup '{}' '{}'", user.name, group)).ok();
        }
    }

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

    // SSH authorized keys
    if !user.ssh_keys.is_empty() {
        let ssh_dir = rootfs.join(format!("home/{}/.ssh", user.name));
        std::fs::create_dir_all(&ssh_dir)?;
        let auth_keys_path = format!("home/{}/.ssh/authorized_keys", user.name);
        let keys_content: String = user.ssh_keys.iter().map(|k| format!("{}\n", k)).collect();
        write_file(rootfs, &auth_keys_path, &keys_content)?;
        // Fix permissions via chroot
        run_in_chroot(
            rootfs,
            &format!(
                "chmod 700 /home/{u}/.ssh && chmod 600 /home/{u}/.ssh/authorized_keys \
                 && chown -R {u}:{u} /home/{u}/.ssh",
                u = user.name
            ),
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
