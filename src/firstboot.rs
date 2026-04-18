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
    before sshd
    after networking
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
    let mut script = String::from(
        "#!/bin/sh\nset -e\n\nLOG=/var/log/firstboot.log\nexec >> $LOG 2>&1\n\
         echo \"=== firstboot run started at $(date -Iseconds) ===\"\n\n"
    );

    if config.expand_rootfs {
        script.push_str(
            "echo 'Expanding rootfs...'\n\
             ROOT_DEV=$(findmnt -n -o SOURCE /)\n\
             ROOT_DISK=$(lsblk -no PKNAME \"$ROOT_DEV\")\n\
             ROOT_PART=$(lsblk -no NAME \"$ROOT_DEV\" | head -1)\n\
             sfdisk -d /dev/$ROOT_DISK | \\\n\
                 sed \"/^\\/dev\\/${ROOT_PART}/s/size=[^,]*,//\" | \\\n\
                 sfdisk /dev/$ROOT_DISK --force\n\
             resize2fs \"$ROOT_DEV\"\n\n"
        );
    }

    if config.regenerate_ssh_host_keys {
        script.push_str(
            "echo 'Regenerating SSH host keys...'\n\
             rm -f /etc/ssh/ssh_host_*\n\
             ssh-keygen -A\n\n"
        );
    }

    if config.regenerate_machine_id {
        script.push_str(
            "echo 'Regenerating machine-id...'\n\
             rm -f /etc/machine-id /var/lib/dbus/machine-id\n\
             dbus-uuidgen --ensure=/etc/machine-id\n\
             ln -sf /etc/machine-id /var/lib/dbus/machine-id\n\n"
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

    script.push_str("echo \"=== firstboot completed at $(date -Iseconds) ===\"\n");
    script
}

/// Actions list for inclusion in build documentation.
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
