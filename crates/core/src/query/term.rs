use std::cmp::Ordering;

use crate::{Literal, Record};

use crate::model::NumberKey;

use super::{Comparison, Error, Term, text::Needle};

/// The logical value of a query literal. Decimal comparisons share the same
/// normalization for in-memory scans and backend preparation.
pub(crate) enum BoundValue<'a> {
    Null,
    Bool(bool),
    Number(NumberKey),
    Date(crate::DateKey),
    Time(crate::TimeKey),
    Datetime(crate::DatetimeKey),
    Ip(crate::IpKey),
    DatePeriod(crate::DatePeriod),
    Cidr(crate::CidrRange),

    Text(&'a str),
    Folded(String),
    Pattern(super::predicate::Pattern),
    Container(&'a Literal<'a>),
}

/// A predicate validated once, with its literal prepared for repeated comparison.
pub(crate) enum BoundTerm<'query> {
    Regex(std::sync::Arc<super::regex::CompiledRegex>),
    Predicate(super::predicate::Predicate<'query>),
    Fts(Needle<'query>),
}

impl<'query> BoundTerm<'query> {
    #[cfg(test)]
    pub(crate) fn bind(term: &'query Term) -> Result<Self, Error> {
        Self::bind_with(term, &Default::default(), 0)
    }
    pub(crate) fn bind_with(
        term: &'query Term,
        types: &super::plan::FieldTypes,
        now: i128,
    ) -> Result<Self, Error> {
        Ok(match term {
            Term::And(_) | Term::Or(_) | Term::Not(_) => unreachable!("planner binds leaves"),
            Term::Predicate {
                path,
                comparison,
                quantifier,
                operand,
            } => Self::Predicate(super::predicate::Predicate::new(
                path,
                *comparison,
                *quantifier,
                operand,
                path.data()
                    .and_then(|p| types.get(p))
                    .copied()
                    .unwrap_or_default(),
                now,
            )?),
            Term::ModifiedPredicate {
                path,
                modifier,
                comparison,
                quantifier,
                operand,
            } => Self::Predicate(super::predicate::Predicate::modified(
                path,
                *modifier,
                *comparison,
                *quantifier,
                operand,
            )?),
            Term::FtsRegex { pattern, flags } => Self::Regex(std::sync::Arc::new(
                super::regex::CompiledRegex::new(pattern, *flags)?,
            )),
            Term::Fts { needle, case } => Self::Fts(Needle::new(needle, *case)?),
        })
    }

    pub(crate) fn matches(&self, record: &dyn Record, folded: &mut String) -> Result<bool, Error> {
        match self {
            Self::Predicate(p) => p.matches(record, folded),
            Self::Regex(regex) => {
                crate::model::record::any_span(record, 0, &mut |s| regex.matcher.is_match(s))
            }
            Self::Fts(needle) => needle.matches(record, folded),
        }
    }
}

impl<'a> BoundValue<'a> {
    pub(super) fn new(literal: &'a Literal<'_>, comparison: Comparison) -> Result<Self, Error> {
        if matches!(literal, Literal::Cidr(_))
            && !matches!(comparison, Comparison::Eq | Comparison::Ne)
        {
            return Err(Error::InvalidPredicate("CIDR ranges support only = and !="));
        }
        if comparison.is_contains() {
            if let Literal::String(s) = literal {
                return Ok(Self::Pattern(super::predicate::Pattern::new(
                    s,
                    comparison.contains_case(),
                )));
            }
            return Err(Error::InvalidPredicate(
                "contains requires a string operand",
            ));
        }
        Ok(match literal {
            Literal::Date(v) => Self::Date(*v),
            Literal::Time(v) => Self::Time(*v),
            Literal::Datetime(v) => Self::Datetime(*v),
            Literal::DatePeriod(v) => Self::DatePeriod(*v),
            Literal::Ip(v) => Self::Ip(*v),
            Literal::Cidr(v) => Self::Cidr(*v),
            Literal::TemporalMacro(_) => unreachable!("resolved at binding"),
            Literal::Null => BoundValue::Null,
            Literal::Bool(b) => BoundValue::Bool(*b),
            Literal::Number(n) => BoundValue::Number(NumberKey::parse(n)?),
            Literal::String(s) => BoundValue::Text(s),
            Literal::Array(_) | Literal::Object(_) => {
                literal.validate(0)?;
                BoundValue::Container(literal)
            }
        })
    }
}

impl Comparison {
    pub(crate) fn is_contains(self) -> bool {
        matches!(
            self,
            Self::Contains
                | Self::NotContains
                | Self::ContainsInsensitive
                | Self::NotContainsInsensitive
        )
    }

    pub(crate) fn contains_case(self) -> super::CaseSensitivity {
        match self {
            Self::ContainsInsensitive | Self::NotContainsInsensitive => {
                super::CaseSensitivity::Insensitive
            }
            _ => super::CaseSensitivity::Sensitive,
        }
    }

    pub(crate) fn is_range(self) -> bool {
        matches!(self, Self::Lt | Self::Le | Self::Gt | Self::Ge)
    }

    pub(crate) fn matches_order(self, order: Ordering) -> bool {
        match self {
            Self::Eq => order.is_eq(),
            Self::Ne => order.is_ne(),
            Self::Lt => order.is_lt(),
            Self::Le => order.is_le(),
            Self::Gt => order.is_gt(),
            Self::Ge => order.is_ge(),
            _ => unreachable!("contains uses pattern matching"),
        }
    }
}

impl BoundValue<'_> {
    pub(crate) fn domain_match(&self, event: crate::Event, c: Comparison) -> Option<bool> {
        use crate::{DatePeriod, Event, FieldType};
        let ty = match self {
            Self::Date(_) | Self::DatePeriod(_) => FieldType::Date,
            Self::Datetime(_) => FieldType::Datetime,
            Self::Time(_) => FieldType::Time,
            Self::Ip(_) | Self::Cidr(_) => FieldType::Ip,
            _ => return None,
        };
        let event = if let Event::Text(s) = event {
            let parsed = ty.parse_event(s).or_else(|| {
                (ty == FieldType::Date)
                    .then(|| FieldType::Datetime.parse_event(s))
                    .flatten()
            });
            let Some(v) = parsed else { return Some(false) };
            v
        } else {
            event
        };
        let order = match (event, self) {
            (Event::Date(a), Self::Date(b)) => a.cmp(b),
            (Event::Date(a), Self::DatePeriod(p)) => p.cmp_date(a),
            (Event::Datetime(a), Self::Date(b)) => {
                DatePeriod { start: *b, end: *b }.cmp_datetime(a)
            }
            (Event::Datetime(a), Self::DatePeriod(p)) => p.cmp_datetime(a),
            (Event::Datetime(a), Self::Datetime(b)) => a.cmp(b),
            (Event::Time(a), Self::Time(b)) => a.cmp(b),
            (Event::Ip(a), Self::Ip(b)) => a.cmp(b),
            (Event::Ip(a), Self::Cidr(b)) if a.is_v4() == b.net.is_v4() => {
                return Some(b.contains(a) == (c == Comparison::Eq));
            }
            _ => return Some(false),
        };
        Some(!c.is_contains() && c.matches_order(order))
    }
}
