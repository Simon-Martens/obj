use crate::Error;
use std::cmp::Ordering;

/// Unicode Collation Algorithm comparison level.
#[derive(
    serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, Eq, PartialEq, Hash,
)]
#[serde(rename_all = "lowercase")]
pub enum CollationStrength {
    /// Base letters only (ignores accents and case: "a" == "Á" == "A").
    Primary,
    /// Base letters and diacritics (ignores case: "a" == "A" < "ä").
    Secondary,
    /// Base letters, diacritics, and case (CLDR default).
    #[default]
    Tertiary,
    /// Includes punctuation/shifted differences.
    Quaternary,
    /// Code-point tie-breaker after quaternary.
    Identical,
}

/// Locale-aware Unicode collation settings for one `Sort` key.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq, Hash)]
#[serde(deny_unknown_fields)]
pub struct SortCollation {
    /// BCP-47 locale identifier (e.g. `"de-DE"`, `"en-US"`, `"sv-SE"`, `"und"`).
    pub locale: String,
    /// UCA comparison strength (default: `CollationStrength::Tertiary`).
    #[serde(default)]
    pub strength: CollationStrength,
    /// Compare embedded digit runs numerically (`"item2" < "item10"`).
    #[serde(default)]
    pub numeric: bool,
}

impl SortCollation {
    /// Construct a collation spec for a BCP-47 `locale` with default `Tertiary` strength and
    /// non-numeric digit comparison.
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: locale.into(),
            strength: Default::default(),
            numeric: false,
        }
    }

    /// Override a strength supplied by the locale's Unicode ks extension.
    pub fn with_strength(mut self, strength: CollationStrength) -> Self {
        self.strength = strength;
        #[cfg(feature = "locale-sort")]
        if let Ok(mut locale) = self.locale.parse::<icu_locale::Locale>()
            && locale
                .extensions
                .unicode
                .keywords
                .remove(icu_locale::extensions::unicode::key!("ks"))
                .is_some()
        {
            self.locale = locale.to_string();
        }
        self
    }

    /// Parse a BCP-47 tag followed by optional strength and numeric modifiers.
    pub fn parse(spec: &str) -> Result<Self, Error> {
        let invalid = Error::InvalidPredicate("invalid collation specification");
        let mut parts = spec.split(':');
        let mut result = Self::new(parts.next().unwrap_or_default());
        if result.locale.is_empty() {
            return Err(invalid);
        }
        let mut strength = None;
        for modifier in parts {
            if modifier.eq_ignore_ascii_case("numeric") && !result.numeric {
                result.numeric = true;
            } else if strength.is_none() {
                strength = Some(modifier.parse()?);
            } else {
                return Err(invalid);
            }
        }
        if let Some(strength) = strength {
            result = result.with_strength(strength);
        }
        Ok(result)
    }
}

impl std::str::FromStr for CollationStrength {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        match s.to_ascii_lowercase().as_str() {
            "primary" => Ok(Self::Primary),
            "secondary" => Ok(Self::Secondary),
            "tertiary" => Ok(Self::Tertiary),
            "quaternary" => Ok(Self::Quaternary),
            "identical" => Ok(Self::Identical),
            _ => Err(Error::InvalidPredicate("invalid collation specification")),
        }
    }
}

/// A thread-safe ICU collator backed by static CLDR data.
#[derive(Clone)]
pub struct CompiledCollation {
    #[cfg(feature = "locale-sort")]
    inner: std::sync::Arc<icu_collator::CollatorBorrowed<'static>>,
    #[cfg(not(feature = "locale-sort"))]
    inner: std::convert::Infallible,
}

impl CompiledCollation {
    /// Compile a [`SortCollation`] into a thread-safe ICU collator.
    ///
    /// Returns [`Error::InvalidPredicate`] if the `locale-sort` feature is disabled or if
    /// `spec.locale` is not a valid BCP-47 tag.
    #[cfg(feature = "locale-sort")]
    pub fn compile(spec: &SortCollation) -> Result<Self, Error> {
        use icu_collator::{
            Collator, CollatorPreferences,
            options::{CollatorOptions, Strength},
            preferences::CollationNumericOrdering,
        };
        let locale = spec
            .locale
            .parse::<icu_locale::Locale>()
            .map_err(|_| Error::InvalidPredicate("invalid BCP-47 locale"))?;
        let mut prefs = CollatorPreferences::from(&locale);
        if spec.numeric {
            prefs.numeric_ordering = Some(CollationNumericOrdering::True);
        }
        let mut options = CollatorOptions::default();
        options.strength = Some(match spec.strength {
            CollationStrength::Primary => Strength::Primary,
            CollationStrength::Secondary => Strength::Secondary,
            CollationStrength::Quaternary => Strength::Quaternary,
            CollationStrength::Identical => Strength::Identical,
            CollationStrength::Tertiary => {
                let key = icu_locale::extensions::unicode::key!("ks");
                match locale
                    .extensions
                    .unicode
                    .keywords
                    .get(&key)
                    .map(|v| v.to_string())
                    .as_deref()
                {
                    Some("level1") => Strength::Primary,
                    Some("level2") => Strength::Secondary,
                    Some("level4") => Strength::Quaternary,
                    Some("identic") => Strength::Identical,
                    _ => Strength::Tertiary,
                }
            }
        });
        let inner = Collator::try_new(prefs, options)
            .map_err(|_| Error::InvalidPredicate("failed to initialize collator"))?;
        Ok(Self {
            inner: std::sync::Arc::new(inner),
        })
    }

    /// Compile a [`SortCollation`] (returns an error when the `locale-sort` feature is disabled).
    #[cfg(not(feature = "locale-sort"))]
    pub fn compile(_: &SortCollation) -> Result<Self, Error> {
        Err(Error::InvalidPredicate(
            "locale-aware sorting requires the locale-sort feature",
        ))
    }

    /// Compare two UTF-8 strings using this compiled Unicode collation.
    #[cfg(feature = "locale-sort")]
    pub fn compare(&self, left: &str, right: &str) -> Ordering {
        self.inner.compare(left, right)
    }

    /// Compare two UTF-8 strings (unreachable when the `locale-sort` feature is disabled).
    #[cfg(not(feature = "locale-sort"))]
    pub fn compare(&self, _: &str, _: &str) -> Ordering {
        match self.inner {}
    }
}

/// Direction and string comparator shared by all ordering phases of a query.
#[derive(Clone)]
pub(crate) struct CompiledSort {
    pub(crate) direction: crate::SortDirection,
    pub(crate) collation: Option<CompiledCollation>,
}

impl CompiledSort {
    pub(crate) fn compile_all(sorts: &[crate::Sort]) -> Result<Vec<Self>, Error> {
        sorts
            .iter()
            .map(|s| {
                Ok(Self {
                    direction: s.direction,
                    collation: s
                        .collation
                        .as_ref()
                        .map(CompiledCollation::compile)
                        .transpose()?,
                })
            })
            .collect()
    }

    pub(crate) fn direct(&self, order: Ordering) -> Ordering {
        if self.direction == crate::SortDirection::Descending {
            order.reverse()
        } else {
            order
        }
    }
}

#[cfg(test)]
#[path = "collation.test.rs"]
mod tests;
