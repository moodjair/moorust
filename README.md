# MooRust OS

Minimalist `x86_64` Linux operating system / network appliance with a **100% pure-Rust userspace** built from scratch.

> **Current Status:** MooRust CLI v0.8.0 (the version is in the `VERSION` file; a graphical edition, plain "MooRust", is planned) — a small server (service manager, containers, logs, time sync) and NAT router with DHCP and DNS, persistent storage, bootable BIOS/UEFI ISO, key-only SSH by default, POSIX-style shell with core commands, Linux-style networking tools, and `nano` / `mc` / `top` work-alikes, plus `sshd` and an `ssh` client. All userspace is static `musl` Rust and boot-tested in QEMU. See [ARCHITECTURE.md](./ARCHITECTURE.md) for the design and [AGENTS.md](./AGENTS.md) / [CLAUDE.md](./CLAUDE.md) for AI assistant handoff instructions.

---

## Vision & Goals

MooRust OS pairs a minimal mainline Linux kernel (`bzImage`) with a static, pure-Rust userspace (`initramfs.cpio.gz`).

- **Pure-Rust Userspace:** No BusyBox, no GNU Coreutils, no glibc, no systemd, no `iproute2` or `iptables` C binaries. Every userspace component—from PID 1 (`/init`) to networking, service supervision, interactive shell, and network services—is written in Rust and statically compiled against `x86_64-unknown-linux-musl`.
- **Two-File Boot Architecture:** Only `bzImage` (Linux kernel) and `initramfs.cpio.gz` (compressed rootfs containing Rust binaries) are needed to boot in QEMU or on bare-metal `x86_64` hardware via GRUB/Limine/Syslinux.
- **Direct Kernel Interfaces:** Userspace talks directly to the Linux kernel via syscalls (`mount`, `reboot`, `sethostname`, `ioctl`, `/proc/sys/*`) and Netlink (`rtnetlink`, `nfnetlink`/nftables) instead of spawning external C CLI tools.
- **Fast Iteration:** Boot and test changes in seconds using `qemu-system-x86_64` without disk images.

---

## Shell and core commands

Interactive shells have an Ubuntu-like coloured prompt and the aliases `ll`, `la`, `..` (`/etc/profile`; your own go in `/root/.shrc`). Login shells (console and SSH) show `/etc/motd` with the address, storage state and common commands.

`/bin/sh` is a POSIX-style shell written for this project: pipelines, redirections, here-documents, `&&`/`||`, `$VAR`/`${VAR:-x}`, `$(...)`, `$((...))`, globs, `if`/`for`/`while`/`case`, functions, aliases, background jobs, scripts and `Ctrl+C`.

Core commands (`ls`, `cp`, `find`, `grep`, `sed`, `sort`, `ps`, `kill`, `mount`, ...) are applets inside the same binary, linked into `/bin`. Run `help` for the list. They cover the common options, not the full GNU set.

---

## Tests

```bash
./tests/run.sh               # unit tests, build, host terminal tests, QEMU boot tests
python3 tests/qemu.py basic  # one QEMU group only
```

GitHub Actions can run the same script on demand (Actions tab → CI → Run workflow); it does not run on push.

---

## Desktop test
`python3 tests/desktop.py` boots the GUI edition in QEMU and drives it with keyboard and mouse (needs `EDITION=gui KERNEL_FLAVOR=lts ./scripts/make-iso.sh`; the browser steps need `build/moorust-browser.tar.gz`). `python3 tests/chromium.py` does the same for the Chromium and Google Chrome add-ons (needs `scripts/build-chromium.sh`; Chrome is downloaded from Google inside the VM). `DESK_SHOTS=DIR` keeps screenshots.

## Console login

The console is open until a password is set with `passwd`; after that it asks for it. `passwd -d` removes it again. A forgotten password can be bypassed with the `moorust.nopersist` boot option.

---

## Booting on real hardware

```bash
KERNEL_FLAVOR=lts ./scripts/fetch-kernel.sh   # kernel with PC network and disk drivers
KERNEL_FLAVOR=lts ./scripts/make-iso.sh       # build/moorust-cli-0.8.0.iso (BIOS + UEFI)
sudo dd if=build/moorust-cli-0.8.0.iso of=/dev/sdX bs=4M oflag=sync   # this ERASES /dev/sdX
```

Needs `grub-pc-bin`, `grub-efi-amd64-bin`, `xorriso` and `mtools` on the build host. Secure Boot must be off. Only `eth0` is configured by DHCP at boot; use `netctl set-dhcp ethN` for another port. The ISO is tested in QEMU (BIOS and UEFI, USB, NVMe, SATA, Intel NICs), not yet on physical hardware. Network cards that need firmware files may not work.

---

## Drivers and memory

Only the drivers for hardware that is present are loaded, at boot and when something is
plugged in later (`modprobe --watch`). The kernel asks `modprobe` for the rest (file
systems, firewall, encryption) when first used. Module files stay compressed in RAM. A
module that nothing asks for can be named in `/etc/modules`. In a 1 GiB VM an idle system
uses about 160 MiB with the `lts` kernel.

**Low memory.** Swap is compressed RAM (zram, zstd or lz4) by default: half the memory, at
most 8 GB, so a program that grows too big slows the machine down instead of getting
something killed. `moorust swap` shows it (with the compression ratio); `moorust swap zram
25%|2G|off` changes it and `moorust swap file 2G` / `moorust swap file off` adds or removes a
swap file on the persistent disk (`/data/swapfile`, used after zram). Settings live in
`/etc/moorust/swap.conf`. If memory still runs out, the kernel spares init, `sshd`, `svcd`
and the desktop, so the machine stays reachable over SSH.

## WiFi

Run `wifi` for a full-screen list of networks: choose one, type the password, done. The
choice is saved in `/etc/wifi.conf` (root only) and reconnected at every boot; on a live
USB it persists once `moorust usb-data` has been run. Everything is written in Rust: no
wpa_supplicant.

```
wifi                      interactive screen
wifi scan | status
wifi connect "Name"       WPA2 or WPA3 password network
wifi connect "Name" --identity user@example.com --domain example.com [--ca file.pem]
wifi forget "Name"
wifi prefer "Name"        join a saved network now (it is tried first from then on)
```

- **Supported:** open, WPA2-Personal (also with protected management frames),
  WPA3-Personal (SAE, hunt-and-peck; a network offering both is used as WPA2) and
  WPA2-Enterprise with EAP-TTLS + MSCHAPv2.
- **Not supported:** WEP, WPA3-Enterprise, PEAP, certificate logins (EAP-TLS), captive portals, and
  WPA3 access points that accept only hash-to-element (set them to WPA2/WPA3 mixed mode).
- **Enterprise server check:** the login server's certificate is always verified, by CA
  and domain or by a SHA-256 fingerprint you confirm. A server that fails the check never
  receives the password.
- **Stored secrets:** WPA2 keeps the derived key, WPA3 the password itself (it cannot be pre-derived; the
  file is root-only) and Enterprise the NT hash, not the
  password. Either is still enough to join the network, so protect the file.
- **Adapters:** Realtek USB `rtw89` (8851B, 8852A, 8852B; includes the D-Link 2001:3321)
  and Intel `iwlwifi` (3168, 7265D, 8260, 8265, 9000, 9260, AX200, AX201) on the `lts`
  image. When no adapter is recognised, `wifi` lists the device IDs it sees. Other chips need their module and firmware added to
  `scripts/fetch-kernel.sh`.
