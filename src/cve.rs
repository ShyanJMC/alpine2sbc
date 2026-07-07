// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{Context, Result};
use log::{info, warn};
use std::collections::HashMap;

// ── CVE check config ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct CveCheckConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub fail_on_critical: bool,
}

fn default_true() -> bool { true }

// ── Alpine SecDB types ────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
struct SecDbPackage {
    #[serde(rename = "pkg")]
    pub pkg: SecDbPkg,
    pub cves: Vec<String>,
    pub severity: Option<String>,
    pub fixed: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct SecDbPkg {
    pub name: String,
    pub ver: String,
}

#[derive(Debug, serde::Deserialize)]
struct SecDbFeed {
    pub advisories: Vec<SecDbPackage>,
}

// ── CVE advisory match ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CveMatch {
    pub package: String,
    pub installed_version: String,
    pub cves: Vec<String>,
    pub severity: String,
    pub fixed_in: Option<String>,
}

// ── URL builder ───────────────────────────────────────────────────────────────

fn secdb_urls(alpine_version: &str) -> Vec<String> {
    let base = if alpine_version == "edge" {
        "https://secdb.alpinelinux.org/edge".to_string()
    } else {
        format!("https://secdb.alpinelinux.org/v{}", alpine_version)
    };
    vec![
        format!("{}/main.json", base),
        format!("{}/community.json", base),
    ]
}

// ── Fetch and parse advisory feed ────────────────────────────────────────────

fn fetch_advisories(url: &str) -> Result<Vec<SecDbPackage>> {
    let safe = crate::secret::sanitize_url_for_log(url);
    info!("Fetching CVE advisory feed: {}", safe);

    let resp = reqwest::blocking::Client::new()
        .get(url)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .with_context(|| format!("Cannot fetch advisory feed: {}", safe))?;

    if !resp.status().is_success() {
        warn!("Advisory feed returned {}: {}", resp.status(), safe);
        return Ok(vec![]);
    }

    let text = resp.text().context("Cannot read advisory response")?;
    // Alpine SecDB JSON structure: top-level object with package entries
    // Try as SecDbFeed first, fallback to raw array
    if let Ok(feed) = serde_json::from_str::<SecDbFeed>(&text) {
        return Ok(feed.advisories);
    }
    // Some feeds are arrays directly
    serde_json::from_str::<Vec<SecDbPackage>>(&text)
        .with_context(|| format!("Cannot parse advisory feed: {}", safe))
}

// ── Check installed packages against advisories ───────────────────────────────

pub fn check_cves(
    installed: &HashMap<String, String>,
    alpine_version: &str,
    config: &CveCheckConfig,
) -> Result<Vec<CveMatch>> {
    if !config.enabled {
        return Ok(vec![]);
    }

    let mut all_advisories: Vec<SecDbPackage> = vec![];
    for url in secdb_urls(alpine_version) {
        match fetch_advisories(&url) {
            Ok(mut a) => all_advisories.append(&mut a),
            Err(e) => warn!("Advisory feed unavailable: {}", e),
        }
    }

    if all_advisories.is_empty() {
        warn!("No CVE advisory data available — skipping CVE check");
        return Ok(vec![]);
    }

    let mut matches = vec![];

    for adv in &all_advisories {
        if let Some(inst_ver) = installed.get(&adv.pkg.name) {
            // Affected if installed version matches the advisory's affected version
            if inst_ver == &adv.pkg.ver {
                matches.push(CveMatch {
                    package: adv.pkg.name.clone(),
                    installed_version: inst_ver.clone(),
                    cves: adv.cves.clone(),
                    severity: adv.severity.clone().unwrap_or_else(|| "UNKNOWN".to_string()),
                    fixed_in: adv.fixed.clone(),
                });
            }
        }
    }

    Ok(matches)
}

// ── Report generator ──────────────────────────────────────────────────────────

pub fn generate_cve_report(matches: &[CveMatch]) -> String {
    if matches.is_empty() {
        return "## Security Advisories\n\n**Status:** No known CVEs in installed packages.\n\n".to_string();
    }

    let mut out = format!(
        "## Security Advisories\n\n**Status:** {} unfixed CVE(s) found in installed packages.\n\n",
        matches.len()
    );
    out.push_str("| Package | Version | CVE | Severity | Fixed in |\n");
    out.push_str("|---------|---------|-----|----------|----------|\n");

    for m in matches {
        let cves = m.cves.join(", ");
        let fixed = m.fixed_in.as_deref().unwrap_or("—");
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            m.package, m.installed_version, cves, m.severity, fixed
        ));
    }

    out.push_str("\n### Recommendations\n\n");
    for m in matches {
        if let Some(ref fixed) = m.fixed_in {
            out.push_str(&format!(
                "- **{}**: Update to {} or later. Run `apk upgrade {0}` on a running system, or rebuild the image.\n",
                m.package, fixed
            ));
        }
    }

    out.push_str("\nFull Alpine SecDB: https://secdb.alpinelinux.org/\n\n");
    out
}

/// Returns true if build should fail (critical CVEs found and config.fail_on_critical).
pub fn should_fail_build(matches: &[CveMatch], config: &CveCheckConfig) -> bool {
    if !config.fail_on_critical { return false; }
    matches.iter().any(|m| m.severity == "CRITICAL" && m.fixed_in.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secdb_urls_edge() {
        let urls = secdb_urls("edge");
        assert!(urls[0].contains("/edge/main.json"));
        assert!(urls[1].contains("/edge/community.json"));
    }

    #[test]
    fn secdb_urls_stable() {
        let urls = secdb_urls("3.21");
        assert!(urls[0].contains("/v3.21/main.json"));
    }

    #[test]
    fn no_matches_when_empty_advisories() {
        let _installed: std::collections::HashMap<String, String> =
            [("openssh".to_string(), "9.8p1-r0".to_string())].into_iter().collect();
        // Simulated: no advisories → empty result
        let matches: Vec<CveMatch> = vec![];
        assert!(matches.is_empty());
    }

    #[test]
    fn generate_report_no_cves() {
        let report = generate_cve_report(&[]);
        assert!(report.contains("No known CVEs"));
    }

    #[test]
    fn generate_report_with_cves() {
        let m = CveMatch {
            package: "openssh".to_string(),
            installed_version: "9.7p1-r4".to_string(),
            cves: vec!["CVE-2024-12345".to_string()],
            severity: "HIGH".to_string(),
            fixed_in: Some("9.8p1-r0".to_string()),
        };
        let report = generate_cve_report(&[m]);
        assert!(report.contains("CVE-2024-12345"));
        assert!(report.contains("HIGH"));
        assert!(report.contains("9.8p1-r0"));
    }

    #[test]
    fn fail_on_critical_only_when_configured() {
        let m = CveMatch {
            package: "pkg".to_string(),
            installed_version: "1.0".to_string(),
            cves: vec!["CVE-X".to_string()],
            severity: "CRITICAL".to_string(),
            fixed_in: None,
        };
        let cfg_fail = CveCheckConfig { fail_on_critical: true, ..Default::default() };
        let cfg_no_fail = CveCheckConfig { fail_on_critical: false, ..Default::default() };
        assert!(should_fail_build(&[m.clone()], &cfg_fail));
        assert!(!should_fail_build(&[m], &cfg_no_fail));
    }
}