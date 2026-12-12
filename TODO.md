# MooRust OS — Comprehensive Engineering Backlog & Roadmap (`TODO.md`)

> **Handoff Note for Claude Sonnet / Coding Agents:**
> This backlog was compiled from a full audit of `origin/main` (`ae7371b`, 18 crates, ~104k LOC Rust, 612 unit tests).
> Work through priorities from **P0 → P5**. Keep all core OS invariants intact (pure-Rust static `x86_64-unknown-linux-musl` for core userspace, direct kernel APIs, PID 1 safety, QEMU-verified tests before pushing).
> **Note on repo hygiene:** Prune merged git worktrees once active branches finish.

---

## Release Milestones (Execution Cut-Line)

Do not block early public releases on long-horizon items. Ship iteratively:

| Milestone | Scope (Must-Have) | Goal |
|---|---|---|
| **`v0.9.0-beta.1`** *(Public Preview)* | All **P0** security/correctness fixes (`sae.rs`, `crypt.rs`, `/bin/sound`, `.unwrap()` audit, TLS strategy), `LICENSE` + GPL compliance, `kernel.lock` + expanded LTS drivers, GRUB Rescue mode, `/etc/os-release`, concise `README.md` + screenshots, GitHub Releases (`ISO` + `.qcow2` + `SHA256SUMS.sig`), Ventoy & ≥2 physical PC tests. | Safe, legal, verifiable public beta ready for early adopters & hardware feedback. |
| **`v1.0.0`** *(First Stable)* | Runtime Theme engine + Wallpaper + TTF/HiDPI fonts + Multi-monitor + Audio mixer + Touchpad/USB automount + Video-call media readiness, Power management (suspend/backlight/watchdog), Signed remote `moorust pkg` v2 repo, Decoupled Debian base runtime, IPv6 + WireGuard, Headless provisioning, OOBE wizard, CI push checks + size guard + `cargo-fuzz` + `ARCHITECTURE.md` refresh. | Polished daily-driver desktop, server, and router OS ready for broad announcement (`r/linux`, HN, DistroWatch). |
| **`v1.1+` / Post-v1.0** | GPU/DMABUF compositing, LUKS2 `/data` encryption, rootless/seccomp `box` + OCI pull, UKI/Shim Secure Boot, custom hardened kernel option, Android MTP, dual-boot installer, `aarch64` (ARM64) port. | Advanced security, hardware acceleration, and ecosystem expansion. |

---

## P0 — Security, Cryptography & Correctness (Fix First)

### 1. Replace / Audit Unaudited TLS Crypto Provider (`rustls-rustcrypto`)
- **Context:** `rustls-rustcrypto = "0.0.2-alpha"` is currently used in `crates/moorust-fetch` (HTTPS for `curl`, `wget`, `moorust pkg`, `moorust update`) and `crates/moorust-wifi` (EAP-TTLS). It is an unaudited alpha crate.
- **Tasks:**
  - [ ] Evaluate replacing `rustls-rustcrypto` with an audited `rustls` crypto provider compatible with static `x86_64-unknown-linux-musl` builds (e.g. `ring` or `aws-lc-rs` via musl C cross-toolchain, or pure-Rust audited alternative when available).
  - [ ] If C-backed crypto (`ring`/`aws-lc-rs`) is rejected on pure-Rust grounds, explicitly document the threat model in `README.md` / `ARCHITECTURE.md` and ensure **every** security-sensitive download (`pkg`, `update`, `addons`, `box pull`) relies on pinned Ed25519 signatures / SHA-256 hashes rather than TLS alone.