- **Limits:** tested against hostapd on a simulated radio, not yet on a physical adapter.
  The TLS cryptography (`rustls-rustcrypto`) is an alpha release without an audit. With a
  LAN cable also connected, traffic keeps using the cable.

## MooRust Web (admin panel in a browser)

Like LuCI on OpenWrt: Status, Network (WiFi), Services, Software, Update, Backup, Logs and Power in a page that works on a phone. **Off by default**, and it listens on `127.0.0.1` only: you reach it with an SSH tunnel.

```bash
sudo moorust-web on        # also: Settings -> Web on the desktop; remembered across reboots
moorust-web status         # shows the address and the tunnel command
sudo moorust-web off
# on your own computer:
ssh -L 8080:127.0.0.1:8080 USER@ADDRESS-OF-THE-MACHINE      # then open http://127.0.0.1:8080
```

Log in with an administrator account (the same accounts and passwords as `sudo`). The port can be changed with `port=NNNN` (1024 or more) in `/etc/moorust/web.conf`.

- **Two processes.** `moorust-web serve` (a service, `/etc/services/moorust-web`) starts a *helper* with root's rights and a *front* that speaks HTTP. The front runs as the number 65100 in an empty jail (`/run/web/jail`), without any rights (`no_new_privs`); it parses HTTP and keeps the sessions. It asks the helper for things over a Unix socket, and the helper only knows the fixed list of actions in `crates/moorust-web/src/proto.rs` (never a command line), checks every argument again, runs the system's own tools (`service`, `wifi`, `desk addon`, `moorust`) without a shell, and writes `/var/log/web.log`. A new action means a new line in that list and its test.
- **Login.** Argon2 passwords of `moorust-users`, administrators only. Failed tries are limited per account, per address and for everybody together, with a wait that doubles (in the front and again in the helper). Session cookie: 256 random bits, `HttpOnly`, `SameSite=Strict`, 30 minutes idle (12 hours at most), a new id at login. Every form carries a CSRF token; `Origin` and `Host` are checked (a name that is not 127.0.0.1/localhost is refused). Answers carry CSP (`default-src 'self'`), `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`. No script from outside; one small script of ours refreshes Status and job output.
- **Dangerous actions** (restart, shut down, remove a WiFi network, remove software) ask for your password again.
- **HTTP parser.** Strict: lines 8 KB, head 16 KB, 32 headers, body 1 MB, 16 connections, 15 s for a whole request; one request per connection; repeated or odd `Content-Length`, any `Transfer-Encoding` (chunked), folded headers, bare line feeds and control characters are refused.
- **WiFi.** Saved networks are listed (names and type only) and removed; a network is added by typing its password in the form (it travels to `wifi connect NAME --password-stdin` on standard input, never on a command line). WPA2-Enterprise stays with the `wifi` command.
- **Software** works on the desktop edition (`desk addon list|install|remove|check`); jobs run in the background and the page follows the output. Chromium comes from a file: install it in Settings.
- **Update and Backup** pages only show the state for now.
- **TLS** is not used (loopback, behind SSH). The code is ready for it: `server::serve_connection` takes any stream and `Front::secure` adds `Secure` to the cookie.
- The SSH server accepts `ssh -L` to loopback addresses only.
- Tests: `cargo test -p moorust-web` (parser with hostile input, sessions, CSRF, rate limits, the action whitelist, the commands the helper runs) and `python3 tests/web.py` (QEMU: on, tunnel, login, every page, refusals, the log, off; needs `cargo build --release -p moorust-web -p moorust-sshd` and an image).

## Running a server

Attach a persistent disk (below): programs go in `/data`, logs in `/var/log`.

```bash
service add api --dir /data/api --env PORT=8080 -- /data/bin/api   # starts now and at every boot
service list                      # also: status, start, stop, restart, enable, disable, remove
service logs -f api
```

A service that exits is restarted (`--restart always|on-failure|never`), with a growing delay. Definitions are in `/etc/services/`. The clock is set by SNTP from `pool.ntp.org`; `/etc/ntp.conf` holds `server NAME` lines (`server none` turns it off), and `ntp status` shows the result. SSH logins are recorded in `/var/log/sshd.log`, together with file transfers (who wrote, removed or renamed which file). Files are copied with any SFTP or scp client (OpenSSH `sftp`/`scp`, also `scp -O`, WinSCP, FileZilla): the SFTP subsystem and the legacy `scp -t`/`-f` run as the logged-in user, in their home directory. From MooRust itself: `scp [-rpq] [-P port] [-i key] src... dst` and `sftp [-P port] [-i key] [-b file] [user@]host`. Limits and TCP settings (65536 open files, BBR) come from `/etc/sysctl.conf`.

### Timers (cron)

```bash
service add backup  --every 1h            -- /data/bin/backup.sh
service add laporan --at 02:00,14:30      -- python3 /data/laporan.py
service add bersih  --cron '*/5 * * * *'  -- /data/bin/bersih.sh
service add catat   --user budi --cron '0 9 * * mon-fri' -- /data/home/budi/catat.sh
service timers                            # schedule, next run, last run and its result
service start backup                      # run it once now; stop ends a run in progress
```

A service with a schedule runs at those times (local time, see `timezone`) instead of all the time; its output goes to `/var/log/NAME.log`. Crontab lines take `*`, `*/n`, ranges, lists, names and `@hourly`/`@daily`/`@weekly`/`@monthly`. A run missed while the machine was off comes once at boot (the last run is kept in `/var/log/timers/`), and a run still going when the next is due makes it skip that one. `--user` runs it as that account, in its home. Settings → Timers on the desktop shows, adds, runs, turns off and removes them.

### Containers

Programs that need a normal distribution run in `box`, from a root filesystem tarball:

```bash
# on the server (needs the data disk and a network): downloads Alpine once, checked by a pinned SHA-256
box pull alpine web
# or from another machine, with any root filesystem tarball
ssh root@server box import web - < alpine-minirootfs-x86_64.tar.gz
box run web apk add --no-cache nginx
service add web -- box run --memory 256M --cpus 2 --pids 100 web nginx -g 'daemon off;'
```

`--env K=V`, `--volume /data/site:/srv` and `--dir` are also accepted. `box run -d NAME ...` runs in the background (output in `box logs NAME`); `box ps` lists what is running and `box stop NAME` stops it. `box` separates files and processes and limits resources. It is **not a security boundary against hostile code**: containers run as root, share the host network, and have no seccomp filter. `box pull` fetches only the Alpine base, not images from a registry, and `box` does not run Docker Compose.

---

## Install to a disk, update, roll back

Boot the ISO, then:

```bash
moorust install /dev/sda          # ERASES the disk; asks you to type its name
moorust install /dev/sda --data /dev/sdb              # files and settings on a second disk
moorust install /dev/sda [--data /dev/sdb] --keep-data  # reinstall, keep files and accounts
reboot                            # remove the ISO or USB stick
```

**Guided installer (desktop edition, live session):** menu *System → Install MooRust* (only shown while running from the install media, as root). Pages: the disk (disks in use, too small or the installation media itself are greyed out with the reason; what is on the chosen disk is listed by name, and "EVERYTHING ... will be ERASED" is shown on the disk page and again on the last one), the computer name and the first user with password (an administrator, no other account, no root password), optional WiFi (opens the Network window; a network joined during the install is remembered on the new system), and a confirm page where the disk's name must be typed and the red button pressed twice. Only then `moorust install DISK --yes --hostname NAME --user NAME --password-stdin` runs (the password goes through standard input, never the command line) and the page shows its progress, then "Restart now". The text installer is unchanged and has the same options: `moorust install /dev/sda --hostname kantor --user budi --password-stdin --yes` (password on the first line of stdin). The name and account are checked before the disk is touched.

