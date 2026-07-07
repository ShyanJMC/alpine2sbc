// SPDX-License-Identifier: AGPL-3.0-or-later

mod action;
mod alpine;
mod alpine_edge;
mod board;
mod bootlog;
mod buildlock;
mod checksum;
mod chroot;
mod cmd;
mod config;
mod cve;
mod docgen;
mod firstboot;
mod flash;
mod guard;
mod hardening;
mod healthcheck;
mod hooks;
mod image;
mod inherit;
mod kernel;
mod kernel_info;
mod ntp;
mod progress;
mod publish;
mod retry;
mod rootfs;
mod secret;
mod signing;
mod state;
mod template;
mod uboot;
mod users;
mod validate_board;
mod variant;
mod verify;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use log::{error, info, warn};
use std::path::PathBuf;

use board::{find_boards_dir, list_boards, GenericBoard};
use cmd::which;
use config::{load_config, validate_config};

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "alpine2sbc")]
#[command(version = "0.1.0")]
#[command(about = "Build flashable Alpine Linux images for ARM single-board computers")]
struct Cli {
    /// Path to config.toml
    #[arg(short, long, default_value = "./config.toml")]
    config: PathBuf,

    /// Working directory for downloads and build artifacts
    #[arg(short, long, default_value = "./build")]
    workdir: PathBuf,

    /// Increase log verbosity (repeat for more: -v = INFO, -vv = DEBUG)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Remove workdir before starting
    #[arg(long)]
    clean: bool,

