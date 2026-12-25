use std::{borrow::Cow, collections::BTreeMap, fmt::Debug};

use futures::StreamExt;
use ruma::{
	RoomAliasId, UserId,
	api::{
		OutgoingRequest,
		appservice::{
			Registration,
			thirdparty::{
				get_location_for_protocol::v1::Request as LocationRequest,
				get_location_for_room_alias::v1::Request as AliasRequest,
				get_protocol::v1::Request as ProtocolRequest,
				get_user_for_protocol::v1::Request as UserRequest,
				get_user_for_user_id::v1::Request as UserIdRequest,
			},
		},
		auth_scheme::AuthScheme,
		path_builder::PathBuilder,
	},
	serde::Raw,
	thirdparty::{Location, Protocol, User},
};
use serde_json::{Map, Value, value::to_raw_value};
use tuwunel_core::{
	implement,
	utils::{
		BoolExt,
		stream::{IterStream, ReadyExt, WidebandExt},
	},
};

use super::RegistrationInfo;

type Protocols = BTreeMap<String, Raw<Protocol>>;

/// How many requests to bridges one client request has in flight.
///
/// A bridge asked about several protocols takes a place for each.
const BRIDGE_WIDTH: usize = 8;

/// Fetches third-party protocol metadata from the registered appservices, keyed
/// by protocol id.
///
/// `only` restricts the fan-out to a single protocol. Metadata remains opaque
/// JSON so fields unknown to this server survive the forwarding path; the
/// server sets only the `instance_id` of each instance.
///
/// When several appservices advertise the same protocol, the first response
/// supplies the metadata. Later responses append array-valued `instances` only
/// when both documents expose that shape. Appservices without a usable
/// destination and failed or undecodable responses contribute nothing rather
/// than failing the client request.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn thirdparty_protocols(&self, only: Option<&str>) -> Protocols {
	let jobs: Vec<(Registration, String)> = self
		.read()
		.await
		.values()
		.filter_map(|info| {
			info.registration
				.protocols
				.as_ref()
				.map(|protocols| (&info.registration, protocols))
		})
		.flat_map(|(registration, protocols)| {
			protocols
				.iter()
				.filter(|protocol| only.is_none_or(|only| only == protocol.as_str()))
				.map(move |protocol| (registration.clone(), protocol.clone()))
		})
		.collect();

	jobs.into_iter()
		.stream()
		.widen_filter_map(BRIDGE_WIDTH, async |(registration, protocol)| {
			let request = ProtocolRequest { protocol: protocol.clone() };
			let id = registration.id.clone();
			let response = self
				.send_request(registration, request)
				.await
				.ok()
				.flatten()?;

			let metadata = identified(response.protocol.cast_ref_unchecked(), &id)?;

			Some((protocol, metadata))
		})
		.ready_fold(Protocols::new(), |mut protocols, (protocol, metadata)| {
			protocols
				.entry(protocol)
				.and_modify(|existing| merge_instances(existing, &metadata))
				.or_insert(metadata);

			protocols
		})
		.await
}

/// Gives each of one appservice's instances its `instance_id`.
///
/// Metadata without instances is served as the appservice sent it. Metadata
/// that cannot be read, or whose instances are no list, gives none, since it
/// might carry identifiers this server did not set.
fn identified(metadata: &Raw<Protocol>, id: &str) -> Option<Raw<Protocol>> {
	let document: Value = metadata.deserialize_as().ok()?;

	match document.get("instances").map(Value::as_array) {
		| Some(None) => None,
		| None => Some(metadata.clone()),
		| Some(Some(instances)) if instances.is_empty() => Some(metadata.clone()),
		| Some(Some(_)) => Raw::new(&with_identifiers(document, &escaped(id)))
			.ok()
			.map(|document| document.cast_ref_unchecked().clone()),
	}
}

/// Escapes the identifier's separator in a registration's id.
///
/// Without it two pairs of ids could make one identifier. Most ids hold no
/// separator and are kept.
fn escaped(id: &str) -> Cow<'_, str> {
	if id.contains(['%', '|']) {
		id.replace('%', "%25").replace('|', "%7C").into()
	} else {
		id.into()
	}
}

fn with_identifiers(mut document: Value, id: &str) -> Value {
	document
		.get_mut("instances")
		.and_then(Value::as_array_mut)
		.into_iter()
		.flatten()
		.filter_map(Value::as_object_mut)
		.for_each(|instance| identify(instance, id));

	document
}

/// Sets the instance's `instance_id`, unique on this server.
///
/// Two appservices may name the same network, so the identifier holds the
/// appservice's id as well. The field is this server's to set: a value the
/// appservice sent is replaced, or removed where the instance names no
/// network.
fn identify(instance: &mut Map<String, Value>, id: &str) {
	let instance_id = instance
		.get("network_id")
		.and_then(Value::as_str)
		.map(|network_id| format!("{id}|{network_id}"));

	match instance_id {
		| Some(instance_id) => instance.insert("instance_id".into(), instance_id.into()),
		| None => instance.remove("instance_id"),
	};
}

