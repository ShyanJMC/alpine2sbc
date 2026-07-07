// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::Path;

// ── Config inheritance (single-level) ────────────────────────────────────────

/// Load a config.toml, applying single-level inheritance from `extends = "..."`.
/// Returns (effective_toml_value, source_annotations).
pub fn load_with_inheritance(config_path: &Path) -> Result<(toml::Value, Vec<FieldSource>)> {
    let config_path = config_path.canonicalize()
        .with_context(|| format!("Cannot resolve config path: {}", config_path.display()))?;
    let child_str = std::fs::read_to_string(&config_path)
        .with_context(|| format!("Cannot read config: {}", config_path.display()))?;
    let child: toml::Value = toml::from_str(&child_str)
        .with_context(|| format!("Cannot parse config: {}", config_path.display()))?;

    // Check for `extends`
    let extends = child.get("extends").and_then(|v| v.as_str()).map(str::to_string);

    let Some(extends_rel) = extends else {
        let sources = collect_sources(&child, config_path.to_string_lossy().as_ref());
        return Ok((child, sources));
    };

    let parent_path = config_path.parent()
        .unwrap_or(Path::new("."))
        .join(&extends_rel);
    let parent_path = parent_path.canonicalize()
        .with_context(|| format!("extends path not found: {}", parent_path.display()))?;

    // Guard against self-extends or cycle
    if parent_path == config_path {
        bail!("Config '{}' extends itself — cycle detected.", config_path.display());
    }

    // Check parent doesn't also have `extends` (single-level only)
    let parent_str = std::fs::read_to_string(&parent_path)
        .with_context(|| format!("Cannot read parent config: {}", parent_path.display()))?;
    let parent: toml::Value = toml::from_str(&parent_str)
        .with_context(|| format!("Cannot parse parent config: {}", parent_path.display()))?;

    if parent.get("extends").is_some() {
        bail!(
            "Multi-level inheritance not supported. '{}' extends '{}', but '{}' also has `extends`.",
            config_path.display(), parent_path.display(), parent_path.display()
        );
    }

    let child_src = config_path.to_string_lossy().to_string();
    let parent_src = parent_path.to_string_lossy().to_string();

    let (merged, annotations) = merge_configs(parent, &parent_src, child, &child_src);
    Ok((merged, annotations))
}

/// Source annotation for show-effective-config output.
pub struct FieldSource {
    pub path: String,
    pub source_file: String,
}

fn collect_sources(value: &toml::Value, source: &str) -> Vec<FieldSource> {
    let mut out = vec![];
    if let Some(table) = value.as_table() {
        for (k, v) in table {
            collect_sources_recursive(&format!("{}", k), v, source, &mut out);
        }
    }
    out
}

fn collect_sources_recursive(prefix: &str, value: &toml::Value, source: &str, out: &mut Vec<FieldSource>) {
    match value {
        toml::Value::Table(t) => {
            for (k, v) in t {
                collect_sources_recursive(&format!("{}.{}", prefix, k), v, source, out);
            }
        }
        _ => {
            out.push(FieldSource { path: prefix.to_string(), source_file: source.to_string() });
        }
    }
}

// ── Merge logic ───────────────────────────────────────────────────────────────

/// Merge parent + child values. Lists merge; scalars/tables override.
/// ssh_keys always overrides (not merged).
fn merge_configs(
    parent: toml::Value,
    parent_src: &str,
    child: toml::Value,
    child_src: &str,
) -> (toml::Value, Vec<FieldSource>) {
    let mut annotations: Vec<FieldSource> = vec![];
    let merged = merge_value(&parent, parent_src, &child, child_src, "", &mut annotations);
    (merged, annotations)
}

const MERGE_LISTS: &[&str] = &[
    "packages.install",
    "packages.repositories",
    "services.enable",
];

const OVERRIDE_LISTS: &[&str] = &[
    "user.ssh_keys",
];

