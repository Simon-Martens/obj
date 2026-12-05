mod content;
mod content_json;
mod extract;
mod report;
mod routes;
mod scan_plan;
pub(crate) use scan_plan::ScanBatch;
#[cfg(feature = "file-ingestion")]
pub(crate) use {scan_plan::WorkerContext, syntax::FsStatCache};

mod unique;
pub(crate) use report::Execution;
pub(crate) use routes::Coverage;
mod index_eval;
mod plan;
mod record_eval;
mod scalar;
pub use plan::CompiledSchema;
mod syntax;
mod wire;
use wire::{enum_values, path_string};
/// Maximum UTF-8 / binary payload bytes decoded by a single `content` constraint (1 MiB).
pub const SCHEMA_CONTENT_BYTES_MAX: usize = 1024 * 1024;
/// Maximum nesting depth of recursive `content.schema` constraints inside one compiled [`Schema`].
pub const SCHEMA_CONTENT_DEPTH_MAX: usize = 4;
/// Maximum nesting depth of a [`Schema`] tree.
pub const SCHEMA_DEPTH_MAX: usize = 32;
/// Maximum total field/element nodes inside one compiled [`Schema`].
pub const SCHEMA_RULES_MAX: usize = 1024;
/// Maximum allowed literal values inside a single `enum` constraint.
pub const SCHEMA_ENUM_VALUES_MAX: usize = 4096;
/// Default maximum violations retained per record before setting `truncated = true`.
pub const SCHEMA_VIOLATIONS_DEFAULT: usize = 32;
/// Hard ceiling on `SchemaOptions::max_violations_per_record`.
pub const SCHEMA_VIOLATIONS_MAX: usize = 1024;
/// Default maximum UTF-8 bytes retained for `FieldViolation::actual_value`.
pub const SCHEMA_VALUE_BYTES_DEFAULT: usize = 256;
/// Hard ceiling on `SchemaOptions::max_value_bytes`.
pub const SCHEMA_VALUE_BYTES_MAX: usize = 4096;
/// Maximum unique filesystem paths cached during one validation/query execution.
pub(crate) const FS_STAT_CACHE_MAX: usize = 65_536;
/// Maximum UTF-8 byte length of a URL, email, or filesystem path accepted by syntax validators.
pub(crate) const SYNTAX_VALUE_BYTES_MAX: usize = 4096;

const _: () = {
    assert!(SCHEMA_CONTENT_BYTES_MAX > 0);
    assert!(SCHEMA_CONTENT_DEPTH_MAX > 0 && SCHEMA_CONTENT_DEPTH_MAX <= SCHEMA_DEPTH_MAX);
    assert!(SCHEMA_DEPTH_MAX > 0 && SCHEMA_DEPTH_MAX <= 64);
    assert!(SCHEMA_RULES_MAX > 0);
    assert!(SCHEMA_ENUM_VALUES_MAX > 0);
    assert!(SCHEMA_VIOLATIONS_DEFAULT > 0 && SCHEMA_VIOLATIONS_DEFAULT <= SCHEMA_VIOLATIONS_MAX);
    assert!(SCHEMA_VALUE_BYTES_DEFAULT > 0 && SCHEMA_VALUE_BYTES_DEFAULT <= SCHEMA_VALUE_BYTES_MAX);
    assert!(FS_STAT_CACHE_MAX > 0);
    assert!(SYNTAX_VALUE_BYTES_MAX > 0);
};

/// Declarative schema describing expected structure, data types, and value constraints for records.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Schema {
    /// Root node specification (typically `SchemaType::Object`).
    pub root: FieldSchema,
}

