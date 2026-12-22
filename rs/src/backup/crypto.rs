//! Optional password encryption of the backups (Go's `crypto.go`). A chain of authenticated
//! chunks (AES-256-GCM), so it streams both ways without holding the backup in memory and
//! notices truncation and tampering.
//!
//! Format: `DFLYENC1` | salt(16) | nonce prefix(8) | chunks. Each chunk: flag(1) | len(4, BE) |
//! ciphertext. nonce = prefix | counter(4, BE) from 1; AAD = flag. Plaintext chunks are 64 KiB;
//! flag 1 marks the last one, always present (even empty), so a cut-off stream is noticed.

use std::fmt;
use std::io::{self, Read, Write};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};

const MAGIC: &[u8; 8] = b"DFLYENC1";
pub(crate) const CHUNK: usize = 64 * 1024;
const TAG_LEN: usize = 16;
const SALT_LEN: usize = 16;
const PREFIX_LEN: usize = 8;
/// scrypt N = 2^15, r = 8, p = 1: the recommended ones for interactive key derivation.
const SCRYPT_LOG_N: u8 = 15;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

/// Go's `ErrEncrypted` and `ErrWrongPassword`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    Encrypted,
    WrongPassword,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CryptoError::Encrypted => "the backup is encrypted: the password is required",
            CryptoError::WrongPassword => "wrong password or damaged backup",
        })
    }
}

impl std::error::Error for CryptoError {}

/// The password's raw bytes, as Go.
fn derive_key(password: &[u8], salt: &[u8]) -> [u8; 32] {
    let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P).expect("valid scrypt parameters");
    let mut key = [0u8; 32];
    scrypt::scrypt(password, salt, &params, &mut key).expect("32 bytes is a valid key length");
    key
}

/// The cipher and the nonce counter, shared by both directions.
struct Chunks {
    cipher: Aes256Gcm,
    prefix: [u8; PREFIX_LEN],
    counter: u32,
}

impl Chunks {
    fn new(key: &[u8; 32], prefix: [u8; PREFIX_LEN]) -> Chunks {
        Chunks { cipher: Aes256Gcm::new_from_slice(key).expect("32-byte key"), prefix, counter: 0 }
    }

    fn next_nonce(&mut self) -> [u8; 12] {
        self.counter = self.counter.wrapping_add(1);
        let mut nonce = [0u8; 12];
        nonce[..PREFIX_LEN].copy_from_slice(&self.prefix);
        nonce[PREFIX_LEN..].copy_from_slice(&self.counter.to_be_bytes());
        nonce
    }
}

/// Encrypts whatever is written to it and sends it to `w`. `finish` writes the last chunk.
pub struct EncryptWriter<W: Write> {
    w: W,
    chunks: Chunks,
    buf: Vec<u8>,
}

impl<W: Write> EncryptWriter<W> {
    pub fn new(w: W, password: &[u8]) -> io::Result<EncryptWriter<W>> {
        let (mut salt, mut prefix) = ([0u8; SALT_LEN], [0u8; PREFIX_LEN]);
        rand::fill(&mut salt[..]);
        rand::fill(&mut prefix[..]);
        Self::with_key(w, &derive_key(password, &salt), salt, prefix)
    }

    /// Skips scrypt: for the format tests.
    pub(crate) fn with_key(
        mut w: W,
        key: &[u8; 32],
        salt: [u8; SALT_LEN],
        prefix: [u8; PREFIX_LEN],
    ) -> io::Result<EncryptWriter<W>> {
        w.write_all(MAGIC)?;
        w.write_all(&salt)?;
        w.write_all(&prefix)?;
        Ok(EncryptWriter { w, chunks: Chunks::new(key, prefix), buf: Vec::with_capacity(CHUNK) })
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        let nonce = self.chunks.next_nonce();
        let flag = [u8::from(last)];
        let nonce = Nonce::try_from(&nonce[..]).expect("nonce size");
        let ct = self
            .chunks
            .cipher
            .encrypt(&nonce, Payload { msg: &self.buf, aad: &flag })
            .map_err(|_| io::Error::other("encrypting the backup"))?;
        let len = u32::try_from(ct.len()).expect("a chunk is 64 KiB");
        self.w.write_all(&flag)?;
        self.w.write_all(&len.to_be_bytes())?;
        self.w.write_all(&ct)?;
        self.buf.clear();
        Ok(())
    }