The disk gets a bootloader for BIOS and UEFI, two system slots and a data partition (`/data`, logs, settings). SSH keys, network settings and services of the running system are copied over, and the **firewall is on (SSH only)**. Add `--serial` for a headless machine with a serial console.

Update from your own machine:

```bash
./scripts/make-update.sh          # or KERNEL_FLAVOR=lts ./scripts/make-update.sh
ssh root@server moorust update - --reboot < build/moorust-cli-0.8.0-vm.update.tar
```

The new version goes into the unused slot and is tried **once**. It becomes the default only after SSH and the network have worked for a few seconds; otherwise the machine returns to the previous version by itself (unloadable kernel, panic, or unreachable after 3 minutes). `moorust status` shows the slots and `moorust rollback` switches back by hand.

Limits: a system that freezes completely before `/init` runs still needs a power cycle (no hardware watchdog). Secure Boot must be off. The bootloader itself is not updated by `moorust update`. Tested in QEMU only.

---

## Live USB with persistent data

Write the ISO to a USB stick as a disk image (`dd`, balenaEtcher, or Rufus in **DD Image mode**), boot from it, then:

```bash
moorust usb-data      # asks you to type the disk name
reboot
```

The free space becomes the data partition (`/data`, `/etc`, `/root`, `/var/log`); settings made before this are kept. The system itself still runs from RAM. To upgrade, write the new ISO to the same stick and run `moorust usb-data` again: the old data is found and reattached without formatting. Keep a backup anyway. Live mode has no firewall until `firewall on` and no console password until `passwd`.

---

## Firewall

On an installed server the firewall is on. Elsewhere, turn it on with `firewall on`; SSH stays open.

```bash
firewall allow 80          # also 53/udp
firewall deny 80
firewall status            # and: firewall off
```

It filters incoming traffic only. Note that `svcd` serves `/metrics` on port 9100 without authentication: keep that port closed unless your monitoring needs it.

---

## Router

With two network ports MooRust is a small NAT router with DHCP and DNS for the LAN, written in Rust (nftables rules are sent over netlink; no `nft`, `iptables` or `dnsmasq`).

```bash
router setup eth0 eth1                  # WAN, LAN; LAN becomes 192.168.10.1/24
router setup eth0 eth1 10.1.0.1/24      # another subnet
router status                           # settings and DHCP leases
router stop                             # and: router start
```

- New connections from the WAN side are refused, **including SSH**. Add `--ssh-from-wan` only if you need it. Running `router setup` through a WAN-side SSH session cuts that session.
- Settings are in `/etc/router.conf`; with a persistent disk the router starts by itself at boot.
- IPv4 only. Not yet: IPv6, VLAN, PPPoE.
- Port forwarding (`router forward add tcp 8080 192.168.10.50:80`), static DHCP leases (`router lease add <mac> <ip>`), in-memory DNS caching, and a Prometheus metrics endpoint (`:9100/metrics` and `/health` via `svcd`, or `svc metrics`) are built in.

---

## Persistent storage

Without a disk everything lives in RAM. Give MooRust an ext4 filesystem labelled `MOOPERSIST` and changes under `/etc` and `/root` (network settings, services, SSH keys and password, host key, your files) survive reboots, as do `/data` and `/var/log`.

```bash
./scripts/make-disk.sh                       # build/persist.img, picked up by run-qemu.sh
sudo mkfs.ext4 -L MOOPERSIST /dev/sdXN       # a real partition: this ERASES it
```

Boot options: `moorust.wait=N` waits N seconds for a slow USB disk, `moorust.nopersist` ignores the disk (useful if a bad setting locks you out). Always use `poweroff` or `reboot`.

**Power cuts and damage.** Before mounting, init reads the disk's ext4 superblock: an unclean
shutdown is only noted (the kernel replays the journal), but errors the kernel has recorded
put a warning on the console and on the desktop at login. What was found is in
`/var/log/boot-fs.log`; `moorust fsck [DEVICE]` shows the same on demand (read-only; a full
repair needs `e2fsck -f` from another system). At shutdown swap files are switched off and
disks are unmounted, or made read-only if something still holds them.

**Full disks.** svcd looks at `/persist` (with `/data`, `/var/log`) and `/` every minute: at
90 % it writes `/var/log/disk.log` and the desktop shows a notice; at 97 % the biggest logs are
cut to their last 256 KB. Logs are kept to about 1 MB with one `.1` copy. `svc disk` checks now.

---

## Extra tools

Other static Rust tools can be baked into the image without changing the source:

```bash
. ~/.cargo/env
cargo install sd hexyl --locked --target x86_64-unknown-linux-musl --root /tmp/extra
EXTRA_BIN=/tmp/extra/bin ./scripts/build-initramfs.sh
```

Only static x86_64 binaries are accepted, and they may not replace a built-in command. Tools that bundle C code (for example `ripgrep`, via `jemalloc`) also need a musl C toolchain on the build host.

---

## Full-screen programs

