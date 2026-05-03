# alpine2sbc — Implementation Notes

## Status: end-to-end build verified on Orange Pi 5 Plus — `cargo check` 0 errors / 0 warnings

Release binary at `/home/shyanjmc/tmpdir/a2sbc-target/release/alpine2sbc`.

## Always use these env vars for Cargo commands

```
TMPDIR=/home/shyanjmc/tmpdir CARGO_TARGET_DIR=/home/shyanjmc/tmpdir/a2sbc-target cargo <cmd>
```

## Pipeline phase status

| Phase | Status |
|---|---|
| 1 — validate | Works — config + deep `board.toml` static validation (validate_board_static) |
| 2 — prepare (Alpine edge download) | Works |
| 3 — kernel build (`make` direct) | Works — kernel compiles fully; podman kconfig audit fires after fragment apply |
| 4 — uboot (RK3588) | Works — idbloader + u-boot.itb produced via the documented PYLIBFDT / pkg_resources / pyelftools flow |
| 5 — rootfs | Works — verified end-to-end; `verify_rootfs` runs at phase end |
| 6 — image | Works — mke2fs `-b 1024` lock + bbsuid mode patch + debugfs root-chown applied; `verify_image` runs after `write_bootloader` |
| 7 — publish | Stub (placeholder) |

## Source files

| File | Description |
|---|---|
| `src/action.rs` | Action/Phase dry-run abstraction; `ActionExecutor`, plan + summary printing |
| `src/alpine.rs` | Alpine minirootfs download; edge support via `latest-releases.yaml` |
| `src/alpine_edge.rs` | `validate_alpine_version()`, `fetch_latest_minirootfs()`, `fetch_and_pin_apkindex()`, `verify_apkindex_snapshot()` |
| `src/board.rs` | `GenericBoard` loader; falls back to `boot/board.toml`; default Rockchip partition layout |
| `src/buildlock.rs` | `BuildLock` — `.build.lock` reproducibility file; `hash_kernel_config()`, `parse_apk_installed()`, `validate_locked_mode()` |
| `src/checksum.rs` | SHA-256 verification helpers |
| `src/chroot.rs` | bwrap + proot chroot runner; `resolv.conf` bind-mounted; `TMPDIR` unset inside chroot |
| `src/cmd.rs` | `run()` — captures output, logs command, prints last 50 stderr lines on failure; `which()`. File-loggers funnel through `secret::redact_log_line` so shadow hashes (`$6$…`), API tokens (`ghp_*`/`AKIA*`), `Authorization:` headers, and OpenSSH/RSA private-key blocks are redacted before reaching `logs/info.log` and `logs/error.log`. |
| `src/config.rs` | `Config` struct, `load_config()`, `validate_config()` |
| `src/cve.rs` | Alpine SecDB feed fetch; `check_cves()`, `generate_cve_report()`, `should_fail_build()` |
| `src/docgen.rs` | `generate_build_doc()` — full Markdown build report; `generate_index()` — image index table |
| `src/firstboot.rs` | OpenRC service + shell script generation for first-boot actions (rootfs expand, SSH key regen, machine-id). `mirror()` helper snapshots `/var/log/firstboot.log` to `/boot/firstboot.log` (FAT, readable from any OS via SD reader) at every checkpoint. |
| `src/flash.rs` | `preflight_flash()` (removable check, not-mounted check), `do_flash()` (xzcat\|dd), `verify_flash()` (sfdisk + U-Boot magic accepting `RKSD/RKBO/RKNS/RK35`). WIRED via the `flash` CLI subcommand. |
| `src/guard.rs` | RAII guards: `TempDir`, `TempFile`, `ChrootEnv`, `ImageFile`; signal handlers via `OnceLock<Arc<AtomicBool>>` |
| `src/hardening.rs` | `generate_sshd_config()` (UNWIRED — rootfs.rs writes its own hardened sshd config inline), `generate_sysctl_security()` (WIRED), `generate_sysctl_containers()` (WIRED, gated on podman), `generate_nftables()` (WIRED, gated on `nftables` package), `generate_doas_conf()` (UNWIRED), `generate_login_defs()` + `generate_issue()` (WIRED), `check_podman_kernel_features()` (WIRED in kernel.rs), `generate_subuid_subgid()` (WIRED, gated on podman). |
| `src/healthcheck.rs` | `build_health_check_script()` — generates sh script run in chroot; `parse_health_output()` |
| `src/hooks.rs` | 9 hook types; `run_host_hook()`, `run_chroot_hook()`, `validate_hooks()` |
| `src/image.rs` | `create_image()` — partition + populate raw .img; `patch_unreadable_files()` + `debugfs` ext4 mode + root-chown fix; vfat boot via `mcopy` with hard preflight on missing kernel/initramfs/extlinux/DTB; U-Boot blob `dd`; `verify_image` runs before xz; `xz -9 -T0 -k`; SHA-256 + minisign signing if key configured; emits `<image>.xz.md` Markdown summary alongside `.sha256`. |
| `src/inherit.rs` | Single-level config inheritance (`extends = "..."`); `load_with_inheritance()`, `print_effective_config()` |
| `src/kernel.rs` | `prepare_kernel()` — build via `make ARCH=arm64` directly (no abuild); git clone on host |
| `src/kernel_info.rs` | `KernelInfoFile` — Armbian kernel family JSON; `resolve_kernel_family()`, `parse_armbian_conf()`, `parse_kernel_version()`, `fetch_head_commit()` |
| `src/main.rs` | CLI entry; subcommands: `build`, `kernel`, `publish`, `list-boards`, `validate`, `flash`. Runs `validate_board_static` after every `GenericBoard::load`. |
| `src/progress.rs` | `KernelProgress` (indicatif progress bar, `parse_make_percent()`, `summarize_make_line()`); `Watchdog`; `DiskMonitor`; `PhaseBar`; `notify_completion()` |
| `src/publish.rs` | Placeholder — phase 7 publish |
| `src/retry.rs` | Exponential backoff + jitter (no rand crate — `SystemTime.subsec_nanos() XOR` trick); `is_permanent_error()` |
| `src/rootfs.rs` | Phase 5 rootfs assembly: extract minirootfs, install kernel + DTBs + modules, render extlinux.conf via wrapper that owns `DEFAULT/PROMPT/TIMEOUT/LABEL` scaffolding, configure system files, run `apk add` + `apk doas/sudo` in chroot, reapply baselayout files, create user, lock root, write `/etc/subuid` + `/etc/subgid` for podman, drop `/etc/sysctl.d/99-sbc-builder-{security,containers}.conf`, write `/etc/login.defs` + `/etc/issue` + hardened `/etc/ssh/sshd_config` + `/etc/nftables.nft` + `/etc/conf.d/nftables`, install firstboot service, write custom `/etc/mkinitfs/mkinitfs.conf` + `features.d/rockchip-pcie.modules`, run `mkinitfs`, wipe machine-id + dbus uuid + random-seed, then `verify_rootfs`. |
| `src/secret.rs` | `Secret<T>` — `Debug`/`Display` redacted; `SecretString`; `CommandArg`; `sanitize_url()`, `redact_log_line()` |
| `src/signing.rs` | `sign_image()` via `minisign` binary (password via stdin); `verify_image_signature()` via `minisign-verify`; `build_trusted_comment()`. WIRED in image.rs — runs after sha256, opt-in via `SBC_SIGNING_KEY` env or `~/.config/alpine-sbc-builder/minisign.key`; logs warning + skips when no key found (no hard-fail, dev builds run unsigned). |
| `src/state.rs` | `BuildState` — `.state.toml` phase status persistence; `PhaseStatus` enum |
| `src/template.rs` | Mustache-style template rendering |
| `src/uboot.rs` | U-Boot prebuilt download + build placeholder |
| `src/users.rs` | `UserConfig`, `[[users]]` array; `legacy_user_to_users()`; `validate_users()`; `user_create_commands()`; `chpasswd_stdin()` |
| `src/validate_board.rs` | Deep `board.toml` validation; Levenshtein DTS suggestions; partition range overlap detection. WIRED in main.rs — runs after every `GenericBoard::load`, fails fast with explicit `Fix:` hints. |
| `src/variant.rs` | Board variants (`boards/{board}/variants/{variant}.toml`); `load_board_config()`, `merge_board_variant()`, `list_boards_with_variants()` |
| `src/verify.rs` | `verify_rootfs()` (wired at end of phase 5) — vmlinuz/initramfs/extlinux/DTB/essential-files presence check, ARM64 magic on vmlinuz, DTB FDT magic, inode budget. `verify_image()` (wired after bootloader write in phase 6) — `sfdisk --verify` + JSON, U-Boot magic accepts `RKSD/RKBO/RKNS/RK35`, FAT BPB at boot offset, ext4 superblock magic at rootfs offset (offsets derived from `parts.first_lba()` + cumulative partition sums). No `e2fsck -E offset=` (not a valid extended option). |

