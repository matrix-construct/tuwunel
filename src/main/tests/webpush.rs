#![cfg(test)]

//! Tests Web Push end to end on booted servers.
//!
//! The cases boot in turn, and each restart phase boots in a child process,
//! since a database closed by this process stays locked to it.

use tuwunel_core::Result;

use self::{
	ack::acknowledgement,
	advertise::{advertisement, phase},
	deliver::delivery,
	phases::child_phase,
	register::registration,
	transport::transport,
};

mod client;
mod fixture;

#[path = "client/get.rs"]
mod get;

#[path = "webpush/harness.rs"]
mod harness;

#[path = "client/membership.rs"]
mod membership;

#[path = "fixture/obligations.rs"]
mod obligations;

#[path = "fixture/phases.rs"]
mod phases;

#[path = "fixture/push_service.rs"]
mod push_service;

#[path = "client/put.rs"]
mod put;

#[path = "fixture/queue.rs"]
mod queue;

#[expect(dead_code)] // Its push service needs neither the shared options nor a name.
#[path = "fixture/stub.rs"]
mod stub;

#[path = "webpush/ack.rs"]
mod ack;

#[path = "webpush/advertise.rs"]
mod advertise;

#[path = "webpush/deliver.rs"]
mod deliver;

#[path = "webpush/register.rs"]
mod register;

#[path = "webpush/transport.rs"]
mod transport;

/// Runs every case, each on a server of its own.
///
/// One test holds them all because a restart phase's child runs every test
/// in this binary.
#[test]
fn webpush() -> Result {
	if let Some((name, database)) = child_phase() {
		return phase(&name, &database);
	}

	registration()?;
	acknowledgement()?;
	delivery()?;
	transport()?;

	advertisement()
}