| Program | Main keys |
|---|---|
| `nano [-l] [-S] [+LINE] file` | syntax colours (`M-Y`), soft wrap (`M-S`), `^O` save, `^X` exit, `^W` search, `^\` replace, `^K`/`^U` cut/paste, `M-U`/`M-E` undo/redo, `^G` help |
| `vi` / `vim [-R] [+N\|+/pat] file` | vim-compatible subset: normal/insert/replace/visual (`v` `V`) modes, motions with counts (`w b e` `0 ^ $` `gg G` `H M L` `f t ; ,` `%` `{ }` `/ ? n N * #`), operators `d y c > < g~ gu gU` with motions and text objects (`iw aw i" a" i( a{ ip`...), `p P J ~ r R x .`, multi-level `u` / `Ctrl+R`, registers `"a`-`"z`, `:w :q :wq :x ZZ ZQ :e :r`, `:s///gc`, `:g/pat/cmd`, `:d :m :t :j :norm`, `:{range}!filter`, `:!cmd`, `:set nu ic scs ai et hls list ts= sw=`. Saves atomically (temp file + rename, mode/owner kept, symlinks followed), keeps CRLF, missing final newline and non-UTF-8 bytes; long lines scroll sideways. `nano` stays the default editor |
| `mc [dir [dir2]]` | `F3` view (read-only `nano -v`; hex viewer for binaries) / `F4` edit in `nano`, `F5`-`F8` copy/move/mkdir/delete, `F9` pull-down menus, `Ctrl+O` a real shell that keeps running (on a remote panel: a login on that machine), `Insert` tag, `F1` help (`Esc` + digit replaces F-keys). **SSH panels:** `Alt+L` or `cd ssh://user@host[:port]/path` opens a remote directory in the active panel (key auth, or a password prompt); browse, view/edit (downloaded, saved back when changed), copy/move files to or from the other panel, mkdir, delete. Done with plain `ls`/`cat`/`rm` over `ssh`, so any SSH server works. Directories cannot be copied yet; `..` at `/` or `cd local` closes the link |
| `top` / `htop` | `/` search, `\` filter, `t` tree, `<` sort, `Space` tag, `F2` setup, `k` signal, `h` help; `top -b -n 1` for scripts |
| `less file` | `/` search, `q` quit |

`nano` is coloured (UI and syntax for Rust, C-like, Go, JS, shell, Python, YAML, TOML, JSON, Markdown, HTML/XML, SQL, Makefile, Dockerfile, diff, systemd units) and has a read-only view mode (`nano -v`).

Not implemented yet: `.nanorc` and custom syntax rules, mouse support, ProxyJump and other advanced options of `~/.ssh/config`, and the `mc` archive virtual filesystems.

---

## Networking

Linux-style tools, all provided by `/bin/netctl` (`netctl help` lists everything):
`ifconfig`, `ip`, `route`, `arp`, `netstat`, `ss`, `hostname`, `ifup`, `ifdown`, `dhclient`, `ping`, `traceroute`, `nslookup`, `wget` (HTTP and HTTPS, redirects; `--no-check-certificate`), `telnet`, `nc` (connect, `-l` listen, `-u` UDP, `-z` port scan with ranges, `-k`).

The `ssh` client reads `~/.ssh/config` (`Host` patterns, `HostName`, `User`, `Port`, `IdentityFile`; the file `mc` SSH panels use too), and checks server keys against `~/.ssh/known_hosts`: a new host is asked about, a changed key is refused. Programs set `MOORUST_SSH_BATCH=1` (never ask) and `MOORUST_SSH_ACCEPT_NEW=1` (trust new hosts).

```bash
netctl set-ip eth1 192.168.50.1/24      # static address, applied now and written to /etc/network.conf
netctl set-dhcp eth0                    # back to DHCP
netctl set-dns 1.1.1.1
netctl save                             # write the live state to /etc/network.conf
```

The root filesystem lives in RAM, so edits to `/etc/network.conf` are lost on reboot. To make them permanent, bake the file into the image:

```bash
NETWORK_CONF=./network.conf ./scripts/build-initramfs.sh
```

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
- [x] **Phase 2: Interactive Shell, Core CLI & TUI Apps** — Built `crates/moorust-sh` (`/bin/sh` with arrow-key history, `Tab` completion, `ls -la`, `mkdir`, `rm`, `cp`, `mv`, `touch`, `grep`, `df`, `dmesg`, `ps`, `free`, `uptime`) plus multi-call TUI apps `/bin/nano` (editor), `/bin/mc` (dual-pane file manager), and `/bin/top` (live CPU/RAM/NIC/process monitor).
- [x] **Phase 3: Pure-Rust Networking, DHCPv4, Diagnostics & SSH Server/Client** — Built `crates/moorust-net` (`/bin/netctl` via `rtnetlink` + DHCPv4 client + multi-call `/bin/ping`, `/bin/dns`, `/bin/http`, `/bin/telnet`, `/bin/nc`) and `crates/moorust-sshd` (`/bin/sshd` + multi-call outbound `/bin/ssh` client & `/bin/ssh-keygen` via pure-Rust `nordisk-russh`).
- [x] **Phase 4: Router** — nftables NAT and firewall over netlink, DHCPv4 server and DNS forwarder (`router`), persistent storage and bootable ISO.
- [ ] **Phase 5: Bare-Metal Deployment** — the GRUB ISO (`scripts/make-iso.sh`) is done and tested in QEMU; verification on physical `x86_64` hardware is still open.

---

## Host Environment Notes

Checked on initial setup:
- **Available on host:** `qemu-system-x86_64`, `cpio`, `gzip`
- **To be installed before Phase 1:** `rustup`, `cargo`, `rustc`, and target `x86_64-unknown-linux-musl`

## Program tambahan: `moorust pkg`
Satu binary statis per program, diunduh dari rilis resminya dan **dicek SHA-256** yang tertanam (file yang berubah ditolak).
`moorust pkg list` · `install NAME...` · `remove NAME` · `info NAME`. Terpasang di `/data/bin` (ada di PATH).
Bawaan: rg, fd, dust, procs, tokei, hyperfine, zoxide, just, gping, bat, eza (arsip `.tar.gz` atau `.zip`). Tambahan sendiri di `/etc/pkg.list`: `NAME VERSION SHA256 FILE-DI-ARSIP URL deskripsi`.
Built-in baru: `tar`, `gzip`, `gunzip`, `zcat`, `diff -u`, `patch`, `cksum`, `curl` (HTTPS).

Arsip (semua Rust murni): `zip` (`-r -q -0..-9 -j -D -y -x`), `unzip` (`-l -v -t -p -o -n -q -j -d DIR`, menolak nama absolut / `..` / lewat symlink), `xz`/`unxz`/`xzcat`, `bzip2`/`bunzip2`/`bzcat`, `zstd`/`unzstd`/`zstdcat` (opsi `-d -c -k -f -z -t -1..-9`; kompresi zstd hanya level tercepat). `tar` mengenali gzip/xz/bzip2/zstd dari isi berkas saat `-x`/`-t`, dan saat `-c` memakai `-z`/`-J`/`-j`/`--zstd` atau akhiran nama (`.tar.xz`, `.tbz2`, ...).

## Alat pengembang: `moorust dev`

Python, git, Node.js, Claude Code, dan Antigravity CLI, disimpan di `/data/dev` (permanen bila ada disk data):

- `moorust dev install [PAKET...]`: Python 3 + pip, git, bash, Node.js + npm (± 140 MB) dari Alpine Linux latest-stable. Index Alpine diperiksa dengan kunci tanda tangan Alpine (`scripts/keys`), lalu setiap paket dicocokkan dengan index (SHA-1 kontrol, SHA-256 isi). Paket lain dari Alpine bisa ditambahkan sebagai argumen.
- `moorust dev claude` / `moorust dev agy`: unduh biner resmi Claude Code (musl, SHA-256 dari manifest) dan Antigravity CLI (musl statis, SHA-512 dari manifest) ke `/data/dev/bin`. Login: jalankan `claude` atau `agy`, buka tautan yang ditampilkan di perangkat lain. Claude Code butuh prosesor dengan AVX2.
- `moorust dev status`, `moorust dev remove`.
- `moorust toolchain install go|rust` (`toolchain list`): Go (± 400 MB, Alpine's `go` pulls in gcc and binutils; `CGO_ENABLED=0 go build` makes static programs) or Rust (`rust`, `cargo`, `gcc`, `musl-dev`; needs 2 GB free on the data disk and 2 GB RAM). Same signed Alpine packages and the same `/data/dev` tree as `dev install`; refused up front when the disk or RAM is too small. Not part of the ISO.

Cara kerjanya: `/data/dev/usr` ditampilkan di `/usr` lewat overlay hanya-baca (dipasang oleh init saat boot), jadi path bawaan paket (`/usr/bin/python3`, `/usr/libexec/git-core`) benar, sementara sistem inti tetap Rust. Loader musl Alpine (`/lib/ld-musl-x86_64.so.1`) dan sertifikat CA (`/etc/ssl/certs/ca-certificates.crt`) ada di image dasar. PATH di `/etc/profile`: `/bin:/data/bin:/data/dev/bin:/usr/bin` (perintah MooRust menang); `SHELL=/usr/bin/bash` bila bash terpasang. `pip install` sistem tidak bisa (`/usr` hanya-baca): pakai `python3 -m venv` atau `pip install --user`.

## Jam dan zona waktu
Jam disetel otomatis oleh SNTP (`ntp status`, `ntp sync`; `ntpdate [-q] [SERVER...]` memakai klien yang sama (crate `moorust-ntp`) dan, tanpa nama server, daftar di `/etc/ntp.conf`). `/etc/TZ` dan `/etc/ntp.conf` ada di `/etc`, yang permanen bila ada disk data. Manual: `date -s '2026-12-09 14:30'`. Zona waktu: `timezone list`, `timezone Asia/Jakarta` (disimpan di `/etc/TZ`; nama tak dikenal boleh berupa aturan POSIX seperti `WIB-7`).

## Gambar di konsol
`fbview GAMBAR.png|GAMBAR.jpg` menampilkan gambar di layar konsol (framebuffer, diskalakan agar muat); tombol apa saja untuk keluar. Di `mc`, F3 pada file PNG/JPEG memakai penampil yang sama. Hanya di konsol fisik/VGA, tidak lewat SSH.
`curl` juga bisa `-w '%{http_code}'`, `-v`, `-D`, `-T`, `-m`, `--retry`, `-b`, `-e` (lihat `curl -h`).

## Multi-user
`adduser [--admin] NAME` (root) membuat akun di `/etc/passwd` (uid mulai 1000, home `/data/home/NAME` mode 0700, permanen bila ada disk MOOPERSIST), `passwd NAME` mengisi kata sandinya (`/etc/ssh/password.NAME`), `deluser [--remove-home] NAME` menghapus. Dengan lebih dari satu akun, `login` di konsol menanyakan nama; akun non-root selalu wajib kata sandi. SSH menerima `user@host` dengan kata sandi atau `~/.ssh/authorized_keys` milik user, dan shell berjalan dengan uid/gid user itu. Prompt `$` untuk non-root.

- `sudo PERINTAH`: hanya untuk administrator (dibuat dengan `--admin`, daftarnya `/etc/sudo.users`), meminta kata sandi sendiri.
- `su [USER] [-c PERINTAH]`: berpindah akun, meminta kata sandi akun tujuan (akun tanpa kata sandi tidak bisa dimasuki).
- `mypasswd`: mengganti kata sandi sendiri.

Ketiganya satu program kecil setuid root (`crates/moorust-su`); lingkungan pemanggil dibuang.

## Desktop: `desk` (edisi GUI)
Edisi GUI langsung masuk desktop saat boot. Bila hanya ada root tanpa kata sandi, tanpa layar login; selain itu muncul layar login (pilih akun, kata sandi; Restart, Shut down, Text console). Menu GRUB "text console, no desktop" (`moorust.text`) melewatinya. `desk` juga bisa diketik di konsol root.

Compositor Wayland sendiri (`crates/moorust-desk`, Rust, tanpa libwayland/xkbcommon, render CPU lewat DRM). Compositor berjalan sebagai root; **aplikasi berjalan sebagai user yang login** (browser pada sesi root berjalan sebagai `nobody`).

- Panel: Menu (atau tombol Super), pintasan File/Browser/Terminal, daftar jendela, jam. Ikon desktop (klik ganda). Notifikasi di kanan atas.
- Jendela: geser, perbesar, kecilkan, tutup (Alt+F4), Alt+Tab; digeser ke tepi kiri/kanan = setengah layar, ke tepi atas = penuh.
- Jendela yang dibuka lebih besar dari layar (VS Code, OnlyOffice di layar kecil) diminta mengecil sebesar ruang yang ada (layar dikurangi panel dan bilah judul) dan digeser agar tepi kanannya terlihat; ukuran yang dikembalikan sesudah "maximize" juga dibatasi. Ukuran tetap bisa diubah dengan tangan. Bilah judul hanya satu: desktop menawarkan `xdg-decoration` dan protokol server-decoration KDE (yang dicari GTK 3: Remmina, dialog Save File Chromium), jadi aplikasi tidak menggambar bilah sendiri.
- Ruang kerja (workspace) 4 buah: Ctrl+Alt+Kiri/Kanan pindah, dengan Shift jendela aktif ikut, Super+1..4 langsung; kotak-kotak di panel untuk klik. Daftar jendela panel dan Alt+Tab hanya ruang kerja saat ini.
- Riwayat clipboard: Super+V menampilkan 20 teks terakhir yang disalin (hanya di memori, dilewati bila ditandai kata sandi, dihapus saat log out); pilih satu lalu Ctrl+V. "Clear history" mengosongkan.
- Seret dan lepas berkas: dari Files ke folder/tempat di sisi/jendela Files lain/peramban (text/uri-list); lepas = salin, dengan Shift = pindah, ke Trash = buang.
- **File explorer** (`desk files`): panel tempat (Home, Documents, Downloads, Pictures, Data, Computer, Trash), tampilan ikon/daftar, pilih banyak (Ctrl/Shift+klik, Ctrl+A), klik kanan untuk menu, salin/potong/tempel, ganti nama (F2), Trash (Delete) dan Restore, hapus permanen (Shift+Delete), Properties, ekstrak tar/tar.gz/tar.xz/tar.bz2/tar.zst/zip (dikenali dari isi berkas), kompres ke .tar.gz atau .zip ("Compress as .zip"), buka sesuai jenis berkas.
- **Penampil gambar** (`desk view`): PNG/JPEG, sebelumnya/berikutnya, zoom, geser.
- **Pemutar media** (`desk play [BERKAS]`): MP3, OGG/Vorbis, FLAC, WAV (symphonia, Rust murni); main/jeda (Spasi), geser posisi (panah kiri/kanan, klik bilah), volume (panah atas/bawah), berikutnya/sebelumnya (N/P), daftar putar satu folder, lanjut otomatis. Video belum didukung.
- **Penampil dokumen** (`desk pdf [BERKAS]`): PDF (hayro, Rust murni); halaman (panah kiri/kanan, PageUp/PageDown, gulir melewati tepi halaman), zoom dan "Fit width", cari teks (Ctrl+F, Enter, F3).
- Text editor (`desk edit`: Ctrl+O buka, Ctrl+S simpan, Ctrl+Shift+S simpan sebagai), terminal, kalkulator. Editor dan penampil gambar memakai **dialog Buka/Simpan** bersama (`moorust_desk::dialog`): tempat (Home, Documents, Downloads, flashdisk, Computer), folder baru, filter jenis berkas, konfirmasi sebelum menimpa.
- **Disks** (`desk disks`): daftar disk dan partisi (ukuran, sistem berkas, terpasang di mana, sisa ruang), Mount/Unmount flashdisk, Format partisi atau seluruh disk (satu partisi GPT baru) sebagai **ext4** atau **FAT32**. Format dijalankan `moorust disk format` sebagai root (administrator memasukkan kata sandinya) dan harus dikonfirmasi dengan mengetik nama disk; disk sistem MooRust (media ISO, partisi boot terpasang, data persisten) selalu ditolak. exFAT belum bisa dibuat.
- **Software** (`desk store`): pasang/hapus paket `moorust pkg`.
- **Settings**: About, zona waktu, latar belakang (per user), jaringan (DHCP/IP tetap, DNS, WiFi), user (tambah, hapus, ganti kata sandi), restart/mati. Perubahan sistem oleh non-root meminta kata sandi administrator.
- Keluar sesi: menu "Log out"; darurat Ctrl+Alt+Backspace.
- **Kunci layar**: Super+L, menu "Lock screen", atau otomatis (Settings → Screen: tidak pernah/5/10/30 menit). Hanya kata sandi pemilik sesi yang membukanya; akun tanpa kata sandi tidak bisa dikunci.
- **Screenshot**: PrintScreen (seluruh layar), Shift+PrintScreen (pilih area); tersimpan di `~/Pictures`.
- **Task manager** (`desk tasks`): CPU, memori, disk, daftar proses; End / Force quit (proses milik akun lain meminta kata sandi administrator).
- **Flashdisk**: otomatis dipasang di `/media/NAMA` (FAT, exFAT, NTFS, ext4; tanpa izin eksekusi), muncul di File explorer, dilepas lewat tanda eject.
- **Jaringan**: indikator di panel (WiFi dengan bar sinyal, LAN, kuning bila router tidak menjawab, offline). Klik membuka popup: status `wifi`, sinyal, alamat tiap interface, daftar jaringan hasil pindai (di latar belakang); klik jaringan tersimpan untuk pindah (`wifi prefer`), jaringan baru/"Other network..." membuka jendela Network (`desk network`: pindai, sambung, lupakan; WPA2/WPA3/PEAP), "Network settings" membuka Settings → Network.
- **Suara**: ikon speaker di panel (klik: popup dengan slider 0–100 yang bisa digeser dengan mouse atau jari, tombol Mute; roda mouse di atas ikon: ±5), tombol volume keyboard, Settings → Sound. Di konsol: `sound volume [N|+N|-N]`, `sound mute|unmute`, `sound play FILE.wav`. **Halaman web belum bersuara.** Di mesin Intel dipakai driver HDA biasa; audio lewat HDMI belum ada (butuh driver grafis `i915`).
- **Headphone/earbuds Bluetooth** (A2DP untuk mendengarkan, HFP untuk mikrofon): Settings → Bluetooth → Turn on, taruh earbuds dalam mode pairing, Search, pilih baris `audio` bertipe `bredr`, Pair. Di konsol: `bt on; bt scan; bt pair ALAMAT`. Selama tersambung, semua suara MooRust (pemutar musik, `sound play`, tombol volume) pindah ke earbuds; begitu terputus kembali ke speaker, juga di tengah lagu. Volume earbuds terpisah dari volume speaker. Codec SBC buatan sendiri, tanpa BlueZ/PulseAudio. **Chromium/Google Chrome** juga ikut: selama ada headset yang sudah dipasangkan, `bt daemon` memuat kartu loopback kernel (`snd-aloop`) dan suara browser disalurkan lewat situ ke earbuds, atau ke speaker bila earbuds tidak tersambung (browser yang sedang terbuka saat earbuds pertama kali dipasangkan perlu ditutup dan dibuka lagi). Tidak perlu bundle browser baru. Diuji di VM dengan `tests/btaudio.py`. Program pihak ketiga lain yang membuka `/dev/snd` langsung tetap ke speaker. **Mikrofon earbuds**: selama ada yang merekam (halaman web yang memakai mikrofon, atau `sound record BERKAS.wav [DETIK]`), earbuds pindah ke mode panggilan (HFP, CVSD 8 kHz mono, jadi suara yang didengar pun sementara berkualitas telepon) dan kembali ke A2DP sekitar 2 detik setelah rekaman selesai. Bila earbuds tidak punya HFP atau jalur suaranya gagal, rekaman memakai mikrofon kartu suara. Codec mSBC (16 kHz) belum ada. Belum dicoba dengan earbuds sungguhan. **Tombol sentuh earbuds** (AVRCP): volume langsung mengatur volume earbuds (bila earbuds mendukung "absolute volume", volume di panel dan volume earbuds jadi satu); play/pause, next, previous dan stop menjadi tombol media seperti di keyboard: ke jendela Media player (juga bila jendela lain sedang aktif), kecuali browser yang sedang aktif, yang menerimanya sendiri (bekerja tidaknya tergantung halaman web). Log: `/var/log/bluetooth.log`. Tanpa radio (VM), `bt audio-test BERKAS.sbc [DETIK [SESUDAH]]` menjalankan seluruh jalur ke berkas, dengan mikrofon pengganti bernada 1 kHz.
- **Layar** (Settings → Screen): resolusi, skala 200% (layar lebar), layout keyboard US/Dvorak/Colemak.
- **Keyboard layar** (untuk layar sentuh tanpa keyboard): ikon keyboard di panel (dan di pojok kanan bawah layar login/kunci). Digambar oleh compositor sendiri dan mengirim tombol seperti keyboard fisik, jadi berlaku di terminal, aplikasi desk, layar login dan kunci layar. Layout ikut Settings; Shift sekali pakai (ketuk dua kali = caps lock), halaman `?123` untuk simbol, Ctrl/Alt sekali pakai, Tab, Esc, panah, Backspace dan panah berulang bila ditahan. Muncul sendiri bila jari mengetuk kolom teks: di layar login, di Terminal/Editor/Network, dan aplikasi yang memakai `zwp_text_input_v3` (GTK, Chromium); jendela yang tertutup keyboard digeser ke atas sementara.
- **Layar jarak jauh** (VNC/RFB, `crates/moorust-desk/src/rfb.rs` dan `server/remote.rs`): melihat dan mengendalikan layar dari komputer lain dengan penampil VNC biasa (TigerVNC, RealVNC, Remmina, Screen Sharing macOS). **Mati secara bawaan.** Nyalakan di Settings → Remote atau `sudo desk remote on`; `off`, `status`, `password [new]` (kata sandi VNC acak 8 karakter, dibuat saat pertama kali dinyalakan, disimpan di `/etc/desk-remote.conf` mode 0600 dan ikut cadangan/instalasi), `disconnect`. Pengaturannya tersimpan antar-reboot. Hanya mendengarkan di **127.0.0.1:5900** (tidak ada aturan firewall; sshd meneruskan `-L` hanya ke loopback), jadi dari komputer lain: `ssh -L 5900:127.0.0.1:5900 root@HOST` lalu sambungkan penampil ke `localhost:5900`. Kata sandi VNC selalu diminta (protokol VNC hanya memakai 8 karakter pertama); salah kata sandi tiga kali menunda percobaan baru 10 detik, dua kali lipat tiap kegagalan (maksimum 15 menit). Satu penampil sekaligus. Gambar sama dengan layar fisik, **termasuk layar login dan kunci**: penampil harus mengetik kata sandi akun di sana, papan klip tidak dibagi selama layar login/kunci tampil. Selama ada penampil, bilah merah di atas layar fisik ("Remote viewer connected - click here to disconnect") dan klik padanya memutuskan penampil. Pengkodean Raw dan ZRLE dengan persegi panjang yang berubah saja; papan klip teks dua arah (Latin-1); ubah ukuran layar memutus penampil (sambung lagi). Ctrl+Alt+Backspace dari penampil diabaikan. Uji: `python3 tests/remote.py` (QEMU, penampil Python lewat `ssh -L`).

## Backup dan update
- Dari mesin pengembang ke sistem terpasang: `EDITION=gui KERNEL_FLAVOR=lts ./scripts/make-iso.sh && ./scripts/push-update.sh root@ALAMAT` (data tetap; versi lama kembali sendiri bila yang baru tidak tersambung jaringan).
- `moorust backup FILE.tar.gz` / `moorust restore FILE.tar.gz` (atau Settings → Backup): akun, pengaturan, kunci, `/root`, `/data/home`, profil browser. Berkasnya memuat hash kata sandi dan kunci; simpan baik-baik.
- **Peringatan kesehatan di desktop** (notifikasi): disk hampir penuh (svcd, tiap menit), memori habis (RAM + swap yang tersisa di bawah 5% selama 2 menit), suhu terlalu tinggi (sensor terpanas ≥ 90 °C selama 1 menit), disk sistem melaporkan error (hitungan error ext4 dan I/O error disk SCSI/SATA/USB sejak boot), WiFi mati lama (jaringan tersimpan di `/etc/wifi.conf` tetapi tidak ada koneksi sama sekali selama 10 menit). Semua ambang ada di satu tempat, `/etc/health.conf` (`disk-full=90`, `disk-critical=97`, `memory-free=5`, `memory-seconds=120`, `temperature=90`, `temperature-seconds=60`, `wifi-minutes=10`, `warnings=off` untuk mendiamkan semuanya; svcd membaca berkas ini saat mulai, desktop saat login). Bawaannya tenang: tiap peringatan keluar sekali ketika kondisinya sudah bertahan selama waktu tahannya, dan tidak diulang sampai kondisinya pulih jelas (ada selisih supaya nilai yang naik-turun di sekitar batas tidak berulang); peringatan yang muncul saat tidak ada yang login ditunda sampai login. Catatan di `/var/log/health.log`.
- **Cadangan otomatis** (Settings → Backup, atau `moorust autobackup`): jadwal harian/mingguan, isinya sama dengan `moorust backup` (akun, pengaturan di `/etc` termasuk sandi WiFi dan kunci SSH, `/root`, `/data/home`, profil browser; **bukan** program add-on yang besar). **Setiap cadangan dienkripsi di mesin ini sebelum keluar ke mana pun** (ChaCha20-Poly1305 per potongan 64 KiB, kunci dari frasa sandi lewat Argon2id, format `MOOBAK01`; tidak pernah ada berkas teks-biasa, dan potongan yang ditukar/dipotong/diubah ketahuan). Frasa sandi ada di `/etc/backup.key` (root saja; tidak ikut dicadangkan): **Make a key** membuat satu (20 huruf/angka, ±100 bit), `moorust autobackup key set` memakai frasa sendiri. **Kunci hilang = cadangan hilang, tidak ada jalan lain**; Settings menuliskannya terang-terangan, dan tanpa kunci tidak ada cadangan yang dibuat. Di mesin baru: `moorust restore BERKAS --passphrase-stdin`. Tujuan (`target=`) adalah **Target** yang bisa diganti: `usb` (flashdisk pertama) atau folder, atau `sftp://user@host[:port]/folder` ke server milik sendiri: memakai `sftp` kita, kunci SSH khusus (`moorust autobackup sftp-key` mencetak bagian publiknya untuk `authorized_keys` di server) dan `known_hosts` sendiri di `/etc/backup.d`, jadi **kunci host dipatok**: kunci yang belum dikenal atau berubah ditolak; `sftp-trust` (tombol Trust server) menampilkan sidik jarinya untuk dibandingkan dengan milik server dan baru dengan `--yes`/tekan lagi mematokkannya. WebDAV, S3 dan Google Drive belum ada: masing-masing cukup satu implementasi `Target` (`put`, `list`, `fetch`, `remove`); enkripsi, pemeriksaan, rotasi dan pemulihan dipakai bersama. Berkas `moorust-backup-TANGGAL-JAM-HOST.tar.gz.enc` (UTC) + `.sha256`; sesudah ditulis langsung didekripsi-baca ulang dan dicek, ke server juga diunduh balik dan dibandingkan; yang gagal dihapus dan yang lama tidak disentuh. Rotasi: hanya `keep` (bawaan 7) terbaru milik komputer ini. Jadwalnya timer biasa (`service timers`, nama `autobackup`), yang terlewat saat mati dijalankan sekali saat boot. Konfigurasi `/etc/backup.conf`, log `/var/log/backup.log`, hasil terakhir `/var/log/backup.last`. **Tidak pernah diam-diam ke disk yang sama** dengan datanya: ditolak (dicatat gagal, muncul notifikasi) kecuali `same-disk=yes`; kalau diterima, setiap baris log dan notifikasinya menyebutnya. Flashdisk yang tercabut tidak pernah menjadi folder di RAM. Pulihkan: `moorust autobackup restore [BERKAS]` (terbaru bila tanpa argumen; checksum dan seluruh arsip dibaca dulu; kunci salah atau berkas rusak tidak mengubah apa pun), `verify`, `list`, `status`. `moorust backup FILE` ikut terenkripsi begitu kunci ada.
- `KERNEL_FLAVOR=lts EDITION=gui ./scripts/make-bundle.sh` membuat `build/moorust-VERSI.bundle` bertanda tangan ed25519. Kunci privat dibuat sekali di `~/.config/moorust/update.key` (**cadangkan**). Image yang dibangun sesudah kunci itu ada hanya menerima bundel bertanda tangan: `moorust update BERKAS|URL [--reboot]`; `--unsigned` untuk melewatinya dengan sengaja.
- **Pembaruan dari Settings → Update** (atau `moorust update check|apply`): sumber pembaruan diatur di Settings (alamat web, atau `usb`; disimpan di `/etc/update.conf`, `moorust update source ...`). Sumbernya tiga berkas: `manifest`, `manifest.sig` dan bundel yang disebut manifest; `scripts/make-release.sh build/moorust-VERSI.bundle build/release` membuatnya (taruh foldernya di server web, atau di flashdisk sebagai folder `moorust-update`). **Skema tanda tangan:** satu kunci Ed25519. Kunci privat `~/.config/moorust/update.key` (dibuat oleh `make-bundle.sh`; cadangkan, hilang berarti image yang sudah terpasang tidak bisa lagi diperbarui dari sumber) tetap di mesin pembangun; setengah publiknya (32 byte) dimasukkan ke setiap image di `/usr/lib/moorust/update.pub` saat `build-initramfs.sh`. Kunci itu menandatangani (1) `SHA256SUMS` di dalam bundel (kernel, initrd, dan catatan `release`) dan (2) `manifest` (nama bundel, ukuran, SHA-256). Sistem memeriksa tanda tangan manifest, mengunduh bundel (progres tampil di Settings), mencocokkan ukuran dan SHA-256, memeriksa tanda tangan bundel, dan memastikan catatan `release` di bundel sama dengan yang dijanjikan manifest. **Versi lebih lama ditolak** walau bertanda tangan benar (dan build yang sama ditolak kecuali `--reinstall` pada `moorust update FILE`): yang dibandingkan adalah `serial` (waktu build UTC, `YYYYMMDDhhmmss`) di `/usr/lib/moorust/release`, bukan nomor versi. Tanpa kunci di image, sumber pembaruan tidak dipercaya sama sekali. Sesudah ditulis ke slot lain, tombol "Restart now" mencoba versi baru sekali; uji coba boot dan `moorust confirm` (kembali sendiri bila jaringan/SSH tidak muncul) tidak berubah. Pembaruan bertanda tangan lewat berkas/SSH (`push-update.sh`) memakai pemeriksaan versi yang sama.


