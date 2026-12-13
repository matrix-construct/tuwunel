/// Finds one of this client's pushers in its listing.
///
/// A listing with no `pushers` array fails.
#[tracing::instrument(level = "debug", skip_all)]
async fn listed_pusher(client: &Client<'_>, pushkey: &str) -> Result<Option<Value>> {
	let listed = client.get("pushers").await?;
	let pushers = listed["pushers"]
		.as_array()
		.ok_or_else(|| err!("the listing has no pushers: {listed}"))?;

	Ok(pushers
		.iter()
		.find(|pusher| pusher["pushkey"] == pushkey)
		.cloned())
}

/// A registration of either Web Push name without `append` evicts another
/// user's pusher of the other name on the same subscription and app.
///
/// Both names are one kind, so the subscription stays with one user.
#[tracing::instrument(level = "debug", skip_all)]
async fn spellings_evict_each_other(h: &mut Harness<'_>) -> Result {
	let stable = "webpush";
	let unstable = "org.matrix.msc4174.webpush";

	evicted_by(h, unstable, stable).await?;
	evicted_by(h, stable, unstable).await
}

/// Activates alice's pusher of the first name, registers bob's of the second
/// on its subscription, and checks bob's replaced it.
///
/// Bob's awaits its own activation, listed under the name he sent.
#[tracing::instrument(level = "debug", skip_all)]
async fn evicted_by(h: &mut Harness<'_>, first: &str, second: &str) -> Result {
	let subscription = Receiver::generate()?;
	let pushkey = subscription.pushkey();
	let url = h.push.url(ENDPOINT);
	let status = set(&h.alice, &web_push(first, &subscription, &url)).await?;

	assert_eq!(status, (StatusCode::CREATED, None), "alice's {first}");

	let token = activation(h, &subscription, ENDPOINT).await?;

	activate(h, &pushkey, &token).await?;

	let status = set(&h.bob, &web_push(second, &subscription, &url)).await?;

	activation(h, &subscription, ENDPOINT).await?;

	let bobs = listed_pusher(&h.bob, &pushkey).await?;
	let bobs_state = bobs
		.as_ref()
		.map(|pusher| (pusher["kind"].as_str(), pusher["activated"].as_bool()));

	assert_eq!(status, (StatusCode::CREATED, None), "bob's {second}");
	assert!(!listed(h, &pushkey).await?, "alice's {first} pusher was kept");
	assert_eq!(bobs_state, Some((Some(second), Some(false))), "{bobs:?}");

	Ok(())
}
