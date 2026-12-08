#!/usr/bin/env sh
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
KERNEL="${KERNEL:-$ROOT_DIR/build/bzImage}"
INITRD="${INITRD:-$ROOT_DIR/build/initramfs.cpio.gz}"
SSH_PORT="${SSH_PORT:-2222}"
# Loopback only by default; set SSH_BIND=0.0.0.0 to expose the guest to the network.
SSH_BIND="${SSH_BIND:-127.0.0.1}"

if [ ! -f "$KERNEL" ]; then
    echo "Error: Kernel image not found at $KERNEL" >&2
    echo "Run ./scripts/fetch-kernel.sh or set KERNEL=/path/to/bzImage" >&2
    exit 1
fi

if [ ! -f "$INITRD" ]; then
    echo "Error: initramfs not found at $INITRD" >&2
    echo "Run ./scripts/build-initramfs.sh first." >&2
    exit 1
fi

# A disk made by scripts/make-disk.sh is attached automatically.
DISK="${DISK:-$ROOT_DIR/build/persist.img}"
if [ -f "$DISK" ]; then
    set -- -drive "file=$DISK,format=raw,if=virtio" "$@"
fi

exec qemu-system-x86_64 \
    -kernel "$KERNEL" \
    -initrd "$INITRD" \
    -nographic \
    -m 256M \
    -no-reboot \
    -netdev "user,id=net0,hostfwd=tcp:${SSH_BIND}:${SSH_PORT}-:22" \
    -device virtio-net-pci,netdev=net0 \
    -append "console=ttyS0" \
    "$@"
