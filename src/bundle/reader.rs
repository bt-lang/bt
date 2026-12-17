//! Seekable, authenticated storage for compressed BTR v2 data.
//!
//! A fresh secret per build permits a unique counter nonce per block. The complete
//! header is authenticated for every block, including the mode and logical length.
//! Portable BTRs necessarily carry their own key material. Native builds keep it in
//! the runtime image instead, so a detached trailer is not a standalone BTR.
//! Neither design can keep secrets from someone controlling the running process.

use crate::bundle::package::MAX_BTR_FILE_BYTES;
use crate::error::BtError;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Physical block size before the 128-bit GCM tag.
const BLOCK: usize = 64 * 1024;
/// Bytes in the authentication tag appended to each encrypted block.
const TAG: usize = 16;
/// Portable and embedded payloads use distinct authenticated domains.
const PORTABLE: &[u8; 8] = b"BTBTR002";
/// Only the paired executable can directly open an embedded payload.
const EMBEDDED: &[u8; 8] = b"BTEXE002";
/// The header contains a format identifier, little-endian ZIP length, and random salt.
const HEADER: usize = 8 + 8 + 32;

/// Fill a per-artifact seed from the operating system without an insecure fallback.
pub(super) fn random_seed() -> Result<[u8; 32], BtError> {
    let mut seed = [0; 32];
    SystemRandom::new()
        .fill(&mut seed)
        .map_err(|_| BtError::Bundle("Could not obtain secure BTR randomness".into()))?;
    Ok(seed)
}

/// Derive a unique key for one immutable archive. Portable archives are self-contained.
fn cipher(header: &[u8; HEADER], secret: Option<&[u8; 32]>) -> Result<LessSafeKey, BtError> {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &header[..16]);
    let prk = salt.extract(secret.map_or(&header[16..], |seed| seed.as_slice()));
    let context = [b"BT BTR v2 AES-256-GCM".as_slice(), &header[16..]];
    let key = prk
        .expand(&context, &AES_256_GCM)
        .map_err(|_| BtError::Bundle("Failed to derive the BTR key".into()))?;
    Ok(LessSafeKey::new(UnboundKey::from(key)))
}

/// Encode the block index without truncation. Each key is used for only one package.
fn nonce(index: u64) -> Nonce {
    let mut counter = [0; 12];
    counter[4..].copy_from_slice(&index.to_be_bytes());
    Nonce::assume_unique_for_key(counter)
}

/// Calculate the exact on-disk size after validating the caller's bounded length.
fn stored_size(len: u64) -> u64 {
    HEADER as u64 + len + len.div_ceil(BLOCK as u64) * TAG as u64
}

/// Encrypt in bounded chunks after compression, without writing a plaintext archive to disk.
pub(super) fn seal(
    output: &mut File,
    zip: &mut [u8],
    secret: Option<&[u8; 32]>,
) -> Result<u64, BtError> {
    let len = zip.len() as u64;
    if len == 0 || len > MAX_BTR_FILE_BYTES {
        return Err(BtError::Bundle("Invalid BTR content size".into()));
    }
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(if secret.is_some() { EMBEDDED } else { PORTABLE });
    header[8..16].copy_from_slice(&len.to_le_bytes());
    header[16..].copy_from_slice(&random_seed()?);
    let key = cipher(&header, secret)?;
    output.write_all(&header)?;
    for (index, block) in zip.chunks_mut(BLOCK).enumerate() {
        let tag = key
            .seal_in_place_separate_tag(nonce(index as u64), Aad::from(&header), block)
            .map_err(|_| BtError::Bundle("Failed to encrypt BTR data".into()))?;
        output.write_all(block)?;
        output.write_all(tag.as_ref())?;
    }
    Ok(stored_size(len))
}

/// A ZIP-compatible seekable view retaining at most one decrypted block per archive.
pub(crate) struct ArchiveReader {
    /// Pinned file handle shared by all ZIP reads through the package mutex.
    file: File,
    /// Authenticated header bytes retained for every block.
    header: [u8; HEADER],
    /// First ciphertext byte in this file.
    start: u64,
    /// Logical length of the inner compressed ZIP.
    len: u64,
    /// Current logical read position.
    position: u64,
    /// Per-artifact AES key schedule.
    key: LessSafeKey,
    /// Logical block in the cache, invalidated before any fallible I/O.
    cached: Option<u64>,
    /// Reused ciphertext, tag and plaintext storage.
    buffer: Vec<u8>,
}

