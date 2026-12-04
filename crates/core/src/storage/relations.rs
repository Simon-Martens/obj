use crate::Error;

/// Per-segment intern table mapping target collection names to dense local `u32` IDs.
///
/// Immutable once wrapped in `Arc` at segment seal. An empty table allocates zero bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RelationTargets {
    names: Vec<Box<str>>,
}

impl RelationTargets {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn names(&self) -> &[Box<str>] {
        &self.names
    }

    /// Return the local `u32` ID for `collection`, interning it if absent.
    /// Rejects empty collection names via assertion.
    pub(crate) fn intern(&mut self, collection: &str) -> Result<u32, Error> {
        assert!(!collection.is_empty());
        if let Some(id) = self.lookup(collection) {
            return Ok(id);
        }
        let id = u32::try_from(self.names.len())
            .map_err(|_| Error::Storage("segment relation target count exceeds u32".into()))?;
        self.names.push(collection.into());
        assert_eq!(self.names[id as usize].as_ref(), collection);
        Ok(id)
    }

    /// Look up the local `u32` ID for `collection` without allocating.
    pub(crate) fn lookup(&self, collection: &str) -> Option<u32> {
        let found = self
            .names
            .iter()
            .position(|n| n.as_ref() == collection)
            .map(|pos| pos as u32);
        debug_assert!(found.is_none_or(|id| self.names[id as usize].as_ref() == collection));
        found
    }

    /// Resolve a stored `u32` target ID back to its collection name.
    pub(crate) fn name(&self, target: u32) -> &str {
        assert!((target as usize) < self.names.len());
        let name = &self.names[target as usize];
        assert!(!name.is_empty());
        name
    }

    /// Drop target IDs added after `len` during rollback.
    #[cfg(feature = "file-ingestion")]
    pub(crate) fn truncate(&mut self, len: usize) {
        assert!(len <= self.names.len());
        self.names.truncate(len);
    }
}

#[cfg(test)]
#[path = "relations.test.rs"]
mod tests;