## Architecture summary

- No async. All I/O blocking via `reqwest` blocking client.
- `cmd::run()` — captures output, logs full command, prints last 50 stderr lines on failure.
- `board::GenericBoard` — loads board.toml, falls back to `boot/board.toml` if primary missing. Default Rockchip partition layout when `[partitions]` absent.
- Kernel mode resolved: `config.kernel.mode` > `boot_firmware.base_url` (firmware) > board.toml build.
- UBoot mode: `config.uboot.mode` > board.toml `url` present (prebuilt) > build.
- Phase 5 rootfs: all via bwrap/proot chroot — no root required.
- Phase 6 image: `mke2fs -d` populates ext4 without mounting — no root required. Alpine files like `bbsuid` (mode `0111`, no read bit) are temporarily patched with `u+r` before `mke2fs`, then `debugfs set_inode_field` restores correct modes in the ext4 image.
- Config inheritance: single-level only (`extends` in child config). `packages.install`, `packages.repositories`, `services.enable` lists are union-merged; all scalars/tables child-overrides-parent.
- Board variants: `board.name` and `board.soc_family` are immutable through variant merge.
- Secrets: `Secret<T>` wrapper — `Debug`/`Display` always emit `[REDACTED]`; expose only via `.expose()`.
- Signal handling: `OnceLock<Arc<AtomicBool>>` — safe global flag without unsafe code.
- Retry jitter: `SystemTime::now().subsec_nanos() XOR (attempt * 0x517cc1b727220a95)` — no rand crate.

## Key design decisions

- **Alpine edge**: `alpine_version = "edge"` fetches current tarball filename + sha256 from `latest-releases.yaml` on the CDN. No YAML parser dep — manual line scan.
- **bwrap DNS**: `/etc/resolv.conf` bind-mounted read-only. Required for `apk update` to work.
- **bwrap TMPDIR**: `unset TMPDIR` prepended to every chroot shell command. Host `TMPDIR` path doesn't exist inside the chroot.
- **Kernel clone on host**: `git clone` runs natively (x86_64). Running it via `qemu-aarch64-static` hits a `pread: Bad address` bug on large pack files (~280 MB).
- **No abuild for kernel**: bwrap user-ns maps UID 0 but carries no supplementary GIDs — `abuild-apk` group check cannot be satisfied without real `newgidmap`. Kernel is now built with `make ARCH=arm64` directly. abuild keys in `build/keys/` are kept for a future APK-signing phase.
- **Defconfig in chroot**: `make ARCH=arm64 {defconfig}` runs inside the bwrap chroot where build tools are installed via `apk add`.
- **No root required**: bwrap chroot for rootfs; `mke2fs -d` for ext4 image population; `sfdisk` for partitioning.
- **Podman rootless**: 15 required kernel CONFIG_ options validated at build time; companion packages auto-added; subuid/subgid ranges generated without overlap.
- **Partition offsets (Rockchip)**: board `[partitions]` exposes three offsets — `uboot_offset_kib` (idbloader, default 32 KiB), `uboot_itb_offset_kib` (u-boot.itb, default 8192 KiB), and `first_part_offset_kib` (first GPT partition LBA, default 16384 KiB = 16 MiB). The first-partition offset must sit past the end of `u-boot.itb`; at 16 MiB it leaves ~8 MiB for a growable itb. Fallback defaults in `board::GenericBoard::partitions()` and `write_bootloader()` are kept in sync.
- **mke2fs block size locked to 1KiB**: Alpine's `mke2fs.conf` defaults to 4096-byte blocks; phase-6 size math is computed in KiB, so `mke2fs -b 1024` is passed explicitly to avoid a 4× overshoot that would overrun the partition.

## Kernel build flow (mode = "build")

1. `setup_chroot` + `apk_add` (**bash**, bc, bison, elfutils-dev, findutils, flex, gcc, gmp-dev, installkernel, linux-headers, make, mpc1-dev, mpfr-dev, musl-dev, openssl-dev, pahole, perl, python3, sed, xz, zstd) — bash required by `scripts/kconfig/merge_config.sh` (shebang `#!/usr/bin/env bash`)
2. HOST: `git clone --depth 1 --branch {branch} {source} build/chroot/build/kernel-src`
3. CHROOT: `make ARCH=arm64 {defconfig}`
4. HOST→CHROOT: copy each fragment, run `scripts/kconfig/merge_config.sh -m`, then `make ARCH=arm64 olddefconfig`
5. CHROOT: `find /build/kernel-src -name '*.ko' -delete` — purge stale modules so modpost doesn't try to link symbols from drivers a fragment just disabled (`iommu_get_dma_cookie [rknpu.ko] undefined`-class errors)
6. HOST: if `boards/<board>/boot/ramoops-overlay.dts` exists, append it to the board's top-level DTS in the kernel source tree (idempotent — skips when `ramoops@` already present) so `make dtbs` bakes the reserved-memory ramoops node into the produced .dtb
7. CHROOT: `make ARCH=arm64 -j$(nproc) Image modules dtbs`
8. CHROOT: `make ARCH=arm64 INSTALL_MOD_PATH=/build/kernel-modules INSTALL_MOD_STRIP=1 modules_install`
9. HOST: `tar -czf build/kernel-modules.tar.gz -C build/chroot/build/kernel-modules .`
10. Artifacts: `vmlinuz` = `arch/arm64/boot/Image`, `dtb_dir` = `arch/arm64/boot/dts/rockchip`, `modules_tar` = tarball

NOTE: there is no separate `scripts/config --disable X` force-disable pass after olddefconfig. It used to exist (see commit 87711a9, removed after review) but was redundant for non-`select`'d symbols (olddefconfig already preserves their =n) and ineffective for `select`-driven ones (the build's `syncconfig` re-enables a selected symbol regardless of what `scripts/config` wrote). The proper fix for a `select` chain is to disable the *selecting* symbol in the fragment, not the selected one.

## U-Boot build flow (mode = "build", Rockchip RK3588)

