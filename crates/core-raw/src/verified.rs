//! Verified decoder input. Never reopen the path after checking the digest.
use crate::{content_hash, hex, source_from_bytes, RawSource};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn source_from_verified_path(path: &Path, expected: &str) -> io::Result<RawSource> {
    let bytes = std::fs::read(path)?;
    if hex(&content_hash(&bytes)) != expected {
        return Err(changed(path));
    }
    Ok(source_from_bytes(Arc::new(bytes), path))
}

fn changed(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData,
        format!("{} no longer matches the catalogued content. Restore the original or re-import this file.",path.display()))
}

/// Streaming check for an already-decoded image, or before committing a long-running export.
/// Never trust metadata alone when admitting new pixels.
pub fn verify_file(path: &Path, expected: &str) -> io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if hash.finalize().to_hex().as_str() != expected {
        return Err(changed(path));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Stamp {
    path: PathBuf,
    hash: String,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

impl Stamp {
    fn read(path: &Path, hash: &str) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let m = path.metadata()?;
        Ok(Self {
            path: path.to_owned(),
            hash: hash.to_owned(),
            len: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            unix: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
        })
    }
}

/// Avoid rehashing a large RAW on every slider tick. Only for reusing pixels already
/// decoded from verified bytes. Never use as authorization to decode, publish or delete.
#[derive(Default)]
pub struct WarmSource(Option<Stamp>);

impl WarmSource {
    pub fn check(&mut self, path: &Path, hash: &str) -> io::Result<()> {
        let stamp = Stamp::read(path, hash)?;
        if self.0.as_ref() != Some(&stamp) {
            self.0 = None;
            verify_file(path, hash)?;
            if Stamp::read(path, hash)? != stamp {
                return Err(changed(path));
            }
            self.0 = Some(stamp);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_keeps_verified_bytes_and_warm_cache_rejects_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.png");
        let hash = hex(&content_hash(b"red"));
        std::fs::write(&path, b"red").unwrap();
        let mut warm = WarmSource::default();
        let source = source_from_verified_path(&path, &hash).unwrap();
        warm.check(&path, &hash).unwrap();
        warm.check(&path, &hash).unwrap();
        let moved = dir.path().join("moved.png");
        std::fs::rename(&path, &moved).unwrap();
        assert_eq!(
            warm.check(&path, &hash).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::write(&path, b"new").unwrap();
        assert_eq!(*source.reader().get_ref(), b"red");
        assert!(source_from_verified_path(&path, &hash).is_err());
        assert_eq!(
            warm.check(&path, &hash).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        warm.check(&moved, &hash).unwrap();
    }
}
