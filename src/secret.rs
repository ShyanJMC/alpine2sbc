// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use std::fmt;

// ── Secret<T> ─────────────────────────────────────────────────────────────────

/// Wraps a value so it never appears in logs or debug output.
/// Use `.expose()` to get the inner value.
#[derive(Clone)]
pub struct Secret<T: Clone>(T);

impl<T: Clone> Secret<T> {
    pub fn new(value: T) -> Self { Secret(value) }
    pub fn expose(&self) -> &T { &self.0 }
    pub fn expose_owned(self) -> T { self.0 }
}

impl<T: Clone> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl<T: Clone> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

pub type SecretString = Secret<String>;

impl SecretString {
    /// Read from an environment variable. Returns `None` if the var is unset.
    pub fn from_env(var_name: &str) -> Option<Self> {
        std::env::var(var_name).ok().map(Secret::new)
    }

    pub fn from_string(s: String) -> Self { Secret::new(s) }

    pub fn expose_str(&self) -> &str { &self.0 }
}

// Custom serde deserializer: reads a String from TOML but wraps it in SecretString.
impl<'de> serde::Deserialize<'de> for SecretString {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Secret::new(s))
    }
}

impl serde::Serialize for SecretString {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Never serialize the real value — write the redacted marker
        s.serialize_str("[REDACTED]")
    }
}

// ── CommandArg ────────────────────────────────────────────────────────────────

/// An argument to a subprocess. Secrets are never logged.
#[derive(Clone, Debug)]
pub enum CommandArg {
    Plain(String),
    Secret(SecretString),
    SecretWithHint { hint: String, value: SecretString },
}

impl CommandArg {
    pub fn plain(s: impl Into<String>) -> Self { CommandArg::Plain(s.into()) }
    pub fn secret(s: SecretString) -> Self { CommandArg::Secret(s) }
    pub fn secret_with_hint(hint: impl Into<String>, value: SecretString) -> Self {
        CommandArg::SecretWithHint { hint: hint.into(), value }
    }

    /// Returns the real value for passing to the subprocess.
    pub fn as_exec_str(&self) -> &str {
        match self {
            CommandArg::Plain(s) => s.as_str(),
            CommandArg::Secret(s) => s.expose_str(),
            CommandArg::SecretWithHint { value, .. } => value.expose_str(),
        }
    }

    /// Returns a safe representation for logging.
    pub fn as_display_str(&self) -> &str {
        match self {
            CommandArg::Plain(s) => s.as_str(),
            CommandArg::Secret(_) => "[REDACTED]",
            CommandArg::SecretWithHint { hint, .. } => hint.as_str(),
        }
    }
}

// ── URL sanitization ──────────────────────────────────────────────────────────

/// Replace sensitive query param values with [REDACTED].
pub fn sanitize_url_for_log(url: &str) -> String {
    const SENSITIVE_PARAMS: &[&str] = &[
        "token", "access_token", "api_key", "key", "secret",
        "password", "X-Amz-Signature", "X-Amz-Security-Token",
        "sig", "signature",
    ];

    if !url.contains('?') { return url.to_string(); }

    let (base, query) = match url.split_once('?') {
        Some(p) => p,
        None => return url.to_string(),
    };

    let sanitized_query: Vec<String> = query.split('&').map(|pair| {
        match pair.split_once('=') {
            Some((k, _)) if SENSITIVE_PARAMS.iter().any(|&s| k.eq_ignore_ascii_case(s)) => {
                format!("{}=[REDACTED]", k)
            }
            _ => pair.to_string(),
        }
    }).collect();

    format!("{}?{}", base, sanitized_query.join("&"))
}

// ── Host environment audit ────────────────────────────────────────────────────

const SUSPICIOUS_ENV_PATTERNS: &[&str] = &[
    "GITHUB_TOKEN", "GH_TOKEN", "AWS_", "NPM_TOKEN",
    "DOCKER_PASSWORD", "REGISTRY_PASSWORD", "CI_JOB_TOKEN",
    "PERSONAL_ACCESS_TOKEN", "API_TOKEN", "API_KEY",
];