1. `setup_chroot` + `apk_add` (bash, gcc, make, bison, flex, python3, **python3-dev**, **py3-setuptools**, **py3-libfdt**, git, openssl-dev — **no swig**)
2. CHROOT: `git clone --depth 1 --branch {tag} {source} /build/uboot` (skip if `.git` exists)
3. CHROOT: `git clone --depth 1 --branch {rkbin_branch} {rkbin_source} /build/rkbin` (skip if `.git` exists)
4. CHROOT: `mkdir -p scripts/dtc/pylibfdt && :> scripts/dtc/pylibfdt/Makefile` then `make {defconfig}` then `:> scripts/dtc/pylibfdt/Makefile` again (defconfig regenerates the Makefile — truncate it a second time before the main build)
5. CHROOT: `BL31=$(find /build/rkbin/bin/rk35 -name 'rk3588_bl31_v*.elf' | sort -V | tail -1)`
6. CHROOT: `ROCKCHIP_TPL=$(find /build/rkbin/bin/rk35 -name 'rk3588_ddr_*v*.bin' ! -name '*eyescan*' | sort -V | tail -1)`
7. CHROOT: `make -j$(nproc) BL31=$BL31 ROCKCHIP_TPL=$ROCKCHIP_TPL`
8. Artifacts: `idbloader.img` + `u-boot.itb` (two-stage), or `u-boot-rockchip.bin` (combined fallback)

## Known U-Boot / Alpine edge build issues and fixes

| Error | Root cause | Fix |
|---|---|---|
| `No rule to make target 'idbloader.img'` | `idbloader.img` is a build *output*, not a make *target* | Use plain `make -j$(nproc) BL31=... ROCKCHIP_TPL=...` |
| `RKBIN_PATH` has no effect | Not a real U-Boot Makefile variable | Pass `BL31=` and `ROCKCHIP_TPL=` directly to make |
| `ROCKCHIP_TPL blob not found` | Hardcoded glob `rk3588_ddr_lp4_2112MHz_lp5_2736MHz_v*.bin` doesn't match real filenames | Use `find ... -name 'rk3588_ddr_*v*.bin' ! -name '*eyescan*' \| sort -V \| tail -1` |
| `ModuleNotFoundError: No module named 'setuptools'` | Alpine python3 doesn't include setuptools | Add `py3-setuptools` to `apk_add` |
| `fatal error: Python.h: No such file or directory` | Python C headers not installed | Add `python3-dev` to `apk_add` |
| `SWIG_Python_AppendOutput: too few arguments` | SWIG 4.3 regenerates `pylibfdt_wrap.c` with new 3-arg API; U-Boot's pre-generated call sites expect 2-arg form | Drop `swig` from deps entirely |
| `error: command 'swig' failed: No such file or directory` (from `scripts/dtc/pylibfdt/Makefile`) | This U-Boot fork DOES have `scripts/dtc/pylibfdt/` (only `libfdt.i` + `setup.py`, no pre-generated `libfdt_wrap.c`); `setup.py build_ext` invokes swig to generate it; swig is absent | `mkdir -p scripts/dtc/pylibfdt && touch scripts/dtc/pylibfdt/Makefile` before `make defconfig`; stub empty Makefile satisfies make's include; system `py3-libfdt` installs `site-packages/libfdt.py` which is what binman needs |
| `scripts/dtc/pylibfdt/Makefile: No such file or directory` | `CONFIG_PYLIBFDT=y` set by defconfig (Kconfig `default y` or `select`); `./scripts/config --disable PYLIBFDT && make olddefconfig` does not reliably override it; dir deleted by earlier run | `mkdir -p scripts/dtc/pylibfdt && touch scripts/dtc/pylibfdt/Makefile` before `make defconfig` — empty stub Makefile lets make process the subdir with nothing to do |
| `ImportError: cannot import name 'QUIET_NOTFOUND' from 'libfdt' (unknown location)` | binman adds `tools/` to sys.path; `tools/libfdt/` (C sources, no `__init__.py`) is imported as an empty Python 3 namespace package | Add `py3-libfdt` to `apk_add` — Alpine's dtc Python binding installs `site-packages/libfdt.py` (real file, wins over namespace package) which defines `QUIET_NOTFOUND = 1` |
| `NO_PYTHON_BINDING=1` has no effect | U-Boot v2024.10 does not honour this variable | Use stub empty `scripts/dtc/pylibfdt/Makefile` instead |
| `env: can't execute 'bash': No such file or directory` | `scripts/config` has `#!/usr/bin/env bash` shebang; bash absent in Alpine chroot | Add `bash` to `apk_add` |
| `fatal error: uuid/uuid.h: No such file or directory` | `tools/mkeficapsule.c` needs libuuid headers; Alpine doesn't include by default | Add `util-linux-dev` to `apk_add` |
| `fatal error: gnutls/gnutls.h: No such file or directory` | `tools/mkeficapsule.c` also needs GnuTLS headers | Add `gnutls-dev` to `apk_add` |
| `ModuleNotFoundError: No module named 'pkg_resources'` | setuptools >= 82.0 (Alpine edge) dropped `pkg_resources`; binman `control.py` uses `resource_string` + `resource_listdir` | Write a minimal `pkg_resources.py` shim to chroot's site-packages before build (see `write_pkg_resources_shim()` in `src/uboot.rs`) |
| `No module named 'elftools'` | binman parses BL31 ELF via pyelftools; `py3-pyelftools` not packaged in Alpine edge | Add `py3-pip` to `apk_add`, then `pip install --break-system-packages pyelftools` in chroot |

## Known image build issues and fixes

| Error | Root cause | Fix |
|---|---|---|
| `do_write_internal: Permission denied while opening "bbsuid"` | `bbsuid` (BusyBox setuid helper) is extracted by `tar` with mode `0111` — no read bit; `mke2fs -d` can't open the file to copy it | `patch_unreadable_files()` walks the rootfs before `mke2fs`, adds `u+r` (and `u+rx` for dirs) to unreadable entries; `restore_image_modes()` runs `debugfs set_inode_field mode` to write correct modes back into the ext4 inodes; `restore_host_modes()` restores host filesystem permissions |
| rootfs.img 4× larger than partition; `dd` overruns `truncate`'d image size | Phase-6 size math treats `mke2fs` blocks-count as KiB, but Alpine's `mke2fs.conf` defaults to `blocksize = 4096` → same count becomes 4× the expected bytes | Pass `-b 1024` explicitly to `mke2fs -t ext4` so the count is interpreted as 1 KiB blocks |
| `EXT4-fs (mmcblkXpY): orphan file too big: <bytes>` → `mount failed`; rootfs unmountable on host *and* on the SBC (firstboot never reached → GPT also stays unfixed) | e2fsprogs ≥1.47 enables ext4 `orphan_file` feature by default; its on-disk inode sizing interacts badly with `-b 1024` + offline `-d` populate. Kernel mount path validates orphan_file inode size and rejects with `EFSCORRUPTED`. | Pass `-O ^orphan_file` to `mke2fs`. Feature is a parallel-unlink perf optimization, not load-bearing for boot. |

## Known boot-chain issues and fixes

