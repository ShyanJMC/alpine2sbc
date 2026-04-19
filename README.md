# alpine2sbc

Build flashable Alpine Linux `.img` files for ARM single-board computers — no root required.

Handles kernel compilation (in a QEMU-emulated aarch64 chroot), U-Boot integration, Alpine rootfs assembly, user/package configuration, image partitioning, image signing, and optional publishing — entirely as a normal user.

## Supported boards

| Board | SoC | Status |
|---|---|---|
| Orange Pi 5 Plus | RK3588 | Active development |

## Host dependencies

| Tool | Purpose | Arch / Manjaro |
|---|---|---|
| `qemu-aarch64-static` | aarch64 emulation in chroot | `qemu-user-static` |
| `bwrap` | Rootless chroot | `bubblewrap` |
| `sfdisk` | Partition raw image | `util-linux` |
| `mke2fs`, `debugfs` | Create ext4 from directory; fix inode modes | `e2fsprogs` |
| `mkfs.vfat` | Create boot partition | `dosfstools` |
| `mcopy` | Copy files into vfat image | `mtools` |
| `dd`, `truncate`, `sha256sum` | Image ops + checksums | coreutils |
| `xz` or `zstd` | Compress output | `xz` / `zstd` |
| `git` | Clone kernel source | `git` |
| `minisign` | Sign images (optional) | `minisign` |

```
sudo pacman -S qemu-user-static bubblewrap util-linux e2fsprogs dosfstools mtools xz git
```

## Build

```
TMPDIR=/tmp CARGO_TARGET_DIR=/tmp/a2sbc-target cargo build --release
```

Binary: `target/release/alpine2sbc`

## Usage

```
alpine2sbc [OPTIONS] <COMMAND>

COMMANDS:
  build       Build a complete .img from config.toml (all phases)
  kernel      Build/fetch only the kernel (phases 1-3)
  publish     Publish built artifacts to a remote
  list-boards List available board definitions
  validate    Validate config.toml without building

OPTIONS:
  -c, --config <PATH>    Path to config.toml [default: ./config.toml]
  -w, --workdir <PATH>   Working directory [default: ./build]
  -v                     Verbose (-vv for debug)
  --clean                Remove workdir before starting
  -d, --dependencies     List all required external tools
```

### Quick start

```
cp config.toml.example config.toml   # edit as needed
alpine2sbc validate                   # check config + host deps
alpine2sbc build                      # build the image
```

---

## Configuration reference

`config.toml` is the single source of truth for every build. All sections are documented below with every field, its type, default value, and an example.

### Table of contents

