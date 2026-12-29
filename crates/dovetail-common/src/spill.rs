//! Temporary files for what does not fit in the memory that a statement may take.
//!
//! If the process has opened an encrypted database, they are encrypted too, each with a key of its own
//! that is only in memory. There is no check whether somebody has changed them.

use std::fs::File;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::crypto::{chacha20_block, chacha20_xor_in_place};

static NEXT: AtomicU64 = AtomicU64::new(1);
static IS_ENCRYPTED: AtomicBool = AtomicBool::new(false);
/// What the keys of the files are made of.
static SECRET: Mutex<Option<[u8; 32]>> = Mutex::new(None);

/// So much is encrypted at once.
const PIECE: usize = 64 << 10;

fn first_half(block: [u8; 64]) -> [u8; 32] {
    std::array::from_fn(|i| block[i])
}

/// Numbers from the system, which seeds the hash tables of a process with them.
fn random() -> [u8; 32] {
    let mut out = [0; 32];
    for bytes in out.chunks_exact_mut(8) {
        bytes.copy_from_slice(&RandomState::new().build_hasher().finish().to_le_bytes());
    }
    out
}

/// From now on temporary files of this process are encrypted. `key` is that of a database that has just been
/// opened. The secret is as strong as the best of all these keys, and another one in every process.
pub fn encrypt_with(key: &[u8; 32]) {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    // Neither a page nor a record of the log has such a nonce.
    let mut nonce = *b"TMPK\0\0\0\0\0\0\0\0";
    nonce[4..].copy_from_slice(&now.to_le_bytes());
    let new = first_half(chacha20_block(key, std::process::id(), &nonce));
    let mut secret = SECRET.lock().unwrap_or_else(|e| e.into_inner());
    let old = secret.unwrap_or_else(random);
    *secret = Some(std::array::from_fn(|i| old[i] ^ new[i]));
    IS_ENCRYPTED.store(true, Ordering::Release);
}

/// Encrypts one temporary file.
pub struct Cipher([u8; 32]);

impl Cipher {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Cipher {
        let secret = *SECRET.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(random);
        let mut nonce = *b"FILE\0\0\0\0\0\0\0\0";
        nonce[4..].copy_from_slice(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        Cipher(first_half(chacha20_block(&secret, 0, &nonce)))
    }

    /// Encrypts or decrypts the bytes that stand at a place of the file. Whoever writes to the same place
    /// again must use another `version`, or both contents could be found out.
    pub fn apply(&self, version: u64, mut at: u64, mut data: &mut [u8]) {
        const BLOCK: u64 = 64;
        while !data.is_empty() {
            let (block, skip) = (at / BLOCK, (at % BLOCK) as usize);
            let mut nonce = [0; 12];
            nonce[..8].copy_from_slice(&version.to_le_bytes());
            nonce[8..].copy_from_slice(&((block >> 32) as u32).to_le_bytes());
            let count = if skip != 0 {
                let count = data.len().min(BLOCK as usize - skip);
                let stream = chacha20_block(&self.0, block as u32, &nonce);
                data[..count].iter_mut().zip(&stream[skip..]).for_each(|(b, k)| *b ^= k);
                count
            } else {
                // The number of the block has 32 bits, the others are in the nonce.
                let left = ((1 << 32) - (block & 0xFFFF_FFFF)) * BLOCK;
                let count = usize::try_from(left).map_or(data.len(), |left| left.min(data.len()));
                chacha20_xor_in_place(&self.0, block as u32, &nonce, &mut data[..count]);
                count
            };
            data = &mut data[count..];
            at += count as u64;
        }
    }
}

/// A file for bytes that are written one after the other. Its end may be moved back.
pub struct TemporaryFile {
    file: File,
    cipher: Option<Cipher>,
    /// Where parts begin that were written after the end had been moved back. The number of a part is its
    /// version, so the last entry has the largest.
    parts: Vec<(u64, u64)>,
    versions: u64,
    end: u64,
}

impl TemporaryFile {
    pub fn new() -> io::Result<TemporaryFile> {
        Self::new_in(&std::env::temp_dir())
    }

    pub fn new_in(dir: &Path) -> io::Result<TemporaryFile> {
        let cipher = IS_ENCRYPTED.load(Ordering::Acquire).then(Cipher::new);
        Ok(TemporaryFile { file: temporary_file(dir)?, cipher, parts: vec![(0, 0)], versions: 1, end: 0 })
    }