| Symptom | Root cause | Fix |
|---|---|---|
| `DEFAULT alpine` matches an empty label → U-Boot prints "no kernel" / drops to prompt | `templates/extlinux.conf.in` contained its own `LABEL …` line; the wrapper in `rootfs.rs::write_extlinux_conf()` then indented that rendered block inside another `LABEL alpine`. `pxe_utils` strips leading whitespace before keyword matching, so the inner `LABEL` opened a new (empty) block and stole the KERNEL/INITRD/FDT lines. | Template is now body-only (`KERNEL`/`INITRD`/`FDT`/`APPEND`); the wrapper owns the `DEFAULT`/`TIMEOUT`/`MENU TITLE`/`LABEL alpine` scaffolding. Exactly one label is produced. |
| Panic "unable to mount root fs" / initramfs missing modules | `build_kernel()` returned a hardcoded `version = "6.1.75"`; `mkinitfs` then looked in `/lib/modules/6.1.75/`, which may not exist. | Detect the real version from the `modules_install` output directory (`kernel-modules/lib/modules/<ver>`) right after the tar step; propagate the detected string into `KernelArtifacts.version`. Resume path bails with a clear error if the modules dir is empty. |
| `/boot` fails to mount at boot; apk kernel upgrades vanish into an empty mount point | `mkfs.vfat` stores the volume label uppercase (11-char 8.3 convention) while `generate_fstab()` wrote `LABEL=<board.toml label>` verbatim. Kernel `LABEL=` lookup is case-sensitive → mismatch. | `image.rs::populate_boot_partition()` uppercases the board's partition label (truncated to 11 chars) before passing to `mkfs.vfat -n`; `rootfs.rs::generate_fstab()` applies the same transform for any vfat/fat entry so fstab and FAT volume label stay in sync. |
| rootfs stays at build size (e.g. 2 GiB) even after flashing to a large SD → disk fills up | `firstboot.rs` had the OpenRC service + `firstboot.sh` generator but nothing installed them into the rootfs. | `rootfs.rs::install_firstboot()` writes `/etc/init.d/firstboot` (+0755), `/usr/local/sbin/firstboot.sh` (+0755), and a `/etc/runlevels/default/firstboot` symlink; called from `configure_via_chroot()` before `mkinitfs`. |
| `rc-service networking start` hangs ~30–60 s with only one cable connected | Board-level `default_interfaces = ["eth0", "eth1"]` puts both NICs in `auto` mode; `ifupdown-ng` blocks until each DHCP times out. | Split into `default_interfaces` (auto/DHCP) and `hotplug_interfaces` (rendered as `allow-hotplug`). `NetworkBoardConfig` gained a `hotplug_interfaces` field; `generate_interfaces()` emits `allow-hotplug <iface>` for them. `orangepi5plus/board.toml` defaults `eth0` to `default_` and `eth1` to `hotplug_`. |
| `console=ttyFIQ0` silently ignored if defconfig changes | `extra_cmdline` references `ttyFIQ0` but the fragment never asserted `CONFIG_ROCKCHIP_FIQ_DEBUGGER`. | Added `CONFIG_ROCKCHIP_FIQ_DEBUGGER=y` explicitly in `rk3588-server.config`. |
| Headless SBC: nothing on serial between initramfs hand-off and getty; "I see boot messages on console then silence" | Template rendered CONSOLE before EXTRA_CMDLINE, so `APPEND … console=ttyS2,1500000 … console=ttyFIQ0 console=tty1` ended with `console=tty1`. Linux uses the last `console=` as `/dev/console`, sending all post-init kernel output to the unattached HDMI VT. | Template now renders EXTRA_CMDLINE before CONSOLE, so the board's serial line wins. Also adds `rootfstype={{ROOTFS_TYPE}}` to the APPEND line. |
| `login: FAILED LOGIN SESSION FROM tty=/dev/ttyS2`; root login rejected on the serial getty even with the correct password | `/etc/securetty` default list covers `ttyS0..ttyS3` and `tty1..tty8`; boards using `ttyFIQ0`, `ttyAMA*`, or `ttyS4+` silently fall off the allow-list and `login` refuses to authenticate root. | `rootfs.rs::ensure_securetty()` parses `board.toml` `boot.console` and every `console=<dev>` token in `extra_cmdline`, then appends each missing tty to `/etc/securetty`. |
| `/etc/localtime` symlink dangling → libc `tzset()` returns UTC regardless of `[image].timezone` | `tzdata` wasn't in the baseline package set; the symlink target lives in `/usr/share/zoneinfo/…` which ships only with that package. | Added `tzdata` to the `BASELINE` list in `configure_via_chroot`. |
| Future risk: kernel panic "VFS: Unable to mount root fs" if a defconfig refresh flips EXT4/VFAT/MMC/NVMe PCIe to `=m` | Armbian's `rockchip_linux_defconfig` may change between branches; fragment didn't pin the storage + rootfs stack built-in. | Added explicit `=y` pins in `rk3588-server.config` for `EXT4_FS`, `FAT_FS`, `VFAT_FS`, `NLS_CODEPAGE_437/ISO8859_1/ASCII`, `DEVTMPFS`, `DEVTMPFS_MOUNT`, `BLK_DEV_INITRD`, `RD_GZIP/ZSTD`, `MMC*` (SDHCI/DW/Rockchip variants), and `PCIE_DW_ROCKCHIP` + Rockchip PHY drivers. |
| `/boot` unmounted after boot; apk kernel upgrade lands in a bind-mount dir, not the vfat partition | Relied on `alpine-baselayout` preserving a `/etc/runlevels/boot/localmount` symlink. Any layout change there silently drops `/boot` from the mount set. | Added `localmount` to `BASELINE_BOOT` in `configure_via_chroot`; explicit `rc-update add` is idempotent when the symlink already exists. |
| Some U-Boot FAT drivers (and `fsck.vfat`) reject the `/boot` partition as "invalid FAT32" | `mkfs.vfat -F 32` with default cluster size on a 128 MiB partition makes ~32 K clusters, below FAT32's 65525-cluster spec minimum. | `image.rs::populate_boot_partition()` passes `-s 2` (2 sectors/cluster = 1 KiB) so the cluster count lands at ~131 K — well inside FAT32 range. |
| Kernel panic "unable to mount root fs" with a *silent* dmesg (no driver probe error) after a defconfig refresh | Armbian's rockchip defconfig can flip RK3588 platform substrate (CLK / PINCTRL / PMIC / REGULATOR / PM_DOMAINS / SMMU / combo-PHY) to `=m` without touching storage stack config. Storage then never gets a clock/regulator/pin mux and nothing probes. | Pinned the full platform substrate `=y` in `rk3588-server.config`: `COMMON_CLK_ROCKCHIP`, `CLK_RK3588`, `PINCTRL_ROCKCHIP`, `PM_GENERIC_DOMAINS`, `ROCKCHIP_PM_DOMAINS`, `ARM_SMMU`, `I2C_RK3X`, `REGULATOR_FIXED_VOLTAGE`, `MFD_RK8XX_I2C`, `REGULATOR_RK8XX`, `PHY_ROCKCHIP_INNO_USB2/NANENG_COMBOPHY/USBDP`, plus `SERIAL_8250_DW` + `SERIAL_EARLYCON` so the `earlycon=uart8250…` command-line token is honoured. |
| `rc-service firstboot start` skipped because `networking` failed on a flaky NIC → rootfs never resized | Firstboot's OpenRC `depend()` used `after networking`, so a DHCP timeout or unplugged cable pushed the one-shot service to the next boot where it still sits behind the same unreliable dependency. | Dropped `after networking`; switched to `need localmount` so the service only waits for the real rootfs being mounted rw. Still `before sshd` for the host-key regen. |
| `[network.interfaces]` static IP config silently turned into DHCP | `generate_interfaces()` had two match arms for `dhcp` and "everything else", both emitting the same DHCP stanza — the static-IP path was dead code. | Rewrote the branch to accept either a plain `"dhcp"`/`"auto"`/`"manual"` mode string or a `{ mode = "static", address, netmask, gateway }` sub-table, rendering `iface … inet static` with indented `address/netmask/gateway` lines. |
| Rescue / QEMU smoke test fails at rootwait because initramfs has no virtio or ATA support | `mkinitfs.conf` listed `base mmc nvme usb scsi ext4 squashfs keymap kms` only; a PCIe-SATA bridge or a virtio-blk disk isn't covered. | Added `ata` and `virtio` to the features line so the same image boots from USB-SATA dongles, PCIe SATA bridges, and QEMU without a rebuild. |
| fstab `LABEL=<root>` silently misses after boot → `mount -a` no-ops on /, firstboot's `findmnt` fails to derive the parent disk | `generate_fstab` used the GPT partition label for the `/` entry, but `mke2fs -L` in `image.rs::populate_rootfs_partition` was given `board.toml.boot.root_part_label`. Blkid matches *filesystem* labels, not GPT labels. Any divergence (operator edits one without the other, or labels longer than mke2fs's silent 16-byte cap) desyncs fstab from the ext4 volume label. | `rootfs.rs::generate_fstab()` now uses `board.toml.boot.root_part_label` for the `/` mount entry via `truncate_ext_label()` (16-byte cap matching mke2fs behavior). `image.rs::populate_rootfs_partition` also truncates before calling `mke2fs -L`, so fstab, kernel cmdline, and on-disk label all agree byte-for-byte. |
| Root can log in with empty password on serial console | Alpine minirootfs ships `/etc/shadow` with an *empty* password field for root. Busybox login treats empty pw as "no prompt"; our `ensure_securetty()` addition also grants root a valid login terminal on the board's serial console. Result: anyone with physical access to the UART holds root without a password. | `rootfs.rs::lock_root_account()` rewrites the `root:` shadow line to `root:!:<days>:0:99999:7:::` (locked) and pins 0640 mode. Admin account still escalates via wheel+doas. Called from `configure_system_files` just after fstab generation. |
| `config.toml.user.groups` entry silently dropped when group not present in `/etc/group` | `add_user_to_groups` only rewrote existing group lines; names like `netdev` (Debian convention, not shipped by Alpine baselayout) became no-ops. Operator assumed membership applied, then commands relying on it were denied with no log clue. | `add_user_to_groups` now auto-creates missing groups with the next free GID in the 900–999 system range and logs a warning. 1000+ is reserved for user primary groups, so the allocator stops early if 900–999 is exhausted. |
| `hwclock --systohc` fails silently / `/sys/class/rtc/` empty on Orange Pi 5 Plus | Fragment pinned only `CONFIG_RTC_DRV_RK808=y` (PMIC internal RTC), but OPi 5 Plus also has a HYM8563 external RTC on i2c6. If DT binds the HYM8563 first, no driver claims it and `rtc0` never appears; the openrc `hwclock` service errors at every boot and the system clock resets to the build epoch. | Added `CONFIG_RTC_DRV_HYM8563=y` and `CONFIG_RTC_DRV_PCF8563=y` (HYM8563 is pin-compatible with PCF8563; some DTs use the generic compatible string). Either driver binds to whichever RTC appears first. |
| `/boot` mount failure with "unknown iocharset" when an apk/update-extlinux hook emits `iocharset=utf8` | Fragment pinned `NLS_CODEPAGE_437/ISO8859_1/ASCII` but not `NLS_UTF8`. vfat mount with `iocharset=utf8` is rejected *before* the `nofail` option's error-tolerance kicks in. | Added `CONFIG_NLS_UTF8=y`. |
| Podman/postgres/JVM service start fails with "Permission denied" on /dev/shm or `msgget(EACCES)` after a defconfig sync | Armbian's defconfig sets `SYSVIPC` and `POSIX_MQUEUE` =y today, but a future sync could flip them =n. Not a boot failure — but a first-day-after-boot service failure that reads as a mystery bug on the target. | Pinned `CONFIG_SYSVIPC=y` + `CONFIG_POSIX_MQUEUE=y` defensively. |
| `verify_rootfs` fails phase 5 with "/etc/inittab missing line for openrc sysinit runlevel" even though openrc lines are present | After commit 066fad1 wrapped each openrc invocation in `sh -c '... openrc <runlevel> ...'` for trace logging, `verify::verify_rootfs` still expected the unwrapped Alpine-stock byte-for-byte form (`l.trim() == "::sysinit:/sbin/openrc sysinit"`). Loose-match would have skipped the line entirely. | `verify.rs` matches by action prefix (`::sysinit:` / `::wait:`) AND `openrc <runlevel>` substring, ignoring comment lines. Both the stock and trace-wrapper forms now pass. |
| Booted SBC: `rc-status` fails with "mkdir '/run/openrc': Read-only file system"; sentinel `/var/log/inittab-fired` missing; `mount` shows `/dev/mmcblk1p2 on / type ext4 (ro,relatime)` despite `rw` in `/proc/cmdline` | Alpine's initramfs-init mounts root ro and expects OpenRC's `localmount` (boot runlevel) to remount rw. We use busybox `/sbin/init` (Alpine has no `openrc-init`), and busybox-init does NOT mount /run/proc/sys/dev. So OpenRC starts on a ro root with no /run tmpfs, fails to create /run/openrc, every subsequent service fails — chicken-and-egg. | `write_inittab()` emits a single `::sysinit` line FIRST that runs `mount -o remount,rw /; mount -t tmpfs … /run; mount -t proc proc /proc; mount -t sysfs sysfs /sys; mount -t devtmpfs devtmpfs /dev` (each pseudofs guarded by `mountpoint -q`). After this fires, sentinel writes succeed and openrc sysinit runs cleanly. |
| `podman search alpine` prints `WARN "/" is not a shared mount, this could cause issues or missing mounts with rootless containers` | Linux defaults the rootfs mount to `MS_PRIVATE` after switch_root. Rootless podman uses mount-propagation to surface container mounts (overlayfs upperdir, ID-mapped volumes) into the user namespace; without `MS_SHARED` the kernel silently drops those propagation events. systemd boxes get `--make-rshared /` for free via systemd-fstab-generator; OpenRC + busybox-init do not. | Appended `mount --make-rshared /` to the inittab early-mount sysinit line (same line as the remount,rw + tmpfs mounts). Idempotent — flag flip is a no-op if already shared. |
| `podman search alpine` errors with `newuidmap: Could not set caps … should have setuid or have filecaps setuid: exit status 1` | shadow-uidmap's apk post-install hook is supposed to run `setcap cap_setuid,cap_setgid+ep /usr/bin/newuidmap` (and likewise for newgidmap), but under qemu-aarch64 user emulation inside bwrap the hook can fail silently (same class of breakage as klogd/chronyd/dbus user creation, ca-certificates rebuild). Without caps OR setuid bit, runc/podman bails on namespace setup. | When podman is in the package set, `configure_via_chroot` runs BOTH `setcap cap_setuid,cap_setgid+ep <bin>` AND `chmod 4755 <bin>` for both helpers. setcap is preferred (more precise); chmod 4755 is the universal fallback that survives the qemu hook crash and any xattr-stripping during ext4 image build. |
| `doas apk update` on the booted target fails with `TLS: server certificate not trusted`. Network is up, the mirror is reachable. | `/etc/ssl/cert.pem` (the static trust bundle from `ca-certificates-bundle`) was either absent or empty. apk's TLS layer had no anchor to verify the dl-cdn cert chain. Stock Alpine pulls `ca-certificates-bundle` transitively but a hand-assembled minirootfs can miss it. Even when the package IS pulled, the apk post-install hook for `ca-certificates` (which rebuilds cert.pem via `update-ca-certificates`) can fail silently under qemu-aarch64 emulation. | Pinned `ca-certificates-bundle` + `ca-certificates` in BASELINE so the bundle ships unconditionally; immediately after `apk add` we run `update-ca-certificates --fresh` in the chroot to deterministically rebuild cert.pem. |

