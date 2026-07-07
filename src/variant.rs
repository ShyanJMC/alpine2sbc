// SPDX-License-Identifier: AGPL-3.0-or-later

#![allow(dead_code)]
use anyhow::{bail, Context, Result};
use log::warn;
use std::path::{Path, PathBuf};

// ── Variant config ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct VariantsMeta {
    #[serde(default)]
    pub available: Vec<String>,
    pub default: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct VariantConfig {
    #[serde(default)]
    pub variant: VariantInfo,
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct VariantInfo {
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub soc: Option<String>,
}

// ── Board variant loader ───────────────────────────────────────────────────────

pub struct EffectiveBoardConfig {
    pub value: toml::Value,
    pub board_name: String,
    pub variant_name: Option<String>,
    pub source_board: PathBuf,
    pub source_variant: Option<PathBuf>,
}

/// Load board config, merging variant if specified.
pub fn load_board_config(
    boards_dir: &Path,
    board_name: &str,
    variant_name: Option<&str>,
) -> Result<EffectiveBoardConfig> {
    let board_toml = boards_dir.join(board_name).join("board.toml");
    let board_str = std::fs::read_to_string(&board_toml)
        .with_context(|| format!("Cannot read board config: {}", board_toml.display()))?;
    let board_val: toml::Value = toml::from_str(&board_str)
        .with_context(|| format!("Cannot parse board config: {}", board_toml.display()))?;

    // Check if this board has declared variants
    let variants_meta = board_val.get("variants")
        .and_then(|v| toml::Value::try_into::<VariantsMeta>(v.clone()).ok())
        .unwrap_or_default();
    let has_variants = !variants_meta.available.is_empty();

    if has_variants {
        let vname = match variant_name {
            Some(v) => v,
            None => {
                // Use default if declared, else error
                match variants_meta.default.as_deref() {
                    Some(d) => d,
                    None => bail!(
                        "Board '{}' has variants {:?} but no variant specified in config.toml. \
                         Add `variant = \"{}\"` to your config.",
                        board_name, variants_meta.available,
                        variants_meta.available.first().map(|s| s.as_str()).unwrap_or("???")
                    ),
                }
            }
        };

        if !variants_meta.available.iter().any(|v| v == vname) {
            bail!(
                "Variant '{}' not found for board '{}'. Available variants: {}",
                vname, board_name,
                variants_meta.available.join(", ")
            );
        }

        let variant_toml_path = boards_dir
            .join(board_name)
            .join("variants")
            .join(format!("{}.toml", vname));
        let variant_str = std::fs::read_to_string(&variant_toml_path)
            .with_context(|| format!("Cannot read variant config: {}", variant_toml_path.display()))?;
        let variant_val: toml::Value = toml::from_str(&variant_str)
            .with_context(|| format!("Cannot parse variant config: {}", variant_toml_path.display()))?;

        let merged = merge_board_variant(board_val, variant_val);

        Ok(EffectiveBoardConfig {
            value: merged,
            board_name: board_name.to_string(),
            variant_name: Some(vname.to_string()),
            source_board: board_toml,
            source_variant: Some(variant_toml_path),
        })
    } else {
        // No variants: warn if variant was specified
        if let Some(v) = variant_name {
            warn!(
                "Board '{}' has no declared variants, ignoring variant='{}'",
                board_name, v
            );
        }

        Ok(EffectiveBoardConfig {
            value: board_val,
            board_name: board_name.to_string(),
            variant_name: None,
            source_board: board_toml,
            source_variant: None,
        })
    }
}

/// Merge board.toml + variant.toml. Variant overrides everything.
/// Exception: `board.name` and `board.soc_family` cannot be overridden.
fn merge_board_variant(board: toml::Value, variant: toml::Value) -> toml::Value {
    let board_table = match board {
        toml::Value::Table(t) => t,
        other => return other,
    };
    let variant_table = match variant {
        toml::Value::Table(t) => t,
        _ => return toml::Value::Table(board_table),
    };

    let mut result = board_table.clone();

    // Preserve immutable fields from board
    let board_name = board_table.get("board")
        .and_then(|b| b.get("name"))
        .cloned();
    let board_soc_family = board_table.get("board")
        .and_then(|b| b.get("soc_family"))
        .cloned();

    for (k, v) in variant_table {
        if k == "variants" { continue; } // don't copy variants meta
        if let Some(existing) = result.get_mut(&k) {
            // Override: variant wins completely (including lists for boards)
            *existing = v;
        } else {
            result.insert(k, v);
        }
    }

    // Restore immutable board fields
    if let Some(board_section) = result.get_mut("board") {
        if let toml::Value::Table(t) = board_section {
            if let Some(name) = board_name { t.insert("name".to_string(), name); }
            if let Some(sf) = board_soc_family { t.insert("soc_family".to_string(), sf); }
        }
    }

    toml::Value::Table(result)
}

/// Scan boards_dir for all boards + their declared variants.
pub fn list_boards_with_variants(boards_dir: &Path) -> Vec<(String, Vec<String>)> {
    let mut result = vec![];
    let entries = match std::fs::read_dir(boards_dir) {
        Ok(e) => e,
        Err(_) => return result,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() { continue; }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        let board_toml = path.join("board.toml");
        if !board_toml.exists() { continue; }

        let mut variants = vec![];
        let variants_dir = path.join("variants");
        if variants_dir.is_dir() {
            for ve in std::fs::read_dir(&variants_dir).into_iter().flatten().flatten() {
                let vp = ve.path();
                if vp.extension().and_then(|e| e.to_str()) == Some("toml") {
                    if let Some(stem) = vp.file_stem().and_then(|s| s.to_str()) {
                        variants.push(stem.to_string());
                    }
                }
            }
        }
        variants.sort();
        result.push((name, variants));
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn load_board_no_variants() {
        let tmp = TempDir::new().unwrap();
        write_file(
            &tmp.path().join("myboard").join("board.toml"),
            "[board]\nname = \"myboard\"\nsoc = \"rk3588\"\n",
        );
        let cfg = load_board_config(tmp.path(), "myboard", None).unwrap();
        assert_eq!(cfg.board_name, "myboard");
        assert!(cfg.variant_name.is_none());
    }

    #[test]
    fn load_board_with_variant() {
        let tmp = TempDir::new().unwrap();
        write_file(
            &tmp.path().join("orangepi5").join("board.toml"),
            "[board]\nname = \"orangepi5\"\nsoc_family = \"rockchip64\"\n\n[variants]\navailable = [\"plus\", \"base\"]\n",
        );
        write_file(
            &tmp.path().join("orangepi5").join("variants").join("plus.toml"),
            "[variant]\nname = \"plus\"\nsoc = \"rk3588\"\n",
        );
        let cfg = load_board_config(tmp.path(), "orangepi5", Some("plus")).unwrap();
        assert_eq!(cfg.variant_name, Some("plus".to_string()));
        // board.name must be preserved
        let name = cfg.value["board"]["name"].as_str().unwrap();
        assert_eq!(name, "orangepi5");
    }

    #[test]
    fn load_board_invalid_variant_errors() {
        let tmp = TempDir::new().unwrap();
        write_file(
            &tmp.path().join("board").join("board.toml"),
            "[board]\nname = \"board\"\n[variants]\navailable = [\"a\"]\n",
        );
        write_file(
            &tmp.path().join("board").join("variants").join("a.toml"),
            "[variant]\nname = \"a\"\n",
        );
        assert!(load_board_config(tmp.path(), "board", Some("nonexistent")).is_err());
    }
}