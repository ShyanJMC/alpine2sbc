// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use log::warn;

// ── Health check report ───────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct HealthReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl HealthReport {
    pub fn error(&mut self, msg: String) { self.errors.push(msg); }
    pub fn warn(&mut self, msg: String) {
        warn!("[health] {}", msg);
        self.warnings.push(msg);
    }
    pub fn has_errors(&self) -> bool { !self.errors.is_empty() }
}

// ── Chroot health checks ──────────────────────────────────────────────────────

/// Build the shell script that runs all health checks inside the chroot.
/// Returns a shell script string to be executed via run_in_chroot.
pub fn build_health_check_script(input: &HealthCheckInput) -> String {
    let mut script = String::from("#!/bin/sh\nset -e\nFAIL=0\n\n");

    // SSH config syntax check
    if input.check_ssh {
        script.push_str("echo '[health] Checking sshd_config...'\n");
        script.push_str("sshd -t -f /etc/ssh/sshd_config || { echo 'FAIL: sshd_config invalid'; FAIL=1; }\n\n");
    }

    // doas config syntax check
    if input.check_doas {
        script.push_str("echo '[health] Checking doas config...'\n");
        script.push_str("if command -v doas >/dev/null 2>&1; then\n");
        script.push_str("  doas -C /etc/doas.d/wheel.conf || { echo 'FAIL: doas config invalid'; FAIL=1; }\n");
        script.push_str("fi\n\n");
    }

    // OpenRC services
    if !input.expected_services.is_empty() {
        script.push_str("echo '[health] Checking OpenRC services...'\n");
        for svc in input.expected_services.iter() {
            script.push_str(&format!(
                "rc-update show default | grep -q '{0}' || echo 'WARN: service {0} not enabled in default runlevel'\n",
                svc
            ));
        }
        script.push('\n');
    }

    // Users exist
    for user in input.users.iter() {
        script.push_str(&format!(
            "getent passwd '{0}' >/dev/null || {{ echo 'FAIL: user {0} not found in /etc/passwd'; FAIL=1; }}\n",
            user
        ));
    }

    // wheel group
    if !input.users.is_empty() {
        script.push_str("getent group wheel >/dev/null || { echo 'FAIL: wheel group not found'; FAIL=1; }\n\n");
    }

    // SSH authorized_keys
    for user in input.users_with_ssh_keys.iter() {
        script.push_str(&format!(
            "test -f /home/{0}/.ssh/authorized_keys && \
             test $(wc -l < /home/{0}/.ssh/authorized_keys) -gt 0 || \
             {{ echo 'FAIL: no authorized_keys for {0}'; FAIL=1; }}\n",
            user
        ));
    }
    if !input.users_with_ssh_keys.is_empty() { script.push('\n'); }

    // nftables config check
    if input.check_nftables {
        script.push_str("echo '[health] Checking nftables config...'\n");
        script.push_str("if [ -f /etc/nftables.nft ]; then\n");
        script.push_str("  nft -c -f /etc/nftables.nft || { echo 'FAIL: nftables config invalid'; FAIL=1; }\n");
        script.push_str("fi\n\n");
    }

    // Kernel modules
    if let Some(ref kver) = input.kernel_version {
        script.push_str(&format!(
            "ls /lib/modules/{0}/kernel/fs/ext4/ext4.ko* >/dev/null 2>&1 || \
             echo 'WARN: ext4 module not found for kernel {0}'\n", kver
        ));
        script.push_str(&format!(
            "ls /lib/modules/{0}/kernel/fs/overlayfs/overlay.ko* >/dev/null 2>&1 || \
             echo 'WARN: overlayfs module not found for kernel {0}'\n\n", kver
        ));
    }

    // Podman check
    if let Some(ref primary_user) = input.podman_primary_user {
        script.push_str("echo '[health] Checking podman rootless...'\n");
        script.push_str(&format!(
            "if command -v podman >/dev/null 2>&1; then\n\
               su {0} -c 'podman --log-level=error info' >/dev/null 2>&1 || \
               echo 'WARN: podman info failed for user {0}'\n\
             fi\n\n",
            primary_user
        ));
    }

    script.push_str("exit $FAIL\n");
    script
}

pub struct HealthCheckInput<'a> {
    pub check_ssh: bool,
    pub check_doas: bool,
    pub check_nftables: bool,
    pub expected_services: &'a [String],
    pub users: &'a [String],
    pub users_with_ssh_keys: &'a [String],
    pub kernel_version: Option<String>,
    pub podman_primary_user: Option<String>,
}

/// Parse health check script output into HealthReport.
pub fn parse_health_output(output: &str) -> HealthReport {
    let mut report = HealthReport::default();
    for line in output.lines() {
        if line.starts_with("FAIL:") {
            report.error(line[5..].trim().to_string());
        } else if line.starts_with("WARN:") {
            report.warn(line[5..].trim().to_string());
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_fail_lines() {
        let output = "FAIL: sshd_config invalid\nWARN: ext4 missing\nFAIL: user bob not found\n";
        let r = parse_health_output(output);
        assert_eq!(r.errors.len(), 2);
        assert_eq!(r.warnings.len(), 1);
    }

    #[test]
    fn script_contains_user_checks() {
        let input = HealthCheckInput {
            check_ssh: false,
            check_doas: false,
            check_nftables: false,
            expected_services: &[],
            users: &["alice".to_string()],
            users_with_ssh_keys: &[],
            kernel_version: None,
            podman_primary_user: None,
        };
        let script = build_health_check_script(&input);
        assert!(script.contains("getent passwd 'alice'"));
    }

    #[test]
    fn script_ssh_check_when_enabled() {
        let input = HealthCheckInput {
            check_ssh: true,
            check_doas: false,
            check_nftables: false,
            expected_services: &[],
            users: &[],
            users_with_ssh_keys: &[],
            kernel_version: None,
            podman_primary_user: None,
        };
        let script = build_health_check_script(&input);
        assert!(script.contains("sshd -t -f /etc/ssh/sshd_config"));
    }
}