impl ArchiveReader {
    /// Validate framing before allocating or trusting any ZIP metadata.
    pub(super) fn open(
        mut file: File,
        size: u64,
        secret: Option<&[u8; 32]>,
    ) -> Result<Self, BtError> {
        let mut header = [0; HEADER];
        if size < HEADER as u64
            || file.read_exact(&mut header).is_err()
            || &header[..8] != if secret.is_some() { EMBEDDED } else { PORTABLE }
        {
            return Err(BtError::Bundle(
                "Expected an encrypted BTR v2 package. Rebuild from source.".into(),
            ));
        }
        let len = u64::from_le_bytes(header[8..16].try_into().unwrap());
        if len == 0 || len > MAX_BTR_FILE_BYTES || stored_size(len) != size {
            return Err(BtError::Bundle("Invalid encrypted BTR length".into()));
        }
        let start = file.stream_position()?;
        Ok(Self {
            file,
            header,
            start,
            len,
            position: 0,
            key: cipher(&header, secret)?,
            cached: None,
            buffer: vec![0; BLOCK + TAG],
        })
    }

    /// Report the compressed content length without the outer encryption overhead.
    pub(super) fn compressed_len(&self) -> u64 {
        self.len
    }

    /// Authenticate the complete block before releasing any bytes to the ZIP reader.
    fn load(&mut self, index: u64) -> io::Result<()> {
        if self.cached == Some(index) {
            return Ok(());
        }
        self.cached = None;
        let len = (self.len - index * BLOCK as u64).min(BLOCK as u64) as usize;
        let offset = self.start + index * (BLOCK + TAG) as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        let data = &mut self.buffer[..len + TAG];
        self.file.read_exact(data)?;
        self.key
            .open_in_place(nonce(index), Aad::from(&self.header), data)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "BTR authentication failed"))?;
        self.cached = Some(index);
        Ok(())
    }
}

impl Read for ArchiveReader {
    /// Return at most the remainder of one block; callers may read across any boundary.
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.len || out.is_empty() {
            return Ok(0);
        }
        self.load(self.position / BLOCK as u64)?;
        let offset = self.position as usize % BLOCK;
        let n = out
            .len()
            .min(BLOCK - offset)
            .min((self.len - self.position) as usize);
        out[..n].copy_from_slice(&self.buffer[offset..offset + n]);
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for ArchiveReader {
    /// Map logical ZIP offsets without seeking into the executable or its footer.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid BTR seek"))?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Create an encrypted fixture outside any live app directory.
    fn fixture(source: &[u8], secret: Option<&[u8; 32]>) -> PathBuf {
        let path = std::env::temp_dir().join(format!("bt-v2-{}.btr", uuid::Uuid::new_v4()));
        let mut file = File::create_new(&path).unwrap();
        seal(&mut file, &mut source.to_vec(), secret).unwrap();
        path
    }

    /// Exercise arbitrary ZIP seeks, exact block boundaries and the trailing partial block.
    #[test]
    fn random_access_is_bounded_and_per_build() {
        let plain: Vec<_> = (0..(2 * BLOCK + 41)).map(|n| (n % 229) as u8).collect();
        let a = fixture(&plain, None);
        let b = fixture(&plain, None);
        let bytes = fs::read(&a).unwrap();
        assert_ne!(&bytes[HEADER..], &fs::read(&b).unwrap()[HEADER..]);
        let mut reader =
            ArchiveReader::open(File::open(&a).unwrap(), bytes.len() as u64, None).unwrap();
        for start in [BLOCK - 9, 0, 2 * BLOCK, 5, BLOCK] {
            let mut data = [0; 40];
            reader.seek(SeekFrom::Start(start as u64)).unwrap();
            reader.read_exact(&mut data).unwrap();
            assert_eq!(&data[..], &plain[start..start + 40]);
        }
        reader.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(reader.read(&mut [0; 1]).unwrap(), 0);
        assert!(reader.seek(SeekFrom::Start(0)).is_ok());
        assert!(reader.seek(SeekFrom::Current(-1)).is_err());
        drop(reader);
        fs::remove_file(a).unwrap();
        fs::remove_file(b).unwrap();
    }

    /// A failed authentication must not expose stale plaintext through the one-block cache.
    #[test]
    fn rejects_corruption_truncation_wrong_key_and_detached_payloads() {
        let key = random_seed().unwrap();
        let path = fixture(&vec![5; BLOCK + 2], Some(&key));
        let mut bytes = fs::read(&path).unwrap();
        let len = bytes.len() as u64;
        let open = |secret: Option<&[u8; 32]>| {
            ArchiveReader::open(File::open(&path).unwrap(), len, secret)
        };
        assert!(open(None).is_err());
        assert!(open(Some(&[0; 32])).unwrap().read(&mut [0; 1]).is_err());
        assert!(ArchiveReader::open(File::open(&path).unwrap(), len - 1, Some(&key)).is_err());
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
        let mut reader = open(Some(&key)).unwrap();
        let mut data = [0; 1];
        reader.read_exact(&mut data).unwrap();
        reader.seek(SeekFrom::End(-1)).unwrap();
        assert!(reader.read_exact(&mut data).is_err());
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_exact(&mut data).unwrap();
        assert_eq!(data, [5]);
        drop(reader);
        fs::remove_file(path).unwrap();
    }
}
