use std::ops::Bound::Unbounded;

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
            Dictionaries::Text(stores) => tally(&mut inventory, stores, |_| 8)?,
        }
        Ok(inventory)
    }
}

fn tally<Key: Clone>(
    inventory: &mut IndexInventory,
    stores: &[Box<dyn Store<Key>>],
    key_bytes: impl Fn(&Key) -> u64,
) -> Result<(), Error> {
    for store in stores {
        for entry in store.range((Unbounded, Unbounded))? {
            let entry = entry?;
            inventory.distinct_keys += 1;
            inventory.posting_memberships += entry.slots.len();
            inventory.payload_bytes += key_bytes(&entry.key) + entry.slots.serialized_bytes();
        }
    }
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
