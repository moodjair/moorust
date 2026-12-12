//! Encrypted backups. Nothing leaves the machine unencrypted: the archive is encrypted as
//! it is written (no plaintext file exists), with a key derived from a passphrase.
//!
//! Format `MOOBAK01`: header (magic, 16 byte Argon2id salt, 4 byte nonce prefix), then
//! chunks `final(1) len(4, big endian) ciphertext`, each of up to 64 KiB of data sealed with
//! ChaCha20-Poly1305. The nonce is the prefix and the chunk number; the header and the
//! `final` flag are authenticated, so reordering, cutting the end off or editing anything is
//! found when reading. Losing the passphrase means losing the backup: there is no recovery.

use std::io::{self, Read, Write};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

pub const MAGIC: &[u8; 8] = b"MOOBAK01";
const CHUNK: usize = 64 << 10;
const HEADER: usize = 8 + 16 + 4;

pub fn random(buf: &mut [u8]) -> io::Result<()> {
    // SAFETY: the buffer is valid for its length.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n == buf.len() as isize {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 19 MiB and two passes (Argon2id's recommended minimum), once per backup.
fn derive(passphrase: &str, salt: &[u8]) -> io::Result<Key> {
    let params = Params::new(19 * 1024, 2, 1, Some(32)).map_err(|e| io::Error::other(e.to_string()))?;
    let mut key = Key::default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(key)
}

fn nonce(prefix: &[u8], n: u64) -> Nonce {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(prefix);
    out[4..].copy_from_slice(&n.to_be_bytes());
    Nonce::from(out)
}

pub struct Encrypt<W: Write> {
    out: W,
    cipher: ChaCha20Poly1305,
    header: [u8; HEADER],
    buf: Vec<u8>,
    n: u64,
}

impl<W: Write> Encrypt<W> {
    pub fn new(mut out: W, passphrase: &str) -> io::Result<Encrypt<W>> {
        let mut header = [0u8; HEADER];
        header[..8].copy_from_slice(MAGIC);
        random(&mut header[8..])?;
        let key = derive(passphrase, &header[8..24])?;
        out.write_all(&header)?;
        Ok(Encrypt { out, cipher: ChaCha20Poly1305::new(&key), header, buf: Vec::with_capacity(CHUNK), n: 0 })
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        let mut aad = self.header.to_vec();
        aad.push(last as u8);
        let sealed = self
            .cipher
            .encrypt(&nonce(&self.header[24..28], self.n), Payload { msg: &self.buf, aad: &aad })
            .map_err(|_| io::Error::other("encryption failed"))?;
        self.out.write_all(&[last as u8])?;
        self.out.write_all(&(sealed.len() as u32).to_be_bytes())?;
        self.out.write_all(&sealed)?;
        self.buf.clear();
        self.n += 1;
        Ok(())
    }

    /// The last chunk (possibly empty) tells a reader that nothing was cut off.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal(true)?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Encrypt<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = CHUNK - self.buf.len();
        let take = data.len().min(room);
        self.buf.extend_from_slice(&data[..take]);
        if self.buf.len() == CHUNK {
            self.seal(false)?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Decrypt<R: Read> {
    from: R,
    cipher: ChaCha20Poly1305,
    header: [u8; HEADER],
    plain: Vec<u8>,
    at: usize,
    n: u64,
    done: bool,
}

pub fn wrong() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "wrong passphrase, or the backup is damaged")
}

impl<R: Read> Decrypt<R> {
    pub fn new(mut from: R, passphrase: &str) -> io::Result<Decrypt<R>> {
        let mut header = [0u8; HEADER];
        from.read_exact(&mut header)?;
        if &header[..8] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "this is not an encrypted MooRust backup"));
        }
        let key = derive(passphrase, &header[8..24])?;
        Ok(Decrypt { from, cipher: ChaCha20Poly1305::new(&key), header, plain: Vec::new(), at: 0, n: 0, done: false })
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let mut head = [0u8; 5];
        self.from.read_exact(&mut head).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::new(e.kind(), "the backup ends too early") } else { e })?;
        let (last, len) = (head[0], u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize);
        if last > 1 || !(16..=CHUNK + 16).contains(&len) {
            return Err(wrong());
        }
        let mut sealed = vec![0u8; len];
        self.from.read_exact(&mut sealed).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::new(e.kind(), "the backup ends too early") } else { e })?;
        let mut aad = self.header.to_vec();
        aad.push(last);
        self.plain = self.cipher.decrypt(&nonce(&self.header[24..28], self.n), Payload { msg: &sealed, aad: &aad }).map_err(|_| wrong())?;
        self.at = 0;
        self.n += 1;
        self.done = last == 1;
        Ok(())
    }
}

impl<R: Read> Read for Decrypt<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            if self.done {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let n = out.len().min(self.plain.len() - self.at);
        out[..n].copy_from_slice(&self.plain[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// A new random passphrase to write down: 20 letters and digits in groups of four
/// (about 100 bits), without look-alike characters.
pub fn generate() -> io::Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut raw = [0u8; 20];
    random(&mut raw)?;
    let letters: Vec<char> = raw.iter().map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char).collect();
    Ok(letters.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(data: &[u8], pass: &str) -> Vec<u8> {
        let mut e = Encrypt::new(Vec::new(), pass).unwrap();
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn open(data: &[u8], pass: &str) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Decrypt::new(data, pass)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn round_trip_across_chunks() {
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 7] {
            let data: Vec<u8> = (0..size).map(|i| (i * 7) as u8).collect();
            let sealed = seal(&data, "rahasia");
            assert_eq!(open(&sealed, "rahasia").unwrap(), data, "{}", size);
        }
    }

    #[test]
    fn nothing_readable_leaves_and_each_backup_differs() {
        let secret = b"password hash and WiFi key: hunter2-hunter2-hunter2".repeat(100);
        let a = seal(&secret, "p");
        assert!(!a.windows(7).any(|w| w == b"hunter2"));
        assert_ne!(a, seal(&secret, "p"));
    }

    #[test]
    fn wrong_key_edits_cuts_and_reordering_are_found() {
        let data = vec![9u8; 3 * CHUNK];
        let sealed = seal(&data, "benar");
        assert!(open(&sealed, "salah").is_err());
        let mut flipped = sealed.clone();
        flipped[HEADER + 100] ^= 1;
        assert!(open(&flipped, "benar").is_err());
        let mut header = sealed.clone();
        header[10] ^= 1;
        assert!(open(&header, "benar").is_err());
        // Cut at a chunk boundary: the final chunk is missing.
        let one = HEADER + 5 + CHUNK + 16;
        assert_eq!(open(&sealed[..one], "benar").unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert!(open(&sealed[..sealed.len() - 3], "benar").is_err());
        // The first two chunks swapped.
        let mut swapped = sealed[..HEADER].to_vec();
        swapped.extend_from_slice(&sealed[one..one + 5 + CHUNK + 16]);
        swapped.extend_from_slice(&sealed[HEADER..one]);
        swapped.extend_from_slice(&sealed[one + 5 + CHUNK + 16..]);
        assert!(open(&swapped, "benar").is_err());
        assert!(open(b"MOOBAK00xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", "x").is_err());
    }

    #[test]
    fn generated_keys_are_long_and_different() {
        let (a, b) = (generate().unwrap(), generate().unwrap());
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
    }
}
