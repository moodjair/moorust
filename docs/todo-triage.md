# MooRust TODO triage (2026-12-12)

Source: `TODO-server-copy.md` (copy of the server's `TODO.md`), every open `- [ ]` line (52).
Server-only items are listed last and not judged. Line numbers refer to that copy.
Verdicts: DONE (in code, not ticked), STALE (superseded or only a status note), OWNER/HW (needs the owner or real hardware), REAL (work), DONE-NOW (done in this branch).

## What remains for the owner

1. NUC: power it up and read `moorust status; wifi status; cat /var/log/update.log` (l.14), then `push-update.sh` with the current main; the NUC is offline since 04:55 on 12-12 and holds an old build.
2. Physical checks (l.16, 25, 27, 32, 122): monitor off/on shows the desktop (i915), earbuds Connect + music, Chrome install from Software, touch screen and on-screen keyboard, printer, Bluetooth, WiFi with a real network, `moorust usb-data` on a real stick (l.41), ISO on a physical machine (l.44), write the newest ISO to the SanDisk (l.38, 104).
3. Create the update signing key (`scripts/make-release.sh`, pin in `/usr/lib/moorust/update.pub`) (l.19).
4. Decide the merge order: `claude/server` (ops, remote screen, web admin v1, polish) into `main` after one full desktop test run plus `tests/web.py` and `tests/remote.py` in QEMU (l.19-23). Branches still waiting for `main` are many (`git branch`); delete the merged ones and their `target/` directories (l.34).
5. `sudo rm -rf ~/moorust-browser-wt` (root-owned Docker leftover) (l.21).
6. Output from the NUC for: WPA2-Enterprise "connected but no connection" (l.83), arrow-up history (l.84: `cat -v`, press up), `top` memory 314M (l.85: `cat /proc/meminfo`).
7. Decisions: make Chrome/ArtCraft an official bundle and tidy Chrome fonts (l.35); sound in the Servo browser (l.37, probably moot, see there); WPA3-Enterprise and the GUI redesign items stay proposals (below).
8. Other agent (`claude/coreutils`): `mc` cannot copy directories over SSH panels yet (l.76), which lives in `crates/moorust-sh/src/mc.rs`; shell gaps vs GNU (l.18).

## Done in this branch

| Item | Commit |
|---|---|
| l.92 `pkg install`: `procs` and `tokei` were the only missing programs; `.zip` archives supported; tests for the pinned index, zip extraction, checksum refusal | pkg: add procs and tokei |
| l.39, 40 `moorust toolchain install go\|rust` (+ `toolchain list`), disk and RAM checks before downloading | toolchain |
| l.43 one NTP client: new crate `crates/moorust-ntp`, used by `svc ntp` and `netctl ntpdate`; `ntpdate` without arguments uses `/etc/ntp.conf` | NTP merge |
| l.106 `/etc/TZ` and `/etc/ntp.conf` after reboot: already true by design (`/etc` is an overlay on the persistent disk); a reboot test was added to `tests/qemu.py storage` | storage test |

## Triage, MooRust items

| Line | Item | Verdict | Evidence / what is needed |
|---|---|---|---|
| 14 | NUC missing after update, check screen | OWNER/HW | NUC offline; needs a person at the screen. |
| 16 | printer, Bluetooth, new GUI on real touch screen | OWNER/HW | Needs real devices; QEMU tests exist (`tests/btaudio.py`, `tests/ipp_printer.py`). |
| 18 | coreutils/shell gaps vs GNU | STALE here | Owned by the agent on `claude/coreutils` (crates/moorust-sh). |
| 19 | ops merged; signing key | OWNER | `scripts/make-release.sh` exists; the key must be made by the owner. |
| 20 | remote screen + web admin on claude/server, not main | OWNER | Merge decision and full desktop/QEMU test run. |
| 21 | MooRust Web v1; `~/moorust-browser-wt` root-owned | OWNER | Needs `sudo rm -rf`. Web v1 itself is in the tree (`crates/moorust-web`, `tests/web.py`). |
| 22 | "Kerjakan semua": polish, ops, remote agents | STALE | Status note; the agents' work is merged into `claude/server` (git log). Touch/on-screen keyboard still HW. |
| 23 | NUC update not installed, NUC offline | OWNER/HW | Same as l.14. Content (BT mic, AVRCP, i915, cursor) is in main (`README.md` Bluetooth section). |
| 24 | queue: remote screen, AVRCP, auto-update of downloaded apps | DONE | remote: `crates/moorust-desk/src/rfb.rs`, README "Layar jarak jauh"; AVRCP: `crates/moorust-bt/src/avrcp.rs`; app update: `desk addon check` in `addons.rs`. |
| 25 | physical check: monitor, earbuds | OWNER/HW | Cannot be tested without the NUC. |
| 26 | permission note to update/reboot NUC | STALE | Standing instruction, not a task. Not used (never touched the NUC). |
| 27 | WiFi on reboot, connected marker, update NUC | DONE (code) | commits 1b732a0, c26ab60; NUC part is OWNER/HW. |
| 28 | extra Chromium packages | DONE | `crates/moorust-desk/src/chromium.rs`, `scripts/build-chromium.sh`, `tests/chromium.py`. |
| 30 | Chromium sound to earbuds, then mic (HFP) | DONE (code) | README Bluetooth paragraph; `crates/moorust-bt/src/hfp.rs`; `tests/btaudio.py`. Real earbuds: HW. |
| 31 | Software entries list | DONE | `crates/moorust-desk/src/addons.rs`: Chrome, ArtCraft family, agy, Claude Code, Python/Git/Node; VS Code, Remmina, VLC, OnlyOffice: not seen in `addons.rs` (check `desk addon list`, may be an owner priority call). |
| 32 | NUC updated, waiting for user | OWNER/HW | Status note. |
| 34 | disk full from agent `target/` directories | STALE | One-off cleanup, already done; only a habit (remove `target/`). |
| 35 | Chrome/ArtCraft official bundle, Chrome fonts | OWNER | Product decision, and fonts need a look on the screen. |
| 36 | `i915` driver | DONE | `scripts/fetch-kernel.sh` loads `i915` and firmware. Result on NUC: HW. |
| 37 | browser sound (GStreamer/Servo); WiFi GUI with real network; national keyboard layouts | STALE / HW | Browser is now Chromium with sound via loopback (l.30), so Servo GStreamer is moot. WiFi on a real network: HW. Dvorak/Colemak exist (d2c643f) and a compose table (`compose_table.rs`); other national layouts are REAL but need the owner to name them. |
| 38 | write ISO to SanDisk, test on NUC, WPA3-SAE/PEAP | OWNER/HW; WPA3-SAE DONE | SAE done (57a907b, tests/wifi.py `sae`). PEAP: `crates/moorust-wifi/src/eap.rs` handles it (enterprise test in `tests/wifi.py`). |
| 39 | `toolchain install go` | DONE-NOW | See above. Note Alpine's `go` pulls gcc, binutils, musl-dev (18 packages, ~400 MB unpacked), so "no gcc" in the item is not true. Real-VM compile of a hello program not run (see Unverified). |
| 40 | `toolchain install rust` | DONE-NOW | As above; refused below 2 GB RAM / 2 GB disk. Real compile unverified. |
| 41 | `moorust usb-data` on a physical stick | OWNER/HW | QEMU test `usb` exists. |
| 43 | merge the two NTP clients | DONE-NOW | `crates/moorust-ntp`. |
| 44 | ISO on a physical machine | OWNER/HW | |
| 76 | mc SSH: copy directories, two remote panels, progress | REAL, not mine | `crates/moorust-sh/src/mc.rs` (README says directories cannot be copied yet); left to the coreutils agent. |
| 79 | E2E: box persistence after reboot, update/rollback, svc autostart, firewall+nginx in box, compile Rust musl + scp | PARTLY DONE | `tests/qemu.py`: storage (reboot), update/rollback (`moorust update - --reboot`), router/firewall reboot, `box`, `server`. nginx-in-box and "compile on server then scp + svc" are manual scenarios; could be one more QEMU test (small REAL, left). |
| 83 | WPA2-Enterprise "connected, no connection" | OWNER/HW | Needs `wifi status`, `ifconfig wlan0`, `dmesg`, `/var/log/wifi.log` from the NUC. Enterprise passes against hostapd in QEMU. |
| 84 | arrow-up history on the NUC | OWNER/HW | `cat -v` on the NUC. |
| 85 | `top` memory 314M on 12G | OWNER/HW | `cat /proc/meminfo` on the NUC; measure in QEMU with `-m 12G` is cheap but low value without NUC data. |
| 86 | OS on one disk, data on another | DONE | `moorust install DISK --data DISK2`, `--keep-data` (`install.rs`, README); installer test on a second disk (e69635d). |
| 87 | new users + home per /etc/passwd | DONE | `adduser/deluser`, `crates/moorust-users`, README "Multi-user"; test in `tests/qemu.py` (`adduser tono`). |
| 88 | image viewer in mc; Rust CLIs to port | DONE | `fbview` (README "Gambar di konsol"); rg fd eza bat dust zoxide are in `pkg`. helix/zellij: see l.95. |
| 89 | GUI edition: Rust compositor over DRM/KMS | DONE / superseded | `crates/moorust-desk` is it (framebuffer/DRM, own compositor). vibeOS only as inspiration. |
| 92 | `pkg install rg fd dust procs tokei hyperfine zoxide just gping` | DONE-NOW | Only procs and tokei were missing. |
| 93 | built-in tar, gzip, diff, patch, cksum, curl | DONE | README "Program tambahan"; also zip/xz/bzip2/zstd. |
| 94 | study Hakoniwa, sudo-rs, trippy, gitoxide | STALE / idea | Research, not work. `sudo` and `su` exist already (`crates/moorust-su`). |
| 95 | not chosen: helix, nushell, ... | STALE | A decision list, nothing to do. |
| 96 | GUI: smithay vs own framebuffer compositor, needs design | DONE / superseded | Own compositor chosen and built (`moorust-desk`). |
| 97 | nmtui-style wifi TUI not committed | DONE | `crates/moorust-wifi/src/tui.rs` committed; l.108 area records it tested in QEMU. |
| 103 | `wget` HTTP only | DONE | `crates/moorust-net/src/tools.rs` uses `moorust_fetch` (HTTPS, redirects, `--no-check-certificate`); ticked 12-09 elsewhere in the file. |
| 104 | build/test nmtui TUI, rebuild ISO, rewrite USB | OWNER/HW | TUI done; USB writing needs the stick. |
| 106 | `/etc/TZ` and `/etc/ntp.conf` across reboot | DONE (+test) | `crates/moorust-init/src/storage.rs` `KEPT = [etc, root]` overlays; test in `tests/qemu.py storage`. |
| 109 | WPA3 hash-to-element, WPA3-Enterprise | PROPOSAL (not coded) | See proposals. |
| 114 | `su`/sudo, non-root changes own password | DONE | `crates/moorust-su`; README: `mypasswd`, `su`, `sudo`. |
| 115 | GUI edition concept (Cinnamon-like) | DONE | `moorust-desk`: panel, menu, files, settings, calculator, browser, editor, terminal (README "Desktop"). |
| 120 | GUI: browser speed, tabs, window resize, test on NUC | PARTLY DONE | Tabs/resize exist (window defects fixed by the polish branch); speed and NUC test are HW/owner. |
| 122 | waiting for user test on NUC | OWNER/HW | |

## Server items (not judged)

l.42 server RAM (shared 33 GiB), l.45 GitHub token, l.46 VRAM/RAM monitoring.

## Proposals (not code)

- **WPA3 hash-to-element (l.109).** `crates/moorust-wifi/src/sae.rs` uses hunt-and-peck. H2E needs the P-256 SSWU map from IEEE 802.11-2020 12.4.4.2.3 (two field elements from HKDF of SSID/password, mapped and added), the RSNXE element with the H2E bit in association, and handling status 126/127. The QEMU wifi test already runs Alpine's hostapd with `sae_pwe=0`, so a `sae_pwe=1` (H2E only) profile would test it. About one day of work with the vector tests from the standard; skipped here because it was not testable without a long kernel+hostapd cycle and has no owner-visible urgency (mixed-mode APs work today).
- **WPA3-Enterprise.** Needs 192-bit suite B (GCMP-256, SHA-384 PRF) or the WPA2-style AKM 24 variant; large and touches the whole key hierarchy; only with a real RADIUS network to test. Keep out until needed.
- **GUI redesign items (l.89, 96, 115).** Already realised by `moorust-desk`; any redesign should start from a written design, not code.
- **procs and other zip-packaged tools.** `pkg` now reads `.zip`; new tools only need a checksum line in `pkg_index.rs`.

## Verification and what is unverified

- `cargo test --workspace` (without moorust-desk and moorust-web, not touched) passed; `tests/qemu.py storage server` passed with 0 failures (includes the new TZ/ntp.conf reboot check and `ntp sync` through the merged client).
- Unverified: `moorust toolchain install go|rust` was run on the host against Alpine's real index (18 packages resolved, 394 MB unpacked, Go's `go` binary present) but not mounted or used to compile hello inside a MooRust VM; `pkg install procs` against GitHub was not run on a VM (checksums were computed from real downloads; the install path is covered by a local-HTTP unit test).
