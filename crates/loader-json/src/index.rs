//! `IndexLoader` implementation for [`JsonLoader`] and multi-collection [`JsonIndex`] alias.
use obj_core::{Error, FieldType, FileIndex, IndexLoader, Path as FieldPath, PathStep};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::JsonLoader;

const JSON_LOADER_CONFIG_VERSION: u8 = 6;

const _: () = {
    assert!(JSON_LOADER_CONFIG_VERSION == 6);
};

/// Multi-collection persistent index backed by [`JsonLoader`] collections.
pub type JsonIndex = FileIndex<JsonLoader>;

/// Thread-safe single-writer handle over a [`JsonIndex`].
pub type SharedJsonIndex = obj_core::SharedFileIndex<JsonLoader>;

/// Thread-safe single-writer handle over a JSON [`obj_core::FileCollection`].
pub type SharedJsonCollection = obj_core::SharedFileCollection<JsonLoader>;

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
        append_types(&self.field_types, out);
        append_relations(&self.relations, out);
        append_tags_and_sub_records(&self.root_tags, &self.sub_records, out);
        append_folder_rules(&self.folder_rules, out);
        out.push(self.record_id_mode as u8);
        assert!(out.len() >= 14);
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
        let mut bytes = &config[6..];
        let mut exts = Vec::new();
        for _ in 0..count {
            let len = u32::from_le_bytes(read_array(&mut bytes)?) as usize;
            exts.push(read_text(&mut bytes, len)?);
        }
        let types = decode_types(&mut bytes)?;
        let relations = decode_relations(&mut bytes)?;
        let tags = decode_tags(&mut bytes)?;
        let rules = decode_sub_records(&mut bytes)?;
        let folder_rules = decode_folder_rules(&mut bytes)?;
        let record_id_mode = match read_array(&mut bytes)? {
            [0] => crate::RecordIdMode::RelativePath,
            [1] => crate::RecordIdMode::Filename,
            _ => return Err(config_error()),
        };
        if !bytes.is_empty() {
            return Err(Error::Storage("trailing bytes in JsonLoader config".into()));
        }
        let loader = JsonLoader::new(source_dir)?
            .recursive(recursive)
            .extensions(exts)?
            .field_types(types)?
            .relations(relations)?
            .tags(tags)?
            .sub_records(rules)?
            .folder_rules(folder_rules)?
            .record_id_mode(record_id_mode);
        assert_eq!(loader.extensions.len(), count);
        Ok(loader)
    }
}

fn append_string(text: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&(text.len() as u64).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}
fn append_tags(tags: &[String], out: &mut Vec<u8>) {
    out.extend_from_slice(&(tags.len() as u64).to_le_bytes());
    for name in tags {
        append_string(name, out);
    }
}
fn append_sub_records(rules: &[crate::SubRecordRule], out: &mut Vec<u8>) {
    out.extend_from_slice(&(rules.len() as u64).to_le_bytes());
    for rule in rules {
        append_string(&rule.field, out);
        out.push(u8::from(rule.id_field.is_some()));
        if let Some(key) = &rule.id_field {
            append_string(key, out);
        }
        append_tags(&rule.tags, out);
    }
}
pub(super) fn append_tags_and_sub_records(
    tags: &[String],
    rules: &[crate::SubRecordRule],
    out: &mut Vec<u8>,
) {
    append_tags(tags, out);
    append_sub_records(rules, out);
}
pub(super) fn append_folder_rules(rules: &[crate::FolderRule], out: &mut Vec<u8>) {
    out.extend_from_slice(&(rules.len() as u64).to_le_bytes());
    for rule in rules {
        append_string(&rule.path, out);
        append_tags(&rule.tags, out);
        append_sub_records(&rule.sub_records, out);
    }
}
fn decode_string(bytes: &mut &[u8]) -> Result<String, Error> {
    let len = read_len(bytes)?;
    Ok(read_text(bytes, len)?.to_owned())
}
fn decode_tags(bytes: &mut &[u8]) -> Result<Vec<String>, Error> {
    let count = read_len(bytes)?;
    if count > obj_core::TAGS_PER_RECORD_MAX {
        return Err(config_error());
    }
    (0..count).map(|_| decode_string(bytes)).collect()
}
fn decode_sub_records(bytes: &mut &[u8]) -> Result<Vec<crate::SubRecordRule>, Error> {
    let rule_count = read_len(bytes)?;
    if rule_count > crate::SUB_RECORDS_MAX {
        return Err(config_error());
    }
    let mut rules = Vec::with_capacity(rule_count);
    for _ in 0..rule_count {
        let field = decode_string(bytes)?;
        let id_field = match read_array(bytes)? {
            [0] => None,
            [1] => Some(decode_string(bytes)?),
            _ => return Err(config_error()),
        };
        rules.push(crate::SubRecordRule {
            field,
            id_field,
            tags: decode_tags(bytes)?,
        });
    }
    Ok(rules)
}
fn decode_folder_rules(bytes: &mut &[u8]) -> Result<Vec<crate::FolderRule>, Error> {
    let count = read_len(bytes)?;
    if count > crate::FOLDER_RULES_MAX {
        return Err(config_error());
    }
    let mut rules = Vec::with_capacity(count);
    for _ in 0..count {
        let path = decode_string(bytes)?;
        let tags = decode_tags(bytes)?;
        let sub_records = decode_sub_records(bytes)?;
        rules.push(crate::FolderRule {
            path,
            tags,
            sub_records,
        });
    }
    Ok(rules)
}

