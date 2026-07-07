// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Result};
use log::warn;

use crate::secret::SecretString;

// ── User config ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize)]
pub struct UserConfig {
    pub name: String,
    #[serde(default)]
    pub password_hash: Option<SecretString>,
    #[serde(default)]
    pub password_plain: Option<SecretString>,
    #[serde(default = "default_shell")]
    pub shell: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub ssh_keys: Vec<String>,
    #[serde(default)]
    pub primary: Option<bool>,
    #[serde(default)]
    pub sudo: Option<String>, // legacy field for single-user compat
}

fn default_shell() -> String { "/bin/ash".to_string() }

impl UserConfig {
    pub fn is_primary(&self) -> bool { self.primary.unwrap_or(false) }

    pub fn users_with_ssh_keys(users: &[UserConfig]) -> Vec<String> {
        users.iter()
            .filter(|u| !u.ssh_keys.is_empty())
            .map(|u| u.name.clone())
            .collect()
    }
}

// ── Legacy single-user compat ─────────────────────────────────────────────────

/// Convert legacy `[user]` table to `[[users]]` format.
pub fn legacy_user_to_users(raw: &toml::Value) -> Option<Vec<UserConfig>> {
    let user = raw.get("user")?;
    let s = toml::to_string(user).ok()?;
    let mut uc: UserConfig = toml::from_str(&s).ok()?;
    uc.primary = Some(true);
    warn!("[user] format is legacy — use [[users]] array instead");
    Some(vec![uc])
}

// ── Validation ────────────────────────────────────────────────────────────────

pub fn validate_users(users: &[UserConfig]) -> Result<()> {
    if users.is_empty() {
        bail!("At least one user must be configured in [[users]].");
    }

    // Check unique names
    let mut seen = std::collections::HashSet::new();
    for u in users {
        if !seen.insert(&u.name) {
            bail!("Duplicate user name: '{}'", u.name);
        }
        if u.name.is_empty() || u.name.contains(':') || u.name.contains('/') {
            bail!("Invalid user name: '{}'", u.name);
        }
    }

    // At most one primary
    let primaries = users.iter().filter(|u| u.is_primary()).count();
    if primaries > 1 {
        bail!("Only one user can have primary = true");
    }

    // Warn: wheel user without ssh_keys when password auth may be disabled
    for u in users {
        if u.groups.contains(&"wheel".to_string()) && u.ssh_keys.is_empty() {
            warn!(
                "User '{}' is in wheel but has no ssh_keys — \
                 they will not be able to log in if password auth is disabled",
                u.name
            );
        }
    }

    Ok(())
}

/// Return the primary user (explicit or first).
pub fn primary_user(users: &[UserConfig]) -> &UserConfig {
    users.iter().find(|u| u.is_primary()).unwrap_or(&users[0])
}

// ── Phase 5 shell commands ────────────────────────────────────────────────────

/// Generate shell commands to create a user inside the chroot.
/// Returns a vec of (command, description) pairs for sequencing.
pub fn user_create_commands(user: &UserConfig, subuid_start: u64, subuid_range: u64) -> Vec<(String, String)> {
    let mut cmds = vec![];

    cmds.push((
        format!("adduser -D -s {} {}", user.shell, user.name),
        format!("Create user '{}'", user.name),
    ));

    for group in &user.groups {
        cmds.push((
            format!("addgroup {} {}", user.name, group),
            format!("Add '{}' to group '{}'", user.name, group),
        ));
    }

    // mkdir .ssh
    cmds.push((
        format!("mkdir -p /home/{}/.ssh && chmod 700 /home/{}/.ssh", user.name, user.name),
        format!("Create .ssh dir for '{}'", user.name),
    ));

    if !user.ssh_keys.is_empty() {
        let keys_joined = user.ssh_keys.join("\n");
        cmds.push((
            format!(
                "printf '%s\\n' '{}' > /home/{}/.ssh/authorized_keys && chmod 600 /home/{}/.ssh/authorized_keys",
                keys_joined.replace('\'', "'\\''"), user.name, user.name
            ),
            format!("Install SSH keys for '{}'", user.name),
        ));
    }

    cmds.push((
        format!("chown -R {0}:{0} /home/{0}/.ssh", user.name),
        format!("Fix .ssh ownership for '{}'", user.name),
    ));

    // subuid / subgid
    cmds.push((
        format!(
            "printf '%s\\n' '{}:{}:{}' >> /etc/subuid && printf '%s\\n' '{}:{}:{}' >> /etc/subgid",
            user.name, subuid_start, subuid_range,
            user.name, subuid_start, subuid_range,
        ),
        format!("Set subuid/subgid for '{}'", user.name),
    ));

    cmds
}

/// Generate the `chpasswd -e` stdin content for a user.
/// Returns None if no password configured.
pub fn chpasswd_stdin(user: &UserConfig) -> Option<SecretString> {
    let hash = user.password_hash.as_ref()?.expose().clone();
    Some(crate::secret::Secret::new(format!("{}:{}", user.name, hash)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_user(name: &str, primary: bool) -> UserConfig {
        UserConfig {
            name: name.to_string(),
            password_hash: None,
            password_plain: None,
            shell: default_shell(),
            groups: vec![],
            ssh_keys: vec![],
            primary: Some(primary),
            sudo: None,
        }
    }

    #[test]
    fn validation_requires_at_least_one_user() {
        assert!(validate_users(&[]).is_err());
    }

    #[test]
    fn validation_rejects_duplicate_names() {
        let users = vec![make_user("alice", true), make_user("alice", false)];
        assert!(validate_users(&users).is_err());
    }

    #[test]
    fn validation_rejects_multiple_primary() {
        let users = vec![make_user("alice", true), make_user("bob", true)];
        assert!(validate_users(&users).is_err());
    }

    #[test]
    fn validation_passes_one_user() {
        let users = vec![make_user("alice", true)];
        assert!(validate_users(&users).is_ok());
    }

    #[test]
    fn primary_user_returns_explicit() {
        let users = vec![make_user("alice", false), make_user("bob", true)];
        assert_eq!(primary_user(&users).name, "bob");
    }

    #[test]
    fn primary_user_falls_back_to_first() {
        let users = vec![make_user("alice", false), make_user("bob", false)];
        assert_eq!(primary_user(&users).name, "alice");
    }
}