//! Native BTR v2 framing. The encrypted payload is separate from its per-build key.

use crate::bundle::reader::{random_seed, seal, ArchiveReader};
use crate::error::BtError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Version-two executables retain the length and end marker for native resource editors.
const MAGIC: &[u8; 16] = b"BT_APP_BUNDLE_V2";
/// Length field followed by the format marker.
const FOOTER_LEN: u64 = 8 + MAGIC.len() as u64;

/// Unique placeholder in the pristine runtime image, replaced only in a private build copy.
/// The executable must be able to run offline, so this is not a secret storage boundary.
#[used]
static RUNTIME_SEED: [u8; 32] = *b"BT-BTR2-SLOT-87b661ea90764de293f";

/// Read the bytes installed by the builder rather than a constant-folded initializer.
fn runtime_seed() -> &'static [u8; 32] {
    std::hint::black_box(&RUNTIME_SEED)
}

/// Identify a packaged application without reading any payload or parsing the ZIP.
pub fn has_bundle_injected(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut magic = [0; 16];
    file.seek(SeekFrom::End(-16)).is_ok() && file.read_exact(&mut magic).is_ok() && &magic == MAGIC
}

/// Locate the unique slot in the final platform image, allowing for resource editor relocations.
/// Overlap adjacent read windows so a slot crossing the boundary is never missed.
fn install_seed(file: &mut File, seed: &[u8; 32]) -> Result<(), BtError> {
    let marker = runtime_seed();
    let mut buf = vec![0; 128 * 1024];
    let mut start = 0u64;
    let mut found = None;
    let len = file.metadata()?.len();
    while len - start >= marker.len() as u64 {
        let count = (len - start).min(buf.len() as u64) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..count])?;
        for (i, window) in buf[..count].windows(marker.len()).enumerate() {
            if window == marker && found.replace(start + i as u64).is_some() {
                return Err(BtError::Bundle("Ambiguous desktop runtime key slot".into()));
            }
        }
        start += (count - marker.len() + 1) as u64;
    }
    let offset = found.ok_or_else(|| BtError::Bundle("Missing desktop runtime key slot".into()))?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(seed)?;
    Ok(())
}

/// Encrypt the compressed bytes in place and verify the same file before publishing it.
pub fn inject_bundle(path: &Path, zip: &mut [u8]) -> Result<ArchiveReader, BtError> {
    if has_bundle_injected(path) {
        return Err(BtError::Bundle(
            "The target file already contains a Bundle".into(),
        ));
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let seed = random_seed()?;
    install_seed(&mut file, &seed)?;
    file.seek(SeekFrom::End(0))?;
    let size = seal(&mut file, zip, Some(&seed))?;
    file.write_all(&size.to_le_bytes())?;
    file.write_all(MAGIC)?;
    file.flush()?;
    open_payload(file, &seed)?
        .ok_or_else(|| BtError::Bundle("Missing encrypted BTR after injection".into()))
}

/// Open a bounded view over the current application's encrypted trailer.
pub fn read_bundle_from_exe(path: &Path) -> Result<Option<ArchiveReader>, BtError> {
    open_payload(File::open(path)?, runtime_seed())
}

/// Validate framing before handing the executable's file handle to the authenticated reader.
fn open_payload(mut file: File, seed: &[u8; 32]) -> Result<Option<ArchiveReader>, BtError> {
    let len = file.metadata()?.len();
    if len < FOOTER_LEN {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(FOOTER_LEN as i64)))?;
    let mut footer = [0; FOOTER_LEN as usize];
    file.read_exact(&mut footer)?;
    if &footer[8..] != MAGIC {
        return Ok(None);
    }
    let size = u64::from_le_bytes(footer[..8].try_into().unwrap());
    let start = (len - FOOTER_LEN)
        .checked_sub(size)
        .ok_or_else(|| BtError::Bundle("Invalid encrypted BTR footer length".into()))?;
    file.seek(SeekFrom::Start(start))?;
    Ok(Some(ArchiveReader::open(file, size, Some(seed))?))
}