    /// Writes the last chunk (maybe empty) and hands back the writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal(true)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

impl<W: Write> Write for EncryptWriter<W> {
    fn write(&mut self, p: &[u8]) -> io::Result<usize> {
        // Takes at most what fills the chunk, so the buffer never grows past 64 KiB.
        let n = p.len().min(CHUNK - self.buf.len());
        self.buf.extend_from_slice(&p[..n]);
        if self.buf.len() == CHUNK {
            self.seal(false)?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// Whether `r` starts with the magic of an encrypted backup, and a reader that gives back
/// the whole stream (the bytes looked at included).
pub fn is_encrypted<R: Read>(mut r: R) -> io::Result<(bool, impl Read)> {
    let mut head = [0u8; MAGIC.len()];
    let mut n = 0;
    while n < head.len() {
        match r.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok((n == head.len() && &head == MAGIC, io::Cursor::new(head[..n].to_vec()).chain(r)))
}

/// Decrypts a backup made by `EncryptWriter`; `r` includes the magic, as `is_encrypted`
/// leaves it. A wrong password shows on the first read, as Go.
pub fn decrypt_reader<R: Read>(mut r: R, password: &[u8]) -> Result<impl Read, CryptoError> {
    let (salt, prefix) = read_header(&mut r)?;
    Ok(DecryptReader::new(r, &derive_key(password, &salt), prefix))
}

fn read_header<R: Read>(r: &mut R) -> Result<([u8; SALT_LEN], [u8; PREFIX_LEN]), CryptoError> {
    let mut head = [0u8; MAGIC.len()];
    if r.read_exact(&mut head).is_err() || &head != MAGIC {
        return Err(CryptoError::Encrypted);
    }
    let (mut salt, mut prefix) = ([0u8; SALT_LEN], [0u8; PREFIX_LEN]);
    r.read_exact(&mut salt).map_err(|_| CryptoError::WrongPassword)?;
    r.read_exact(&mut prefix).map_err(|_| CryptoError::WrongPassword)?;
    Ok((salt, prefix))
}

pub(crate) struct DecryptReader<R> {
    r: R,
    chunks: Chunks,
    /// The current chunk's plaintext and how much of it was read.
    buf: Vec<u8>,
    pos: usize,
    done: bool,
}

impl<R: Read> DecryptReader<R> {
    fn new(r: R, key: &[u8; 32], prefix: [u8; PREFIX_LEN]) -> DecryptReader<R> {
        DecryptReader { r, chunks: Chunks::new(key, prefix), buf: Vec::new(), pos: 0, done: false }
    }

    /// Skips scrypt: for the format tests.
    #[cfg(test)]
    pub(crate) fn with_key(mut r: R, key: &[u8; 32]) -> Result<DecryptReader<R>, CryptoError> {
        let (_, prefix) = read_header(&mut r)?;
        Ok(DecryptReader::new(r, key, prefix))
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let mut hdr = [0u8; 5];
        // A stream cut before the last chunk ends in UnexpectedEof.
        self.r.read_exact(&mut hdr)?;
        let flag = hdr[0];
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        // Checked before allocating: a damaged length can't ask for gigabytes.
        if len > CHUNK + TAG_LEN {
            return Err(io::Error::other(CryptoError::WrongPassword));
        }
        let mut ct = vec![0u8; len];
        self.r.read_exact(&mut ct)?;
        let nonce = self.chunks.next_nonce();
        let nonce = Nonce::try_from(&nonce[..]).expect("nonce size");
        self.buf = self
            .chunks
            .cipher
            .decrypt(&nonce, Payload { msg: &ct, aad: &[flag] })
            .map_err(|_| io::Error::other(CryptoError::WrongPassword))?;
        self.pos = 0;
        self.done = flag == 1;
        Ok(())
    }
}

impl<R: Read> Read for DecryptReader<R> {
    fn read(&mut self, p: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            if self.done || p.is_empty() {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let n = p.len().min(self.buf.len() - self.pos);
        p[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const SALT: [u8; SALT_LEN] = [1; SALT_LEN];
    const PREFIX: [u8; PREFIX_LEN] = [2; PREFIX_LEN];

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn encrypt(data: &[u8], password: &str) -> Vec<u8> {
        let mut w = EncryptWriter::new(Vec::new(), password.as_bytes()).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    fn encrypt_with_key(data: &[u8]) -> Vec<u8> {
        let mut w = EncryptWriter::with_key(Vec::new(), &KEY, SALT, PREFIX).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    fn decrypt_with_key(enc: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        DecryptReader::with_key(enc, &KEY).unwrap().read_to_end(&mut out)?;
        Ok(out)
    }

    fn is_wrong_password(e: &io::Error) -> bool {
        e.get_ref().and_then(|e| e.downcast_ref::<CryptoError>()) == Some(&CryptoError::WrongPassword)
    }

    #[test]
    fn encrypt_round_trip() {
        // Sizes around the chunk. scrypt is slow in debug builds: the password path once, then
        // the fixed key.
        let enc = encrypt(b"x", "secret-key");
        let mut out = Vec::new();
        decrypt_reader(&enc[..], b"secret-key").unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, b"x");
        for n in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 200 * 1024] {
            let data = data(n);
            let enc = encrypt_with_key(&data);
            let (yes, rest) = is_encrypted(&enc[..]).unwrap();
            assert!(yes, "n={n}: is_encrypted");
            let mut whole = Vec::new();
            let mut rest = rest;
            rest.read_to_end(&mut whole).unwrap();
            assert_eq!(whole, enc, "n={n}: is_encrypted gives back every byte");
            assert_eq!(decrypt_with_key(&enc).unwrap(), data, "n={n}");
        }
    }

    #[test]
    fn decrypt_wrong_password() {
        let enc = encrypt(b"hello world", "good");
        let mut r = decrypt_reader(&enc[..], b"bad").expect("a wrong password shows on read");
        let err = r.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(is_wrong_password(&err), "{err}");
        assert_eq!(err.to_string(), "wrong password or damaged backup");
    }

    #[test]
    fn decrypt_truncated_fails() {
        let enc = encrypt_with_key(&data(3 * CHUNK));
        // Mid-chunk, and right at the end of a chunk (the last, empty one is missing).
        let last_chunk = 1 + 4 + TAG_LEN;
        for cut in [enc.len() / 2, enc.len() - 10, enc.len() - last_chunk] {
            assert!(decrypt_with_key(&enc[..cut]).is_err(), "cut at {cut} of {}", enc.len());
        }
    }

    #[test]
    fn decrypt_tampered_fails() {
        let mut enc = encrypt_with_key(&[b'x'; 100]);
        *enc.last_mut().unwrap() ^= 0xff;
        assert!(is_wrong_password(&decrypt_with_key(&enc).unwrap_err()));
    }

    #[test]
    fn swapped_chunks_fail() {
        let enc = encrypt_with_key(&data(2 * CHUNK + 5));
        let head = MAGIC.len() + SALT_LEN + PREFIX_LEN;
        let full = 1 + 4 + CHUNK + TAG_LEN;
        let mut swapped = enc[..head].to_vec();
        swapped.extend_from_slice(&enc[head + full..head + 2 * full]);
        swapped.extend_from_slice(&enc[head..head + full]);
        swapped.extend_from_slice(&enc[head + 2 * full..]);
        assert_eq!(swapped.len(), enc.len());
        assert!(is_wrong_password(&decrypt_with_key(&swapped).unwrap_err()));
    }

    #[test]
    fn chunk_length_is_bounded() {
        let mut enc = MAGIC.to_vec();
        enc.extend_from_slice(&SALT);
        enc.extend_from_slice(&PREFIX);
        enc.extend_from_slice(&[0, 0xff, 0xff, 0xff, 0xff]); // claims 4 GiB
        let err = decrypt_with_key(&enc).unwrap_err();
        assert_eq!(err.to_string(), "wrong password or damaged backup");
    }

    #[test]
    fn is_encrypted_plain() {
        let plain = [0x1f, 0x8b, 0x08, 0x00, 1, 2, 3, 4, 5, 6];
        let (yes, mut rest) = is_encrypted(&plain[..]).unwrap();
        assert!(!yes);
        let mut got = Vec::new();
        rest.read_to_end(&mut got).unwrap();
        assert_eq!(got, plain, "nothing is consumed");
        let (yes, mut rest) = is_encrypted(&b"DFLY"[..]).unwrap();
        assert!(!yes, "shorter than the magic");
        let mut got = Vec::new();
        rest.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"DFLY");
    }

    #[test]
    fn missing_magic_asks_for_the_password() {
        assert_eq!(decrypt_reader(&b"\x1f\x8bplain"[..], b"x").err(), Some(CryptoError::Encrypted));
        assert_eq!(CryptoError::Encrypted.to_string(), "the backup is encrypted: the password is required");
    }

    /// The stream built by hand from the format, with a fixed salt, nonce prefix and key.
    #[test]
    fn go_format_fixture() {
        let plain = data(2 * CHUNK + 10);
        let cipher = Aes256Gcm::new_from_slice(&KEY).unwrap();
        let mut want = b"DFLYENC1".to_vec();
        want.extend_from_slice(&SALT);
        want.extend_from_slice(&PREFIX);
        for (i, chunk) in plain.chunks(CHUNK).enumerate() {
            let counter = i as u32 + 1;
            let flag = u8::from(counter == 3);
            let mut nonce = PREFIX.to_vec();
            nonce.extend_from_slice(&counter.to_be_bytes());
            let nonce = Nonce::try_from(&nonce[..]).unwrap();
            let ct = cipher.encrypt(&nonce, Payload { msg: chunk, aad: &[flag] }).unwrap();
            assert_eq!(ct.len(), chunk.len() + TAG_LEN);
            want.push(flag);
            want.extend_from_slice(&(ct.len() as u32).to_be_bytes());
            want.extend_from_slice(&ct);
        }
        assert_eq!(decrypt_with_key(&want).unwrap(), plain);
        assert_eq!(encrypt_with_key(&plain), want);
    }
}
