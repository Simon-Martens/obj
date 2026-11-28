# Use a library for HTML character references

## Implementation report

Completed 2026-11-28 directly on `main` in `/Users/simon/source/obj`. Base `dcf86f5637`, implementation `b103fb892b`.

The HTML text and attribute helpers now call the corresponding htmlize functions. The dependency is pinned to 1.1.0 with the `unescape` feature. The implementation removes the local HTML parser and its 2,237-line table. The source guide points readers to the helper. [Library documentation](https://docs.rs/htmlize/1.1.0/htmlize/)

Workspace formatting and all-target Clippy with warnings denied passed. The locked, offline workspace suite passed all 58 tests and both doctests. The decoder tests exercise borrowed output, multi-character entities, numeric replacements, single-pass decoding and semicolonless references in both HTML contexts. The Musenalm benchmark uses JSON input and does not call the HTML helpers.