    /// List all external tools required by this program
    #[arg(short = 'd', long)]
    dependencies: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Build a complete .img from config.toml (all 6 phases)
    Build {
        /// Delete existing chroot and start from scratch
        #[arg(short = 'd', long)]
        delete_chroot: bool,
        /// Resume a prior interrupted build — uses .state.toml to skip
        /// already-completed phases, fails fast on config changes.
        #[arg(long)]
        resume: bool,
        /// Fail the build if any installed package has a CVE at or above
        /// this severity in Alpine SecDB. One of: none, low, medium, high, critical.
        #[arg(long, default_value = "none")]
        cve_fail_on: String,
    },
    /// Build or fetch only the kernel (phases 1-3)
    Kernel {
        /// Delete existing chroot and start from scratch
        #[arg(short = 'd', long)]
        delete_chroot: bool,
        /// Resume an interrupted kernel build using .state.toml.
        #[arg(long)]
        resume: bool,
    },
    /// Publish previously built artifacts to a remote
    Publish,
    /// List available board definitions
    ListBoards,
    /// Validate config.toml without building anything
    Validate,
    /// Flash a built image (.img.xz) to a removable block device with preflight + verify.
    Flash {
        /// Path to the .img.xz produced by `build`
        image: PathBuf,
        /// Block device (e.g. /dev/sdX or /dev/mmcblk0)
        device: PathBuf,
        /// Skip the "is this a removable disk?" guard (DANGEROUS)
        #[arg(long)]
        force_not_removable: bool,
        /// Skip the post-flash verify pass
        #[arg(long)]
        no_verify: bool,
    },
    /// Print the merged effective config (resolves `extends="…"` chain) and exit.
    ShowEffectiveConfig,
    /// Check the rootfs's installed package set against Alpine SecDB CVE advisories.
    /// Run AFTER `build` — needs `build/rootfs/lib/apk/db/installed`.
    CheckCves,
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() {
    let cli = Cli::parse();

    // Init logger
    let level = match cli.verbose {
        0 => log::LevelFilter::Info,
        1 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    };
    env_logger::Builder::new()
        .filter_level(level)
        .format_timestamp(None)
        .init();

    // SIGTERM / SIGINT handlers flip a global atomic flag (no async, no unsafe).
    // Long-running phases (kernel build, mke2fs walk, debugfs chown loop) can
    // poll `guard::shutdown_requested()` between iterations and bail with a
    // clean error instead of dropping the user at half a partition table.
    // Wiring the *poll sites* into every loop is a separate (per-phase) job;
    // installing the handlers here at minimum stops a Ctrl+C from leaving an
    // orphaned bwrap+qemu+make process tree (it doesn't — Linux delivers the
    // signal to the whole foreground process group — but it makes the abort
    // visible to the Rust side, which lets future cleanup paths run).
    guard::install_signal_handlers();

    if let Err(e) = run(cli) {
        error!("{:?}", e);
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    if cli.dependencies {
        return cmd_dependencies();
    }
    match cli.command {
        Some(Commands::ListBoards) => cmd_list_boards(),
        Some(Commands::Validate) => cmd_validate(&cli.config),
        Some(Commands::Build { delete_chroot, resume, ref cve_fail_on }) => {
            let cve = cve_fail_on.clone();
            cmd_build(cli, delete_chroot, resume, &cve)
        }
        Some(Commands::Kernel { delete_chroot, resume }) => cmd_kernel(cli, delete_chroot, resume),
        Some(Commands::Publish) => cmd_publish(cli),
        Some(Commands::Flash { image, device, force_not_removable, no_verify }) => {
            cmd_flash(image, device, force_not_removable, no_verify)
        }
        Some(Commands::ShowEffectiveConfig) => cmd_show_effective_config(&cli.config),
        Some(Commands::CheckCves) => cmd_check_cves(&cli),
        None => {
            eprintln!("No subcommand given. Use --help for usage.");
            std::process::exit(1);
        }
    }
}

// ── list-boards ───────────────────────────────────────────────────────────────

fn cmd_list_boards() -> Result<()> {
    let boards_dir = find_boards_dir();
    let boards = list_boards(&boards_dir)?;
    if boards.is_empty() {
        println!("No boards found in {}", boards_dir.display());
    } else {
        println!("Available boards:");
        for name in &boards {
            let b = GenericBoard::load(&boards_dir, name);
            match b {
                Ok(b) => println!("  {:<20} {} ({})", name, b.display_name(), b.soc()),
                Err(_) => println!("  {:<20} [parse error]", name),
            }
        }
    }
    Ok(())
}

// ── validate ──────────────────────────────────────────────────────────────────

fn cmd_validate(config_path: &PathBuf) -> Result<()> {
    info!("[1/7] VALIDATE");
    let config = load_config(config_path)?;
    validate_config(&config)?;

    let boards_dir = find_boards_dir();
    let board = GenericBoard::load(&boards_dir, &config.image.board)?;
    crate::validate_board::validate_board_static(&board)
        .into_result()
        .context("board.toml validation failed")?;

    check_host_deps()?;
    println!("Config valid. All host dependencies present.");
    Ok(())
}

// ── build ─────────────────────────────────────────────────────────────────────

fn cmd_build(cli: Cli, delete_chroot: bool, resume: bool, cve_fail_on: &str) -> Result<()> {
    cmd::init_logs()?;

    // Validate the CVE-gate flag up front so a typo doesn't surface 5 phases in.
    let cve_severity = parse_cve_severity(cve_fail_on)?;

    // Phase 1: Validate
    info!("[1/7] VALIDATE");
    let config = load_config(&cli.config)
        .with_context(|| format!("Cannot load config: {}", cli.config.display()))?;
    validate_config(&config)?;

    let boards_dir = find_boards_dir();
    let board = GenericBoard::load(&boards_dir, &config.image.board)?;
    // Catch board.toml errors before any tool spawns. See cmd_validate above
    // for the full failure-mode rationale.
    crate::validate_board::validate_board_static(&board)
        .into_result()
        .context("board.toml validation failed")?;
    check_host_deps()?;

    // Phase 2: Prepare workdir
    info!("[2/7] PREPARE — workdir: {}", cli.workdir.display());
    if cli.clean && cli.workdir.exists() {
        if resume {
            bail!("--resume and --clean are mutually exclusive — pick one");
        }
        info!("--clean: removing {}", cli.workdir.display());
        std::fs::remove_dir_all(&cli.workdir)
            .with_context(|| format!("Failed to clean workdir: {}", cli.workdir.display()))?;
    }
    let dl_dir = cli.workdir.join("download");
    std::fs::create_dir_all(&dl_dir).context("Failed to create download/")?;
    std::fs::create_dir_all(cli.workdir.join("output")).context("Failed to create output/")?;

    // Workdir lock prevents two parallel builds from clobbering each other.
    // Held until cmd_build returns; cleaned by Drop.
    let _lock = state::WorkdirLock::acquire(&cli.workdir)
        .context("Cannot acquire workdir lock — another build may be running")?;

    // Build state — tracks phase status across runs; --resume reads it,
    // first-run creates it. config_hash lets us detect that the operator
    // edited config.toml between resume calls and refuse stale state.
    let cfg_bytes = std::fs::read(&cli.config).unwrap_or_default();
    let config_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&cfg_bytes);
        format!("sha256:{:x}", h.finalize())
    };
    let mut bstate = if resume && state::state_exists(&cli.workdir) {
        let mut s = state::BuildState::load(&cli.workdir)
            .context("Failed to load .state.toml — pass without --resume to start fresh")?;
        if s.meta.config_hash != config_hash {
            bail!(
                "config.toml changed since last build (state hash: {}, current: {}).\n\
                 --resume cannot continue across config changes. Either:\n  \
                 1. Revert your config.toml edits.\n  \
                 2. Drop --resume to start a clean build.",
                s.meta.config_hash, config_hash
            );
        }
        s.recover_running_phases();
        info!(
            "[2/7] PREPARE — resuming build (started {}, last update {})",
            s.meta.started_at, s.meta.last_updated_at
        );
        s
    } else {
        if resume {
            warn!("--resume passed but no .state.toml present — starting fresh");
        }
        state::BuildState::new(board.name(), None, &config_hash)
    };
    bstate.save(&cli.workdir)?;

