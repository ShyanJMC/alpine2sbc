// SPDX-License-Identifier: AGPL-3.0-or-later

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

    // 5b. Re-apply apk-DB-recorded modes on the host staging tree.
    //
    // bwrap unprivileged user-namespaces silently strip suid/sgid bits during
    // apk extract: the kernel forbids setting setuid/setgid on inodes whose
    // owner UID isn't mapped 1:1 in the namespace, even when the in-namespace
    // process appears as "root". The result is that /usr/bin/doas ships at
    // 0755 instead of 04755, /bin/mount, /bin/umount, /usr/bin/wall, bbsuid
    // and friends all lose their privileged bits on disk. doas / sudo silently
    // fail on the booted target ("Operation not permitted") because the
    // setuid bit they rely on for euid=0 escalation is gone.
    //
    // Walk /lib/apk/db/installed for every `a:<uid>:<gid>:<mode>` (file) and
    // `M:<uid>:<gid>:<mode>` (directory) override and `chmod` to that mode on
    // the host. The host build process is the file owner (e.g. uid 1000), and
    // POSIX allows owners to set suid/sgid bits on their own inodes, so this
    // call lands the correct mode bits on disk. mke2fs -d in phase 6 then
    // copies those mode bits straight into the ext4 inode table; the matching
    // ownership pass `apply_apk_ownership_in_image` (image.rs) restores any
    // non-zero uid/gid (e.g. unix_chkpwd 0:42:2755) directly into the image
    // after chown_image_to_root flattens everything to 0:0.
    apply_apk_modes_on_host(&rootfs)
        .context("re-apply apk DB modes on host (suid/sgid bits)")?;

    // 6. Clean APK cache
    let cache_dir = rootfs.join("var/cache/apk");
    if cache_dir.exists() {
        for entry in std::fs::read_dir(&cache_dir)? {
            let entry = entry?;
            std::fs::remove_file(entry.path()).ok();
        }
    }

    // 7. Verify rootfs structure before phase 6 packs it into an image.
    //
    // Every failure caught here is one that would otherwise surface only at
    // first boot of a flashed SD: missing vmlinuz/initramfs/extlinux.conf, a
    // dangling FDT path, a kernel that's been corrupted by a half-extracted
    // tar (no ARM64 magic), an inittab/fstab that apk silently stomped (so
    // the build looks "succeeded" but the board has no way to find /). Cheap
    // to run on the staging tree (filesystem walk + magic-byte reads), so
    // there is no reason to defer it to a downstream `verify` subcommand —
    // bail the build now instead of producing an unbootable .img.xz.
    // Expected console devices — same derivation as ensure_securetty: primary
    // board console + every `console=<dev>` token in extra_cmdline.
    let console_field = board.toml.boot.console.as_str();
    let extra_cmdline = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    let primary_console = console_field.split(',').next().unwrap_or("").trim();
    let mut expected_consoles: Vec<String> = Vec::new();
    if !primary_console.is_empty() {
        expected_consoles.push(primary_console.to_string());
    }
    for tok in extra_cmdline.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("console=") {
            let dev = rest.split(',').next().unwrap_or("").trim();
            if !dev.is_empty() && !expected_consoles.iter().any(|e| e == dev) {
                expected_consoles.push(dev.to_string());
            }
        }
    }
    let expected_refs: Vec<&str> = expected_consoles.iter().map(|s| s.as_str()).collect();

    crate::verify::verify_rootfs(
        &rootfs,
        board.name(),
        &kernel.version,
        board.dts(),
        config.image.image_size_mib,
        &expected_refs,
    )
    .context("rootfs structural verification failed")?
    .into_result()
    .context("rootfs has missing or invalid boot artifacts")?;

    // The runtime healthcheck (sshd -t, nft -c, getent, podman info) was moved
    // into configure_via_chroot — it needs /usr/bin/qemu-aarch64-static which
    // configure_via_chroot removes at its end. Running it before that removal
    // is the only correct order; running it here would fail with
    //   `bwrap: execvp /usr/bin/qemu-aarch64-static: No such file or directory`.

    info!("Rootfs ready: {}", rootfs.display());
    Ok(rootfs)
}

// ── 1. Install kernel ─────────────────────────────────────────────────────────

fn install_kernel(rootfs: &Path, _config: &Config, board: &GenericBoard, kernel: &KernelArtifacts) -> Result<()> {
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
    _kernel: &KernelArtifacts,
) -> Result<()> {
    let extlinux_dir = rootfs.join("boot/extlinux");
    std::fs::create_dir_all(&extlinux_dir)?;

    let tmpl = std::fs::read_to_string("templates/extlinux.conf.in")
        .context("Cannot read templates/extlinux.conf.in")?;

    let dts = board.dts().unwrap_or(board.name());
    let console = &board.toml.boot.console;
    let extra = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    // Truncate to mke2fs's silent 16-byte ext4 label cap so the kernel's
    // `root=LABEL=…` token matches the on-disk volume label byte-for-byte.
    // Without this, a long `root_part_label` in board.toml becomes a 16-char
    // ext4 label on disk (see truncate_ext_label below + mke2fs -L handling
    // in src/image.rs), while extlinux.conf keeps the full string — result
    // is the kernel panicking at "VFS: unable to mount root fs" because
    // nlplug-findfs can't resolve the cmdline label to any block device.
    let root_label = truncate_ext_label(&board.toml.boot.root_part_label);

    let content = TemplateVars::new()
        .set("BOARD_DISPLAY_NAME", board.display_name())
        .set("BOARD_NAME", board.name())
        .set("DTB_FILE", dts)
        .set("ROOT_LABEL", &root_label)
        .set("ROOTFS_TYPE", config.image.rootfs_type.as_str())
        // CONSOLE goes LAST in APPEND: Linux assigns /dev/console from the last `console=`
        // token. For headless SBC builds the board's serial line must be the default, or
        // kernel messages after init-handoff disappear into an unattached HDMI VT and
        // operators only see the login prompt once getty spawns. Template order is fixed
        // to EXTRA_CMDLINE then CONSOLE so the serial line wins.
        .set("CONSOLE", &format!("console={}", console))
        .set("EXTRA_CMDLINE", extra)
        .render(&tmpl);

    // Template is the label body only (KERNEL/INITRD/FDT/APPEND plus an optional MENU line).
    // We own the `DEFAULT` / `TIMEOUT` / `LABEL` scaffolding here so the rendered file has
    // exactly one LABEL block — nested LABELs confuse U-Boot's pxe_utils parser, which strips
    // leading whitespace before keyword matching and would treat an indented `LABEL` inside
    // our block as a new (empty) label, leaving `DEFAULT alpine` with no kernel to boot.
    let indented_body = content
        .lines()
        .map(|l| if l.is_empty() { String::new() } else { format!("    {}", l) })
        .collect::<Vec<_>>()
        .join("\n");
    // PROMPT 0 is critical on headless SBC deployments. Without it, syslinux-style
    // bootloaders (some U-Boot distroboot forks included) render an interactive
    // menu on the primary console and wait for a keypress or the TIMEOUT. On a
    // serial console the operator must hit Enter to unblock boot; if the serial
    // cable is detached (production install) the box sits at the extlinux prompt
    // until TIMEOUT elapses. TIMEOUT=30 (= 3 seconds) + PROMPT 0 means "never
    // show the prompt, auto-boot after 3 seconds regardless". The 3-second
    // grace is still long enough for a human pressing Ctrl-C on a keyboard-
    // attached board to break into U-Boot from the earlier boot stage if needed.
    let final_conf = format!(
        "DEFAULT alpine\nPROMPT 0\nTIMEOUT 30\nMENU TITLE Alpine Linux ({})\n\nLABEL alpine\n{}\n",
        board.display_name(),
        indented_body.trim_end(),
    );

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
    //
    // The 127.0.1.1 row is the Debian/Ubuntu convention for "name resolution for the
    // machine's own hostname when no DNS is reachable". The FQDN must come first,
    // then the short name — `hostname -f` picks the first name on that line. The
    // previous format duplicated the short name in both slots, so `hostname -f`
    // returned the short name and any service that logged FQDN (rsyslog forwarding,
    // MTA helo, some OpenRC dependency probes) saw "opi5plus" instead of
    // "opi5plus.localdomain" — some strict DKIM/SPF checks reject unqualified HELO.
    write_file(
        rootfs,
        "etc/hosts",
        &format!(
            "127.0.0.1   localhost.localdomain localhost\n\
             ::1         localhost.localdomain localhost\n\
             127.0.1.1   {hn}.localdomain {hn}\n",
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

    // Root account is locked later — after apk add runs inside configure_via_chroot.
    // Rationale: Alpine's `alpine-baselayout-data` ships /etc/shadow and is NOT
    // marked as config-protected, so if `apk add` upgrades baselayout (almost
    // always the case on edge — the minirootfs tarball lags the current edge
    // repo by days or weeks) it REPLACES /etc/shadow wholesale, reverting the
    // root line to its empty-password default. Locking here pre-chroot would
    // therefore be silently undone by apk, leaving root passwordless on the
    // serial console (which ensure_securetty now explicitly allows for the
    // admin user). Same class of silent stomp applies to /etc/inittab and
    // /etc/securetty — their fixups are also re-applied post-apk-add.

    // /etc/resolv.conf
    write_file(rootfs, "etc/resolv.conf", &build_resolv_conf(config))?;

    // /etc/network/interfaces
    let ifaces = generate_interfaces(config, board);
    write_file(rootfs, "etc/network/interfaces", &ifaces)?;

    // /etc/inittab — write the file from scratch. We own the openrc sysinit /
    // boot / default lines, the standard tty1..tty6 getty block, and any
    // serial console getty derived from `boot.console` + `console=<dev>`
    // tokens in `extra_cmdline`. Owning the whole file (vs. appending to
    // alpine-baselayout's stock copy) means a busted boot where login: appears
    // without any openrc service banner can't happen — busybox-init reads the
    // file we wrote, sees the `::sysinit:/sbin/openrc sysinit` lines, and
    // drives the runlevels deterministically.
    //
    // We do NOT pass `init=` on the kernel cmdline: Alpine's `openrc` package
    // ships `/sbin/openrc` + `/sbin/openrc-run` only — there is no
    // `/sbin/openrc-init` binary, and a hardcoded `init=` to a missing path
    // makes the kernel panic ("Requested init … failed (error -2)") with no
    // fallback. PID 1 stays as busybox via /sbin/init → /bin/busybox.
    let extra_for_getty = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    write_inittab(rootfs, &board.toml.boot.console, extra_for_getty)?;

    // /etc/securetty — serial login for root. Alpine's default list covers ttyS0..ttyS3
    // and tty1..tty8; boards using other consoles (ttyFIQ0 on Rockchip, ttyAMA* on AllWinner,
    // ttyS4+ on some SoCs) get rejected with "Login incorrect" on the serial line without
    // an entry. The extra_cmdline may reference additional consoles (e.g. ttyFIQ0), so scan
    // it too.
    let extra = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    ensure_securetty(rootfs, &board.toml.boot.console, extra)?;

    Ok(())
}

/// Re-generate the system files that `apk add` / package post-install hooks
/// may have stomped. Mirrors the body of `configure_system_files` but limited
/// to the files known to be at risk — cheaper than re-running the whole
/// function and keeps the re-apply set explicit so future additions are
/// visible. Called from `configure_via_chroot` after the main `apk add`
/// batch and after the user-creation step so the admin's shadow entry is
/// already present.
fn reapply_baselayout_files(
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
            "127.0.0.1   localhost.localdomain localhost\n\
             ::1         localhost.localdomain localhost\n\
             127.0.1.1   {hn}.localdomain {hn}\n",
            hn = config.image.hostname
        ),
    )?;

    // /etc/fstab
    write_file(rootfs, "etc/fstab", &generate_fstab(board))?;

    // /etc/network/interfaces
    write_file(rootfs, "etc/network/interfaces", &generate_interfaces(config, board))?;

    // /etc/apk/repositories — re-pin the Alpine branch we built against so
    // an apk run on the booted target doesn't drift to a different release.
    let extra_repos = config.packages.repository_urls();
    write_apk_repositories(rootfs, alpine_version, &extra_repos)?;

    // /etc/resolv.conf — re-write post-apk to undo any stomp that the
    // openresolv / openssh / dnsmasq postinstall hooks may have applied.
    write_file(rootfs, "etc/resolv.conf", &build_resolv_conf(config))?;

    // /etc/NetworkManager/conf.d/99-fallback-dns.conf — pin our four public
    // nameservers as global fallback DNS for every NM-managed connection.
    // With NM's default `dns=default` plugin, /etc/resolv.conf is rewritten
    // from the union of (a) active-connection DNS (DHCP-provided + static),
    // and (b) global-dns-domain-* servers. Putting the public list in (b)
    // keeps DHCP DNS as primary on a corporate LAN AND guarantees
    // resolution survives a DHCP server that hands out no DNS.
    write_nm_fallback_dns(rootfs)?;

    Ok(())
}

