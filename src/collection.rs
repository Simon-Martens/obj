use serde_json::Value;

use crate::{Error, Path};

/// The fields to index and whether to build a whole-record text index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub fields: Vec<Path>,
    pub auto_fts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fields: Vec::new(),
            auto_fts: true,
        }
    }
}

/// An immutable collection borrowing decoded records in input order.
pub struct Collection<'records> {
    pub(crate) records: &'records [Value],
}

impl<'records> Collection<'records> {
    /// Build a collection over the caller's decoded JSON values.
    pub fn build(records: &'records [Value], settings: Settings) -> Result<Self, Error> {
        if settings.auto_fts || !settings.fields.is_empty() {
            return Err(Error::IndexesUnavailable);
        }
        Ok(Self { records })
    }
}
