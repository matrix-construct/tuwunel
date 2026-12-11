use ruma::room_id;
use tuwunel_core::Result;

use super::{config, counts, found, store_events};
use crate::{rooms::manifold::tests::property::Workload, test_utils::fixture};

#[tokio::test]
async fn the_walk_passes_the_second_workload() -> Result {
	let Some(fixture) = fixture(config()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let workload = Box::pin(Workload::new(services, room_id!("!m:x"), 32)).await;
	let workload = Box::pin(workload.run(150)).await;

	store_events(services, workload.oracle());
	assert_eq!(counts(services).await, found([]), "a writer-built history holds no fault");

	Ok(())
}
