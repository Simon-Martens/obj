# Task: `crates/cli` (`obj` CLI, JSON Settings, Interactive TUI & Visual Preview)

- **Task ID:** `cli-tui`
- **Target Integration Branch:** `integration/cli-tui`
- **Target Integration Worktree:** `../obj-integration-cli-tui`
- **Status:** Planned (awaiting explicit authorization to begin implementation)

---

## 1. Mission & Design Principles

Build a new workspace crate at `crates/cli` (package `obj-cli`, binary `obj`) on top of `obj-core` and `obj-loader-json` that serves two goals:

1. **Complete, scriptable CLI** for querying, indexing, caching, refreshing, compacting, and diagnosing single- and multi-collection JSON datasets — configured via lightweight JSON settings files (no JSON Schema).
2. **Beautiful, intuitive, performance-transparent TUI (`obj --tui`)** that feels like a real desktop explorer in the terminal, so the user can interactively explore real datasets (small up to 1,000,000+ files) and **directly feel what is fast and what is slow for a future GUI**, with live indexing progress, FTS + filter + `ASC`/`DESC` search, case-sensitivity switching, files/records/detail views, and rich diagnostic telemetry.
3. **Model-inspectable visual TUI preview pipeline** so the implementing agent can render pixel-accurate true-color PNG screenshots (plus plain-text grid dumps) of every TUI screen, overlay, theme, and terminal size, visually inspect them directly, and iterate on spacing, typography, contrast, and usability until the TUI looks genuinely polished.

### Strict Scope Guardrails

- **No JSON Schema** loading, validation, or schema-driven indexing.
- **No new `:functions` or `:modifiers`** (no `:lower`, `:length`, `:exists`, `:each`, `:string`, etc.), no regex FTS mode, no cross-collection `@relations`/`@backlinks`, no multi-key comma-separated sort.
- **Support 100% of current `obj-core` filter syntax**, extended with `SORT BY <path> [ASC|DESC]` parsed directly by `obj-core::Query::parse` (and `Query::parse_with`).
- **TigerStyle discipline** ([docs/human/TIGER_STYLE.md](../../human/TIGER_STYLE.md) and [docs/human/coding_style.md](../../human/coding_style.md)):
  - Comment all structs, gotchas, and non-obvious places.
  - Modularize `crates/cli/src/` cleanly by subsystem.
  - Keep functions focused (≤ ~70 lines), assert key invariants/bounds, and place all tests in separate `*.test.rs` files.
  - Keep production LOC lean and avoid `objekte`'s accumulated UI/schema/relation bloat.

---

## 2. Approved Dependencies & Workspace Changes

Update workspace [Cargo.toml](../../../Cargo.toml):

```toml
[workspace]
members = ["crates/core", "crates/loader-json", "crates/cli"]
resolver = "3"
```

Create `crates/cli/Cargo.toml` (package `obj-cli`, binary `obj`):

| Dependency | Purpose | Feature Gating |
|---|---|---|
| `obj-core` (`path = "../core"`, `features = ["file-ingestion"]`) | Query engine, `FileCollection`, `FileIndex`, `LiveBuild`, diagnostics | always |
| `obj-loader-json` (`path = "../loader-json"`) | `JsonLoader`, `JsonIndex` | always |
| `tokio` (`=1.54.1`, `features = ["rt-multi-thread", "sync", "signal"]`) | Async execution, live build watch subscriptions, Ctrl+C signal | always |
| `serde` (`=1.0.229`, `features = ["derive"]`) | JSON settings file deserialization & structured output | always |
| `serde_json` (`=1.0.154`, `features = ["arbitrary_precision"]`) | Settings parsing, JSON formatting, record tree inspection | always |
| `unicode-casefold` (`=0.2.0`) | Case-insensitive match snippet extraction & highlighting in TUI | always (already in workspace) |
| `clap` (`4.5`, `features = ["derive"]`) | CLI argument parsing, validation, help text | always |
| `ratatui` (`0.30`, `default-features = false`, `features = ["crossterm", "layout-cache"]`) | TUI rendering, `TestBackend`, crossterm input/mouse | `tui` (default feature) |
| `unicode-width` (`0.2`) | Accurate display width & clipping for multilingual text | `tui` (default feature) |

*(Pin exact versions in `Cargo.toml` / `Cargo.lock` consistent with `crates/core/Cargo.toml` once resolved.)*

---

## 3. Core Additions (`crates/core`)

Small, clean, reusable improvements in `obj-core` so future GUIs and the CLI share the exact same query parsing and diagnostics:

### 3.1 `Query::parse` & `Query::parse_with` Support `SORT BY <path> [ASC|DESC]`

Modify [crates/core/src/query/parser.rs](../../../crates/core/src/query/parser.rs) and [crates/core/src/query/mod.rs](../../../crates/core/src/query/mod.rs):

