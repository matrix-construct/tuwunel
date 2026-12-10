//! Writes of a room's state versions, staged into the caller's write.
//!
//! A version's rows are staged together in one write the caller commits, so a
//! version is stored whole or not at all.

mod rows;

pub use self::rows::{Change, Put, Row, version_rows};
