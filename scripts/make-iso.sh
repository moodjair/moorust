#!/usr/bin/env sh
# Build a hybrid ISO that boots on BIOS and UEFI, from CD or written to a USB stick.
# Needs: grub-mkrescue (grub-pc-bin, grub-efi-amd64-bin), xorriso, mtools.
#
# Two editions: EDITION=cli (default) builds "MooRust CLI", EDITION=gui builds "MooRust"
# with the desktop.
#
# For real hardware (add EDITION=gui to the second command for the desktop):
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
EDITION="${EDITION:-cli}"
case "$EDITION" in
    cli) BASE=moorust-cli TITLE="MooRust CLI" INITRD="initramfs.cpio.gz" ;;
    gui) BASE=moorust TITLE="MooRust" INITRD="initramfs-gui.cpio.gz" ;;
    *) echo "EDITION must be cli or gui" >&2; exit 1 ;;
esac
case "$FLAVOR" in lts) NAME="$BASE-$VERSION" ;; *) NAME="$BASE-$VERSION-vm" ;; esac
ISO="${ISO:-$ROOT_DIR/build/$NAME.iso}"

[ -f "$SRC/bzImage" ] || { echo "Run KERNEL_FLAVOR=$FLAVOR ./scripts/fetch-kernel.sh first" >&2; exit 1; }
for tool in grub-mkrescue xorriso mformat; do
    command -v "$tool" >/dev/null 2>&1 || { echo "Missing tool: $tool" >&2; exit 1; }
done

EDITION="$EDITION" MODULES_DIR="$SRC/modules" OUTPUT="$SRC/$INITRD" "$ROOT_DIR/scripts/build-initramfs.sh"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/boot/grub"
cp "$SRC/bzImage" "$STAGE/boot/"
cp "$SRC/$INITRD" "$STAGE/boot/initramfs.cpio.gz"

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

menuentry "$TITLE $VERSION (screen and keyboard)" {
    linux /boot/bzImage console=ttyS0,115200 console=tty0 moorust.wait=5
    initrd /boot/initramfs.cpio.gz
}
menuentry "$TITLE $VERSION (serial console, 115200)" {
    linux /boot/bzImage console=tty0 console=ttyS0,115200 moorust.wait=5
    initrd /boot/initramfs.cpio.gz
}
menuentry "$TITLE $VERSION (ignore the persistent disk)" {
    linux /boot/bzImage console=ttyS0,115200 console=tty0 moorust.nopersist
    initrd /boot/initramfs.cpio.gz
}
menuentry "$TITLE $VERSION (serial console, ignore the persistent disk)" {
    linux /boot/bzImage console=tty0 console=ttyS0,115200 moorust.nopersist
    initrd /boot/initramfs.cpio.gz
}
CFG

if [ "$EDITION" = gui ]; then
    cat >> "$STAGE/boot/grub/grub.cfg" <<CFG
menuentry "$TITLE $VERSION (text console, no desktop)" {
    linux /boot/bzImage console=ttyS0,115200 console=tty0 moorust.text moorust.wait=5
    initrd /boot/initramfs.cpio.gz
}
CFG
fi

grub-mkrescue -o "$ISO" "$STAGE" >/dev/null 2>&1 || { echo "grub-mkrescue failed" >&2; exit 1; }
echo "[iso] Done: $ISO ($(du -h "$ISO" | cut -f1))"