/// Default nameservers shipped in /etc/resolv.conf and as NetworkManager
/// global fallback. Order:
///   1.1.1.1 — Cloudflare primary
///   1.1.1.2 — Cloudflare malware-blocking primary
///   8.8.8.8 — Google primary
///   8.8.4.4 — Google secondary
///
/// Listed in the resolver's preference order: glibc tries entries top-down.
/// Cloudflare first because their median latency on EU/AM peering is lower
/// than Google's; the malware-blocker is second so a quick failover lands
/// on a still-Cloudflare anycast box; Google is the third-party fallback so
/// "everything is down" failure mode requires both Cloudflare AND Google
/// outages simultaneously.
const DEFAULT_RESOLV_NAMESERVERS: &[&str] = &[
    "1.1.1.1",
    "1.1.1.2",
    "8.8.8.8",
    "8.8.4.4",
];

/// Build the /etc/resolv.conf body. Operator-configured nameservers (from
/// `[network.dns]` in config.toml) come first; the four public defaults
/// always follow them as an unconditional fallback. This way:
///   - operator's preferred DNS wins on a healthy network
///   - if the operator's DNS is unreachable (typical at firstboot on a new
///     VLAN), glibc falls through to the public anycast servers and the
///     box still resolves names — apk update, machine-id reg, curl, etc.
///   - operator NEVER has to remember to ALSO add public DNS as fallback;
///     that's what this builder is for.
fn build_resolv_conf(config: &Config) -> String {
    let mut out = String::new();
    out.push_str("# /etc/resolv.conf - managed by alpine2sbc.\n");
    out.push_str("# NetworkManager (with dns=default) overwrites this on each connection-up.\n");
    out.push_str("# The same four public fallbacks are also pinned as NM global-dns-domain-*\n");
    out.push_str("# in /etc/NetworkManager/conf.d/99-fallback-dns.conf, so they survive an NM rewrite.\n");
    let operator_ns = config
        .network
        .as_ref()
        .and_then(|n| n.dns.as_ref())
        .map(|d| d.nameservers.as_slice())
        .unwrap_or(&[]);
    for s in operator_ns {
        out.push_str(&format!("nameserver {}\n", s));
    }
    for s in DEFAULT_RESOLV_NAMESERVERS {
        out.push_str(&format!("nameserver {}\n", s));
    }
    out.push_str("options timeout:2 attempts:2 rotate single-request-reopen\n");
    out
}

/// Write /etc/NetworkManager/conf.d/99-fallback-dns.conf so NM's
/// `dns=default` plugin appends the four public fallbacks to whatever
/// DHCP / static-config provides. The `[global-dns-domain-*]` section
/// applies to every domain (no `name=` override).
fn write_nm_fallback_dns(rootfs: &Path) -> Result<()> {
    let mut body = String::from(
        "# /etc/NetworkManager/conf.d/99-fallback-dns.conf - managed by alpine2sbc.\n\
         # NetworkManager dns=default plugin appends these to whatever DHCP/static\n\
         # provides, so resolution survives a DHCP server that hands out no DNS.\n\
         #\n\
         # Edit /etc/resolv.conf at runtime to override; NM will preserve operator\n\
         # changes if the file's mtime is newer than NM's last rewrite. To remove\n\
         # the fallback entirely, delete this file and `rc-service networkmanager\n\
         # restart`.\n\
         \n\
         [global-dns-domain-*]\n\
         servers=",
    );
    body.push_str(&DEFAULT_RESOLV_NAMESERVERS.join(","));
    body.push('\n');
    write_file(rootfs, "etc/NetworkManager/conf.d/99-fallback-dns.conf", &body)?;
    Ok(())
}

/// Parse a `console=` value like `ttyS2,1500000n8` into `(tty, baud)`. Accepts
/// bare `ttyFIQ0` too (no baud → defaults to 115200).
fn parse_console_token(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.split_once(',') {
        Some((t, b)) => {
            let baud = b.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
            let baud = if baud.is_empty() { "115200" } else { baud };
            Some((t.trim().to_string(), baud.to_string()))
        }
        None => Some((trimmed.to_string(), "115200".to_string())),
    }
}

/// Write a complete /etc/inittab from scratch, owned by the builder.
///
/// We previously appended to whatever inittab the minirootfs / alpine-baselayout
/// shipped, on the assumption that the package's `::sysinit:/sbin/openrc …`
/// lines would always be present and always survive subsequent `apk add`
/// operations. That assumption broke at least once on Alpine edge: a target
/// boot ended directly at the busybox getty login prompt without any openrc
/// service banner, because the `::sysinit:` lines were silently missing or
/// misformatted. Owning the whole file removes that class of failure entirely
/// and gives us a single line of provenance for what PID 1 actually executes.
///
/// The file emits, in order:
///   1. `::sysinit:/sbin/openrc sysinit`   — mounts /proc, /sys, /dev, runs
///      sysinit-runlevel scripts (devfs, dmesg, hwdrivers, udev/mdev).
///   2. `::sysinit:/sbin/openrc boot`      — runs boot-runlevel scripts
///      (loopback, hostname, modules, sysctl, networking, syslog, …).
///   3. `::wait:/sbin/openrc default`      — runs default-runlevel scripts
///      (sshd, chronyd, crond, firstboot, …) and waits for them.
///   4. `tty1..tty6::respawn:/sbin/getty 38400 ttyN` — VT logins.
///   5. `<serial>::respawn:/sbin/getty -L <baud> <serial> vt100` for each
///      `console=` device on the kernel cmdline + `boot.console` in
///      board.toml. Skips numeric `ttyN` (already covered above) and the
///      `tty0` wildcard. Busybox getty arg order is `BAUD TTY [TERM]`.
///   6. `::ctrlaltdel:/sbin/reboot` and `::shutdown:/sbin/openrc shutdown`.
///
/// Called twice during phase 5: once in `configure_system_files` (before any
/// apk operations, gives the chroot a working init layout) and once in
/// `configure_via_chroot` after `apk add` (re-asserts ownership in case any
/// post-install hook touched the file). The function is idempotent so the
/// second call is harmless.
fn write_inittab(rootfs: &Path, console: &str, extra_cmdline: &str) -> Result<()> {
    let mut serials: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let consider = |raw: &str, list: &mut Vec<(String, String)>, seen: &mut std::collections::HashSet<String>| {
        if let Some((tty, baud)) = parse_console_token(raw) {
            // Skip empties and the kernel "all consoles" alias.
            if tty.is_empty() || tty == "tty0" {
                return;
            }
            // Skip numeric ttyN (1..6) — those are covered by the fixed
            // tty1..tty6 block below. tty10+ would technically be valid but
            // we have no SBC use case and busybox respawns are noisy.
            if tty.starts_with("tty")
                && tty.len() > 3
                && tty.as_bytes()[3].is_ascii_digit()
            {
                return;
            }
            if seen.insert(tty.clone()) {
                list.push((tty, baud));
            }
        }
    };
    consider(console, &mut serials, &mut seen);
    for tok in extra_cmdline.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("console=") {
            consider(rest, &mut serials, &mut seen);
        }
    }

    // Inittab is kept ASCII-only on purpose. busybox-init's parser is small and
    // we have observed boots where the openrc sysinit/wait lines did not fire
    // even though the file existed at /etc/inittab with our content; one
    // suspect was the UTF-8 em-dashes (U+2014, 0xE2 0x80 0x94) we previously
    // emitted in comments. The parser DOES skip lines starting with `#`, but
    // any byte sequence that confuses line buffering or read_line() is risky
    // when the cost of caution is zero. Use plain ASCII hyphens.
    //
    // The first non-comment line writes a sentinel file *before* invoking
    // openrc. After boot, the operator can run:
    //     ls /var/log/inittab-fired   ; cat /var/log/openrc-trace.log
    // - sentinel present  -> busybox-init read inittab (our lines fired)
    // - sentinel missing  -> busybox-init fell back to its built-in defaults
    //                        (so /etc/inittab was unreadable / unparsable)
    // - openrc-trace.log  -> stdout/stderr from each `openrc <runlevel>` call
    //                        with the exit code and timestamp. Survives reboot
    //                        because /var/log is on the rootfs partition.
    // The sentinel + trace use /bin/sh -c 'shell-cmd' because busybox-init
    // executes the action's process via execvp WITHOUT shell interpretation
    // (no redirection, no globbing). Wrapping in `sh -c` is the standard way
    // to get redirection inside an inittab line.
    let mut buf = String::from(
        "# /etc/inittab - generated by alpine2sbc. Do not edit; regenerate with the builder.\n\
         # Format: <id>:<runlevels>:<action>:<process>. busybox-init reads this file as PID 1.\n\
         #\n\
         # The sysinit/wait lines drive OpenRC through its three runlevels. If any of them\n\
         # is missing, busybox-init falls back to its hardcoded default actions\n\
         # (::sysinit:/etc/init.d/rcS + ::askfirst:/bin/sh) and OpenRC never runs.\n\
         #\n\
         # Action keywords match Alpine's stock /etc/inittab byte-for-byte:\n\
         #   sysinit -> openrc 'sysinit' runlevel (devfs/dmesg/udev). Runs before busybox\n\
         #             mounts /proc, /sys; the sysinit runlevel mounts them itself.\n\
         #   wait    -> openrc 'boot' and 'default'. Each blocks until the runlevel\n\
         #             completes before init proceeds.\n\
         #\n\
         # Sentinel + trace: see write_inittab() in src/rootfs.rs for the why.\n\
         #\n\
         # Early-mount line MUST run before anything that writes to disk. Alpine's\n\
         # initramfs-init mounts / read-only and expects OpenRC's localmount\n\
         # (boot runlevel) to remount rw. We use busybox /sbin/init (Alpine has\n\
         # no /sbin/openrc-init binary), and busybox-init does not mount /run,\n\
         # /proc, /sys, /dev on its own. So we do it here, in this exact order:\n\
         #   1. remount,rw /              -> sentinel + trace + openrc /run/openrc all writable\n\
         #   2. tmpfs on /run             -> openrc creates /run/openrc/{deptree,depconfig}\n\
         #   3. proc/sysfs/devtmpfs       -> idempotent: kernel mounts devtmpfs when\n\
         #                                  CONFIG_DEVTMPFS_MOUNT=y, but proc/sys are\n\
         #                                  not auto-mounted. Use `mountpoint -q` to\n\
         #                                  skip when already mounted (kernel + initramfs\n\
         #                                  may have done it).\n\
         #   4. mount --make-rshared /    -> rootless podman REQUIRES the root mount\n\
         #                                  to be a shared peer so its container mounts\n\
         #                                  propagate. Without this every `podman run`\n\
         #                                  prints `WARN \"/\" is not a shared mount`\n\
         #                                  and ID-mapped mounts may silently miss.\n\
         #                                  systemd boxes get this for free via\n\
         #                                  systemd-fstab-generator; OpenRC does not.\n\
         ::sysinit:/bin/sh -c 'mount -o remount,rw / 2>/dev/null; mountpoint -q /run || mount -t tmpfs -o rw,nosuid,nodev,mode=755,size=10% tmpfs /run; mountpoint -q /proc || mount -t proc -o rw,nosuid,nodev,noexec proc /proc; mountpoint -q /sys || mount -t sysfs -o rw,nosuid,nodev,noexec sysfs /sys; mountpoint -q /dev || mount -t devtmpfs -o rw,nosuid devtmpfs /dev; mount --make-rshared / 2>/dev/null'\n\
         ::sysinit:/bin/sh -c 'mkdir -p /var/log; date -u > /var/log/inittab-fired'\n\
         ::sysinit:/bin/sh -c 'echo \"=== sysinit @ $(date -u) ===\" >> /var/log/openrc-trace.log; /sbin/openrc sysinit >> /var/log/openrc-trace.log 2>&1; echo \"sysinit rc=$?\" >> /var/log/openrc-trace.log'\n\
         ::wait:/bin/sh -c 'echo \"=== boot @ $(date -u) ===\" >> /var/log/openrc-trace.log; /sbin/openrc boot >> /var/log/openrc-trace.log 2>&1; echo \"boot rc=$?\" >> /var/log/openrc-trace.log'\n\
         ::wait:/bin/sh -c 'echo \"=== default @ $(date -u) ===\" >> /var/log/openrc-trace.log; /sbin/openrc default >> /var/log/openrc-trace.log 2>&1; echo \"default rc=$?\" >> /var/log/openrc-trace.log'\n\
         \n\
         # Virtual console gettys (HDMI / DisplayPort).\n\
         tty1::respawn:/sbin/getty 38400 tty1\n\
         tty2::respawn:/sbin/getty 38400 tty2\n\
         tty3::respawn:/sbin/getty 38400 tty3\n\
         tty4::respawn:/sbin/getty 38400 tty4\n\
         tty5::respawn:/sbin/getty 38400 tty5\n\
         tty6::respawn:/sbin/getty 38400 tty6\n",
    );
    for (tty, baud) in &serials {
        buf.push_str(&format!(
            "\n# Serial console getty (alpine2sbc).\n\
             {tty}::respawn:/sbin/getty -L {baud} {tty} vt100\n",
            tty = tty,
            baud = baud,
        ));
    }
    buf.push_str(
        "\n# Three-finger salute reboots.\n\
         ::ctrlaltdel:/sbin/reboot\n\
         \n\
         # Drain OpenRC's shutdown runlevel before the kernel halts.\n\
         ::shutdown:/sbin/openrc shutdown\n",
    );

    let inittab_path = rootfs.join("etc/inittab");
    std::fs::write(&inittab_path, buf)
        .with_context(|| format!("write {}", inittab_path.display()))?;
    Ok(())
}

