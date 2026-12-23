//! Hasura metadata, read into the document `PGRST_GRAPHQL_METADATA` takes.
//!
//! Translation and nothing else. What a role may see is enforced in
//! `postrust-graphql`, from the document this crate produces; nothing here
//! decides a request. That split is deliberate: a binary built without this
//! crate loses a way of *writing* the document, not the layer that reads it.
//!
//! The reference for every rule here is `scripts/hasura-names.py`, which this
//! crate replaces once it agrees with it on the same inputs. Where the two
//! differ on purpose is listed in [`source`]; the largest is inherited roles,
//! which only this crate converts.
//!
//! Four places metadata comes from, one shape it is reduced to:
//!
//! | source | read by |
//! |---|---|
//! | an export, `hasura metadata export -o json` or the `/v1/metadata` reply | [`source::from_export`] |
//! | a metadata directory, as the Hasura CLI lays it out | [`source::from_directory`] |
//! | migration commands, `create_select_permission` and the rest, applied in order | [`source::from_commands`] |
//! | `hdb_catalog.hdb_metadata` in a database | `source::from_database` (`database` feature) |
//!
//! [`load`] reads and converts the two that are on disk in one call, and
//! `load_from_database` (`database` feature) the last.

pub mod convert;
mod error;
mod inherit;
mod load;
pub mod source;
mod value;
mod yaml;

pub use convert::{convert, Converted, Warning};
pub use error::Error;
#[cfg(feature = "database")]
pub use load::load_from_database;
pub use load::{load, Source};
