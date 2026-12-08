#!/usr/bin/env sh
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BUILD_DIR="$ROOT_DIR/build"
MOD_DIR="$BUILD_DIR/modules"
OUTPUT="$BUILD_DIR/bzImage"
MIRROR="https://dl-cdn.alpinelinux.org/alpine/latest-stable/main/x86_64"

mkdir -p "$BUILD_DIR" "$MOD_DIR"

echo "[kernel] Querying latest Alpine linux-virt version..."
VER="$(curl -fsSL "$MIRROR/APKINDEX.tar.gz" | tar -xzO APKINDEX | awk '
    $0 == "P:linux-virt" { found = 1; next }
    found && /^V:/ { print substr($0, 3); exit }
')"

if [ -z "$VER" ]; then
    echo "Error: Could not resolve linux-virt version from $MIRROR" >&2
    exit 1
fi

PKG="linux-virt-${VER}.apk"
echo "[kernel] Downloading $PKG..."
TMP_APK="$BUILD_DIR/$PKG"
curl -fL "$MIRROR/$PKG" -o "$TMP_APK"

echo "[kernel] Extracting boot/vmlinuz-virt -> $OUTPUT..."
tar -xzf "$TMP_APK" -O boot/vmlinuz-virt > "$OUTPUT"

echo "[kernel] Extracting QEMU NIC modules -> $MOD_DIR..."
KVER="${VER%-r*}-0-virt"
extract_mod() {
    src="$1"
    dst="$2"
    if tar -xzf "$TMP_APK" -O "$src" 2>/dev/null | gzip -d > "$MOD_DIR/$dst"; then
        echo "  + $dst"
    else
        rm -f "$MOD_DIR/$dst"
    fi
}

extract_mod "lib/modules/${KVER}/kernel/net/core/failover.ko.gz" "01-failover.ko"
extract_mod "lib/modules/${KVER}/kernel/drivers/net/net_failover.ko.gz" "02-net_failover.ko"
extract_mod "lib/modules/${KVER}/kernel/drivers/net/virtio_net.ko.gz" "03-virtio_net.ko"
extract_mod "lib/modules/${KVER}/kernel/drivers/net/ethernet/intel/e1000/e1000.ko.gz" "04-e1000.ko"

rm -f "$TMP_APK"
echo "[kernel] Done: $OUTPUT ($(du -h "$OUTPUT" | cut -f1))"