/// Append any missing tty entry to /etc/securetty. Without this, `login` rejects
/// root on consoles not in the default list (ttyFIQ0, ttyS4+, ttyAMA*…).
fn ensure_securetty(rootfs: &Path, console: &str, extra_cmdline: &str) -> Result<()> {
    // Collect candidates: primary board console + any `console=<dev>` token in extra_cmdline.
    let primary = console.split(',').next().unwrap_or("").trim().to_string();
    let mut wanted: Vec<String> = Vec::new();
    if !primary.is_empty() {
        wanted.push(primary);
    }
    for tok in extra_cmdline.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("console=") {
            let dev = rest.split(',').next().unwrap_or("").trim();
            if !dev.is_empty() {
                wanted.push(dev.to_string());
            }
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }

    let securetty_path = rootfs.join("etc/securetty");
    let mut existing = std::fs::read_to_string(&securetty_path).unwrap_or_default();
    let mut changed = false;
    for dev in &wanted {
        let already = existing.lines().any(|l| l.trim() == dev);
        if !already {
            if !existing.is_empty() && !existing.ends_with('\n') {
                existing.push('\n');
            }
            existing.push_str(dev);
            existing.push('\n');
            changed = true;
        }
    }
    if changed {
        std::fs::write(&securetty_path, existing)
            .with_context(|| format!("write {}", securetty_path.display()))?;
    }
    Ok(())
}

/// Overwrite the shadow line for `root` with `!` in the password slot — locks the
/// account against any password-based login (serial, SSH with PermitRootLogin yes,
/// local console). Preserves other fields with sane defaults: lastchg=today, min=0,
/// max=99999 ("never expire"), warn=7.
fn lock_root_account(rootfs: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = rootfs.join("etc/shadow");
    let content = std::fs::read_to_string(&path).context("read etc/shadow")?;
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() / 86400;
    let mut found = false;
    let lines: Vec<String> = content.lines().map(|l| {
        if l.starts_with("root:") {
            found = true;
            format!("root:!:{}:0:99999:7:::", days)
        } else {
            l.to_string()
        }
    }).collect();
    let mut new_content = lines.join("\n");
    if !found {
        new_content.push('\n');
        new_content.push_str(&format!("root:!:{}:0:99999:7:::", days));
    }
    if !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    std::fs::write(&path, new_content)
        .with_context(|| format!("write {}", path.display()))?;
    // Pin 0640 — see the matching chmod in create_user_direct for the rationale.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
        .context("chmod /etc/shadow 0640")?;
    Ok(())
}

