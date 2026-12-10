#!/usr/bin/env sh
# Send the current build to an installed MooRust over SSH; it keeps its data and goes back
# to the old version by itself if the new one does not come up with a network.
#   EDITION=gui KERNEL_FLAVOR=lts ./scripts/make-iso.sh
#   ./scripts/push-update.sh root@192.168.70.230 [--no-reboot]
set -eu
HOST="${1:?usage: push-update.sh USER@HOST [--no-reboot]}"
REBOOT=--reboot
[ "${2:-}" != --no-reboot ] || REBOOT=
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
# Signed if there is a key (scripts/make-bundle.sh makes the same bundle).
if [ -f "${UPDATE_KEY:-$HOME/.config/moorust/update.key}" ]; then
    EDITION="${EDITION:-gui}" KERNEL_FLAVOR="${KERNEL_FLAVOR:-lts}" "$ROOT_DIR/scripts/make-bundle.sh"
    BUNDLE="$ROOT_DIR/build/moorust-$(cat "$ROOT_DIR/VERSION").bundle"
else
    STAGE="$(mktemp -d)"
    trap 'rm -rf "$STAGE"' EXIT
    cp "$ROOT_DIR/build/lts/bzImage" "$STAGE/vmlinuz"
    cp "$ROOT_DIR/build/lts/initramfs-gui.cpio.gz" "$STAGE/initrd"
    (cd "$STAGE" && sha256sum vmlinuz initrd > SHA256SUMS)
    BUNDLE="$STAGE/bundle.tar"
    tar -C "$STAGE" -cf "$BUNDLE" vmlinuz initrd SHA256SUMS
fi
ssh "$HOST" "moorust update - $REBOOT" < "$BUNDLE"
