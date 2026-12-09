#!/usr/bin/env sh
# Build a hybrid ISO that boots on BIOS and UEFI, from CD or written to a USB stick.
# Needs: grub-mkrescue (grub-pc-bin, grub-efi-amd64-bin), xorriso, mtools.
#
# For real hardware:
#   KERNEL_FLAVOR=lts ./scripts/fetch-kernel.sh
#   KERNEL_FLAVOR=lts ./scripts/make-iso.sh
#   sudo dd if=build/moorust-cli-$(cat VERSION).iso of=/dev/sdX bs=4M oflag=sync   # ERASES /dev/sdX
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FLAVOR="${KERNEL_FLAVOR:-virt}"
case "$FLAVOR" in
    virt) SRC="$ROOT_DIR/build" ;;
    lts) SRC="$ROOT_DIR/build/lts" ;;
    *) echo "KERNEL_FLAVOR must be virt or lts" >&2; exit 1 ;;
esac
VERSION="$(cat "$ROOT_DIR/VERSION")"
# moorust-cli-VERSION.iso is for real hardware (lts kernel); -vm is for QEMU and other virtual machines.
case "$FLAVOR" in lts) NAME="moorust-cli-$VERSION" ;; *) NAME="moorust-cli-$VERSION-vm" ;; esac
ISO="${ISO:-$ROOT_DIR/build/$NAME.iso}"

[ -f "$SRC/bzImage" ] || { echo "Run KERNEL_FLAVOR=$FLAVOR ./scripts/fetch-kernel.sh first" >&2; exit 1; }
for tool in grub-mkrescue xorriso mformat; do
    command -v "$tool" >/dev/null 2>&1 || { echo "Missing tool: $tool" >&2; exit 1; }
done

MODULES_DIR="$SRC/modules" OUTPUT="$SRC/initramfs.cpio.gz" "$ROOT_DIR/scripts/build-initramfs.sh"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/boot/grub"
cp "$SRC/bzImage" "$SRC/initramfs.cpio.gz" "$STAGE/boot/"

# The last console= is the one that gets the shell.
cat > "$STAGE/boot/grub/grub.cfg" <<CFG
set timeout=3
set default=0
insmod all_video
set gfxpayload=keep
# Show the menu on the serial port too, if there is one.
if serial --unit=0 --speed=115200; then
    terminal_input console serial
    terminal_output console serial
fi

menuentry "MooRust CLI $VERSION (screen and keyboard)" {
    linux /boot/bzImage console=ttyS0,115200 console=tty0 quiet moorust.wait=5
    initrd /boot/initramfs.cpio.gz
}
menuentry "MooRust CLI $VERSION (serial console, 115200)" {
    linux /boot/bzImage console=tty0 console=ttyS0,115200 moorust.wait=5
    initrd /boot/initramfs.cpio.gz
}
menuentry "MooRust CLI $VERSION (ignore the persistent disk)" {
    linux /boot/bzImage console=ttyS0,115200 console=tty0 moorust.nopersist
    initrd /boot/initramfs.cpio.gz
}
CFG

grub-mkrescue -o "$ISO" "$STAGE" >/dev/null 2>&1 || { echo "grub-mkrescue failed" >&2; exit 1; }
echo "[iso] Done: $ISO ($(du -h "$ISO" | cut -f1))"
