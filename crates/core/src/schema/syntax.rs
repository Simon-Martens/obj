use std::{
    collections::HashMap,
    net::Ipv6Addr,
    path::{Path, PathBuf},
};

use super::{FS_STAT_CACHE_MAX, SYNTAX_VALUE_BYTES_MAX, ViolationKind};

pub(super) fn validate_url(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > SYNTAX_VALUE_BYTES_MAX {
        return Err("invalid URL length");
    }
    let bytes = value.as_bytes();
    for (offset, &byte) in bytes.iter().enumerate() {
        if byte.is_ascii_control() || byte.is_ascii_whitespace() {
            return Err("whitespace or control character");
        }
        if byte == b'%'
            && !bytes
                .get(offset + 1..offset + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        {
            return Err("invalid percent escape");
        }
    }
    let (scheme, rest) = value.split_once(':').ok_or("missing scheme")?;
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    {
        return Err("invalid scheme");
    }
    if let Some(rest) = rest.strip_prefix("//") {
        let authority = rest.split(['/', '?', '#']).next().unwrap();
        if authority.is_empty() && scheme.eq_ignore_ascii_case("file") && rest.starts_with('/') {
            return Ok(());
        }
        return validate_authority(authority);
    }
    if rest.is_empty()
        || ["http", "https", "ftp", "ws", "wss"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return Err("missing scheme-specific address");
    }
    Ok(())
}

fn validate_authority(authority: &str) -> Result<(), &'static str> {
    let host = authority.rsplit('@').next().unwrap();
    let port = if let Some(literal) = host.strip_prefix('[') {
        let (ip, suffix) = literal.split_once(']').ok_or("unclosed IPv6 address")?;
        ip.parse::<Ipv6Addr>().map_err(|_| "invalid IPv6 address")?;
        if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or("invalid host")?)
        }
    } else {
        let (host, port) = host
            .rsplit_once(':')
            .map_or((host, None), |(h, p)| (h, Some(p)));
        if host.is_empty()
            || host.starts_with(['.', '-'])
            || host.contains("..")
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~%".contains(&b))
        {
            return Err("invalid host");
        }
        port
    };
    if let Some(port) = port
        && (!port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err())
    {
        return Err("invalid port");
    }
    Ok(())
}

pub(super) fn validate_email(value: &str) -> Result<(), &'static str> {
    if value.len() > 254 {
        return Err("address too long");
    }
    let (local, domain) = value.split_once('@').ok_or("missing @")?;
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~.".contains(&b))
    {
        return Err("invalid local part");
    }
    let (_, tld) = domain.rsplit_once('.').ok_or("missing top-level domain")?;
    if tld.len() < 2 || tld.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid top-level domain");
    }
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid domain label");
        }
    }
    Ok(())
}

pub(super) fn validate_path_syntax(value: &str, directory: bool) -> Result<(), &'static str> {
    if value.trim().is_empty()
        || value.len() > SYNTAX_VALUE_BYTES_MAX
        || value.bytes().any(|b| b.is_ascii_control())
    {
        return Err("invalid path");
    }
    if !directory && (value.ends_with(['/', '\\']) || matches!(value, "." | "..")) {
        return Err("expected a file path");
    }
    Ok(())
}

/// Result shared across file and directory checks for the same path.
#[derive(Clone)]
enum FsStatus {
    File,
    Directory,
    Other,
    NotFound,
    IoError(String),
}

/// Execution-local metadata cache. Probes beyond the capacity bypass insertion.
#[derive(Default)]
pub(crate) struct FsStatCache {
    pub(super) base_dir: Option<PathBuf>,
    #[cfg(feature = "file-ingestion")]
    shared: Option<std::sync::Arc<std::sync::Mutex<FsStatCache>>>,
    entries: HashMap<Box<str>, FsStatus>,
    pub(super) stats_performed: u64,
}

impl FsStatCache {
    pub(super) fn new(base_dir: Option<PathBuf>) -> Self {
        Self {
            base_dir,
            ..Self::default()
        }
    }

    #[cfg(feature = "file-ingestion")]
    pub(crate) fn worker(shared: std::sync::Arc<std::sync::Mutex<Self>>) -> Self {
        debug_assert!(shared.lock().expect("stat cache poisoned").shared.is_none());
        Self {
            shared: Some(shared),
            ..Self::default()
        }
    }

    fn lookup(&mut self, value: &str) -> FsStatus {
        if let Some(status) = self.entries.get(value) {
            return status.clone();
        }
        debug_assert!(self.entries.len() <= FS_STAT_CACHE_MAX);
        #[cfg(feature = "file-ingestion")]
        if let Some(shared) = &self.shared {
            let mut shared = shared.lock().expect("stat cache poisoned");
            let status = shared.lookup(value);
            if shared.entries.len() < FS_STAT_CACHE_MAX && self.entries.len() < FS_STAT_CACHE_MAX {
                self.entries.insert(value.into(), status.clone());
            }
            return status;
        }
        let path = self.base_dir.as_ref().map(|base| base.join(value));
        let status = match std::fs::metadata(path.as_deref().unwrap_or(Path::new(value))) {
            Ok(meta) if meta.is_file() => FsStatus::File,
            Ok(meta) if meta.is_dir() => FsStatus::Directory,
            Ok(_) => FsStatus::Other,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FsStatus::NotFound,
            Err(e) => FsStatus::IoError(e.to_string()),
        };
        self.stats_performed += 1;
        if self.entries.len() < FS_STAT_CACHE_MAX {
            self.entries.insert(value.into(), status.clone());
        }
        debug_assert!(self.entries.len() <= FS_STAT_CACHE_MAX);
        status
    }

    pub(super) fn check(&mut self, value: &str, directory: bool) -> Option<ViolationKind> {
        let status = self.lookup(value);
        let expected = if directory { "directory" } else { "file" };
        let actual = match status {
            FsStatus::File => "file",
            FsStatus::Directory => "directory",
            FsStatus::Other => "other",
            FsStatus::NotFound => return Some(ViolationKind::PathNotFound),
            FsStatus::IoError(message) => return Some(ViolationKind::PathIoError { message }),
        };
        (expected != actual).then(|| ViolationKind::PathWrongKind {
            expected: expected.into(),
            actual: actual.into(),
        })
    }
}

#[cfg(test)]
#[path = "syntax.test.rs"]
mod tests;
