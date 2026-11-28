use std::{borrow::Cow, io};

use serde_json::Value;

use crate::{
    query::text::{Needle, folded_chars, spans},
    storage::{Slots, Store, Writer},
};

pub(super) fn insert(store: &mut impl Writer<u64>, record: &Value, slot: u32) -> io::Result<()> {
    for span in spans(record) {
        for pair in pairs(folded_chars(span)) {
            store.insert(pair, slot)?;
        }
    }
    Ok(())
}

pub(super) fn probe<'index>(
    store: &'index dyn Store<u64>,
    needle: &Needle<'_>,
) -> io::Result<Cow<'index, Slots>> {
    let mut grams = pairs(needle.folded().chars());
    let first = grams
        .next()
        .expect("text access requires at least one bigram");
    let Some(mut slots) = store.get(&first)? else {
        return Ok(Cow::Owned(Slots::default()));
    };
    for gram in grams {
        let Some(members) = store.get(&gram)? else {
            return Ok(Cow::Owned(Slots::default()));
        };
        slots.to_mut().intersect(&members);
        if slots.is_empty() {
            break;
        }
    }
    Ok(slots)
}

fn pairs(scalars: impl Iterator<Item = char>) -> impl Iterator<Item = u64> {
    let mut previous = None;
    scalars.filter_map(move |scalar| {
        // A Unicode scalar fits in 21 bits. Each span starts with no preceding scalar.
        previous
            .replace(scalar)
            .map(|left| (u64::from(left) << 21) | u64::from(scalar))
    })
}
