//! Writes of a room's state versions, staged into the caller's write.
//!
//! A version's rows are staged together in one write the caller commits, so a
//! version is stored whole or not at all.

mod before;
mod chain;
mod rows;
mod side;
mod stage;

pub(super) use self::rows::{inserted, removed};
pub use self::{
	before::{Before, Derived, Prev},
	chain::{Chained, Prepared},
	rows::{Change, Current, Put, Row, current_rows, version_rows},
	side::Grouped,
	stage::{Handles, Staged},
};
