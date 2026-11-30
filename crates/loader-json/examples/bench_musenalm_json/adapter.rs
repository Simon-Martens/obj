//! Manifest operations that need a field-specific text transform or a second sort key.
use obj_core::{
    CaseSensitivity, Error, FileDelivery, FileResult,
    helpers::{TextFinder, scan_bytes},
    ingestion::FileHit,
};
use serde_json::Value;
use std::time::{Duration, SystemTime};

pub fn document(payload: Option<&[u8]>) -> Result<Value, Error> {
    let bytes = payload.ok_or_else(|| Error::Reader("expected record bytes".into()))?;
    obj_core::helpers::json_from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))
}

/// Prototype predicates that still need a field transform or a catalog metadata check.
pub enum Filter {
    Metadata(fn(&FileHit<'_>) -> bool),
    Text {
        field: &'static str,
        needle: &'static str,
        folded: Option<Box<TextFinder>>,
        scratch: String,
    },
}

impl Filter {
    pub fn for_case(id: &str) -> Result<Option<Self>, Error> {
        let (field, needle) = match id {
            "Q109" => return Ok(Some(Self::Metadata(|h| h.version.len >= 4096))),
            "Q111" => return Ok(Some(Self::Metadata(|h| h.range.start == 0))),
            "Q119" => {
                return Ok(Some(Self::Metadata(|h| {
                    h.version.modified >= SystemTime::UNIX_EPOCH + Duration::from_secs(1767225600)
                })));
            }
            "Q124" => return Ok(Some(Self::Metadata(|h| h.version.created.is_none()))),
            "Q149" => {
                return Ok(Some(Self::Metadata(|h| {
                    h.path.parent().is_some_and(|p| p.ends_with("data/series"))
                })));
            }
            "Q063" => ("name", "leipzig"),
            "Q067" | "Q070" => ("name", "goethe"),
            "Q072" => ("preferred_title", "taschenbuch"),
            "Q077" => ("preferred_title", "frühling"),
            _ => return Ok(None),
        };
        let folded = (id == "Q070")
            .then(|| TextFinder::new(needle, CaseSensitivity::Insensitive).map(Box::new))
            .transpose()?;
        Ok(Some(Self::Text {
            field,
            needle,
            folded,
            scratch: String::new(),
        }))
    }

    pub fn delivery(&self) -> FileDelivery {
        match self {
            Self::Metadata(_) => FileDelivery::Locator,
            Self::Text { .. } => FileDelivery::Bytes,
        }
    }

    pub fn accepts(&mut self, r: &FileResult<'_, '_>) -> Result<bool, Error> {
        match self {
            Self::Metadata(test) => Ok(test(&r.hit)),
            Self::Text {
                field,
                needle,
                folded,
                scratch,
            } => {
                let row = document(r.payload)?;
                let Some(text) = row[*field].as_str() else {
                    return Ok(false);
                };
                match folded {
                    Some(finder) => scan_bytes(finder, text.as_bytes(), scratch),
                    None => Ok(text.to_lowercase().contains(*needle)),
                }
            }
        }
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
