use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use obj_core::{BuildOptions, Collection, Settings};
use serde_json::{Value, json};

const NAMES: [&str; 7] = [
    "agents", "contents", "entries", "items", "pages", "places", "series",
];

/// All decoded records and their fixture-only identities.
pub(crate) struct Fixture {
    pub(crate) collections: Vec<Input>,
    bytes: u64,
    digest: Digest,
}

/// The input order is the lexical filename stem order within a collection.
pub(crate) struct Input {
    pub(crate) name: &'static str,
    pub(crate) stems: Vec<String>,
    pub(crate) records: Vec<Value>,
}

impl Fixture {
    pub(crate) fn load(root: &Path, max_records: usize) -> Result<Self, Box<dyn Error>> {
        let mut fixture = Self {
            collections: Vec::new(),
            bytes: 0,
            digest: Digest::new(),
        };
        for name in NAMES {
            let files = sorted_files(&root.join(name))?;
            let mut input = Input {
                name,
                stems: Vec::new(),
                records: Vec::new(),
            };
            for (stem, path) in files.into_iter().take(max_records) {
                let bytes = fs::read(&path)?;
                let record = obj_core::helpers::json_from_slice(&bytes)
                    .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
                fixture.bytes += bytes.len() as u64;
                fixture.digest.frame(name.as_bytes());
                fixture.digest.frame(stem.as_bytes());
                fixture.digest.frame(&bytes);
                input.stems.push(stem);
                input.records.push(record);
            }
            fixture.collections.push(input);
        }
        Ok(fixture)
    }

    pub(crate) fn build(
        &self,
        settings: Vec<Settings>,
        options: BuildOptions,
    ) -> Result<Vec<Collection<'_, serde_json::Value>>, obj_core::Error> {
        assert_eq!(self.collections.len(), settings.len());
        self.collections
            .iter()
            .zip(settings)
            .map(|(input, settings)| {
                Collection::build_with_options(&input.records, settings, options)
            })
            .collect()
    }

    pub(crate) fn identity(&self) -> Value {
        let counts = self
            .collections
            .iter()
            .map(|input| (input.name.to_owned(), json!(input.stems.len())))
            .collect::<serde_json::Map<_, _>>();
        json!({
            "records": self.collections.iter().map(|input| input.stems.len()).sum::<usize>(),
            "collections": counts,
            "source_bytes": self.bytes,
            "fnv1a64": self.digest.hex(),
        })
    }
}

fn sorted_files(directory: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(io::Error::other(format!(
                "expected a JSON file at {}",
                path.display()
            )));
        }
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| io::Error::other(format!("invalid filename at {}", path.display())))?;
        files.push((stem.to_owned(), path));
    }
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// A stable, non-cryptographic checksum for corpus bytes and ordered result identities.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Digest(u64);

impl Digest {
    pub(crate) fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    pub(crate) fn frame(&mut self, bytes: &[u8]) {
        self.word(bytes.len() as u64);
        self.update(bytes);
    }

    pub(crate) fn word(&mut self, word: u64) {
        self.update(&word.to_le_bytes());
    }

    pub(crate) fn hex(self) -> String {
        format!("{:016x}", self.0)
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}