/// Expected scalar, domain, or container type of a schema node.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(from = "wire::SchemaKind")]
pub enum SchemaType {
    /// Accepts any non-null value (or null when `nullable` is true).
    #[default]
    Any,
    /// Must be `null`.
    Null,
    /// Must be a boolean.
    Bool,
    /// Must be any decimal number.
    Number,
    /// Must be a whole decimal number (`NumberKey::is_integer()`).
    Integer,
    /// Must be a string (see `SchemaOptions::strict_scalar_tags`).
    String,
    /// Must be a calendar date (`YYYY-MM-DD`).
    Date,
    /// Must be a civil time (`HH:MM[:SS[.fff]]`).
    Time,
    /// Must be a UTC/offset datetime.
    Datetime,
    /// Must be an IPv4 or IPv6 address.
    Ip,
    /// Must be an identifier scalar (`Event::Id`, or `Event::Text` when non-strict).
    Id,
    /// Must be a valid URL string.
    Url,
    /// Must be a valid email address string.
    Email,
    /// Must be a valid file path (and optionally exist as a file on disk).
    File,
    /// Must be a valid directory path (and optionally exist as a directory on disk).
    Directory,
    /// Must be a relation scalar (`Event::Relation`), optionally constrained to one target
    /// collection.
    Relation {
        /// When `Some(name)`, every relation value must target collection `name`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// Must be a JSON/record array, optionally validating each element and array length.
    Array,
    /// Must be a JSON/record object, optionally validating named child fields.
    Object,
    /// Must match at least one of the listed scalar/container types (flat union; nested `OneOf`
    /// rejected).
    OneOf(Vec<SchemaType>),
}

/// Optional numeric range bounds encoded as exact decimal tokens (parsed to `NumberKey` on
/// compile).
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NumberConstraint {
    pub min: Option<String>,
    pub max: Option<String>,
    pub exclusive_min: Option<String>,
    pub exclusive_max: Option<String>,
    /// Exact positive decimal divisor (e.g. `"0.01"`, `"5"`, `"2.5"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiple_of: Option<String>,
}

/// Optional inclusive and exclusive range bounds for `Date`, `Time`, and `Datetime` fields.
///
/// Bound strings are parsed on [`Schema::compile`] using [`crate::DateKey::parse`],
/// [`crate::TimeKey::parse`], or [`crate::DatetimeKey::parse`] matching the node's temporal type.
/// `Datetime` bounds with non-UTC offsets (e.g. `+02:00`) are normalized to exact UTC instants.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TemporalConstraint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_min: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_max: Option<String>,
}

/// Optional string length and regex constraints (char count = `str::chars().count()`).
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StringConstraint {
    pub non_empty: bool,
    pub min_chars: Option<u64>,
    pub max_chars: Option<u64>,
    pub pattern: Option<String>,
}

/// Optional array cardinality and element-uniqueness constraints.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArrayConstraint {
    pub min_items: Option<u64>,
    pub max_items: Option<u64>,
    /// Require all elements within a single array instance to be distinct.
    pub unique_items: bool,
    /// Minimum elements matching `FieldSchema::contains` (defaults to `1` when `contains` is set;
    /// `Some(0)` is valid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_contains: Option<u64>,
    /// Maximum elements matching `FieldSchema::contains` (`None` = unbounded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_contains: Option<u64>,
}

/// String-to-bytes transport encoding validated and decoded by [`ContentConstraint`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentEncoding {
    /// Strict RFC 4648 §4 standard base64 (`+`, `/`, canonical `=` padding).
    Base64,
    /// Strict RFC 4648 §5 URL-safe base64 (`-`, `_`, optional canonical `=` padding).
    Base64url,
    /// Even-length ASCII hexadecimal (`0-9`, `a-f`, `A-F`).
    Hex,
}

/// Media type validated against the decoded bytes of a string field.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ContentMediaType {
    /// Strict RFC 8259 UTF-8 JSON document (single root value, no trailing tokens).
    #[serde(rename = "application/json")]
    ApplicationJson,
    /// Valid UTF-8 byte sequence.
    #[serde(rename = "text/plain")]
    TextPlain,
    /// Arbitrary byte sequence (useful with `encoding` to validate binary payloads).
    #[serde(rename = "application/octet-stream")]
    ApplicationOctetStream,
}

/// Embedded content decoding, media-type validation, and recursive JSON schema validation.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContentConstraint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<ContentEncoding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<ContentMediaType>,
    /// Validate the parsed JSON value. Requires the `application/json` media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Box<FieldSchema>>,
}

/// Per-field override for `File` and `Directory` validation depth.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathCheck {
    /// Validate path string syntax only (never touch the filesystem).
    SyntaxOnly,
    /// Validate path syntax AND verify the path exists on disk with matching kind (file vs
    /// directory).
    Exists,
}