- Keep `parse_filter` and `parse_filter_with` parsing pure filter membership trees (`Result<Term<'_>, Error>`).
- Upgrade `Query::parse(input: &str) -> Result<Query<'static>, Error>` (and add `Query::parse_with<'a>(input: &str, parameter: impl Fn(&str) -> Option<Literal<'a>>) -> Result<Query<'a>, Error>`) to recognize an optional trailing `SORT BY <path> [ASC|DESC]` clause by default:
  - Grammar:
    - `<filter>` → `terms: [filter], sort: None`
    - `<filter> SORT BY <path>` → `terms: [filter], sort: Some(Sort { path, direction: Ascending })`
    - `<filter> SORT BY <path> ASC` → `terms: [filter], sort: Some(Sort { path, direction: Ascending })`
    - `<filter> SORT BY <path> DESC` → `terms: [filter], sort: Some(Sort { path, direction: Descending })`
    - `SORT BY <path> [ASC|DESC]` (no preceding filter) → `terms: [], sort: Some(Sort { path, direction })`
    - Empty / whitespace-only / comment-only input → `Query::default()` (`terms: [], sort: None`, matches all records in input order) **or** keep empty `parse_filter("")` returning `Err` while `Query::parse("")` returns `Query::default()`? *(Check existing `filter.test.rs` / `query.test.rs` tests for `Query::parse("")` before deciding — preserve all existing error tests verbatim!)*
  - Keyword matching rules:
    - `SORT`, `BY`, `ASC`, `DESC` are ASCII case-insensitive (`SORT BY`, `sort by`, `Sort By`, `asc`, `DESC`).
    - Must respect word boundaries (e.g. `sort = 1`, `sorted_at > 0`, `sort_by = "x"` are field names, NOT sort clauses!).
    - Must ignore occurrences inside single-quoted strings, double-quoted strings, bracket-quoted path keys (`["sort"]`, `['SORT BY']`), and `// ...` line comments.
    - Only recognized at top-level (parenthesis depth 0); `(a = 1 SORT BY b)` is a syntax error.
    - `<path>` uses the exact existing `Parser::path()` grammar (dotted keys, `["quoted"]`, `[0]`, `[*]`, `@root`).
    - Rejects missing path (`SORT BY`), unknown direction (`SORT BY year UP`), trailing tokens (`SORT BY year DESC extra`), or multiple sort keys (`SORT BY a, b` → clear error explaining single-field sort only).
- **Important backwards-compatibility check:**
  - Verify all existing tests in `crates/core/src/query/filter.test.rs`, `query.test.rs`, `postings.test.rs`, `diagnostics.test.rs` continue to pass unchanged.
  - Add comprehensive `SORT BY` unit tests in `crates/core/src/query/filter.test.rs`.

### 3.2 `FileCollection::explain` & `FileCollection::indexes`

Modify [crates/core/src/query/plan.rs](../../../crates/core/src/query/plan.rs), [crates/core/src/query/files.rs](../../../crates/core/src/query/files.rs), and [crates/core/src/ingestion/files/mod.rs](../../../crates/core/src/ingestion/files/mod.rs):

- Factor `describe_plan(indexes: &[Index], plan: &Plan<'_>) -> Explanation` in `plan.rs` so `Collection::explain` and `FileCollection::explain` share one implementation with zero duplication.
- Add to `FileCollection<L>`:
  - `pub fn explain(&self, query: &Query<'_>) -> Result<Explanation, Error>`: returns `Explanation { terms: Vec<ExplainedTerm>, sort: SortRoute }` without performing lookups or disk I/O.
  - `pub fn indexes(&self) -> impl ExactSizeIterator<Item = &IndexInfo>`: exposes the collection's configured field indexes and whole-record FTS index (mirroring `Collection::indexes()`).
- Add unit tests in `crates/core/src/query/diagnostics.test.rs` (or `crates/core/src/ingestion/files/files.test.rs`) verifying `FileCollection::explain` for indexed equality/range, unindexed scan, FTS candidate vs short-needle vs disabled, and indexed vs computed vs input-order sort.

---

## 4. JSON Settings Files (`config.rs`) & Example Configs

### 4.1 Settings Schema (`obj.json`)

Lightweight, human-authored JSON file (`#[serde(deny_unknown_fields)]` so typos are caught immediately with clear errors):

```json
{
  "cache": ".obj-cache",
  "build": {
    "workers": null,
    "segment_records": null,
    "segment_bytes": null,
    "use_mmap": true,
    "field_backend": "flat",
    "fts_backend": "packed"
  },
  "collections": {
    "entries": {
      "path": "data/entries",
      "recursive": false,
      "extensions": ["json"],
      "auto_fts": true,
      "fields": [
        "edit_state",
        "editor",
        "musenalm_id",
        "pseudonym",
        "year"
      ],
      "columns": [
        "musenalm_id",
        "year",
        "edit_state",
        "editor"
      ]
    }
  }
}
```

### 4.2 Settings Resolution Rules

1. **Path resolution:** `cache` and each collection's `path` are resolved relative to the directory containing the `obj.json` file (if relative).
2. **Defaults:**
   - `cache`: `None` (in-memory unless specified in file or via `--cache`).
   - `build.use_mmap`: `true`, `build.field_backend`: `"flat"`, `build.fts_backend`: `"packed"`.
   - Per collection: `recursive: false`, `extensions: ["json"]`, `auto_fts: true`, `fields: []`, `columns: []` (TUI auto-picks `fields` + top scalar keys when `columns` is empty).
   - Collection iteration order: deterministic sorted order (using `BTreeMap<String, CollectionConfig>`).
3. **Auto-discovery:**
   - When the user passes `-p <DIR>` (single directory) or omits both `-c` and `-p` (using cwd), check if `<DIR>/obj.json` exists.
   - If `<DIR>/obj.json` exists AND `--no-config` was NOT passed AND no ad-hoc collection flags (`-f`, `--no-fts`, `--ext`, `--recursive`, `--no-recurse`) conflict, auto-load `<DIR>/obj.json`!
   - If `--no-config` is passed, or ad-hoc `-f` / multiple `-p` flags are given, treat `-p` as raw JSON directory collection(s).
   - Explicit `-c <FILE>` always loads that file (error if missing or invalid JSON). CLI overrides (`--cache`, `--no-cache`, `--no-mmap`, `--workers`, `--segment-records`) cleanly override the loaded config's build/cache settings.

### 4.3 Settings Files to Create for Examples

Create clean, tested `obj.json` files for all JSON examples in this repository:

1. **`examples/project/obj.json`**
   - Collection `people`: `path: "data/people"`, `auto_fts: true`, `fields: ["name", "birthplace", "birthYear", "tags[*]"]`, `columns: ["name", "birthYear", "birthplace", "tags"]`.
   - *(Note: `examples/project/data/articles` contains `.md` files; omitted until a Markdown loader exists.)*
