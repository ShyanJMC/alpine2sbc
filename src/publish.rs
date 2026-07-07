// SPDX-License-Identifier: AGPL-3.0-or-later

use anyhow::{bail, Context, Result};
use log::info;
use std::path::Path;

use crate::cmd::run_streaming;
use crate::config::{Config, PublishConfig};

/// Phase 7 (optional): publish image + sha256 to a remote.
pub fn publish(config: &Config, image_path: &Path) -> Result<()> {
    let pub_cfg = match &config.publish {
        Some(p) => p,
        None => {
            info!("[7/7] PUBLISH — no [publish] section; skipping");
            return Ok(());
        }
    };

    let sha_path_str = format!("{}.sha256", image_path.display());
    let sha_path = Path::new(&sha_path_str);
    info!("[7/7] PUBLISH — method: {}", pub_cfg.method);

    match pub_cfg.method.as_str() {
        "github" => publish_github(pub_cfg, config, image_path, sha_path),
        "rsync" => publish_rsync(pub_cfg, image_path, sha_path),
        "s3" => publish_s3(pub_cfg, image_path, sha_path),
        "local" => publish_local(pub_cfg, image_path, sha_path),
        other => bail!("Unknown publish method: '{}'", other),
    }
}

// ── GitHub Releases ───────────────────────────────────────────────────────────

fn publish_github(pub_cfg: &PublishConfig, config: &Config, image: &Path, sha: &Path) -> Result<()> {
    let gh = pub_cfg.github.as_ref().context("publish.method=github but [publish.github] is missing")?;
    let token = std::env::var(&gh.token_env)
        .with_context(|| format!("Env var '{}' not set — GitHub token required", gh.token_env))?;

    let date = std::process::Command::new("date")
        .arg("+%Y%m%d")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "19700101".into());

    let tag = gh.tag_pattern
        .replace("{board}", &config.image.board)
        .replace("{version}", &config.image.alpine_version)
        .replace("{date}", &date);

    info!("Creating GitHub release {} on {}", tag, gh.repo);

    // Create release via gh CLI (simpler than raw API with curl)
    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let sha_str = sha.to_str().unwrap_or("");

    let gh_cmd = format!(
        "GITHUB_TOKEN={token} gh release create {tag} \
         --repo {repo} \
         --title '{tag}' \
         --notes 'Alpine Linux SBC image for {board}' \
         '{img}' '{sha}'",
        token = token,
        tag = tag,
        repo = gh.repo,
        board = config.image.board,
        img = img_str,
        sha = sha_str,
    );

    run_streaming("sh", &["-c", gh_cmd.as_str()], None)
        .context("GitHub release upload failed")?;

    info!("Published to GitHub: {}/{}/releases/tag/{}", "https://github.com", gh.repo, tag);
    Ok(())
}

// ── rsync ─────────────────────────────────────────────────────────────────────

fn publish_rsync(pub_cfg: &PublishConfig, image: &Path, sha: &Path) -> Result<()> {
    let rsync = pub_cfg.rsync.as_ref().context("publish.method=rsync but [publish.rsync] is missing")?;

    let img_str = image.to_str().context("Non-UTF8 image path")?;
    let sha_str = sha.to_str().unwrap_or("");
    run_streaming(
        "rsync",
        &["-avz", "--progress", img_str, sha_str, rsync.dest.as_str()],
        None,
    )
    .context("rsync publish failed")?;

    info!("Published via rsync to: {}", rsync.dest);
    Ok(())
}

// ── S3 ────────────────────────────────────────────────────────────────────────

fn publish_s3(pub_cfg: &PublishConfig, image: &Path, sha: &Path) -> Result<()> {
    let s3 = pub_cfg.s3.as_ref().context("publish.method=s3 but [publish.s3] is missing")?;
    let prefix = s3.prefix.as_deref().unwrap_or("");

    for file in [image, sha] {
        let key = format!(
            "s3://{}/{}{}",
            s3.bucket,
            prefix,
            file.file_name().unwrap().to_string_lossy()
        );
        let file_str = file.to_str().context("Non-UTF8 path")?;
        run_streaming(
            "aws",
            &["s3", "cp", file_str, key.as_str(), "--region", s3.region.as_str()],
            None,
        )
        .with_context(|| format!("aws s3 cp failed for: {}", file.display()))?;
    }

    info!("Published to s3://{}/{}", s3.bucket, prefix);
    Ok(())
}

// ── Local copy ────────────────────────────────────────────────────────────────

fn publish_local(pub_cfg: &PublishConfig, image: &Path, sha: &Path) -> Result<()> {
    let local = pub_cfg.local.as_ref().context("publish.method=local but [publish.local] is missing")?;
    let dest = Path::new(&local.path);
    std::fs::create_dir_all(dest)
        .with_context(|| format!("Cannot create local output dir: {}", dest.display()))?;

    for file in [image, sha] {
        if !file.exists() { continue; }
        let dst = dest.join(file.file_name().unwrap());
        std::fs::copy(file, &dst)
            .with_context(|| format!("Cannot copy {} -> {}", file.display(), dst.display()))?;
    }

    info!("Published to local path: {}", dest.display());
    Ok(())
}