## Known kernel / Alpine edge build issues and fixes

| Error | Root cause | Fix |
|---|---|---|
| `GOT/PLT` linker assertion + `undefined reference to drm_*` (first occurrence) | `CONFIG_MFD_RKX110_X120=y` (Rockchip MIPI SerDes panel) depends on DRM core symbols; DRM disabled for server builds | Use `CONFIG_MFD_RKX110_X120=n` in server fragment (NOT `# ... is not set`) |
| `GOT/PLT` + `undefined reference to drm_*` from `rk628_hdmitx.o` + `ID map text too big` | `CONFIG_RK628_MISC_HDMITX` is `bool` (built-in only) but depends on DRM; defconfig enables it. If `CONFIG_DRM=m` the linker cannot resolve DRM symbols from a built-in object, producing GOT/PLT entries that arm64 rejects. Same class of error for `ROCKCHIP_DW_HDMI=y` / `ROCKCHIP_DW_HDMI_QP=y` with `DRM=m`. | Two mutually exclusive strategies: **(A) headless** — set all DRM consumers to `=m` (`ROCKCHIP_DW_HDMI=m`, `ROCKCHIP_DW_HDMI_QP=m`, `DRM_FBDEV_EMULATION=m`) and let `DRM_ROCKCHIP=m`; leave `RK628_MISC_HDMITX=n`. **(B) HDMI console (current `rk3588-server.config`)** — set `DRM=y` and all sub-drivers `=y` (no `=m` consumers of a `=y` provider); force `RK628_MISC_HDMITX=n` to avoid its unmet DRM dep. Pick one; do NOT mix `=y` providers with `=m` consumers. |
| Fragment change ignored on resume | `merge_config.sh` was inside the `if fresh` block | Moved fragment application outside `if fresh` — always runs before build; `merge_config.sh -m` is idempotent |
| `modpost: "iommu_get_dma_cookie" [drivers/rknpu/rknpu.ko] undefined!` | Kconfig symbol is `ROCKCHIP_RKNPU`, not `RKNPU`; fragment used wrong name so defconfig `CONFIG_ROCKCHIP_RKNPU=m` was never overridden; also: stale `.ko` from prior failed build | Use `CONFIG_ROCKCHIP_RKNPU=n` (correct symbol); after fragment+olddefconfig, `find /build/kernel-src -name '*.ko' -delete` purges stale modules |
| Fragment edit silently has no effect on the booted image. Build log shows `Value of CONFIG_X is redefined by fragment ... merged configuration written to .config (needs make)` followed immediately by `Kernel already built — skipping build step (use -d to force rebuild)`. Operator only sees a single skip line and trusts a tree that does not contain the symbol they just enabled. | `prepare_kernel` had an early-return when `Image` and the modules tarball both existed: `if !fresh && image_path.exists() && modules_tar.exists() { return … }`. That bypassed `make` entirely, so KBuild's `fixdep` never got a chance to notice the .config delta. The "skip" was a wrong incrementality mechanism — only `make` itself can answer "is this tree up to date relative to .config". | Removed the early-return. `make -j$(nproc) Image modules dtbs` always runs after fragment apply; on an up-to-date tree it is a stat-walk (a few seconds, no compilation). Modules_install + tarball regen are also unconditional; combined with the modules-staging wipe (next row), a `=m`→`=n` flip cannot leak the prior .ko into the tarball. |
| Fragment flip from `=m` to `=n` does not remove the old module from the tarball. The booted image then either fails to load the orphan .ko (kernel no longer exports its symbols) or shadows a now-built-in driver of the same name with a stale module copy. Silent at build time, surfaces as a confusing runtime symptom. | `make modules_install` writes new .ko files into INSTALL_MOD_PATH but does NOT remove orphans. `/build/kernel-modules/` was reused across runs without cleanup, so previous-run modules were folded into every new tarball. | Wipe `/build/kernel-modules/` unconditionally before every `make modules_install` (`std::fs::remove_dir_all` then `create_dir_all`). Combined with the always-run `make` above, plain `build` is now safe after a fragment edit; `-d` is reserved for branch / source-URL changes that the kernel-src clone cannot migrate. |

