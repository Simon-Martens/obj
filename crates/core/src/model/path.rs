/// A sequence of literal property names and explicit array steps addressing values in a [`Record`](crate::Record).
///
/// An empty `Path` (`Path::root()`) addresses the record root (`@root`).
#[derive(serde::Deserialize, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct Path(
    /// Ordered traversal steps from the record root.
    pub Vec<PathStep>,
);

/// A single traversal step inside a [`Path`].
///
/// Array steps select immediate elements in source order; object keys match exact property names.
#[derive(serde::Deserialize, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum PathStep {
    /// Select an object property by exact UTF-8 key name.
    Key(String),
    /// Select every immediate element of an array (`[*]`).
    Each,
    /// Select a single zero-based element of an array (`[index]`).
    Index(u32),
}

impl Path {
    /// Empty path selecting the record root (`@root`).
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// Single top-level literal property key (does not parse dots or brackets).
    pub fn field(name: impl Into<String>) -> Self {
        Self(vec![PathStep::Key(name.into())])
    }

    /// Sequence of literal property keys (e.g. `Path::from_keys(["contributors", "type"])`).
    pub fn from_keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(keys.into_iter().map(|k| PathStep::Key(k.into())).collect())
    }

    /// Parse query path syntax such as `"contributors[*].type"` or `"data[\"@context\"]"`.
    pub fn parse(input: &str) -> Result<Self, crate::Error> {
        input.parse()
    }

    /// Append a literal property key step.
    pub fn key(mut self, name: impl Into<String>) -> Self {
        self.0.push(PathStep::Key(name.into()));
        self
    }

    /// Append a wildcard array element step (`[*]`).
    pub fn each(mut self) -> Self {
        self.0.push(PathStep::Each);
        self
    }

    /// Append a fixed array index step (`[index]`).
    pub fn index(mut self, index: u32) -> Self {
        self.0.push(PathStep::Index(index));
        self
    }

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
                    write_quoted_key(k, &mut out);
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

/// Append a bracket key's quoted spelling directly to the formatted path.
fn write_quoted_key(key: &str, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for ch in key.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0'..='\u{1f}' => write!(out, "\\u{:04x}", ch as u32).expect("String write"),
            _ => out.push(ch),
        }
    }
    out.push('"');
}
