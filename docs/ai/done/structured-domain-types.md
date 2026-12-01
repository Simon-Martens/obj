# Task: Structured Domain Types (`Date`, `Time`, `Datetime`, and `IP` / `CIDR`)

- **Task ID:** `structured-domain-types`
- **Target Integration Branch:** `integration/structured-domain-types`
- **Target Integration Worktree:** `../obj-integration-structured-domain-types`
- **Base Revision:** `b54ff7369d` (`main`)
- **Recommended Order:** 5 of 6 (zero new dependencies; bumps `SEG_FORMAT_VERSION` `3 -> 4` and `MANIFEST_FORMAT_VERSION` `6 -> 7`)
- **Status:** Design locked — pending user authorization to start

---

## 1. Problem & Motivation

Currently `obj-core` has only JSON primitive scalar types (`Null`, `Bool`, `Number`, `String`) plus a narrow `BoundValue::Timestamp(i128)` special case that works **only** on `@file.modified` and `@file.created` with quoted RFC3339 strings or integer Unix seconds (`crates/core/src/query/timestamp.rs`).

Common structured queries on logs, catalogs, events, and documents still fail or cannot be indexed cleanly:
- Custom/typed loaders (SQLite, Parquet, TOML, Rust structs) have no native `Event::{Date, Time, Datetime, Ip}` variants to emit typed values directly.
- Unquoted ISO literals (`created >= 2026-01-01`, `ts < 2026-01-01T12:30:00Z`, `open_at >= 09:00:00`, `created = 2026-03`) and PocketBase-style quoted space-separated UTC datetimes (`created >= "2026-01-01 00:00:00.000Z"`, `created >= "2026-01-01 00:00:00"`) fail or compare lexicographically instead of chronologically.
- PocketBase-style temporal macros (`@now`, `@todayStart`, `@todayEnd`, `@monthStart`, `@monthEnd`, `@yearStart`, `@yearEnd`, `@weekStart`, `@weekEnd`, `@today`, `@yesterday`, `@tomorrow`, `@thisWeek`, `@thisMonth`, `@thisYear`, `@year`, `@month`, `@day`, `@weekday`, `@hour`, `@minute`, `@second`, plus duration arithmetic like `@now - 7d`) fail with `"unknown metadata field"`.
- IPv4/IPv6 literals and CIDR ranges (`client_ip = 192.168.1.42`, `client_ip = 10.0.0.0/8`, `client_ip = 2001:db8::/32`) fail to parse or sort lexicographically instead of numerically.
- Strings representing dates, datetimes with mixed timezone offsets (`+02:00` vs `Z`), times, or IPs cannot be stored in `FieldIndex` in their true semantic order for O(log N) range queries and zero-scan CIDR lookups.

This task adds **first-class `Date`, `Time`, `Datetime`, `Ip`, `Cidr`, `DatePeriod`, native `Event` emission, and PocketBase-compatible temporal syntax & macros** across the data model, parser, scanner, ordered `FieldIndex`, facets, evidence, persistence layer, metadata timestamps, CLI, and TUI — with **zero external dependencies**.

---

## 2. Locked Scope, Non-Goals & Architectural Decisions

All major architectural decisions below are **final**. Do not deviate from them or invent alternative abstractions.

### Locked Decisions

