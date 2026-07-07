// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// Compute SHA-256 hex digest of a file.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open for checksum: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).with_context(|| format!("Read error: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Verify a file matches `expected` SHA-256 (with or without `sha256:` prefix).
pub fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    let expected = expected.trim_start_matches("sha256:").trim();
    let actual = sha256_file(path)?;
    if actual != expected {
        bail!(
            "SHA-256 mismatch for {}\n  expected: {}\n  actual:   {}",
            path.display(),
            expected,
            actual
        );
    }
    Ok(())
}

/// Parse a `.sha256` file produced by `sha256sum`. Returns the hex digest.
/// Format: `<hex>  <filename>` or `<hex> *<filename>`
pub fn parse_sha256_file(content: &str) -> Option<String> {
    content
        .lines()
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .and_then(|l| l.split_whitespace().next())
        .map(|s| s.to_string())
}