### 2. Fix Timing Side-Channel in WPA3 SAE (`crates/moorust-wifi/src/sae.rs`)
- **Context:** In `password_element()`, although `MIN_ROUNDS = 40` keeps the loop running for ≥40 iterations, `if found.is_none() && value[..] < p[..]` skips elliptic curve decompression (`AffinePoint::from_encoded_point`) on all iterations *after* a valid point is found — leaking the matching iteration via timing (Dragonblood-class side-channel).
- **Tasks:**
  - [ ] Refactor `password_element()` to perform constant-iteration candidate evaluation (execute the curve check even after `found` is set, and select the first valid point in constant time using `subtle` / conditional selection).
  - [ ] Consider implementing **SAE Hash-to-Element (H2E)** (RFC 9380 / IEEE 802.11-2020) so MooRust works with WPA3-only APs that disable hunting-and-pecking.
  - [ ] Add unit tests verifying H2E and hunting-and-pecking test vectors.

### 3. Hardening Fixes in Backup Crypto & Build Permissions
- **Tasks:**
  - [ ] **`crates/moorust-os/src/crypt.rs`**:
    - Loop `libc::getrandom` on `EINTR` and short reads (match the pattern already used in `crates/moorust-web/src/session.rs`).
    - Zeroize Argon2id derived key bytes on drop (use `zeroize` crate or explicit volatile zeroing).
  - [ ] **`scripts/build-initramfs.sh`**:
    - Add missing `chmod 0755 "$ROOTFS_DIR/bin/sound"` (currently inherits host umask, producing `0775` group-writable binary in initramfs).
  - [ ] **Audit `.unwrap()` / `.expect()` in production daemon code:**
    - Release builds use `panic = "abort"`. Audit non-test `.unwrap()` calls across `moorust-sshd` (152), `moorust-os` (160), `moorust-bt` (120), `moorust-desk` (219), `moorust-web` (70), and `moorust-sh` (278), converting fallible runtime paths to explicit error handling.

### 4. Fuzzing & Security Testing Harness
- **Context:** MooRust implements many network/binary protocol parsers from scratch (RFB/VNC, IPP/CUPS, HTTP, Bluetooth L2CAP/AVDTP/SBC/ATT, WPA/EAP/SAE, SFTP, tar/zip, shell parser).
- **Tasks:**
  - [ ] Add `fuzz/` workspace (`cargo-fuzz` / libFuzzer targets) for:
    - `moorust-desk::rfb` (VNC parser)
    - `moorust-desk::print::ipp` & `cups` (HTTP/IPP parser)
    - `moorust-wifi` (`ie`, `wpa`, `eap`, `sae`)
    - `moorust-bt` (`l2cap`, `att`, `avdtp`, `sdp`, `sbc`)
    - `moorust-web::http`
    - `moorust-sshd::sftp_proto`
  - [ ] Add regression corpus from any crashes discovered.

---

## P1 — Architecture, Repo Hygiene & CI

### 1. Update Core Architecture & Handoff Documentation
- **Context:** `ARCHITECTURE.md` and `AGENTS.md` still describe v0.8.0 CLI / Phase 4, lagging behind the 18-crate OS + Wayland GUI + Bluetooth + Web Admin reality.
- **Tasks:**
  - [ ] Rewrite `ARCHITECTURE.md` to document the actual system:
    - Two editions (`MooRust CLI` vs `MooRust` GUI) and strict boundary between **Core OS (100% pure-Rust static musl)** and **Optional Add-ons (Debian overlay / Servo / Alpine runtime)**.
    - Full crate dependency map (all 18 crates).
    - **GUI & Theme Architecture** (compositor, IPC protocol, theming/token system, font & scaling pipeline, rendering backend).
    - **App & Package Architecture** (3-tier model: native static `pkg`, sandboxed desktop runtimes, OCI containers).
    - **Kernel, Driver, Firmware & A/B Update Architecture** (including watchdog & rollback contract).
  - [ ] Refresh `AGENTS.md` and bump `VERSION` / release tagging scheme cleanly.