## Browser (Servo)
Menu "Web browser" (atau `desk browser [URL]`). Dipasang terpisah: `sudo desk browser install URL|BERKAS` (bundel dari `scripts/build-browser.sh`). Tampilan dan pintasan mengikuti Chrome, warna Mint-Y-Darker.

- **Tab**: Ctrl+T (halaman tab baru: kotak cari dan situs yang paling sering dibuka), Ctrl+W, Ctrl+Tab / Ctrl+Shift+Tab, Ctrl+1..8, Ctrl+9 (tab terakhir), Ctrl+Shift+T (buka lagi tab yang ditutup). Klik tengah menutup tab; klik kanan tab: muat ulang, duplikat, tutup tab lain. Ikon situs dan putaran saat memuat.
- **Address bar** (Ctrl+L, F6, Alt+D): alamat atau kata yang dicari (DuckDuckGo, Google, Bing, Startpage; pilih di Settings), saran dari bookmark dan riwayat (panah atas/bawah), gembok untuk https dan "Not secure" untuk http, Alt+Enter membuka di tab baru.
- **Navigasi**: Back/Forward (Alt+kiri/kanan), Reload (F5, Ctrl+R) yang menjadi Stop saat memuat (Esc), Home (Alt+Home; halaman awal di Settings).
- **Bookmark**: bintang di address bar atau Ctrl+D; bilah bookmark di bawahnya (Ctrl+Shift+B), Ctrl+Shift+O untuk daftar.
- **Halaman sendiri**: `about:newtab`, `about:history` (Ctrl+H), `about:downloads` (Ctrl+J), `about:bookmarks`, `about:settings` (mesin pencari, halaman awal, bilah bookmark, hapus riwayat).
- **Cari di halaman** (Ctrl+F, Enter/F3 berikutnya, Shift+Enter sebelumnya), **zoom** (Ctrl+plus/minus/0, Ctrl+gulir; persentase tampil di address bar), **layar penuh** F11, menu ⋮ di kanan.
- **Klik kanan halaman**: buka tautan di tab baru, salin/simpan tautan, buka/simpan/salin gambar, potong/salin/tempel di kolom isian, back/forward/reload, simpan, bookmark. Ctrl+klik atau klik tengah membuka tautan di tab belakang. Tooltip alamat tautan di kiri bawah.
- **Unduhan** ke `~/Downloads` (sesi root: `/data/downloads`): otomatis untuk tautan arsip/installer/dokumen (dikenali dari ekstensi), Ctrl+S untuk alamat yang sedang dibuka; bilah unduhan di bawah seperti Chrome ("Show all", klik untuk membuka).
- Dropdown `<select>` dan dialog `alert`/`confirm` halaman ditampilkan oleh browser.
- Cookie, bookmark, riwayat, dan pengaturan per user di `/data/browser-profile/NAMA`.

