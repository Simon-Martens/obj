//! Follow a compiled unique rule to each non-null scalar occurrence and its concrete path.
use super::{
    content, content_json,
    plan::{EnumKey, ExtractStep},
    scalar::scalar_key,
    *,
};
use crate::{Error, Event, Path, PathStep, Record};
use std::ops::ControlFlow::{self, Break, Continue};

pub(super) type KeyVisitor<'a> = dyn FnMut(&Path, EnumKey) -> ControlFlow<()> + 'a;

pub(super) fn visit(
    record: &dyn Record,
    steps: &[ExtractStep],
    strict: bool,
    path: &mut Path,
    emit: &mut KeyVisitor<'_>,
) -> Result<ControlFlow<()>, Error> {
    let mut result = Continue(());
    let mut index = 0u32;
    record.read(&mut |event| {
        match (steps.split_first(), event) {
            (None, Event::Null) => {}
            (None, e) => {
                if let Some(key) = scalar_key(e)? {
                    let key = match key {
                        EnumKey::Scalar(k) if !strict => EnumKey::Scalar(k.into_sort_key()),
                        k => k,
                    };
                    result = emit(path, key);
                }
            }
            (Some((ExtractStep::Key(_), _)), Event::Object)
            | (Some((ExtractStep::Each, _)), Event::Array) => return Ok(Continue(())),
            (Some((ExtractStep::Key(name), rest)), Event::Field(k, child)) => {
                if k != name {
                    return Ok(Continue(()));
                }
                path.0.push(PathStep::Key(name.clone()));
                result = visit(child, rest, strict, path, emit)?;
                path.0.pop();
            }
            (Some((ExtractStep::Each, rest)), Event::Element(child)) => {
                path.0.push(PathStep::Index(index));
                result = visit(child, rest, strict, path, emit)?;
                path.0.pop();
                index = index.checked_add(1).ok_or(Error::InvalidRecordRange)?;
                return Ok(result);
            }
            (
                Some((
                    ExtractStep::Content {
                        encoding,
                        media_type,
                    },
                    rest,
                )),
                e,
            ) => {
                debug_assert_eq!(*media_type, ContentMediaType::ApplicationJson);
                if !matches!(e, Event::Relation { .. })
                    && let Some(text) = e.string_text()
                    && let Ok(bytes) = content::bytes(text, *encoding)
                    && let Ok(value) = content_json::parse_json_value(&bytes)
                {
                    result = visit(&value, rest, strict, path, emit)?;
                }
            }
            _ => {}
        }
        Ok(Break(()))
    })?;
    Ok(result)
}