### 2. Workspace Consolidation & CI Automation
- **Tasks:**
  - [ ] Centralize shared crate versions under `[workspace.dependencies]` in root `Cargo.toml` (eliminate duplicate major versions like `sha2 0.10` + `0.11`).
  - [ ] Evaluate `rsa 0.9` in `moorust-os` (`RUSTSEC-2023-0071`; document verification-only usage or track upgrade).
  - [ ] Split monolithic source files (>2,000 LOC) into cohesive submodules when touching them:
    - `crates/moorust-sh/src/applets/awk.rs` (3,392 LOC)
    - `crates/moorust-sh/src/shell.rs` (3,179 LOC)
    - `crates/moorust-desk/src/server.rs` (2,676 LOC)
    - `crates/moorust-desk/src/files.rs` (2,113 LOC)
  - [ ] Enable lightweight **automatic CI on push / PR** in `.github/workflows/ci.yml` (fast job: `cargo clippy`, `cargo test --workspace --target x86_64-unknown-linux-musl`, `cargo-deny` for license & RUSTSEC advisory checks), keeping heavy full QEMU/ISO runs as `workflow_dispatch` or nightly.
  - [ ] Add a **Binary & ISO Size Budget Guard** in CI (fail or warn if initramfs/ISO regresses significantly beyond the ~39 MB CLI / ~66 MB GUI footprint) and generate a release **SBOM** (`CycloneDX` / `SPDX`).

---

## P2 — GUI Experience, Design System & Theming (`moorust-desk`)

> **Goal:** Evolve MooRust Desktop from a functional minimalist Wayland shell into a cohesive, crisp, modern daily-driver desktop — while staying fast, lightweight, and pure-Rust.

### 1. Runtime Theme Engine & Design Tokens
- **Current gap:** `crates/moorust-desk/src/ui.rs` hardcodes `Mint-Y-Darker` hex constants (`BACK`, `FIELD`, `ACCENT`, etc.) and `settings.rs` only offers 5 flat background colors.
- **Tasks:**
  - [ ] Create `crates/moorust-desk/src/theme.rs` with a structured `Theme` / `Palette` + `Metrics` (spacing, corner radius, border width, titlebar height, font sizes, shadow/elevation tokens).
  - [ ] Ship built-in presets: **MooRust Dark** (default), **MooRust Light**, **Nord / Slate**, and **High Contrast** (accessibility), plus customizable **Accent Color**.
  - [ ] Persist user theme in `~/.config/moorust/theme.conf` (with system default in `/etc/desk.conf`), and support **live reload** via compositor IPC so panel, settings, files, editor, terminal, and store update immediately without restarting `desk`.
  - [ ] Add **Wallpaper support** (PNG/JPEG scaled via `moorust-picture` with fill/fit/center modes, plus solid/gradient presets) alongside the existing 5 color swatches.
  - [ ] Expose Theme + Accent + Wallpaper controls in **Settings → Appearance** (split out from `Screen` as `settings.rs` grows).

### 2. Typography, HiDPI & Rendering Performance
- **Current gap:** Fixed single-size monospace bitmap font (`noto-sans-mono-bitmap`, `Size16`, limited Unicode) and CPU-only DRM `DumbBuffer` blitting.
- **Tasks:**
  - [ ] Introduce a proportional UI font + monospace terminal/editor font rendered from embedded TTF/OTF via pure-Rust rasterizer (e.g., `fontdue` or `ab_glyph` + glyph LRU cache) so UI text scales crisply at 100% / 125% / 150% / 200% HiDPI and supports broader Unicode (box drawing, symbols, optional fallback font path in `/data/fonts` for CJK/emoji).
  - [ ] Support **multi-monitor** in `output.rs` and `server.rs`: detect multiple DRM connectors/CRTCs, hotplug events (HDMI/DP/USB-C), extend/mirror layout, per-monitor resolution & scale, and primary display selection in Settings.
  - [ ] Investigate **GPU-accelerated compositing** (optional path when DRM render node + GBM/EGL or Vulkan/wgpu is available, with automatic fallback to `DumbBuffer` software rendering for VM/headless/legacy GPUs) and Wayland `linux-dmabuf` zero-copy buffer sharing for smooth Chromium/video playback.