/// Complete specification for one field, array element, or root node.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FieldSchema {
    /// Expected type for this node.
    #[serde(rename = "type")]
    pub kind: SchemaType,
    /// When `true` on an object property, absence of the key is a `MissingRequired` violation.
    pub required: bool,
    /// When `true`, `null` is accepted without error (bypassing type/value constraints).
    pub nullable: bool,
    /// When `true`, every non-null scalar occurrence at this path must be unique across records.
    pub unique: bool,
    /// Optional allow-list of exact scalar values (non-empty when `Some`).
    #[serde(
        rename = "enum",
        default,
        with = "enum_values",
        skip_serializing_if = "Option::is_none"
    )]
    pub enum_values: Option<Vec<crate::Value>>,
    /// Numeric bounds (valid only when `kind` allows numbers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<NumberConstraint>,
    /// Exact bounds for the single temporal alternative at this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporal: Option<TemporalConstraint>,
    /// String length/regex constraints (valid only when `kind` allows string-like scalars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub string: Option<StringConstraint>,
    /// Array length / uniqueness constraints (valid only when `kind == SchemaType::Array`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub array: Option<ArrayConstraint>,
    /// Optional embedded content encoding / media type / JSON sub-schema for string-like scalars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentConstraint>,
    /// Match direct array elements against this schema for `contains`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<Box<FieldSchema>>,
    /// Element schema when `kind == SchemaType::Array`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<FieldSchema>>,
    /// Property schemas when `kind == SchemaType::Object`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fields: std::collections::BTreeMap<String, FieldSchema>,
    /// When `false` on an `Object` node, any key absent from `fields` is an `UnexpectedField`
    /// violation.
    #[serde(default = "default_true")]
    pub additional_fields: bool,
    /// Per-field filesystem existence policy for `File` / `Directory` (overrides
    /// `SchemaOptions::check_filesystem`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_check: Option<PathCheck>,
}

/// How schema validation interacts with query hit selection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaMode {
    /// Emit all query hits and attach a [`ValidationResult`] to each delivered hit.
    #[default]
    Annotate,
    /// Keep only query hits that satisfy the schema (`valid == true`).
    ValidOnly,
    /// Keep only query hits that fail the schema (`valid == false`), attaching their violations.
    InvalidOnly,
}

/// Which live records participate in `unique: true` duplicate detection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UniquenessScope {
    /// Check uniqueness across all live records in the collection.
    #[default]
    Collection,
    /// Check uniqueness only among live records matching the active query filter.
    QueryScope,
}

/// Execution options for standalone and query-integrated schema validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaOptions {
    pub mode: SchemaMode,
    /// Enable Level 2 value/syntax/enum/range/uniqueness/relation checks (default: `true`).
    pub check_values: bool,
    /// Enable Level 2b local filesystem existence & kind checks for `File`/`Directory` (default:
    /// `false`).
    pub check_filesystem: bool,
    /// Base directory for resolving relative `File`/`Directory` paths when checking filesystem
    /// existence.
    pub fs_base_dir: Option<std::path::PathBuf>,
    /// Verify `Relation` values resolve to at least one live target record on `FileIndex` (default:
    /// `true`).
    pub check_relations: bool,
    /// Require exact loader-emitted scalar tags instead of accepting plain `Event::Text` (default:
    /// `false`).
    pub strict_scalar_tags: bool,
    /// Permit scanning records for unindexed fields or deep structural rules (default: `true`).
    pub allow_scan: bool,
    /// Scope for `unique: true` constraints (default: `UniquenessScope::Collection`).
    pub uniqueness_scope: UniquenessScope,
    /// Maximum violations reported per record (`1..=SCHEMA_VIOLATIONS_MAX`, default: `32`).
    pub max_violations_per_record: usize,
    /// Maximum UTF-8 bytes retained for `FieldViolation::actual_value`
    /// (`0..=SCHEMA_VALUE_BYTES_MAX`, default: `256`).
    pub max_value_bytes: usize,
}

impl Default for SchemaOptions {
    fn default() -> Self {
        Self {
            mode: SchemaMode::Annotate,
            check_values: true,
            check_filesystem: false,
            fs_base_dir: None,
            check_relations: true,
            strict_scalar_tags: false,
            allow_scan: true,
            uniqueness_scope: UniquenessScope::Collection,
            max_violations_per_record: SCHEMA_VIOLATIONS_DEFAULT,
            max_value_bytes: SCHEMA_VALUE_BYTES_DEFAULT,
        }
    }
}

