#!/usr/bin/env sh
# Fetch an Alpine kernel and the drivers MooRust loads at boot.
#   KERNEL_FLAVOR=virt (default)  small, for QEMU/KVM      -> build/
#   KERNEL_FLAVOR=lts             real x86_64 hardware     -> build/lts/
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
FLAVOR="${KERNEL_FLAVOR:-virt}"
MIRROR="https://dl-cdn.alpinelinux.org/alpine/latest-stable/main/x86_64"
case "$FLAVOR" in
    virt) OUT="$ROOT_DIR/build" ;;
    lts) OUT="$ROOT_DIR/build/lts" ;;
    *) echo "KERNEL_FLAVOR must be virt or lts" >&2; exit 1 ;;
esac

# Wanted drivers; their dependencies are added automatically, absent ones are skipped.
WANTED="virtio_pci virtio_net virtio_blk virtio_scsi
    e1000 e1000e igb igc ixgbe r8169 realtek tg3
    ahci nvme sd_mod sr_mod usb_storage uas xhci_pci ehci_pci usbhid hid_generic
    ext4 overlay
    nf_tables nft_ct nft_masq nft_chain_nat
    simpledrm bochs virtio_gpu"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "[kernel] Querying latest Alpine linux-$FLAVOR version..."
VER="$(curl -fsSL "$MIRROR/APKINDEX.tar.gz" | tar -xzO APKINDEX 2>/dev/null | awk -v pkg="P:linux-$FLAVOR" '
    $0 == pkg { found = 1; next }
    found && /^V:/ { print substr($0, 3); exit }
')"
[ -n "$VER" ] || { echo "Error: could not resolve linux-$FLAVOR from $MIRROR" >&2; exit 1; }

PKG="linux-$FLAVOR-${VER}.apk"
KVER="${VER%-r*}-${VER##*-r}-$FLAVOR"
echo "[kernel] Downloading $PKG..."
curl -fL "$MIRROR/$PKG" -o "$WORK/$PKG"

mkdir -p "$OUT"
tar -xzf "$WORK/$PKG" -O boot/vmlinuz-$FLAVOR > "$OUT/bzImage" 2>/dev/null
tar -xzf "$WORK/$PKG" -O "lib/modules/$KVER/modules.dep" > "$WORK/modules.dep" 2>/dev/null

# Dependencies first, each module once.
awk -v wanted="$WANTED" '
    function norm(path,   n) { n = path; sub(/.*\//, "", n); sub(/\.ko.*/, "", n); gsub(/-/, "_", n); return n }
    function emit(m,   i, n, list) {
        if (m in seen) return
        seen[m] = 1
        n = split(deps[m], list, " ")
        for (i = 1; i <= n; i++) emit(list[i])
        print m
    }
    { m = $1; sub(/:$/, "", m); deps[m] = $0; sub(/^[^:]*: */, "", deps[m]); byname[norm(m)] = m }
    END { n = split(wanted, w); for (i = 1; i <= n; i++) if (w[i] in byname) emit(byname[w[i]]) }
' "$WORK/modules.dep" > "$WORK/order"

sed "s|^|lib/modules/$KVER/|" "$WORK/order" > "$WORK/files"
tar -xzf "$WORK/$PKG" -C "$WORK" -T "$WORK/files" 2>/dev/null

rm -rf "$OUT/modules"
mkdir -p "$OUT/modules"
index=0
while read -r path; do
    index=$((index + 1))
    name="$(basename "$path" .gz)"
    gzip -dc "$WORK/lib/modules/$KVER/$path" > "$OUT/modules/$(printf '%03d' "$index")-$name"
done < "$WORK/order"

echo "[kernel] Done: $OUT/bzImage ($(du -h "$OUT/bzImage" | cut -f1)), $index modules ($(du -sh "$OUT/modules" | cut -f1))"