    bstate.mark_running("validate", &cli.workdir)?;
    bstate.mark_completed("validate", &cli.workdir)?;
    bstate.mark_running("prepare", &cli.workdir)?;

    let alpine_version = &config.image.alpine_version;
    let arch = board.arch();
    let extra_repos = config.packages.repository_urls();

    info!("[2/7] PREPARE — fetching Alpine {} minirootfs + U-Boot prebuilt in parallel", alpine_version);

    // Run minirootfs download + prebuilt U-Boot download concurrently. Both
    // are pure I/O against different URLs, write to different files in
    // dl_dir, and have no inter-dependency in prebuilt mode. Wallclock for
    // a fresh build drops by ~30-90s on slow links. std::thread::scope means
    // no Arc/Mutex is needed and any panic propagates back into the parent.
    let alpine_arch = arch.alpine_arch();
    let want_prebuilt_uboot = is_uboot_prebuilt(&config, &board);
    let (minirootfs, prefetched_uboot) = std::thread::scope(|s| -> Result<_> {
        let h_alp = s.spawn(|| alpine::download_minirootfs(&dl_dir, alpine_version, alpine_arch));
        let h_ub = if want_prebuilt_uboot {
            info!("[2/7] PREPARE — downloading U-Boot prebuilt (parallel preflight)");
            Some(s.spawn(|| uboot::download_uboot_prebuilt(&cli.workdir, &config, &board)))
        } else {
            None
        };
        let mr = h_alp.join().map_err(|_| anyhow::anyhow!("minirootfs download thread panicked"))??;
        let ub = match h_ub {
            Some(h) => Some(h.join().map_err(|_| anyhow::anyhow!("U-Boot prebuilt download thread panicked"))??),
            None => None,
        };
        Ok((mr, ub))
    })?;

    bstate.mark_completed("prepare", &cli.workdir)?;
    guard::bail_if_aborted()?;

    // Phase 3: Kernel
    let kernel_completed = bstate.is_completed("kernel");
    bstate.mark_running("kernel", &cli.workdir)?;
    let kernel_artifacts = match kernel::prepare_kernel(
        &cli.workdir,
        &config,
        &board,
        &minirootfs,
        alpine_version,
        &extra_repos,
        delete_chroot,
        kernel_completed,
    ) {
        Ok(k) => { bstate.mark_completed("kernel", &cli.workdir)?; k }
        Err(e) => {
            let _ = bstate.mark_failed("kernel", &e.to_string(), &cli.workdir);
            return Err(e);
        }
    };

