/// Pinned by hand: each line was downloaded once over HTTPS and its SHA-256 recorded.
/// name version sha256 file-in-archive url description
const INDEX: &str = "\
rg 16.0.0 54268ab4643c00a290a29b0086066d64b3f56236dd805ec64629a86f9bd29fd0 rg https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-x86_64-unknown-linux-musl.tar.gz pencari teks super cepat (pengganti grep)\n\
fd 10.5.2 7e2d07fa2b8807642aaec67b7e2972a9fbe4db26fcb340a7372392db42b26694 fd https://github.com/sharkdp/fd/releases/download/v10.5.2/fd-v10.5.2-x86_64-unknown-linux-musl.tar.gz pengganti find, sederhana dan cepat\n\
dust 1.2.8 4480bb9a3936f23cd9a1d5681618821f7f431ae47af0794be99f2baa5a88a60f dust https://github.com/bootandy/dust/releases/download/v1.2.8/dust-v1.2.8-x86_64-unknown-linux-musl.tar.gz pemakaian disk secara visual (pengganti du)\n\
hyperfine 2.0.0 38e59087bd65520930a13cf513d8a493b7043741e8ad62349a8a9929eb61bc5c hyperfine https://github.com/sharkdp/hyperfine/releases/download/v2.0.0/hyperfine-v2.0.0-x86_64-unknown-linux-musl.tar.gz ukur dan bandingkan kecepatan perintah\n\
zoxide 0.11.0 566b8401ac2bf1bb8e3c7f823fc7061624b86ad330862ba99bcebd478dce19b0 zoxide https://github.com/ajeetdsouza/zoxide/releases/download/v0.11.0/zoxide-0.11.0-x86_64-unknown-linux-musl.tar.gz cd pintar yang mengingat folder favorit\n\
just 1.59.0 409044617b6f06517c1035e55ca38c8c856ff8b650e41bc2aa1ef82d5903a23e just https://github.com/casey/just/releases/download/1.59.0/just-1.59.0-x86_64-unknown-linux-musl.tar.gz penjalan perintah proyek (pengganti make)\n\
gping 1.21.0 cea59e22f6faf941f054cf0925433a2e3e4e6c42dc5c778b0265279a5056aeec gping https://github.com/orf/gping/releases/download/gping-v1.21.0/gping-Linux-musl-x86_64.tar.gz ping dengan grafik latensi\n\
bat 0.27.0 350b244087c555d316f82c3c2ee45e3273b4dac2530890be892452eb8aa3d22c bat https://github.com/sharkdp/bat/releases/download/v0.27.0/bat-v0.27.0-x86_64-unknown-linux-musl.tar.gz cat dengan warna sintaks\n\
eza 0.23.5 e06eebab74b73d6b7d51a796a353824b001bea82df077706382e100815d28904 eza https://github.com/eza-community/eza/releases/download/v0.23.5/eza_x86_64-unknown-linux-musl.tar.gz ls modern dengan tampilan pohon\n\
procs 0.14.12 81964faf9d5cd0e9f399d5d0954fb6fe4d4d9f7d3cbec4507633df5a45b11713 procs https://github.com/dalance/procs/releases/download/v0.14.12/procs-v0.14.12-x86_64-linux.zip ps modern dengan warna dan pencarian\n\
tokei 12.1.2 331e77046935d655dce8d97ebb943fcc7e9684586dadf3d197f3df5e760cd31b tokei https://github.com/XAMPPRocky/tokei/releases/download/v12.1.2/tokei-x86_64-unknown-linux-musl.tar.gz hitung baris kode per bahasa\n\
";
