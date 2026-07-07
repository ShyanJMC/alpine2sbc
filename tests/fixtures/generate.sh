# SPDX-License-Identifier: AGPL-3.0-or-later

#!/bin/sh
# Regenerate binary test fixtures. Run manually; commit outputs.
set -e

FIXTURES="$(dirname "$0")"

# ARM64 kernel magic: MZ at offset 0, ARMd at offset 0x38
python3 - <<'EOF'
import struct, os

buf = bytearray(512)
# MZ magic at offset 0
buf[0:2] = b'MZ'
# ARMd magic at offset 0x38
buf[0x38:0x3c] = b'ARMd'
with open('dummy_kernel.bin', 'wb') as f:
    f.write(buf)
print("dummy_kernel.bin created")
EOF

# DTB magic: D0 0D FE ED, then 4-byte big-endian total size
python3 - <<'EOF'
import struct

hdr = bytearray(8)
hdr[0:4] = bytes([0xD0, 0x0D, 0xFE, 0xED])
total_size = 64
struct.pack_into('>I', hdr, 4, total_size)
buf = hdr + bytearray(total_size - 8)
with open('dummy_dtb.bin', 'wb') as f:
    f.write(buf)
print("dummy_dtb.bin created")
EOF

# Rockchip idbloader: RKSD magic
python3 - <<'EOF'
buf = bytearray(512)
buf[0:4] = b'RKSD'
with open('dummy_idbloader.bin', 'wb') as f:
    f.write(buf)
print("dummy_idbloader.bin created")
EOF

# Minimal initramfs: just /init
(
  tmp=$(mktemp -d)
  printf '#!/bin/sh\nexec /bin/sh\n' > "$tmp/init"
  chmod +x "$tmp/init"
  (cd "$tmp" && find . | cpio -H newc -o 2>/dev/null | gzip -9) > dummy_initramfs.cpio.gz
  rm -rf "$tmp"
  echo "dummy_initramfs.cpio.gz created"
)

mv dummy_kernel.bin dummy_dtb.bin dummy_idbloader.bin dummy_initramfs.cpio.gz "$FIXTURES/"
echo "All fixtures generated in $FIXTURES/"
