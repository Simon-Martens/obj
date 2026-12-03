//! Lexical path normalization, relative-path computation/resolution, and safe collection subdirs.
use std::{
    borrow::Cow,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use super::persist_codec::fnv1a_64;
use crate::Error;

const MAX_SLUG_BYTES: usize = 32;

const _: () = {
    assert!(MAX_SLUG_BYTES > 0);
    assert!(MAX_SLUG_BYTES <= 64);
};

/// Lexically collapse `.` and `..` components without touching the filesystem or following symlinks.
/// Required because `std::path::absolute` intentionally preserves `..` components.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    assert!(out.pop());
                    normal_depth -= 1;
                } else if !has_root {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => {
                out.push(part);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    assert!(!out.as_os_str().is_empty());
    out
}

/// Normalize `path` to a lexically clean absolute path without dereferencing symlinks.
pub(crate) fn normalize_absolute(path: &Path) -> Result<PathBuf, Error> {
    assert!(!path.as_os_str().is_empty());
    let abs = std::path::absolute(path)?;
    let norm = normalize_lexical(&abs);
    assert!(norm.is_absolute());
    Ok(norm)
}

/// Normalize a caller-supplied metadata root once, including a relative workspace directory.
pub(super) fn metadata_root(path: &Path) -> Arc<Path> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    normalize_absolute(path)
        .unwrap_or_else(|_| path.to_owned())
        .into()
}

/// Compute the shortest relative path from already-normalized absolute `from_norm` to `target`.
pub(crate) fn compute_relative_from_normalized(
    from_norm: &Path,
    target: &Path,
) -> Result<PathBuf, Error> {
    relative_path_cow(from_norm, target).map(Cow::into_owned)
}

/// Borrow clean nested paths directly from the target.
pub(crate) fn relative_path_cow<'a>(
    from_norm: &Path,
    target: &'a Path,
) -> Result<Cow<'a, Path>, Error> {
    assert!(from_norm.is_absolute());
    if let Ok(stripped) = target.strip_prefix(from_norm)
        && !needs_lexical_cleanup(stripped)
    {
        // Path equality ignores redundant separators and interior dots. Hash canonical bytes
        // so equivalent spellings find the same packed route after a cache is reopened.
        let bytes = stripped.as_os_str().as_encoded_bytes();
        let sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
        return Ok(if bytes.is_empty() {
            Cow::Borrowed(Path::new("."))
        } else if bytes
            .split(|&b| sep(b))
            .any(|part| part.is_empty() || part == b".")
            || cfg!(windows) && bytes.contains(&b'/')
        {
            Cow::Owned(stripped.components().collect())
        } else {
            Cow::Borrowed(stripped)
        });
    }
    let target_norm = normalize_absolute(target)?;
    diff_normalized_paths(from_norm, &target_norm).map(Cow::Owned)
}

/// Compute the shortest relative path from `from_dir` to `target`.
#[cfg(test)]
pub(crate) fn compute_relative_path(from_dir: &Path, target: &Path) -> Result<PathBuf, Error> {
    let from_norm = normalize_absolute(from_dir)?;
    let target_norm = normalize_absolute(target)?;
    diff_normalized_paths(&from_norm, &target_norm)
}

fn diff_normalized_paths(from_norm: &Path, target_norm: &Path) -> Result<PathBuf, Error> {
    assert!(from_norm.is_absolute() && target_norm.is_absolute());
    let from_comps: Vec<Component<'_>> = from_norm.components().collect();
    let target_comps: Vec<Component<'_>> = target_norm.components().collect();
    let mut common = 0usize;
    while common < from_comps.len()
        && common < target_comps.len()
        && from_comps[common] == target_comps[common]
    {
        common += 1;
    }
    if common == 0 {
        return Err(Error::Storage(format!(
            "cannot compute relative path across roots: {} -> {}",
            from_norm.display(),
            target_norm.display()
        )));
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &target_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    assert!(!rel.as_os_str().is_empty());
    Ok(rel)
}

pub(crate) fn needs_lexical_cleanup(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
}

/// Return `path` borrowed when already lexically clean, or an owned lexically normalized path.
pub(crate) fn canonical_key(path: &Path) -> Cow<'_, Path> {
    if needs_lexical_cleanup(path) {
        Cow::Owned(normalize_lexical(path))
    } else {
        Cow::Borrowed(path)
    }
}

/// Resolve `stored` against already-normalized absolute `base_norm`, avoiding extra allocation
/// when `stored` is a clean relative path without `.` or `..`.
pub(crate) fn resolve_relative_from_normalized(base_norm: &Path, stored: &Path) -> Arc<Path> {
    resolve_relative_buf(base_norm, stored).into()
}

pub(crate) fn resolve_relative_buf(base_norm: &Path, stored: &Path) -> PathBuf {
    assert!(base_norm.is_absolute());
    let joined = if stored == Path::new(".") || stored.as_os_str().is_empty() {
        base_norm.to_path_buf()
    } else if !stored.is_absolute() && !needs_lexical_cleanup(stored) {
        let mut path =
            PathBuf::with_capacity(base_norm.as_os_str().len() + 1 + stored.as_os_str().len());
        path.push(base_norm);
        path.push(stored);
        path
    } else {
        normalize_lexical(&base_norm.join(stored))
    };
    assert!(joined.is_absolute());
    joined
}

/// Resolve a stored relative path against `base_dir` and lexically normalize `.` and `..`.
pub(crate) fn resolve_relative_path(base_dir: &Path, stored: &Path) -> PathBuf {
    assert!(!base_dir.as_os_str().is_empty());
    let out = normalize_lexical(&base_dir.join(stored));
    assert!(!out.as_os_str().is_empty());
    out
}

/// Derive a deterministic, filesystem-safe, case-insensitively collision-free subdirectory name
/// for logical collection `name` under `collections/`.
///
/// Pure lowercase ASCII identifiers (`[a-z0-9_-]+`, not `.`/`..`, not ending in `_<16hex>`) map
/// directly for readable layouts; uppercase, non-ASCII, or punctuation names get a lowercase
/// sanitized slug plus a deterministic 16-hex FNV-1a suffix so `"Entries"` and `"entries"` never
/// collide on macOS APFS or Windows NTFS.
pub(crate) fn safe_collection_subdir(name: &str) -> String {
    assert!(!name.is_empty());
    let direct_safe = name != "."
        && name != ".."
        && !looks_like_hashed_subdir(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if direct_safe {
        return name.to_owned();
    }
    let mut slug = String::with_capacity(name.len().min(MAX_SLUG_BYTES));
    for ch in name.chars() {
        if slug.len() >= MAX_SLUG_BYTES {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('_');
        }
    }
    let trimmed = slug.trim_matches('_');
    let prefix = if trimmed.is_empty() { "col" } else { trimmed };
    let hash = fnv1a_64(name.as_bytes());
    let subdir = format!("{prefix}_{hash:016x}");
    assert!(is_valid_subdir_component(&subdir));
    subdir
}

fn looks_like_hashed_subdir(name: &str) -> bool {
    let Some((_, tail)) = name.rsplit_once('_') else {
        return false;
    };
    tail.len() == 16 && tail.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Verify a `subdir` loaded from `index.bin` is a single safe directory component (no traversal).
pub(crate) fn is_valid_subdir_component(subdir: &str) -> bool {
    if subdir.is_empty() || subdir == "." || subdir == ".." {
        return false;
    }
    let mut comps = Path::new(subdir).components();
    matches!(comps.next(), Some(Component::Normal(s)) if s == OsStr::new(subdir))
        && comps.next().is_none()
}
