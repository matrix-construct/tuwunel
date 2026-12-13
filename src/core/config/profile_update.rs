//! Defines how a sign-in refreshes a profile field from an identity provider.
//!
//! [`ProfileUpdate`] is the value of an identity provider's
//! `update_displayname` and `update_avatar` keys. The default follows the
//! provider while the field still holds the value the account and the provider
//! last agreed on.

use serde::Deserialize;

/// Selects when a sign-in writes a profile field from the provider's claims.
///
/// Under every value, a missing claim leaves its field unchanged, and a
/// picture that cannot be fetched leaves the avatar unchanged.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ProfileUpdate {
	/// Takes the field from the provider at registration only.
	Never,

	/// Follows the provider while the field still holds the value the account
	/// and the provider last agreed on, leaving one the user or an admin
	/// changed.
	#[default]
	IfMatching,

	/// Follows the provider at every sign-in, replacing any other value.
	Always,
}