1. **Zero new crate dependencies.** Use `std::net::{Ipv4Addr, Ipv6Addr}` for IP parsing/formatting and pure-Rust proleptic Gregorian calendar arithmetic (generalizing Howard Hinnant's civil-days math already in `crates/core/src/query/timestamp.rs:54-80`).
2. **Exact canonical representations (`crates/core/src/model/temporal.rs` & `crates/core/src/model/ip.rs`):**
   - **`DateKey(pub i32)`**: signed days since Unix epoch `1970-01-01` (valid Gregorian range `0001-01-01` = `-719_162` through `9999-12-31` = `2_932_896`). Strict `YYYY-MM-DD` (4-digit year, `01..=12`, valid calendar day for month/leap year).
   - **`TimeKey(pub u64)`**: nanoseconds since midnight (`0..86_400_000_000_000`). Parses `HH:MM:SS[.f{1..=9}]` and `HH:MM` (seconds = 0, nanos = 0). Strict `00..=23`, `00..=59`, `00..=59` (no leap second `60`, no `24:00:00`).
   - **`DatetimeKey(pub i128)`**: UTC nanoseconds since `1970-01-01T00:00:00Z` (exact same epoch and units as `@file.modified` / `@file.created`). Parses BOTH:
     - **RFC3339:** `YYYY-MM-DD[T|t]HH:MM:SS[.f{1..=9}](Z|z|[+-]HH:MM)`
     - **PocketBase space-separated UTC:** `YYYY-MM-DD HH:MM:SS[.f{1..=9}][Z|z|[+-]HH:MM]` (when the space separator is used and no timezone suffix is present, default to UTC `Z`!).
     - Note: inside **unquoted** query tokens, whitespace delimits tokens, so unquoted datetime literals use `T`/`t` (`2026-01-01T12:30:00Z`), while **quoted** query strings and JSON string values accept BOTH `T` and space (`"2026-01-01 12:30:00.000Z"`, `"2026-01-01 12:30:00"`, `"2026-01-01T12:30:00+02:00"`).
   - **Native loader `Event` emission (`crates/core/src/model/record.rs`):**
     - Extend `Event<'a>` with 4 copyable native variants:
       - `Event::Date(DateKey)`
       - `Event::Time(TimeKey)`
       - `Event::Datetime(DatetimeKey)`
       - `Event::Ip(IpKey)`
     - Any loader (custom Rust `Record`, SQLite, Parquet, TOML, YAML, or schema-aware loader) can emit native typed `Event`s directly — and `obj-core` indexes (`ScalarKey::{Date, Time, Datetime, Ip}`), sorts, collects facets, collects evidence, and compares them natively **even under `FieldType::Auto`**!
     - Adding these four `Copy` variants adds **0 bytes** to `size_of::<Event<'a>>()` (since `Event::Field(&str, &dyn Record)` is already 32 bytes).
     - When `auto_fts == true`, `walk.rs` / `any_span` / `evidence.rs` format native `Event::{Date, Time, Datetime, Ip}` into a stack buffer (`[u8; 64]`, zero heap allocation) using their canonical spellings (`YYYY-MM-DD`, `HH:MM:SS[.fff]`, `YYYY-MM-DDTHH:MM:SS[.fff]Z`, canonical IPv4/IPv6) when feeding `BigramBuilder` / FTS / regex spans, so whole-record `"2026-01"` or `/192\.168\./` matches native typed events too!
     - Plain schemaless `JsonLoader` requires **zero changes**: JSON values still emit `Event::Text(s)`, parsed at index time via `Settings.field_types` or at scan time in `event_matches`.
   - **`IpKey`**:
     ```rust
     /// Canonical IPv4 or IPv6 address with strict family-separated numeric ordering.
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
     pub enum IpKey {
         V4(u32),
         V6(u128),
     }
     ```
     - `V4` sorts before `V6`; within each family, `u32` / `u128` bit order is exact numeric IP order.
     - `V4(127.0.0.1)` and `V6(::ffff:127.0.0.1)` are distinct (no implicit IPv4-mapped cross-family equality).
   - **`CidrRange`**:
     ```rust
     /// Normalized IPv4 or IPv6 CIDR prefix block (`net` host bits are always zeroed).
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
     pub struct CidrRange {
         pub net: IpKey,
         pub prefix_len: u8,
     }
     ```
     - Validated: `prefix_len <= 32` for `V4`, `prefix_len <= 128` for `V6`.
     - **CRITICAL SHIFT-OVERFLOW GUARD:** Never compute `u32::MAX << (32 - prefix_len)` or `u128::MAX << (128 - prefix_len)` directly (panics in debug mode when `prefix_len == 0`!). Use exact safe masks:
       - V4 mask: `if prefix_len == 0 { 0 } else { !0u32 << (32 - prefix_len) }`
       - V6 mask: `if prefix_len == 0 { 0 } else { !0u128 << (128 - prefix_len) }`
     - `CidrRange::bounds(&self) -> (IpKey, IpKey)` returns exact inclusive `(start, end)` = `(bits & mask, bits | !mask)`.
     - CIDR operators:
       - `ip = 10.0.0.0/8` -> `start <= ip <= end` (exact O(log N) range scan on `FieldType::Ip` index!).
       - `ip != 10.0.0.0/8` -> `ip < start || ip > end` (matching only same IP family; cross-family or non-IP returns `false`, consistent with `obj`'s cross-type rule).
       - Reject `<`, `<=`, `>`, `>=`, `~` with a `CidrRange` operand (`Err(Error::InvalidPredicate("CIDR ranges support only = and !="))`).
   - **`DatePeriod`**:
     ```rust
     /// Inclusive calendar date span (e.g. `2026-03`, `@today`, `@thisWeek`, `@thisMonth`, `@thisYear`).
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
     pub struct DatePeriod {
         pub start: DateKey,
         pub end: DateKey,
     }
     ```
     - Comparisons against `DateKey(d)`:
       - `=` -> `d >= start && d <= end`
       - `!=` -> `d < start || d > end`
       - `<` -> `d < start`, `<=` -> `d <= end`, `>` -> `d > end`, `>=` -> `d >= start`.
     - Comparisons against `DatetimeKey(ns)` (and `@file.modified` / `@file.created`!):
       - Widens to exact UTC nanosecond interval `[start.start_of_day_utc_ns(), end.end_of_day_utc_ns()]` (where `end_of_day_utc_ns = (end + 1 day) - 1 ns`) using the exact same interval boundary rules above!
3. **Deterministic PocketBase-compatible temporal macros (never bake `SystemTime::now()` into `Query::parse`!):**
   - Define `TemporalAnchor` and `TemporalMacro` in `crates/core/src/model/temporal.rs`:
     ```rust
     /// Relative UTC temporal anchor or calendar part evaluated once per query execution.
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
     #[serde(rename_all = "camelCase")]
     pub enum TemporalAnchor {
         // Instant anchors (support duration offsets like `@now - 7d`, `@monthStart - 1d`):
         Now,
         TodayStart,
         TodayEnd,
         WeekStart,
         WeekEnd,
         MonthStart,
         MonthEnd,
         YearStart,
         YearEnd,
         // Calendar period anchors (match whole inclusive date/UTC ranges):
         Today,
         Yesterday,
         Tomorrow,
         ThisWeek,
         ThisMonth,
         ThisYear,
         // PocketBase integer calendar-part anchors (resolve to `BoundValue::Number`):
         Year,
         Month,
         Day,
         Weekday,
         Hour,
         Minute,
         Second,
     }

     /// Relative temporal expression: an anchor plus an optional signed nanosecond offset.
     #[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Eq, PartialEq, Hash)]
     pub struct TemporalMacro {
         pub anchor: TemporalAnchor,
         #[serde(default)]
         pub offset_ns: i128,
     }
     ```
   - Exact UTC resolution rules (evaluated once per execution against `now_utc_ns`):
     - **Instant anchors** (all accept signed duration offsets `[+-] <u64><unit>` with units `ns`, `ms`, `s`, `m`, `h`, `d`, `w`, checked `i128` arithmetic, e.g., `@now - 7d`, `@todayStart + 12h`, `@monthStart - 1d`):
       - `@now`: `DatetimeKey(now_ns + offset_ns)`
       - `@todayStart` / `@todayEnd`: `today.start_of_day_utc_ns() + offset_ns` / `today.end_of_day_utc_ns() + offset_ns`
       - `@weekStart` / `@weekEnd`: ISO-8601 week Monday `00:00:00Z` / Sunday `23:59:59.999999999Z` (weekday `0=Mon..6=Sun` via `(today.0 + 3).rem_euclid(7)` since `1970-01-01` was Thursday) `+ offset_ns`
       - `@monthStart` / `@monthEnd`: `YYYY-MM-01T00:00:00Z` / `YYYY-MM-<last_day>T23:59:59.999999999Z` `+ offset_ns`
       - `@yearStart` / `@yearEnd`: `YYYY-01-01T00:00:00Z` / `YYYY-12-31T23:59:59.999999999Z` `+ offset_ns`
     - **Calendar period anchors** (resolve to `DatePeriod`, reject non-zero `offset_ns` with `Err(Error::InvalidPredicate("duration offsets apply only to instant temporal macros"))`):
       - `@today`: `today ..= today`
       - `@yesterday`: `(today - 1) ..= (today - 1)`
       - `@tomorrow`: `(today + 1) ..= (today + 1)`
       - `@thisWeek`: ISO Monday ..= Sunday containing `today`
       - `@thisMonth`: `YYYY-MM-01 ..= YYYY-MM-<last_day>`
       - `@thisYear`: `YYYY-01-01 ..= YYYY-12-31`
     - **PocketBase integer calendar-part anchors** (resolve to `BoundValue::Number(NumberKey::from_u64(...))`, reject non-zero `offset_ns`):
       - `@year` (`1..=9999`), `@month` (`1..=12`), `@day` (`1..=31`), `@weekday` (`0 = Sunday ..= 6 = Saturday`, matching PocketBase!), `@hour` (`0..=23`), `@minute` (`0..=59`), `@second` (`0..=59`).
       - Lets users write `year = @year`, `year >= @year`, etc., on plain numeric fields with zero scans on indexed numeric fields!
   - Add `#[serde(default)] pub now_utc_ns: Option<i128>` to `Query<'a>` (`crates/core/src/query/mod.rs`). During `bind` / `bind_file` / `execute`, compute `let now_ns = query.now_utc_ns.unwrap_or_else(current_utc_ns);` ONCE per execution and resolve every `TemporalMacro` into `BoundValue::{Datetime, DatePeriod, Number}`!
4. **Cross-representation compatibility & PocketBase quoted string coercion (JSON strings + native `Event`s + typed fields + `@file.modified`/`@file.created`):**
   - **Native `Event` values (`Event::{Date, Time, Datetime, Ip}`):** match directly against their corresponding `BoundValue` (`Date` vs `Date`/`DatePeriod`, `Datetime` vs `Datetime`/`Date`/`DatePeriod`, `Time` vs `Time`, `Ip` vs `Ip`/`Cidr`) with zero string parsing!
   - **JSON string values (`Event::Text(s)`) in scanner (`predicate.rs:event_matches`):**
     - `(Event::Text(s), BoundValue::Date(d))` -> tries `DateKey::parse(s)` first; if that fails and `DatetimeKey::parse(s)` succeeds, compares against `[d.start_of_day_utc_ns(), d.end_of_day_utc_ns()]`! So `created >= 2026-01-01` works on BOTH `"2026-01-15"` AND `"2026-01-15 10:30:00Z"` / `"2026-01-15T10:30:00Z"`.
     - `(Event::Text(s), BoundValue::DatePeriod(p))` -> tries `DateKey::parse(s)` (date interval check), else `DatetimeKey::parse(s)` (UTC nanosecond interval check).
     - `(Event::Text(s), BoundValue::Time(t))` -> tries `TimeKey::parse(s)`.
     - `(Event::Text(s), BoundValue::Datetime(dt))` -> parses `DatetimeKey::parse(s)` (both RFC3339 `T` and PocketBase space-separated UTC!).
     - `(Event::Text(s), BoundValue::Ip(ip))` -> parses `IpKey::parse(s)`.
     - `(Event::Text(s), BoundValue::Cidr(cidr))` -> parses `IpKey::parse(s)` and checks `cidr.contains(ip)`.
     - If `Event::Text(s)` fails to parse as the target domain type -> returns `Ok(false)` (never errors the query!).
   - **PocketBase-style quoted strings on configured typed fields (100% index/scanner parity!):**
     - Pass `field_types: &BTreeMap<Path, FieldType>` (from `Settings`, stored on `Collection` and `FileCollection`) into `plan::bind` / `Predicate::new`!
     - When a predicate has `Literal::String(s)` on a path whose configured `FieldType` is:
       - `FieldType::Datetime`: coerce `s` at bind time via `DatetimeKey::parse(s)` -> `BoundValue::Datetime`, else `DateKey::parse(s)` -> `BoundValue::Date`, else `DatePeriod::parse_year_month(s)` -> `BoundValue::DatePeriod` (if none match and `comparison` is not `Contains`/`NotContains`, return `Err(Error::InvalidPredicate("expected a datetime or date literal"))`; keep `~`/`~i` working as string pattern match!).
       - `FieldType::Date`: coerce `s` via `DateKey::parse(s)` -> `BoundValue::Date`, else `DatePeriod::parse_year_month(s)` -> `BoundValue::DatePeriod`.
       - `FieldType::Time`: coerce `s` via `TimeKey::parse(s)` -> `BoundValue::Time`.
       - `FieldType::Ip`: coerce `s` via `CidrRange::parse(s)` -> `BoundValue::Cidr`, else `IpKey::parse(s)` -> `BoundValue::Ip`.
     - Because coercion happens **at bind time**, BOTH `FieldIndex` (exact O(log N) lookup) AND the scanner (`event_matches`) see the exact same `BoundValue` — so PocketBase-style `created >= "2026-01-01 00:00:00.000Z"` and `created >= "2026-01-01"` hit `AccessRoute::Exact` (`0` scans!) AND guarantee 100% scanner/index parity, while plain `FieldType::Auto` string fields remain completely untouched!
   - **Metadata timestamps (`@file.modified` and `@file.created`):**
     - Unify `BoundValue::Timestamp(i128)` into `BoundValue::Datetime(DatetimeKey)`!
     - Accept `Literal::Datetime`, `Literal::Date`, `Literal::DatePeriod`, `Literal::TemporalMacro`, quoted RFC3339 or PocketBase space-separated `Literal::String`, and integer Unix seconds `Literal::Number` on `@file.modified` / `@file.created`!
     - So `@file.modified >= @todayStart`, `@file.modified >= @monthStart && @file.modified <= @monthEnd`, `@file.modified >= "2026-01-01 00:00:00"`, `@file.modified = 2026-03`, and `@file.modified >= @now - 7d` ALL run in O(1) on catalog metadata with **0 file scans**!
5. **Typed Field Indexing (`FieldType` on `Settings`) & Wire Encoding (`flat.rs`):**
   - Add `pub enum FieldType { Auto, Date, Time, Datetime, Ip }` (`#[derive(Default)]` = `Auto`). *(Note: `Path` and `PathStep` already derive `Ord, PartialOrd` on `main`.)*
   - Add `#[serde(default)] pub field_types: BTreeMap<Path, FieldType>` to `Settings` (`crates/core/src/collection.rs:10-13`) and add builder helper `Settings::with_field_type(mut self, path: Path, ty: FieldType) -> Self`.
     - *(Note to implementer: ~120 `Settings { fields, auto_fts }` literals exist in tests/examples; update them mechanically to include `field_types: BTreeMap::new()` or `..Settings::default()` in Commit 1.)*
   - During indexing (`walk.rs` / `projection.rs`):
     - When receiving a native typed `Event::{Date(d), Time(t), Datetime(dt), Ip(ip)}`: always index as `ScalarKey::{Date(d), Time(t), Datetime(dt), Ip(ip)}` (even under `FieldType::Auto`!) AND feed its canonical formatted text into `BigramBuilder` when `auto_fts == true`.
     - When field `i` has `FieldType::Date | Time | Datetime | Ip` and receives `Event::Text(s)`:
       - Attempt `parse_typed_key(field_type, s) -> Option<ScalarKey>`.
       - If `Some(typed_key)`: insert `typed_key` into the field dictionary (and still feed raw `s` to `BigramBuilder` for FTS!).
       - If `None` (malformed string value in a record): fall back cleanly to `ScalarKey::String(s)` so ingestion NEVER crashes on dirty records!
     - `FieldSegment` records `field_type: FieldType` (persisted as 1 byte in `manifest.bin` settings and hashed in `schema_hash`, NOT needed in segment flags byte!).
   - **`ScalarKey` enum order & `flat.rs` wire tags (PRESERVING ALL EXISTING RANGES!):**
     - Place the 4 new `ScalarKey` variants **AFTER `NonEmptyObject`**:
       ```rust
       pub enum ScalarKey {
           Null,
           Bool(bool),
           Number(NumberKey),
           String(String),
           EmptyArray,
           NonEmptyArray,
           EmptyObject,
           NonEmptyObject,
           Date(DateKey),
           Time(TimeKey),
           Datetime(DatetimeKey),
           Ip(IpKey),
       }
       ```
     - Wire tags in `crates/core/src/storage/flat.rs`:
       - `TAG_DATE = 8`: `[8, (days ^ i32::MIN).to_be_bytes()]` (5 bytes fixed)
       - `TAG_TIME = 9`: `[9, nanos.to_be_bytes()]` (9 bytes fixed)
       - `TAG_DATETIME = 10`: `[10, (nanos ^ i128::MIN).to_be_bytes()]` (17 bytes fixed)
       - `TAG_IP_V4 = 11`: `[11, bits.to_be_bytes()]` (5 bytes fixed)
       - `TAG_IP_V6 = 12`: `[12, bits.to_be_bytes()]` (17 bytes fixed)
     - **CRITICAL BEAUTY:** Every single one of tags `8..=12` is order-preserving big-endian bytes, so `cmp_encoded(a, b)` is simply `a.cmp(b)` (0 decoding during binary search!), AND all existing `Bool`/`Number`/`String` range bounds (`[String(""), EmptyArray)`) stay 100% unchanged!
     - Update all `<= TAG_NON_EMPTY_OBJECT` assertions in `flat.rs` (`L136`, `L376`, `L423`) to `<= TAG_IP_V6`.
     - **Facets & Evidence integration (already on `main`!):**
       - Update `crates/core/src/query/facet.rs`: when `req.prefix.is_none()`, enumerate BOTH `0..4` (`Null..String`, respecting `include_null`) AND `8..=12` (`Date..Ip`), skipping container tags `4..=7`, and map `ScalarKey::{Date, Time, Datetime, Ip}` to `Value::{Date, Time, Datetime, Ip}` (and update `FacetPage::merge`'s container guard from `key >= ScalarKey::EmptyArray` to `key.is_container()`!).
       - Update `crates/core/src/query/evidence.rs`: handle `Event::{Date, Time, Datetime, Ip}` in `walk` and `predicate_match` (formatting canonical text for `value` and matching FTS/regex spans on native typed events too!).
   - **Indexed query routing (`crates/core/src/storage/field.rs`):**
     - `FieldIndex` stores `field_type: FieldType` (derived from `Settings`).
     - When `field_type == FieldType::Date` and predicate has `BoundValue::Date` or `BoundValue::DatePeriod`: **exact O(log N) range lookup (`AccessRoute::Exact`)!**
     - When `field_type == FieldType::Time` and predicate has `BoundValue::Time`: **exact lookup (`AccessRoute::Exact`)!**
     - When `field_type == FieldType::Datetime` and predicate has `BoundValue::Datetime`, `BoundValue::Date` (widened to UTC day range), or `BoundValue::DatePeriod` (widened to UTC range): **exact O(log N) range lookup (`AccessRoute::Exact`)!**
     - When `field_type == FieldType::Ip` and predicate has `BoundValue::Ip` or `BoundValue::Cidr` (exact `[start..=end]` inclusive range for `=`): **exact O(log N) lookup (`AccessRoute::Exact`)!**
     - When `field_type == FieldType::Auto` and predicate has a domain literal:
       - Check `let no_strings = !self.has_terminal_array && self.stores.iter().all(|s| !s.direct_strings);` (uses existing `FieldSegment` flags — zero new flag bits!).
       - If `no_strings` (e.g. a native loader emitting `Event::{Date, Time, Datetime, Ip}` with zero string values anywhere in the field): serve **`AccessRoute::Exact`** (`0` scans!) directly from the dictionary (`Time` -> `TAG_TIME`, `Datetime` -> `TAG_DATETIME`, `Ip`/`Cidr` -> `TAG_IP_V4`/`TAG_IP_V6`, and `Date`/`DatePeriod` -> union of `TAG_DATE` range and UTC-widened `TAG_DATETIME` range)!
       - Otherwise (`direct_strings || has_terminal_array`, e.g. schemaless JSON strings under `FieldType::Auto`): return `Err(ScanReason::UnsupportedComparison)` so it safely falls back to the scanner (which handles BOTH native `Event`s and `Event::Text` parsing on the fly without missing string-encoded dates/IPs).
   - **Sorting on typed fields:**
     - `FieldIndex` with `FieldType::Date | Time | Datetime | Ip` and `scalar_order == true` supports `SortRoute::Indexed` directly in true chronological / numeric IP order with **0 file scans**!
     - `query/sort.rs` (`Key` enum) adds `Date(DateKey)`, `Time(TimeKey)`, `Datetime(DatetimeKey)`, `Ip(IpKey)` so resident `Collection` computed sorts handle native `Event::{Date, Time, Datetime, Ip}` cleanly!
6. **Persistence format version bump (`crates/core/src/ingestion/files/persist.rs` & `persist_codec.rs`):**
   - Bump `SEG_FORMAT_VERSION` from `3` -> `4`.
   - Bump `MANIFEST_FORMAT_VERSION` from `6` -> `7` (main is currently at `6` after `facet-dictionary-api`), persisting `FieldType` (1 byte per field: `0=Auto, 1=Date, 2=Time, 3=Datetime, 4=Ip`) in `encode_settings_fields` / `decode_settings_fields` (or a parallel `encode_field_types` section so `seen_paths` reuse of `encode_settings_fields` stays untouched!) and hashing `field_types` in `schema_hash` (`persist_codec.rs:103-127`)!
   - **IMPORTANT PERSISTENCE GOTCHA:** Remember `manifest.bin` v6 reuses `encode_settings_fields` for `catalog.seen_paths`! Keep `encode_settings_fields` / `decode_settings_fields` unchanged and add a small dedicated `encode_field_types` / `decode_field_types` (count `u32` + `(path, type_tag: u8)` entries) in `manifest.bin` so `seen_paths` serialization stays 100% clean!
7. **Unambiguous Parser Rules (`crates/core/src/query/parser.rs`):**
   - Check in `operand()` BEFORE `word()` splits on `:`:
     1. `@` followed by one of the 22 exact macro keywords (`now`, `todayStart`, `todayEnd`, `weekStart`, `weekEnd`, `monthStart`, `monthEnd`, `yearStart`, `yearEnd`, `today`, `yesterday`, `tomorrow`, `thisWeek`, `thisMonth`, `thisYear`, `year`, `month`, `day`, `weekday`, `hour`, `minute`, `second` — case-insensitive, next char not `alphanumeric | '_' | '.'`), optionally followed by signed duration offset(s) `[+-] <digits><unit>`.
        - Remember: `@file.*`, `@record.*`, and `@root` are NOT macro names — they continue to parse as `Operand::Field(Target::...)`!
     2. Unquoted structured literal lookahead (`try_domain_literal()`): saves `self.pos`, scans raw token chars `[0-9a-fA-FTtZz:./+-]` (stopping before whitespace or `),&|'"[]!<>~=`), and succeeds ONLY if the token parses cleanly as:
        - `DatetimeKey` (`YYYY-MM-DD[Tt]HH:MM:SS...`)
        - `DateKey` (`YYYY-MM-DD`, exact len 10)
        - `DatePeriod` (`YYYY-MM`, exact len 7)
        - `TimeKey` (`HH:MM` or `HH:MM:SS[.fff]`, contains `:`, no `-`, no `/`)
        - `CidrRange` (contains `/` and valid IPv4 or IPv6 prefix)
        - `IpKey::V4` (exact 3 `.` and 4 valid decimal octets)
        - `IpKey::V6` (contains `::` or `>= 2` colons and valid IPv6)
        - On failure, restores `self.pos` and falls through to existing `word()` logic!
        - **Malformed domain-like literal diagnostics:** If the token clearly looks like a malformed ISO date (`^\d{4}-\d{2}-\d{2}`), malformed CIDR (`^\d+\.\d+\.\d+\.\d+/`), or unknown `@macro` (other than `@file.*`/`@record.*`/`@root`), return a clear `Error::FilterSyntax` (never silently treat `2026-13-45` as a field name!).
     3. Update `crates/core/src/query/filter.test.rs:311-312` where `"x = 2026-01-01"` and `"x = @now"` were previously listed as deferred errors -> replace with genuinely malformed `"x = 2026-13-45"` and `"x = @unknown"`.

### Explicit Non-Goals

- Do **not** add IANA named timezone databases (`America/New_York`, `Europe/Berlin` DST rules); RFC3339 fixed UTC offsets (`Z`, `+02:00`, `-05:00`) and UTC calendar periods cover all deterministic storage and comparison needs with zero tzdb bloat.
- Do **not** auto-infer `FieldType` from JSON strings during `FieldType::Auto` ingestion (avoids accidental misclassification of strings like `"1.2.3.4"` version numbers or `"10:20"` ratios; typed indexing is explicit via `Settings.field_types` / `obj.json`).
- Do **not** add calendar duration units like `+ 1M` (months) or `+ 1y` (years) with ambiguous day lengths; stick to exact fixed units `ns`, `ms`, `s`, `m`, `h`, `d`, `w`.

---

## 3. Detailed Architecture & Step-by-Step Implementation Specification

Follow `docs/human/coding_style.md` and `docs/human/TIGER_STYLE.md` throughout:
- Doc-comment every `struct` and `enum`, plus every subtle invariant.
- Put all tests in separate `*.test.rs` files.
- Keep every function `<= 70` lines and every line `<= 100` columns.
- Average at least 2 assertions per function and `const _: () = { ... };` for calendar/tag constants.
- Zero `unsafe` code.

---

### Step 1: Domain Type Modules (`crates/core/src/model/temporal.rs` & `ip.rs`)

1. Create `crates/core/src/model/temporal.rs` + `temporal.test.rs`:
   - Move/generalize Hinnant's civil-days formulas from `crates/core/src/query/timestamp.rs` into `DateKey::{from_ymd, to_ymd, parse, format, parse_year_month, start_of_day_utc_ns, end_of_day_utc_ns, weekday_iso}`.
   - Implement `TimeKey::{from_hms_nanos, parse, format}`.
   - Implement `DatetimeKey::{parse, format, parse_unix_seconds, from_system_time}` (reused by `query/metadata.rs` so `query/timestamp.rs` can be deleted or thinned to a 10-line adapter!).
   - Implement `DatePeriod::{new, contains_date, contains_datetime, cmp_date, cmp_datetime, utc_ns_bounds}`.
   - Implement `TemporalAnchor`, `TemporalMacro`, `parse_duration_ns(token: &str) -> Option<i128>`, and `TemporalMacro::resolve(&self, now_utc_ns: i128) -> Result<ResolvedTemporal, Error>` (`enum ResolvedTemporal { Instant(DatetimeKey), Period(DatePeriod), Integer(u64) }`).
2. Create `crates/core/src/model/ip.rs` + `ip.test.rs`:
   - Implement `IpKey::{parse, format, is_v4, is_v6}` delegating to `Ipv4Addr::from_str` / `Ipv6Addr::from_str` (strict RFC syntax, zero custom regexes).
   - Implement `CidrRange::{parse, new, bounds, contains}` with overflow-safe bitmasks (explicitly tested for `/0`, `/1`, `/31`, `/32`, `/64`, `/127`, `/128`).
3. Extend `Event<'a>` (`crates/core/src/model/record.rs:27-37`), `Literal<'a>` (`crates/core/src/model/literal.rs:19-27`), and `ScalarKey` (`crates/core/src/model/mod.rs:21-31`):
   - Add `Date(DateKey)`, `Time(TimeKey)`, `Datetime(DatetimeKey)`, `Ip(IpKey)` to `Event<'a>` and `ScalarKey` (plus `ScalarKey::is_container(&self) -> bool`).
   - Add variants to `Literal<'a>`:
     - `Date(DateKey)`
     - `Time(TimeKey)`
     - `Datetime(DatetimeKey)`
     - `DatePeriod(DatePeriod)`
     - `TemporalMacro(TemporalMacro)`
     - `Ip(IpKey)`
     - `Cidr(CidrRange)`
   - Update `Literal::as_serializable`, `Literal::compare_scalar`, `Literal::equals`, `Literal::from_record`, `impl Record for Literal` (emitting native `Event::{Date, Time, Datetime, Ip}`!), `any_span` (`record.rs`), and `crates/core/src/lib.rs` re-exports (`DateKey`, `DatePeriod`, `DatetimeKey`, `FieldType`, `IpKey`, `CidrRange`, `TemporalAnchor`, `TemporalMacro`, `TimeKey`).

---

### Step 2: Storage Wire Encoding, Typed Indexing & Persistence (`flat.rs`, `field.rs`, `walk.rs`, `projection.rs`, `repack.rs`, `persist.rs`, `persist_codec.rs`)

1. **`crates/core/src/collection.rs`:**
   - Define `FieldType { Auto, Date, Time, Datetime, Ip }` and add `pub field_types: BTreeMap<Path, FieldType>` to `Settings` (plus `Settings::field_type(&self, path: &Path) -> FieldType` and `Settings::with_field_type`). Also store `field_types: BTreeMap<Path, FieldType>` on `Collection` (so `Collection::execute` / `explain` / `facets` / `evidence` can pass it into `plan::bind`).
   - Update existing `Settings { ... }` literals in workspace tests/examples.
2. **`crates/core/src/storage/flat.rs`:**
   - Add constants `TAG_DATE = 8`, `TAG_TIME = 9`, `TAG_DATETIME = 10`, `TAG_IP_V4 = 11`, `TAG_IP_V6 = 12` with `const _: ()` assertions on byte lengths (`5`, `9`, `17`, `5`, `17`).
   - Update `key_tag`, `encoded_key_len`, `encode_key`, `encode_event`, `cmp_encoded`, `cmp_encoded_to_key`, `decode_key`.
   - Add `FlatFieldBuilder::push_typed_event(slot, event, field_type)` (encodes native `Event::{Date, Time, Datetime, Ip}` directly; parses `Event::Text` when `field_type != Auto`, falling back to `push_event` on malformed strings).
3. **`crates/core/src/storage/walk.rs` & `projection.rs`:**
   - Store `field_types: Vec<FieldType>` on `Routes` (indexed by field ID, O(1) lookup).
   - In `IndexSink::scalar` and `ProjectSink::scalar`: handle native `Event::{Date, Time, Datetime, Ip}` directly (and feed formatted text to `BigramBuilder` when `auto_fts == true`); when `field_type != FieldType::Auto` and `scalar` is `Event::Text(s)`, attempt `parse_typed_key(field_type, s)` and push the typed `ScalarKey` if `Some` (falling back to `ScalarKey::String` if `None`). When `field_type != FieldType::Auto`, `FieldIndex::prepare` returns `Err(ScanReason::UnsupportedComparison)` for `Modifier::Length`.
4. **`crates/core/src/storage/field.rs`:**
   - Store `field_type: FieldType` on `FieldIndex` (and pass through `build.rs` & `repack.rs`).
   - Update `FieldIndex::prepare` and `FieldIndex::lookup` to support:
     - `BoundValue::Date`, `Time`, `Datetime`, `Ip` exact/range lookups when matching `self.field_type` (assert `range_bounds` stays strictly within the matching tag family!).
     - `BoundValue::Cidr(cidr)` (`=` on `FieldType::Ip`): exact inclusive range `[ScalarKey::Ip(start), ScalarKey::Ip(end)]`! (`!=` returns `Err(UnsupportedComparison)` for scanner fallback.)
     - `BoundValue::DatePeriod(p)` and `BoundValue::Date(d)` on `FieldType::Date` or `FieldType::Datetime`:
       - `=`: exact inclusive range `[start..=end]` (`AccessRoute::Exact`!).
       - `<`, `<=`, `>`, `>=`: exact single-bound range against `start` or `end` (`AccessRoute::Exact`!).
       - `!=`: `Err(UnsupportedComparison)` (scanner fallback).
5. **`crates/core/src/ingestion/files/persist.rs` & `persist_codec.rs`:**
   - Bump `SEG_FORMAT_VERSION` (`3 -> 4`) and `MANIFEST_FORMAT_VERSION` (`6 -> 7`).
   - Keep `encode_settings_fields` / `decode_settings_fields` unchanged (used by `seen_paths`) and add `encode_field_types` / `decode_field_types` in `manifest.bin` (count `u32` + `(path, type_tag: u8)` entries), and hash `settings.field_types` in `schema_hash`.

---

### Step 3: Parser, Binding, Scanner, Facets, Evidence & Metadata Integration (`parser.rs`, `term.rs`, `predicate.rs`, `metadata.rs`, `plan.rs`, `facet.rs`, `evidence.rs`, `sort.rs`)

1. **`crates/core/src/query/mod.rs`:**
   - Add `#[serde(default)] pub now_utc_ns: Option<i128>` to `Query<'a>`.
2. **`crates/core/src/query/parser.rs`:**
   - Implement `try_temporal_macro(&mut self) -> Result<Option<TemporalMacro>, Error>` (all 22 PocketBase-compatible macros + optional signed duration offsets) and `try_domain_literal(&mut self) -> Result<Option<Literal<'a>>, Error>` called at the top of `operand()` before `word()`.
   - Update `filter.test.rs:311-312`.
3. **`crates/core/src/query/term.rs`, `plan.rs`, `predicate.rs`, `metadata.rs`:**
   - Replace `BoundValue::Timestamp(i128)` with `Date(DateKey)`, `Time(TimeKey)`, `Datetime(DatetimeKey)`, `DatePeriod(DatePeriod)`, `Ip(IpKey)`, `Cidr(CidrRange)`.
   - Pass `now_utc_ns: i128` and `field_types: &BTreeMap<Path, FieldType>` into `plan::bind_with_context` / `BoundTerm::bind` / `Predicate::new`:
     - Resolve every `Literal::TemporalMacro` once per execution into `BoundValue::{Datetime, DatePeriod, Number}`.
     - Coerce PocketBase-style quoted `Literal::String(s)` operands on typed fields (`FieldType::{Date, Time, Datetime, Ip}`) and `@file.modified`/`@file.created` at bind time (skipping coercion for `~`/`!~`/`~i`/`!~i` pattern comparisons).
   - Update `event_matches` (`predicate.rs`) to handle both native `Event::{Date, Time, Datetime, Ip}` and `Event::Text(s)` against all 6 new `BoundValue` variants.
   - Update `Metadata::match_fast_literal` (`metadata.rs`) to evaluate `BoundValue::{Datetime, Date, DatePeriod}` directly against `hit.version.modified` / `created` with 0 heap allocations and 0 file opens!
4. **`crates/core/src/query/facet.rs`, `evidence.rs`, `sort.rs`:**
   - `facet.rs`: enumerate `8..=12` alongside `0..4` (skipping container sentinels `4..=7`) when `req.prefix.is_none()`, map to `Value::{Date, Time, Datetime, Ip}`, and use `key.is_container()` in `FacetPage::merge`.
   - `evidence.rs`: emit formatted canonical text & FTS/regex spans for native `Event::{Date, Time, Datetime, Ip}`.
   - `sort.rs`: add `Key::{Date, Time, Datetime, Ip}` for resident computed sorting on native typed events.

---

### Step 4: CLI & TUI Exhaustive Value Handling & `obj.json` Config (`crates/cli/`)

1. **`crates/cli/src/config.rs`:**
   - Add optional `#[serde(default)] pub field_types: BTreeMap<String, FieldType>` to `CollectionConfigFile` (values: `"auto" | "date" | "time" | "datetime" | "ip"`), parsed into `Settings.field_types`!
2. **Update all exhaustive `Value` matches across `crates/cli`:**
   - `crates/cli/src/output.rs:415-466` (`summarize_value`, `compact_scalar`) — format using `DateKey::format`, `TimeKey::format`, `DatetimeKey::format`, `IpKey::format`, etc.
   - `crates/cli/src/runner.rs:724-751` (`compare_sort_values`) — ensure `Value::compare_scalar` handles `Date`, `Time`, `Datetime`, `Ip`.
   - `crates/cli/src/tui/record.rs:19-25, 198-216, 356-398` (`ValueKind`, `walk_value`, `find_matching_string_field`).
   - `crates/cli/src/tui/view.rs:1657-1665` (`value_color`).

---

## 4. Incremental Commit Plan

1. **Commit 1 (`model + Settings`):** Add `model/temporal.rs`, `model/ip.rs`, tests, `Literal`/`ScalarKey`/`FieldType` extensions, `Ord` on `Path`, and `Settings.field_types`.
2. **Commit 2 (`storage + persist`):** Add `flat.rs` tags `8..=12`, `walk.rs`/`projection.rs` typed indexing, `field.rs` exact range/CIDR/period lookups, and `persist.rs`/`persist_codec.rs` format bump + persistence round-trip tests.
3. **Commit 3 (`parser + predicate + metadata`):** Add unquoted domain literals & `@now`/`@todayStart`/`@thisWeek` macros in `parser.rs`, `Query.now_utc_ns`, `event_matches`, and `Metadata::match_fast_literal` + comprehensive unit tests.
4. **Commit 4 (`cli + tui + bench`):** Wire `obj.json` `field_types`, update exhaustive `Value` renderers in `crates/cli`, and add temporal & IP benchmark regression cases to `bench_musenalm_json`.

---

## 5. Verification, Unit Test Matrix & Benchmark Regression Plan

### Required Commands
```bash
cargo fmt --check
cargo test --workspace --all-targets --all-features
cargo test -p obj-core --no-default-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo run --release --example bench_musenalm_json -p obj-loader-json
```

### Required Unit Tests
1. **`temporal.test.rs`:** Leap years (`2000-02-29` valid, `1900-02-29` invalid, `2024-02-29` valid, `2025-02-29` invalid), pre-epoch dates (`1787-01-01`), `DateKey` round-trip (`from_ymd` <-> `to_ymd`), timezone offsets (`2026-01-01T02:00:00+02:00 == 2026-01-01T00:00:00Z`), PocketBase space-separated UTC (`"2026-01-01 00:00:00.000Z" == "2026-01-01 00:00:00" == "2026-01-01T00:00:00Z"`), nanosecond fractional padding (`.5` = `500_000_000`, `.000000001` = `1`), all 22 `@macro` anchors (`@now`, `@todayStart`/`End`, `@weekStart`/`End`, `@monthStart`/`End`, `@yearStart`/`End`, `@today`, `@yesterday`, `@tomorrow`, `@thisWeek`, `@thisMonth`, `@thisYear`, `@year`, `@month`, `@day`, `@weekday`, `@hour`, `@minute`, `@second`) on Monday/Thursday/Sunday/year-boundary/leap-day `now_utc_ns`, duration arithmetic (`+`/`-` for all 7 units `ns..w`).
2. **`ip.test.rs`:** IPv4 & IPv6 parsing/formatting/ordering (`V4 < V6`), CIDR normalization (`192.168.1.42/24` -> `192.168.1.0/24`), boundary prefixes `/0`, `/1`, `/31`, `/32`, `/64`, `/127`, `/128` (zero shift overflow!).
3. **`flat.test.rs` & `persist.test.rs`:** Wire round-trip and `cmp_encoded` order parity for tags `8..=12` (including negative `DateKey` / `DatetimeKey` pre-1970!), persistence save/open/mmap/refresh/compact round-trip (preserving `seen_paths` and `field_types`), old `SEG_FORMAT_VERSION = 3` / `MANIFEST_FORMAT_VERSION = 6` rejected cleanly.
4. **`filter.test.rs`, `facet.test.rs`, `evidence.test.rs` & `metadata.test.rs`:**
   - Native `Record` emitting `Event::{Date, Time, Datetime, Ip}` directly: works for predicates, FTS/regex, facets, evidence, and sorting under `FieldType::Auto` AND typed indexes.
   - Scanner vs `FieldType::Date`/`Time`/`Datetime`/`Ip` index parity (`AccessRoute::Exact`, 0 scans!) for `=`, `!=`, `<`, `<=`, `>`, `>=`, CIDR `= 10.0.0.0/8`, date period `= 2026-03`, PocketBase quoted strings (`created >= "2026-01-01 00:00:00"` and `created >= "2026-01-01"`), `@monthStart`..`@monthEnd`, `@now - 7d`, and `year = @year` with fixed `Query.now_utc_ns`.
   - Native `Event::{Date, Time, Datetime, Ip}` loader test under `FieldType::Auto`: verify 0-scan `AccessRoute::Exact` when the field has no strings (including `Date` matching both `Event::Date` and `Event::Datetime`, plus CIDR `= 10.0.0.0/8`), safe scanner fallback when mixed with `Event::Text("2026-01-01")`, sorted `SortRoute::Indexed`, `facets()`, `collect_evidence()`, and FTS/regex matching canonical formatted text (e.g. `"2026-01"`, `/192\.168\./`).
   - Dirty string value (`"not-a-date"`) inside a `FieldType::Date` field does NOT fail build and does NOT falsely match date queries.
   - `@file.modified >= @todayStart`, `@file.modified >= @monthStart && @file.modified <= @monthEnd`, `@file.modified >= "2026-01-01 00:00:00"`, `@file.modified = 2026-03`, `@file.modified >= @now - 7d` execute with 0 file scans.

### Required Benchmark Regression Cases (`crates/loader-json/examples/bench_musenalm_json/main.rs`)
1. Add `@file.modified >= @now - 36500d` and `@file.modified < 2099-01-01` metadata temporal queries asserting `0` candidate scans and `0` file opens.
2. Add a small in-benchmark typed `Datetime` + `Ip` synthetic collection verification (e.g., 1,000 records with `FieldType::Datetime` and `FieldType::Ip`) asserting `AccessRoute::Exact` (`0` scans) for `ts >= 2026-01-01T00:00:00Z`, `ts = 2026-03`, and `ip = 10.0.0.0/8`.
3. Verify the 150-query Musenalm pass has zero regression vs base revision.


## Implementation report

Completed on 2026-12-01 on `integration/structured-domain-types` from `b54ff7369d`. The integration worktree is `/home/simon/source/obj-integration-structured-domain-types` and is retained for merge review. All implementation commits were made directly on that branch.

| Commit | Changes |
| --- | --- |
| `b1b1bcc93b` | Native event and literal types, Gregorian and IP parsing, calendar anchors, field type declarations. |
| `bb72e82f60` | Ordered domain keys, typed ingestion, range and CIDR access, schema persistence and cache tests. |
| `8f07d0a2b1` | Query parsing and binding, fixed execution clock, metadata comparisons, scanning, sorting, facets and evidence. |
| `b7a71bb42b` | CLI configuration, merged collection ordering, TUI display and release benchmark cases. |

Native loaders can emit dates, times, UTC instants and IP addresses directly. JSON fields use declared types for indexing and sorting. Malformed strings retain their original text. Temporal and CIDR operands work with either native events or parsable text. Stored field declarations participate in the schema hash. Segment version 4 and manifest version 7 require rebuilding older caches. No dependencies were added.

**Approved layout deviation.** On x86-64, a Rust program measuring `size_of::<obj_core::Event>()` against each checkout returned 40 bytes on the base and 48 bytes with the new variants. The user approved retaining the specified public types and the 48-byte layout. Canonical native text for search and evidence uses a fixed 64-byte stack buffer.

### Verification

- `cargo fmt --check` passed.
- `cargo test --workspace --all-targets --all-features` passed all 333 tests. Coverage includes native and mixed dictionaries, fixed-clock binding, exact index and scan parity, metadata-only filters with the source file removed, heap and mmap cache reopening, refresh, compaction, and cross-collection CLI sorting and evidence.
- `cargo test -p obj-core --no-default-features` passed 155 unit tests and three doctests.
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` passed.
- `cargo run --release --example bench_musenalm_json -p obj-loader-json` passed all 150 fixture count and page-size checks. Both metadata filters matched 4,928 records with zero scans and zero file opens. On 1,000 synthetic files, the indexed datetime threshold, March period and IPv4 CIDR returned 800, 200 and 500 hits respectively, each with exact access, zero scans and zero file opens.
- Twelve warm release runs per revision alternated execution order against the same Musenalm fixture on x86_64 Linux with rustc 1.100.0. Median time for the 150-query pass was 697.62 ms on the base and 667.77 ms on the integration branch, 4.3% lower. Every measured run verified the expected counts and page sizes.

There were no subordinate worktrees or outstanding implementation issues. The original task was untracked. Its specification is preserved above.