### 3. Desktop Ergonomics & Shell Polish
- **Tasks:**
  - [ ] **Window management:** Edge snapping / half-screen & quarter-screen tiling (`Super+Left/Right/Up/Down`), visual `Alt+Tab` switcher overlay with window list/previews, minimize/maximize animations or crisp state transitions.
  - [ ] **Notification Center:** Toast popups with action buttons, notification history drawer in panel, and Do Not Disturb toggle (unifying `warnings.rs` health alerts, battery, USB mount, update available, backup status).
  - [ ] **Icon system:** Lightweight vector/pixel icon set for panel, launcher categories, file types, and status indicators (WiFi signal bars, battery percentage/charging, volume level, Bluetooth state, keyboard layout).
  - [ ] **File Manager (`files.rs`) & Removable Media upgrades:** Trash / Recycle Bin (`~/.local/share/Trash`), image thumbnails via `moorust-picture`, archive extract/compress context menu, **USB/SD automount** (exFAT/NTFS3/FAT32/ext4 with proper user ownership, toast notification, and safe-eject in sidebar), **Android MTP** file transfer support, and MIME file associations (`Open With...`).
  - [ ] **Touchpad & Pointer Ergonomics (`input.rs` + Settings → Input):** Tap-to-click, natural scrolling, two-finger scroll & right-click, palm rejection, and mouse/touchpad speed & acceleration controls.
  - [ ] **Video Calls & Browser Media Readiness:** Clean `/dev/video*` webcam permissions, microphone routing (including Bluetooth HFP), and **Wayland screen sharing** (`wlr-screencopy` / minimal `xdg-desktop-portal` bridge) so Google Meet, Zoom, and Discord work smoothly in Chromium/Chrome.
  - [ ] **Desktop Accessibility (A11y):** Full keyboard navigation (`Tab`/`Shift+Tab`/`Enter`/`Space`/arrows) across all native `moorust-desk` apps & menus, independent **Large Text** toggle, and **Reduced Motion** option.
  - [ ] **Audio Mixing & Routing (`moorust-sound`):** Add a lightweight pure-Rust audio mixer/routing daemon (so multiple apps can play audio simultaneously without exclusive ALSA locking) with per-app volume and seamless output switching (Speakers / HDMI / USB DAC / Bluetooth A2DP + HFP mic).
  - [ ] **Polished Utilities:** Interactive region screenshot tool (`PrintScreen` / `Super+Shift+S` → save/copy to clipboard), Lock screen with clock + media/battery status, System Monitor GUI app (CPU/RAM/disk/network graphs + process kill).

---

## P3 — Core Linux OS Fundamentals (Server, Router & Desktop)

### 1. Hardware, Power Management & Laptop Essentials
- **Tasks:**
  - [ ] **Power management:** Suspend-to-RAM (`echo mem > /sys/power/state`), lid-switch handling (`/proc/acpi/button/lid`), idle auto-suspend policy, and lock-before-suspend.
  - [ ] **Display brightness:** Backlight control via `/sys/class/backlight/*` (keyboard brightness keys + panel slider + Settings → Power).
  - [ ] **Battery & Thermal:** Accurate multi-battery reporting, low-battery warning & safe auto-suspend/poweroff threshold, CPU governor / power profiles (`powersave` / `schedutil` / `performance` via `/sys/devices/system/cpu/cpu*/cpufreq`).
  - [ ] **Hardware Watchdog:** Open & pet `/dev/watchdog` during boot/runtime (when driver present) so A/B updates auto-reboot and roll back even if a new kernel/init hangs completely.
  - [ ] **GRUB Rescue / Recovery Mode (`moorust.rescue`):** Add a dedicated safe-mode boot entry that skips `desk`/router/user services and opens a guided recovery shell (`fsck` on `/data`, reset broken network/firewall/desk configs, restore encrypted backup from USB, or force A/B slot rollback).

