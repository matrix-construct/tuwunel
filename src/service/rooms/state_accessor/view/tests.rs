use futures::TryFutureExt;
use ruma::{OwnedEventId, event_id, events::StateEventType, user_id};
use tuwunel_core::{Result, utils::result::NotFound};
use tuwunel_matrix::Event;

use super::StateView;
use crate::{rooms::short::ShortStateHash, test_utils::mixed_fixture};

#[tokio::test]
async fn point_reads_route_by_meta_row() -> Result {
	let Some((fixture, mixed)) = mixed_fixture().await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let accessor = &services.state_accessor;
	let (alice, bob) = (user_id!("@alice:localhost"), user_id!("@bob:localhost"));
	let (member, topic) = (StateEventType::RoomMember, StateEventType::RoomTopic);
	let topic_a = event_id!("$topic_a");
	let read = async |view: &StateView, event_type, state_key| -> Result<Option<OwnedEventId>> {
		accessor
			.view_get(view, event_type, state_key)
			.map_ok(|pdu| pdu.event_id().to_owned())
			.await
			.optional()
	};

	let cells = [
		(&StateEventType::RoomCreate, ""),
		(&topic, ""),
		(&member, alice.as_str()),
		(&StateEventType::RoomName, ""),
	];

	for (legacy, manifold) in mixed.legacy.into_iter().zip(mixed.manifold) {
		for (event_type, state_key) in cells {
			let expected = read(&legacy.into(), event_type, state_key).await?;
			let answer = read(&manifold.into(), event_type, state_key).await?;

			assert_eq!(answer, expected, "{event_type} {state_key:?} at {manifold}");
		}
	}

	let short = &services.short;
	let departed = short.get_shorteventid(&mixed.departure).await?;
	let sent = short.get_shorteventid(&mixed.message).await?;
	let departure = services
		.timeline
		.get_pdu(&mixed.departure)
		.await?;

	let message = services.timeline.get_pdu(&mixed.message).await?;
	let set_base = |base: ShortStateHash| {
		services.state.put_event_state((departed, base));
		services.state.put_event_state((sent, base));
	};

	let read_checked = async |view: &StateView| -> Result<_> {
		accessor
			.check_view_room(view, &mixed.room_id)
			.await?;

		let membership = read(view, &member, bob.as_str()).await?;
		let topic = read(view, &topic, "").await?;

		Ok((membership, topic))
	};

	for base in [mixed.legacy[0], mixed.manifold[0]] {
		set_base(base);

		let (built, view) = accessor
			.resolutions(accessor.state_after_event(&departure))
			.await;

		let view = view?;
		let (resolved, answers) = accessor.resolutions(read_checked(&view)).await;

		let expected = (Some(mixed.departure.clone()), Some(topic_a.to_owned()));
		let plain = accessor.state_after_event(&message).await?;
		let (plain_resolved, plain_topic) = accessor
			.resolutions(read(&plain, &topic, ""))
			.await;

		assert_eq!(answers?, expected, "the view over {base} reads its cell, then its base");
		assert_eq!(built, 1, "building the view over {base} resolves its route once");
		assert_eq!(resolved, 0, "the view over {base} carries its route to its reads");
		assert_eq!(plain, StateView::from(base), "a carried route makes no other view of {base}");
		assert_eq!(plain_topic?.as_deref(), Some(topic_a), "the topic at {base}");
		assert_eq!(plain_resolved, 0, "a message's view over {base} carries its route too");
	}

	let unresolved = StateView::from(mixed.manifold[0]);
	let (resolved, answer) = accessor
		.resolutions(read(&unresolved, &topic, ""))
		.await;

	assert_eq!(answer?.as_deref(), Some(topic_a), "the first state's topic");
	assert_eq!(resolved, 1, "a view built from a bare handle resolves it at the read");

	Ok(())
}
