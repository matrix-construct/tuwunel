use std::sync::Arc;

use ruma::{
	OwnedRoomId,
	events::{ignored_user_list::IgnoredUserListEventContent, room::encrypted::Relation},
};
use serde::Deserialize;
use tuwunel_core::Result;
use tuwunel_database::Map;
use tuwunel_matrix::Event;

#[cfg(test)]
use crate::test_utils::Fault;
use crate::users::is_ignored;

mod bundling;
mod purge;
mod references;
mod relations;
pub use bundling::Section;
pub(crate) use relations::{Declared, declared};
pub use relations::{RelationQuery, RequesterQuery};
pub(crate) mod typed_relations;

#[cfg(test)]
mod tests;

pub struct Service {
	services: Arc<crate::services::OnceServices>,
	db: Data,

	/// Fails the probe of whether a stored event cites another.
	#[cfg(test)]
	pub(crate) reference_probe: Fault,
}

struct Data {
	eventid_pduid: Arc<Map>,
	tofrom_relation: Arc<Map>,
	relatesto_typed: Arc<Map>,
	referencedevents: Arc<Map>,
	softfailedeventids: Arc<Map>,
}

#[derive(Deserialize)]
struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	relates_to: Relation,
}

#[derive(Deserialize)]
struct ExtractRoomId {
	room_id: OwnedRoomId,
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			db: Data {
				eventid_pduid: args.db["eventid_pduid"].clone(),
				tofrom_relation: args.db["tofrom_relation"].clone(),
				relatesto_typed: args.db["relatesto_typed"].clone(),
				referencedevents: args.db["referencedevents"].clone(),
				softfailedeventids: args.db["softfailedeventids"].clone(),
			},
			#[cfg(test)]
			reference_probe: Fault::default(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Whether a requester's ignored-user list hides `pdu`.
///
/// State events stay visible whoever sent them, as the spec's ignored-user
/// module requires, so that room state reads the same to every member.
fn is_ignored_event<E: Event>(ignored: Option<&IgnoredUserListEventContent>, pdu: &E) -> bool {
	pdu.state_key().is_none() && is_ignored(ignored, pdu.sender())
}
