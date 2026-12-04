//! Resolve scalar query values from the immutable file snapshot.
use super::predicate::Predicate;
use super::term::BoundValue;
use crate::{
    Comparison, Error, Literal, MetadataField, Record,
    ingestion::FileHit,
    model::{NumberKey, ScalarKey},
};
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

    pub(super) fn value<'a>(&'a self, field: MetadataField, hit: &'a FileHit<'a>) -> Literal<'a> {
        assert!(hit.range.end >= hit.range.start);
        use MetadataField::*;
        match field {
            RecordCollection => self.collection(),
            RecordTags => {
                Literal::Array(hit.tags.iter().map(|t| Literal::String(t.into())).collect())
            }
            RecordRaw => Literal::Bool(hit.is_raw_fallback),
            RecordId => Literal::String(hit.id.into()),
            RecordOrdinal => hit.ordinal.into(),
            RecordByteStart => hit.range.start.into(),
            RecordByteEnd => hit.range.end.into(),
            RecordByteLength => (hit.range.end - hit.range.start).into(),
            FileSize => hit.version.len.into(),
            FileName => Literal::String(hit.path.file_name().unwrap_or_default().to_string_lossy()),
            FilePath => self.path_literal(&hit.path),
            FileModified => time(hit.version.modified),
            FileCreated => hit.version.created.map_or(Literal::Null, time),
        }
    }

    fn path_literal<'a>(&self, path: &'a Path) -> Literal<'a> {
        let text = match crate::ingestion::canonical_key(path) {
            Cow::Borrowed(p) => self.relative(p).to_string_lossy(),
            Cow::Owned(p) => Cow::Owned(self.relative(&p).to_string_lossy().into_owned()),
        };
        Literal::String(if cfg!(windows) {
            Cow::Owned(text.replace('\\', "/"))
        } else {
            text
        })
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
        assert!(p.left_meta.is_some() || p.right_meta.is_some());
        assert!(hit.range.end >= hit.range.start);
        if let Some(matched) = self.match_fast_literal(p, hit) {
            return Ok(matched);
        }
        let tags = TagListRecord(hit.tags);
        let value = |field: Option<MetadataField>| {
            field
                .filter(|&f| f != MetadataField::RecordTags)
                .map(|f| self.value(f, hit))
        };
        let left = value(p.left_meta);
        let right = value(p.right_meta);
        let side = |field| {
            if field == Some(MetadataField::RecordTags) {
                &tags as &dyn Record
            } else {
                row
            }
        };
        p.matches_rows(
            left.as_ref()
                .map_or(side(p.left_meta), |v| v as &dyn Record),
            right
                .as_ref()
                .map_or(side(p.right_meta), |v| v as &dyn Record),
            scratch,
        )
    }

    /// Zero-allocation comparison path for numeric and timestamp catalog literals.
    fn match_fast_literal(&self, p: &Predicate<'_>, hit: &FileHit<'_>) -> Option<bool> {
        if p.modifier.is_some() {
            return None;
        }
        let left_meta = p.left_meta?;
        let lit = p.literal()?;
        if left_meta == MetadataField::RecordRaw
            && let BoundValue::Bool(b) = lit
        {
            return Some(
                !p.comparison.is_contains()
                    && p.comparison.matches_order(hit.is_raw_fallback.cmp(b)),
            );
        }
        if left_meta.is_timestamp() && !matches!(lit, BoundValue::Null) {
            let time = match left_meta {
                MetadataField::FileModified => Some(hit.version.modified),
                MetadataField::FileCreated => hit.version.created,
                _ => unreachable!(),
            };
            return Some(time.is_some_and(|t| {
                lit.domain_match(
                    crate::Event::Datetime(crate::DatetimeKey::from_system_time(t)),
                    p.comparison,
                ) == Some(true)
            }));
        }
        let value = integer_value(left_meta, hit)?;
        Some(match lit {
            BoundValue::Number(right) if !p.comparison.is_contains() => p
                .comparison
                .matches_order(NumberKey::cmp_u64_with(value, right)),
            BoundValue::Null => p.comparison == Comparison::Ne,
            _ => false,
        })
    }

    pub(super) fn sort_keys(
        &self,
        sorts: &[crate::Sort],
        hit: &FileHit<'_>,
    ) -> Result<Box<[Option<ScalarKey>]>, Error> {
        assert!(!sorts.is_empty());
        assert!(hit.range.end >= hit.range.start);
        sorts
            .iter()
            .map(|sort| self.key(sort.path.metadata().expect("metadata sort key"), hit))
            .collect()
    }

    pub fn key(&self, field: MetadataField, hit: &FileHit<'_>) -> Result<Option<ScalarKey>, Error> {
        assert!(hit.range.end >= hit.range.start);
        if let Some(value) = integer_value(field, hit) {
            return Ok(Some(ScalarKey::Number(NumberKey::from_u64(value))));
        }
        match field {
            MetadataField::FileModified => Ok(Some(ScalarKey::Number(NumberKey::from_i128(
                nanos(hit.version.modified),
            )))),
            MetadataField::FileCreated => Ok(hit
                .version
                .created
                .map(|t| ScalarKey::Number(NumberKey::from_i128(nanos(t))))),
            _ => {
                let value = self.value(field, hit);
                if value == Literal::Null {
                    Ok(None)
                } else {
                    ScalarKey::from_value(&value).map(Some)
                }
            }
        }
    }
}

/// Extract integer catalog fields directly without intermediate string formatting.
fn integer_value(field: MetadataField, hit: &FileHit<'_>) -> Option<u64> {
    assert!(hit.range.end >= hit.range.start);
    match field {
        MetadataField::RecordOrdinal => Some(hit.ordinal),
        MetadataField::RecordByteStart => Some(hit.range.start),
        MetadataField::RecordByteEnd => Some(hit.range.end),
        MetadataField::RecordByteLength => Some(hit.range.end - hit.range.start),
        MetadataField::FileSize => Some(hit.version.len),
        _ => None,
    }
}

fn time(t: SystemTime) -> Literal<'static> {
    Literal::Number(nanos(t).to_string().into())
}

fn nanos(t: SystemTime) -> i128 {
    crate::DatetimeKey::from_system_time(t).0
}

/// Streams row tag names through the same array visitor used for structured fields.
pub(crate) struct TagListRecord<'a>(pub(crate) crate::RecordTags<'a>);
impl Record for TagListRecord<'_> {
    fn read(&self, emit: &mut crate::Visitor<'_>) -> Result<(), Error> {
        if emit(crate::Event::Array)?.is_continue() {
            for name in self.0 {
                if emit(crate::Event::Element(&name))?.is_break() {
                    break;
                }
            }
        }
        Ok(())
    }
}
