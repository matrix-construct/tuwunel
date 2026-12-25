//! The type an original is stored and served under.
//!
//! It is the one its uploader declared, and none if that was empty.

use ruma::Mxc;
use tuwunel_core::{Result, config::Figment};

use crate::{Services, test_utils::fixture};

#[tokio::test]
async fn an_empty_type_is_no_type() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;

	for declared in [None, Some("")] {
		let mxc = mxc(services, declared.map_or("untyped", |_| "empty"));

		services
			.media
			.create(&mxc, None, None, declared, b"media")
			.await?;

		let stored = services.media.get_stored(&mxc).await?;

		assert_eq!(stored.content_type, None, "{declared:?}");
	}

	Ok(())
}

fn mxc<'a>(services: &'a Services, media_id: &'a str) -> Mxc<'a> {
	Mxc {
		server_name: services.globals.server_name(),
		media_id,
	}
}
