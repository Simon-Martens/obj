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

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mut out = String::new();
        for step in &self.0 {
            match step {
                PathStep::Key(k)
                    if !k.is_empty()
                        && k.chars()
                            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) =>
                {
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.push_str(k);
                }
                PathStep::Key(k) => {
                    out.push('[');
                    out.push_str(&serde_json::to_string(k).unwrap());
                    out.push(']');
                }
                other => {
                    if out.is_empty() {
                        out.push_str("@root");
                    }
                    match other {
                        PathStep::Each => out.push_str("[*]"),
                        PathStep::Index(i) => out.push_str(&format!("[{i}]")),
                        _ => unreachable!(),
                    }
                }
            }
        }
        f.write_str(if out.is_empty() { "@root" } else { &out })
    }
}
