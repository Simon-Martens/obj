//! `IndexLoader` implementation for [`JsonLoader`] and multi-collection [`JsonIndex`] alias.
use obj_core::{Error, FileIndex, IndexLoader};
use std::path::{Path, PathBuf};

use crate::JsonLoader;

const JSON_LOADER_CONFIG_VERSION: u8 = 1;

const _: () = {
    assert!(JSON_LOADER_CONFIG_VERSION == 1);
};

/// Multi-collection persistent index backed by [`JsonLoader`] collections.
pub type JsonIndex = FileIndex<JsonLoader>;

impl IndexLoader for JsonLoader {
    fn source_dir(&self) -> &Path {
        assert!(!self.directory.as_os_str().is_empty());
        &self.directory
    }

    fn encode_config(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.push(JSON_LOADER_CONFIG_VERSION);
        out.push(u8::from(self.recursive));
        let count = u32::try_from(self.extensions.len())
            .map_err(|_| Error::Storage("too many JsonLoader extensions".into()))?;
        out.extend_from_slice(&count.to_le_bytes());
        for ext in &self.extensions {
            let text = ext
                .to_str()
                .ok_or_else(|| Error::Storage("non-UTF-8 JsonLoader extension".into()))?;
            let len = u32::try_from(text.len())
                .map_err(|_| Error::Storage("JsonLoader extension exceeds u32".into()))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        assert!(out.len() >= 6);
        Ok(())
    }

    fn decode_config(source_dir: PathBuf, config: &[u8]) -> Result<Self, Error> {
        if config.len() < 6 {
            return Err(Error::Storage("truncated JsonLoader config".into()));
        }
        if config[0] != JSON_LOADER_CONFIG_VERSION {
            return Err(Error::Storage(
                "unsupported JsonLoader config version".into(),
            ));
        }
        let recursive = match config[1] {
            0 => false,
            1 => true,
            _ => {
                return Err(Error::Storage(
                    "invalid recursive flag in JsonLoader config".into(),
                ));
            }
        };
        let count = u32::from_le_bytes(config[2..6].try_into().unwrap()) as usize;
        let mut pos = 6usize;
        let mut exts = Vec::with_capacity(count);
        for _ in 0..count {
            let end_len = pos
                .checked_add(4)
                .filter(|&e| e <= config.len())
                .ok_or_else(|| Error::Storage("truncated extension length".into()))?;
            let len = u32::from_le_bytes(config[pos..end_len].try_into().unwrap()) as usize;
            pos = end_len;
            let end_str = pos
                .checked_add(len)
                .filter(|&e| e <= config.len())
                .ok_or_else(|| Error::Storage("truncated extension string".into()))?;
            let ext = std::str::from_utf8(&config[pos..end_str]).map_err(|_| {
                Error::Storage("invalid UTF-8 extension in JsonLoader config".into())
            })?;
            exts.push(ext);
            pos = end_str;
        }
        if pos != config.len() {
            return Err(Error::Storage("trailing bytes in JsonLoader config".into()));
        }
        let loader = JsonLoader::new(source_dir)?
            .recursive(recursive)
            .extensions(exts)?;
        assert_eq!(loader.extensions.len(), count);
        Ok(loader)
    }
}
