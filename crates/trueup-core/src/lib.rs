//! # trueup-core
//!
//! The engine-neutral heart of trueup: values, comparison profiles,
//! canonical encoding, digests, key ordering and the catalog model.
//!
//! This crate performs no I/O and has no async runtime, so it compiles to
//! WebAssembly unchanged. See `ARCHITECTURE.md` at the repository root.

pub mod catalog;
pub mod codec;
pub mod decimal;
pub mod fingerprint;
pub mod normalize;
pub mod profile;
pub mod row;
pub mod value;

pub use catalog::{Catalog, Column, ForeignKey, Table, TableName};
pub use codec::{CODEC_VERSION, Fingerprint, canonical_eq, key_cmp, row_digest, value_cmp};
pub use decimal::Decimal;
pub use normalize::{ColumnRule, comparison_type, prepare};
pub use profile::{FloatMode, Precision, Profile, UnicodeForm};
pub use row::{RowComparator, RowOutcome};
pub use value::{LogicalType, Value};
