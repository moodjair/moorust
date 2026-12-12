#!/usr/bin/env sh
set -eu

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BUILD_DIR="$ROOT_DIR/build"
ROOTFS_DIR="$BUILD_DIR/rootfs"
TARGET="x86_64-unknown-linux-musl"
BIN_DIR="$ROOT_DIR/target/$TARGET/release"
# For real hardware: MODULES_DIR=build/lts/modules OUTPUT=build/lts/initramfs.cpio.gz
OUTPUT="${OUTPUT:-$BUILD_DIR/initramfs.cpio.gz}"
MODULES_DIR="${MODULES_DIR:-$BUILD_DIR/modules}"
# EDITION=cli (default) is the text-only system; EDITION=gui adds the desktop.
EDITION="${EDITION:-cli}"
case "$EDITION" in cli | gui) ;; *) echo "EDITION must be cli or gui" >&2; exit 1 ;; esac

if ! command -v cargo >/dev/null 2>&1; then
    if [ -f "$HOME/.cargo/env" ]; then
        . "$HOME/.cargo/env"
    fi
fi

echo "[build] Compiling MooRust workspace ($TARGET)..."
cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --workspace --release --target "$TARGET"

echo "[build] Staging rootfs in $ROOTFS_DIR..."
rm -rf "$ROOTFS_DIR"
mkdir -p \
    "$ROOTFS_DIR/bin" \
    "$ROOTFS_DIR/data" \
    "$ROOTFS_DIR/var/log" \
    "$ROOTFS_DIR/dev/pts" \
    "$ROOTFS_DIR/etc/ssh" \
    "$ROOTFS_DIR/lib/modules" \
    "$ROOTFS_DIR/proc" \
    "$ROOTFS_DIR/root" \
    "$ROOTFS_DIR/run" \
    "$ROOTFS_DIR/sys" \
    "$ROOTFS_DIR/tmp"

cp "$BIN_DIR/init" "$ROOTFS_DIR/init"
cp "$BIN_DIR/sh" "$ROOTFS_DIR/bin/sh"
cp "$BIN_DIR/netctl" "$ROOTFS_DIR/bin/netctl"
cp "$BIN_DIR/sshd" "$ROOTFS_DIR/bin/sshd"
if [ "$EDITION" = gui ]; then
    cp "$BIN_DIR/desk" "$ROOTFS_DIR/bin/desk"
    chmod 0755 "$ROOTFS_DIR/bin/desk"
    # `print` is desk under another name (IPP printing needs desk's PDF reader).
    ln -sf desk "$ROOTFS_DIR/bin/print"
fi
cp "$BIN_DIR/svc" "$ROOTFS_DIR/bin/svc"
cp "$BIN_DIR/box" "$ROOTFS_DIR/bin/box"
cp "$BIN_DIR/moorust" "$ROOTFS_DIR/bin/moorust"
cp "$BIN_DIR/wifi" "$ROOTFS_DIR/bin/wifi"
# MooRust Web (off until `moorust-web on`): the admin panel in a browser, on 127.0.0.1 only.
cp "$BIN_DIR/moorust-web" "$ROOTFS_DIR/bin/moorust-web"
chmod 0755 "$ROOTFS_DIR/bin/moorust-web"

chmod 0755 "$ROOTFS_DIR/init" "$ROOTFS_DIR/bin/sh" "$ROOTFS_DIR/bin/netctl" "$ROOTFS_DIR/bin/sshd" "$ROOTFS_DIR/bin/svc" \
    "$ROOTFS_DIR/bin/box" "$ROOTFS_DIR/bin/moorust" "$ROOTFS_DIR/bin/wifi"
chmod 0700 "$ROOTFS_DIR/etc/ssh"

