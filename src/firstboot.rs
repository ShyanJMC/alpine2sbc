// SPDX-License-Identifier: AGPL-3.0-or-later

// ── Firstboot config ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize)]
pub struct FirstbootConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub expand_rootfs: bool,
    #[serde(default = "default_true")]
    pub regenerate_ssh_host_keys: bool,
    #[serde(default = "default_true")]
    pub regenerate_machine_id: bool,
    #[serde(default)]
    pub hostname_from_mac: bool,
    #[serde(default)]
    pub run_hooks: Vec<String>,
}

impl Default for FirstbootConfig {
    fn default() -> Self {
        FirstbootConfig {
            enabled: true,
            expand_rootfs: true,
            regenerate_ssh_host_keys: true,
            regenerate_machine_id: true,
            hostname_from_mac: false,
            run_hooks: vec![],
        }
    }
}

fn default_true() -> bool { true }

// ── OpenRC service ────────────────────────────────────────────────────────────

pub fn generate_openrc_service() -> &'static str {
    r#"#!/sbin/openrc-run
description="Run first-boot tasks"

depend() {
    # sshd must not start until host keys are regenerated. localmount must already
    # be done so /etc/ssh and /var/lib/sbc-builder are writable on the mounted
    # rootfs (not the tmpfs overlay from earlier runlevels). We do NOT depend on
    # networking: a flaky NIC or DHCP timeout would otherwise postpone rootfs
    # resize + host-key regen to a later boot, which is the exact failure mode we
    # wrote this service to prevent.
    before sshd
    need localmount
}

start() {
    if [ -f /var/lib/sbc-builder/firstboot-done ]; then
        ebegin "firstboot already ran, skipping"
        eend 0
        return 0
    fi

    ebegin "Running first-boot tasks"
    /usr/local/sbin/firstboot.sh
    local rc=$?

    if [ $rc -eq 0 ]; then
        mkdir -p /var/lib/sbc-builder
        touch /var/lib/sbc-builder/firstboot-done
        rc-update del firstboot default
        eend 0 "firstboot completed successfully"
    else
        eend $rc "firstboot failed with exit code $rc"
    fi
}
"#
}

// ── firstboot.sh generator ────────────────────────────────────────────────────