fn merge_value(
    parent: &toml::Value,
    parent_src: &str,
    child: &toml::Value,
    child_src: &str,
    path: &str,
    ann: &mut Vec<FieldSource>,
) -> toml::Value {
    match (parent, child) {
        (toml::Value::Table(p), toml::Value::Table(c)) => {
            let mut result = p.clone();
            for (k, cv) in c {
                let subpath = if path.is_empty() { k.clone() } else { format!("{}.{}", path, k) };
                if let Some(pv) = p.get(k) {
                    result.insert(k.clone(), merge_value(pv, parent_src, cv, child_src, &subpath, ann));
                } else {
                    // Child adds new key
                    ann.push(FieldSource { path: subpath, source_file: child_src.to_string() });
                    result.insert(k.clone(), cv.clone());
                }
            }
            // Annotate parent-only keys
            for k in p.keys() {
                if !c.contains_key(k) {
                    let subpath = if path.is_empty() { k.clone() } else { format!("{}.{}", path, k) };
                    ann.push(FieldSource { path: subpath, source_file: parent_src.to_string() });
                }
            }
            toml::Value::Table(result)
        }
        (toml::Value::Array(pa), toml::Value::Array(ca)) => {
            let is_merge_list = MERGE_LISTS.iter().any(|p| *p == path);
            let is_override = OVERRIDE_LISTS.iter().any(|p| *p == path);

            if is_override || !is_merge_list {
                // Override: child wins
                ann.push(FieldSource { path: path.to_string(), source_file: child_src.to_string() });
                toml::Value::Array(ca.clone())
            } else {
                // Merge: union, preserving order, deduplicate
                let mut seen = HashSet::new();
                let mut merged_arr = pa.clone();
                for item in pa {
                    seen.insert(item.to_string());
                }
                for item in ca {
                    if seen.insert(item.to_string()) {
                        merged_arr.push(item.clone());
                    }
                }
                ann.push(FieldSource { path: path.to_string(), source_file: format!("{} + {}", parent_src, child_src) });
                toml::Value::Array(merged_arr)
            }
        }
        (_, cv) => {
            // Scalar: child overrides
            ann.push(FieldSource { path: path.to_string(), source_file: child_src.to_string() });
            cv.clone()
        }
    }
}

// ── show-effective-config printer ─────────────────────────────────────────────

pub fn print_effective_config(value: &toml::Value, annotations: &[FieldSource]) {
    let ann_map: std::collections::HashMap<&str, &str> = annotations.iter()
        .map(|a| (a.path.as_str(), a.source_file.as_str()))
        .collect();

    let toml_str = toml::to_string_pretty(value).unwrap_or_default();
    let mut current_section = String::new();

    for line in toml_str.lines() {
        if line.starts_with('[') {
            current_section = line.trim_matches(['[', ']']).to_string();
            println!("{}", line);
        } else if let Some(eq) = line.find('=') {
            let key = line[..eq].trim();
            let full_path = if current_section.is_empty() {
                key.to_string()
            } else {
                format!("{}.{}", current_section, key)
            };
            let src = ann_map.get(full_path.as_str()).unwrap_or(&"");
            if src.is_empty() {
                println!("{}", line);
            } else {
                // Right-align source comment
                println!("{:<60} # {}", line, src);
            }
        } else {
            println!("{}", line);
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn write_toml(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn no_extends_passthrough() {
        let tmp = TempDir::new().unwrap();
        let cfg = write_toml(tmp.path(), "config.toml", r#"
board = "myboard"
alpine_version = "edge"
"#);
        let (val, _) = load_with_inheritance(&cfg).unwrap();
        assert_eq!(val.get("board").and_then(|v| v.as_str()), Some("myboard"));
    }

    #[test]
    fn child_overrides_scalar() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), "base.toml", r#"board = "base"\nhostname = "base-host""#);
        let child = write_toml(tmp.path(), "child.toml",
            "extends = \"./base.toml\"\nboard = \"child-board\"\n");
        let (val, _) = load_with_inheritance(&child).unwrap();
        assert_eq!(val.get("board").and_then(|v| v.as_str()), Some("child-board"));
        assert_eq!(val.get("hostname").and_then(|v| v.as_str()), Some("base-host"));
    }

    #[test]
    fn lists_merge_dedup() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), "base.toml", "[packages]\ninstall = [\"openssh\", \"chrony\"]\n");
        let child = write_toml(tmp.path(), "child.toml",
            "extends = \"./base.toml\"\n[packages]\ninstall = [\"openssh\", \"podman\"]\n");
        let (val, _) = load_with_inheritance(&child).unwrap();
        let pkgs = val["packages"]["install"].as_array().unwrap();
        let names: Vec<&str> = pkgs.iter().filter_map(|v| v.as_str()).collect();
        assert!(names.contains(&"openssh"));
        assert!(names.contains(&"chrony"));
        assert!(names.contains(&"podman"));
        assert_eq!(names.iter().filter(|&&n| n == "openssh").count(), 1, "no duplicates");
    }

    #[test]
    fn self_extend_detected() {
        let tmp = TempDir::new().unwrap();
        let cfg = write_toml(tmp.path(), "config.toml", "extends = \"./config.toml\"\n");
        assert!(load_with_inheritance(&cfg).is_err());
    }

    #[test]
    fn multi_level_rejected() {
        let tmp = TempDir::new().unwrap();
        write_toml(tmp.path(), "grandparent.toml", "board = \"x\"\n");
        write_toml(tmp.path(), "parent.toml", "extends = \"./grandparent.toml\"\n");
        let child = write_toml(tmp.path(), "child.toml", "extends = \"./parent.toml\"\n");
        assert!(load_with_inheritance(&child).is_err());
    }

    #[test]
    fn missing_extends_path_errors() {
        let tmp = TempDir::new().unwrap();
        let cfg = write_toml(tmp.path(), "config.toml", "extends = \"./nonexistent.toml\"\n");
        assert!(load_with_inheritance(&cfg).is_err());
    }
}