- [[image]](#image) — board, version, hostname, size, filesystem
- [[[users]]](#users) — user accounts (preferred format)
- [[user] (legacy)](#user-legacy) — single-user shorthand
- [[sudo]](#sudo) — doas / privilege escalation
- [[packages]](#packages) — APK package lists and repositories
- [[services]](#services) — OpenRC services to enable
- [[network]](#network) — interface and DNS configuration
- [[kernel]](#kernel) — kernel mode: build / apk / firmware
- [[uboot]](#uboot) — U-Boot mode: prebuilt / build
- [[boot_firmware]](#boot_firmware) — self-hosted firmware bundles
- [[security]](#security) — SSH hardening, sysctl, nftables firewall
- [[firstboot]](#firstboot) — first-boot actions (rootfs expand, SSH key regen, …)
- [[signing]](#signing) — minisign image signing
- [[cve]](#cve) — Alpine SecDB CVE checking
- [[publish]](#publish) — upload artifacts (GitHub Releases, rsync, S3, local)
- [[hooks]](#hooks) — custom shell scripts at build phases
- [Config inheritance](#config-inheritance) — `extends` for base configs
- [Board variants](#board-variants) — per-variant overlays
- [Output filename templates](#output-filename-templates)
- [Complete examples](#complete-examples)

---

### [image]

Controls the target board, Alpine version, filesystem layout, and image metadata.

```toml
[image]
board            = "orangepi5plus"       # required — must match a directory under boards/
alpine_version   = "edge"               # required — "edge", "3.21", "3.20", etc.
hostname         = "opi5plus"           # required — hostname written into /etc/hostname
timezone         = "America/New_York"   # required — written into /etc/timezone
image_size_mib   = 2048                 # required — total raw image size in MiB (minimum 512)
output           = "alpine-{board}-{version}-{date}.img"  # optional — see template syntax below
rootfs_type      = "ext4"               # optional — "ext4" (default), "f2fs", or "btrfs"
locale           = "C.UTF-8"            # optional — default "C.UTF-8"
```

**Field details:**

| Field | Type | Required | Default | Notes |
|---|---|---|---|---|
| `board` | string | yes | — | Directory name under `boards/`. Run `alpine2sbc list-boards` to see options. |
| `alpine_version` | string | yes | — | `"edge"` fetches the latest tarball from CDN; `"3.21"` pins to a release. |
| `hostname` | string | yes | — | Written to `/etc/hostname` in the rootfs. |
| `timezone` | string | yes | — | Any tz database name, e.g. `"UTC"`, `"Europe/Berlin"`. |
| `image_size_mib` | integer | yes | — | Total `.img` size. Must be at least 512 MiB. Leave ~200 MiB headroom above your package set. |
| `output` | string | no | `alpine-{board}-{version}.img` | Output filename. Supports `{board}`, `{version}`, `{date}` tokens. |
| `rootfs_type` | string | no | `"ext4"` | Filesystem for the rootfs partition. `"ext4"` is safest; `"f2fs"` reduces writes on eMMC. |
| `locale` | string | no | `"C.UTF-8"` | Written to `/etc/locale.conf`. |

**Examples:**

```toml
# Minimal — edge Alpine, 2 GiB image
[image]
board = "orangepi5plus"
alpine_version = "edge"
hostname = "myboard"
timezone = "UTC"
image_size_mib = 2048

# Pinned release, dated output filename, f2fs for eMMC
[image]
board = "orangepi5plus"
alpine_version = "3.21"
hostname = "server01"
timezone = "Europe/Berlin"
image_size_mib = 4096
output = "alpine-{board}-{version}-{date}.img"
rootfs_type = "f2fs"
locale = "de_DE.UTF-8"
```

---

### [[users]]

Preferred multi-user format. Each `[[users]]` block creates one Linux user account. At most one user may have `primary = true`.

```toml
[[users]]
name          = "admin"                            # required — Linux username
password_hash = "$6$rounds=10000$salt$hash..."     # recommended — sha-512 hash
# password_plain = "insecure"                      # alternative — stored in plaintext, avoid
shell         = "/bin/ash"                         # optional — default "/bin/ash"
groups        = ["wheel", "audio", "video", "netdev"]  # optional — supplementary groups
ssh_keys      = ["ssh-ed25519 AAAA... user@host"]  # optional — written to ~/.ssh/authorized_keys
primary       = true                               # optional — marks the primary user

[[users]]
name          = "deploy"
password_hash = "$6$rounds=10000$salt2$hash2..."
groups        = ["netdev"]
ssh_keys      = ["ssh-ed25519 BBBB... ci@server"]
```

**Generate a password hash:**

The `password_hash` field expects a SHA-512 crypt hash — the `$6$...` format produced by the commands below. Copy the **entire output string** (starting with `$6$`) and paste it as the field value.

```bash
# openssl — available everywhere, no extra packages needed
openssl passwd -6 'yourpassword'

# Interactive form — password never appears in shell history (recommended)
openssl passwd -6

# Python 3 — interactive, no extra packages needed
python3 -c "import crypt, getpass; print(crypt.crypt(getpass.getpass(), crypt.mksalt(crypt.METHOD_SHA512)))"

# mkpasswd — same format; requires the 'whois' package (Debian/Ubuntu)
#            or 'mkpasswd' package (Arch/Manjaro)
mkpasswd -m sha-512 'yourpassword'
```

Example output (do not use this — generate your own):

```
$6$rounds=10000$somesalt$abc123...longstring...
```

Paste the full `$6$...` string as the `password_hash` value in `config.toml`. The password is never stored in plain text in the image — only this hash is written to `/etc/shadow`.

**Field details:**

| Field | Type | Required | Default | Notes |
|---|---|---|---|---|
| `name` | string | yes | — | Must be a valid Linux username (no `:` or `/`). Must be unique across all `[[users]]` blocks. |
| `password_hash` | string | one of these | — | SHA-512 hash from `openssl passwd -6`. |
| `password_plain` | string | one of these | — | Stored in plaintext in config — only use for throwaway dev images. |
| `shell` | string | no | `"/bin/ash"` | Any shell available after package install (e.g. `"/bin/bash"` if bash is installed). |
| `groups` | array of strings | no | `[]` | Supplementary groups. `"wheel"` grants sudo/doas access. |
| `ssh_keys` | array of strings | no | `[]` | Each entry is one full public key line. Auto-disables SSH password auth when non-empty. |
| `primary` | bool | no | `false` | Marks primary user for doas and shell defaults. At most one may be `true`. |

---

### [user] (legacy)

Single-user shorthand. Equivalent to one `[[users]]` block with `primary = true`. Triggers a deprecation warning; prefer `[[users]]`.

```toml
[user]
name          = "admin"
password_hash = "$6$rounds=10000$salt$hash..."
groups        = ["wheel", "audio", "video"]
ssh_keys      = ["ssh-ed25519 AAAA... user@host"]
shell         = "/bin/ash"
```

---

### [sudo]

Controls privilege escalation via `doas` (Alpine's default) or `sudo`.

```toml
[sudo]
use_doas         = true   # optional — default true; false installs sudo instead
require_password = true   # optional — default true; false = NOPASSWD
extra_rules      = []     # optional — raw doas rule lines appended to /etc/doas.d/user.conf
```

**Field details:**

| Field | Type | Default | Notes |
|---|---|---|---|
| `use_doas` | bool | `true` | `true` installs and configures `doas`. `false` uses `sudo`. |
| `require_password` | bool | `true` | `false` generates a `NOPASSWD` rule — useful for CI images. |
| `extra_rules` | array of strings | `[]` | Each string is a raw `doas.conf` rule, e.g. `"permit nopass :wheel cmd reboot"`. |

**Example — passwordless doas for wheel with one extra rule:**

```toml
[sudo]
use_doas         = false     # use sudo
require_password = false
extra_rules      = [
    "permit nopass :wheel cmd shutdown",
]
```

---

### [packages]

APK packages to install in the rootfs. Packages are split into semantic groups (all merged and deduped at build time) plus a flat `install` list for simple configs.

```toml
[packages]
# Semantic groups — install whatever applies to your use case
base = [
    "alpine-base", "openrc", "busybox", "mkinitfs",
    "e2fsprogs", "util-linux", "blkid",
]
network = [
    "ifupdown-ng", "dhcpcd", "openssh",
    "iptables", "nftables", "curl",
]
system = [
    "doas", "htop", "chrony", "logrotate", "eudev",
]
extra = [
    "git", "tmux", "podman", "fuse-overlayfs", "slirp4netns",
]

# Flat list — alternative / addition to the groups above
install = ["micro", "jq"]

# Custom APK repositories (name = url)
[packages.repositories]
self_hosted = "https://pkg.example.com/alpine/packages"
```

**Package groups:**

| Key | Purpose |
|---|---|
| `base` | Core system — init, busybox, filesystem tools. Required for a bootable image. |
| `network` | Network stack — interfaces, DHCP, SSH, firewall. |
| `system` | Admin tools — privilege escalation, timekeeping, logging. |
| `extra` | User-defined extras — anything the groups above don't cover. |
| `install` | Flat list merged with all groups. Use for one-liners or inherited overrides. |

All groups are union-merged and deduplicated before `apk add`. You can use any combination.

**Custom repositories:**

```toml
[packages.repositories]
# Key is a human label (any string), value is the repository URL.
armbian_pkgs = "https://repo.armbian.com/alpine/v3.21/main"
local_ci     = "https://ci.internal/alpine/packages"
```

The URL is added to `/etc/apk/repositories` before `apk add` runs.

---

### [services]

OpenRC services to enable at boot. Services must be available after packages are installed.

```toml
[services]
enable = ["sshd", "chronyd", "nftables", "crond", "docker"]
```

| Field | Type | Default | Notes |
|---|---|---|---|
| `enable` | array of strings | `[]` | Each name is passed to `rc-update add <name> default`. |

**Common services:**

```toml
[services]
enable = [
    "sshd",       # SSH daemon
    "chronyd",    # NTP time sync (requires chrony package)
    "nftables",   # Firewall (requires nftables package)
    "crond",      # Cron daemon (requires dcron or similar)
    "acpid",      # ACPI events (requires acpid package)
    "udev",       # Device manager (requires eudev package)
]
```

---

### [network]

Static network interface and DNS configuration written to `/etc/network/interfaces` and `/etc/resolv.conf`.

```toml
[network]

[network.dns]
nameservers = ["1.1.1.1", "9.9.9.9", "2606:4700:4700::1111"]

[network.interfaces]
eth0 = { method = "dhcp" }
eth1 = { method = "static", address = "10.0.0.2", netmask = "255.255.255.0", gateway = "10.0.0.1" }
```

**Field details:**

| Field | Type | Notes |
|---|---|---|
| `network.dns.nameservers` | array of strings | Written to `/etc/resolv.conf`. Supports IPv4 and IPv6. |
| `network.interfaces` | table | Keys are interface names. Values are `ifupdown-ng` stanza fields. |

---

### [kernel]

Override the kernel source configured in `board.toml`. Three modes: `"build"` (compile from source), `"apk"` (install pre-built APK), `"firmware"` (fetch from firmware bundle URL).

If `[kernel]` is omitted, the board's `board.toml` settings are used.

#### mode = "build"

Compile the kernel from a git repository inside the aarch64 bwrap chroot.

```toml
[kernel]
mode = "build"

[kernel.build]
source           = "https://github.com/armbian/linux-rockchip.git"
branch           = "rk-6.1-rkr4.1"
defconfig        = "rockchip_linux_defconfig"
config_fragments = [
    "boards/orangepi5plus/rk3588-server.config",  # paths relative to config.toml
]
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `source` | string | yes | Git URL. Cloned on the host (x86_64) to avoid qemu pread bug on large pack files. |
| `branch` | string | yes | Branch or tag to check out. |
| `defconfig` | string | yes | Base defconfig target, e.g. `"rockchip_linux_defconfig"`. |
| `config_fragments` | array of strings | no | `.config` fragment files merged via `scripts/kconfig/merge_config.sh`. |

#### mode = "apk"

Install a pre-built kernel APK from a custom repository.

```toml
[kernel]
mode = "apk"

[kernel.apk]
package    = "linux-orangepi5plus"
repository = "https://pkg.example.com/alpine/packages"
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `package` | string | yes | APK package name. |
| `repository` | string | yes | Repository URL added to `/etc/apk/repositories` before install. |

#### mode = "firmware"

Fetch a pre-built kernel + DTB bundle from a URL (e.g. your CI artifact server).

```toml
[kernel]
mode = "firmware"

[kernel.firmware]
url  = "https://ci.example.com/firmware/orangepi5plus"  # fetch from URL
# path = "/mnt/ci/firmware/orangepi5plus"               # or use local path
```

| Field | Type | Notes |
|---|---|---|
| `url` | string | Base URL of the firmware bundle. Mutually exclusive with `path`. |
| `path` | string | Local directory path. Mutually exclusive with `url`. |

---

### [uboot]

Override U-Boot source/binary configured in `board.toml`. Two modes: `"prebuilt"` (download binary) or `"build"` (compile from source).

#### mode = "prebuilt"

Download a pre-built U-Boot binary.

```toml
[uboot]
mode   = "prebuilt"
url    = "https://github.com/example/uboot-builds/releases/download/v2024.10/uboot-orangepi5plus.bin"
sha256 = "abc123..."   # optional but strongly recommended
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `url` | string | yes | Download URL for the binary. |
| `sha256` | string | no | Expected SHA-256 hex. Build aborts if mismatch. |

#### mode = "build"

Compile U-Boot from source.

```toml
[uboot]
mode = "build"

[uboot.build]
source       = "https://github.com/u-boot/u-boot.git"
tag          = "v2024.10"
defconfig    = "orangepi-5-plus-rk3588_defconfig"
rkbin_source = "https://github.com/rockchip-linux/rkbin.git"  # optional — Rockchip BL31/TPL blobs
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `source` | string | yes | U-Boot git URL. |
| `tag` | string | yes | Tag or branch to build. |
| `defconfig` | string | yes | Board defconfig target. |
| `rkbin_source` | string | no | For Rockchip boards — git URL of the rkbin blob repo. |

---

### [boot_firmware]

Fetch pre-built boot artifacts (DTBs, U-Boot, extlinux.conf) from a self-hosted server instead of building them. Useful for CI pipelines: build kernel once, publish to a server, then reference that server in all subsequent image builds.

```toml
[boot_firmware]
base_url = "https://ci.example.com/firmware/orangepi5plus"
```

When `base_url` is set, phases 3 (kernel) and 4 (U-Boot) are skipped and artifacts are downloaded from the URL.

---

### [security]

Generates hardened SSH config, sysctl tweaks, and nftables firewall rules written into the rootfs.

```toml
[security.ssh]
permit_root_login         = false   # default false
disable_password_auth     = false   # default: auto-true when any user has ssh_keys
allowed_users             = []      # default: auto-populated from users with ssh_keys
max_auth_tries            = 3       # default 3
login_grace_time_secs     = 30      # default 30
client_alive_interval_secs = 300    # default 300
client_alive_count_max    = 2       # default 2
allow_tcp_forwarding      = false   # default false
allow_agent_forwarding    = false   # default false
x11_forwarding            = false   # default false

[security.sysctl]
enabled = true    # default true — writes /etc/sysctl.d/99-sbc-builder-security.conf
disable = []      # list of sysctl keys to skip, e.g. ["kernel.dmesg_restrict"]
extra   = {}      # additional key = value pairs merged into the sysctl file

[security.firewall]
enabled              = true   # default true — writes /etc/nftables.conf
ssh_port             = 22     # default 22
additional_tcp_ports = []     # extra TCP ports to open, e.g. [80, 443]
additional_udp_ports = []     # extra UDP ports to open
allow_ping           = true   # default true — ICMP echo
```

**Default sysctl hardening applied:**

- `kernel.dmesg_restrict = 1`
- `kernel.kptr_restrict = 2`
- `kernel.randomize_va_space = 2`
- `net.ipv4.conf.all.rp_filter = 1` (reverse path filtering)
- `net.ipv4.conf.all.accept_redirects = 0`
- `net.ipv4.tcp_syncookies = 1`
- `net.ipv4.tcp_rfc1337 = 1`
- `net.ipv4.icmp_echo_ignore_broadcasts = 1`

**Example — web server with SSH key-only access:**

```toml
[security.ssh]
permit_root_login = false
max_auth_tries    = 2

[security.firewall]
enabled              = true
ssh_port             = 2222
additional_tcp_ports = [80, 443]
allow_ping           = true

[security.sysctl]
enabled = true
disable = []
extra   = { "net.core.somaxconn" = "1024" }
```

---

### [firstboot]

Generates an OpenRC service that runs once on the first boot to perform post-flash initialization.

```toml
[firstboot]
enabled                  = true   # default true
expand_rootfs            = true   # default true — grow rootfs partition to fill the medium
regenerate_ssh_host_keys = true   # default true — new unique host keys per device
regenerate_machine_id    = true   # default true — unique /etc/machine-id per device
hostname_from_mac        = false  # default false — set hostname to alpine-<mac_suffix>
run_hooks                = []     # optional — shell scripts run inside chroot on first boot
```

| Field | Type | Default | Notes |
|---|---|---|---|
| `enabled` | bool | `true` | `false` skips generating the firstboot service entirely. |
| `expand_rootfs` | bool | `true` | Calls `resize2fs` (ext4) or `btrfs filesystem resize` to fill the storage device. |
| `regenerate_ssh_host_keys` | bool | `true` | Runs `ssh-keygen -A`. Without this, all flashed devices share the same host key. |
| `regenerate_machine_id` | bool | `true` | Writes a fresh `/etc/machine-id`. Required for correct systemd/journald behavior. |
| `hostname_from_mac` | bool | `false` | Sets hostname to `alpine-XXXX` where `XXXX` is the last 4 hex digits of `eth0` MAC. |
| `run_hooks` | array of strings | `[]` | Paths to shell scripts executed inside the chroot on first boot. |

---

### [signing]

Sign the compressed output image with `minisign`. Produces `output.img.xz.minisig` alongside the image.

```toml
[signing]
enabled      = true
key_path     = "~/.config/alpine-sbc-builder/minisign.key"   # path to private key
# key_env    = "SBC_SIGNING_KEY"      # env var containing key path (takes priority over key_path)
# password_env = "SBC_SIGNING_PASSWORD"  # env var containing key password
```

| Field | Type | Notes |
|---|---|---|
| `enabled` | bool | `false` skips signing entirely. |
| `key_path` | string | Path to minisign private key. `~` is expanded. |
| `key_env` | string | Name of env var that holds the key path. Takes priority over `key_path`. |
| `password_env` | string | Name of env var that holds the key password. Passed via stdin to `minisign`. |

**Generate a signing key:**

```bash
minisign -G -p ~/.config/alpine-sbc-builder/minisign.pub \
             -s ~/.config/alpine-sbc-builder/minisign.key
```

**Verify a signed image:**

```bash
minisign -V -p ~/.config/alpine-sbc-builder/minisign.pub \
            -m alpine-orangepi5plus.img.xz
```

---

### [cve]

Fetch Alpine SecDB CVE feeds at build time and report vulnerabilities in installed packages.

```toml
[cve]
enabled          = true    # default true
fail_on_critical = false   # default false — set true to abort build on unfixed critical CVEs
```

| Field | Type | Default | Notes |
|---|---|---|---|
| `enabled` | bool | `true` | `false` skips CVE fetching. Useful for air-gapped or offline builds. |
| `fail_on_critical` | bool | `false` | `true` causes the build to fail if any installed package has an unfixed critical CVE. |

The CVE report is written to `build/cve-report.md`.

---

### [publish]

Upload build artifacts after the image is complete. One `method` is active at a time.

#### method = "github"

Publish to GitHub Releases.

```toml
[publish]
method = "github"

[publish.github]
repo        = "youruser/your-repo"      # GitHub owner/repo
token_env   = "GITHUB_TOKEN"            # env var containing a PAT with releases:write
tag_pattern = "alpine-{board}-{date}"  # release tag (supports {board}, {date}, {version})
```

#### method = "rsync"

Rsync artifacts to a remote server.

```toml
[publish]
method = "rsync"

[publish.rsync]
dest = "user@cdn.example.com:/srv/images/alpine/"
```

#### method = "s3"

Upload to an S3-compatible bucket.

```toml
[publish]
method = "s3"

[publish.s3]
bucket = "my-alpine-images"
prefix = "sbc/orangepi5plus/"   # optional key prefix
region = "us-east-1"
```

Credentials are read from the standard AWS environment variables (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`) or `~/.aws/credentials`.

#### method = "local"

Copy artifacts to a local directory.

```toml
[publish]
method = "local"

[publish.local]
path = "/mnt/nas/images/alpine"
```

---

### [hooks]

Run custom shell scripts at specific points in the build pipeline. Host hooks run on the build machine; chroot hooks run inside the aarch64 bwrap chroot.

```toml
[hooks]
pre_build    = ["./hooks/check-env.sh"]
post_validate = []
post_kernel  = ["./hooks/copy-dtb-overlays.sh"]
post_uboot   = []
post_rootfs  = ["./hooks/customize-rootfs.sh", "./hooks/set-wallpaper.sh"]
pre_image    = ["./hooks/final-check.sh"]
post_image   = ["./hooks/compress-extra.sh"]
pre_publish  = ["./hooks/sign-checksums.sh"]
post_publish = ["./hooks/notify-slack.sh"]
```

| Hook | Runs when |
|---|---|
| `pre_build` | Before phase 1 (validate). Good for environment checks. |
| `post_validate` | After config + host dep validation passes. |
| `post_kernel` | After kernel artifacts are ready. |
| `post_uboot` | After U-Boot binary is ready. |
| `post_rootfs` | After the rootfs directory is fully populated. **Most customization goes here.** |
| `pre_image` | Before the raw `.img` is assembled from the rootfs. |
| `post_image` | After the image is assembled and compressed. |
| `pre_publish` | Before publish phase starts. |
| `post_publish` | After all publish methods complete. |

Hook scripts receive environment variables: `BUILD_DIR`, `BOARD`, `ALPINE_VERSION`, `OUTPUT_IMAGE`.

**Example hook — add a custom motd:**

```bash
#!/bin/sh
# hooks/customize-rootfs.sh
cat > "$BUILD_DIR/chroot/etc/motd" <<'EOF'
Welcome to Alpine Linux on Orange Pi 5 Plus
EOF
```

---

### Config inheritance

A config can extend a base config with `extends`. The child overrides scalar fields and union-merges list fields.

```toml
# base.toml — shared across all boards
[image]
alpine_version = "edge"
timezone = "UTC"
image_size_mib = 2048

[[users]]
name = "admin"
password_hash = "$6$..."
groups = ["wheel"]
ssh_keys = ["ssh-ed25519 AAAA... ci@build"]

[packages]
install = ["alpine-base", "openrc", "openssh", "doas"]

[services]
enable = ["sshd"]
```

```toml
# orangepi5plus.toml — board-specific config
extends = "../base.toml"

[image]
board    = "orangepi5plus"   # adds/overrides board
hostname = "opi5plus"

[packages]
install = ["podman"]         # union-merged with base install list

[services]
enable = ["chronyd"]         # union-merged: final list = ["sshd", "chronyd"]
```

**Merge rules:**

| Field type | Behavior |
|---|---|
| `packages.install`, `packages.repositories`, `services.enable` | Union-merged (child + parent, deduped) |
| All other scalars and tables | Child value overrides parent |
| `[[users]]` array | Child replaces parent entirely |

Inheritance is single-level only. A child config cannot chain through multiple parents.

---

### Board variants

A board variant overlays a secondary `.toml` file on top of `board.toml` for hardware with the same SoC but different peripherals (e.g. Orange Pi 5 vs Orange Pi 5 Plus).

```toml
[image]
board   = "orangepi5"
variant = "plus"      # loads boards/orangepi5/variants/plus.toml
```

`board.name` and `board.soc_family` are immutable — variants cannot change the SoC family.

---

### Output filename templates

The `image.output` field supports three tokens:

| Token | Expands to |
|---|---|
| `{board}` | Value of `image.board` |
| `{version}` | Value of `image.alpine_version` |
| `{date}` | Build date in `YYYYMMDD` format |

**Example:**

```toml
[image]
output = "alpine-{board}-{version}-{date}.img"
# Result: alpine-orangepi5plus-edge-20250117.img
```

If `output` is omitted, the filename defaults to `alpine-{board}-{version}.img`.

---

## Complete examples

### Minimal — fastest build, single SSH user

```toml
[image]
board          = "orangepi5plus"
alpine_version = "edge"
hostname       = "myboard"
timezone       = "UTC"
image_size_mib = 2048

[[users]]
name          = "admin"
password_hash = "$6$rounds=10000$randomsalt$hashgoeshere"
groups        = ["wheel"]
ssh_keys      = ["ssh-ed25519 AAAA... user@laptop"]
primary       = true

[packages]
install = [
    "alpine-base", "openrc", "busybox",
    "openssh", "doas", "ifupdown-ng", "dhcpcd",
]

[services]
enable = ["sshd"]
```

---

### Server — hardened, podman rootless, CVE check

```toml
[image]
board          = "orangepi5plus"
alpine_version = "3.21"
hostname       = "srv01"
timezone       = "Europe/Berlin"
image_size_mib = 8192
output         = "alpine-server-{board}-{version}-{date}.img"
rootfs_type    = "ext4"

[[users]]
name          = "ops"
password_hash = "$6$rounds=10000$saltsalt$hash..."
groups        = ["wheel", "netdev", "video"]
ssh_keys      = [
    "ssh-ed25519 AAAA... ops@workstation",
    "ssh-ed25519 BBBB... ops@laptop",
]
primary       = true

[[users]]
name          = "deploy"
password_hash = "$6$rounds=10000$saltsalt2$hash2..."
groups        = ["netdev"]
ssh_keys      = ["ssh-ed25519 CCCC... ci@pipeline"]

[sudo]
use_doas         = true
require_password = true

[packages]
base    = ["alpine-base", "openrc", "busybox", "mkinitfs", "e2fsprogs", "util-linux"]
network = ["ifupdown-ng", "dhcpcd", "openssh", "nftables", "curl", "wireguard-tools"]
system  = ["doas", "htop", "chrony", "logrotate", "eudev", "dcron"]
extra   = ["podman", "fuse-overlayfs", "slirp4netns", "git", "tmux"]

[packages.repositories]
self_hosted = "https://pkg.example.com/alpine/v3.21/main"

[services]
enable = ["sshd", "chronyd", "nftables", "crond", "udev"]

[security.ssh]
permit_root_login         = false
max_auth_tries            = 3
login_grace_time_secs     = 30
client_alive_interval_secs = 120
client_alive_count_max    = 3
allow_tcp_forwarding      = false

[security.sysctl]
enabled = true
extra   = { "vm.swappiness" = "10" }

[security.firewall]
enabled              = true
ssh_port             = 22
additional_tcp_ports = [443]
allow_ping           = true

[firstboot]
enabled                  = true
expand_rootfs            = true
regenerate_ssh_host_keys = true
regenerate_machine_id    = true
hostname_from_mac        = false

[cve]
enabled          = true
fail_on_critical = true

[signing]
enabled   = true
key_path  = "~/.config/alpine-sbc-builder/minisign.key"
password_env = "SBC_SIGNING_PASSWORD"

[kernel]
mode = "build"

[kernel.build]
source    = "https://github.com/armbian/linux-rockchip.git"
branch    = "rk-6.1-rkr4.1"
defconfig = "rockchip_linux_defconfig"
config_fragments = ["boards/orangepi5plus/rk3588-server.config"]

[uboot]
mode = "prebuilt"
url  = "https://github.com/example/uboot-builds/releases/latest/download/uboot-opi5plus.bin"
sha256 = ""

[publish]
method = "rsync"

[publish.rsync]
dest = "user@cdn.example.com:/srv/images/"

[hooks]
post_rootfs  = ["./hooks/add-motd.sh"]
post_publish = ["./hooks/notify.sh"]
```

---

### CI — inherits base, uses prebuilt firmware, passwordless deploy

```toml
# ci.toml — layered on top of base.toml
extends = "base.toml"

[image]
board          = "orangepi5plus"
hostname       = "ci-runner-01"
image_size_mib = 4096

[[users]]
name          = "runner"
password_plain = "ci-only-throwaway"
groups        = ["wheel", "netdev"]
ssh_keys      = ["ssh-ed25519 DDDD... ci@jenkins"]

[sudo]
use_doas         = true
require_password = false

[boot_firmware]
base_url = "https://ci-artifacts.internal/firmware/orangepi5plus/latest"

[firstboot]
expand_rootfs            = true
regenerate_ssh_host_keys = true
regenerate_machine_id    = true

[cve]
enabled = false

[signing]
enabled = false
```

---

## How it works

```
Phase 1  VALIDATE   — check config + host tools + board.toml deep validation
Phase 2  PREPARE    — download Alpine minirootfs (cached, sha256 verified); pin APKINDEX
Phase 3  KERNEL     — build kernel in aarch64 bwrap chroot (make ARCH=arm64, no root)
Phase 4  UBOOT      — download prebuilt or build U-Boot
Phase 5  ROOTFS     — assemble rootfs: apk install, users, services, hardening, firstboot
Phase 6  IMAGE      — partition + populate raw .img (no root, no loop devices)
Phase 7  PUBLISH    — upload to GitHub Releases / rsync / S3 / local (optional)

Post-build: verify image, sign with minisign, generate build documentation, CVE report
```

All phases run without root. Chroot is done with `bwrap` (bubblewrap) + `qemu-aarch64-static`. The ext4 rootfs partition is populated using `mke2fs -d` which creates a filesystem from a directory without mounting it.

## Reproducibility

`alpine2sbc` writes a `build.lock` file recording:

- Alpine minirootfs SHA-256
- Kernel source commit hash and config hash
- All installed APK package versions
- U-Boot binary SHA-256
- Image SHA-256

Re-run with `--locked` to verify all inputs match the lock file. Use `--update-lock` to refresh it.

## Adding a board

1. Create `boards/{board_name}/board.toml` — partition layout, DTB name, console, U-Boot offsets.
2. Optionally add kernel config fragments (`*.config`) and boot files (`boot/`) in the same directory.
3. For board variants, add `boards/{board_name}/variants/{variant_name}.toml`.
4. No Rust changes needed for standard Rockchip/extlinux boards.

See `boards/orangepi5plus/board.toml` for a complete example.

## Current status

| Phase | Status |
|---|---|
| 1 — validate | Works |
| 2 — prepare | Works |
| 3 — kernel build | Works — kernel compiles fully |
| 4 — U-Boot | In progress — build reaches compilation stage |
| 5 — rootfs | Untested |
| 6 — image | In progress — partition + vfat boot works; ext4 rootfs population fix applied |
| 7 — publish | Untested |

All supporting modules (signing, CVE check, flash, health checks, firstboot, config inheritance, variants) are implemented and unit-tested. End-to-end wiring pending.

See `CLAUDE.md` for implementation notes, architectural decisions, and known issue fixes.