2. **`examples/musenalm/obj.json`**
   - All 7 JSON collections using the indexed fields ported from `objekte`:
     - `agents`: `path: "data/agents"`, `fields: ["corporate_body", "edit_state", "fictional", "musenalm_id", "profession"]`, `columns: ["musenalm_id", "biographical_data", "edit_state", "corporate_body"]`
     - `contents`: `path: "data/contents"`, `fields: ["edit_state", "editor", "entry", "musenalm_id", "numbering", "pseudonym", "year"]`, `columns: ["musenalm_id", "numbering", "edit_state", "extent", "annotation"]`
     - `entries`: `path: "data/entries"`, `fields: ["edit_state", "editor", "musenalm_id", "pseudonym", "year"]`, `columns: ["musenalm_id", "edit_state", "language", "carrier_type"]`
     - `items`: `path: "data/items"`, `fields: ["basis", "condition", "edit_state", "owner", "public"]`, `columns: ["edit_state", "owner", "condition", "public"]`
     - `pages`: `path: "data/pages"`, `fields: []`, `columns: []`
     - `places`: `path: "data/places"`, `fields: ["edit_state", "fictional", "musenalm_id"]`, `columns: ["musenalm_id", "edit_state", "fictional"]`
     - `series`: `path: "data/series"`, `fields: ["edit_state", "editor", "frequency", "musenalm_id"]`, `columns: ["musenalm_id", "edit_state", "frequency"]`
   - `cache: ".obj-cache"` *(ensure `.obj-cache/` is added to `.gitignore` so running examples never dirties `git status`!)*.
3. **`examples/leipzig-multilingual/obj.json`**
   - Collection `texts`: `path: "data/texts"`, `auto_fts: true`, `fields: []`, `columns: ["text"]`, `cache: ".obj-cache"`.
4. **Update `.gitignore`**: add `.obj-cache/` so local caches generated while playing with examples stay untracked.

---

## 5. CLI Design (`args.rs`, `runner.rs`, `output.rs`)

### 5.1 Command-Line Arguments

```
obj [OPTIONS] [QUERY]

Opening & Configuration:
  -c, --config <FILE>            Load JSON settings file (auto-detected as <dir>/obj.json with -p)
      --no-config                Ignore auto-discovered obj.json in target directory
  -p, --path <DIR>               Open directory as a collection (repeatable for multi-collection)
      --collection <NAME>        Restrict queries to named collection(s) (repeatable)
      --recursive                Scan subdirectories for ad-hoc --path collections
      --no-recurse               Scan only immediate children (default for ad-hoc --path)
      --ext <EXT>                Accepted file extension(s) for ad-hoc --path (default: json)
  -f, --index-field <PATH>       Field path to index for ad-hoc --path (repeatable)
      --no-fts                   Disable whole-record FTS index for ad-hoc --path

Query Input:
  [QUERY]                        Filter and/or `SORT BY <path> [ASC|DESC]` (or quoted FTS literal)
      --fts <TEXT>               Whole-record literal FTS string (combinable with [QUERY]!)
  -s, --case-sensitive           Use case-sensitive FTS (default is case-insensitive!)
  -i, --ignore-case              Use case-insensitive FTS (default; explicit flag for scripts)
      --sort <PATH[:asc|:desc]>  Sort flag (conflicts with inline SORT BY in QUERY)
      --query-file <FILE>        Run one query per non-empty physical line ('-' for stdin)
      --limit <N>                Maximum hits to return (default: all in CLI, 100/page in TUI)
      --offset <N>               Skip first N matches in final order (default: 0)

Persistence & Execution:
      --cache <DIR>              Open/save persistent JsonIndex cache at DIR
      --no-cache                 Disable cache even if configured in obj.json
      --refresh                  After opening from cache, run refresh() and save delta
      --compact                  Run compact() (and save if cache active)
      --no-mmap                  Open cached segments into owned RAM buffers instead of mmap
      --workers <N>              Override BuildOptions::max_workers
      --segment-records <N>      Override BuildOptions::segment_records (multiple of 64)
      --locator-only             Deliver FileDelivery::Locator instead of FileDelivery::Bytes

Output & Modes:
      --format <FMT>             Output format: ndjson (default), table, compact, ids
      --diagnostic               Include Explanation + FileQuerySummary + timings in output/stderr
      --tui                      Launch interactive terminal UI
      --tui-snapshot <OUT.svg>   (Hidden/dev flag) Render scripted headless TUI frame(s) for visual preview
```

### 5.2 FTS Case Sensitivity Behavior (Insensitive by Default)

- `--fts <TEXT>` defaults to `CaseSensitivity::Insensitive`; passing `-s` / `--case-sensitive` switches it to `CaseSensitivity::Sensitive`.
- TUI `Search` bar defaults to `CaseSensitivity::Insensitive`; pressing `Alt+C` toggles `Insensitive` ↔ `Sensitive` live.
- Combining `--fts "headphones"` with a positional filter `'rating = 5 SORT BY helpful_vote DESC'` builds a single `Query` with both terms (`Term::Fts` + parsed filter) and `sort` so `obj-core` intersects them natively.
- Standalone quoted positional query (e.g. `obj '"goethe"'` without operators) is parsed via `Query::parse`, and unless `-s`/`--case-sensitive` is passed, CLI rewrites top-level `Term::Fts` case sensitivity to `Insensitive` (or keeps explicit filter `"..."` consistent — document clearly in `--help` so there are zero surprises!).

### 5.3 Multi-Collection Execution

