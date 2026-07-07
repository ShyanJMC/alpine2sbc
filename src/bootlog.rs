// SPDX-License-Identifier: AGPL-3.0-or-later

// Persist dmesg + pstore panic dumps to /boot/log/ on every boot. Board-agnostic:
// relies only on the FAT /boot partition (always mounted by localmount) and OpenRC.
// On boards whose kernel + DT have a working pstore backend (ramoops region), this
// also drains /sys/fs/pstore/* into /boot/log/panic/ so a previous-boot kernel
// panic survives the reboot and can be retrieved by mounting the SD on any PC —
// no serial console required. On boards without a pstore backend the service still
// snapshots each successful boot's dmesg, which is enough to debug post-init
// regressions even when UART output was missed live.

use std::path::Path;
use anyhow::{Context, Result};

pub fn generate_openrc_service() -> &'static str {
    r#"#!/sbin/openrc-run
description="Persist dmesg + pstore panic dumps to /boot/log"

depend() {
    # Need the rootfs and /boot mounted (localmount handles both via fstab).
    # Run AFTER firstboot so a freshly-resized rootfs is in steady state, and
    # BEFORE sshd so /boot/log is populated before the box becomes reachable.
    need localmount
    after firstboot
    before sshd
}

start() {
    ebegin "Saving boot log to /boot/log"

    BOOT_LOG_DIR="/boot/log"
    PANIC_DIR="$BOOT_LOG_DIR/panic"
    MAX_BOOTS=5

    # /boot must be mounted; if localmount lost it for any reason there is no
    # point continuing — bail loudly so the operator sees the failure.
    if ! mountpoint -q /boot 2>/dev/null; then
        # Best-effort manual mount via fstab entry before giving up.
        mount /boot 2>/dev/null
    fi
    if ! mountpoint -q /boot 2>/dev/null; then
        eend 1 "/boot not mounted, cannot persist boot log"
        return 1
    fi

    mkdir -p "$BOOT_LOG_DIR" "$PANIC_DIR" 2>/dev/null

    # Mount pstore tmpfs if the kernel has a backend registered. Empty on
    # boards without ramoops/efi/blk backend — the rest of the script still
    # works since dmesg snapshot is the primary deliverable.
    if [ -d /sys/fs/pstore ] && ! mountpoint -q /sys/fs/pstore 2>/dev/null; then
        mount -t pstore none /sys/fs/pstore 2>/dev/null || true
    fi

    # Drain any persisted dumps from the previous boot (panic, oops, console
    # ring, pmsg). Filenames look like `dmesg-ramoops-0`, `console-ramoops-0`,
    # `pmsg-ramoops-0`. Copy to /boot/log/panic/ with a timestamp prefix so
    # multiple panics survive across boots, then remove from pstore so the
    # kernel reuses the slot for the next event.
    if mountpoint -q /sys/fs/pstore 2>/dev/null; then
        ts=$(date +%Y%m%d-%H%M%S 2>/dev/null || echo unknown)
        for f in /sys/fs/pstore/dmesg-* /sys/fs/pstore/console-* /sys/fs/pstore/pmsg-* /sys/fs/pstore/efi-*; do
            [ -e "$f" ] || continue
            base=$(basename "$f")
            cp "$f" "$PANIC_DIR/${ts}_${base}" 2>/dev/null && rm -f "$f" 2>/dev/null
        done
    fi

    # Rotate snapshot history: boot-current.log -> boot-1.log, boot-1 -> boot-2,
    # ... up to boot-$MAX_BOOTS. Oldest is dropped. FAT is happy with ASCII
    # filenames and these stay 8.3 compatible.
    if [ -f "$BOOT_LOG_DIR/boot-current.log" ]; then
        i=$MAX_BOOTS
        while [ "$i" -gt 1 ]; do
            prev=$((i - 1))
            if [ -f "$BOOT_LOG_DIR/boot-$prev.log" ]; then
                mv -f "$BOOT_LOG_DIR/boot-$prev.log" "$BOOT_LOG_DIR/boot-$i.log" 2>/dev/null
            fi
            i=$prev
        done
        mv -f "$BOOT_LOG_DIR/boot-current.log" "$BOOT_LOG_DIR/boot-1.log" 2>/dev/null
    fi

    # Snapshot current ring buffer with timestamps. `dmesg -T` decodes the
    # monotonic clock to wall-clock time, which only works once the system
    # clock has been set — fall back to plain dmesg if -T is rejected.
    (dmesg -T 2>/dev/null || dmesg) > "$BOOT_LOG_DIR/boot-current.log" 2>/dev/null
    sync
    eend 0
}

stop() {
    # Capture clean reboots / shutdowns so the operator can distinguish a
    # planned reboot from a panic-induced one when triaging issues post-hoc.
    if mountpoint -q /boot 2>/dev/null && [ -d /boot/log ]; then
        (dmesg -T 2>/dev/null || dmesg) > /boot/log/boot-last-clean.log 2>/dev/null || true
        sync
    fi
}
"#
}

pub fn install(rootfs: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let service_path = rootfs.join("etc/init.d/save-bootlog");
    if let Some(p) = service_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&service_path, generate_openrc_service())
        .with_context(|| format!("write {}", service_path.display()))?;
    std::fs::set_permissions(&service_path, std::fs::Permissions::from_mode(0o755))?;

    // Enable in default runlevel. Same symlink_metadata pattern as
    // install_firstboot in rootfs.rs: Path::exists() dereferences and would
    // miss a stale broken link pointing at a target that only resolves on
    // the booted target, not at build time.
    let runlevel_dir = rootfs.join("etc/runlevels/default");
    std::fs::create_dir_all(&runlevel_dir)?;
    let link = runlevel_dir.join("save-bootlog");
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link)
            .with_context(|| format!("remove stale symlink {}", link.display()))?;
    }
    std::os::unix::fs::symlink("/etc/init.d/save-bootlog", &link)
        .with_context(|| format!("symlink {}", link.display()))?;
    Ok(())
}