### 2. Storage & Security at Rest
- **Tasks:**
  - [ ] **Encrypted `/data` partition (LUKS2 / `dm-crypt`):** Add optional disk encryption during `moorust install` with passphrase unlock prompt in `moorust-init` (console + graphical splash for GUI edition).
  - [ ] **Container Isolation (`moorust-box`):**
    - Add optional rootless / user-namespace mapping (`CLONE_NEWUSER`), private network namespace (`CLONE_NEWNET` + `veth` + NAT), read-only rootfs mode, and baseline seccomp profile so `box` becomes a real security boundary.
  - [ ] **Multi-user & Permissions Hygiene:**
    - Complete `/etc/group` + `groupadd`/`usermod`/`groups` support in `moorust-users` and `moorust-sh`.
    - Clean `sudo` rule granularity (timeout cache, optional per-command policy, audit logging).
  - [ ] **Centralized Log Rotation:** Add size- and age-based rotation + compression for `/var/log/*` inside `svcd` (prevent disk exhaustion on small SSDs/USB sticks).

### 3. Modern Linux Networking
- **Tasks:**
  - [ ] **IPv6 Support:** SLAAC / DHCPv6 client in `moorust-net`, `inet` family nftables rules in `firewall.rs` and `nft.rs`, dual-stack DNS forwarder, and dual-stack LAN router mode.
  - [ ] **WireGuard VPN:** Ship `wireguard.ko` module + pure-Rust Generic Netlink configuration (`wg` CLI in `moorust-net`) + VPN profile management in Settings & MooRust Web.
  - [ ] **Advanced Router / Server L2-L3:** VLANs (802.1Q), Linux bridges, PPPoE WAN client, DNS-over-HTTPS / DNS-over-TLS upstream option for `dnsfwd.rs`, and DHCPv4 lease persistence across reboot.
  - [ ] **System-wide mDNS (`.local`)** & **WiFi Captive Portal Detection** (probe endpoint on WiFi join and prompt to open browser).

### 4. Coreutils, Shell & Diagnostics Completeness
- **Tasks:**
  - [ ] Complete GNU/POSIX compatibility gap remediation driven by `tests/gnu_gaps.py` (coreutils flags, exit codes, UTF-8 handling, `sed`/`awk`/`grep`/`find`/`sort`/`tar` edge cases).
  - [ ] Add user-level timers/cron (non-root scheduled tasks), `moorust diag` (bundles sanitized hardware, dmesg, network, storage, service logs for bug reports), and expand built-in `man` pages.
  - [ ] Keyboard layout switcher shortcut (`Super+Space`) + extended XKB/dead-key support and groundwork for UI localization (i18n string table).
  - [ ] **Headless First-Boot Provisioning (Cloud-Init / NoCloud-lite):** Support a declarative seed file (`moorust-init.conf` on a FAT boot/USB partition or NoCloud ISO for Proxmox/VPS/headless routers) to pre-configure hostname, SSH `authorized_keys`, static IP/WiFi, timezone, and firewall rules on first boot without needing a monitor or keyboard.

---

## P4 — Application Ecosystem, Package Repository & Kernel Strategy

### 1. Official Signed Package Repository (`moorust pkg` v2)
- **Current gap:** `crates/moorust-os/src/pkg_index.rs` hardcodes the package catalog at compile time; adding or updating CLI apps requires rebuilding the OS or hand-editing `/etc/pkg.list`.
- **Tasks:**
  - [ ] Design a static, CDN/GitHub-Releases-hostable **MooRust Package Repository** format:
    - `repo/index.toml` (or tab-separated manifest) + `repo/index.sig` (signed with official Ed25519 repo key in `/usr/lib/moorust/pkg.pub`, supporting key rotation).
    - Fields: `name`, `version`, `release`, `arch`, `category`, `sha256`, `size`, `depends`, `license`, `url`, `summary`, `bin_paths`, optional `desktop_entry`.
  - [ ] Extend `moorust pkg` CLI:
    - `moorust pkg update` (fetch & verify signed index, cache in `/data/pkg/index`)
    - `moorust pkg upgrade [NAME...]` (atomic binary swap + rollback on failure)
    - `moorust pkg search <query>` & `moorust pkg repo add/list/remove`
    - Support both single static binaries and multi-file tarballs (e.g. binary + assets + manpage + `.desktop`).
  - [ ] Add repo publishing script (`scripts/make-pkg-repo.sh`) and CI pipeline to build & sign curated pure-Rust static packages (`ripgrep`, `fd`, `bat`, `fzf`, `jq`, `git`/`gitoxide`, `htop`/`bottom`, `helix`, `zellij`, `miniserve`, etc.).
  - [ ] Connect `moorust-desk/src/store.rs` and `moorust-web` directly to the remote repo index (categories, search, update badges, one-click upgrade all).

