//! Moves each room's state from the legacy compressed snapshots into the state
//! manifold's maps.
//!
//! The census reads every snapshot reference and files each referenced snapshot
//! under the room its root layer's create event names; the legacy reader gives
//! each snapshot's state as manifold cells, and the builder writes each room's
//! versions into a sink.

pub mod build;
pub mod census;
pub mod legacy;
pub mod sink;
#[cfg(test)]
mod tests;