/// Warn if the host environment contains secrets that won't be passed to subprocesses.
pub fn audit_host_environment() {
    let suspicious: Vec<String> = std::env::vars()
        .filter(|(k, _)| {
            SUSPICIOUS_ENV_PATTERNS.iter().any(|pat| {
                k.starts_with(pat) || k.to_ascii_uppercase().contains(&pat.to_ascii_uppercase())
            })
        })
        .map(|(k, _)| k)
        .collect();

    if !suspicious.is_empty() {
        log::warn!(
            "Host environment contains potentially sensitive variables that will NOT be \
             passed to subprocesses: {}",
            suspicious.join(", ")
        );
    }
}

/// Safe env vars allowed to be inherited by child processes.
pub const SAFE_ENV_VARS: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL",
    "TERM", "TMPDIR", "TMP", "TEMP",
];

// ── Log filter ────────────────────────────────────────────────────────────────

/// Patterns that indicate a string contains a secret.
/// The SecureLogger uses these to redact log lines before writing to file.
const SECRET_PATTERNS: &[&str] = &[
    "ghp_", "ghs_", "github_pat_", "AKIA",
    "$6$", "$5$", "$2b$",
    "BEGIN RSA", "BEGIN OPENSSH",
    "Authorization: Bearer", "Authorization: Token",
];

/// Redact known secret patterns in a log message.
pub fn redact_log_line(line: &str) -> String {
    for pat in SECRET_PATTERNS {
        if line.contains(pat) {
            return format!(
                "[LOG LINE REDACTED — contained pattern '{}']",
                pat
            );
        }
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_redacted() {
        let s: Secret<String> = Secret::new("my_token_value".to_string());
        assert_eq!(format!("{:?}", s), "[REDACTED]");
    }

    #[test]
    fn secret_display_redacted() {
        let s: SecretString = Secret::new("password123".to_string());
        assert_eq!(format!("{}", s), "[REDACTED]");
    }

    #[test]
    fn secret_expose_works() {
        let s: SecretString = Secret::new("actual_value".to_string());
        assert_eq!(s.expose().as_str(), "actual_value");
    }

    #[test]
    fn sanitize_url_no_secrets() {
        let url = "https://example.com/path?foo=bar";
        assert_eq!(sanitize_url_for_log(url), url);
    }

    #[test]
    fn sanitize_url_redacts_token() {
        let url = "https://example.com/path?token=secret123&foo=bar";
        let safe = sanitize_url_for_log(url);
        assert!(!safe.contains("secret123"));
        assert!(safe.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_url_redacts_access_token() {
        let url = "https://api.example.com/dl?access_token=ghp_abc123";
        let safe = sanitize_url_for_log(url);
        assert!(!safe.contains("ghp_abc123"));
    }

    #[test]
    fn redact_log_line_github_token() {
        let line = "Cloning with token ghp_abc123def456";
        let redacted = redact_log_line(line);
        assert!(redacted.contains("[LOG LINE REDACTED"));
    }

    #[test]
    fn redact_log_line_clean_passes_through() {
        let line = "Kernel build complete: 100%";
        assert_eq!(redact_log_line(line), line);
    }

    #[test]
    fn command_arg_plain_display() {
        let a = CommandArg::Plain("--output".to_string());
        assert_eq!(a.as_display_str(), "--output");
        assert_eq!(a.as_exec_str(), "--output");
    }

    #[test]
    fn command_arg_secret_display_redacted() {
        let a = CommandArg::Secret(Secret::new("my_secret".to_string()));
        assert_eq!(a.as_display_str(), "[REDACTED]");
        assert_eq!(a.as_exec_str(), "my_secret");
    }

    #[test]
    fn command_arg_secret_with_hint_display() {
        let a = CommandArg::SecretWithHint {
            hint: "token=...".to_string(),
            value: Secret::new("tok_abc".to_string()),
        };
        assert_eq!(a.as_display_str(), "token=...");
        assert_eq!(a.as_exec_str(), "tok_abc");
    }
}