pub fn generate_firstboot_script(config: &FirstbootConfig) -> String {
    // `set -e` was previously unconditional; one missing tool (e.g. dbus-uuidgen,
    // ssh-keygen) would then abort the whole script BEFORE the rootfs-resize step
    // if that step happens to be later in the file. On the next boot the service
    // still sees no `firstboot-done` marker and re-runs from scratch — but the
    // rootfs is already partially-grown from the interrupted sfdisk call, and
    // resize2fs may refuse or do nothing silently. We drop `set -e` and instead
    // guard each task with `command -v <tool>` + || true on the failure-tolerant
    // tasks. Rootfs resize failing IS fatal (it's the whole point of firstboot
    // on a disposable SD), so that block still exits on error with an explicit
    // trap.
    let mut script = String::from(
        "#!/bin/sh\n\
         set -u\n\
         \n\
         # /var/log/firstboot.log lives on the rootfs ext4 — the operator can only\n\
         # read it from the booted system or by mounting the SD's second partition\n\
         # on a Linux box. /boot/firstboot.log mirrors the same content onto the\n\
         # FAT partition, which any OS (Windows / macOS / Linux / BSD) mounts out\n\
         # of the box from a USB-SD reader. When firstboot fails on a headless\n\
         # board with no serial cable attached, pull the SD, mount /boot, read\n\
         # the log — 30-second triage instead of \"why is this image bricked\".\n\
         # We can't use `tee` via process-substitution (`exec > >(tee ...)`) here\n\
         # because the firstboot service runs under busybox sh / dash, neither\n\
         # of which supports `>(...)`. Instead, redirect to a single primary log\n\
         # and snapshot to /boot at every checkpoint with a tiny mirror() helper\n\
         # — robust against partial writes, no extra processes.\n\
         LOG=/var/log/firstboot.log\n\
         BOOT_LOG=/boot/firstboot.log\n\
         exec >> \"$LOG\" 2>&1\n\
         echo \"=== firstboot run started at $(date -Iseconds) ===\"\n\
         \n\
         # Snapshot the run log to /boot. Called at each major step so a crash\n\
         # in the next step still leaves a useful tail on the FAT partition.\n\
         # `cp` rather than rotating writes — /boot is vfat (no append-only\n\
         # semantics); each snapshot fully replaces the prior copy so the file\n\
         # always reflects the current state of $LOG.\n\
         mirror() {\n\
             cp \"$LOG\" \"$BOOT_LOG\" 2>/dev/null || true\n\
             sync 2>/dev/null || true\n\
         }\n\
         mirror\n\
         \n\
         # The redirect above pipes every later echo into both logs, so on a\n\
         # headless serial install the operator sees nothing past the ebegin\n\
         # banner from the OpenRC wrapper when firstboot errors out. Mirror fatal\n\
         # messages to /dev/console explicitly so the cause shows up on the\n\
         # attached UART / HDMI console and the rescue cycle isn't \"pull the SD,\n\
         # mount on a PC, read /var/log/firstboot.log\". /dev/console may be\n\
         # read-only or absent in some edge cases (detached serial during\n\
         # `reboot`), so swallow the redirect error with `|| true`.\n\
         fail() {\n\
             echo \"FATAL: $*\"\n\
             printf 'firstboot FATAL: %s\\n' \"$*\" > /dev/console 2>/dev/null || true\n\
             exit 1\n\
         }\n\
         \n"
    );

    if config.expand_rootfs {
        // Order matters: (1) move the GPT backup header to the real end of the disk
        // with `sgdisk -e` so the partition table is legal on the larger medium —
        // without this, sfdisk refuses to grow the last partition and prints
        // "GPT PMBR size mismatch". (2) Drop the size= field from the rootfs
        // partition line and re-apply the table so the last partition fills the
        // disk. (3) Tell the kernel to re-read the table. (4) resize2fs online.
        // `sgdisk` comes from gptfdisk; guarded with `command -v` so its absence
        // only disables the backup-header move instead of killing the whole run.
        // After `sfdisk --force` re-writes the table the kernel needs to re-read
        // partition geometry before `resize2fs` probes size via BLKGETSIZE64. On
        // slower media (SD/eMMC) the `partprobe` BLKRRPART ioctl returns before
        // udev has finished processing the change uevent, so without an explicit
        // settle the resize can race — BLKPG_RESIZE_PARTITION in the kernel hasn't
        // updated the block device's in-memory size yet and `resize2fs` sees the
        // old size and no-ops silently. The `sync` afterwards forces the metadata
        // flush so a power pull right after firstboot doesn't leave the rootfs
        // grown on disk but still small in the superblock.
        // Each step here is fail-hard via `|| fail …` because leaving the rootfs
        // half-grown is worse than not growing at all — the next boot sees the
        // `firstboot-done` marker was never written and retries from a mid-state
        // partition table where the backup GPT header is already at the end of
        // the disk but the rootfs partition still has its build-time size field.
        // sgdisk -e failing is the one exception: it's idempotent and the rest
        // of the chain can tolerate a relocated-or-not backup header.
        script.push_str(
            "echo 'Expanding rootfs...'\n\
             command -v findmnt >/dev/null 2>&1 || fail 'findmnt missing (util-linux)'\n\
             command -v lsblk >/dev/null 2>&1 || fail 'lsblk missing (util-linux)'\n\
             command -v sfdisk >/dev/null 2>&1 || fail 'sfdisk missing'\n\
             command -v resize2fs >/dev/null 2>&1 || fail 'resize2fs missing (e2fsprogs-extra)'\n\
             ROOT_DEV=$(findmnt -n -o SOURCE /) || fail 'findmnt / failed'\n\
             ROOT_DISK=$(lsblk -no PKNAME \"$ROOT_DEV\") || fail 'lsblk PKNAME failed'\n\
             ROOT_PART=$(lsblk -no NAME \"$ROOT_DEV\" | head -1) || fail 'lsblk NAME failed'\n\
             [ -n \"$ROOT_DISK\" ] || fail \"cannot derive parent disk from $ROOT_DEV\"\n\
             # Flush any in-flight writes from localmount + udev coldplug before\n\
             # touching the partition table. sfdisk rewrites /dev/$ROOT_DISK's\n\
             # table in place, and if dbus / syslog / udev-trigger are still\n\
             # writing to the rootfs partition the RRPART ioctl races against\n\
             # dirty page writeback — the resize can land before the writes,\n\
             # leaving fs metadata inconsistent and e2fsck flagging orphan\n\
             # inodes on the next boot.\n\
             sync\n\
             command -v udevadm >/dev/null 2>&1 && udevadm settle || true\n\
             if command -v sgdisk >/dev/null 2>&1; then\n\
               sgdisk -e /dev/$ROOT_DISK || echo 'WARN: sgdisk -e failed, continuing'\n\
             else\n\
               echo 'WARN: sgdisk not installed, GPT backup header not relocated'\n\
             fi\n\
             sfdisk -d /dev/$ROOT_DISK | \\\n\
                 sed \"/^\\/dev\\/${ROOT_PART}/s/size=[^,]*,//\" | \\\n\
                 sfdisk /dev/$ROOT_DISK --force || fail 'sfdisk rewrite failed'\n\
             partprobe /dev/$ROOT_DISK 2>/dev/null || true\n\
             command -v udevadm >/dev/null 2>&1 && udevadm settle || true\n\
             # Give the kernel another chance to re-read the table. On SD\n\
             # cards the BLKRRPART completion can lag the partprobe return.\n\
             sleep 1\n\
             resize2fs \"$ROOT_DEV\" || fail 'resize2fs failed'\n\
             sync\n\
             mirror\n\n"
        );
    }

    if config.regenerate_ssh_host_keys {
        // Guarded: openssh might have been stripped from the image (operator built
        // a non-SSH appliance). Absence then shouldn't kill firstboot. Note that
        // ssh-keygen -A silently skips key types whose algorithms are disabled in
        // the build — if the binary is present at all, `|| fail` only trips on a
        // real crypto fault (no RNG, disk full), which is worth failing on.
        script.push_str(
            "if command -v ssh-keygen >/dev/null 2>&1; then\n\
               echo 'Regenerating SSH host keys...'\n\
               rm -f /etc/ssh/ssh_host_*\n\
               ssh-keygen -A || fail 'ssh-keygen -A failed'\n\
             else\n\
               echo 'ssh-keygen not installed, skipping host-key regen'\n\
             fi\n\
             mirror\n\n"
        );
    }

    if config.regenerate_machine_id {
        // Fall back to /proc/sys/kernel/random/uuid when dbus-uuidgen is absent.
        // /etc/machine-id just needs 32 hex chars + newline; the kernel's UUID
        // generator gives that in the right format after a lowercase+strip-dashes
        // transform. This keeps systemd-compat consumers (logind, journald)
        // happy on an image that doesn't install dbus.
        script.push_str(
            "echo 'Regenerating machine-id...'\n\
             rm -f /etc/machine-id /var/lib/dbus/machine-id\n\
             if command -v dbus-uuidgen >/dev/null 2>&1; then\n\
               dbus-uuidgen --ensure=/etc/machine-id || fail 'dbus-uuidgen failed'\n\
             elif [ -r /proc/sys/kernel/random/uuid ]; then\n\
               tr -d '-' </proc/sys/kernel/random/uuid >/etc/machine-id || fail 'write /etc/machine-id'\n\
             else\n\
               fail 'no machine-id source (install dbus or ensure /proc/sys/kernel/random/uuid is readable)'\n\
             fi\n\
             mkdir -p /var/lib/dbus\n\
             ln -sf /etc/machine-id /var/lib/dbus/machine-id\n\
             mirror\n\n"
        );
    }

    if config.hostname_from_mac {
        script.push_str(
            "echo 'Setting hostname from MAC address...'\n\
             MAC=$(cat /sys/class/net/eth0/address 2>/dev/null | tr -d ':' | tail -c 7)\n\
             if [ -n \"$MAC\" ]; then\n\
               HOSTNAME=\"sbc-${MAC}\"\n\
               echo \"$HOSTNAME\" > /etc/hostname\n\
               hostname \"$HOSTNAME\"\n\
             fi\n\n"
        );
    }

    for hook in &config.run_hooks {
        script.push_str(&format!(
            "echo 'Running firstboot hook: {}'\n\
             if [ -x '{}' ]; then\n\
               '{}'\n\
             else\n\
               echo 'WARN: hook {} not executable, skipping'\n\
             fi\n\n",
            hook, hook, hook, hook
        ));
    }

    script.push_str(
        "echo \"=== firstboot completed at $(date -Iseconds) ===\"\n\
         mirror\n",
    );
    script
}

