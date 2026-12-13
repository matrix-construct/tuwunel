//! Web Push pushers, which deliver through browser push services (RFC 8030).
//!
//! The server signs each request to a push service with its VAPID key (RFC
//! 8292), which the push service binds every subscription to.

mod ack;
mod body;
mod deliver;
mod push;
mod register;
mod request;
#[cfg(test)]
mod tests;
mod vapid;

pub use self::request::Answer;
pub(super) use self::{
	ack::Acked,
	deliver::Notice,
	register::{Activation, decode_pusher, same_binding},
	vapid::Vapid,
};