- When querying a single collection: execute directly on `&FileCollection<JsonLoader>` (zero overhead).
- When querying multiple collections ("All collections" or multiple `--collection` flags):
  - Execute in parallel (or bounded fan-out) across selected collections on the Tokio runtime.
  - When unsorted: concatenate in deterministic collection order with exact global `offset` + `limit` windowing and summed `total`.
  - When `SORT BY <path> [ASC|DESC]` is active across multiple collections: fetch `offset + limit` top hits per collection, extract the sort key from each hit's JSON payload using `Path`, and k-way merge by `(ScalarKey / JSON value, collection_name, ordinal)` before slicing `offset..offset+limit`!
  - Aggregate diagnostics (`elapsed_ns`, `first_hit_ns`, `candidates_scanned`, `scan_files_opened`, `delivery_files_opened`, per-collection `Explanation`) so the user sees exact total work across all collections.

### 5.4 Output Formats & Exit Codes

- **`ndjson`** (default for piping/scripts):
  - `run_start`: workspace root, collections, indexed fields, cache mode (`built` / `opened` / `refreshed`), startup_ms.
  - `hit`: `query_id`, `position`, `collection`, `id`, `path`, `byte_start`, `byte_end`, `size`, `modified_ms`, `data` (compact JSON, or omitted when `--locator-only`).
  - `query_done`: `query_id`, `total`, `emitted`, `elapsed_ms`, `first_hit_ms`, and (when `--diagnostic`) `explanation` (`terms` routes + `sort` route) + `io` (`candidates_scanned`, `scan_files_opened`, `delivery_files_opened`, `payload_bytes_reused`, `payload_bytes_read`).
  - `run_done`: `queries_ok`, `queries_err`, `total_ms`.
- **`table`**: Aligned human-readable columns (ID, collection, key fields, summary) + footer timing line.
- **`compact`**: One compact JSON record per line (pure data stream, easy to pipe into `jq`).
- **`ids`**: `<collection>\t<id>\t<path>` per line (instant with `--locator-only`).
- **Exit codes:** `0` Success, `1` Runtime/query error, `2` CLI argument/config error, `130` Cancelled (Ctrl+C).

---

## 6. Interactive TUI Design (`crates/cli/src/tui/`)

### 6.1 Visual Craft & Design Philosophy

Make the TUI feel crisp, calm, intentional, and genuinely pleasant to use — **not** cluttered ASCII boxes everywhere:

- **Typography & spatial hierarchy:**
  - Clean single-line top bar (`◆ obj` accent brand, active collection pill with `▾`, live index status dot + progress / ready badge right-aligned).
  - Generous breathing room with thin hairline dividers (`─`, `│`) in muted slate rather than heavy double boxes around every panel.
  - Clear active-focus indicator: focused input bar gets an accent left bar (`▌`) + bright prompt (`❯`) + visible cursor; focused table row gets a subtle tinted highlight band + accent bar (`▌`), never harsh inverse video.
  - Semantic color coding (both **Dark** and **Light** palettes, auto-detected or toggled via `Alt+T`):
    - **Accent (cyan/blue):** brand mark, active focus, active sort arrow, matched FTS substring highlights.
    - **Green:** `Ready` indicator, `Exact` index route badge, `Indexed` file status.
    - **Amber/Yellow:** `Indexing…` / `provisional` badge, `Candidates` (bigram verify) route badge, `Parsing` file status, `Locator` mode indicator.
    - **Coral/Red:** `Scan` fallback route badge (immediately visually signals *"this query scanned disk — would be slow in a GUI!"*), `Computed` sort badge, `Failed` files, filter syntax error pointer.
    - **Violet:** collection tags.
    - **Muted/Faint:** secondary metadata, byte sizes, column headers, keybind hints.
- **Responsive layout** across terminal widths:
  - Wide (`≥ 115 cols`): split Results table + right-hand **Live Record Preview** pane (`Ctrl+P` toggleable) showing structured fields and highlighted FTS context.
  - Medium (`80–114 cols`): full-width Results table with smart column prioritization (hides preview unless forced).
  - Narrow (`< 80 cols`): compact ID + summary layout, shortened footer hints, zero horizontal overflow or garbled Unicode.

### 6.2 Core Views & Live Data Flow

1. **Startup & Live Non-Blocking Indexing (`LiveBuild` + `JsonIndex`)**
   - **If cache exists and `--no-cache` is not set:** opens `JsonIndex::open` on a background thread with a sleek non-blocking splash (`Opening cached index… 142 ms`), then drops directly into interactive search.
   - **If building fresh:** spawns `JsonLoader::start(...)` (`LiveBuild`) for every collection immediately and enters the main TUI right away — zero dead wait screen!
   - A background coordinator subscribes to `LiveBuild::subscribe()` (`watch::Receiver<u64>`) and polls `progress()` + `changes_since(rev)` (coalesced every ~50 ms so 1M files never flood the UI channel!).
   - Header displays live animated progress:
     - `◐ Indexing  42,300 files · 18 segs · 640 ms` (with subtle visual progress bar or throughput counter `files/s`!).
     - Transitions cleanly to `● Ready  1,000,000 rec · 288 segs · 1,840 ms` when complete (and auto-saves if `--cache` was specified, or notifies `Ctrl+S to save cache`).
   - While building, queries run against `live.snapshot()` and auto-refresh (throttled every ~250 ms when `revision` advances) with a `provisional` pill so you literally watch matches stream in as indexing progresses!

