//! Writes of a room's state versions, staged into the caller's write.
//!
//! A version's rows are staged together in one write the caller commits, so a
//! version is stored whole or not at all.

mod chain;
mod rows;
mod side;
mod stage;

pub use self::{
	chain::{Chained, Prepared},
	rows::{Change, Put, Row, version_rows},
	side::Grouped,
	stage::{Handles, Staged},
};
