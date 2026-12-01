//! Resolve scalar query values from the immutable file snapshot.
use super::predicate::Predicate;
use crate::{Error, Literal, MetadataField, Record, ingestion::FileHit, model::ScalarKey};
use std::{borrow::Cow, path::Path, sync::Arc, time::SystemTime};

/// Collection context shared by catalog selection and residual scan workers.
pub(super) struct Metadata {
    pub name: Option<Arc<str>>,
    pub root: Option<Arc<Path>>,
}

impl Metadata {
    pub fn collection(&self) -> Literal<'_> {
        self.name
            .as_deref()
            .map_or(Literal::Null, |s| Literal::String(s.into()))
    }

    pub(super) fn value<'a>(&'a self, field: MetadataField, hit: &FileHit<'a>) -> Literal<'a> {
        use MetadataField::*;
        match field {
            RecordCollection => self.collection(),
            RecordId => Literal::String(hit.id.into()),
            RecordOrdinal => hit.ordinal.into(),
            RecordByteStart => hit.range.start.into(),
            RecordByteEnd => hit.range.end.into(),
            RecordByteLength => (hit.range.end - hit.range.start).into(),
            FileSize => hit.version.len.into(),
            FileName => Literal::String(hit.path.file_name().unwrap_or_default().to_string_lossy()),
            FilePath => {
                let text = match crate::ingestion::canonical_key(hit.path) {
                    Cow::Borrowed(p) => self.relative(p).to_string_lossy(),
                    Cow::Owned(p) => Cow::Owned(self.relative(&p).to_string_lossy().into_owned()),
                };
                Literal::String(if cfg!(windows) {
                    Cow::Owned(text.replace('\\', "/"))
                } else {
                    text
                })
            }
            FileModified => time(hit.version.modified),
            FileCreated => hit.version.created.map_or(Literal::Null, time),
        }
    }

    fn relative<'a>(&self, path: &'a Path) -> &'a Path {
        self.root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path)
    }

    pub fn matches(
        &self,
        p: &Predicate<'_>,
        hit: &FileHit<'_>,
        row: &dyn Record,
        scratch: &mut String,
    ) -> Result<bool, Error> {
        if let Some(super::term::BoundValue::Timestamp(ns)) = p.literal() {
            let time = match p.left_meta {
                Some(MetadataField::FileModified) => Some(hit.version.modified),
                Some(MetadataField::FileCreated) => hit.version.created,
                _ => unreachable!("bound file timestamp"),
            };
            return Ok(time.is_some_and(|t| p.comparison.matches_order(nanos(t).cmp(ns))));
        }
        let left = p.left_meta.map(|f| self.value(f, hit));
        let right = p.right_meta.map(|f| self.value(f, hit));
        p.matches_rows(
            left.as_ref().map_or(row, |v| v as &dyn Record),
            right.as_ref().map_or(row, |v| v as &dyn Record),
            scratch,
        )
    }

    pub(super) fn sort_keys(
        &self,
        sorts: &[crate::Sort],
        hit: &FileHit<'_>,
    ) -> Result<Box<[Option<ScalarKey>]>, Error> {
        sorts
            .iter()
            .map(|sort| self.key(sort.path.metadata().expect("metadata sort key"), hit))
            .collect()
    }
    pub fn key(&self, field: MetadataField, hit: &FileHit<'_>) -> Result<Option<ScalarKey>, Error> {
        let value = self.value(field, hit);
        if value == Literal::Null {
            Ok(None)
        } else {
            ScalarKey::from_value(&value).map(Some)
        }
    }
}

fn time(t: SystemTime) -> Literal<'static> {
    Literal::Number(nanos(t).to_string().into())
}

fn nanos(t: SystemTime) -> i128 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}