/// Shared deterministic encoding for config v6 and the per-collection schema fingerprint.
pub(super) fn append_types(types: &BTreeMap<FieldPath, FieldType>, out: &mut Vec<u8>) {
    out.extend_from_slice(&(types.len() as u64).to_le_bytes());
    for (path, ty) in types {
        append_path(path, out);
        out.push(*ty as u8);
    }
}

fn read_array<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    Ok(*bytes
        .split_off(..N)
        .and_then(|b| b.as_array())
        .ok_or_else(config_error)?)
}

fn read_len(bytes: &mut &[u8]) -> Result<usize, Error> {
    usize::try_from(u64::from_le_bytes(read_array(bytes)?)).map_err(|_| config_error())
}

fn read_text<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a str, Error> {
    std::str::from_utf8(bytes.split_off(..len).ok_or_else(config_error)?)
        .map_err(|_| config_error())
}

fn config_error() -> Error {
    Error::Storage("invalid JSON loader configuration".into())
}

fn decode_types(bytes: &mut &[u8]) -> Result<BTreeMap<FieldPath, FieldType>, Error> {
    let count = read_len(bytes)?;
    let mut types = BTreeMap::new();
    for _ in 0..count {
        let path = decode_path(bytes)?;
        let ty = match read_array(bytes)? {
            [0] => FieldType::Auto,
            [1] => FieldType::Date,
            [2] => FieldType::Time,
            [3] => FieldType::Datetime,
            [4] => FieldType::Ip,
            [5] => FieldType::Id,
            [6] => FieldType::Url,
            [7] => FieldType::Email,
            [8] => FieldType::File,
            [9] => FieldType::Directory,
            _ => return Err(config_error()),
        };
        if types.insert(path, ty).is_some() {
            return Err(config_error());
        }
    }
    Ok(types)
}

fn append_path(path: &FieldPath, out: &mut Vec<u8>) {
    out.extend_from_slice(&(path.0.len() as u64).to_le_bytes());
    for step in &path.0 {
        match step {
            PathStep::Key(name) => {
                out.push(0);
                out.extend_from_slice(&(name.len() as u64).to_le_bytes());
                out.extend_from_slice(name.as_bytes());
            }
            PathStep::Each => out.push(1),
            PathStep::Index(i) => {
                out.push(2);
                out.extend_from_slice(&i.to_le_bytes());
            }
        }
    }
}

fn decode_path(bytes: &mut &[u8]) -> Result<FieldPath, Error> {
    let steps = read_len(bytes)?;
    let mut path = Vec::new();
    for _ in 0..steps {
        path.push(match read_array(bytes)? {
            [0] => {
                let len = read_len(bytes)?;
                PathStep::Key(read_text(bytes, len)?.into())
            }
            [1] => PathStep::Each,
            [2] => PathStep::Index(u32::from_le_bytes(read_array(bytes)?)),
            _ => return Err(config_error()),
        });
    }
    Ok(FieldPath(path))
}

pub(super) fn append_relations(relations: &BTreeMap<FieldPath, String>, out: &mut Vec<u8>) {
    out.extend_from_slice(&(relations.len() as u64).to_le_bytes());
    for (path, name) in relations {
        append_path(path, out);
        out.extend_from_slice(&(name.len() as u64).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
    }
}

fn decode_relations(bytes: &mut &[u8]) -> Result<BTreeMap<FieldPath, String>, Error> {
    let count = read_len(bytes)?;
    let mut relations = BTreeMap::new();
    for _ in 0..count {
        let path = decode_path(bytes)?;
        let len = read_len(bytes)?;
        let name = read_text(bytes, len)?;
        if name.is_empty() || relations.insert(path, name.into()).is_some() {
            return Err(config_error());
        }
    }
    Ok(relations)
}
