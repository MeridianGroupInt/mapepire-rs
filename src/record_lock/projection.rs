//! Compile one parameterized statement and verify its exact row shape.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::{Failure, Key, LockColumn};

/// Select only the columns needed from the positioned row. This limits
/// returned data but does not guarantee narrower database privileges.
///
/// ```
/// let projection = mapepire::LockProjection::KeysOnly;
/// ```
#[derive(Clone, Default)]
pub enum LockProjection {
    /// Select every key column, in definition order.
    #[default]
    KeysOnly,
    /// Select exactly these distinct ordinary column names, in order.
    /// Omitted key components cannot be verified against the result.
    Columns(Vec<String>),
}

impl LockProjection {
    /// Select exactly the named columns, without adding any key columns.
    ///
    /// ```
    /// let projection = mapepire::LockProjection::columns(["ORG", "STATUS"]);
    /// ```
    #[must_use]
    pub fn columns(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Columns(names.into_iter().map(Into::into).collect())
    }
}

pub(super) struct Statement {
    pub sql: String,
    pub columns: Arc<[LockColumn]>,
    projection: Option<Vec<String>>,
}

fn quoted(name: &str) -> Result<String, Failure> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().enumerate().all(|(i, c)| {
            c.is_ascii_alphabetic()
                || matches!(c, b'#' | b'@' | b'$')
                || (i > 0 && (c.is_ascii_digit() || c == b'_'))
        })
    {
        return Err(Failure::InvalidConfig);
    }
    Ok(format!(r#""{name}""#))
}

fn quoted_list<'a>(names: impl Iterator<Item = &'a str>) -> Result<Vec<String>, Failure> {
    let mut seen = HashSet::new();
    let names = names
        .map(|name| {
            if !seen.insert(name) {
                return Err(Failure::InvalidConfig);
            }
            quoted(name)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if names.is_empty() {
        return Err(Failure::InvalidConfig);
    }
    Ok(names)
}

impl Statement {
    pub fn new(
        schema: &str,
        table: &str,
        columns: Vec<LockColumn>,
        projection: Option<LockProjection>,
    ) -> Result<Self, Failure> {
        if !columns.iter().all(LockColumn::valid_type) {
            return Err(Failure::InvalidConfig);
        }
        let keys = quoted_list(columns.iter().map(|c| c.name.as_str()))?;
        let projection = projection.map(|p| match p {
            LockProjection::KeysOnly => columns.iter().map(|c| c.name.clone()).collect(),
            LockProjection::Columns(names) => names
                .into_iter()
                .map(|n| n.to_ascii_uppercase())
                .collect::<Vec<_>>(),
        });
        let select = match &projection {
            Some(names) => quoted_list(names.iter().map(String::as_str))?.join(", "),
            None => "*".to_owned(), // Legacy single-INTEGER builder only.
        };
        let predicate = keys
            .iter()
            .map(|key| format!("{key} = ?"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = format!(
            "SELECT {select} FROM {}.{} WHERE {predicate} FOR UPDATE",
            quoted(schema)?,
            quoted(table)?
        );
        Ok(Self {
            sql,
            columns: columns.into(),
            projection,
        })
    }

    pub fn verify(&self, key: &Key, row: &mut Map<String, Value>, frame: &[u8]) -> bool {
        if let Some(names) = &self.projection
            && (names.len() != row.len() || names.iter().any(|n| !row.contains_key(n)))
        {
            return false;
        }
        let Ok(Envelope {
            data: [Fields(fields)],
        }) = serde_json::from_slice(frame)
        else {
            return false;
        };
        self.columns.iter().zip(key.0.iter()).all(|(column, part)| {
            match row.get_mut(&column.name) {
                None => self.projection.is_some(),
                Some(cell) => fields
                    .get(&column.name)
                    .is_some_and(|raw| column.verify(part, cell, raw.get())),
            }
        })
    }
}

// The general response decoder converts JSON numbers to Value and collapses
// duplicate fields. Re-read only the single lock row from its correlated frame.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    data: [Fields<'a>; 1],
}

struct Fields<'a>(HashMap<String, &'a RawValue>);

impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("one row with unique column names")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = HashMap::new();
                while let Some((name, value)) = map.next_entry::<String, &'de RawValue>()? {
                    if fields.insert(name, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate lock column"));
                    }
                }
                Ok(Fields(fields))
            }
        }
        d.deserialize_map(Unique)
    }
}
