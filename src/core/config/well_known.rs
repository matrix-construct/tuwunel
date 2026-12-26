//! Converts discovery configuration into Matrix API values.
//!
//! Helpers build support contacts, policies, registration terms, and MatrixRTC
//! transports from config. Endpoint handlers share these conversions.

use std::collections::BTreeMap;

use ruma::UserId;
#[expect(deprecated)]
use ruma::api::{
	client::{
		discovery::discover_support::{Contact, ContactRole},
		rtc::{LegacyLiveKitRtcTransport, RtcTransport},
		uiaa::{LoginTermsParams, PolicyDefinition, PolicyTranslation},
	},
	identity_service::tos::get_terms_of_service::v2::{LocalizedPolicy, Policies},
};
use tuwunel_macros::implement;
use url::Url;

use crate::{
	Result, err,
	error::inspect_log,
	utils::string::{is_namespaced_id, to_opaque_id},
};

/// Builds the support contacts advertised through well-known discovery.
///
/// Named contact entries come first. Legacy single-contact fields append one
/// additional contact when a support role is configured. A role or a key that
/// breaks its rules is corrected as [`published`] describes.
#[implement(super::WellKnownConfig)]
pub fn get_contacts(&self) -> impl Iterator<Item = Contact> + '_ {
	let single = self.support_role.iter().map(|role| {
		published(
			role,
			self.support_email.as_deref(),
			self.support_mxid.as_deref(),
			self.support_pgp_key.as_deref(),
		)
	});

	self.support_contact
		.values()
		.map(|contact| {
			published(
				&contact.role,
				contact.email_address.as_deref(),
				contact.matrix_id.as_deref(),
				contact.pgp_key.as_deref(),
			)
		})
		.chain(single)
}

/// Builds a contact as clients are given it.
///
/// A role outside its grammar becomes the catch-all `m.role.admin`. A key is
/// given as its parsed address, or left out when that cannot be published.
fn published(
	role: &ContactRole,
	email_address: Option<&str>,
	matrix_id: Option<&UserId>,
	pgp_key: Option<&str>,
) -> Contact {
	let role = Some(role)
		.filter(|role| is_namespaced_id(role.as_str()))
		.cloned()
		.unwrap_or(ContactRole::Admin);

	let pgp_key = pgp_key
		.and_then(|key| Url::parse(key).ok())
		.filter(is_publishable_key)
		.map(Into::into);

	Contact {
		role,
		email_address: email_address.map(ToOwned::to_owned),
		matrix_id: matrix_id.map(ToOwned::to_owned),
		pgp_key,
	}
}

/// Whether a support contact's key address can be given to clients.
///
/// A key fetched over plain `http` can be replaced on the way, and a `data:`
/// address holds the key itself, which MSC4439 forbids.
pub(super) fn is_publishable_key(address: &Url) -> bool {
	!matches!(address.scheme(), "http" | "data")
}

/// The address a user can turn to for help from the operator.
///
/// It is the support page, else the first contact that has an email address or
/// a Matrix ID, as a `mailto:` or `matrix.to` link. Contacts come in the order
/// [`Self::get_contacts`] lists them.
#[implement(super::WellKnownConfig)]
#[must_use]
pub fn support_uri(&self) -> Option<String> {
	let named = self
		.support_contact
		.values()
		.map(|contact| (&contact.email_address, &contact.matrix_id));

	let single = self
		.support_role
		.is_some()
		.then_some((&self.support_email, &self.support_mxid));

	self.support_page
		.as_ref()
		.map(ToString::to_string)
		.or_else(|| {
			named
				.chain(single)
				.find_map(|(email, user_id)| contact_uri(email.as_deref(), user_id.as_deref()))
		})
}

fn contact_uri(email: Option<&str>, user_id: Option<&UserId>) -> Option<String> {
	email
		.map(|address| format!("mailto:{address}"))
		.or_else(|| user_id.map(|user_id| user_id.matrix_to_uri().to_string()))
}

