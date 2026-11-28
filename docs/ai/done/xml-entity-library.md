# Use a library for XML references

## Implementation report

Completed 2026-11-28 in `/Users/simon/source/obj` on `main`. Base `afd09aba86`, implementation `ea8c2e63f7`.

The loader helper delegates predefined names and decimal and hexadecimal references to quick-xml 0.42.0. It borrows plain text and expands references once. The helper verifies that each decoded numeric reference is legal in XML 1.0 because quick-xml validates the Unicode scalar but leaves that XML constraint to callers. [Numeric reference API](https://docs.rs/quick-xml/0.42.0/quick_xml/events/struct.BytesRef.html#method.resolve_char_ref)

Workspace formatting, all-target Clippy with warnings denied, 58 workspace tests and two doctests passed using locked, offline dependencies. Coverage includes supplementary characters, valid whitespace references, unknown names, missing terminators, illegal XML controls, surrogates, and code points beyond Unicode. The Musenalm benchmark loads JSON and does not exercise this helper.
