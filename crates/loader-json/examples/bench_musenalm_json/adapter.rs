//! Prototype-only operations performed on locators after native query selection.
use obj_core::{Error, ingestion::FileHit};
use serde_json::Value;
use std::{
    fs,
    time::{Duration, SystemTime},
};

pub fn document(hit: &FileHit<'_>) -> Result<Value, Error> {
    obj_core::helpers::json_from_slice(&fs::read(hit.path)?)
        .map_err(|e| Error::Reader(e.to_string()))
}

pub fn accepts(id: &str, hit: &FileHit<'_>) -> Result<bool, Error> {
    Ok(match id {
        "Q064" => document(hit)?["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("Leip")),
        "Q109" => hit.version.expect("versioned benchmark build").len >= 4096,
        "Q111" => hit.range.start == 0,
        "Q119" => {
            hit.version.expect("versioned benchmark build").modified
                >= SystemTime::UNIX_EPOCH + Duration::from_secs(1767225600)
        }
        "Q124" => match fs::metadata(hit.path)?.created() {
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => true,
            Err(e) => return Err(e.into()),
        },
        "Q125" => hit
            .path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|s| s == "pages"),
        "Q149" => hit
            .path
            .parent()
            .is_some_and(|p| p.ends_with("data/series")),
        "Q063" | "Q067" | "Q070" | "Q072" | "Q077" => {
            let (field, needle) = match id {
                "Q063" => ("name", "leipzig"),
                "Q067" | "Q070" => ("name", "goethe"),
                "Q072" => ("preferred_title", "taschenbuch"),
                _ => ("preferred_title", "frühling"),
            };
            document(hit)?[field]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains(needle))
        }
        "Q150" => hit
            .path
            .ancestors()
            .nth(3)
            .is_some_and(|root| root.is_dir()),
        _ => true,
    })
}

/// The only compound orders in the fixed manifest have a numeric primary and a text secondary.
pub fn compound<'a>(
    hits: Vec<FileHit<'a>>,
    fields: &[super::Order],
) -> Result<Vec<FileHit<'a>>, Error> {
    let mut keys = Vec::with_capacity(hits.len());
    for hit in hits {
        let row = document(&hit)?;
        let primary = if fields[0].field == "@file.size" {
            Some(hit.version.expect("versioned benchmark build").len as f64)
        } else {
            row[&fields[0].field].as_f64()
        };
        let secondary = row[&fields[1].field].as_str().map(str::to_owned);
        keys.push((primary, secondary, hit));
    }
    keys.sort_by(|(a, s, h), (b, t, k)| {
        let order = match (a, b) {
            (Some(a), Some(b)) if fields[0].descending => b.total_cmp(a),
            (Some(a), Some(b)) => a.total_cmp(b),
            _ => b.is_some().cmp(&a.is_some()),
        };
        order
            .then_with(|| t.is_some().cmp(&s.is_some()))
            .then_with(|| s.cmp(t))
            .then_with(|| h.ordinal.cmp(&k.ordinal))
    });
    Ok(keys.into_iter().map(|(_, _, h)| h).collect())
}
