//! The identity of one test appservice and the registration built from it.
//!
//! The appservice harness declares this module and re-exports `Bridge`. A test
//! that sets a registration field the harness leaves at its default includes
//! this module by path and registers directly with the service. A binary
//! declares it one way, never both, since each declaration compiles its own
//! `Bridge`. It names only external crates, so it compiles at either module path.

use tuwunel_core::ruma::api::appservice::{
	Namespace, Namespaces, Registration, RegistrationInit,
};

/// The identity and namespaces of one test appservice.
///
/// An absent pattern leaves that namespace empty, and `registration` gives
/// both patterns the same exclusivity.
pub(crate) struct Bridge<'a> {
	/// Registration id; the homeserver token is derived from it.
	pub(crate) id: &'a str,

	/// Token the appservice authenticates its requests with.
	pub(crate) token: &'a str,

	/// Localpart of the appservice's own user.
	pub(crate) sender_localpart: &'a str,

	/// Pattern of the user ids it claims, if any.
	pub(crate) users: Option<&'a str>,

	/// Pattern of the room aliases it claims, if any.
	pub(crate) aliases: Option<&'a str>,
}

impl Bridge<'_> {
	/// Build the registration `register_appservice_with_exclusivity` registers.
	///
	/// A test that sets a field the harness leaves at its default updates the
	/// result, then registers it through the service itself.
	pub(crate) fn registration(&self, exclusive: bool) -> Registration {
		let namespace = |regex: &str| Namespace::new(exclusive, regex.to_owned());
		let namespaces = Namespaces {
			users: self.users.map(namespace).into_iter().collect(),
			aliases: self.aliases.map(namespace).into_iter().collect(),
			..Default::default()
		};

		RegistrationInit {
			id: self.id.to_owned(),
			url: None,
			as_token: self.token.to_owned(),
			hs_token: format!("{}-hs-token", self.id),
			sender_localpart: self.sender_localpart.to_owned(),
			namespaces,
			rate_limited: None,
			protocols: None,
		}
		.into()
	}
}