2. **View 1: Search & Records (`View::Records`, default)**
   - **Two dedicated, always-visible query inputs:**
     - `Search ❯` — whole-record FTS literal. Right-aligned inline mode badge `[Aa: Insens]` / `[Aa: Sens]` (clickable or `Alt+C`).
     - `Filter ❯` — full `obj-core` filter expression + optional `SORT BY <path> [ASC|DESC]`. Shows subtle inline syntax error message + caret offset when invalid, keeping the last valid results visible until fixed.
   - **Live Performance & Route Strip** (1 clean line directly below Filter):
     - Shows: `32,374 matches · 100 loaded · helpful_vote ↓ · 4.3 ms (first 4.1 ms) · [Exact · IdxSort] · scan 0 · io 100 · Bytes`
     - Color-coded route badge makes performance unmistakable at a glance:
       - Green `[Exact · IdxSort]` = instant indexed query.
       - Amber `[Cand · IdxSort]` = bigram candidates verified on disk.
       - Red `[Scan: Unindexed · CompSort]` = unindexed full scan / computed sort (immediately teaches what needs an index!).
     - Pressing `Alt+I` opens a clean **Query & Index Diagnostics Popover** showing the full `Explanation` per term, every configured `IndexInfo` (indexed paths, covered segments, auto_fts), `FileQuerySummary` byte reuse/read stats, and last build/open/refresh/save timings!
   - **Virtual Paging:**
     - Fetches `PAGE_SIZE = 100` hits per page (`offset` increments automatically as selection nears bottom of loaded window), so browsing a 1,000,000-match query stays instantaneous.
     - Displays `match / summary` snippet centered around the matched FTS substring with highlighted match characters (case-folded via `unicode-casefold` when insensitive).
     - Displays configured `columns` + any fields referenced in the active filter (`Alt+←`/`Alt+→` scrolls extra columns horizontally).
   - **Side Preview Pane (`Ctrl+P`):**
     - Shows formatted key/value fields of the currently selected record, highlighting fields/text matching the active FTS/filter, plus file path & byte range.

3. **View 2: File Catalogue (`View::Files`, toggle via `Ctrl+I`)**
   - Displays all discovered files in the active collection(s), updated live during `LiveBuild`:
     - Columns: status dot (`●` green Indexed / amber Parsing / red Failed), `collection` (when multi-collection), `relative path`, `records`, `size` (human-formatted `1.4 KiB`), `mtime`, and error summary (for failed files).
   - **Sub-filter inside Files view:**
     - Press `/` to filter file list by path substring or search failed files (`FileCollection::search_failed`).
     - Press `f` to toggle **All files / Failed files only** (showing exact `FailedFile` kind + message).
   - Press `Enter` on an indexed file to jump directly to its record in Detail view (or inspect the full error diagnostic for a failed file).

4. **View 3: Record Detail (`View::Detail`, `Enter` on hit, `Esc` back)**
   - Collapsible structured JSON tree (`↑`/`↓` move field, `Enter`/`Space`/`←`/`→` fold/unfold objects & arrays).
   - `r`: toggle Raw formatted JSON view vs. Structured Tree view.
   - `/`: in-record search (highlights and jumps between matches with `n`/`N`).
   - `Alt+←` / `Alt+→` (or `[` / `]`): step directly to previous/next search hit without leaving Detail view!
   - Header shows `collection · record_id · path · byte range · size · mtime`.

5. **Clean Overlays (all centered, bordered modals with dim backdrop & `Esc` to close)**
   - **`Ctrl+O` — Collection Picker:** choose `All collections` or any individual collection (showing record count, file count, segment count, and indexed fields count per collection!).
   - **`Alt+S` — Sort Picker:** pick `Input order (none)`, any indexed field (badged `[indexed]`), or type a custom path (badged `[computed]`), and toggle `ASC` / `DESC` — syncs cleanly with `SORT BY` in the `Filter` bar!
   - **`Ctrl+K` — Command Palette:** fuzzy/list picker of all actions + their shortcuts so nothing is hidden or hard to remember.
   - **`F1` / `?` — Keyboard Help:** concise grouped cheat sheet.
   - **`Alt+I` — Diagnostics & Indexes Inspector:** full `Explanation`, `FileQuerySummary` counters, per-collection `IndexInfo` inventory, cache/mmap status, and build/open/refresh/save/compact timings.

### 6.3 Intuitive Keybinding Map

| Context | Key | Action |
|---|---|---|
| Global | `Ctrl+Q` | Quit cleanly (cancels live build & restores terminal) |
| Global | `Ctrl+C` | Interrupt / quit |
| Global | `Tab` / `Shift+Tab` | Cycle focus: `Search` → `Filter` → `Results` (and back) |
| Global | `/` | Quick-focus `Search` (when in Results) or in-record find (in Detail) |
| Global | `Ctrl+F` | Quick-focus `Filter` bar |
| Global | `Ctrl+I` | Toggle **Files** view ↔ **Records** view |
| Global | `Ctrl+O` | Open **Collection** switcher (`All` or single collection) |
| Global | `Alt+C` | Toggle FTS **Case Sensitivity** (`Insensitive` ↔ `Sensitive`) |
| Global | `Alt+D` | Toggle **Delivery Mode** (`Bytes` ↔ `Locator`) — feel I/O difference live! |
| Global | `Alt+S` | Open **Sort** picker (`ASC`/`DESC`, indexed vs computed) |
| Global | `Alt+I` | Open **Diagnostics & Indexes** popover |
| Global | `Ctrl+P` | Toggle right-hand **Preview** pane |
| Global | `Alt+T` | Toggle **Dark / Light** theme |
| Global | `F5` / `Ctrl+R` | Run **`refresh()`** on active collection(s) and show `RefreshSummary` |
| Global | `Ctrl+S` | **`save()`** index to cache dir and show `save_ms` + disk size |
| Global | `Alt+X` | Run **`compact()`** and show `CompactSummary` |
| Global | `Ctrl+K` | Open **Command Palette** |
| Global | `F1` | Open **Keyboard Help** |
| Inputs (`Search`/`Filter`) | `Enter` | Execute immediately (bypass debounce) & move focus to Results |
| Inputs | `Esc` | Clear input (if non-empty) or move focus to Results |
| Inputs | `Ctrl+A`/`E`, `Ctrl+W`/`U`/`K`, `Alt+←`/`→` | Standard readline cursor & word editing |
| Results / Files | `↑`/`↓`, `j`/`k` (when Results focused), `PgUp`/`PgDn`, `Home`/`End`, Mouse wheel/click | Navigate & auto-load next page |
| Results / Files | `Enter` | Open selected record in **Detail** view |
| Results | `Alt+←` / `Alt+→` | Pan extra table columns |
| Detail | `Esc` | Return to Results/Files |
| Detail | `Enter` / `Space` / `←` / `→` | Fold / unfold JSON object or array |
| Detail | `r` | Toggle raw JSON vs structured tree |
| Detail | `[` / `]` or `Alt+←` / `Alt+→` | Previous / next search hit |

