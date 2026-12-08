# CLAUDE.md

This file provides guidance to Claude Code (claude.ai) and compatible AI assistants when working in this repository.

## Project Overview
**MooRust OS** is a minimalist `x86_64` Linux distribution / network appliance with a **100% pure-Rust userspace** statically compiled with `x86_64-unknown-linux-musl`, paired with a minimal Linux kernel (`bzImage`) and `initramfs.cpio.gz`.

Refer to:
- [README.md](./README.md) for the roadmap and planned layout
- [ARCHITECTURE.md](./ARCHITECTURE.md) for the boot lifecycle, crate responsibilities, and kernel config
- [AGENTS.md](./AGENTS.md) for strict project invariants and verification rules

## Key Rules
- **No C userspace:** Do not introduce BusyBox, glibc, `sh`, `ip`, `iptables`, or dynamic libraries into the target rootfs.
- **Static musl target:** Always compile target binaries for `x86_64-unknown-linux-musl`.
- **Syscalls & Netlink over subprocesses:** Prefer `rustix`/`nix` and `rtnetlink` over `std::process::Command` to external tools.
- **PID 1 discipline:** `/init` must handle `SIGCHLD` zombie reaping and must not return from `main()` without calling `reboot(2)`.

## Current Status
Phase 3+ Complete (v0.3.0: Shell, Netlink + DHCPv4 Client, `ping`/`dns`/`http`, and Pure-Rust Pubkey `sshd`). Ready for Phase 4.
- Workspace crates: `moorust-init` (`/init`), `moorust-sh` (`/bin/sh`), `moorust-net` (`/bin/netctl` + symlinks `/bin/ping`, `/bin/dns`, `/bin/nslookup`, `/bin/http`), `moorust-sshd` (`/bin/sshd`).
- All 4 binaries are static-pie musl executables packed into `build/initramfs.cpio.gz` (1.9M).
- `scripts/build-initramfs.sh` automatically bundles `$HOME/.ssh/*.pub` into `/etc/ssh/authorized_keys` for passwordless `ssh -p <SSH_PORT> root@127.0.0.1` (password fallback: `moorust`).

## Commands
```bash
# Fetch minimal x86_64 kernel (build/bzImage)
./scripts/fetch-kernel.sh

# Build static userspace & pack initramfs
./scripts/build-initramfs.sh

# Boot in QEMU
./scripts/run-qemu.sh
```
