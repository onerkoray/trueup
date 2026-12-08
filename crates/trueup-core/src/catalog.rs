//! Engine-neutral schema model, filled by the connectors.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::value::LogicalType;

/// A possibly schema-qualified table name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TableName {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
}

impl TableName {
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self { schema: schema.map(str::to_owned), name: name.to_owned() }
    }

    /// Parses `schema.table` or `table`.
    pub fn parse(s: &str) -> Self {
        match s.split_once('.') {
            Some((schema, name)) => Self::new(Some(schema), name),
            None => Self::new(None, s),
        }
    }
}

impl fmt::Display for TableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.schema {
            Some(s) => write!(f, "{s}.{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    /// Native type as the engine spells it (`timestamp(3) with time zone`).
    /// Used for literal casts when rendering SQL.
    pub type_name: String,
    pub logical: LogicalType,
    pub nullable: bool,
    /// Fixed-width blank-padded character type (`CHAR(n)`).
    #[serde(default)]
    pub fixed_char: bool,
    /// Computed by the engine; compared, but never written.
    #[serde(default)]
    pub generated: bool,
    /// `GENERATED ALWAYS AS IDENTITY`: inserts need an override clause.
    #[serde(default)]
    pub identity_always: bool,
    /// The type as declared, with its length, precision or scale
    /// (`varchar(80)`, `decimal(10,2)`, `datetime2(3)`), when the engine's
    /// catalog records more than `type_name` says. Informational: nothing in
    /// comparison or SQL rendering reads it; tools that recreate a schema do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: TableName,
    pub ref_columns: Vec<String>,
    /// Constraint can be deferred to commit time.
    #[serde(default)]
    pub deferrable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub name: TableName,
    pub columns: Vec<Column>,
    /// Primary key column names in key order. Empty when the table has none.
    pub primary_key: Vec<String>,
    #[serde(default)]
    pub foreign_keys: Vec<ForeignKey>,
    #[serde(default)]
    pub unique: Vec<Vec<String>>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub tables: Vec<Table>,
}

impl Catalog {
    /// Finds a table; an unqualified name matches any schema if unambiguous.
    pub fn find(&self, name: &TableName) -> Option<&Table> {
        if name.schema.is_some() {
            return self.tables.iter().find(|t| &t.name == name);
        }
        let mut hits = self.tables.iter().filter(|t| t.name.name == name.name);
        let first = hits.next()?;
        if hits.next().is_some() { None } else { Some(first) }
    }
}
