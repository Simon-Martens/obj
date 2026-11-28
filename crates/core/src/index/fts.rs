use std::{borrow::Cow, io};

use serde_json::Value;

use crate::{
    query::text::{Needle, folded_chars, spans},
    storage::{Slots, Store, Writer},
};

use super::bigram;

pub(super) fn insert(store: &mut impl Writer<u64>, record: &Value, slot: u32) -> io::Result<()> {
    for span in spans(record) {
        for key in bigram::keys(folded_chars(span)) {
            store.insert(key, slot)?;
        }
    }
    Ok(())
}

pub(super) fn probe<'index>(
    store: &'index dyn Store<u64>,
    needle: &Needle<'_>,
) -> io::Result<Cow<'index, Slots>> {
    let (first, grams) = needle
        .grams()
        .split_first()
        .expect("text access requires at least one bigram");
    let Some(mut slots) = store.get(first)? else {
        return Ok(Cow::Owned(Slots::default()));
    };
    for gram in grams {
        let Some(members) = store.get(gram)? else {
            return Ok(Cow::Owned(Slots::default()));
        };
        slots.to_mut().intersect(&members);
        if slots.is_empty() {
            break;
        }
    }
    Ok(slots)
}