## Chromium dan Google Chrome (tambahan opsional)
**Chromium** dari paket Debian. Bundel dibuat di komputer pembangun dengan `scripts/build-chromium.sh` (Docker) → `build/moorust-chromium.tar.gz` (±240 MB, terpasang ±580 MB). Pasang lewat **Software** (menu): taruh berkasnya di `~/Downloads` atau USB, ketik password, klik Install pada baris Chromium. Bisa juga dari alamat: `chromium_url=http://...` di `/etc/moorust/addons.conf`. Dari terminal:

```bash
sudo desk addon install chromium moorust-chromium.tar.gz   # atau: sudo tar -xzf moorust-chromium.tar.gz -C /data
```

**Google Chrome** adalah perangkat lunak Google dengan syarat Google (google.com/chrome/terms) dan **tidak disertakan** di ISO, bundel, maupun repo. Klik Install di Software (dua kali: yang pertama menampilkan syarat) atau `sudo desk addon install chrome`: `.deb` stable diunduh di mesin itu dari `dl.google.com`, tanda tangan OpenPGP daftar paket Google diperiksa (`sqv`, kunci di `scripts/keys/google-linux.asc`) beserta SHA-256-nya, lalu dibongkar ke `/data/google-chrome`. Perlu Chromium terpasang (memakai pustakanya) dan jam yang benar. Google menambah subkunci penandatangan kira-kira tiap tahun; sesudah itu berkas kuncinya perlu diperbarui.

