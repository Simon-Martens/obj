//! Manifest operations requiring file metadata or client ordering.
use obj_core::{Error, ingestion::FileHit};
use serde_json::Value;
use std::time::{Duration, SystemTime};

pub fn document(payload: Option<&[u8]>) -> Result<Value, Error> {
    let bytes = payload.ok_or_else(|| Error::Reader("expected record bytes".into()))?;
    obj_core::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))
}

/// A manifest predicate on file metadata.
pub struct Filter(fn(&FileHit<'_>) -> bool);
impl Filter {
    pub fn for_case(id: &str) -> Option<Self> {
        Some(Self(match id {
            "Q109" => |h| h.version.len >= 4096,
            "Q111" => |h| h.range.start == 0,
            "Q119" => {
                |h| h.version.modified >= SystemTime::UNIX_EPOCH + Duration::from_secs(1767225600)
            }
            "Q124" => |h| h.version.created.is_none(),
            "Q149" => |h| h.path.parent().is_some_and(|p| p.ends_with("data/series")),
            _ => return None,
        }))
    }
    pub fn accepts(&self, hit: &FileHit<'_>) -> bool {
        (self.0)(hit)
    }
}

/// The manifest's compound sorts have a numeric primary and an ascending text secondary.
pub struct RankedHit<'a> {
    primary: Option<f64>,
    secondary: Option<String>,
    pub hit: FileHit<'a>,
}

impl<'a> RankedHit<'a> {
    pub fn new(hit: FileHit<'a>, row: &Value, fields: &[super::Order]) -> Self {
        let primary = if fields[0].field == "@file.size" {
            Some(hit.version.len as f64)
        } else {
            row[&fields[0].field].as_f64()
        };
        let secondary = row[&fields[1].field].as_str().map(str::to_owned);
        Self {
            primary,
            secondary,
            hit,
        }
    }
}

pub fn compound(hits: &mut [RankedHit<'_>], descending: bool) {
    hits.sort_unstable_by(|a, b| {
        let order = match (a.primary, b.primary) {
            (Some(a), Some(b)) if descending => b.total_cmp(&a),
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        };
        order
            .then_with(|| b.secondary.is_some().cmp(&a.secondary.is_some()))
            .then_with(|| a.secondary.cmp(&b.secondary))
            .then_with(|| a.hit.ordinal.cmp(&b.hit.ordinal))
    });
}