/// Ext4 volume label is capped at 16 BYTES, not chars. `mke2fs -L <label>` silently
/// truncates longer input — so a multi-byte UTF-8 label can end up truncated mid-
/// codepoint on disk if we just `chars().take(16)` (which counts codepoints). The
/// mismatch between fstab's `LABEL=…` lookup (compared byte-wise by blkid) and the
/// actual on-disk label then makes `/` mount fail silently. Walk back from byte 16
/// to the nearest char boundary so the result is both ≤16 bytes and valid UTF-8.
pub(crate) fn truncate_ext_label(raw: &str) -> String {
    if raw.len() <= 16 {
        return raw.to_string();
    }
    let mut end = 16;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

/// Parse `lib/apk/db/installed` for explicit ownership/mode overrides on
/// individual files (`a:<uid>:<gid>:<mode>`) and directories
/// (`M:<uid>:<gid>:<mode>`). Returns a list of
/// `(path_relative_to_rootfs, uid, gid, mode_octal)`. Mode is the 12-bit
/// permission word (no S_IF* type bits) written by apk.
///
/// apk records overrides only when the file deviates from its packaging
/// default (0644 file / 0755 dir, owned by 0:0). The set therefore covers
/// exactly the inodes whose privileged bits matter: setuid (doas, sudo,
/// /bin/mount), setgid (wall, crontab, unix_chkpwd), and the few non-zero
/// gid assignments (shadow=42, wheel=10).
pub(crate) fn parse_apk_overrides(rootfs: &Path) -> Result<Vec<(String, u32, u32, u32)>> {
    let db_path = rootfs.join("lib/apk/db/installed");
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&db_path)
        .with_context(|| format!("read {}", db_path.display()))?;
    let mut overrides: Vec<(String, u32, u32, u32)> = Vec::new();
    let mut cur_dir: Option<String> = None;
    let mut cur_file: Option<String> = None;
    for line in content.lines() {
        if line.is_empty() {
            cur_dir = None;
            cur_file = None;
            continue;
        }
        let (k, v) = match line.split_once(':') {
            Some(kv) => kv,
            None => continue,
        };
        match k {
            "F" => {
                cur_dir = Some(v.to_string());
                cur_file = None;
            }
            "R" => {
                cur_file = Some(v.to_string());
            }
            "a" => {
                if let (Some(d), Some(f)) = (cur_dir.as_deref(), cur_file.as_deref()) {
                    if let Some((uid, gid, mode)) = parse_uid_gid_mode(v) {
                        let path = if d.is_empty() {
                            f.to_string()
                        } else {
                            format!("{}/{}", d, f)
                        };
                        overrides.push((path, uid, gid, mode));
                    }
                }
            }
            "M" => {
                if let Some(d) = cur_dir.as_deref() {
                    if let Some((uid, gid, mode)) = parse_uid_gid_mode(v) {
                        overrides.push((d.to_string(), uid, gid, mode));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(overrides)
}

fn parse_uid_gid_mode(s: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let uid: u32 = parts[0].parse().ok()?;
    let gid: u32 = parts[1].parse().ok()?;
    let mode: u32 = u32::from_str_radix(parts[2], 8).ok()?;
    Some((uid, gid, mode))
}

/// Walk `parse_apk_overrides` and chmod each entry on the host staging tree.
/// The host build process owns these inodes (uid = builder, e.g. 1000), and
/// POSIX allows owners to set setuid/setgid bits on their own files, so this
/// call lands the correct privileged bits on disk where bwrap had stripped
/// them. mke2fs -d in phase 6 then copies the mode straight into the ext4
/// inode table; chown_image_to_root in phase 6 flattens uid/gid to 0:0
/// without disturbing the mode field, and apply_apk_ownership_in_image
/// restores the few non-zero gid entries afterwards.
fn apply_apk_modes_on_host(rootfs: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let overrides = parse_apk_overrides(rootfs)?;
    let mut applied = 0usize;
    for (rel, _uid, _gid, mode) in &overrides {
        let host_path = rootfs.join(rel);
        let meta = match std::fs::symlink_metadata(&host_path) {
            Ok(m) => m,
            Err(_) => continue, // file vanished or never extracted
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        std::fs::set_permissions(&host_path, std::fs::Permissions::from_mode(*mode))
            .with_context(|| format!("chmod 0{:o} {}", mode, host_path.display()))?;
        applied += 1;
    }
    info!("Applied apk-DB modes to {} entries on host staging", applied);
    Ok(())
}

/// FAT32 volume label is capped at 11 BYTES in its 8.3 legacy form; the kernel's
/// mount-by-label lookup is exact-match against those bytes. Same codepoint-
/// boundary concern as ext4 above.
pub(crate) fn truncate_fat_label(raw: &str) -> String {
    let upper = raw.to_ascii_uppercase();
    if upper.len() <= 11 {
        return upper;
    }
    let mut end = 11;
    while end > 0 && !upper.is_char_boundary(end) {
        end -= 1;
    }
    upper[..end].to_string()
}

fn generate_fstab(board: &GenericBoard) -> String {
    let mut lines = String::from("# <device>   <mountpoint>   <fstype>   <options>   <dump>   <pass>\n");
    // Alpine's baselayout ships a fstab with pseudo-fs entries (/tmp tmpfs, removable
    // media stubs, etc.). We replace that file wholesale with this generator, so we
    // must carry forward the entries applications actually rely on. /proc, /sys,
    // /dev, /dev/pts and /dev/shm are mounted by the OpenRC sysinit runlevel without
    // fstab help, but /tmp as tmpfs is not — without this entry every /tmp write
    // lands on the rootfs partition, wears out SD cards faster and can fill the
    // root partition when long-running services rotate logs or compile tools there.
    lines.push_str("tmpfs       /tmp           tmpfs      nosuid,nodev,size=256M   0   0\n");
    let root_part_label = &board.toml.boot.root_part_label;
    for part in board.partitions().parts {
        // FAT volume labels are stored uppercase (11-char 8.3 convention). Kernel
        // mount-by-label is case-sensitive, so vfat entries must match what mkfs.vfat
        // wrote — see the -n handling in src/image.rs::populate_boot_partition().
        //
        // For ext4 `/`: the GPT partition label and the ext4 volume label are two
        // independent strings. `mke2fs -L` in image.rs is called with
        // `board.toml.boot.root_part_label`, NOT with `part.label`. If those diverge
        // (operator edits one without the other, or renames only the GPT label for
        // cosmetic reasons), fstab's `LABEL=<part.label>` would resolve to nothing
        // because blkid searches for the *filesystem* label, not the GPT label.
        // Symptom: `mount -a` fails for / silently, localmount degrades, firstboot
        // refuses to rerun with "cannot derive parent disk" because findmnt sees /
        // as a kernel-mounted bind rather than a proper fstab entry. Use
        // `root_part_label` for the `/` mountpoint specifically, keeping fstab in
        // sync with the `-L` argument to mke2fs. Truncated to 16 bytes to match
        // mke2fs's silent truncation.
        let label = if part.filesystem.eq_ignore_ascii_case("vfat")
            || part.filesystem.eq_ignore_ascii_case("fat")
        {
            truncate_fat_label(&part.label)
        } else if part.mountpoint == "/" {
            truncate_ext_label(root_part_label)
        } else {
            part.label.clone()
        };
        // vfat/fat: pass=0 is mandatory. Alpine's OpenRC fsck runs `fsck -A` at boot
        // and will attempt `fsck.vfat`; if dosfstools isn't installed it drops into
        // a maintenance prompt, which hangs headless SBC deployments. Pass 1 for /,
        // 2 for other non-vfat mounts, 0 for vfat/fat regardless of mountpoint.
        let is_fat = part.filesystem.eq_ignore_ascii_case("vfat")
            || part.filesystem.eq_ignore_ascii_case("fat");
        let pass = if is_fat {
            "0"
        } else if part.mountpoint == "/" {
            "1"
        } else {
            "2"
        };
        // Mount options:
        //   - /boot (vfat): `nofail` — if the FAT partition is ever corrupt or the
        //     volume label is wrong, OpenRC's localmount otherwise fails the whole
        //     boot sequence into a maintenance shell. Headless SBCs can't recover
        //     from that without a serial console. nofail lets the system still come
        //     up multi-user so the operator can SSH in and fix /boot.
        //     `umask=0022` keeps world-readable permissions on DTBs and extlinux.conf
        //     (default vfat mount leaves them 0755/0644 which is already fine, but
        //     pinning avoids a kernel that changes default vfat umask).
        //   - non-vfat /: keep `defaults`; ext4 defaults include rw,relatime which is
        //     what we want on SD/eMMC to reduce wear.
        //   - other non-vfat mounts: `defaults` too.
        let opts: &str = if is_fat {
            "defaults,nofail,noatime,umask=0022"
        } else if part.mountpoint == "/" {
            // noatime cuts SD/eMMC write amplification; errors=remount-ro turns a
            // read error into a safer degraded-boot rather than a panic loop.
            "defaults,noatime,errors=remount-ro"
        } else {
            "defaults,noatime"
        };
        lines.push_str(&format!(
            "LABEL={label}   {mp}   {fs}   {opts}   0   {pass}\n",
            label = label,
            mp = part.mountpoint,
            fs = part.filesystem,
            opts = opts,
            pass = pass,
        ));
    }
    lines
}

fn generate_interfaces(config: &Config, board: &GenericBoard) -> String {
    let mut out = String::from("auto lo\niface lo inet loopback\n\n");
    let (default_ifaces, hotplug_ifaces): (&[String], &[String]) = board
        .toml
        .network
        .as_ref()
        .map(|n| (n.default_interfaces.as_slice(), n.hotplug_interfaces.as_slice()))
        .unwrap_or((&[], &[]));

    if let Some(ref net) = config.network {
        if let Some(ref ifaces) = net.interfaces {
            for (iface, value) in ifaces {
                // Accept a plain mode string ("dhcp") OR a table with keys
                // { mode, address, netmask, gateway, dns }. The fallback branch before
                // this patch silently rewrote every non-"dhcp" entry (including static
                // IPs) as DHCP, so a user's static config was ignored and the box
                // re-DHCP'd on boot — often onto the wrong subnet.
                if let Some(mode) = value.as_str() {
                    match mode {
                        "dhcp" | "auto" => {
                            out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                        }
                        "manual" => {
                            out.push_str(&format!("auto {iface}\niface {iface} inet manual\n\n"));
                        }
                        other => {
                            log::warn!(
                                "network.interfaces.{iface} mode '{other}' not recognised; falling back to dhcp"
                            );
                            out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                        }
                    }
                } else if let Some(tbl) = value.as_table() {
                    let mode = tbl.get("mode").and_then(|v| v.as_str()).unwrap_or("dhcp");
                    if mode == "static" {
                        let addr = tbl.get("address").and_then(|v| v.as_str()).unwrap_or("");
                        let netmask = tbl.get("netmask").and_then(|v| v.as_str());
                        let gateway = tbl.get("gateway").and_then(|v| v.as_str());
                        out.push_str(&format!("auto {iface}\niface {iface} inet static\n"));
                        if !addr.is_empty() {
                            out.push_str(&format!("    address {addr}\n"));
                        }
                        if let Some(nm) = netmask {
                            out.push_str(&format!("    netmask {nm}\n"));
                        }
                        if let Some(gw) = gateway {
                            out.push_str(&format!("    gateway {gw}\n"));
                        }
                        out.push('\n');
                    } else {
                        out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                    }
                } else {
                    out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
                }
            }
        }
    } else {
        // Default: DHCP on explicit auto-start interfaces…
        for iface in default_ifaces {
            out.push_str(&format!("auto {iface}\niface {iface} inet dhcp\n\n"));
        }
        // …plus cable-triggered setup for the rest (no DHCP timeout at boot).
        for iface in hotplug_ifaces {
            out.push_str(&format!(
                "allow-hotplug {iface}\niface {iface} inet dhcp\n\n"
            ));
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

    // Bootable-baseline packages. These are not optional: without them the image
    // either panics at init (no alpine-base/openrc), stalls at rootfs mount
    // (no mmc/nvme kmods bundled by mkinitfs), halts at fsck prompt (no dosfstools
    // for the vfat /boot), fails firstboot resize (no util-linux/e2fsprogs-extra),
    // or cannot regenerate machine-id (no dbus). Union with the user's list so
    // duplicates are harmless.
    const BASELINE: &[&str] = &[
        "alpine-base",
        // ca-certificates-bundle ships /etc/ssl/cert.pem (the trusted-root
        // bundle that OpenSSL/LibreSSL/musl-tls all consult by default).
        // Without this file `apk update` against the default
        // https://dl-cdn.alpinelinux.org/... repos fails on the running
        // image with "TLS: server certificate not trusted" — apk has the
        // mirror reachable, the wire is fine, but no anchor for the cert
        // chain. Stock Alpine pulls this transitively via several base
        // packages, but on a minirootfs assembled by hand the chain can
        // miss it. Pin explicitly so a future apk dep change cannot
        // regress this.
        //
        // ca-certificates (without -bundle) adds /usr/sbin/update-ca-
        // certificates and the /usr/local/share/ca-certificates drop-in
        // dir, so an operator can install a corporate root CA post-deploy
        // and run `update-ca-certificates` to merge it into cert.pem.
        "ca-certificates-bundle",
        "ca-certificates",
        "openrc",
        // OpenRC-native init scripts for busybox daemons (syslog, crond, klogd).
        // Without this, `rc-update add syslog boot` silently no-ops, the board
        // boots with no syslog, and /var/log/messages stays empty — every later
        // debug story that asks "what does dmesg/syslog say" hits a wall.
        //
        // We previously also listed `busybox-initscripts` as a fallback during a
        // packaging-rename window. Edge has since removed that legacy SysV-style
        // package outright (`apk add busybox-initscripts` errors with
        // "no such package"), aborting the whole rootfs build before any of the
        // boot-critical baseline lands. The OpenRC-native package is the only
        // one that exists on current edge; carry just that name.
        "busybox-openrc",
        "mkinitfs",
        "util-linux",
        "sfdisk",
        "gptfdisk",
        "parted",
        "e2fsprogs",
        "e2fsprogs-extra",
        "dosfstools",
        "dbus",
        "openssh",
        // tzdata — /etc/localtime is a symlink into /usr/share/zoneinfo/; without this
        // package the target is missing and every libc tz call falls back to UTC silently.
        "tzdata",
        // ifupdown-ng — /etc/init.d/networking is a stub that invokes ifup/ifdown.
        // Without one of ifupdown/ifupdown-ng, `rc-service networking start` exits 1
        // and sshd (which `need net`) never starts. We pick ifupdown-ng because the
        // default /etc/network/interfaces syntax we emit (inet dhcp / inet static with
        // indented address/netmask/gateway) is the ifupdown-ng dialect; classic
        // ifupdown would parse it but log warnings for unknown keywords.
        "ifupdown-ng",
        // wireless-regdb — ships /lib/firmware/regulatory.db. cfg80211 is built into
        // the kernel for IPv6/socket plumbing reasons (PACKET, INET, etc. transitively
        // pull cfg80211 on some defconfigs) and at boot it asks the kernel firmware
        // loader to read regulatory.db. Without the file the boot log gets two
        // benign-but-loud lines per boot:
        //   `platform regulatory.0: Direct firmware load for regulatory.db failed with error -2`
        //   `cfg80211: failed to load regulatory.db`
        // The package is ~12 KiB and removes the noise — and means a USB WiFi dongle
        // plugged in post-deploy gets a valid regdomain on first scan instead of
        // `regulatory_set_wiphy_regd_sync()` failing silently.
        "wireless-regdb",
        // pciutils — provides `lspci`. Without it, `lspci` is absent on the
        // target and operators triaging "why is eth0 missing" cannot enumerate
        // PCIe devices to confirm the controller is present. ~80 KiB.
        "pciutils",
        // ethtool — link-state, ring sizes, offload toggles, EEPROM dumps.
        // Mandatory for diagnosing 2.5GbE flakiness on RTL8125 (which has a
        // notorious EEE/ASPM interaction). ~250 KiB.
        "ethtool",
        // NetworkManager + nmtui curses UI + WiFi backend. NM is the
        // default network manager on this image — registered in
        // BASELINE_DEFAULT (see configure_runlevels). ifupdown-ng is
        // installed (the package above is needed for /etc/init.d/networking
        // to exist as an *option*) but NOT enabled in any runlevel. Running
        // both managers on the same iface produces flapping carrier and
        // unpredictable IPs — never enable both at once. To revert to
        // ifupdown-ng on a deployed image: `doas rc-update add networking
        // boot && doas rc-update del networkmanager default && doas reboot`.
        "networkmanager",
        "networkmanager-tui",
        "networkmanager-wifi",
        // wpa_supplicant — required by NM-WiFi for WPA2/WPA3 auth.
        "wpa_supplicant",
        // iw — userspace tool for cfg80211 (channel scan, regdom, link info).
        // ~150 KiB. Pairs with wireless-regdb above.
        "iw",
        // Firmware blobs. Drivers built in/out of the kernel only do half
        // the work — every modern NIC + WiFi chip needs a vendor blob loaded
        // at probe time. Without these the driver binds, claims the device,
        // and then sits in a permanent NO-CARRIER / no-association state with
        // a single `Direct firmware load for X failed with error -2` line in
        // dmesg. The blobs are split across many `linux-firmware-*` Alpine
        // packages so we install only what this hardware family needs:
        //
        //   linux-firmware-rtl_nic — RTL8125B firmware for the two on-PCIe
        //     2.5GbE NICs. Without rtl_nic/rtl8125b-2.fw the PHY does not
        //     train and `ip link` shows NO-CARRIER even with a cable.
        //   linux-firmware-rtw89   — RTL8852BE WiFi 6 firmware (rtw8852be
        //     fw + rfe_type variants). The 8852BE is on PCIe (10ec:b852).
        //   linux-firmware-brcm    — Broadcom AP6275P/AP6256 SDIO firmware
        //     blobs (cyfmac43752-sdio.* and friends). The M.2 E-key WiFi
        //     slot uses a Broadcom chip on most OPi 5 Plus SKUs.
        //   linux-firmware-other   — catch-all for misc devices (RTC, USB
        //     dongles, fallback). Adds ~30 MiB but covers operator-hotplug
        //     hardware.
        "linux-firmware-rtl_nic",
        "linux-firmware-rtw89",
        "linux-firmware-brcm",
        "linux-firmware-other",
        // python3 — required when this image is the managed node for an
        // Ansible control machine. Ansible runs by ssh-ing in and invoking
        // a Python interpreter on the target (`ansible_python_interpreter`
        // defaults to `/usr/bin/python3`). Without python3 installed,
        // every play fails at the gather-facts stage with
        //   /bin/sh: /usr/bin/python3: not found
        // Alpine's `python3` package is ~50 MiB but pulls only the stdlib;
        // pip / setuptools / wheel are NOT included (the operator can apk
        // add `py3-pip` post-deploy if their roles need pure-Python deps).
        // Most Ansible builtin modules use only stdlib, so this is enough
        // for `apt`, `service`, `copy`, `template`, `command`, `shell`,
        // `setup`, etc. on a managed node.
        "python3",
    ];
    let mut all: Vec<String> = BASELINE.iter().map(|s| s.to_string()).collect();
    all.extend(config.packages.all_packages());
    // Device-manager service files. Alpine splits the binary (`eudev` or `busybox`
    // providing `mdev`) from the OpenRC init scripts (`eudev-openrc`, `mdev-openrc`).
    // If only the binary package is listed, `rc-update add udev sysinit` below
    // silently no-ops because /etc/init.d/udev doesn't exist — the boot then runs
    // without a device manager at all. Symptoms:
    //   - No /dev/disk/by-label/ symlinks → initramfs can still mount root via
    //     blkid scan, but userspace mounts by LABEL= in fstab race with a half-
    //     populated /dev; /boot sometimes fails to mount.
    //   - `allow-hotplug` in /etc/network/interfaces never fires (needs a udev/
    //     mdev event pipeline), so a cable plugged in after boot doesn't bring
    //     the NIC up.
    //   - `rc-service networking start` waits 30–60s on DHCP timeouts for any
    //     interface marked `auto` where the link-state hasn't been signalled.
    // Decide based on what the user explicitly asked for; default to `mdev` when
    // nothing is specified because it adds the smallest footprint and the
    // `busybox` binary is already in BASELINE.
    let wants_eudev = all.iter().any(|p| p == "eudev" || p == "eudev-openrc");
    if wants_eudev {
        if !all.iter().any(|p| p == "eudev-openrc") {
            all.push("eudev-openrc".to_string());
        }
    } else if !all.iter().any(|p| p == "mdev-openrc" || p == "busybox-mdev-openrc") {
        // mdev-openrc is the current package name on Alpine edge; older branches
        // shipped it as `busybox-mdev-openrc`. apk resolves either transparently
        // on edge because of `provides=`, so listing one is enough.
        all.push("mdev-openrc".to_string());
    }
    all.sort();
    all.dedup();
    let pkg_str = all.join(" ");
    run_in_chroot(rootfs, &format!("apk add --no-cache {}", pkg_str))
        .context("Package installation failed")?;

    // Rebuild /etc/ssl/cert.pem from the anchors shipped by
    // ca-certificates-bundle + ca-certificates. Alpine's apk post-install
    // hook for ca-certificates DOES call this script, but under qemu-
    // aarch64 user emulation inside bwrap the hook can fail silently
    // (mismatched syscall ABI between the static-linked update script
    // and the host kernel). Without a re-run, /etc/ssl/cert.pem ends up
    // empty or stale; on the booted target `apk update` against
    // https://dl-cdn.alpinelinux.org/... bails with
    //   `TLS: server certificate not trusted`
    // which reads as a network bug but is a missing-anchors bug. Calling
    // the script unconditionally here is idempotent and cheap (~50 ms).
    run_in_chroot(rootfs, "update-ca-certificates --fresh 2>/dev/null || true").ok();

    // doas or sudo
    let use_doas = config.sudo.use_doas;
    if use_doas {
        run_in_chroot(rootfs, "apk add --no-cache doas").ok();
        // Symlink /usr/bin/sudo -> /usr/bin/doas. Lots of upstream tooling
        // (Ansible's default `become_method: sudo`, Makefiles, install.sh
        // scripts, third-party docs) hard-codes the literal string `sudo`.
        // doas is argv-compatible enough for the common `sudo <cmd>` and
        // `sudo -u <user> <cmd>` shapes; the symlink lets that tooling Just
        // Work without per-image patching. `ln -sf` is idempotent. Skip the
        // shim if the real `sudo` package is also installed (defensive — the
        // current branch only installs one or the other, but a config edit
        // could change that).
        run_in_chroot(
            rootfs,
            "[ ! -e /usr/bin/sudo ] && ln -sf /usr/bin/doas /usr/bin/sudo || true",
        ).ok();
    } else {
        run_in_chroot(rootfs, "apk add --no-cache sudo").ok();
    }

    // System users for daemons whose apk post-install scripts can fail silently
    // under qemu-aarch64 user emulation inside bwrap. Alpine's chrony / dbus /
    // busybox-openrc post-install hooks call `addgroup -S` + `adduser -S` with
    // `2>/dev/null`, so any failure (qemu syscall edge-case, locked passwd file,
    // etc.) is invisible at build time and surfaces only at first boot:
    //   * Starting busybox klogd … start-stop-daemon: user 'klogd' not found
    //   * Starting chronyd ... Could not get user/group ID of chrony
    //   * checkpath: owner 'root:messagebus' not found
    // Result: klogd/chronyd refuse to start, dbus refuses to chown its socket
    // dir → polkit/avahi/podman+systemd-bridge degrade or fail. The clock-skew
    // warning in dmesg is downstream of chronyd failing to start.
    // Solution: ensure each daemon's user+group+shadow row exists. Idempotent:
    // skips when already present from a successful post-install run.
    ensure_system_users(rootfs, &all).context("Failed to ensure system users")?;

    // Re-apply the system files that `apk add` above may have stomped.
    //
    // /etc/inittab, /etc/securetty, /etc/shadow, /etc/fstab, /etc/hosts,
    // /etc/hostname, /etc/network/interfaces and /etc/apk/repositories are all
    // owned (or clobberable) by alpine-baselayout / alpine-baselayout-data /
    // ifupdown-ng / apk-tools. apk's config-protection is per-package and not
    // uniformly applied across these files — we've already seen inittab and
    // securetty get stomped wholesale when baselayout bumps (commit b3283b3).
    // Treat every file the build writes before `apk add` as at risk and
    // re-generate after the install phase. Failure modes if skipped:
    //   - fstab reset → /boot no longer mounts by label, `apk upgrade` for the
    //     kernel lands in a bind-mount dir instead of the vfat partition,
    //     next reboot drops into U-Boot with no kernel image on /boot.
    //   - /etc/hosts reset → 127.0.1.1 FQDN line gone, any service that
    //     resolves its own hostname (rsyslog forwarding, postfix HELO,
    //     chronyd peer lookup) fails or degrades.
    //   - /etc/hostname reset to "localhost" → DHCP client-id for every unit
    //     on a LAN collapses to the same value, leases collide.
    //   - /etc/network/interfaces reset → ifupdown-ng package postinstall
    //     writes a stub with `auto lo` only, `rc-service networking start`
    //     brings up only loopback, sshd's `need net` is satisfied but the
    //     board is unreachable over ethernet.
    //   - /etc/apk/repositories reset → points at whatever Alpine version
    //     the minirootfs was, not the requested edge/v3.xx. Subsequent apk
    //     runs on the booted target pull from the wrong branch.
    //   - /etc/resolv.conf reset → empty file, DNS lookups return SERVFAIL
    //     until dhcpcd rewrites it (OK on DHCP, broken on static-ip config).
    // All generators are idempotent / overwrite-on-write so re-running is safe.
    let extra = board.toml.boot.extra_cmdline.as_deref().unwrap_or("");
    write_inittab(rootfs, &board.toml.boot.console, extra)?;
    ensure_securetty(rootfs, &board.toml.boot.console, extra)?;
    reapply_baselayout_files(rootfs, config, board, alpine_version)?;

    // Create user, set password, add to groups — done on host to avoid bwrap single-UID
    // mapping: adduser chowns /home to the new UID which isn't mapped → EPERM inside bwrap.
    let user = config.effective_user().context("No user configured in [[users]] or [user]")?;
    create_user_direct(rootfs, user).context("Failed to create user")?;

    // Lock root AFTER apk add + create_user_direct. apk add can replace
    // /etc/shadow when alpine-baselayout-data bumps; create_user_direct then
    // appends the admin entry. Locking here rewrites only the `root:` line,
    // leaving the admin entry intact, and the lock is not subsequently undone
    // by any later step. Without this ordering, the minirootfs empty-password
    // default for root re-appears on the serial console.
    lock_root_account(rootfs)?;

    // /etc/subuid + /etc/subgid for podman rootless. Without these files,
    // `podman run` as the admin user fails immediately with
    //   `cannot find UID/GID for user admin: No subuid ranges found for user
    //    "admin" in /etc/subuid`
    // — and Alpine's adduser (when adduser is used; we open-code user creation)
    // does NOT auto-populate them. Allocate one range per user, 65536 IDs each,
    // starting at 100000 — the de-facto standard from systemd/Debian/Fedora so
    // ID-mapped volumes are interoperable across distros.
    //
    // Only emit when podman or its companion packages are in the install set.
    // On a non-container image these files are unused but harmless; on an image
    // that DOES want podman they're load-bearing. shadow-uidmap is the package
    // that provides /usr/bin/newuidmap and /usr/bin/newgidmap (the setuid
    // helpers podman invokes); add it defensively when podman is detected.
    let wants_podman = all.iter().any(|p|
        p == "podman" || p == "fuse-overlayfs" || p == "slirp4netns" || p == "crun"
    );
    if wants_podman {
        if !all.iter().any(|p| p == "shadow-uidmap") {
            run_in_chroot(rootfs, "apk add --no-cache shadow-uidmap").ok();
        }
        let users_for_subid: Vec<String> = vec![user.name.clone()];
        let (subuid, subgid) = crate::hardening::generate_subuid_subgid(&users_for_subid);
        write_file(rootfs, "etc/subuid", &subuid)?;
        write_file(rootfs, "etc/subgid", &subgid)?;

        // shadow-uidmap's apk post-install hook is supposed to set
        // capabilities on /usr/bin/newuidmap and /usr/bin/newgidmap
        // (cap_setuid+ep, cap_setgid+ep). Under qemu-aarch64 user
        // emulation inside bwrap that hook can fail silently, leaving
        // both binaries with mode 0755 and no caps. Rootless podman
        // then dies with:
        //   newuidmap: Could not set caps
        //   Error: cannot set up namespace using "/usr/bin/newuidmap":
        //   should have setuid or have filecaps setuid: exit status 1
        //
        // Two ways to fix this on the booted image:
        //   (a) chmod 4755 (setuid root). Universal — every fs preserves
        //       the bit. mke2fs -d copies it across to the ext4 image.
        //   (b) setcap cap_setuid,cap_setgid+ep. More precise but
        //       depends on xattr preservation through the image build.
        //
        // We do BOTH. setcap first (preferred, podman/runc try it
        // before falling back to setuid). chmod 4755 second as a
        // belt-and-braces — if setcap silently failed under qemu, the
        // setuid bit still rescues podman. Either path means podman
        // works on first boot without operator intervention.
        for bin in &["/usr/bin/newuidmap", "/usr/bin/newgidmap"] {
            run_in_chroot(rootfs, &format!("setcap cap_setuid,cap_setgid+ep {} 2>/dev/null || true", bin)).ok();
            run_in_chroot(rootfs, &format!("chmod 4755 {} 2>/dev/null || true", bin)).ok();
        }
    }

    // Enable rc_logger so every init-script's stdout/stderr lands in
    // /var/log/rc.log, regardless of whether the operator was watching
    // serial vs HDMI at boot time. Without this, openrc's `ebegin/eend`
    // output goes ONLY to /dev/console (= the LAST `console=` token in the
    // kernel cmdline). When a debug session starts post-boot, the only
    // record of what happened during runlevel transitions is what the
    // operator happened to capture live — which is none of it for a
    // headless server pulled out of a rack the next day. Enabling this
    // makes "what failed at boot" answerable by `cat /var/log/rc.log`.
    //
    // Stock /etc/rc.conf ships with the line commented out:
    //   #rc_logger="NO"
    // Replace it with an uncommented YES. We use a simple sed-style line
    // rewrite via in-place read+write so the rest of the operator-tunable
    // file (cgroup_mode, rc_parallel, rc_depend_strict, …) stays untouched.
    let rc_conf_path = rootfs.join("etc/rc.conf");
    if let Ok(mut content) = std::fs::read_to_string(&rc_conf_path) {
        let mut changed = false;
        // Match the commented stock line and replace with active form.
        if let Some(idx) = content.find("#rc_logger=\"NO\"") {
            content.replace_range(
                idx..idx + "#rc_logger=\"NO\"".len(),
                "rc_logger=\"YES\"",
            );
            changed = true;
        } else if !content.lines().any(|l| l.trim_start().starts_with("rc_logger=")) {
            // No line at all (unlikely on Alpine, but be safe). Append.
            if !content.ends_with('\n') { content.push('\n'); }
            content.push_str("rc_logger=\"YES\"\n");
            changed = true;
        }
        if changed {
            std::fs::write(&rc_conf_path, &content)
                .with_context(|| format!("write {}", rc_conf_path.display()))?;
        }
    }

    // /etc/init.d/rcS — busybox-init's hardcoded fallback action target. If
    // /etc/inittab somehow becomes unreadable (FS corruption, an apk upgrade
    // that ships an empty file, a future code path that doesn't write it),
    // busybox-init falls back to its built-in default action set, the
    // first of which is `::sysinit:/etc/init.d/rcS`. Without this file the
    // fallback hits ENOENT, the system continues with no sysinit at all,
    // and the operator sees `Please press Enter to activate this console`
    // (busybox's `::askfirst:/bin/sh` default) — no openrc, no networking,
    // no sshd. This file makes the fallback path also drive openrc, so the
    // boot is recoverable even when the inittab path is broken.
    //
    // Not a substitute for /etc/inittab — busybox prefers inittab when it's
    // readable. Not symlinked into any /etc/runlevels/ directory either,
    // so openrc never invokes this file when running a runlevel; only
    // busybox-init's fallback path can reach it.
    let rcs_path = rootfs.join("etc/init.d/rcS");
    std::fs::write(
        &rcs_path,
        "#!/bin/sh\n\
         # busybox-init fallback: only invoked if /etc/inittab is unreadable.\n\
         # Drives OpenRC through sysinit/boot/default so the system still comes\n\
         # up. Output mirrored to /var/log/rcS-fallback.log for post-mortem.\n\
         set -u\n\
         LOG=/var/log/rcS-fallback.log\n\
         mkdir -p /var/log\n\
         {\n\
         \techo \"=== rcS fallback fired @ $(date -u) ===\"\n\
         \techo \"This file should NOT exist on a healthy boot - its presence means\"\n\
         \techo \"busybox-init could not parse /etc/inittab and fell back to defaults.\"\n\
         \t/sbin/openrc sysinit\n\
         \t/sbin/openrc boot\n\
         \t/sbin/openrc default\n\
         } 2>&1 | tee -a \"$LOG\"\n",
    ).with_context(|| format!("write {}", rcs_path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&rcs_path, std::fs::Permissions::from_mode(0o755))
        .context("chmod /etc/init.d/rcS 0755")?;

    // Sysctl hardening — kernel.dmesg_restrict / kptr_restrict (kernel address
    // leak prevention), rp_filter, ICMP redirect blocking, syncookies, ASLR.
    // Each tunable is a one-line write to /proc/sys/* applied at boot by the
    // openrc `sysctl` service (already in BASELINE_BOOT). Without this file,
    // /etc/sysctl.conf is whatever Alpine ships (mostly empty), which leaves
    // kernel pointers readable from any user shell — fingerprintable for
    // local privilege-escalation chains. Splitting into 99-…-security.conf
    // means the operator's drop-ins (90-…-custom.conf etc.) sort BEFORE ours
    // and we win on conflicts; reverse that with a lower number if you want
    // operator overrides to win.
    let sysctl_sec = crate::hardening::generate_sysctl_security(
        &crate::hardening::SysctlConfig::default(),
    );
    write_file(rootfs, "etc/sysctl.d/99-sbc-builder-security.conf", &sysctl_sec)?;

    // Container sysctls — only when podman is actually in the install set.
    // ip_forward + max_user_namespaces + inotify limits are needed for any
    // non-trivial container workload (network bridge, multiple containers,
    // file-watching apps). Emitting them on a non-container image would
    // expose the box to a forwarding-by-default footgun, so keep gated.
    if wants_podman {
        write_file(
            rootfs,
            "etc/sysctl.d/99-sbc-builder-containers.conf",
            crate::hardening::generate_sysctl_containers(),
        )?;
    }

    // /etc/login.defs — Alpine ships a permissive default (UMASK 022, no PASS_*
    // expiry). Replace with hardened values: UMASK 027 means new files are not
    // group/other-readable by default (mitigates accidental homedir leaks);
    // PASS_MAX_DAYS=90 forces password rotation on long-lived deployments.
    write_file(rootfs, "etc/login.defs", crate::hardening::generate_login_defs())?;

    // /etc/issue — legal banner shown by getty above the login prompt. Some
    // jurisdictions (US CFAA case law, UK Computer Misuse Act prosecutions)
    // require a banner asserting "authorized use only" for unauthorized-access
    // charges to stick. Cheap to ship; harmless when not needed.
    write_file(
        rootfs,
        "etc/issue",
        &crate::hardening::generate_issue(&config.image.hostname, board.display_name()),
    )?;

    // Default-deny nftables firewall, with SSH (port 22) carved open and ICMP
    // permitted by default. Operators add ports via FirewallConfig later when
    // [security.firewall] is wired into config.toml; the default here is the
    // tightest setting that still lets the user log in.
    //
    // We write the ruleset BUT only enable the OpenRC service if the user
    // actually installed `nftables`. /etc/init.d/nftables is owned by the
    // nftables package; rc-update against a missing init script silently
    // no-ops, but emitting the rules file with no service to load it is
    // useless noise in /etc.
    let wants_nftables = all.iter().any(|p| p == "nftables");
    if wants_nftables {
        // Open UDP/123 (NTP) inbound when the operator turned on the chrony
        // server. Without this carve-out the default-deny ruleset drops every
        // client query at the gate and chronyd silently looks "not used" —
        // operator sees clean logs but no client ever syncs.
        let mut fw = crate::hardening::FirewallConfig::default();
        if config.ntp.enable_server {
            fw.additional_udp_ports.push(123);
        }
        let nft = crate::hardening::generate_nftables(&fw);
        write_file(rootfs, "etc/nftables.nft", &nft)?;
        // /etc/conf.d/nftables points the init script at our ruleset. Alpine's
        // nftables package ships /etc/conf.d/nftables with NFTABLES_CONF set
        // to /etc/nftables.nft already, but pin it defensively in case the
        // package's default changes between Alpine versions.
        write_file(
            rootfs,
            "etc/conf.d/nftables",
            "# Generated by alpine-sbc-builder\nNFTABLES_CONF=\"/etc/nftables.nft\"\n",
        )?;
        // Add to `boot` runlevel so the firewall is loaded BEFORE sshd starts
        // in `default`. If we used `default`, there is a window between
        // localmount finishing and nftables loading where the box is on the
        // network with no filter — a real attacker on a hostile LAN could land
        // a connection in that gap. Boot-runlevel ordering closes the gap.
        run_in_chroot(rootfs, "rc-update add nftables boot").ok();
    }

    // Privilege escalation config
    if use_doas {
        // Alpine's doas package ships `/etc/doas.conf` as the single, canonical rule
        // file. It does NOT source `/etc/doas.d/*.conf` — that directory is an
        // OpenBSD-ism some distros add, not Alpine. Writing our rule to
        // /etc/doas.d/wheel.conf looked plausible but silently produced an image
        // where `doas` refused every escalation ("Operation not permitted") because
        // the only rule it ever read was the stock "# See doas.conf(5)" comment.
        // Append to /etc/doas.conf instead; we preserve whatever shipped so the
        // upstream comment stays visible to operators.
        let permit = if config.sudo.require_password { "permit" } else { "permit nopass" };
        let mut body = String::from("# alpine2sbc: allow wheel group\n");
        body.push_str(&format!("{} :wheel\n", permit));
        for rule in &config.sudo.extra_rules {
            body.push_str(rule);
            body.push('\n');
        }
        // Per-user passwordless_sudo override. doas evaluates rules top-to-bottom
        // and the LAST match wins, so per-user lines must come after the wheel
        // rule above to take effect.
        for u in config.all_users() {
            match u.passwordless_sudo {
                Some(true) => body.push_str(&format!("permit nopass {}\n", u.name)),
                Some(false) => body.push_str(&format!("permit persist {}\n", u.name)),
                None => {}
            }
        }
        append_file(rootfs, "etc/doas.conf", &body)?;
    } else {
        let nopasswd = if config.sudo.require_password { "" } else { " NOPASSWD:" };
        let mut body = format!("%wheel ALL=(ALL){} ALL\n", nopasswd);
        // Per-user override for sudoers — last matching line wins, same as doas.
        for u in config.all_users() {
            match u.passwordless_sudo {
                Some(true) => body.push_str(&format!("{} ALL=(ALL) NOPASSWD: ALL\n", u.name)),
                Some(false) => body.push_str(&format!("{} ALL=(ALL) PASSWD: ALL\n", u.name)),
                None => {}
            }
        }
        write_file(rootfs, "etc/sudoers.d/wheel", &body)?;
    }

    // Baseline OpenRC services required for a usable boot. Each `rc-update add` is
    // idempotent so overlap with user-requested services is harmless. Without these,
    // /proc and /sys aren't mounted (sysinit/boot runlevels), /etc/hostname is not
    // applied, the device manager doesn't populate /dev, and getty/sshd never start.
    //
    // Device manager selection — eudev or busybox-mdev, never both. If the user
    // (or the baseline, transitively) installed `eudev`, running mdev at the same
    // time causes a race for /dev nodes: two processes watching the same uevent
    // stream both try to mknod, one wins, and `/dev/disk/by-label/rootfs` may
    // be missing at the exact instant initramfs's nlplug-findfs probes for it.
    // The symptom is identical to a wrong `root=LABEL=` — rootwait spins forever
    // with no clear error. Pick the matching service set based on the package list.
    let has_eudev = all.iter().any(|p| p == "eudev" || p == "eudev-openrc");
    let mut baseline_sysinit: Vec<&str> = vec!["devfs", "dmesg"];
    if has_eudev {
        // eudev-openrc ships these three; they chain in the right order out of the
        // box via their own depend() blocks. `udev-settle` is optional on some
        // versions, but rc-update add is harmless if the service is missing.
        baseline_sysinit.extend_from_slice(&["udev", "udev-trigger", "udev-settle"]);
    } else {
        baseline_sysinit.push("mdev");
    }
    // `hwdrivers` must come AFTER the device manager so coldplug kmod load sees
    // the /sys hierarchy populated. OpenRC depend() handles that ordering itself,
    // but keep it last in the list for readability.
    baseline_sysinit.push("hwdrivers");

    // `localmount` mounts everything in /etc/fstab that isn't virtual or the root fs.
    // `urandom` restores the persistent entropy seed before any network/crypto
    // service starts — firstboot.sh regenerates SSH host keys in the default
    // runlevel, and if the CRNG still hasn't been seeded by that point (RK3588's
    // HW RNG is enabled in the kernel but no userspace rngd runs by default) the
    // generated keys can be predictable. `urandom` service runs very early in boot
    // and feeds /var/lib/random-seed on shutdown, so subsequent boots inherit good
    // entropy state. Alpine-baselayout ships a symlink for it in some versions but
    // not all — adding explicitly protects against a layout change.
    const BASELINE_BOOT: &[&str] = &[
        "hostname", "modules", "sysctl", "hwclock", "swclock",
        "bootmisc", "syslog", "localmount", "urandom",
        // `loopback` brings the lo interface up. The kernel auto-creates the
        // /sys/class/net/lo device but leaves it administratively DOWN until
        // userspace runs `ip link set lo up`. Without this service:
        //   - sshd's ListenAddress 0.0.0.0 + :: still bind, but anything that
        //     dials 127.0.0.1 internally (dbus over unix-socket-on-loopback,
        //     chrony peer 127.0.0.1, podman API socket on 127.0.0.1) fails
        //     with EHOSTUNREACH.
        //   - `getent hosts localhost` returns no IPv4 hit because the
        //     address isn't reachable; nss-files still maps the name but the
        //     follow-up connect() bails.
        //   - openrc's own service-status pings over loopback for some
        //     daemons return false, marking services as "stopped" even when
        //     the binary is running.
        // alpine-baselayout used to ship this in the `boot` runlevel by
        // default; recent versions expect openrc-init to add it but we run
        // busybox-init via /etc/inittab. Add explicitly.
        "loopback",
        // `cgroups` mounts the cgroup v2 hierarchy at /sys/fs/cgroup. Required
        // for podman rootless (subuid/subgid plumbing relies on it), for
        // openrc cgroup-cleanup-on-stop, and for any service that uses
        // `rc_cgroup_cleanup=YES` in conf.d. Missing → podman containers
        // can't be created; symptom is "Error: cgroup v2 not enabled".
        "cgroups",
        // `klogd` reads kernel printk via /proc/kmsg and pipes it to syslog.
        // Without it, `dmesg --follow` works but persistent kernel-log
        // capture (oops, watchdog-timeout, hardware error) doesn't land in
        // /var/log/messages — the only operator-visible record of a kernel
        // panic before reboot is the serial console scrollback (lost the
        // moment it scrolls past). syslog (busybox or rsyslog) is already in
        // BASELINE_BOOT; klogd is its kernel-side feeder.
        "klogd",
        // `machine-id` generates /etc/machine-id on first boot if missing
        // (firstboot.sh wipes it during image build for uniqueness). dbus,
        // systemd-resolved-style nss helpers, and several init scripts read
        // this file and either log a noisy warning or refuse to start when
        // it's empty. Add to boot so it runs before any service that needs
        // it (chronyd, dbus, sshd).
        "machine-id",
        // NetworkManager is the default network manager on this image (see
        // BASELINE_DEFAULT below). The legacy `networking` (ifupdown-ng) init
        // script is intentionally NOT enabled in any runlevel — running both
        // managers on the same iface produces flapping carrier and
        // unpredictable IP/DNS state. /etc/network/interfaces still exists
        // (generate_interfaces() writes it) but only as a reference; NM
        // ignores it by default. To revert to ifupdown-ng on a deployed
        // image: `doas rc-update add networking boot && doas rc-update del
        // networkmanager default && doas reboot`.
    ];
    // `crond` runs scheduled jobs from /etc/crontabs/* and /etc/periodic/*.
    // logrotate, mlocate-update, certbot renewals — all rely on it. Default
    // alpine adds it in `default`; without it `apk add logrotate` looks
    // like it succeeded but log rotation never runs and /var/log/messages
    // grows until the rootfs partition fills.
    //
    // `dbus` is required by polkit, NetworkManager, podman+systemd-bridge
    // semantics, and a number of GUI-adjacent packages. Even on a server
    // image it costs ~2 MB and avoids "Failed to connect to system bus"
    // errors from any operator-installed userland tool. Only enabled when
    // the package is in the install set (BASELINE includes it).
    // NetworkManager is in `default`, NOT `boot`. NM hard-depends on dbus
    // (in this same runlevel) and on udev (sysinit) being fully settled —
    // putting it in `boot` would race against udev-trigger and the iface
    // it tries to manage might not exist yet. `default` runs after `boot`
    // completes, so udev coldplug is done and dbus is up.
    //
    // sshd's `need net` is satisfied by NM the moment it brings up the
    // first managed iface (default config: every wired NIC gets DHCP
    // auto-connect on first carrier). On a board with no Ethernet plugged
    // in, sshd waits up to its dep-timeout (~30s) then starts anyway —
    // matches ifupdown-ng's behavior.
    const BASELINE_DEFAULT: &[&str] = &["sshd", "crond", "dbus", "networkmanager"];
    for svc in &baseline_sysinit {
        run_in_chroot(rootfs, &format!("rc-update add '{}' sysinit", svc)).ok();
    }
    for svc in BASELINE_BOOT {
        run_in_chroot(rootfs, &format!("rc-update add '{}' boot", svc)).ok();
    }
    for svc in BASELINE_DEFAULT {
        run_in_chroot(rootfs, &format!("rc-update add '{}' default", svc)).ok();
    }

    // Hardened sshd_config baseline. Alpine's openssh package installs a config
    // with `PermitRootLogin prohibit-password` (OK), `PasswordAuthentication yes`
    // (FOOTGUN — root locked, but admin user with weak/leaked password is open
    // to brute force), `ClientAliveInterval 0` (sessions hang forever after a
    // network glitch), and `Subsystem sftp /usr/lib/ssh/sftp-server` (fine).
    //
    // Replace with a config that:
    //   - PermitRootLogin no — even prohibit-password leaks the fact that root
    //     exists; explicit `no` rejects all auth methods for root, makes the
    //     attacker's enumeration noisier.
    //   - PasswordAuthentication conditional: if the operator configured at
    //     least one ssh_key for the admin user, disable passwords entirely;
    //     keys-only is the standard hardening. Otherwise leave passwords on so
    //     the user can still log in.
    //   - ClientAliveInterval 60 + ClientAliveCountMax 3 — kill stuck sessions
    //     after 3 minutes of silence (NAT idle timeout, dead Wi-Fi link, etc.).
    //   - X11Forwarding no, AllowTcpForwarding no, PermitTunnel no — server
    //     image, no GUI use, attack-surface reduction.
    //   - LoginGraceTime 30 — default 120 s lets a slow auth pipeline absorb a
    //     credential-spray; 30 s is enough for a real human + key.
    //   - MaxAuthTries 3 — default 6, three attempts is enough.
    //
    // We re-write the file AFTER `apk add openssh` so the package's stock file
    // exists first, then we overwrite. Re-applied here in case any later apk
    // operation in this run touches the file (none today, defensive).
    let admin_has_key = config
        .effective_user()
        .map(|u| !u.ssh_keys.is_empty())
        .unwrap_or(false);
    let pwd_auth = if admin_has_key { "no" } else { "yes" };
    let sshd_cfg = format!(
        "# alpine2sbc hardened sshd baseline. Edit at your own risk.\n\
         Port 22\n\
         AddressFamily any\n\
         ListenAddress 0.0.0.0\n\
         ListenAddress ::\n\
         \n\
         PermitRootLogin no\n\
         MaxAuthTries 3\n\
         LoginGraceTime 30\n\
         PasswordAuthentication {pwd}\n\
         PermitEmptyPasswords no\n\
         ChallengeResponseAuthentication no\n\
         KbdInteractiveAuthentication no\n\
         UsePAM yes\n\
         \n\
         PubkeyAuthentication yes\n\
         AuthorizedKeysFile .ssh/authorized_keys\n\
         \n\
         AllowTcpForwarding no\n\
         X11Forwarding no\n\
         PermitTunnel no\n\
         GatewayPorts no\n\
         \n\
         ClientAliveInterval 60\n\
         ClientAliveCountMax 3\n\
         \n\
         PrintMotd no\n\
         AcceptEnv LANG LC_*\n\
         Subsystem sftp /usr/lib/ssh/sftp-server\n",
        pwd = pwd_auth,
    );
    write_file(rootfs, "etc/ssh/sshd_config", &sshd_cfg)?;

    // Auto-enable NTP if the operator installed a time-sync daemon. Without
    // a running NTP client the board's clock drifts freely from the last RTC
    // read — SBC RTCs (HYM8563 on this board) are cheap ±30 s/month parts,
    // so after a week offline the clock can skew by several minutes. Two
    // concrete boot-time failures then cascade:
    //   1. apk HTTPS certificate verification fails with "not yet valid" or
    //      "expired" when the system clock lies outside the cert's validity
    //      window. `apk update` errors out, any postboot provisioning that
    //      tries to fetch packages breaks.
    //   2. e2fsck flags the rootfs "last mount time is in the future" on
    //      boots where the RTC reset to epoch 0 (1970). Depending on
    //      errors=remount-ro semantics, mount proceeds but every subsequent
    //      fsck nags; on a panic-reboot loop this can cascade into a
    //      maintenance-shell drop on a headless board.
    // Pick the first installed time daemon from a shortlist, in the Alpine
    // ecosystem order of preference: chrony (most common, handles RTC
    // sync via rtcsync cleanly) → ntpd (busybox's simpleton implementation,
    // shipped by openntpd) → openntpd. `rc-update add X default` is
    // idempotent and no-ops silently if the init script is missing, so it's
    // safe to try several without guarding on package presence — the only
    // side-effect of a miss is an extra noop rc-update invocation.
    let mut time_svc_enabled: Option<&str> = None;
    for time_svc in &["chronyd", "ntpd", "openntpd"] {
        if all.iter().any(|p| p == "chrony" && *time_svc == "chronyd")
            || all.iter().any(|p| p == "busybox-openntpd" && *time_svc == "ntpd")
            || all.iter().any(|p| p == "openntpd" && *time_svc == "openntpd")
        {
            run_in_chroot(rootfs, &format!("rc-update add '{}' default", time_svc)).ok();
            time_svc_enabled = Some(*time_svc);
            break;
        }
    }

    // Write chrony.conf when chrony is the chosen daemon and the operator
    // hasn't opted out via [ntp] manage_config = false. Other daemons
    // (busybox-openntpd, openntpd) are left with their stock configuration —
    // their config syntax differs and the [ntp] settings here don't translate.
    // The single chrony case covers >95 % of Alpine deployments and is the
    // only path that supports server mode out of the box.
    if time_svc_enabled == Some("chronyd") && config.ntp.manage_config {
        crate::ntp::validate(&config.ntp).context("[ntp] configuration invalid")?;
        let chrony_conf = crate::ntp::generate_chrony_conf(&config.ntp);
        write_file(rootfs, "etc/chrony/chrony.conf", &chrony_conf)?;
    }

    // User-configured services
    let svcs = config.services.as_ref().map(|s| s.enable.as_slice()).unwrap_or(&[]);
    for svc in svcs {
        run_in_chroot(rootfs, &format!("rc-update add '{}' default", svc)).ok();
    }

    // First-boot service: resize rootfs, regenerate SSH host keys + machine-id.
    // Image partitions are fixed-size; without this the rootfs stays at build size
    // when flashed to a larger medium and eventually fills up.
    install_firstboot(rootfs)?;
    install_debug_script(rootfs)?;

    // Boot log persistence: every boot, snapshot dmesg into /boot/log/ and drain
    // any pstore panic dumps left over from the previous boot. Board-agnostic;
    // the only requirement is /boot being a normal mountpoint, which all images
    // built by this tool guarantee.
    crate::bootlog::install(rootfs)?;

    // mkinitfs features — Alpine default is "ata base ide scsi usb virtio ext4" which
    // omits mmc/nvme/rockchip drivers. On SBC rootfs on SD/eMMC/NVMe the kernel then
    // never finds the root device and rootwait hangs forever. Force a features= line
    // that covers all common SBC storage paths before generating the initramfs.
    let mkinitfs_conf_dir = rootfs.join("etc/mkinitfs");
    std::fs::create_dir_all(&mkinitfs_conf_dir)?;
    let features_d = mkinitfs_conf_dir.join("features.d");
    std::fs::create_dir_all(&features_d)?;
    // `rockchip-pcie` feature — pulls the Rockchip PCIe controller + PHY modules so
    // an NVMe-rooted image still works after we switched these drivers to =m in
    // rk3588-server.config (the =y form spammed `PCIe Link Fail, LTSSM is 0x0` on
    // every SD-only boot whose M.2 slot was empty). Globs cover both the .ko and
    // any compressed `.ko.gz` / `.ko.zst` mkinitfs may encounter on different
    // Alpine releases.
    std::fs::write(
        features_d.join("rockchip-pcie.modules"),
        "kernel/drivers/pci/controller/dwc/pcie-dw-rockchip.ko*\n\
         kernel/drivers/pci/controller/pcie-rockchip-host.ko*\n\
         kernel/drivers/pci/controller/pcie-rockchip.ko*\n\
         kernel/drivers/phy/rockchip/phy-rockchip-pcie.ko*\n\
         kernel/drivers/phy/rockchip/phy-rockchip-snps-pcie3.ko*\n\
         kernel/drivers/phy/rockchip/phy-rockchip-naneng-combphy.ko*\n",
    )
    .context("write /etc/mkinitfs/features.d/rockchip-pcie.modules")?;
    // `ata` covers PCIe SATA bridges (some RK3588 boards expose SATA via PCIe) and the
    // JMicron-based USB-to-SATA adapters used when booting from an external disk.
    // `virtio` lets the same image boot in QEMU for smoke-testing without a rebuild.
    // `rockchip-pcie` (defined just above) is what makes NVMe boot work now that the
    // PCIe host drivers are =m instead of =y.
    std::fs::write(
        mkinitfs_conf_dir.join("mkinitfs.conf"),
        "features=\"base ata mmc nvme usb scsi virtio ext4 squashfs keymap kms rockchip-pcie\"\n",
    )
    .context("write /etc/mkinitfs/mkinitfs.conf")?;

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

    // Wipe any build-time machine-id that got committed during package install.
    // alpine-baselayout / dbus / systemd-compat shims can each race to create
    // /etc/machine-id or /var/lib/dbus/machine-id during `apk add`; if *any* of
    // them writes one, that UUID is baked into the flashed image and every SD
    // card cloned from the release has the same machine-id. Several services key
    // off it: systemd journald (when compat is installed), avahi, dbus session
    // cookies, NetworkManager DHCP client-id → all hosts end up claiming the same
    // DHCP lease on a LAN, and avahi name-collision storms. firstboot.sh does
    // regenerate the file, but `dbus-uuidgen --ensure=` is a no-op when the file
    // already exists and contains 32 hex chars — the stale id survives firstboot.
    // Truncating to empty (not deleting) is critical: dbus-uuidgen treats
    // missing+empty differently from absent; empty is what it expects and fills.
    let mid = rootfs.join("etc/machine-id");
    if mid.exists() {
        std::fs::write(&mid, b"")
            .with_context(|| format!("wipe {}", mid.display()))?;
    }
    let dbus_mid = rootfs.join("var/lib/dbus/machine-id");
    if dbus_mid.exists() || dbus_mid.is_symlink() {
        std::fs::remove_file(&dbus_mid).ok();
    }
    // Also wipe random-seed — if it shipped pre-populated every device would
    // boot with the same initial entropy pool, weakening ssh-keygen -A in
    // firstboot on boards whose HW RNG (rockchip TRNG) hasn't seeded the CRNG
    // before the urandom service consumes the saved seed.
    let seed = rootfs.join("var/lib/misc/random-seed");
    if seed.exists() {
        std::fs::remove_file(&seed).ok();
    }

    // Runtime health check — runs IN the chroot via run_in_chroot, which needs
    // /usr/bin/qemu-aarch64-static. The qemu binary is removed below; do the
    // health check first.
    //
    // The script runs `sshd -t`, `nft -c`, `getent`, kernel-module probes,
    // `podman info` as the admin user. Output is captured via a file-drop
    // (run_in_chroot doesn't return stdout) into /tmp/healthcheck.out, then
    // parsed on the host side.
    run_healthcheck(rootfs, config, kernel)?;

    // Remove qemu-aarch64-static from final rootfs
    let qemu_path = rootfs.join("usr/bin/qemu-aarch64-static");
    if qemu_path.exists() {
        std::fs::remove_file(&qemu_path).ok();
    }

    Ok(())
}

/// Run the runtime healthcheck inside the chroot. See the call site for the
/// "why qemu-aarch64-static must still be installed" rationale.
fn run_healthcheck(
    rootfs: &Path,
    config: &Config,
    kernel: &KernelArtifacts,
) -> Result<()> {
    let users_for_check: Vec<String> = config
        .effective_user()
        .map(|u| vec![u.name.clone()])
        .unwrap_or_default();
    let users_with_keys: Vec<String> = config
        .effective_user()
        .filter(|u| !u.ssh_keys.is_empty())
        .map(|u| vec![u.name.clone()])
        .unwrap_or_default();
    let podman_primary = config.effective_user()
        .filter(|_| {
            config.packages.all_packages().iter().any(|p|
                p == "podman" || p == "fuse-overlayfs" || p == "slirp4netns" || p == "crun"
            )
        })
        .map(|u| u.name.clone());
    let hc_input = crate::healthcheck::HealthCheckInput {
        check_ssh: true,
        check_doas: config.sudo.use_doas,
        check_nftables: config.packages.all_packages().iter().any(|p| p == "nftables"),
        expected_services: &[],
        users: &users_for_check,
        users_with_ssh_keys: &users_with_keys,
        kernel_version: Some(kernel.version.clone()),
        podman_primary_user: podman_primary,
    };
    let hc_script = crate::healthcheck::build_health_check_script(&hc_input);
    let hc_script_host = rootfs.join("tmp/healthcheck.sh");
    std::fs::create_dir_all(rootfs.join("tmp"))?;
    std::fs::write(&hc_script_host, hc_script)
        .with_context(|| format!("write {}", hc_script_host.display()))?;
    let hc_out_host = rootfs.join("tmp/healthcheck.out");
    crate::chroot::run_in_chroot(
        rootfs,
        "sh /tmp/healthcheck.sh > /tmp/healthcheck.out 2>&1 || true",
    )
    .context("healthcheck script execution failed")?;
    let output = std::fs::read_to_string(&hc_out_host).unwrap_or_default();
    let report = crate::healthcheck::parse_health_output(&output);
    for w in &report.warnings {
        log::warn!("[healthcheck] {}", w);
    }
    if report.has_errors() {
        anyhow::bail!(
            "Rootfs healthcheck failed with {} error(s):\n{}",
            report.errors.len(),
            report.errors.iter().map(|e| format!("  - {}", e)).collect::<Vec<_>>().join("\n")
        );
    }
    let _ = std::fs::remove_file(&hc_script_host);
    let _ = std::fs::remove_file(&hc_out_host);
    Ok(())
}

// ── First-boot wiring ─────────────────────────────────────────────────────────

fn install_firstboot(rootfs: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let cfg = crate::firstboot::FirstbootConfig::default();
    if !cfg.enabled {
        return Ok(());
    }

    let service_path = rootfs.join("etc/init.d/firstboot");
    if let Some(p) = service_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&service_path, crate::firstboot::generate_openrc_service())
        .with_context(|| format!("write {}", service_path.display()))?;
    std::fs::set_permissions(&service_path, std::fs::Permissions::from_mode(0o755))?;

    let script_path = rootfs.join("usr/local/sbin/firstboot.sh");
    if let Some(p) = script_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&script_path, crate::firstboot::generate_firstboot_script(&cfg))
        .with_context(|| format!("write {}", script_path.display()))?;
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))?;

    // Enable in default runlevel via symlink — rc-update needs OpenRC at runtime,
    // but symlinks match what rc-update would create and work pre-boot.
    //
    // Use symlink_metadata, NOT exists(), to detect a stale link: Path::exists()
    // dereferences symlinks and returns false when the target (`/etc/init.d/firstboot`)
    // doesn't exist on the *host* filesystem — which is always true at build time
    // since the path only resolves on the booted target. A leftover broken symlink
    // would then sneak past `!link.exists()`, the subsequent `symlink()` would fail
    // with EEXIST, and firstboot would never run. Remove first, recreate, and the
    // service is guaranteed to land in the default runlevel regardless of prior state.
    let runlevel_dir = rootfs.join("etc/runlevels/default");
    std::fs::create_dir_all(&runlevel_dir)?;
    let link = runlevel_dir.join("firstboot");
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link)
            .with_context(|| format!("remove stale symlink {}", link.display()))?;
    }
    std::os::unix::fs::symlink("/etc/init.d/firstboot", &link)
        .with_context(|| format!("symlink {}", link.display()))?;
    Ok(())
}

/// Install /usr/local/sbin/debug.sh — comprehensive diagnostic dumper.
///
/// Reads templates/debug.sh.in verbatim (no Mustache substitution: the script
/// is shell, not a template) and writes it into the rootfs at 0755. The
/// script self-elevates via doas/sudo if not run as root. Output lands at
/// /info_debug.txt — one place an operator (or remote helper) can grab to
/// see kernel cmdline, dmesg, mount state, network state, OpenRC state, DT
/// status, deferred probes, module state, firstboot trace, and apk listing
/// in a single file. ~200-500 KiB.
fn install_debug_script(rootfs: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let body = std::fs::read_to_string("templates/debug.sh.in")
        .context("read templates/debug.sh.in")?;
    let dst = rootfs.join("usr/local/sbin/debug.sh");
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&dst, body).with_context(|| format!("write {}", dst.display()))?;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod 0755 {}", dst.display()))?;
    Ok(())
}

// ── System-daemon user backstop (host-side) ──────────────────────────────────
//
// Ensures the small set of daemon users that Alpine's apk post-install hooks
// are *supposed* to create but sometimes don't (qemu-aarch64 user-emulation
// edge cases, output redirected to /dev/null hides errors). Each entry is
// gated on the package that owns the daemon. Writes /etc/group, /etc/passwd,
// /etc/shadow directly — same pattern as create_user_direct, no chroot
// involved so qemu-emulation flakiness can't bite.
//
// UID/GID picks aim to match Alpine's de-facto values where they exist
// (messagebus 81 is hardcoded in the dbus APKBUILD); otherwise pick a free
// slot in the 100-199 range that the minirootfs leaves open. Idempotent —
// each row is appended only if the name is absent.
struct DaemonUser {
    pkg: &'static str,        // package whose post-install owns this user
    name: &'static str,
    id: u32,                  // uid == gid; both unset → we set both
    home: &'static str,
    shell: &'static str,
}

const DAEMON_USERS: &[DaemonUser] = &[
    // dbus messagebus — owns /run/dbus, the system bus socket dir.
    DaemonUser { pkg: "dbus", name: "messagebus", id: 81,
                 home: "/run/dbus", shell: "/sbin/nologin" },
    // chrony / chronyd — drops privs from root after binding UDP/123.
    DaemonUser { pkg: "chrony", name: "chrony", id: 102,
                 home: "/var/lib/chrony", shell: "/sbin/nologin" },
    // busybox klogd — reads /proc/kmsg, drops to klogd:klogd via OpenRC
    // command_user. busybox-openrc ships the init script but the post-install
    // hook for adding the user is unreliable under qemu emulation.
    DaemonUser { pkg: "busybox-openrc", name: "klogd", id: 103,
                 home: "/var/log", shell: "/sbin/nologin" },
];

fn ensure_system_users(rootfs: &Path, installed: &[String]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let group_path = rootfs.join("etc/group");
    let passwd_path = rootfs.join("etc/passwd");
    let shadow_path = rootfs.join("etc/shadow");

    let mut group = std::fs::read_to_string(&group_path).context("read etc/group")?;
    let mut passwd = std::fs::read_to_string(&passwd_path).context("read etc/passwd")?;
    let mut shadow = std::fs::read_to_string(&shadow_path).context("read etc/shadow")?;

    let group_has = |g: &str, name: &str| {
        g.lines().any(|l| l.split(':').next().unwrap_or("") == name)
    };
    let passwd_has = group_has;
    let shadow_has = group_has;

    let ensure_nl = |s: &mut String| {
        if !s.is_empty() && !s.ends_with('\n') { s.push('\n'); }
    };

    let mut changed_group = false;
    let mut changed_passwd = false;
    let mut changed_shadow = false;

    for du in DAEMON_USERS {
        if !installed.iter().any(|p| p == du.pkg) {
            continue;
        }
        if !group_has(&group, du.name) {
            ensure_nl(&mut group);
            group.push_str(&format!("{}:x:{}:\n", du.name, du.id));
            changed_group = true;
            log::info!("ensure_system_users: appended group '{}' (gid {})", du.name, du.id);
        }
        if !passwd_has(&passwd, du.name) {
            ensure_nl(&mut passwd);
            passwd.push_str(&format!(
                "{}:x:{}:{}:{}:{}:{}\n",
                du.name, du.id, du.id, du.name, du.home, du.shell
            ));
            changed_passwd = true;
            log::info!("ensure_system_users: appended passwd '{}' (uid {})", du.name, du.id);
        }
        if !shadow_has(&shadow, du.name) {
            ensure_nl(&mut shadow);
            // `!` = locked password; daemon never logs in interactively.
            shadow.push_str(&format!("{}:!::0:::::\n", du.name));
            changed_shadow = true;
        }
    }

    if changed_group {
        std::fs::write(&group_path, &group).context("write etc/group")?;
    }
    if changed_passwd {
        std::fs::write(&passwd_path, &passwd).context("write etc/passwd")?;
    }
    if changed_shadow {
        std::fs::write(&shadow_path, &shadow).context("write etc/shadow")?;
        std::fs::set_permissions(&shadow_path, std::fs::Permissions::from_mode(0o640))
            .context("chmod etc/shadow 0640")?;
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
    // Reset mode on /etc/shadow after the host append. Host umask leaves 0644 which
    // leaks password hashes to every UID — and Alpine's login/sshd don't require
    // 0640 for the password check to succeed, so the leak goes unnoticed until a
    // security audit or a PAM/crypt path that *does* refuse 0644. Alpine-baselayout
    // ships /etc/shadow as 0640 root:shadow; we don't touch ownership here (we can't
    // chown without root on host), but we can at least tighten mode.
    std::fs::set_permissions(
        rootfs.join("etc/shadow"),
        std::fs::Permissions::from_mode(0o640),
    )
    .context("chmod /etc/shadow 0640")?;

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
///
/// If a requested group doesn't exist yet (common for Debian-style names like
/// `netdev` which Alpine doesn't ship in its baseline), we used to silently drop
/// the membership — the admin then asked "why can't I use X" and discovered
/// their `groups` array in config.toml had been partly ignored. We now log a
/// warning and auto-create the missing group with the next free GID in the
/// 900-999 system range (Alpine convention: <100 core, 100-999 system, 1000+
/// users). Known core groups (wheel/audio/video/plugdev/dialout/etc.) should
/// already exist because their parent packages (eudev postinstall + baselayout)
/// ran during `apk add` — a missing one here indicates a package set change.
fn add_user_to_groups(rootfs: &Path, username: &str, groups: &[String]) -> Result<()> {
    let group_path = rootfs.join("etc/group");
    let content = std::fs::read_to_string(&group_path).context("read etc/group")?;

    let existing_gids: std::collections::HashSet<u32> = content
        .lines()
        .filter_map(|l| l.split(':').nth(2).and_then(|s| s.parse::<u32>().ok()))
        .collect();
    let existing_names: std::collections::HashSet<&str> = content
        .lines()
        .map(|l| l.split(':').next().unwrap_or(""))
        .collect();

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
    let mut new_content = if new_content.ends_with('\n') { new_content } else { new_content + "\n" };

    let mut next_gid: u32 = 900;
    for g in groups {
        if existing_names.contains(g.as_str()) {
            continue;
        }
        while existing_gids.contains(&next_gid) && next_gid < 1000 {
            next_gid += 1;
        }
        if next_gid >= 1000 {
            log::warn!(
                "group '{}' missing from /etc/group and no free GID in 900-999 range — skipping",
                g
            );
            continue;
        }
        log::warn!(
            "group '{}' missing from /etc/group; creating with GID {} and adding '{}'",
            g, next_gid, username
        );
        new_content.push_str(&format!("{}:x:{}:{}\n", g, next_gid, username));
        next_gid += 1;
    }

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
