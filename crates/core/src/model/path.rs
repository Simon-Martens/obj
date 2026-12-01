/// A path is a sequence of literal property names and explicit array steps.
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct Path(pub Vec<PathStep>);

/// A single traversal step. An array step selects immediate elements in order.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum PathStep {
    Key(String),
    Each,
    Index(u32),
}

impl Path {
    /// Visit matching values in source order. An empty path selects the root.
    pub fn visit(
        &self,
        record: &dyn crate::Record,
        mut emit: impl FnMut(&dyn crate::Record) -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        super::record::select(record, &self.0, &mut false, &mut emit)
    }
}