### 2. Decoupled Desktop Application Runtime (3-Tier App Architecture)
- **Current gap:** In `crates/moorust-desk/src/apps.rs`, Debian desktop apps (VS Code, VLC, OnlyOffice, Remmina, ArtCraft) mount an overlay on top of `/data/chromium`, coupling unrelated apps to Chromium.
- **Tasks:**
  - [ ] **Decouple base runtime:** Extract a minimal shared base runtime (`/data/runtimes/debian-base`) independent of Chromium so users can install VLC / OnlyOffice / VS Code without installing Chromium first.
  - [ ] **App manifest & `.desktop` discovery:** Stop hardcoding every third-party app inside `apps.rs`; load catalog entries from signed repo metadata (keeping publisher GPG/Ed25519 verification intact) and auto-register `.desktop` entries into the start menu and MIME associations.
  - [ ] **Per-app sandbox permissions:** Isolate app home/data dirs and optionally restrict network/filesystem/audio/camera access per app.
  - [ ] **Native MooRust GUI App SDK:** Stabilize a clean internal crate (`moorust-ui` extracted from `moorust-desk/src/{app,canvas,ui,theme}.rs`) so new native pure-Rust GUI apps (Notes, Calendar, Image Editor, Archive Manager, System Monitor, Mail) can be built cleanly as separate binaries or applets.
  - [ ] **Server/Dev Containers (`moorust-box`):** Add OCI Registry pull (`box pull ghcr.io/...` / Docker Hub v2 manifest + layer unpacking) and simple declarative multi-container startup (`box compose` / service integration).

### 3. Kernel Upgrade Pipeline & Bare-Metal Hardware Readiness
- **Current gap:** `scripts/fetch-kernel.sh` floats on Alpine `latest-stable` without lockfile pinning, lacks major GPU/WiFi/crypto/VPN drivers, and has not been validated on physical `x86_64` machines.
- **Tasks:**
  - [ ] **Reproducible Kernel Pinning & Bump Workflow:**
    - Add `kernel.lock` (pinned Alpine branch, `linux-virt` / `linux-lts` version, firmware package versions, expected SHA-256).
    - Create `scripts/bump-kernel.sh` to fetch newest Alpine LTS kernel, update `kernel.lock`, build ISO, and run QEMU smoke + WiFi + desktop + rollback tests before committing.
  - [ ] **Expand LTS Hardware & Feature Driver Matrix (`scripts/fetch-kernel.sh`):**
    - **GPUs:** Add `amdgpu`, `radeon`, `nouveau`, plus Intel Gen 10–14 (`i915` / `xe`) DMC/GuC/HuC firmware (`tgl`, `adl`, `mtl`, `rkl`, `dg2`) and essential `linux-firmware-amdgpu` slices (with size budget tracking so ISO stays lean, or split firmware pack).
    - **WiFi & Networking:** Add `ath10k_pci`, `ath11k_pci`, `ath12k`, `mt7921e`, `mt7921u`, `rtw88_*`, newer `iwlwifi` (AX210/AX211/BE200), USB tethering (`cdc_ether`, `rndis_host`, `cdc_ncm`, `ipheth`), `wireguard`, `bridge`, `8021q` (VLAN), `pppoe`.
    - **Storage / Virtualization / Security:** Add `dm_crypt`, `dm_mod`, `aesni_intel`, `xts`, `sha256_ssse3`, `fuse`, `btrfs` (optional), `kvm`, `kvm_intel`, `kvm_amd`, hardware watchdogs (`iTCO_wdt`, `sp5100_tco`).
    - **Laptop/Input/Audio:** Add `sof-pci-dev` / SOF audio drivers & firmware for modern Intel/AMD laptops, `thinkpad_acpi`/`asus_wmi`/`dell_laptop` (backlight/fn keys), `uvcvideo` (webcam), `mmc_block`/`sdhci_pci` (SD card readers).
  - [ ] **Bootloader Update & Secure Boot Path:**
    - Allow `moorust update` to safely refresh GRUB EFI/BIOS binaries when needed (currently bootloader is frozen after install).
    - Investigate **UKI (Unified Kernel Image)** + **Shim / MOK signing** so MooRust can boot on bare-metal PCs with UEFI Secure Boot enabled.
  - [ ] **Custom Kernel Option (Medium-Term):**
    - Add `kernel/` config fragments + build script to optionally compile a hardened mainline LTS kernel directly (enabling `CONFIG_LOCK_DOWN_KERNEL`, `CONFIG_HARDENED_USERCOPY`, `CONFIG_INIT_ON_ALLOC_DEFAULT_ON`, trimmed unused subsystems) without depending solely on Alpine's packaging cadence.
  - [ ] **Bare-Metal Test Matrix:**
    - Verify Live USB + disk install + WiFi + audio + suspend + A/B rollback on at least 2–3 real `x86_64` machines (e.g., Intel laptop, AMD mini-PC, dual-NIC router box) and log hardware compatibility results in `docs/hardware.md`.

