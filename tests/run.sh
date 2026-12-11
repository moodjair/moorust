#!/usr/bin/env sh
# Everything CI runs: unit tests, image build, host terminal tests, QEMU boot tests.
set -eu
cd "$(dirname "$0")/.."
command -v cargo >/dev/null 2>&1 || . "$HOME/.cargo/env"

cargo test --workspace --target x86_64-unknown-linux-musl
# The kernel comes first: the image bundles its modules.
[ -f build/modules/modules.dep ] || ./scripts/fetch-kernel.sh
./scripts/build-initramfs.sh
python3 tests/host.py
python3 tests/qemu.py basic storage router server box firewall eject sound microphone
if command -v grub-mkrescue >/dev/null 2>&1; then
    # test-modules also tells an older download (without WiFi) from a current one.
    [ -f build/lts/test-modules/mac80211_hwsim.ko.gz ] && [ -f build/lts/modules/modules.dep ] || KERNEL_FLAVOR=lts ./scripts/fetch-kernel.sh
    KERNEL_FLAVOR=lts ./scripts/make-iso.sh
    python3 tests/qemu.py iso wifi
    ./scripts/make-iso.sh
    python3 tests/qemu.py usb install datadisk
fi