# Multi-call applets handled by /bin/sh (list mirrors APPLETS in moorust-sh)
for applet in '[' basename cat chmod chown clear cp cut date df dirname dmesg \
    du echo edit env false find free grep halt head htop id insmod kill \
    killall less ln ls lsmod mc mkdir modprobe more mount mv nano neofetch poweroff printf ps \
    pwd readlink realpath reboot rm rmdir rmmod sed seq sha256sum sleep sort \
    cksum diff fbview gunzip gzip patch tar zcat timezone \
    locale \
    stat sync tail tee test top touch tr true umount uname uniq uptime wc \
    lsblk blkid lsusb lspci hwclock who w last logger man \
    which whoami xargs yes \
    zip unzip xz unxz xzcat bzip2 bunzip2 bzcat zstd unzstd zstdcat \
    awk expr bc mktemp timeout nohup pgrep pkill watch cmp comm file \
    vi vim; do
    ln -sf sh "$ROOTFS_DIR/bin/$applet"
done

# Multi-call networking symlinks handled by /bin/netctl
for applet in ping dns nslookup http telnet nc wget traceroute hostname \
    ifconfig ip route arp netstat ss ifup ifdown dhclient ntpdate router firewall; do
    ln -sf netctl "$ROOTFS_DIR/bin/$applet"
done

# Service manager and time sync handled by /bin/svc
for applet in service svcd ntp; do
    ln -sf svc "$ROOTFS_DIR/bin/$applet"
done

cp "$ROOT_DIR/scripts/sysctl.conf" "$ROOTFS_DIR/etc/sysctl.conf"
mkdir -p "$ROOTFS_DIR/etc/moorust"
cp "$ROOT_DIR/scripts/swap.conf" "$ROOTFS_DIR/etc/moorust/swap.conf"
cp "$ROOT_DIR/scripts/motd" "$ROOTFS_DIR/etc/motd"
cp "$ROOT_DIR/scripts/profile" "$ROOTFS_DIR/etc/profile"

# Installer support: bootloader images and an empty data filesystem (needs GRUB and
# e2fsprogs on the build host).
PATH="$PATH:/usr/sbin:/sbin"
if command -v grub-mkimage >/dev/null 2>&1 && [ -f /usr/lib/grub/i386-pc/boot.img ] &&
    [ -d /usr/lib/grub/x86_64-efi ] && command -v mkfs.ext4 >/dev/null 2>&1; then
    LIB="$ROOTFS_DIR/usr/lib/moorust"
    mkdir -p "$LIB"
    GRUB_MODULES="part_gpt fat normal linux serial terminal loadenv test echo configfile all_video"
    cp /usr/lib/grub/i386-pc/boot.img "$LIB/boot.img"
    grub-mkimage -O i386-pc -p '(,gpt2)/grub' -o "$LIB/core.img" biosdisk $GRUB_MODULES
    grub-mkimage -O x86_64-efi -p /grub -o "$LIB/BOOTX64.EFI" $GRUB_MODULES
    EMPTY="$(mktemp)"
    truncate -s 64M "$EMPTY"
    mkfs.ext4 -q -F -b 4096 -O 64bit,metadata_csum -L MOOPERSIST "$EMPTY"
    gzip -9 -c "$EMPTY" > "$LIB/data.ext4.gz"
    rm -f "$EMPTY"
else
    echo "[build] Note: GRUB or e2fsprogs missing, 'moorust install' will not work in this image"
fi

# Optional boot-time network configuration
if [ -n "${NETWORK_CONF:-}" ]; then
    cp "$NETWORK_CONF" "$ROOTFS_DIR/etc/network.conf"
fi