### 6.4 Async Execution, Debounce & Responsiveness

- Input edits start a **120 ms debounce** timer (`Enter` fires immediately).
- Each query gets a monotonic `generation: u64`. Launching a new query calls `JoinHandle::abort()` on any in-flight Tokio query task and ignores stale completions (`update.generation != app.generation`).
- **Important architectural note for GUI feel:** `FileCollection::execute` yields across `.await` points during file scanning and payload delivery, so slow disk-scan queries cancel cleanly at batch boundaries when you keep typing; fast in-index queries finish in <1–5 ms before cancellation is even needed.
- `refresh()`, `save()`, and `compact()` run off the UI thread (using `FileIndex::clone()` / `FileCollection::clone()` snapshot isolation!) so the TUI stays responsive and animates a clean status indicator (`Refreshing…`, `Saving…`, `Compacting…`) while they run, then swaps in the updated snapshot atomically!

---

## 7. Model-Inspectable Visual TUI Preview Pipeline (`tui/snapshot.rs` + `examples/preview_tui.rs`)

So that an AI model can **literally see the TUI, judge aesthetics/alignment/contrast, and iterate visually**:

### 7.1 `Buffer → SVG` Renderer (`crates/cli/src/tui/snapshot.rs`)

- Renders any `ratatui::buffer::Buffer` (produced by `ratatui::backend::TestBackend::new(width, height)`) into a crisp, self-contained **SVG** (~90 lines of zero-dependency Rust):
  - Maps all `ratatui::style::Color` variants (`Rgb`, `Indexed`, named ANSI colors, `Reset`) using the active Dark or Light terminal canvas background/foreground.
  - Draws exact cell background rectangles (merged horizontally across adjacent cells with identical bg for small, fast SVGs).
  - Draws monospace text runs (`Cascadia Mono, DejaVu Sans Mono, monospace`, fixed cell grid `8.4 × 17 px`) honoring `Modifier::BOLD`, `DIM` (`opacity="0.6"`), `ITALIC`, `UNDERLINED`, `REVERSED`, and wide Unicode character widths (`unicode-width`).
  - Wraps the terminal grid in clean subtle padding + rounded window frame so contrast and margins are easy to judge visually.
- Also provides `buffer_to_plain_text(&Buffer) -> String` for fast unit-test assertions and geometric checks.

### 7.2 Scripted Preview Driver (`crates/cli/examples/preview_tui.rs`)

A small developer/agent helper binary that opens any dataset (e.g. `examples/musenalm/obj.json`, `examples/leipzig-multilingual/obj.json`, or `examples/project/obj.json`), drives `App` headlessly through a scripted set of states at chosen terminal sizes (`130x38`, `90x28`, `140x40`), and writes:

1. `01_records_dark.svg` — Default Results view with Search + Filter + `SORT BY` + Preview pane + live perf HUD (Dark theme).
2. `02_records_light.svg` — Same view in Light theme (checking contrast on both themes!).
3. `03_indexing_provisional.svg` — Mid-build live `Indexing…` state with provisional matches.
4. `04_files_view.svg` — File catalogue view showing Indexed, Parsing, and Failed file rows.
5. `05_detail_view.svg` — Record Detail view with collapsible JSON tree and FTS highlight.
6. `06_diagnostics_overlay.svg` — Diagnostics & Indexes popover (`Alt+I`) over Results.
7. `07_compact_narrow.svg` — Narrow `80x24` terminal layout verifying zero overflow/truncation glitches.
8. `08_error_syntax.svg` — Filter syntax error feedback state.

### 7.3 Visual Review & Iteration Loop (Required Step in Milestone 4!)

During implementation:
1. Run `cargo run -p obj-cli --example preview_tui -- <out_dir>` to generate the SVGs.
2. Rasterize each SVG to PNG with ImageMagick (`/usr/bin/magick -density 144 <in.svg> <out.png>`).
3. Inspect **every single PNG** directly via `read_file` (multimodal image inspection!), checking:
   - Text alignment, column widths, clipping, and Unicode rendering (Arabic/CJK/Cyrillic/German umlauts from `leipzig-multilingual` & `musenalm`).
   - Visual hierarchy: is the focused input/row unmistakable? Is the perf HUD readable without feeling cramped?
   - Color contrast in both Dark and Light themes.
   - Narrow (`80x24`) responsiveness and modal overlay centering.
4. Perform at least **one dedicated visual polish pass** fixing every aesthetic or UX issue spotted in the rendered screenshots, then re-render and verify the updated PNGs!

---

## 8. File-by-File Implementation Milestones

### Milestone 1 — `obj-core` `SORT BY` Parsing & `FileCollection::explain` / `indexes`
- [crates/core/src/query/parser.rs](../../../crates/core/src/query/parser.rs) & [crates/core/src/query/mod.rs](../../../crates/core/src/query/mod.rs):
  - Extend `Query::parse` (and add `Query::parse_with`) to parse optional trailing `SORT BY <path> [ASC|DESC]` (and filter-less `SORT BY <path> [ASC|DESC]`).
  - Unit tests in `crates/core/src/query/filter.test.rs` covering valid/invalid `SORT BY`, case-insensitivity, quotes/comments, field named `sort`, and parity with typed `Query`.
- [crates/core/src/query/plan.rs](../../../crates/core/src/query/plan.rs), [crates/core/src/query/files.rs](../../../crates/core/src/query/files.rs), [crates/core/src/ingestion/files/mod.rs](../../../crates/core/src/ingestion/files/mod.rs):
  - Expose `FileCollection::explain(&self, query: &Query<'_>) -> Result<Explanation, Error>` and `FileCollection::indexes(&self) -> impl ExactSizeIterator<Item = &IndexInfo>`.
  - Unit tests verifying `FileCollection::explain` across exact, candidate, scan, and indexed/computed sort routes.