/// Concatenates the `instances` of `addition` onto `base`, keeping every other
/// field from `base`. Both bodies are opaque JSON, so a malformed side is left
/// alone rather than dropped.
fn merge_instances(base: &mut Raw<Protocol>, addition: &Raw<Protocol>) {
	let (Ok(mut merged), Ok(extra)) =
		(base.deserialize_as::<Value>(), addition.deserialize_as::<Value>())
	else {
		return;
	};

	let (Some(instances), Some(added)) = (
		merged
			.get_mut("instances")
			.and_then(Value::as_array_mut),
		extra.get("instances").and_then(Value::as_array),
	) else {
		return;
	};

	instances.extend(added.iter().cloned());

	if let Ok(raw) = to_raw_value(&merged) {
		*base = Raw::from_json(raw);
	}
}

/// Looks up third-party users on `protocol` via the appservices declaring it,
/// forwarding `fields` to each and concatenating their results.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, fields))]
pub async fn thirdparty_users(
	&self,
	protocol: &str,
	fields: &BTreeMap<String, String>,
) -> Vec<User> {
	let request = || UserRequest {
		protocol: protocol.to_owned(),
		fields: forwarded_fields(fields).collect(),
	};

	self.lookup(
		|info| declares(&info.registration, protocol),
		request,
		|response| response.users,
	)
	.await
}

/// Looks up third-party locations on `protocol` via the appservices declaring
/// it, forwarding `fields` to each and concatenating their results.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self, fields))]
pub async fn thirdparty_locations(
	&self,
	protocol: &str,
	fields: &BTreeMap<String, String>,
) -> Vec<Location> {
	let request = || LocationRequest {
		protocol: protocol.to_owned(),
		fields: forwarded_fields(fields).collect(),
	};

	self.lookup(
		|info| declares(&info.registration, protocol),
		request,
		|response| response.locations,
	)
	.await
}

/// Looks up the third-party users a Matrix user stands for.
///
/// Asks each appservice that declares a protocol and whose namespace holds
/// the user, and concatenates their results.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn thirdparty_users_of(&self, user_id: &UserId) -> Vec<User> {
	self.lookup(
		|info| declares_any(&info.registration) && info.is_user_match(user_id),
		|| UserIdRequest { userid: user_id.to_owned() },
		|response| response.users,
	)
	.await
}

/// Looks up the third-party locations a room alias leads to.
///
/// Asks each appservice that declares a protocol and whose namespace holds
/// the alias, and concatenates their results.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub async fn thirdparty_locations_of(&self, alias: &RoomAliasId) -> Vec<Location> {
	self.lookup(
		|info| declares_any(&info.registration) && info.aliases.is_match(alias.as_str()),
		|| AliasRequest { alias: alias.to_owned() },
		|response| response.locations,
	)
	.await
}

/// Sends a `request` to every appservice `matches` selects and concatenates what
/// `found` takes from each answer.
///
/// The results keep the registry's order. An appservice without a usable destination, or whose answer fails or does
/// not decode, contributes nothing.
#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn lookup<T, Matches, Request, Found, Entry>(
	&self,
	matches: Matches,
	request: Request,
	found: Found,
) -> Vec<Entry>
where
	T: OutgoingRequest + Debug + Send,
	T::IncomingResponse: Send,
	for<'a> T::Authentication: AuthScheme<Input<'a> = &'a str>,
	for<'a> T::PathBuilder: PathBuilder<Input<'a> = ()>,
	Matches: Fn(&RegistrationInfo) -> bool + Send,
	Request: Fn() -> T + Send + Sync,
	Found: Fn(T::IncomingResponse) -> Vec<Entry> + Send,
	Entry: Send,
{
	self.registrations_matching(matches)
		.await
		.stream()
		.widen_filter_map(BRIDGE_WIDTH, async |registration| {
			self.send_request(registration, request())
				.await
				.ok()
				.flatten()
		})
		.map(found)
		.concat()
		.await
}

/// Drops the client's `access_token` from the forwarded query so a legacy
/// query-param credential never reaches the appservice.
fn forwarded_fields(
	fields: &BTreeMap<String, String>,
) -> impl Iterator<Item = (String, String)> + '_ {
	fields
		.iter()
		.filter(|(name, _)| name.as_str() != "access_token")
		.map(|(name, value)| (name.clone(), value.clone()))
}

fn declares(registration: &Registration, protocol: &str) -> bool {
	registration
		.protocols
		.as_ref()
		.is_some_and(|protocols| {
			protocols
				.iter()
				.any(|declared| declared == protocol)
		})
}

fn declares_any(registration: &Registration) -> bool {
	registration
		.protocols
		.as_ref()
		.is_some_and(|protocols| protocols.is_empty().is_false())
}