# Multi-call SSH client & keygen symlinks handled by /bin/sshd
ln -sf sshd "$ROOTFS_DIR/bin/ssh"
ln -sf moorust "$ROOTFS_DIR/bin/curl"
ln -sf sshd "$ROOTFS_DIR/bin/ssh-keygen"
ln -sf sshd "$ROOTFS_DIR/bin/passwd"
ln -sf sshd "$ROOTFS_DIR/bin/login"
ln -sf sshd "$ROOTFS_DIR/bin/adduser"
ln -sf sshd "$ROOTFS_DIR/bin/deluser"
# File copies: scp (client, and the far end of `scp -O` via -t/-f), sftp, the SFTP subsystem.
ln -sf sshd "$ROOTFS_DIR/bin/scp"
ln -sf sshd "$ROOTFS_DIR/bin/sftp"
ln -sf sshd "$ROOTFS_DIR/bin/sftp-server"

# su and sudo are their own small program: it alone runs with root's rights for others.
cp "$BIN_DIR/su" "$ROOTFS_DIR/bin/su"
chmod 4755 "$ROOTFS_DIR/bin/su"
ln -sf su "$ROOTFS_DIR/bin/sudo"
ln -sf su "$ROOTFS_DIR/bin/mypasswd"
cp "$BIN_DIR/sound" "$ROOTFS_DIR/bin/sound"
# Bluetooth keyboards, mice and game controllers (`bt daemon` runs while /etc/bluetooth exists).
cp "$BIN_DIR/bt" "$ROOTFS_DIR/bin/bt"
chmod 0755 "$ROOTFS_DIR/bin/bt"
ln -sf bt "$ROOTFS_DIR/bin/bluetooth"

# Alpine's musl loader (for musl programs such as Claude Code and the packages of
# `moorust dev`) and the CA certificates, both checked against Alpine's signing key.
ALPINE_DIR="$BUILD_DIR/alpine"
ALPINE_MIRROR="${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine/latest-stable/main/x86_64}"
mkdir -p "$ALPINE_DIR"
if [ ! -f "$ALPINE_DIR/musl.apk" ] || [ ! -f "$ALPINE_DIR/ca.apk" ]; then
    curl -fsSL "$ALPINE_MIRROR/APKINDEX.tar.gz" -o "$ALPINE_DIR/APKINDEX.tar.gz"
    for pair in musl:musl ca:ca-certificates-bundle; do
        file="${pair%%:*}"; pkg="${pair#*:}"
        ver="$(python3 "$ROOT_DIR/scripts/verify-apk.py" index "$ALPINE_DIR/APKINDEX.tar.gz" "$pkg")"
        curl -fsSL "$ALPINE_MIRROR/$pkg-$ver.apk" -o "$ALPINE_DIR/$file.apk.part"
        python3 "$ROOT_DIR/scripts/verify-apk.py" package "$ALPINE_DIR/APKINDEX.tar.gz" "$pkg" "$ALPINE_DIR/$file.apk.part"
        mv "$ALPINE_DIR/$file.apk.part" "$ALPINE_DIR/$file.apk"
    done
fi
mkdir -p "$ROOTFS_DIR/lib" "$ROOTFS_DIR/etc/ssl/certs"
tar -xizf "$ALPINE_DIR/musl.apk" -C "$ROOTFS_DIR" lib/ld-musl-x86_64.so.1 2>/dev/null
ln -sf ld-musl-x86_64.so.1 "$ROOTFS_DIR/lib/libc.musl-x86_64.so.1"
tar -xizf "$ALPINE_DIR/ca.apk" -C "$ROOTFS_DIR" etc/ssl/certs/ca-certificates.crt 2>/dev/null
ln -sf certs/ca-certificates.crt "$ROOTFS_DIR/etc/ssl/cert.pem"

# Which build this is: updates are compared by `serial` (UTC build time), so that an older
# image is never installed over a newer one. The same file goes beside the initramfs for
# scripts/make-bundle.sh, which puts it in the signed bundle (copied after packing).
mkdir -p "$ROOTFS_DIR/usr/lib/moorust"
printf 'version=%s\nserial=%s\n' "$(cat "$ROOT_DIR/VERSION")" "$(date -u +%Y%m%d%H%M%S)" > "$ROOTFS_DIR/usr/lib/moorust/release"