### Milestone 2 — `crates/cli` Scaffold, JSON Settings & Non-Interactive CLI
- Update workspace [Cargo.toml](../../../Cargo.toml) and `.gitignore` (`.obj-cache/`).
- Create `crates/cli/Cargo.toml` and:
  - `src/args.rs` + `src/args.test.rs`
  - `src/config.rs` + `src/config.test.rs`
  - `src/runner.rs` + `src/runner.test.rs` (single/multi-collection open/build/save/refresh/compact, k-way sorted merge across collections, `--query-file`, `--locator-only`, `--diagnostic`, case-insensitive default FTS)
  - `src/output.rs` + `src/output.test.rs` (`ndjson`, `table`, `compact`, `ids`)
  - `src/lib.rs`, `src/main.rs`
- Create JSON settings files for examples:
  - `examples/project/obj.json`
  - `examples/musenalm/obj.json`
  - `examples/leipzig-multilingual/obj.json`

### Milestone 3 — Interactive TUI (`--tui`)
- Implement `crates/cli/src/tui/`:
  - `theme.rs`: refined Dark & Light color palettes + terminal light/dark detection.
  - `input.rs` + `input.test.rs`: UTF-8 single-line editor with readline word/cursor navigation.
  - `record.rs` + `record.test.rs`: structured JSON tree rows, fold/unfold state, column extraction, case-folded FTS snippet & highlight spans.
  - `app.rs` + `app.test.rs`: `LiveBuild` live progress/snapshot coordinator, debounced + cancellable Tokio query runner, virtual paging (`PAGE_SIZE = 100`), multi-collection switcher, Files catalogue (+ failed-files filter), Detail state, async `refresh()`/`save()`/`compact()`, `Bytes`/`Locator` toggle, `Insensitive`/`Sensitive` toggle, Diagnostics state.
  - `view.rs` + `view.test.rs`: responsive rendering for Records, Preview, Files, Detail, perf HUD strip, and all overlays (Collections, Sort, Diagnostics/Indexes, Command Palette, Help).
  - `mod.rs`: crossterm raw-mode + mouse capture lifecycle, clean panic/exit terminal restore, key & mouse event dispatch.

### Milestone 4 — Visual Preview Pipeline, Aesthetic Polish & Full Validation
- Implement `crates/cli/src/tui/snapshot.rs` (`Buffer → SVG` + plain-text dump) and `crates/cli/examples/preview_tui.rs`.
- Render all 8 TUI states across Dark, Light, wide, and narrow (`80x24`) terminals, rasterize to PNG with `magick`, inspect every PNG visually, and complete a dedicated visual & UX polish pass.
- Validation suite:
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  - `cargo clippy -p obj-core --no-default-features -- -D warnings`
  - `cargo clippy -p obj-cli --no-default-features -- -D warnings` *(headless CLI without `tui` feature compiles cleanly!)*
  - `cargo test --workspace --all-targets --all-features`
  - `cargo test --workspace --doc --all-features`
  - `cargo test -p obj-core --no-default-features`
- End-to-end smoke checks & timings against:
  - `examples/project` (`obj -c examples/project/obj.json ...`)
  - `examples/musenalm` (all 7 collections, indexed & unindexed queries, `SORT BY year DESC`, FTS, `--diagnostic`)
  - `examples/leipzig-multilingual` (multilingual Unicode FTS, case-insensitive vs case-sensitive)
  - 1,000,000-file `../objekte/examples/amazon-reviews-2023/data/reviews` (`--cache`, `--locator-only` vs `Bytes`, `--diagnostic`, `refresh`, `SORT BY helpful_vote DESC`)

---

## 9. Acceptance Criteria

1. `obj-core::Query::parse` parses all existing filters plus `SORT BY <path> [ASC|DESC]` (case-insensitive keywords, ignoring quotes/comments), with full unit test coverage and zero regressions in existing tests.
2. `FileCollection::explain` and `FileCollection::indexes` are exposed in `obj-core` and surfaced in both CLI `--diagnostic` and the TUI HUD / Diagnostics popover.
3. `examples/project/obj.json`, `examples/musenalm/obj.json`, and `examples/leipzig-multilingual/obj.json` work out of the box with both `obj -c <file>` and auto-discovery `obj -p <dir>`.
4. CLI supports `--fts`, `[QUERY]`, `-s`/`--case-sensitive` (default insensitive), `--query-file`, `--path` (repeatable), `--index-field`, `--cache`/`--no-cache`/`--refresh`/`--compact`/`--no-mmap`, `--locator-only`, `--format`, `--diagnostic`, and `--tui`.
5. TUI starts immediately (live `LiveBuild` progress + queryable snapshots while indexing), supports Records view with virtual paging + Preview pane, Files view (+ failed files), Detail view (collapsible JSON tree + raw + find), Search (FTS) + Filter + `ASC`/`DESC`, case-sensitivity toggle (`Alt+C`), delivery-mode toggle (`Alt+D`), collection switcher (`Ctrl+O`), live `refresh()`/`save()`/`compact()`, and real-time performance & route HUD.
6. Visual preview pipeline (`preview_tui` → SVG → PNG) renders cleanly, all screenshots are visually inspected and polished, and all workspace tests and clippy checks pass with zero warnings.


---

# Implementation report