---

## P5 — Public Distribution & Launch Readiness

> **Goal:** Make MooRust legally compliant, trustworthy to download, effortless to try in 5 minutes, and ready for public distribution (GitHub Releases, Reddit `r/linux`, Hacker News, DistroWatch).

### 1. Licensing & Legal Compliance (Mandatory Before Publishing ISOs)
- **Current gap:** No root `LICENSE` file exists yet, while published ISOs redistribute GPLv2 Linux kernel binaries, GPLv3 GRUB binaries, and redistributable firmware blobs.
- **Tasks:**
  - [ ] Add an explicit root `LICENSE` file for MooRust userspace (e.g., MIT / Apache-2.0 or GPLv3).
  - [ ] Add `THIRD_PARTY_LICENSES.md` / `NOTICE` documenting licenses for bundled Linux kernel (GPLv2), GRUB (GPLv3), Alpine `linux-firmware-*`, embedded fonts, and Rust crate dependencies.
  - [ ] Ensure every public ISO release includes GPL-compliant corresponding source references (exact pinned kernel/GRUB package versions + upstream source URLs or mirrored source tarballs).

### 2. Release Pipeline, Trust Chain & VM/Cloud Images
- **Tasks:**
  - [ ] Create `.github/workflows/release.yml` triggered on version tags (`v*`) to build and publish official release artifacts on GitHub Releases:
    - `moorust-X.Y.Z.iso` (GUI Desktop, LTS drivers)
    - `moorust-cli-X.Y.Z.iso` (CLI/Server/Router, LTS drivers)
    - `moorust-cli-X.Y.Z-vm.iso` (lean VM edition)
    - Pre-built virtual disk images (`.qcow2` for QEMU/KVM/Proxmox, `.vmdk` / `.ova` for VirtualBox/VMware) so users can test-drive MooRust in 1 minute without flashing a USB stick, with **safe `/data` auto-grow** (`moorust disk grow` / first-boot resize when a VM disk is enlarged).
    - `SHA256SUMS` + detached cryptographic signature (`SHA256SUMS.sig` via Ed25519/minisign or GPG) with the public key published in the repo and website.
  - [ ] **Ventoy Boot Compatibility:** Verify hybrid BIOS/UEFI ISOs boot cleanly when copied directly onto a Ventoy USB drive (not just `dd`/Etcher).
  - [ ] **Production Update Key Management:**
    - Separate development signing keys from the official production Ed25519 release key; back up the production key offline.
    - Support **key rotation** in `moorust-os/src/updater.rs` (`/usr/lib/moorust/update.pub` accepting a list of trusted public keys so key rotation never strands installed systems).
  - [ ] **Official Update & Package Hosting:**
    - Host signed update manifests, bundles, and `moorust pkg` repository on a stable static CDN/domain (e.g., `dl.moorust.org` / Cloudflare R2 / GitHub Releases) with `stable` and `testing` channels.
    - Pre-configure the official `stable` update URL as the default inside release ISOs so installed machines get one-click updates out of the box.