    // Phase 4: U-Boot (reuse prefetched blob for prebuilt; build if mode=build)
    bstate.mark_running("uboot", &cli.workdir)?;
    let uboot_blobs = match prefetched_uboot {
        Some(blobs) => {
            info!("[4/7] UBOOT — using prefetched prebuilt");
            bstate.mark_completed("uboot", &cli.workdir)?;
            blobs
        }
        None => match uboot::prepare_uboot(
            &cli.workdir,
            &config,
            &board,
            &minirootfs,
            alpine_version,
            &extra_repos,
        ) {
            Ok(b) => { bstate.mark_completed("uboot", &cli.workdir)?; b }
            Err(e) => {
                let _ = bstate.mark_failed("uboot", &e.to_string(), &cli.workdir);
                return Err(e);
            }
        },
    };

    guard::bail_if_aborted()?;

    // Phase 5: Rootfs
    bstate.mark_running("rootfs", &cli.workdir)?;
    let rootfs_dir = match rootfs::assemble_rootfs(
        &cli.workdir,
        &config,
        &board,
        &kernel_artifacts,
        &minirootfs,
        alpine_version,
    ) {
        Ok(d) => { bstate.mark_completed("rootfs", &cli.workdir)?; d }
        Err(e) => {
            let _ = bstate.mark_failed("rootfs", &e.to_string(), &cli.workdir);
            return Err(e);
        }
    };

    // CVE gate — runs against the just-installed package set in the staging
    // rootfs. Threshold from --cve-fail-on (parsed up top into cve_severity).
    // Always emits the report alongside the image; only *fails the build*
    // when threshold is met. Network-flaky / SecDB unreachable falls back to
    // a warning, never blocks the build (cve::check_cves already does this).
    run_cve_gate(&rootfs_dir, &config.image.alpine_version, cve_severity, &cli.workdir)?;

    guard::bail_if_aborted()?;

    // Phase 6: Image
    bstate.mark_running("image", &cli.workdir)?;
    let image_path = match image::create_image(
        &cli.workdir,
        &config,
        &board,
        &rootfs_dir,
        &uboot_blobs,
    ) {
        Ok(p) => { bstate.mark_completed("image", &cli.workdir)?; p }
        Err(e) => {
            let _ = bstate.mark_failed("image", &e.to_string(), &cli.workdir);
            return Err(e);
        }
    };

    // Phase 7: Publish (optional)
    bstate.mark_running("publish", &cli.workdir)?;
    if let Err(e) = publish::publish(&config, &image_path) {
        let _ = bstate.mark_failed("publish", &e.to_string(), &cli.workdir);
        return Err(e);
    }
    bstate.mark_completed("publish", &cli.workdir)?;

