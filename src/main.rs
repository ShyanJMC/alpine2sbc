mod action;
mod alpine;
mod alpine_edge;
mod board;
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
    },
    /// Build or fetch only the kernel (phases 1-3)
    Kernel {
        /// Delete existing chroot and start from scratch
        #[arg(short = 'd', long)]
        delete_chroot: bool,
    },
    /// Publish previously built artifacts to a remote
    Publish,
    /// List available board definitions
    ListBoards,
    /// Validate config.toml without building anything
    Validate,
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
        Some(Commands::Build { delete_chroot }) => cmd_build(cli, delete_chroot),
        Some(Commands::Kernel { delete_chroot }) => cmd_kernel(cli, delete_chroot),
        Some(Commands::Publish) => cmd_publish(cli),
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
    let _board = GenericBoard::load(&boards_dir, &config.image.board)?;

    check_host_deps()?;
    println!("Config valid. All host dependencies present.");
    Ok(())
}

// ── build ─────────────────────────────────────────────────────────────────────

fn cmd_build(cli: Cli, delete_chroot: bool) -> Result<()> {
    cmd::init_logs()?;

    // Phase 1: Validate
    info!("[1/7] VALIDATE");
    let config = load_config(&cli.config)
        .with_context(|| format!("Cannot load config: {}", cli.config.display()))?;
    validate_config(&config)?;

    let boards_dir = find_boards_dir();
    let board = GenericBoard::load(&boards_dir, &config.image.board)?;
    check_host_deps()?;

    // Phase 2: Prepare workdir
    info!("[2/7] PREPARE — workdir: {}", cli.workdir.display());
    if cli.clean && cli.workdir.exists() {
        info!("--clean: removing {}", cli.workdir.display());
        std::fs::remove_dir_all(&cli.workdir)
            .with_context(|| format!("Failed to clean workdir: {}", cli.workdir.display()))?;
    }
    let dl_dir = cli.workdir.join("download");
    std::fs::create_dir_all(&dl_dir).context("Failed to create download/")?;
    std::fs::create_dir_all(cli.workdir.join("output")).context("Failed to create output/")?;

    let alpine_version = &config.image.alpine_version;
    let arch = board.arch();
    let extra_repos = config.packages.repository_urls();

    info!("[2/7] PREPARE — downloading Alpine {} minirootfs", alpine_version);
    let minirootfs = alpine::download_minirootfs(&dl_dir, alpine_version, arch.alpine_arch())?;

    // Download prebuilt U-Boot early to fail fast before the long kernel build.
    // Keep the result so Phase 4 reuses it without a redundant second call.
    let prefetched_uboot = if is_uboot_prebuilt(&config, &board) {
        info!("[2/7] PREPARE — downloading U-Boot prebuilt (fail-fast preflight)");
        Some(uboot::prepare_uboot(
            &cli.workdir,
            &config,
            &board,
            &minirootfs,
            alpine_version,
            &extra_repos,
        )?)
    } else {
        None
    };

    // Phase 3: Kernel
    let kernel_artifacts = kernel::prepare_kernel(
        &cli.workdir,
        &config,
        &board,
        &minirootfs,
        alpine_version,
        &extra_repos,
        delete_chroot,
    )?;

    // Phase 4: U-Boot (reuse prefetched blob for prebuilt; build if mode=build)
    let uboot_blobs = match prefetched_uboot {
        Some(blobs) => {
            info!("[4/7] UBOOT — using prefetched prebuilt");
            blobs
        }
        None => uboot::prepare_uboot(
            &cli.workdir,
            &config,
            &board,
            &minirootfs,
            alpine_version,
            &extra_repos,
        )?,
    };

    // Phase 5: Rootfs
    let rootfs_dir = rootfs::assemble_rootfs(
        &cli.workdir,
        &config,
        &board,
        &kernel_artifacts,
        &minirootfs,
        alpine_version,
    )?;

    // Phase 6: Image
    let image_path = image::create_image(
        &cli.workdir,
        &config,
        &board,
        &rootfs_dir,
        &uboot_blobs,
    )?;

    // Phase 7: Publish (optional)
    publish::publish(&config, &image_path)?;

    println!("Build complete: {}", image_path.display());
    Ok(())
}

// ── kernel (standalone) ───────────────────────────────────────────────────────

fn cmd_kernel(cli: Cli, delete_chroot: bool) -> Result<()> {
    cmd::init_logs()?;

    info!("[1/7] VALIDATE");
    let config = load_config(&cli.config)?;
    validate_config(&config)?;
    let boards_dir = find_boards_dir();
    let board = GenericBoard::load(&boards_dir, &config.image.board)?;
    check_host_deps()?;

    info!("[2/7] PREPARE");
    let dl_dir = cli.workdir.join("download");
    std::fs::create_dir_all(&dl_dir)?;
    let alpine_version = &config.image.alpine_version;
    let arch = board.arch();
    let extra_repos = config.packages.repository_urls();
    let minirootfs = alpine::download_minirootfs(&dl_dir, alpine_version, arch.alpine_arch())?;

    let artifacts = kernel::prepare_kernel(
        &cli.workdir,
        &config,
        &board,
        &minirootfs,
        alpine_version,
        &extra_repos,
        delete_chroot,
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