/// Runtime scalar or container kind observed on a record value.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActualType {
    Null,
    Bool,
    Number,
    String,
    Date,
    Time,
    Datetime,
    Ip,
    Id,
    Url,
    Email,
    File,
    Directory,
    Relation,
    Array,
    Object,
}

/// Specific reason a field or element failed schema validation.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ViolationKind {
    MissingRequired,
    NullNotAllowed,
    WrongType {
        expected: String,
        actual: ActualType,
    },
    InvalidFormat {
        expected: String,
        reason: String,
    },
    NotInEnum,
    TemporalOutOfRange {
        constraint: String,
    },
    NumberOutOfRange {
        constraint: String,
    },
    StringLengthOutOfRange {
        actual_chars: u64,
        min: Option<u64>,
        max: Option<u64>,
    },
    PatternMismatch {
        pattern: String,
    },
    ArrayLengthOutOfRange {
        actual_len: u64,
        min: Option<u64>,
        max: Option<u64>,
    },
    DuplicateArrayItem {
        index: u32,
    },
    DuplicateValue {
        occurrences: u64,
    },
    UnexpectedField,
    PathNotFound,
    PathWrongKind {
        expected: String,
        actual: String,
    },
    PathIoError {
        message: String,
    },
    DanglingRelation {
        collection: String,
        id: String,
    },
    WrongRelationTarget {
        expected: String,
        actual: String,
    },
    NumberNotMultipleOf {
        divisor: String,
    },
    ArrayContainsOutOfRange {
        matched_items: u64,
        min: u64,
        max: Option<u64>,
    },
    InvalidContentEncoding {
        encoding: ContentEncoding,
        reason: String,
    },
    InvalidContentMediaType {
        media_type: ContentMediaType,
        reason: String,
    },
}

/// One concrete schema violation on a record.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FieldViolation {
    /// Concrete path (resolved to `PathStep::Index(i)` for array elements when scanned;
    /// field path for index-only reports).
    #[serde(with = "path_string")]
    pub path: crate::Path,
    pub kind: ViolationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_value: Option<String>,
}

/// Structured validation result for one record.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValidationResult {
    pub valid: bool,
    pub violations: Vec<FieldViolation>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Execution strategy chosen for one schema rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationRoute {
    /// Proven via `FieldSegment.present` or tag-range binary search without iterating distinct
    /// values.
    IndexBitmap,
    /// Proven by checking distinct keys in `FlatFieldStore` (enum, syntax, range, integer, FS
    /// stat).
    IndexDictionary,
    /// Proven by checking posting cardinalities and merging dictionaries across segments.
    IndexUniqueness,
    /// Proven by resolving relation postings against target collection `FileCatalog`.
    IndexRelation,
    /// Proven via `SeenPathTrie` (no unexpected keys observed in collection).
    SeenPaths,
    /// Evaluated by streaming record traversal (`record_eval`).
    RecordScan,
}

/// Aggregate violation count for one compiled schema rule.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuleSummary {
    #[serde(with = "path_string")]
    pub path: crate::Path,
    pub route: ValidationRoute,
    pub violating_records: u64,
}

/// Collection-wide or query-scoped aggregate validation report.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SchemaSummary {
    pub checked: u64,
    pub valid: u64,
    pub invalid: u64,
    pub by_rule: Vec<RuleSummary>,
    pub candidates_scanned: u64,
    pub files_opened: u64,
    pub fs_stats_performed: u64,
    pub elapsed_ns: u128,
}
fn default_true() -> bool {
    true
}
fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for FieldSchema {
    fn default() -> Self {
        Self {
            kind: SchemaType::Any,
            required: false,
            nullable: false,
            unique: false,
            additional_fields: true,
            enum_values: None,
            number: None,
            temporal: None,
            string: None,
            array: None,
            items: None,
            contains: None,
            content: None,
            fields: Default::default(),
            path_check: None,
        }
    }
}

impl ValidationResult {
    /// An exact validation result with no failed checks.
    pub fn valid() -> Self {
        Self {
            valid: true,
            violations: Vec::new(),
            truncated: false,
        }
    }
}
impl Default for ValidationResult {
    fn default() -> Self {
        Self::valid()
    }
}

#[cfg(test)]
#[path = "schema.test.rs"]
mod tests;

#[cfg(feature = "file-ingestion")]
pub(crate) use scalar::RelationLookup;