# With a signing key on this machine (scripts/make-bundle.sh makes it), the image only
# accepts updates signed with it.
UPDATE_KEY="${UPDATE_KEY:-$HOME/.config/moorust/update.key}"
if [ -f "$UPDATE_KEY" ]; then
    mkdir -p "$ROOTFS_DIR/usr/lib/moorust"
    # The last 32 bytes of the DER form are the key itself.
    openssl pkey -in "$UPDATE_KEY" -pubout -outform DER | tail -c 32 > "$ROOTFS_DIR/usr/lib/moorust/update.pub"
fi

# Optional extra tools: EXTRA_BIN=dir copies static x86_64 binaries into /bin
if [ -n "${EXTRA_BIN:-}" ]; then
    [ -d "$EXTRA_BIN" ] || { echo "[build] EXTRA_BIN is not a directory: $EXTRA_BIN" >&2; exit 1; }
    for tool in "$EXTRA_BIN"/*; do
        [ -f "$tool" ] || continue
        name="$(basename "$tool")"
        if [ -e "$ROOTFS_DIR/bin/$name" ] || [ -L "$ROOTFS_DIR/bin/$name" ]; then
            echo "[build] EXTRA_BIN: '$name' would replace a built-in command" >&2
            exit 1
        fi
        case "$(file -Lb "$tool")" in
            ELF*x86-64*static*) ;;
            *) echo "[build] EXTRA_BIN: '$name' is not a static x86_64 binary" >&2; exit 1 ;;
        esac
        cp "$tool" "$ROOTFS_DIR/bin/$name"
        chmod 0755 "$ROOTFS_DIR/bin/$name"
        echo "[build] Added extra tool: $name"
    done
fi

# Bundle SSH public keys into /etc/ssh/authorized_keys if available on host
AUTH_DST="$ROOTFS_DIR/etc/ssh/authorized_keys"
if [ -n "${AUTHORIZED_KEYS:-}" ] && [ -f "$AUTHORIZED_KEYS" ]; then
    cp "$AUTHORIZED_KEYS" "$AUTH_DST"
elif ls "$HOME/.ssh"/*.pub >/dev/null 2>&1; then
    cat "$HOME/.ssh"/*.pub > "$AUTH_DST"
fi
if [ -f "$AUTH_DST" ]; then
    chmod 0600 "$AUTH_DST"
    echo "[build] Bundled $(grep -cve '^[[:space:]]*$' "$AUTH_DST" || echo 0) SSH public key(s) into /etc/ssh/authorized_keys"
fi

if [ -d "$MODULES_DIR" ]; then
    if [ ! -f "$MODULES_DIR/modules.dep" ]; then
        echo "[build] $MODULES_DIR is from an older version: run scripts/fetch-kernel.sh again" >&2
        exit 1
    fi
    cp "$MODULES_DIR"/*.ko.gz "$MODULES_DIR/modules.dep" "$MODULES_DIR/modules.alias" "$ROOTFS_DIR/lib/modules/"
    FIRMWARE_DIR="$(dirname "$MODULES_DIR")/firmware"
    if [ -d "$FIRMWARE_DIR" ]; then
        mkdir -p "$ROOTFS_DIR/lib/firmware"
        cp -a "$FIRMWARE_DIR/." "$ROOTFS_DIR/lib/firmware/"
    fi
fi

mkdir -p "$(dirname "$OUTPUT")"
OUTPUT="$(cd "$(dirname "$OUTPUT")" && pwd)/$(basename "$OUTPUT")"
echo "[build] Packing $OUTPUT..."
(
    cd "$ROOTFS_DIR"
    find . -print0 | cpio --null -o --format=newc -R 0:0 2>/dev/null | gzip -9 > "$OUTPUT"
)

echo "[build] Done: $OUTPUT ($(du -h "$OUTPUT" | cut -f1))"
cp "$ROOTFS_DIR/usr/lib/moorust/release" "$OUTPUT.release"
