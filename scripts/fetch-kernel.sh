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
    i40e ice mlx4_en mlx5_core bnxt_en bnx2 bnx2x ena vmxnet3 vmw_pvscsi hv_netvsc hv_storvsc
    megaraid_sas mpt3sas
    veth tcp_bbr sch_fq
    ahci nvme sd_mod sr_mod usb_storage uas xhci_pci ehci_pci usbhid hid_generic
    ext4 overlay vfat nls_cp437 nls_ascii nls_iso8859_1 nls_utf8 isofs
    nf_tables nft_ct nft_nat nft_masq nft_chain_nat
    simpledrm bochs virtio_gpu"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "[kernel] Querying latest Alpine linux-$FLAVOR version..."
VERIFY="$ROOT_DIR/scripts/verify-apk.py"
curl -fsSL "$MIRROR/APKINDEX.tar.gz" -o "$WORK/APKINDEX.tar.gz"
# The version comes from the index only after its signature checks out.
VER="$(python3 "$VERIFY" index "$WORK/APKINDEX.tar.gz" "linux-$FLAVOR")"

PKG="linux-$FLAVOR-${VER}.apk"
KVER="${VER%-r*}-${VER##*-r}-$FLAVOR"
echo "[kernel] Downloading $PKG..."
curl -fL "$MIRROR/$PKG" -o "$WORK/$PKG"
python3 "$VERIFY" package "$WORK/APKINDEX.tar.gz" "linux-$FLAVOR" "$WORK/$PKG"
echo "[kernel] Signature verified."

mkdir -p "$OUT"
echo "$VER" > "$OUT/kernel-version"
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