### 3. First-Impression, Landing Page & Documentation Structure
- **Current gap:** `README.md` is 54 KB with no screenshots/media, making it dense for first-time visitors.
- **Tasks:**
  - [ ] Split deep manuals out of `README.md` into `docs/` (`docs/install.md`, `docs/desktop.md`, `docs/router.md`, `docs/server.md`, `docs/wifi.md`, `docs/security.md`, `docs/hardware.md`).
  - [ ] Turn `README.md` into a crisp landing page:
    - Clear 1-sentence value proposition & comparison table (size, boot time, pure-Rust core, atomic A/B rollback).
    - Screenshots & short demo GIFs (Desktop GUI, `mc`/`wifi` TUI, Web Admin UI, boot speed).
    - 3-step Quick Start (Download → Verify checksum → Run in QEMU / VirtualBox / USB via Ventoy, Etcher, or Rufus).
  - [ ] Publish a clean static website (GitHub Pages / Cloudflare Pages) with direct ISO/VM downloads, checksum verification commands, screenshots, Hardware Compatibility List (HCL), and Getting Started docs.

### 4. First-Boot UX, OS Identity & Community Governance
- **Tasks:**
  - [ ] **Standard `/etc/os-release`:** Populate freedesktop-compliant `/etc/os-release` (`NAME`, `PRETTY_NAME`, `ID=moorust`, `VERSION_ID`, `HOME_URL`, `DOCUMENTATION_URL`, `BUG_REPORT_URL`).
  - [ ] **First-Boot Welcome Wizard (OOBE):** On first live/installed desktop boot, guide new users through keyboard layout, WiFi, account creation, timezone, and "Install to Disk" vs "Try Live".
  - [ ] **Installer Safety & Clarity:** Show clear disk/partition preview before erasing any drive (highlighting existing OS partitions to prevent accidental data loss), and evaluate future dual-boot / custom-partition support.
  - [ ] **Release Cadence & `CHANGELOG.md`:** Move past static `0.8.0` to disciplined SemVer releases (`v0.9.0-beta.1` → `v1.0.0`) with user-facing release notes, breaking changes, and known limitations.
  - [ ] **Open-Source Governance Files:** Add `SECURITY.md` (vulnerability disclosure policy), `CONTRIBUTING.md`, and `.github/ISSUE_TEMPLATE/` (Bug Report requesting `moorust diag` output, and Hardware Compatibility Report).
  - [ ] **Pre-Launch Verification Gate:** Before public announcement (HN / `r/linux` / DistroWatch), verify boot + install + networking + rollback across ≥3 physical `x86_64` machines and major hypervisors (QEMU, VirtualBox, VMware, Proxmox), and publish an honest breakdown of beta limits and Core Pure-Rust vs Add-on boundaries.

---

## Post-v1.0 / Future Architecture

- [ ] **ARM64 (`aarch64-unknown-linux-musl`) Readiness:** Keep focus on `x86_64` through v1.0, while keeping architecture-specific code (seccomp BPF syscall/audit tables in `moorust-su`, GRUB EFI target, kernel fetch scripts) cleanly isolated behind `#[cfg(target_arch = "...")]` boundaries so future `aarch64` support (Raspberry Pi, ARM mini-routers, Apple Silicon VMs, cloud ARM servers) is straightforward.