## Known networking / driver / firmware issues and fixes

| Symptom | Root cause | Fix |
|---|---|---|
| `ip a` shows only `lo`; `/sys/class/net/` lists only `lo` even though `lspci -nn` (or `/sys/bus/pci/devices/`) shows the RTL8125 (10ec:8125). | `CONFIG_R8169` was not pinned in the fragment. Armbian's `rk-6.1-rkr4.1` defconfig has `# CONFIG_R8169 is not set`, so the PCIe device enumerated and stayed unbound. The on-SoC RK3588 GMACs (ethernet@fe1b0000 / fe1c0000) are correctly `disabled` in DT — OPi 5 Plus does not expose them; both 2.5GbE ports are RTL8125 PCIe. | Pinned `CONFIG_R8169=m` + `CONFIG_NET_VENDOR_REALTEK=y` explicitly. Built `=m` so it autoloads on PCIe match without bloating the kernel image (no PXE boot path). |
| `r8169 0004:41:00.0: Direct firmware load for rtl_nic/rtl8125b-2.fw failed with error -2`; eth0 stuck at `NO-CARRIER` even with cable plugged in. | RTL8125B needs a PHY-trainer firmware blob to complete link bring-up. `linux-firmware-rtl_nic` was not in BASELINE. | Added `linux-firmware-rtl_nic` (and `linux-firmware-rtw89` + `linux-firmware-brcm` + `linux-firmware-other` for adjacent radios) to BASELINE. After firmware loads, eth0 trains at 2.5Gbps. |
| WiFi controller visible in `lspci` (RTL8852BE, 10ec:b852) but no `wlan*` interface in `/sys/class/net/`. | Fragment did not pin `CONFIG_RTW89_PCI` or `CONFIG_RTW89_8852BE`. | Pinned `CONFIG_WLAN=y`, `CONFIG_CFG80211=y`, `CONFIG_MAC80211=y` (subsystem skeleton, defensive against defconfig flips), `CONFIG_RTW89_CORE=m`, `CONFIG_RTW89_PCI=m`, `CONFIG_RTW89_8852BE=m`, plus `linux-firmware-rtw89` for the rtw8852be firmware. |
| dmesg shows `[WLAN_RFKILL]: wifi_chip_type = ap6275p` but no `wlan*` SDIO interface ever appears. | Board DT enables an AP6275P (Broadcom-family) SDIO WiFi/BT module on the M.2 E-key slot. brcmfmac driver was not in the kernel. | Pinned `CONFIG_BRCMUTIL=m`, `CONFIG_BRCMFMAC=m`, `CONFIG_BRCMFMAC_SDIO=y` (transport sub-options must be `=y` when the parent module is `=m` so the SDIO match-and-bind happens before module load). PCIE/USB transports explicitly off — slot is SDIO-only. `linux-firmware-brcm` ships the Cypress firmware blobs. |
| Both ethernet ports flap between manager states; sometimes DHCP from ifupdown-ng, sometimes from NetworkManager; resolv.conf rewritten unpredictably. | Both `networking` (ifupdown-ng) and `networkmanager` were enabled. Two managers fight over carrier state and IP/DNS rewrites on the same iface. | NetworkManager is now the only auto-enabled manager (`BASELINE_DEFAULT` adds `networkmanager`; `BASELINE_BOOT` no longer adds `networking`). ifupdown-ng package stays installed for operator use as a fallback (`/etc/init.d/networking` exists but is not in any runlevel). Reversion path documented in-line: `doas rc-update del networkmanager default && doas rc-update add networking boot`. |
| DHCP server on a new VLAN hands out no DNS; resolution fails until the operator manually edits `/etc/resolv.conf`. | `/etc/resolv.conf` was empty unless the operator pre-configured `[network.dns]` in `config.toml`. NetworkManager's default `dns=default` plugin overwrote it on connection-up with whatever DHCP supplied. | Always write `/etc/resolv.conf` with operator-configured nameservers (if any) followed by four public anycasts (1.1.1.1, 1.1.1.2, 8.8.8.8, 8.8.4.4). Also write `/etc/NetworkManager/conf.d/99-fallback-dns.conf` with `[global-dns-domain-*] servers=...` so NM appends those four to whatever DHCP supplies on every connection-up. Result: corporate DNS still wins on a healthy network; fallback survives DHCP drops. |

