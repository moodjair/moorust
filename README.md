# MooRust OS

Minimalist `x86_64` Linux operating system / network appliance with a **100% pure-Rust userspace** built from scratch.

> **Current Status:** v0.3.0 (DHCPv4 Client + Pubkey `sshd` + `ping`/`dns`/`http` Diagnostics) — `moorust-init`, `moorust-sh`, `moorust-net`, and `moorust-sshd` all compile to static `musl` binaries (`1.9M` `initramfs.cpio.gz`) and have been verified end-to-end in QEMU including DHCP lease acquisition, passwordless public-key `ssh`, internet `ping`, DNS lookup, and HTTP GET. See [ARCHITECTURE.md](./ARCHITECTURE.md) for the full technical design and [AGENTS.md](./AGENTS.md) / [CLAUDE.md](./CLAUDE.md) for AI assistant handoff instructions.

---

## Vision & Goals

MooRust OS pairs a minimal mainline Linux kernel (`bzImage`) with a static, pure-Rust userspace (`initramfs.cpio.gz`).

- **Pure-Rust Userspace:** No BusyBox, no GNU Coreutils, no glibc, no systemd, no `iproute2` or `iptables` C binaries. Every userspace component—from PID 1 (`/init`) to networking, service supervision, interactive shell, and network services—is written in Rust and statically compiled against `x86_64-unknown-linux-musl`.
- **Two-File Boot Architecture:** Only `bzImage` (Linux kernel) and `initramfs.cpio.gz` (compressed rootfs containing Rust binaries) are needed to boot in QEMU or on bare-metal `x86_64` hardware via GRUB/Limine/Syslinux.
- **Direct Kernel Interfaces:** Userspace talks directly to the Linux kernel via syscalls (`mount`, `reboot`, `sethostname`, `ioctl`, `/proc/sys/*`) and Netlink (`rtnetlink`, `nfnetlink`/nftables) instead of spawning external C CLI tools.
- **Fast Iteration:** Boot and test changes in seconds using `qemu-system-x86_64` without disk images.

---

## Target Architecture (Planned)

```text
+-------------------------------------------------------+
|                   QEMU / x86_64 Host                  |
+-------------------------------------------------------+
|  1. Linux Kernel (bzImage)                            |
|     - Minimal config: virtio, e1000/r8169, nvme,      |
|       Netfilter/nftables, initramfs, serial console   |
+-------------------------------------------------------+
|  2. Root Filesystem (initramfs.cpio.gz)               |
|     - /init (PID 1, static Rust musl binary)          |
|       ├── Mount /proc, /sys, /dev, /run, /tmp         |
|       ├── Configure sysctl (ip_forward, etc.)         |
|       ├── Configure interfaces & routes (Netlink)     |
|       ├── Apply NAT/firewall rules (nftables/Netlink) |
|       ├── Supervise services (DHCP, DNS, SSH/Web)     |
|       └── Spawn interactive Rust shell on ttyS0/tty0  |
+-------------------------------------------------------+
```

---

## Planned Repository Layout

```text
moorust/
├── README.md              # Project overview & roadmap
├── ARCHITECTURE.md        # Detailed system & crate design
├── AGENTS.md              # Cross-agent instructions for AI coding assistants
├── CLAUDE.md              # Claude Code specific context & conventions
├── .gitignore
├── Cargo.toml             # (Planned) Rust workspace root
├── crates/
│   ├── moorust-init/      # (Planned) PID 1 init & process supervisor
│   ├── moorust-net/       # (Planned) Netlink interface/route & nftables NAT manager
│   ├── moorust-sh/        # (Planned) Minimal interactive diagnostic shell
│   ├── moorust-dhcp/      # (Planned) Pure-Rust DHCP client/server
│   └── moorust-dns/       # (Planned) Lightweight DNS forwarder
├── kernel/                # (Planned) Minimal x86_64 kernel config fragments & build script
└── scripts/               # (Planned) initramfs packaging & QEMU runner scripts
```

---

## Roadmap

- [x] **Phase 0: Design & Documentation** — Define architecture, invariants, and AI handoff docs.
- [x] **Phase 1: Toolchain & Minimal Boot** — Installed `rustup` + `x86_64-unknown-linux-musl`, built static `moorust-init` (`/init`), fetched `bzImage` (`linux-virt`), and verified boot + clean `poweroff` in `qemu-system-x86_64`.
- [x] **Phase 2: Interactive Shell & Diagnostics** — Built `crates/moorust-sh` (`/bin/sh` with `ps`, `free`, `uptime`, `ls`, `cat`, `mounts`, `uname`, `-c` exec, external binary dispatch) and PID 1 service supervision in `crates/moorust-init`.
- [x] **Phase 3: Pure-Rust Networking, DHCPv4 Client, Diagnostics & SSHD** — Built `crates/moorust-net` (`/bin/netctl` via `rtnetlink` + RFC 2131 DHCPv4 client writing `/etc/resolv.conf` + multi-call `/bin/ping`, `/bin/dns`, `/bin/http`) and `crates/moorust-sshd` (`/bin/sshd` via pure-Rust `nordisk-russh` on `:22` with `/etc/ssh/authorized_keys` pubkey auth, password fallback, PTY + `exec` support).
- [ ] **Phase 4: Router & Appliance Services** — Netfilter/nftables NAT via Netlink, DHCPv4 server (LAN), and local DNS forwarder.
- [ ] **Phase 5: Bare-Metal Deployment** — Packaging `bzImage` + `initramfs.cpio.gz` into a bootable ISO/USB image with Limine or GRUB for real `x86_64` hardware.

---

## Host Environment Notes

Checked on initial setup:
- **Available on host:** `qemu-system-x86_64`, `cpio`, `gzip`
- **To be installed before Phase 1:** `rustup`, `cargo`, `rustc`, and target `x86_64-unknown-linux-musl`