/// Actions list for inclusion in build documentation.
#[allow(dead_code)]
pub fn firstboot_actions_list(config: &FirstbootConfig) -> Vec<String> {
    let mut actions = vec![];
    if !config.enabled {
        return actions;
    }
    if config.expand_rootfs {
        actions.push("Expand rootfs partition to fill the disk".to_string());
    }
    if config.regenerate_ssh_host_keys {
        actions.push("Regenerate SSH host keys (unique per device)".to_string());
    }
    if config.regenerate_machine_id {
        actions.push("Generate unique machine-id and dbus UUID".to_string());
    }
    if config.hostname_from_mac {
        actions.push("Set hostname from MAC address (sbc-XXXXXX)".to_string());
    }
    for hook in &config.run_hooks {
        actions.push(format!("Run custom hook: {}", hook));
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_has_expand_rootfs() {
        let cfg = FirstbootConfig::default();
        let s = generate_firstboot_script(&cfg);
        assert!(s.contains("resize2fs"));
    }

    #[test]
    fn script_no_expand_when_disabled() {
        let cfg = FirstbootConfig { expand_rootfs: false, ..Default::default() };
        let s = generate_firstboot_script(&cfg);
        assert!(!s.contains("resize2fs"));
    }

    #[test]
    fn script_regenerates_ssh_keys() {
        let cfg = FirstbootConfig::default();
        let s = generate_firstboot_script(&cfg);
        assert!(s.contains("ssh-keygen -A"));
    }

    #[test]
    fn actions_list_correct() {
        let cfg = FirstbootConfig::default();
        let actions = firstboot_actions_list(&cfg);
        assert!(actions.iter().any(|a| a.contains("SSH host keys")));
        assert!(actions.iter().any(|a| a.contains("rootfs")));
    }

    #[test]
    fn actions_empty_when_disabled() {
        let cfg = FirstbootConfig { enabled: false, ..Default::default() };
        assert!(firstboot_actions_list(&cfg).is_empty());
    }
}