| Module | Wired | Notes |
|---|---|---|
| `validate_board` | ✓ | called after every `GenericBoard::load` in main.rs |
| `verify` | ✓ | `verify_rootfs` end of phase 5; `verify_image` end of phase 6 (before xz) |
| `firstboot` | ✓ | service + script written to rootfs; mirrors log to /boot |
| `hardening` (sysctl_security/sysctl_containers/nftables/login_defs/issue/subuid_subgid/check_podman_kernel_features) | ✓ | wired in rootfs.rs + kernel.rs |
| `signing` | ✓ | image.rs after sha256 — opt-in via env var or `~/.config/alpine-sbc-builder/minisign.key` |
| `secret::redact_log_line` | ✓ | cmd.rs file loggers |
| `flash` | ✓ | `flash` CLI subcommand |
| `guard::install_signal_handlers` | ✓ | `main()` startup; `bail_if_aborted()` checked between phases (3↔5↔6) |
| `healthcheck` | ✓ | end of phase 5 — runs `sshd -t`, `nft -c`, `getent`, kernel-module probes, podman info inside chroot; output written to `/tmp/healthcheck.out` then parsed on the host side |
| `buildlock` | ✓ | end of `run_build` — writes `build.lock` capturing alpine version, kernel branch + version, U-Boot mode, image SHA-256, image size, config.toml hash |
| `inherit` (`load_with_inheritance` + `print_effective_config`) | ✓ | `show-effective-config` subcommand |
| `cve` (`check_cves` + `generate_cve_report` + `should_fail_build`) | ✓ | `check-cves` subcommand — reads installed packages from `build/rootfs/lib/apk/db/installed`, queries Alpine SecDB, emits Markdown report |
| `buildlock::read_installed_packages` | ✓ | used by `check-cves` subcommand |
| `hardening::generate_sshd_config` | ✗ | rootfs.rs writes its own hardened sshd_config inline; the `SshConfigInput`-driven version is forward-looking |
| `hardening::generate_doas_conf` | ✗ | rootfs.rs writes doas.conf inline |
| `action` | ✗ | dry-run abstraction — needs `--dry-run` CLI flag |
| `state` | ✗ | needs `--resume` flag |
| `docgen::generate_build_doc` | ✗ | depends on a fully-populated `BuildLock`; image.rs emits a hand-rolled `<image>.xz.md` summary instead |
| `variant` | ✗ | needs `[variants]` config section to consume |
| `hooks` | deferred | needs `[hooks]` config section + per-phase plumbing |
| `kernel_info` | ✗ | needs `retrieve-kernel-information` subcommand |
| `alpine_edge::fetch_and_pin_apkindex` | ✗ | needs `--locked` / `--update-lock` flags |
| `progress` | ✗ | live progress bars — cosmetic, not load-bearing |
| `retry` | deferred | retry::download_with_retry uses curl; current code uses reqwest. Switch is a refactor, not a wiring change. |
| `guard::TempDir` / `TempFile` / `ImageFile` | ✗ | RAII cleanup — current code uses explicit drops; signal-flag is wired |
| `users::legacy_user_to_users` + `[[users]]` array | ✗ | rootfs.rs uses `config.effective_user()` (single user) |

Modules marked ✗ have `#![allow(dead_code)]` at the file top; the blanket allow is removed when each module is wired.

## CLI subcommands

| Subcommand | Status |
|---|---|
| `build [--delete-chroot]` | ✓ |
| `kernel [--delete-chroot]` | ✓ |
| `validate` | ✓ |
| `list-boards` | ✓ |
| `flash <image.xz> /dev/sdX [--force-not-removable] [--no-verify]` | ✓ |
| `show-effective-config` | ✓ — resolves `extends="…"` chain, prints merged TOML annotated with source file per field |
| `check-cves` | ✓ — reads `build/rootfs` apk DB, queries Alpine SecDB, prints Markdown report. Run after `build`. |
| `publish` | placeholder |
| `verify` | not yet (built-in phase verifies cover most of it) |
| `retrieve-kernel-information` / `index` | not yet |

## CLI flags

Top-level (apply to every subcommand):

| Flag | Status |
|---|---|
| `-c <path>` / `--config <path>` | ✓ |
| `-w <dir>` / `--workdir <dir>` | ✓ |
| `-v` / `-vv` (verbosity) | ✓ |
| `--clean` | ✓ |
| `-d` / `--dependencies` | ✓ |

Subcommand-level (apply only to that subcommand — `-d` here is **different** from the top-level `-d/--dependencies`):

| Subcommand | Flag | Status | Effect |
|---|---|---|---|
| `build`, `kernel` | `-d` / `--delete-chroot` | ✓ | Deletes `build/chroot/` before phase 1; full bwrap rebuild. |
| `build`, `kernel` | `--resume` | ✓ | Reads `.state.toml` and skips phases already marked done. Mutually exclusive with `--clean`. Bails fast if `config.toml` hash changed since last run. |
| `build` | `--cve-fail-on <severity>` | ✓ | `none`/`low`/`medium`/`high`/`critical`. Defaults `none`. |
| `build` | `--dry-run` | not yet | `action.rs` plan/summary printer is implemented but unwired. |
| `build` | `--locked` / `--update-lock` | not yet | `alpine_edge::fetch_and_pin_apkindex` exists; CLI plumbing pending. |

## Confirmed-fix debug-coverage rule (REQUIRED)

Every time the user **confirms a fix worked** ("yes that fixed it", "now it boots", "podman runs now", a debug dump showing the previously-broken thing in a healthy state, etc.), the same change-set must add or extend a section in `templates/debug.sh.in` that surfaces THIS specific failure mode on a future image. The "issue regression checklist" section at the end of debug.sh is the canonical home for one-shot pass/fail per known issue, but a richer per-domain section (e.g. "59. TPM state", "60. eBPF state") is acceptable when the symptom needs more than a single check.

