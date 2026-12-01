# Task: FTS Regex Search (HIR-to-Bigram/Unigram Pre-Filter) & Inline Case-Insensitive FTS

- **Task ID:** `fts-regex`
- **Target Integration Branch:** `integration/fts-regex`
- **Target Integration Worktree:** `../obj-integration-fts-regex`
- **Base Revision:** `a841784933` (`main`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

`obj-core` currently supports inline literal full-text leaves (`"herz" && "lunge"`, `"herz" || "lunge"`, `!("herz")`, combinable with any filter), backed by the per-segment `BigramIndex` (folded adjacent + skip-1 byte bigrams AND exact Unicode scalar unigrams). Two gaps remain:

1. **Inline case-insensitive literal FTS:** Quoted leaves in filter syntax (`"herz"`) are currently always case-sensitive; users need `"herz":i` / `"herz":insensitive` (and `'herz':i` / `'herz':insensitive`) directly inside boolean expressions.
2. **Whole-record FTS regex search:** Users cannot run regular-expression full-text searches (`/Goethe|Schiller/i && year >= 1800`, `/18[0-4][0-9]/`, `/Lieb(e|es|ling)/`). Without pre-filtering, regex queries would scan all 148,486 Musenalm files (~80–120 ms). Following the FilteredRE2 / **`fff` (`fff.nvim` `bigram_filter.rs`)** / `../objekte/crates/core/src/query/regex.rs` architecture, we parse the regex HIR via `regex-syntax` into a necessary Boolean condition tree (`All` / `Any` / `Literal`) evaluated over our existing `BigramIndex` — pruning candidates in RAM before running the compiled regex only on surviving records.

**Zero on-disk index format changes** are required: the existing `BigramIndex` (`Gram::Adjacent`, `Gram::SkipOne`, and exact Unicode scalar unigrams) already contains everything needed.

---

## 2. Approved Dependencies

Approved by user (pinned exact versions in `crates/core/Cargo.toml`):
- `regex` — linear-time finite-automaton regex matcher (no catastrophic backtracking).
- `regex-syntax` — exposes `ParserBuilder`, `Hir`, `HirKind`, and `hir::literal::Extractor` (already a transitive dependency of `regex`).

---

## 3. Architecture & Detailed Design

### Step 1: Inline Case-Insensitive FTS & Regex AST/Syntax (`query/mod.rs`, `parser.rs`, `term.rs`)

1. **Inline case-insensitive literal FTS (`"herz":i` / `"herz":insensitive`)**:
   - In `Parser::atom()` (`crates/core/src/query/parser.rs`), after parsing a quoted string leaf `"..."` or `'...'`:
     - Check for an optional trailing `:i` or `:insensitive` (case-insensitive keyword after `:`, no whitespace before `:`).
     - If present → `Term::Fts { needle, case: CaseSensitivity::Insensitive }`.
     - If absent → `Term::Fts { needle, case: CaseSensitivity::Sensitive }` (unchanged).
     - Unknown `:suffix` on a quoted FTS leaf → `Error::FilterSyntax`.
   - Composes automatically with `&&`, `||`, `!(...)`, and field predicates (e.g., `"herz":i && "lunge":insensitive && year >= 1800`).

2. **Whole-record FTS regex AST (`Term::FtsRegex`)**:
   ```rust
   /// Regular-expression flags for whole-record FTS regex terms.
   #[derive(serde::Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
   #[serde(default)]
   pub struct RegexFlags {
       pub case_insensitive: bool,
       pub multi_line: bool,
       pub dot_matches_new_line: bool,
   }

   pub enum Term<'a> {
       // ... existing variants ...
       FtsRegex {
           pattern: String,
           flags: RegexFlags,
       },
   }
   ```
   - **Parser syntax:** `/pattern/[ims]*` (e.g., `/Goethe|Schiller/i`, `/^180[0-9]$/m`), plus optional `:i` / `:insensitive` suffix as an alias for the `i` flag if convenient.
   - Inside `/.../`, `\/` unescapes to `/`; all other regex escapes (`\d`, `\w`, `\s`, `\\`, `\b`, `\u{...}`) pass through verbatim.
   - `//` remains a line comment (since an empty regex is invalid anyway: `/` immediately followed by `/` is always a comment).
   - Composes automatically with `&&`, `||`, `!(...)`, literal FTS, field filters, and `SORT BY`.
   - Whole-record scope only (field-level regex is out of scope for now).

### Step 2: Bounded Regex Compilation & HIR Pre-Filter (`crates/core/src/query/regex.rs`)

Create `crates/core/src/query/regex.rs` combining the FilteredRE2 / `fff` (`bigram_filter.rs`) literal-obligation approach with `obj`'s **folded adjacent + skip-1 bigrams AND exact Unicode scalar unigrams**:

1. **Safety bounds** (Tiger Style — protect against untrusted regex DoS):
   - `MAX_PATTERN_BYTES = 4 * 1024`
   - `MAX_NESTING = 128`
   - `COMPILED_SIZE_LIMIT = 8 * 1024 * 1024`
   - `DFA_SIZE_LIMIT = 2 * 1024 * 1024`
   - `EXTRACTION_NODE_LIMIT = 64`
   - `EXTRACTION_ALTERNATIVE_LIMIT = 16`
   - `EXTRACTION_LITERAL_LIMIT = 256`

2. **Necessary condition tree (`RegexCondition`)**:
   ```rust
   /// Necessary record-level index condition implied by a regex: every match satisfies it.
   /// False positives are allowed (verified later); false negatives are forbidden.
   pub(crate) enum RegexCondition {
       /// Required literal substring: folded adjacent/skip-1 bigrams and (when case-sensitive) exact scalars.
       Literal {
           folded_grams: Vec<Gram>,
           exact_codepoints: Vec<u32>,
       },
       /// Single skip-1 folded bigram extracted across a 1-char wildcard between two literals (e.g. `a.b`).
       SkipGram(Gram),
       /// Conjunction of necessary conditions (bitmap intersection).
       All(Vec<Self>),
       /// Disjunction of necessary conditions (bitmap union; any unconstrained branch lifts the whole OR to None).
       Any(Vec<Self>),
   }
   ```

3. **HIR lowering rules (`RegexCondition::from_hir`)**:
   - Compile HIR with the exact same `unicode(true)`, `case_insensitive`, `multi_line`, `dot_matches_new_line` flags as the `RegexBuilder`.
   - `HirKind::Empty | HirKind::Look(_)` → `None` (no literal obligation).
   - `HirKind::Literal(bytes)` → UTF-8 text; extract `folded_grams = bigram::query_keys(&fold(s))` AND `exact_codepoints = bigram::query_codepoints(s)`.
     - **Soundness note on inline `(?i)`:** `regex_syntax` resolves `(?i)` during HIR construction by lowering case-insensitive letters into `HirKind::Class` (e.g. `(?i)a` → `Class('A' | 'a')`), so any surviving `HirKind::Literal` node in the HIR is exact case-sensitive — making `exact_codepoints` sound even when `(?i)` is active elsewhere! (We verify this invariant with explicit unit tests including Unicode `ß` / `İ` / `ſ`.)
   - `HirKind::Class(_)` → run `regex_syntax::hir::literal::Extractor` capped at `EXTRACTION_ALTERNATIVE_LIMIT = 16`.
     - If `1..=16` valid UTF-8 alternatives exist (e.g., `[äöü]`, `(?i)a` → `['A', 'a']`), emit `Any(parts)` where each 1-char branch still produces an `exact_codepoints` unigram condition!
     - If > 16 alternatives (e.g., `.`, `\w`, `[a-z]`), return `None`.
   - `HirKind::Repetition(rep)` → if `rep.min > 0`, recurse on `&rep.sub`; if `rep.min == 0` (`*`, `?`, `{0,n}`), return `None`.
   - `HirKind::Capture(cap)` → recurse on `&cap.sub`.
   - `HirKind::Concat(parts)` →
     - First check for small cross-boundary expansions using `Extractor` (e.g. `ab(c|d)` → `Any(["abc", "abd"])`, capturing cross-boundary bigrams `"bc"`/`"bd"` as well as `"ab"`).
     - Also check for `[Literal(left), <any 1-ASCII-byte wildcard>, Literal(right)]` where `left` ends with an ASCII char `l` and `right` starts with an ASCII char `r` → emit `SkipGram(Gram::SkipOne([l.to_ascii_lowercase(), r.to_ascii_lowercase()]))`! (Handles `/18.8/` or `/a.b/` with zero extra index cost!)
     - Combine all non-`None` child conditions into `All(useful)`.
   - `HirKind::Alternation(parts)` → every branch must return `Some(cond)`; if ANY branch is `None` (unconstrained), return `None`. Otherwise `Any(branches)`.

4. **Shared `CompiledRegex`**:
   - Holds `matcher: Arc<Regex>`, `condition: Option<RegexCondition>`, and `has_anchors: bool` (whether the HIR contains `Look::Start*` / `Look::End*` — used for safe raw-bytes fast rejection).
   - Compiled once per query and shared via `Arc` across all parallel scan workers.

### Step 3: Index Preparation & Segment Candidate Lookup (`storage/text.rs`, `plan.rs`)

- Extend `TextSource` with `TextSource::Regex(&'a RegexCondition)`.
- In `TextIndex::prepare`:
  - If `compiled.condition()` is `Some(cond)` → `Ok(Prepared::Text { index: self, source: TextSource::Regex(cond), verify: true, .. })`.
  - If `None` (e.g., `/^.+$/`, `/\d+/`) → `Err(ScanReason::UnsupportedComparison)` (graceful fallback to full scan — 100% recall, zero false negatives!).
- In `TextIndex::lookup`:
  - `Literal { folded_grams, exact_codepoints }` → `store.candidates(folded_grams, exact_codepoints, input)`.
  - `SkipGram(gram)` → `store.candidates(&[gram], &[], input)`.
  - `All(parts)` → intersect sequentially, threading the shrinking `Slots` as `input` (short-circuiting on empty).
  - `Any(parts)` → union each branch (intersected with outer `input` when present).
- Always sets `verify: true`.

### Step 4: Resident & File-Backed Verification (`query/text.rs`, `file_filter.rs`, `helpers/scan.rs`, `loader-json/src/scan.rs`)

1. **In-memory `Collection<R>`**:
   - Walk `Event::Text(s)` and `Event::Number(n)` spans (same scalar boundaries as literal FTS — regex never matches across two JSON fields or JSON punctuation) and return `true` on the first `matcher.is_match(span)`.
2. **File-backed `FileCollection<L>` & `JsonLoader`**:
   - Generalize `TextFinder` (or add `TextMatcher::Literal(TextFinder) | TextMatcher::Regex(Arc<Regex>)`) in `helpers/scan.rs` and `ScanQuery::evaluate_with_text`.
   - In `crates/loader-json/src/scan.rs`:
     - Walk decoded strings and raw numbers via `SonicRecord` (reusing duplicate-key shadowing logic).
     - Sound raw-bytes fast rejection: if `row.unescaped_raw()` is valid UTF-8 AND `!compiled.has_anchors` AND `!matcher.is_match(raw_str)`, reject immediately without walking the JSON object! (When anchors like `^`/`$` are present, skip raw rejection and walk each scalar directly so `^` and `$` match scalar boundaries accurately.)

### Step 5: CLI & TUI Wiring (`crates/cli/`)
- Inline `"herz":i`, `"herz":insensitive`, and `/pattern/[ims]` work automatically in `[QUERY]`, `--query-file`, and the TUI Filter bar.
- Optional CLI flag `--regex <PATTERN>` (mutually exclusive with `--fts`, combinable with `[QUERY]`, respecting `-s` / `-i`).

---

## 4. Recommended Commit Sequence

1. **Commit 1:** Inline `"herz":i` / `"herz":insensitive` literal FTS parser support + tests.
2. **Commit 2:** Add pinned `regex` and `regex-syntax` to `crates/core/Cargo.toml`, implement `crates/core/src/query/regex.rs` (bounded compilation + HIR `RegexCondition` extraction including exact scalars & skip-1 bigrams) + thorough HIR extraction unit tests.
3. **Commit 3:** Wire `Term::FtsRegex`, `/pattern/[ims]` parser syntax, `TextIndex` candidate lookup, `Collection` + `FileCollection` + `JsonLoader` verification, CLI `--regex`, and Musenalm regex benchmarks + full validation.

---

## 5. Validation & Acceptance Criteria

- `cargo test --workspace --all-targets` passes, including tests verifying:
  - `"herz":i && "lunge":insensitive`, `"Goethe":i || "Schiller":i`, `!("lied":i)`, combined with field filters.
  - Exact parity between pre-filtered regex execution and brute-force reference evaluation across:
    - Anchors: `/^Goethe$/`, `/^1808/`, `/buch$/` (verifying raw-bytes fast reject is skipped safely!)
    - Alternations: `/Goethe|Schiller/`, `/Goethe|.*/` (unconstrained fallback)
    - Character classes & Unicode: `/18[0-4][0-9]/`, `/[äöü]/`, `/[^x]+/`, `/Straße/i`
    - Repetitions & groups: `/a+b/`, `/a*b/`, `/a{2,4}b/`, `/(foo)?bar/`, `/Lieb(e|es|ling)/`
    - Skip-1 wildcards: `/18.8/`, `/a.b/`
    - Inline flags: `/(?i)goethe/`, `/goethe/i`, `/^foo/m`, `/a.b/s`
    - Escaped slashes & JSON escapes: `/https:\/\/.*gnd/`, matching `\u00fc` decoded as `ü`
    - Boolean composition: `/Goethe/ && /Schiller/`, `/Goethe/ || /Wien/`, `!( /Lied/ )`, `/Almanach/ && year >= 1800`
    - Invalid regex syntax and oversized/deeply-nested regex rejection.
  - Candidate pruning verification on Musenalm: confirm `/Goethe|Schiller/` and `/180[0-9]/` prune >95% of records before scanning.

## Implementation report

Completed on 2026-12-01 on `integration/fts-regex`, based on merged main `2eab484a53`. The integration worktree is `/home/simon/source/obj-integration-fts-regex` and is retained for merge review. There were no subordinate worktrees.

- `6efbc148ba` implements inline case-insensitive quoted leaves.
- `60ac36e400` implements bounded regex compilation, HIR-derived posting conditions and scalar verification in resident and file-backed collections. It pins regex 1.13.1 and regex-syntax 0.8.11. The verifier is shared across file scan workers. Existing field and text indexes retain their wire formats.
- `64ed7558c9` adds the CLI regex flag, TUI integration, and the two full-fixture benchmark cases.

Regex leaves accept the trailing flags `i`, `m`, and `s`. Quoted literal leaves accept either case-insensitive suffix. Both forms compose with Boolean filters and sorting. The verifier visits each decoded string or number independently and respects JSON duplicate-key shadowing. Skip-one byte postings are used when a middle character is guaranteed to consume one ASCII byte. An unrestricted Unicode dot can consume multiple bytes, so it uses the remaining mandatory conditions. Raw JSON rejection is disabled for all positional assertions, including word boundaries.

### Validation

On Linux x86_64 with Rust 1.100.0, `cargo test --workspace --all-targets --offline` passed 297 tests. `cargo test --workspace --doc --offline` passed five doctests. `cargo clippy --workspace --all-targets --offline -- -D warnings`, the core no-default-features check, formatting and diff checks passed. CLI invocation checks covered a positional filter with `--regex -i`, case-sensitive flag matching, and two queries through `--query-file -`.

The release benchmark command was `cargo run --release --locked --offline -p obj-loader-json --example bench_musenalm_json`. The existing 150 cases verified on the base and in each of three final runs. The 150-query pass took 911.13 ms in the baseline run and 888.12, 888.42 and 892.47 ms in the final runs. The additional regex cases ran over all seven collections and 148,486 records. An independent Python traversal searched each decoded string and original numeric spelling and reproduced both match counts.

| Regex | Verified candidates | Matching records | Pruned | Median query time |
| --- | ---: | ---: | ---: | ---: |
| `/Goethe&#124;Schiller/` | 3,646 | 1,684 | 97.54% | 6.70 ms |
| `/180[0-9]/` | 33,024 | 27,975 | 77.76% | 24.70 ms |

The user accepted the measured full-fixture pruning for the numeric query and retained the greater-than-95% target for the author query. The 27,975 genuine numeric matches give an upper bound of 81.16% for candidate pruning with full recall. All revised acceptance criteria passed.

### Review Polish & Expanded Benchmark (`cda1ab205f`)

Follow-up commit `cda1ab205f` fixed a case-insensitive regex pruning regression discovered by expanding the benchmark, and resolved the remaining TigerStyle nits:
- Added `collect_folded_runs` / `uniform_folded_class` in `crates/core/src/query/regex.rs` so case-insensitive words longer than 4 letters (which `regex-syntax` lowers to per-letter `[Gg][Oo]...` classes exceeding the 16-alternative expansion cap) extract folded bigrams directly instead of falling back to 1-char scalar unigrams (`[*] /goethe|schiller/i` dropped from **146,828** candidates / 1.1% pruned to **3,659** candidates / **97.54% pruned**, **7.75 ms**).
- Added compile-time `const _:` and runtime assertions in `regex.rs`, documented `enum Matcher` and added vertical spacing in `helpers/scan.rs`, and wrapped the >100-column error literal in `crates/cli/src/args.rs`.
- Expanded `bench_musenalm_json::regex_bench` with 4 additional independently verified regression cases covering case-insensitive regex, anchored regex (`raw_rejection_safe == false`), inline `:i`/`:insensitive` boolean FTS, and combined regex + indexed field filter:

| Scope | Query | Candidates | Matched | Pruned | Median (3 runs) |
| --- | --- | ---: | ---: | ---: | ---: |
| `*` | `/Goethe&#124;Schiller/` | 3,646 / 148,486 | 1,684 | 97.54% | 6.36 ms |
| `*` | `/goethe&#124;schiller/i` | 3,659 / 148,486 | 1,773 | 97.54% | 7.75 ms |
| `*` | `/^Goethe$/` | 1,261 / 148,486 | 90 | 99.15% | 4.29 ms |
| `*` | `/180[0-9]/` | 33,024 / 148,486 | 27,975 | 77.76% | 24.78 ms |
| `*` | `"goethe":i && "wien":insensitive` | 283 / 148,486 | 11 | 99.81% | 1.77 ms |
| `entries` | `/Almanach/ && year >= 1800 && year < 1850` | 923 / 4,928 | 823 | 81.27% | 0.89 ms |

- Re-verified `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo check -p obj-core --no-default-features`, `cargo test --workspace --all-targets` (**297** tests passed), and `cargo test --workspace --doc` (**5** doctests passed).
