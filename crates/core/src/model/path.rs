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