This is not a "nice to have". The whole point of debug.sh is that the user runs ONE command and pastes ONE file when anything misbehaves; if a class of issue does not surface in `/info_debug.txt`, the next operator hits the same wall and we do another round-trip of "please run X, paste output". Every confirmed fix is one round-trip we are paying off — capture the symptom now while the context is fresh.

Pattern:

1. Operator confirms fix.
2. Same change-set (or the immediately-following commit) edits `templates/debug.sh.in`:
   - Add a new section if the issue has a domain we did not already cover (e.g. "82. WireGuard tunnel state").
   - Otherwise extend the existing closest section with a named pass/fail line.
3. The new check must use the SAME shape the rest of the script does: `cap`/`catf` helpers, graceful degradation on missing tools, headers via `section "..."`, and `set -u` only (no `-e`).
4. Mention the new section number + what it captures in the commit body so a future reviewer can cross-reference.

Counter-examples (DO NOT do these):
- Add a CLAUDE.md row for the issue but no debug.sh section.
- Add a debug.sh section that REQUIRES `dmesg | grep ...` to interpret — bake the grep into the script.
- Add a check that needs root + the script silently skips because the operator forgot `doas` — debug.sh self-elevates, but per-section degradation must say `(skipped — needs root)` rather than nothing.

## Post-change build guidance (REQUIRED)

After every code change — bug fix OR new feature — you MUST tell the user **which `build` invocation to run** so the change actually lands in the artifact. Pick from this table; do not invent intermediate forms.

| Situation | Run | Why |
|---|---|---|
| Edited code in phases 5 (rootfs) or 6 (image), or anywhere consumed only by them | `build` | Chroot is reused (kernel + uboot already built — big time saver); rootfs + image regenerate. `--resume` would skip the very phase you fixed because `.state.toml` still says it's done. |
| Edited kernel fragment (`boards/<board>/boot/*.config`) or `boards/<board>/boot/ramoops-overlay.dts` only | `build` | KBuild's `fixdep` rebuilds only objects whose `CONFIG_*` deps changed. `prepare_kernel` wipes `/build/kernel-modules/` before every `modules_install` so a `=m`→`=n` flip cannot leak an orphan `.ko` into the tarball. Reuses the kernel-src clone (big time saver). |
| Edited `src/kernel.rs` build flow itself, kernel branch / source URL, or defconfig name | `build -d` | The kernel-src tree was cloned against the OLD branch/source; KBuild can't migrate. `-d` reclones into a clean chroot. |
| Edited U-Boot build (`src/uboot.rs`, U-Boot version pin, rkbin URL) | `build -d` | U-Boot tree lives inside the chroot and there is no equivalent `modules_install` cleanup yet. |
| Edited host-side code only (validation, CLI, logging, hooks, docgen) and previous build was interrupted mid-phase | `build --resume` | State machine resumes from the last incomplete phase; no rework. Only safe when the change does NOT alter any phase output. |
| Edited config-parsing / inheritance / variants | `build` (or `build -d` if chroot was set up against the old schema) | `--resume` will likely abort with "config hash changed". |
| `board.toml` partition layout change | `build -d --clean` | Touches everything downstream — kernel offsets, U-Boot offsets, rootfs paths. Don't risk a stale chroot. |

Format the guidance line at the END of the assistant turn, after the diff/summary. One line each. Example:

> Rebuild: `TMPDIR=/home/shyanjmc/tmpdir CARGO_TARGET_DIR=/home/shyanjmc/tmpdir/a2sbc-target cargo run --release -- build`
> (`build`, not `--resume` — phase 6 is marked done in `.state.toml` and resume would skip the orphan_file fix.)

If a change spans categories (e.g. touches both kernel.rs and image.rs), pick the **stronger** option (`-d` beats plain `build`). When in doubt, fall back to `build -d`. Never recommend `--resume` as the default — it's narrow and easy to misuse.

## Boot-fix history (Orange Pi 5 Plus, hardware-validated)

Issues caught + fixed via the captured serial console + `verify_image` runs. Each is gated by a kernel-config or rootfs-generation defense so a defconfig sync / apk drift can't regress silently.

| Class | Fix |
|---|---|
| `goodix-fwu` workqueue oops at +73 s on board with no touch panel | `CONFIG_TOUCHSCREEN_GOODIX_GTX8=n` (+ UPDATE/GESTURE/TOOLS, + GOODIX/GT9XX/GT1X mainline+rk-bsp wrappers) |
| Mali driver oops post-init (rk-bsp Bifrost+Mali400 both load on RK3588) | `CONFIG_MALI_BIFROST=n` + `MALI_MIDGARD=n` + `MALI400=n` (+ 450/470/PROFILING/UMP/DEVFREQ/DVFS/DT). HDMI console keeps working through VOP2. |
| `rockchip-dmc` oops on freq transition (DT lacks `[dmc-opp]` / `rockchip-suspend`) | `CONFIG_ARM_ROCKCHIP_DMC_DEVFREQ=n`. DDR stays at LPDDR5 nominal. |
| NVMe drop-out under sustained write load (rk-bsp combo-PHY ASPM bug) | `pcie_aspm=off` in `extra_cmdline` |
| `regulatory.db failed` cfg80211 noise | Added `wireless-regdb` to BASELINE — ships /lib/firmware/regulatory.db |
| `rk-pcie fe150000.pcie: PCIe Link Fail` on empty M.2 slot | Switched `PCIE_DW_ROCKCHIP` / `PCIE_ROCKCHIP_HOST` / `PHY_ROCKCHIP_PCIE` / `PHY_ROCKCHIP_SNPS_PCIE3` from `=y` to `=m`; new `etc/mkinitfs/features.d/rockchip-pcie.modules` keeps NVMe boot working by pulling the modules into initramfs. |
| `mtd_vendor_storage: deferred probe pending` noise | `CONFIG_ROCKCHIP_VENDOR_STORAGE=n` (+ MMC/FLASH/MTD/UPDATE_LOADER) |
| `verify_image` false-positive "No valid U-Boot magic" on RK3588 | Accept `RKNS` (RK3568/3576/3588 Naneng-PHY header) + `RK35` alongside legacy `RKSD`/`RKBO` |
| `verify_image` false-positive "rootfs has issues" via e2fsck | `e2fsck -E offset=` is not a valid extended option — removed the call; superblock magic check at the right offset is what catches truncation |
| Hardened sshd: `PermitRootLogin no`, key-only when admin has ssh_keys, `MaxAuthTries 3`, `LoginGraceTime 30`, `ClientAliveInterval 60` | rootfs.rs writes `/etc/ssh/sshd_config` after `apk add openssh` overwriting Alpine's permissive default |

## Next steps

1. Wire `--dry-run` (action.rs), `--resume` (state.rs), `--locked` / `--update-lock` (alpine_edge.rs apkindex pinning).
2. Replace alpine.rs's reqwest path with `retry::download_with_retry` (curl-backed, resumable, mirror fallback) — refactor, not wiring.
3. Wire `[hooks]` config section + `hooks::run_host_hook` / `run_chroot_hook` per HookKind.
4. Wire `[variants]` + `variant.rs` for per-board variants.
5. Wire `[[users]]` array (currently single `[user]` only).
6. Wire `docgen::generate_build_doc` once the BuildLock has APKINDEX hashes + commit SHAs (currently writes a minimal hand-rolled summary).
7. `retrieve-kernel-information` + `index` subcommands.
8. Hardware-validate the rebuild that includes the touch/Mali/DMC/PCIe fixes (Orange Pi 5 Plus).
