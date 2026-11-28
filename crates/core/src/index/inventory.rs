use std::{collections::BTreeSet, ops::Bound::Unbounded};

use crate::{Error, diagnostics::IndexInventory, model::ScalarKey, storage::Store};

use super::{Dictionaries, Index};

impl Index {
    pub(crate) fn inventory(&self) -> Result<IndexInventory, Error> {
        let mut inventory = IndexInventory {
            info: self.info.clone(),
            distinct_keys: 0,
            posting_memberships: 0,
            payload_bytes: 0,
        };
        match &self.data {
            Dictionaries::Field(stores) => tally(&mut inventory, stores, field_key_bytes)?,
            Dictionaries::Text { segments, .. } => {
                let mut keys = BTreeSet::new();
                for segment in segments {
                    segment.visit(|key, slots| {
                        keys.insert(key);
                        inventory.posting_memberships += slots.len();
                        inventory.payload_bytes += 8 + slots.serialized_bytes();
                    });
                }
                inventory.distinct_keys = keys.len() as u64;
            }
        }
        Ok(inventory)
    }
}

fn tally<Key: Clone + Ord>(
    inventory: &mut IndexInventory,
    stores: &[Box<dyn Store<Key>>],
    key_bytes: impl Fn(&Key) -> u64,
) -> Result<(), Error> {
    let mut distinct_keys = BTreeSet::new();
    for store in stores {
        for entry in store.range((Unbounded, Unbounded))? {
            let entry = entry?;
            inventory.posting_memberships += entry.slots.len();
            inventory.payload_bytes += key_bytes(&entry.key) + entry.slots.serialized_bytes();
            distinct_keys.insert(entry.key);
        }
    }
    inventory.distinct_keys = distinct_keys.len() as u64;
    Ok(())
}

fn field_key_bytes(key: &ScalarKey) -> u64 {
    // Count one byte for the variant and the logical bytes of its payload.
    1 + match key {
        ScalarKey::Bool(_) => 1,
        ScalarKey::Number(number) => number.payload_bytes(),
        ScalarKey::String(text) => text.len() as u64,
        _ => 0,
    }
}