- **Task identifier:** `cli-tui`
- **Completion date:** 2026-12-01
- **Base commit:** `fc89ec0e3f`
- **Integration branch:** `integration/cli-tui`
- **Integration worktree:** `/home/simon/source/obj-integration-cli-tui`
- **Commits on `integration/cli-tui`:**
  1. `8da4571fc6` — Support `SORT BY ASC/DESC` in `Query::parse` / `Query::parse_with` and expose `FileCollection::explain`
  2. `629016596e` — Add `crates/cli` with JSON settings (`obj.json`), example configs (`project`, `musenalm`, `leipzig-multilingual`), and non-interactive CLI
  3. `8479012ccf` — Implement interactive TUI (`--tui`) with `LiveBuild` progress, Records/Files/Detail views, perf HUD, overlays, and `Buffer → SVG` snapshotter
  4. `790838daa8` — Add `preview_tui` visual snapshot driver and apply visual polish pass (narrow header layout, centered FTS snippets, array preview dedup, single preview hairline, non-empty preview filtering, scrollable color-coded Diagnostics modal)

## Summary of Implemented Changes

- **`obj-core`:**
  - Extended `Query::parse` (and added `Query::parse_with`) in `crates/core/src/query/parser.rs` & `mod.rs` to parse optional trailing `SORT BY <path> [ASC|DESC]` and sort-only `SORT BY <path> [ASC|DESC]` clauses with ASCII case-insensitive keywords, word-boundary safety (preserving fields named `sort` / `sort.by`), and quote/comment skipping.
  - Factored `plan::describe_plan` and exposed `FileCollection::explain(&query)` in `crates/core/src/query/files.rs` (complementing existing `FileCollection::indexes()`).
- **`crates/cli` (`obj` binary):**
  - Added workspace crate with `clap`, `ratatui` (`crossterm`, `layout-cache`), and `unicode-width` (TUI gated behind default `tui` feature so `--no-default-features` builds headless CLI cleanly).
  - Implemented lightweight `obj.json` settings loading with relative path resolution, `<dir>/obj.json` auto-discovery (bypassable with `--no-config`), and example configs at `examples/project/obj.json`, `examples/musenalm/obj.json`, and `examples/leipzig-multilingual/obj.json`.
  - Implemented non-interactive CLI supporting `[QUERY]`, `--fts` (case-insensitive by default; `-s` for case-sensitive), `--sort`, `--query-file` (and `-` stdin), repeatable `--path` / `--index-field` / `--collection`, `--cache` / `--no-cache` / `--refresh` / `--compact` / `--no-mmap`, `--locator-only`, `--format ndjson|table|compact|ids`, and `--diagnostic`.
  - Implemented interactive TUI (`--tui`) with immediate non-blocking `LiveBuild` progress + provisional querying, Records view with virtual paging (`100`/page) + side Preview pane (`Ctrl+P`), Files catalogue + Failed files view (`Ctrl+I`, `f`, `/`), collapsible Record Detail (`Enter`, `r` raw, `/` find, `Alt+←/→` hit stepping), Search + Filter + `ASC`/`DESC` + live toggles for Case Sensitivity (`Alt+C`) and Delivery Mode (`Alt+D`), Collection switcher (`Ctrl+O`), Sort picker (`Alt+S`), Diagnostics & Indexes modal (`Alt+I`), Command Palette (`Ctrl+K`), Help (`F1`), Dark/Light theme (`Alt+T`), and non-blocking `refresh()` (`F5`/`Ctrl+R`), `save()` (`Ctrl+S`), and `compact()` (`Alt+X`).
  - Implemented `crates/cli/src/tui/snapshot.rs` (`ratatui::Buffer → SVG` + plain-text) and `crates/cli/examples/preview_tui.rs`, rasterized 8 states to PNG via `magick`, visually inspected every screenshot, and completed a visual polish pass verified by re-rendered PNGs.

## Validation Commands & Outcomes

- `cargo fmt --all --check` — passed
- `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings` — 0 warnings
- `cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings` — 0 warnings
- `cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings` — 0 warnings
- `cargo test --workspace --all-targets --all-features --locked --offline` — passed (**209** `obj-core` + **15** `obj-loader-json` + **14** `obj-cli`)
- `cargo test --workspace --doc --all-features --locked --offline` — passed (**5** doc tests)
- `cargo test -p obj-core --no-default-features --locked --offline` — passed (**121** unit + **3** doc tests)
- `cargo test -p obj-cli --no-default-features --all-targets --locked --offline` — passed (**8** tests)

## Real-Dataset CLI Smoke Tests (Release `obj`, Fedora 44 Linux, Core i9-13900K)

| Dataset | Command Summary | Startup | Query Time | Plan / I/O |
|---|---|---:|---:|---|
| `examples/project` (auto `obj.json`) | `--fts goethe 'SORT BY birthYear DESC'` | 1.65 ms | 0.059 ms | `Candidates \| IndexedSort`, 1 match |
| `examples/musenalm` (7 cols, 148,486 rec) | `--fts goethe 'edit_state = "Edited" SORT BY musenalm_id DESC' --limit 5` | 336.0 ms | 6.68 ms | 5/7 `Exact+Candidates \| IndexedSort`, 539 matches |
| `examples/leipzig-multilingual` | `--fts berlin --limit 5` | 931.7 ms | 1.45 ms | `Candidates \| InputOrder`, 722 matches |
| Amazon Reviews 2023 (1,000,000 files) | build + `--cache` + `--fts headphones 'rating = 5 SORT BY helpful_vote DESC'` | 2,445.1 ms *(build+save)* | 18.69 ms | `Exact+Candidates \| IndexedSort`, 8,613 matches |
| Amazon Reviews 2023 (reopen cache) | `--locator-only 'rating = 5 && helpful_vote >= 10 SORT BY helpful_vote DESC'` | 506.9 ms *(open)* | 75.40 ms | `Exact+Exact \| IndexedSort`, `scan=0, io=0` |
| Amazon Reviews 2023 (reopen + `--refresh`) | `--refresh --locator-only 'rating = 5'` | 1,453.7 ms *(open+refresh 963.4 ms)* | 73.61 ms | `1,000,000 unchanged`, `Exact \| InputOrder` |