    /// Writes behind the first `at` bytes. What stood there before is gone.
    pub fn write_at(&mut self, bytes: &[u8], at: u64) -> io::Result<()> {
        let Some(cipher) = &self.cipher else { return write_at(&self.file, bytes, at) };
        if at != self.end {
            self.parts.retain(|part| part.0 < at);
            self.parts.push((at, self.versions));
            self.versions += 1;
        }
        // Even if this fails, some of it may be in the file.
        self.end = at + bytes.len() as u64;
        let version = self.parts.last().map_or(0, |part| part.1);
        let mut piece = Vec::with_capacity(bytes.len().min(PIECE));
        for (i, plain) in bytes.chunks(PIECE).enumerate() {
            let at = at + (i * PIECE) as u64;
            piece.clear();
            piece.extend_from_slice(plain);
            cipher.apply(version, at, &mut piece);
            if let Err(e) = write_at(&self.file, &piece, at) {
                // The next attempt must not use the same version.
                self.end = u64::MAX;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Reads from a place until `out` is full or the file ends. Returns the number of bytes.
    pub fn read_at(&self, out: &mut [u8], at: u64) -> io::Result<usize> {
        let count = read_at(&self.file, out, at)?;
        let Some(cipher) = &self.cipher else { return Ok(count) };
        let end = at + count as u64;
        for (i, (start, version)) in self.parts.iter().enumerate() {
            let from = at.max(*start);
            let to = self.parts.get(i + 1).map_or(end, |next| next.0.min(end));
            if from < to {
                cipher.apply(*version, from, &mut out[(from - at) as usize..(to - at) as usize]);
            }
        }
        Ok(count)
    }

    /// Reads everything from the start.
    pub fn reader(&self) -> impl io::Read + '_ {
        FileReader(self, 0)
    }
}

struct FileReader<'f>(&'f TemporaryFile, u64);

impl io::Read for FileReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.0.read_at(out, self.1)?;
        self.1 += count as u64;
        Ok(count)
    }
}

/// Creates a file that has no name that could be left behind: the system removes it when the handle
/// is closed, also after a crash. It is opened only once, because opening a file is slow on Windows,
/// above all one that was just written.
fn temporary_file(dir: &Path) -> io::Result<File> {
    let name = format!("dovetail_{}_{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_SHARE_READ_DELETE: u32 = 0x1 | 0x4;
        options.attributes(FILE_ATTRIBUTE_TEMPORARY).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).share_mode(FILE_SHARE_READ_DELETE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Nobody else may read the rows of a query.
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    #[cfg(not(windows))]
    std::fs::remove_file(&path)?;
    Ok(file)
}

/// Reads from a place of a file until `out` is full or the file ends. Returns the number of bytes.
fn read_at(file: &File, out: &mut [u8], at: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < out.len() {
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut out[done..], at + done as u64);
        #[cfg(not(windows))]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut out[done..], at + done as u64);
        match read {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

fn write_at(file: &File, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, bytes, at);
        #[cfg(not(windows))]
        let written = std::os::unix::fs::FileExt::write_at(file, bytes, at);
        match written {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(len: usize, seed: usize) -> Vec<u8> {
        (0..len).map(|i| b"the secret text of a row "[(i + seed) % 25]).collect()
    }

    #[test]
    fn encrypted_files_give_back_what_was_written() {
        encrypt_with(&[7; 32]);
        let mut file = TemporaryFile::new().unwrap();
        let mut right: Vec<u8> = vec![];
        // Also parts that end inside a block, and an end that is moved back once and again.
        for (n, (at, len)) in [(0, 100_000), (100_000, 1), (100_001, 70_000), (50_001, 30), (50_031, 200_000), (64, 64), (128, 90_000), (10, 5), (15, 300)].into_iter().enumerate() {
            let new = text(len, n);
            right.truncate(at);
            right.extend_from_slice(&new);
            file.write_at(&new, at as u64).unwrap();
            for from in [0, 1, 9, 10, 14, 63, 64, 65, 50_000, 50_031, 100_000] {
                let from = from.min(right.len());
                let mut out = vec![0; right.len() - from];
                assert_eq!(file.read_at(&mut out, from as u64).unwrap(), out.len());
                assert!(out == right[from..], "{n} {from}");
            }
        }
        let mut all = vec![];
        io::Read::read_to_end(&mut file.reader(), &mut all).unwrap();
        assert!(all[..right.len()] == right);
        // Nothing of it is there to be read.
        let mut raw = vec![0; 100_000];
        read_at(&file.file, &mut raw, 0).unwrap();
        assert!(!raw.windows(6).any(|w| w == b"secret"));
    }

    #[test]
    fn no_place_is_encrypted_twice_in_the_same_way() {
        encrypt_with(&[7; 32]);
        let mut file = TemporaryFile::new().unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..20 {
            file.write_at(&[0; 200], 0).unwrap();
            let mut raw = vec![0; 200];
            read_at(&file.file, &mut raw, 0).unwrap();
            assert!(seen.insert(raw));
        }
        let of = |cipher: Cipher| {
            let mut stream = vec![0; 64];
            cipher.apply(0, 0, &mut stream);
            stream
        };
        assert_ne!(of(Cipher::new()), of(Cipher::new()));
    }

    #[test]
    fn a_cipher_goes_on_behind_the_largest_number_of_a_block() {
        let (cipher, start) = (Cipher::new(), (1u64 << 38) - 100);
        let mut whole = vec![0; 300];
        cipher.apply(3, start, &mut whole);
        let mut parts = vec![0; 300];
        for (i, byte) in parts.iter_mut().enumerate() {
            cipher.apply(3, start + i as u64, std::slice::from_mut(byte));
        }
        assert_eq!(whole, parts);
        let mut first = vec![0; 200];
        cipher.apply(3, 0, &mut first);
        assert_ne!(whole[100..], first);
    }
}