/// Builds the localized support policies advertised through discovery.
///
/// Outer map keys remain policy identifiers. Each configured language entry is
/// converted into the corresponding Matrix policy representation.
#[implement(super::WellKnownConfig)]
#[must_use]
pub fn get_policies(&self) -> BTreeMap<String, Policies> {
	self.support_policy
		.iter()
		.map(|(id, policy)| {
			let localized = policy
				.policy_translation
				.iter()
				.map(|(language, translation)| {
					(language.clone(), LocalizedPolicy::from(translation.clone()))
				})
				.collect();

			(id.clone(), Policies {
				version: policy.version.clone(),
				localized,
			})
		})
		.collect()
}

/// Builds registration terms parameters from configured policy documents.
///
/// Policy identifiers and language keys are preserved in the Matrix UIA shape.
/// A version outside its grammar is published in a form that fits.
/// An empty policy map returns `None` and does not require a terms stage.
#[implement(super::Config)]
#[must_use]
pub fn login_terms_params(&self) -> Option<LoginTermsParams> {
	let policies: BTreeMap<_, _> = self
		.registration_terms
		.iter()
		.map(|(id, policy)| {
			let translations = policy
				.translations
				.iter()
				.map(|(language, translation)| {
					let translation = PolicyTranslation::new(
						translation.name.clone(),
						translation.url.to_string(),
					);

					(language.clone(), translation)
				})
				.collect();

			let version = to_opaque_id(&policy.version).into_owned();

			(id.clone(), PolicyDefinition::new(version, translations))
		})
		.collect();

	(!policies.is_empty()).then(|| LoginTermsParams::new(policies))
}

/// Builds the MatrixRTC transports advertised to clients.
///
/// The operator's `rtc_transports` entries come first, in their order, then
/// the native LiveKit transport when `[global.livekit]` is set, then the legacy
/// `livekit_url` one; MSC4143 reads the list as the server's order of
/// preference. `.well-known/matrix/client`, `/rtc/transports` and the startup
/// check all read this one list.
#[implement(super::Config)]
#[inline]
pub fn rtc_transports(&self) -> Result<Vec<RtcTransport>> {
	self.well_known
		.get_transports(self.livekit.transport())
}

#[implement(super::WellKnownConfig)]
fn get_transports(&self, native: Option<RtcTransport>) -> Result<Vec<RtcTransport>> {
	let custom = self.rtc_transports.iter().map(|item| {
		let mut data = item
			.as_object()
			.cloned()
			.ok_or_else(|| err!("`rtc_transport` is not a valid object"))?;

		let transport_type = data
			.remove("type")
			.and_then(|v| v.as_str().map(str::to_owned))
			.ok_or_else(|| err!("`type` is not a valid string"))?;

		RtcTransport::new(&transport_type, data).map_err(|e| {
			err!(Config("global.well_known.rtc_transports", "Malformed value(s): {e:?}"))
		})
	});

	#[expect(deprecated)]
	let livekit_url = self.livekit_url.iter().cloned().map(|url| {
		Ok(RtcTransport::LegacyLiveKit(LegacyLiveKitRtcTransport::with_service_url(url)))
	});

	custom
		.chain(native.map(Ok))
		.chain(livekit_url)
		.collect::<Result<Vec<_>>>()
		.inspect_err(inspect_log)
}

#[cfg(test)]
mod tests {
	use serde_json::{json, to_value};

	use crate::{Result, config::WellKnownConfig};

	#[test]
	fn livekit_transport_keeps_service_url_wire() -> Result {
		let url = "https://livekit.example.org";
		let config = WellKnownConfig {
			livekit_url: Some(url.into()),
			..Default::default()
		};

		let transports = config.get_transports(None)?;

		assert_eq!(
			to_value(&transports[0])?,
			json!({
				"type": "livekit",
				"livekit_service_url": url,
			})
		);
		Ok(())
	}
}
