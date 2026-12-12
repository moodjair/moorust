# Rancangan: MooRust Web (panel admin lewat browser)

Tanggal: 2026-12-12. Status: RANCANGAN, belum dikerjakan. Menunggu keputusan pemilik.

## Tujuan
Mengurus MooRust dari browser (termasuk HP), seperti LuCI di OpenWrt: status, jaringan,
update, cadangan, software, layanan, log. Tanpa menambah pustaka luar yang berat.

## Prinsip
1. Hanya pintu lain ke fungsi yang sudah ada (CLI dan Settings). Web tidak punya logika
   sistem sendiri: ia memanggil `moorust`, `netctl`, `svc`, `desk addon`, dst.
2. Mati secara bawaan. Dinyalakan dari Settings atau `moorust-web on`.
3. Aman secara bawaan: hanya 127.0.0.1 (dijangkau lewat `ssh -L`). Akses LAN adalah
   pilihan eksplisit kedua, dengan TLS.
4. Tanpa JavaScript dari luar, tanpa framework. HTML dari server + sedikit JS sendiri
   (satu berkas, <30 KB) untuk polling status.

## Bentuk
- Crate baru `moorust-web` (satu biner statis, applet `moorust-web` di multi-call).
- Server HTTP/1.1 minimal buatan sendiri di atas `std::net` (parser `httparse`-style
  dengan batas ketat: baris 8 KB, header 32, badan 1 MB, 16 koneksi, timeout 10 s).
  TLS: `rustls` (+ `rustls-rustcrypto`) sudah dipakai `moorust-fetch`; sertifikat
  self-signed dibuat saat pertama dinyalakan, tersimpan di /etc/web (root-only),
  sidik jarinya ditampilkan di Settings agar bisa dicocokkan.
- Berjalan sebagai proses `svcd` biasa; berjalan sebagai root TETAPI dipisah:
  proses depan (tanpa hak, `nobody`) mem-parse HTTP dan sesi, lalu meminta aksi ke
  proses kecil berhak lewat soket Unix dengan daftar aksi tetap (bukan perintah bebas).
  Jadi bug parser HTTP tidak langsung menjadi root.

## Login dan sesi
- Akun MooRust yang ada (argon2 di `moorust-users`); hanya akun admin.
- Batas percobaan gagal (per IP dan global), jeda bertambah.
- Cookie sesi acak 256 bit: HttpOnly, SameSite=Strict, Secure bila TLS; masa aktif
  30 menit tanpa aktivitas; keluar eksplisit.
- Token CSRF di setiap formulir POST. Header: CSP `default-src 'self'`,
  `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`.
- Aksi berisiko (hapus, reboot, update, ganti sandi) minta sandi lagi.
- Catat setiap login dan aksi ke /var/log/web.log.

## Halaman (versi 1)
| Halaman | Sumber data / aksi |
|---|---|
| Status | /proc, `moorust status`, metrik `svc metrics`, suhu dari /sys |
| Jaringan | /run/wifi.status, /etc/wifi.conf (daftar, tambah, hapus jaringan), `netctl` |
| Layanan | `service list/start/stop/restart/logs` |
| Software | `desk addon list/install/remove/check` (jalankan di latar, progres di halaman) |
| Update | `moorust update` / slot A-B (setelah fitur Update dari Settings ada) |
| Cadangan | fitur cadangan otomatis (setelah ada) |
| Log | /var/log/*, tampilan ekor + unduh |
| Daya | reboot, matikan (minta sandi lagi) |

Versi 2 (opsional, terpisah): pengguna dan sandi, firewall, terminal di browser
(WebSocket + PTY; bawaan mati, hanya admin, log penuh).

## API internal (untuk halaman dan skrip)
`/api/v1/...` JSON, memakai sesi yang sama. Tidak ada token abadi di versi 1.

## Pengujian
- Unit: parser HTTP dengan masukan hostile (terlalu besar, header ganda, smuggling,
  chunked salah), sesi, CSRF, batas laju.
- QEMU: nyalakan, login lewat klien kecil Python, cek tiap halaman, cek aksi ditolak
  tanpa sesi/CSRF, cek hanya 127.0.0.1 yang mendengarkan.
- Fuzz singkat pada parser (cargo-fuzz atau pembangkit acak di unit test).

## Risiko terbuka
1. Peringatan sertifikat self-signed di HP (diterima sekali; atau pakai terowongan SSH
   + http di loopback tanpa peringatan).
2. Daftar aksi proses berhak harus dijaga sempit; tiap aksi baru ditinjau.
3. Akses dari luar kantor butuh jalur terpisah (VPN/terowongan); di luar cakupan versi 1.

## Urutan kerja
1. Server HTTP + TLS + sesi + login + CSRF + halaman Status (dengan tes hostile).
2. Pemisahan proses depan/berhak + Layanan + Log + Daya.
3. Jaringan + Software.
4. Update + Cadangan (menunggu fitur ops).
5. (Opsional) pengguna, firewall, terminal.

## Keputusan yang dibutuhkan
- Mulai versi 1 sekarang? (rekomendasi: ya, tanpa terminal)
- Akses: hanya loopback + terowongan SSH, atau juga LAN dengan TLS?
