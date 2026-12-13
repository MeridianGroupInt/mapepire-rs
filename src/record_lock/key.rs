//! Typed record keys and canonical identities shared by admission and binding.

use std::fmt;
use std::sync::Arc;

use serde_json::Value;

use super::Failure;
use super::decimal::decimal;

/// One component of a unique base-table key, in SQL parameter order.
///
/// ```
/// use mapepire::LockColumn;
/// let key = [
///     LockColumn::fixed_char("ORG", 3),
///     LockColumn::integer("DOC#"),
/// ];
/// ```
#[derive(Clone)]
pub struct LockColumn {
    pub(super) name: String,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Integer,
    FixedChar(usize),
    Decimal { precision: usize, scale: usize },
}

impl LockColumn {
    /// A signed Db2 INTEGER column.
    ///
    /// ```
    /// let column = mapepire::LockColumn::integer("SEQ");
    /// ```
    #[must_use]
    pub fn integer(name: &str) -> Self {
        Self {
            name: name.to_ascii_uppercase(),
            kind: Kind::Integer,
        }
    }

    /// Fixed-width CHAR on a single-byte, case-sensitive code page. Supply
    /// the declared width. Only printable ASCII key values are supported.
    ///
    /// ```
    /// let column = mapepire::LockColumn::fixed_char("ORG", 3);
    /// ```
    #[must_use]
    pub fn fixed_char(name: &str, width: usize) -> Self {
        Self {
            name: name.to_ascii_uppercase(),
            kind: Kind::FixedChar(width),
        }
    }

    /// Exact DECIMAL column. Match the table's precision (1–63) and scale
    /// (0 through precision). Projected decimal keys are returned as strings
    /// with exactly the declared scale to preserve all significant digits.
    ///
    /// ```
    /// let column = mapepire::LockColumn::decimal("DOC#", 19, 2);
    /// ```
    #[must_use]
    pub fn decimal(name: &str, precision: usize, scale: usize) -> Self {
        Self {
            name: name.to_ascii_uppercase(),
            kind: Kind::Decimal { precision, scale },
        }
    }

    pub(super) fn valid_type(&self) -> bool {
        match self.kind {
            Kind::Integer => true,
            Kind::FixedChar(n) => (1..=32766).contains(&n),
            Kind::Decimal { precision, scale } => {
                (1..=63).contains(&precision) && scale <= precision
            }
        }
    }

    fn normalize(&self, value: &LockValue) -> Option<Part> {
        match (self.kind, &value.0) {
            (Kind::Integer, Part::Integer(i)) => Some(Part::Integer(*i)),
            (Kind::FixedChar(width), Part::Character(s)) => {
                let s = fixed_char(s, width)?;
                Some(Part::Character(s.into()))
            }
            (Kind::Decimal { precision, scale }, Part::Decimal(s)) => {
                decimal(s, precision, scale, false).map(Part::Decimal)
            }
            _ => None,
        }
    }

    /// Compare only projected components. The declared unique predicate
    /// and the opening ID identify components omitted by the caller.
    pub(super) fn verify(&self, part: &Part, cell: &mut Value, raw: &str) -> bool {
        match (self.kind, part) {
            (Kind::Integer, Part::Integer(i)) => cell.as_i64() == Some(i64::from(*i)),
            (Kind::FixedChar(width), Part::Character(s)) => {
                cell.as_str().and_then(|v| fixed_char(v, width)) == Some(s.as_str())
            }
            (Kind::Decimal { precision, scale }, Part::Decimal(s)) => {
                // Use the original number lexeme, never the decoded JSON float.
                let (text, numeric) = match cell {
                    Value::Number(_) => (raw, true),
                    Value::String(v) => (v.as_str(), false),
                    _ => return false,
                };
                if decimal(text, precision, scale, numeric).as_ref() != Some(s) {
                    return false;
                }
                *cell = Value::String(s.clone());
                true
            }
            _ => false,
        }
    }
}

fn fixed_char(text: &str, width: usize) -> Option<&str> {
    (text.len() <= width && text.bytes().all(|c| (b' '..=b'~').contains(&c)))
        .then(|| text.trim_end_matches(' '))
}

/// One non-null bound value. Types must match the corresponding [`LockColumn`].
/// Diagnostic output is redacted.
///
/// ```
/// use mapepire::LockValue;
/// let key = [LockValue::character("007"), LockValue::integer(1)];
/// ```
#[derive(Clone)]
pub struct LockValue(Part);

impl fmt::Debug for LockValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LockValue([REDACTED])")
    }
}

impl LockValue {
    /// Bind an INTEGER.
    ///
    /// ```
    /// let key = mapepire::LockValue::integer(42);
    /// ```
    #[must_use]
    pub fn integer(value: i32) -> Self {
        Self(Part::Integer(value))
    }

    /// Bind fixed-width character data. Right-padding spaces compare equal.
    /// Leading spaces and leading zeros are significant.
    ///
    /// ```
    /// let org = mapepire::LockValue::character("007");
    /// ```
    #[must_use]
    pub fn character(value: impl Into<String>) -> Self {
        Self(Part::Character(value.into()))
    }

    /// Bind exact base-ten text with an optional minus sign and decimal point.
    /// Exponents, missing digits and rounding are rejected during acquisition.
    ///
    /// ```
    /// let doc = mapepire::LockValue::decimal("12345678901234567.01");
    /// ```
    #[must_use]
    pub fn decimal(value: impl Into<String>) -> Self {
        Self(Part::Decimal(value.into()))
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum Part {
    Integer(i32),
    Character(String),
    Decimal(String),
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct Key(pub Arc<[Part]>);

impl Key {
    pub fn new(columns: &[LockColumn], values: &[LockValue]) -> Result<Self, Failure> {
        if columns.len() != values.len() {
            return Err(Failure::InvalidKey);
        }
        columns
            .iter()
            .zip(values)
            .map(|(c, v)| c.normalize(v).ok_or(Failure::InvalidKey))
            .collect::<Result<Arc<[_]>, _>>()
            .map(Self)
    }

    pub fn parameters(&self) -> Vec<Value> {
        self.0
            .iter()
            .map(|p| match p {
                Part::Integer(i) => Value::from(*i),
                Part::Character(s) | Part::Decimal(s) => Value::String(s.clone()),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{Key, LockColumn, LockValue};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]
        #[test]
        fn test_fixed_char_padding_preserves_significant_prefix(value in "[a-zA-Z0-9]{1,10}", pad in 0..10usize) {
            let columns = [LockColumn::fixed_char("C",20)];
            let key = |s:String| Key::new(&columns, &[LockValue::character(s)]).unwrap();
            let plain = key(value.clone());
            let padded = key(format!("{value}{}", " ".repeat(pad)));
            let leading_space = key(format!(" {value}"));
            let leading_zero = key(format!("0{value}"));
            prop_assert!(plain == padded);
            prop_assert_eq!(plain.parameters(), padded.parameters());
            prop_assert!(plain != leading_space);
            prop_assert!(plain != leading_zero);
        }
    }
}