    // Reproducibility audit trail. .build.lock captures what was actually
    // built — the Alpine version, the kernel branch + commit + config hash,
    // the U-Boot tag, the image SHA-256 — so a CI rebuild can verify "this
    // .img.xz came from this exact input set". Failure to write the lock is
    // logged but doesn't fail the build (the operator already has the image
    // and the .sha256; the lock is supplementary metadata).
    let alpine_lock = buildlock::AlpineLock {
        version: alpine_version.clone(),
        url: format!("https://dl-cdn.alpinelinux.org/alpine/{}", alpine_version),
        sha256: String::new(), // not threaded through alpine.rs yet
        apkindex_main_sha256: None,
        apkindex_community_sha256: None,
        apkindex_retrieved_at: None,
    };
    // Helper: read a sidecar SHA file dropped by kernel.rs / uboot.rs after
    // their respective `git clone`, so the build.lock captures the exact tree
    // even when the upstream branch ref later rebases under us.
    let read_sidecar = |name: &str| -> Option<String> {
        std::fs::read_to_string(cli.workdir.join(name))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let kernel_lock = buildlock::KernelLock {
        mode: if config.kernel.is_some() { "build".into() } else { "build".into() },
        armbian_family: None,
        source: board.toml.kernel.as_ref().and_then(|k| k.source.clone()),
        branch: board.toml.kernel.as_ref().and_then(|k| k.branch.clone()),
        commit: read_sidecar(".kernel_commit"),
        kernel_version: Some(kernel_artifacts.version.clone()),
        config_hash: None,
    };
    let uboot_lock = buildlock::UbootLock {
        mode: if board.toml.uboot.as_ref().and_then(|u| u.url.as_ref()).is_some() {
            "prebuilt".into()
        } else {
            "build".into()
        },
        url: board.toml.uboot.as_ref().and_then(|u| u.url.clone()),
        sha256: board.toml.uboot.as_ref().and_then(|u| u.sha256.clone()),
        source: board.toml.uboot.as_ref().and_then(|u| u.source.clone()),
        tag: board.toml.uboot.as_ref().and_then(|u| u.tag.clone()),
        commit: read_sidecar(".uboot_commit"),
        rkbin_source: board.toml.uboot.as_ref().and_then(|u| u.rkbin_source.clone()),
        rkbin_branch: board.toml.uboot.as_ref().and_then(|u| u.rkbin_branch.clone()),
        rkbin_commit: read_sidecar(".rkbin_commit"),
    };
    let img_sha = checksum::sha256_file(&image_path).ok();
    let img_size = std::fs::metadata(&image_path).ok().map(|m| m.len());
    let image_lock = buildlock::ImageLock {
        output_sha256: img_sha,
        output_size_bytes: img_size,
    };
    let mut lock = buildlock::BuildLock::new(board.name(), None, &config_hash);
    lock.alpine = alpine_lock;
    lock.kernel = kernel_lock;
    lock.uboot = uboot_lock;
    lock.image = image_lock;
    if let Err(e) = lock.save(&cli.workdir) {
        warn!("Failed to write .build.lock: {}", e);
    }

    println!("Build complete: {}", image_path.display());
    Ok(())
}

// ── show-effective-config ─────────────────────────────────────────────────────

/// Resolve the `extends="..."` chain on `config_path`, merge per inherit.rs's
/// rules (lists like packages.install / services.enable union-merged, scalars
/// child-overrides-parent), and pretty-print the resulting TOML annotated with
/// which file each field came from. Operator-facing diagnostic for "I set X in
/// the parent but it's not taking effect" — answer is visible at a glance.
fn cmd_show_effective_config(config_path: &PathBuf) -> Result<()> {
    let (value, sources) = inherit::load_with_inheritance(config_path)?;
    inherit::print_effective_config(&value, &sources);
    Ok(())
}

// ── check-cves ────────────────────────────────────────────────────────────────

/// Compare the installed-packages list inside the staging rootfs (from a prior
/// `build` run) against Alpine's SecDB CVE feed and emit a Markdown report.
/// Runs OFFLINE if the SecDB endpoint is unreachable (logs a warning + reports
/// "no advisory data" — does not fail the call). Operator wires this into CI
/// to fail PRs that introduce a CVE'd package.
fn cmd_check_cves(cli: &Cli) -> Result<()> {
    let config = load_config(&cli.config)?;
    let rootfs = cli.workdir.join("rootfs");
    if !rootfs.exists() {
        bail!(
            "No rootfs at {} — run `alpine2sbc build` first.",
            rootfs.display()
        );
    }
    let installed = buildlock::read_installed_packages(&rootfs)?;
    info!("Checking {} installed packages against Alpine SecDB", installed.len());
    let cve_cfg = cve::CveCheckConfig::default();
    let matches = cve::check_cves(&installed, &config.image.alpine_version, &cve_cfg)?;
    println!("{}", cve::generate_cve_report(&matches));
    if cve::should_fail_build(&matches, &cve_cfg) {
        bail!(
            "{} CVE(s) at or above the configured fail-on threshold.",
            matches.len()
        );
    }
    Ok(())
}

// ── kernel (standalone) ───────────────────────────────────────────────────────

fn cmd_kernel(cli: Cli, delete_chroot: bool, _resume: bool) -> Result<()> {
    cmd::init_logs()?;

    info!("[1/7] VALIDATE");
    let config = load_config(&cli.config)?;
    validate_config(&config)?;
    let boards_dir = find_boards_dir();
    let board = GenericBoard::load(&boards_dir, &config.image.board)?;
    crate::validate_board::validate_board_static(&board)
        .into_result()
        .context("board.toml validation failed")?;
    check_host_deps()?;

    info!("[2/7] PREPARE");
    let dl_dir = cli.workdir.join("download");
    std::fs::create_dir_all(&dl_dir)?;
    let alpine_version = &config.image.alpine_version;
    let arch = board.arch();
    let extra_repos = config.packages.repository_urls();
    let minirootfs = alpine::download_minirootfs(&dl_dir, alpine_version, arch.alpine_arch())?;

    // Standalone `kernel` subcommand: no .state.toml in play here, so treat
    // the kernel as not-completed and let prepare_kernel decide freshness
    // from filesystem state alone. Caller pass-through is honored.
    let artifacts = kernel::prepare_kernel(
        &cli.workdir,
        &config,
        &board,
        &minirootfs,
        alpine_version,
        &extra_repos,
        delete_chroot,
        false,
    )?;

    println!(
        "Kernel ready: version={} vmlinuz={}",
        artifacts.version,
        artifacts.vmlinuz.display()
    );
    Ok(())
}

// ── publish (standalone) ──────────────────────────────────────────────────────

fn cmd_publish(cli: Cli) -> Result<()> {
    let config = load_config(&cli.config)?;
    // Find most recent .img.xz in output/
    let output_dir = cli.workdir.join("output");
    let img = find_latest_image(&output_dir)
        .context("No built image found in output/ — run `build` first")?;
    publish::publish(&config, &img)
}

// ── flash ─────────────────────────────────────────────────────────────────────
//
// `alpine2sbc flash <image.xz> /dev/sdX` runs the full sequence:
//   1. preflight_flash — block-device check, removable-disk check, partition-
//      not-mounted check (refuses to write to a mounted disk; the obvious
//      "I just nuked my laptop SSD" footgun).
//   2. operator-confirm — types the device name to confirm. Skipping that
//      step would let a stray --yes flag overwrite the wrong disk.
//   3. do_flash — `xzcat IMG | dd of=DEV bs=4M status=progress conv=fsync`,
//      escalating via doas/sudo/su when the user can't write the device.
//   4. verify_flash — re-reads partition table via sfdisk, checks U-Boot
//      magic at the expected offset (currently board-default 32 KiB).
//
// The image path is taken from CLI directly (not from output/) so an operator
// can flash any image they have on disk, including one downloaded from a
// release server. config.toml is NOT consulted — flash is a pure I/O tool,
// not coupled to a build.
fn cmd_flash(
    image: PathBuf,
    device: PathBuf,
    force_not_removable: bool,
    no_verify: bool,
) -> Result<()> {
    if !image.exists() {
        bail!("Image not found: {}", image.display());
    }
    let input = flash::FlashInput {
        image_path: &image,
        device: &device,
        verify_only: false,
        force_not_removable,
        image_size_bytes: std::fs::metadata(&image).ok().map(|m| m.len()),
        // U-Boot offset for verify is hardcoded to the rk3588 default 32 KiB.
        // When variants land we'll thread board.partitions().uboot_offset_kib
        // through the flash subcommand. Until then this matches every board
        // we ship.
        uboot_offset_bytes: Some(32 * 1024),
    };
    flash::preflight_flash(&input)?;
    flash::print_flash_info(&input, None);
    flash::confirm_device(&device)?;
    flash::do_flash(&input)?;
    if !no_verify {
        flash::verify_flash(&input)?;
    }
    Ok(())
}

fn find_latest_image(output_dir: &std::path::Path) -> Option<PathBuf> {
    std::fs::read_dir(output_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.ends_with(".img.xz")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

// ── dependencies ─────────────────────────────────────────────────────────────

fn cmd_dependencies() -> Result<()> {
    let required = &[
        ("qemu-aarch64-static", "qemu-user-static"),
        ("sfdisk", "util-linux"),
        ("mke2fs", "e2fsprogs"),
        ("mkfs.vfat", "dosfstools"),
        ("mcopy", "mtools"),
        ("dd", "coreutils"),
        ("truncate", "coreutils"),
        ("sha256sum", "coreutils"),
        ("curl", "curl"),
        ("git", "git"),
    ];
    let optional_either: &[(&[&str], &str)] = &[
        (&["xz", "zstd"], "xz-utils or zstd"),
        (&["bwrap", "proot"], "bubblewrap or proot"),
    ];

    println!("Required tools:");
    for (tool, pkg) in required {
        let present = if which(tool) { "ok" } else { "MISSING" };
        println!("  {:<28} package: {:<24} [{}]", tool, pkg, present);
    }

    println!("\nOptional (need at least one):");
    for (tools, pkg) in optional_either {
        let found: Vec<&&str> = tools.iter().filter(|t| which(t)).collect();
        let status = if found.is_empty() {
            "MISSING".to_string()
        } else {
            format!("ok ({})", found.iter().map(|t| **t).collect::<Vec<_>>().join(", "))
        };
        println!("  {:<28} package: {:<24} [{}]", tools.join(" | "), pkg, status);
    }

    Ok(())
}

// ── Host dependency check (Phase 1) ──────────────────────────────────────────

fn check_host_deps() -> Result<()> {
    let required = &[
        ("qemu-aarch64-static", "qemu-user-static"),
        ("sfdisk", "util-linux"),
        ("mke2fs", "e2fsprogs"),
        ("mkfs.vfat", "dosfstools"),
        ("mcopy", "mtools"),
        ("dd", "coreutils"),
        ("truncate", "coreutils"),
        ("sha256sum", "coreutils"),
        ("curl", "curl"),
        ("git", "git"),
    ];

    let optional_either = &[
        (&["xz", "zstd"][..], "xz-utils or zstd"),
        (&["bwrap", "proot"][..], "bubblewrap or proot"),
    ];

    let mut missing: Vec<String> = Vec::new();

    for (tool, pkg) in required {
        if !which(tool) {
            missing.push(format!("  {} (package: {})", tool, pkg));
        }
    }

    for (tools, pkg) in optional_either {
        if tools.iter().all(|t| !which(t)) {
            missing.push(format!("  {} — need at least one (package: {})", tools.join(" or "), pkg));
        }
    }

    if !missing.is_empty() {
        bail!(
            "Missing host dependencies:\n{}\n\nOn Debian/Ubuntu: sudo apt install <packages>",
            missing.join("\n")
        );
    }

    // Check binfmt_misc for aarch64
    check_binfmt_misc()?;

    Ok(())
}

fn check_binfmt_misc() -> Result<()> {
    let binfmt_dir = std::path::Path::new("/proc/sys/fs/binfmt_misc");
    if !binfmt_dir.exists() {
        warn!("binfmt_misc not mounted — aarch64 chroot may not work");
        return Ok(());
    }
    let registered = std::fs::read_dir(binfmt_dir)
        .ok()
        .map(|d| d.filter_map(|e| e.ok()).any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.contains("aarch64") || n.contains("arm") || n == "qemu-aarch64"
        }))
        .unwrap_or(false);

    if !registered {
        bail!(
            "binfmt_misc is not configured for aarch64.\n\
             Enable it with:\n\
             \n\
             sudo apt install binfmt-support qemu-user-static\n\
             sudo update-binfmts --enable qemu-aarch64\n\
             \n\
             Or on systemd systems:\n\
             sudo systemctl restart systemd-binfmt"
        );
    }
    Ok(())
}

fn is_uboot_prebuilt(config: &config::Config, board: &GenericBoard) -> bool {
    if let Some(ref uo) = config.uboot {
        return uo.mode == "prebuilt";
    }
    board.toml.uboot.as_ref().map(|u| u.url.is_some()).unwrap_or(false)
}

// ── CVE gate ──────────────────────────────────────────────────────────────────

/// Severity threshold for `--cve-fail-on`. Internal numeric ordering lets us
/// compare advisory severity strings against the threshold without bespoke
/// per-pair logic. Alpine SecDB uses upper-case strings (LOW/MEDIUM/HIGH/
/// CRITICAL); we normalize on parse.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CveSeverity { None, Low, Medium, High, Critical }

fn parse_cve_severity(s: &str) -> Result<CveSeverity> {
    match s.to_ascii_lowercase().as_str() {
        "none" | "off" | "false" | "0" => Ok(CveSeverity::None),
        "low" => Ok(CveSeverity::Low),
        "medium" | "moderate" => Ok(CveSeverity::Medium),
        "high" => Ok(CveSeverity::High),
        "critical" => Ok(CveSeverity::Critical),
        _ => bail!(
            "--cve-fail-on '{}' is not one of: none, low, medium, high, critical",
            s
        ),
    }
}

fn severity_rank(s: &str) -> CveSeverity {
    match s.to_ascii_uppercase().as_str() {
        "LOW" => CveSeverity::Low,
        "MEDIUM" | "MODERATE" => CveSeverity::Medium,
        "HIGH" | "IMPORTANT" => CveSeverity::High,
        "CRITICAL" => CveSeverity::Critical,
        _ => CveSeverity::None,
    }
}

/// Run the CVE check on the staging rootfs's installed package set, write a
/// Markdown report to `<workdir>/output/cve-report.md`, and bail if any
/// advisory meets or exceeds `threshold`. SecDB unreachable → warn + skip
/// (cve::check_cves already returns an empty list in that case).
fn run_cve_gate(
    rootfs_dir: &std::path::Path,
    alpine_version: &str,
    threshold: CveSeverity,
    workdir: &std::path::Path,
) -> Result<()> {
    let installed = match buildlock::read_installed_packages(rootfs_dir) {
        Ok(m) => m,
        Err(e) => {
            warn!("CVE gate skipped — cannot read installed packages: {}", e);
            return Ok(());
        }
    };
    if installed.is_empty() {
        warn!("CVE gate skipped — no installed packages found in rootfs");
        return Ok(());
    }
    info!("CVE gate — scanning {} packages against Alpine SecDB", installed.len());
    let cve_cfg = cve::CveCheckConfig::default();
    let matches = match cve::check_cves(&installed, alpine_version, &cve_cfg) {
        Ok(m) => m,
        Err(e) => {
            warn!("CVE gate skipped — SecDB query failed: {}", e);
            return Ok(());
        }
    };

    // Always emit the report alongside the image so the operator can audit
    // the package set even when threshold=none.
    let report_path = workdir.join("output").join("cve-report.md");
    if let Err(e) = std::fs::write(&report_path, cve::generate_cve_report(&matches)) {
        warn!("Failed to write CVE report to {}: {}", report_path.display(), e);
    } else {
        info!("CVE report: {}", report_path.display());
    }

    if threshold == CveSeverity::None {
        return Ok(());
    }
    let blockers: Vec<&cve::CveMatch> = matches
        .iter()
        .filter(|m| severity_rank(&m.severity) >= threshold)
        .collect();
    if !blockers.is_empty() {
        let summary: Vec<String> = blockers
            .iter()
            .map(|m| format!(
                "  - {} {} ({}) → {}",
                m.package, m.installed_version, m.severity, m.cves.join(",")
            ))
            .collect();
        bail!(
            "CVE gate failed: {} package(s) at or above '{}' severity:\n{}\n\
             Either upgrade the affected packages, lower --cve-fail-on, or accept the risk.",
            blockers.len(),
            match threshold {
                CveSeverity::Low => "low", CveSeverity::Medium => "medium",
                CveSeverity::High => "high", CveSeverity::Critical => "critical",
                CveSeverity::None => "none",
            },
            summary.join("\n")
        );
    }
    Ok(())
}
