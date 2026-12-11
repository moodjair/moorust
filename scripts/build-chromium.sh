#!/usr/bin/env sh
# Build the Chromium add-on build/moorust-chromium.tar.gz: Debian's chromium package (not
# Google Chrome, which may not be redistributed) and everything it needs.
# Needs Docker. On MooRust: sudo tar -xzf moorust-chromium.tar.gz -C /data, then the
# desktop's menu has "Chromium" (or `desk chromium [URL]`). Run it again for security
# updates; installing over an old copy: remove /data/chromium first.
set -eu
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${IMAGE:-debian:trixie-slim}"
mkdir -p "$ROOT_DIR/build"
# One throwaway container, so that no image or build cache stays behind.
docker run --rm --cpus="${CPUS:-4}" --memory="${MEMORY:-6g}" -v "$ROOT_DIR/build":/out -e OWNER="$(id -u):$(id -g)" "$IMAGE" sh -c '
    set -eu
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    apt-get install -y -q --no-install-recommends chromium ca-certificates fonts-dejavu-core fonts-liberation \
        fonts-droid-fallback fonts-noto-color-emoji \
        libvulkan1 libcurl3t64-gnutls
    fc-cache -f
    dpkg-query -W -f "\${Version}\n" chromium > /tmp/version
    mkdir -p /tmp/s/chromium
    # Only the English and Indonesian texts; no package lists, manuals or setuid programs
    # (the sandbox uses user namespaces).
    find /usr/lib/chromium/locales -type f ! -name "en-US*" ! -name "id*" -delete 2>/dev/null || true
    find / -xdev -type f -perm /6000 -exec chmod ug-s {} +
    # Only for drawing with a graphics card, which is switched off: leaving out the Mesa
    # drivers (and the compiler they carry) and the Vulkan checker saves a quarter.
    rm -f /usr/lib/x86_64-linux-gnu/libLLVM*.so* /usr/lib/x86_64-linux-gnu/libgallium*.so \
        /usr/lib/x86_64-linux-gnu/libz3.so* /usr/lib/chromium/libVkLayer_khronos_validation.so
    cd /
    tar -cf - --exclude=./proc --exclude=./sys --exclude=./dev --exclude=./out --exclude=./tmp --exclude=./run \
        --exclude=./usr/share/doc --exclude=./usr/share/man --exclude=./usr/share/locale --exclude=./usr/share/info \
        --exclude=./var/lib/apt --exclude=./var/lib/dpkg --exclude=./var/cache --exclude=./var/log --exclude=./.dockerenv . |
        tar -xf - -C /tmp/s/chromium
    cd /tmp/s/chromium
    mkdir -p proc sys dev run tmp home profile var/cache var/log opt/google/chrome
    # Software verifies Google Chrome downloads with this.
    [ -x usr/bin/sqv ]
    # Mount points for files of the machine; never links, which would lead out of the bundle.
    for f in resolv.conf hosts passwd group localtime; do rm -f "etc/$f"; : > "etc/$f"; done
    cp /tmp/version moorust-version
    tar -C /tmp/s --numeric-owner -czf /out/moorust-chromium.tar.gz.part chromium
    chown "$OWNER" /out/moorust-chromium.tar.gz.part
    du -sh /tmp/s/chromium; cat /tmp/version'
mv "$ROOT_DIR/build/moorust-chromium.tar.gz.part" "$ROOT_DIR/build/moorust-chromium.tar.gz"
ls -lh "$ROOT_DIR/build/moorust-chromium.tar.gz"