- Menu "Chromium" / "Google Chrome" muncul sesudah terpasang; atau `desk chromium [URL]`, `desk chrome [URL]`.
- Memperbarui: tombol Reinstall di Software (Chrome mengambil versi terbaru; Chromium dari bundel baru). Tidak ada pembaruan otomatis. Menghapus: Remove, atau `sudo desk addon remove chromium|chrome`. Profil dan unduhan tidak ikut terhapus.
- Berjalan sebagai user yang login (sesi root: `nobody`), **sandbox tetap aktif** (user namespace + seccomp). Bundel dipindahkan menjadi `/` di mount namespace sendiri, bukan sekadar chroot, karena kernel menolak user namespace di dalam chroot.
- Gambar dengan CPU lewat `wl_shm` (`--disable-gpu`; driver Mesa tidak disertakan).
- Profil di `/data/chromium-profile/NAMA` dan `/data/chrome-profile/NAMA` (ikut `moorust backup`), unduhan di `~/Downloads` (sesi root: `/data/downloads`). Di dalamnya hanya folder Downloads milik user yang terlihat, jadi berkas yang akan diunggah harus ditaruh di situ.
- RAM: sediakan setidaknya 2 GB bebas. Tanpa disk permanen, `/data` ada di RAM.
- **Mencetak**: browser (dan OnlyOffice) memakai libcups, dan menemukan server CUPS buatan MooRust di soket `/run/cups/cups.sock` di dalam filesystem-nya (`CUPS_SERVER`; dijalankan oleh `desk` selama programnya hidup, sebagai user yang sama, kode di `crates/moorust-desk/src/print/cups.rs`). Setiap printer yang disimpan dengan `print add` (atau Printers di Settings) muncul sebagai antrean dengan nama yang sama; dokumen PDF dari dialog cetak diteruskan lewat jalur cetak MooRust sendiri (PDF apa adanya, atau digambar ulang bagi printer yang tidak membaca PDF). Antrean tambahan **Save-as-PDF** menyimpan dokumen ke Downloads (cadangan bila tidak ada printer). Hanya operasi IPP yang dipakai libcups yang ada; tanpa login, tanpa PPD, tanpa mengelola antrean. Printer yang hanya ditemukan di jaringan tapi belum disimpan tidak ditawarkan. Diuji dengan printer palsu (`tests/ipp_printer.py`), `lp` dan libcups asli; printer fisik belum dicoba.

