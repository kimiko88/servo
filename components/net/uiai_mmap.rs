/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The isolated unsafe boundary for read-only, verified UIAI cache mappings.
//!
//! The cache writer uses content-addressed, immutable files. Callers must never
//! modify a mapped file in place; replacement creates a different filename.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::{Mmap, MmapOptions};
use uiai_engine::SceneGraphView;

/// A validated immutable SGBIN snapshot backed by a read-only mmap.
pub struct MmapSgbinHandle {
    path: PathBuf,
    checksum: [u8; 32],
    mapping: Arc<Mmap>,
    scene: SceneGraphView<'static>,
}

impl MmapSgbinHandle {
    /// Open and verify one cache blob.
    ///
    /// A missing, truncated, checksum-mismatched, or structurally invalid file
    /// is removed and reported as a cache miss. This method never unwraps data
    /// received from disk.
    pub fn open_verified(
        path: impl AsRef<Path>,
        expected_checksum: [u8; 32],
    ) -> io::Result<Option<Self>> {
        let path = path.as_ref();
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let length = file.metadata()?.len();
        if length < 64 || usize::try_from(length).is_err() {
            drop(file);
            let _ = fs::remove_file(path);
            return Ok(None);
        }

        // SAFETY: UIAI cache blobs are immutable and content-addressed. Writers
        // publish with atomic rename and never modify a published inode in place.
        // The returned mapping is read-only and its lifetime is owned by Arc.
        let mapping = match unsafe {
            MmapOptions::new()
                .len(length as usize)
                .map(&file)
        } {
            Ok(mapping) => Arc::new(mapping),
            Err(error) if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof
            ) => {
                drop(file);
                let _ = fs::remove_file(path);
                return Ok(None);
            },
            Err(error) => return Err(error),
        };
        drop(file);

        if blake3::hash(&mapping[..]).as_bytes() != &expected_checksum {
            drop(mapping);
            let _ = fs::remove_file(path);
            return Ok(None);
        }

        let scene = match SceneGraphView::parse_mmap_owned(Arc::clone(&mapping)) {
            Ok(scene) => scene,
            Err(_) => {
                drop(mapping);
                let _ = fs::remove_file(path);
                return Ok(None);
            },
        };

        Ok(Some(Self {
            path: path.to_owned(),
            checksum: expected_checksum,
            mapping,
            scene,
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn checksum(&self) -> &[u8; 32] {
        &self.checksum
    }

    pub fn bytes(&self) -> &[u8] {
        &self.mapping
    }

    pub fn scene(&self) -> &SceneGraphView<'static> {
        &self.scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn open_verified_retains_a_valid_sgbin_mapping() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("valid.sgbin");
        let document = uiai_engine::ResolvedDocument::new();
        let bytes = document.write_sgbin().unwrap();
        let expected = *blake3::hash(&bytes).as_bytes();
        let mut file = File::create(&path).unwrap();
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let mapping = MmapSgbinHandle::open_verified(&path, expected)
            .unwrap()
            .expect("valid, checksummed SGBIN should map");
        assert_eq!(mapping.bytes(), bytes.as_slice());
        assert_eq!(mapping.checksum(), &expected);
    }

    #[test]
    fn open_verified_returns_none_for_truncated_or_modified_blob() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broken.sgbin");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"SGBN").unwrap();
        file.sync_all().unwrap();
        drop(file);

        assert!(MmapSgbinHandle::open_verified(&path, [0; 32]).unwrap().is_none());
        assert!(!path.exists());

        let valid_path = directory.path().join("one-bit-flip.sgbin");
        let document = uiai_engine::ResolvedDocument::new();
        let mut corrupted = document.write_sgbin().unwrap();
        let expected = *blake3::hash(&corrupted).as_bytes();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0x01;
        fs::write(&valid_path, corrupted).unwrap();

        assert!(
            MmapSgbinHandle::open_verified(&valid_path, expected)
                .unwrap()
                .is_none()
        );
        assert!(!valid_path.exists());
    }
}
