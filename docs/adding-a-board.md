# SPDX-License-Identifier: AGPL-3.0-or-later

# Adding a Board to alpine2sbc

This guide walks through defining a new board in `boards/{board}/board.toml`.

## Checklist before you start

- [ ] Datasheet and schematic for the SoC and carrier board
- [ ] Confirmed kernel tree with DTS support (check `arch/arm64/boot/dts/rockchip/`)
- [ ] Known working U-Boot defconfig (check `configs/` in the U-Boot tree)
- [ ] Debug serial port details (device name + baud rate)
- [ ] Partition layout from the board vendor or existing images

## Step 1: Create the board directory

```
boards/
└── {board}/
    ├── board.toml
    └── boot/          # optional firmware files
```

## Step 2: Fill in board.toml

Mandatory fields:

```toml
[board]
name = "myboard"           # must match directory name, [a-z0-9_-]
display_name = "My Board"
soc = "rk3588"             # must be in the known SoC list
arch = "aarch64"
dts = "rk3588-myboard"     # DTS base name WITHOUT .dts extension

[kernel]
source = "https://github.com/armbian/linux-rockchip.git"
branch = "rk-6.1-rkr4"
defconfig = "rockchip_linux_defconfig"
config_fragments = []

[boot]
loader = "extlinux"
console = "ttyS2,1500000"  # device,baud — baud must be a standard value
root_part_label = "rootfs"
extra_cmdline = ""         # do NOT include root=, rootwait, rootfstype=, init=
```

## Step 3: Diagram the partition layout

Draw it on paper first. Common Rockchip RK3588 layout:

```
Offset 0     : GPT header
Offset 32 KiB: idbloader.img (U-Boot first-stage)
Offset 16 MiB: u-boot.itb   (U-Boot second-stage)
Offset 32 MiB: boot partition (FAT32, 128 MiB, kernel + DTBs + extlinux.conf)
Offset 160 MiB: rootfs (ext4, fills remainder)
```

Critical checks:
- U-Boot regions must NOT overlap any partition
- Only one `size_mib = 0` partition (fill/remainder)
- Exactly one partition with `mountpoint = "/"`

## Step 4: SoC-specific bootloader values

### Rockchip (RK3588/RK3588S)

```toml
[partitions]
scheme = "gpt"             # Rockchip REQUIRES GPT
uboot_offset_kib = 32      # idbloader.img at 32 KiB
uboot_itb_offset_kib = 16384  # u-boot.itb at 16 MiB
```

### Allwinner (H616/H618)

```toml
[partitions]
scheme = "mbr"
uboot_offset_kib = 8       # SPL at 8 KiB
```

## Step 5: Find the correct DTS

```bash
# In the kernel tree:
find arch/arm64/boot/dts -name "*.dts" | grep -i myboard
# Verify it's referenced in the Makefile:
grep -r "myboard" arch/arm64/boot/dts/rockchip/Makefile
```

The DTS name in `board.toml` must match the filename without `.dts` extension.

## Step 6: Run the builder validator

```bash
alpine2sbc validate --config config.toml
```

This runs static and dynamic checks on your `board.toml`.

## Step 7: Hardware verification checklist

After flashing and booting:

- [ ] Serial output visible at the configured baud rate
- [ ] U-Boot prompt reachable
- [ ] Kernel boots to login prompt
- [ ] Network interfaces come up (eth0, etc.)
- [ ] SSH accessible with configured keys
- [ ] NVMe / eMMC / SD accessible
- [ ] `dmesg` shows no critical errors

## Troubleshooting

**No serial output after power-on:**
- Verify console device and baud rate in `board.toml`
- Confirm U-Boot is at the correct offset (use `hexdump -C image.img | head` to check for RKSD magic)

**Kernel panic at boot:**
- Check that the DTS name is correct and matches the physical board
- Verify `root_part_label` matches the actual rootfs partition label

**SSH not working on first boot:**
- Check `firstboot.log` at `/var/log/firstboot.log` via serial console
- Confirm SSH host keys were regenerated
