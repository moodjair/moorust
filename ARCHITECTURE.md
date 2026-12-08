# MooRust OS — Architecture & Design

This document defines the technical design for MooRust OS before implementation begins. All contributors (human and AI) should follow these design decisions unless explicitly revised.

---

## 1. Core Design Principles

1. **Pure-Rust Userspace:**
   - Every executable in `initramfs.cpio.gz` is compiled from Rust using the `x86_64-unknown-linux-musl` target as a statically linked binary (`-C target-feature=+crt-static` / musl default).
   - **Zero C userspace tools:** Do not include BusyBox, glibc, `sh`/`bash`, `iproute2`, `iptables`, or `systemd`.
   - **Direct kernel interaction:** Use Rust syscall wrappers (e.g., `rustix` or `nix`) and Netlink crates (e.g., `rtnetlink`, `netlink-packet-route`) rather than shelling out.
2. **Two-Artifact Boot Model:**
   - `bzImage`: Minimal Linux kernel for `x86_64`.
   - `initramfs.cpio.gz`: Compressed cpio archive (`newc` format) containing `/init` (PID 1) and supporting binaries/directories.
3. **Fail-Safe PID 1:**
   - In Linux, if PID 1 exits, the kernel panics (`Attempted to kill init!`).
   - `/init` must handle panics/errors gracefully, reap orphaned child processes (`waitpid(-1, WNOHANG)` on `SIGCHLD`), and only terminate via explicit `reboot(RB_POWER_OFF)` / `reboot(RB_AUTOBOOT)` syscalls.

---

## 2. Boot & PID 1 Lifecycle (`moorust-init`)

When the Linux kernel finishes hardware initialization and unpacks `initramfs.cpio.gz` into tmpfs, it executes `/init` as PID 1.

```text
Kernel boots
  └── execve("/init") as PID 1
        ├── 1. Mount virtual filesystems:
        │      - devtmpfs -> /dev
        │      - proc     -> /proc
        │      - sysfs    -> /sys
        │      - tmpfs    -> /run, /tmp
        │      - devpts   -> /dev/pts (optional, for PTYs)
        ├── 2. Initialize console & logging (dmesg / kmsg / serial ttyS0)
        ├── 3. Apply kernel sysctl parameters via /proc/sys/*
        │      - e.g., net.ipv4.ip_forward = 1
        ├── 4. Bring up network interfaces & routing via Netlink
        │      - lo (127.0.0.1/8)
        │      - eth0 / eth1 (static or DHCP)
        ├── 5. Apply firewall / NAT rules (Netfilter / nftables)
        ├── 6. Start & supervise background services (DHCP, DNS, etc.)
        └── 7. Run interactive console shell (moorust-sh) & reap loop
```

### PID 1 Responsibilities
- **Mount setup:** Create mountpoint directories if missing (`0755`) and call `mount(2)` directly.
- **Zombie reaping:** Install a `SIGCHLD` handler or loop with `waitpid` so background services and shell subcommands never become zombies.
- **Clean shutdown:** Catch `SIGTERM`/`SIGINT` or handle shell `poweroff`/`reboot` commands by sending `SIGTERM` to supervised children, syncing filesystems (`sync()`), and calling `reboot(2)`.

---

## 3. Userspace Components (Cargo Workspace)

To keep binaries small and modular, the userspace will be organized as a Cargo workspace under `crates/`:

| Crate | Binary / Role | Key Responsibilities |
| :--- | :--- | :--- |
| `moorust-init` | `/init` (PID 1) | Mounts, sysctl, signal handling, zombie reaping, service supervision, launching shell. |
| `moorust-net` | Library + CLI (`netctl`) | Netlink (`rtnetlink`) link up/down, IP assignment, routing table, and nftables NAT. |
| `moorust-sh` | `/bin/sh` (or built-in) | Minimal interactive REPL for diagnostics (`ls`, `cat`, `ps`, `ip`, `dmesg`, `poweroff`, `reboot`). |
| `moorust-dhcp` | Service (Phase 4) | Pure-Rust DHCP client (WAN) and DHCPv4 server (LAN). |
| `moorust-dns` | Service (Phase 4) | Lightweight UDP/TCP DNS forwarder and local cache. |

> **Design Note:** Early phases (Phase 1–2) can either keep `moorust-sh` as a separate binary in `/bin/` or compile it as a multi-call / built-in module inside `/init` to keep the initial `initramfs` ultra-simple.

---

## 4. Kernel Configuration (`bzImage`)

The kernel should be kept minimal for fast compilation and small image size, while supporting both QEMU and common `x86_64` hardware:

- **Core:** 64-bit (`CONFIG_64BIT`), `CONFIG_BLK_DEV_INITRD`, `CONFIG_RD_GZIP`, `CONFIG_DEVTMPFS`, `CONFIG_DEVTMPFS_MOUNT`, `CONFIG_TMPFS`, `CONFIG_PROC_FS`, `CONFIG_SYSFS`.
- **Console / TTY:** `CONFIG_SERIAL_8250`, `CONFIG_SERIAL_8250_CONSOLE`, `CONFIG_TTY`, `CONFIG_VT` (for QEMU `-nographic` via `ttyS0` and VGA `tty0`).
- **QEMU & Virtualization:** `CONFIG_VIRTIO_PCI`, `CONFIG_VIRTIO_NET`, `CONFIG_VIRTIO_BLK`, `CONFIG_E1000`, `CONFIG_E1000E`.
- **Bare-Metal x86_64 NICs & Storage (later phases):** Intel (`igb`, `ixgbe`), Realtek (`r8169`), NVMe, AHCI, USB host/storage.
- **Networking & Router Features:** `CONFIG_NET`, `CONFIG_INET`, `CONFIG_NETLINK_DIAG`, `CONFIG_IP_MULTICAST`, `CONFIG_IP_ADVANCED_ROUTER`, `CONFIG_NETFILTER`, `CONFIG_NF_TABLES`, `CONFIG_NF_TABLES_IPV4`, `CONFIG_NFT_NAT`, `CONFIG_NFT_MASQ`.

---

## 5. Build & Boot Pipeline (Target Design)

1. **Compile Rust userspace:**
   ```bash
   cargo build --release --target x86_64-unknown-linux-musl
   ```
2. **Assemble `initramfs` staging directory:**
   - Copy `/init` (and any `/bin/*` binaries) into `build/rootfs/`.
   - Create base directories: `proc`, `sys`, `dev`, `run`, `tmp`, `etc`.
   - Ensure `/init` has executable permissions (`chmod 0755`).
3. **Package `initramfs.cpio.gz`:**
   ```bash
   (cd build/rootfs && find . -print0 | cpio --null -ov --format=newc | gzip -9) > build/initramfs.cpio.gz
   ```
4. **Boot in QEMU:**
   ```bash
   qemu-system-x86_64 \
     -kernel build/bzImage \
     -initrd build/initramfs.cpio.gz \
     -nographic \
     -m 256M \
     -append "console=ttyS0 quiet"
   ```
   *(Remove `quiet` during early debugging to see full kernel boot logs.)*
