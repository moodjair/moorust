#!/usr/bin/env sh
# A signed update bundle for installed systems: build/moorust[-cli]-VERSION.bundle
#   KERNEL_FLAVOR=lts EDITION=gui ./scripts/make-bundle.sh      (build the ISO or image first)
# The private key is made on first use in ~/.config/moorust/update.key. Keep it safe and
# backed up: systems built with its public half only accept updates signed with it.
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BUILD_DIR="$ROOT_DIR/build"
FLAVOR="${KERNEL_FLAVOR:-virt}"
EDITION="${EDITION:-cli}"
KEY="${UPDATE_KEY:-$HOME/.config/moorust/update.key}"
case "$FLAVOR" in lts) DIR="$BUILD_DIR/lts" ;; *) DIR="$BUILD_DIR" ;; esac
case "$EDITION" in gui) INITRD="$DIR/initramfs-gui.cpio.gz"; NAME=moorust ;; *) INITRD="$DIR/initramfs.cpio.gz"; NAME=moorust-cli ;; esac
[ "$FLAVOR" = lts ] || NAME="$NAME-vm"
OUT="$BUILD_DIR/$NAME-$(cat "$ROOT_DIR/VERSION").bundle"

if [ ! -f "$KEY" ]; then
    mkdir -p "$(dirname "$KEY")"
    (umask 077; openssl genpkey -algorithm ed25519 -out "$KEY")
    echo "[bundle] New signing key: $KEY (back it up; rebuild the image so it carries the public half)"
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
cp "$DIR/bzImage" "$STAGE/vmlinuz"
cp "$INITRD" "$STAGE/initrd"
# Written by build-initramfs.sh next to the initramfs: the build the image says it is.
[ -f "$INITRD.release" ] || { echo "[bundle] $INITRD.release is missing: build the image again" >&2; exit 1; }
cp "$INITRD.release" "$STAGE/release"
(cd "$STAGE" && sha256sum vmlinuz initrd release > SHA256SUMS)
openssl pkeyutl -sign -rawin -inkey "$KEY" -in "$STAGE/SHA256SUMS" -out "$STAGE/SHA256SUMS.sig"
tar -C "$STAGE" -cf "$OUT" vmlinuz initrd release SHA256SUMS SHA256SUMS.sig
echo "[bundle] Done: $OUT ($(du -h "$OUT" | cut -f1))"