### Program lain di Software

Software juga menawarkan, hanya kalau diminta, langsung dari penerbitnya dan diperiksa
tanda tangan atau checksum-nya:

- **Python, Git, Node.js**, **Claude Code**, **Antigravity CLI (agy)**: lewat `moorust dev`,
  disimpan di `/data/dev`.
- **ArtCraft Launcher**, **VS Code**, **Remmina**, **VLC**, **OnlyOffice**: dipasang ke Debian
  tersendiri di `/data/apps` (overlay di atas bundel Chromium, jadi Chromium harus ada dulu).

VLC dan OnlyOffice hanya bisa tampil lewat X11, jadi berjalan di Xwayland (satu jendela). Window manager di dalamnya (openbox) tidak menggambar bingkai dan memenuhkan jendela program ke seluruh layar Xwayland, jadi tidak ada bingkai hitam atau bilah judul kedua; judul jendela diambil dari nama program (`MOORUST_TITLE`), bukan "Xwayland on :10". Program
yang dipasang oleh ArtCraft Launcher muncul di grup Office pada menu mulai.

Dari baris perintah: `sudo desk addon install|remove NAMA`. Tombol **Check for updates** (atau
`sudo desk addon check`) menanyakan versi terbaru ke tiap penerbit; baris yang tertinggal
mendapat tombol **Update**. Bundel Chromium berasal dari berkas, jadi diperbarui dengan
memasang bundel yang baru. Tidak ada login atau kredensial yang disalin: masuk sendiri.

## Dua edisi ISO
| Edisi | Perintah | Hasil (`build/`) |
|---|---|---|
| MooRust CLI (teks saja) | `KERNEL_FLAVOR=lts ./scripts/make-iso.sh` | `moorust-cli-VERSI.iso` |
| MooRust (dengan desktop `desk`) | `EDITION=gui KERNEL_FLAVOR=lts ./scripts/make-iso.sh` | `moorust-VERSI.iso` |

Tanpa `KERNEL_FLAVOR=lts` hasilnya ISO untuk VM (`-vm.iso`).
