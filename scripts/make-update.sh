#!/usr/bin/env sh
# Pack the current kernel and initramfs for `moorust update`.
#   ./scripts/make-update.sh
#   ssh root@server moorust update - --reboot < build/moorust-cli-$(cat VERSION)-vm.update.tar
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FLAVOR="${KERNEL_FLAVOR:-virt}"
case "$FLAVOR" in
    virt) SRC="$ROOT_DIR/build" ;;
    lts) SRC="$ROOT_DIR/build/lts" ;;
    *) echo "KERNEL_FLAVOR must be virt or lts" >&2; exit 1 ;;
esac
VERSION="$(cat "$ROOT_DIR/VERSION")"
case "$FLAVOR" in lts) NAME="moorust-cli-$VERSION" ;; *) NAME="moorust-cli-$VERSION-vm" ;; esac
OUT="${OUT:-$ROOT_DIR/build/$NAME.update.tar}"

[ -f "$SRC/bzImage" ] || { echo "Run KERNEL_FLAVOR=$FLAVOR ./scripts/fetch-kernel.sh first" >&2; exit 1; }
MODULES_DIR="$SRC/modules" OUTPUT="$SRC/initramfs.cpio.gz" "$ROOT_DIR/scripts/build-initramfs.sh"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp "$SRC/bzImage" "$STAGE/vmlinuz"
cp "$SRC/initramfs.cpio.gz" "$STAGE/initrd"
(cd "$STAGE" && sha256sum vmlinuz initrd > SHA256SUMS)
tar -C "$STAGE" -cf "$OUT" vmlinuz initrd SHA256SUMS
echo "[update] Done: $OUT ($(du -h "$OUT" | cut -f1))"
