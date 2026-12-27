use std::time::Duration;

use futures::{
	StreamExt,
	future::{join, join3},
};
use tokio::time::sleep;
use tuwunel_core::{
	Err, Result,
	ruma::{DeviceId, UserId, device_id},
};
use tuwunel_database::{Deserialized, Ignore, Interfix};
use tuwunel_service::{
	Services,
	users::{
		NewDevice,
		device::{RefreshToken, generate_refresh_token},
	},
};

use super::{
	CONTENTION, classified_session, classify, exchange_gated, parked_gate, refresh, resolves,
	session,
};

#[derive(Clone, Copy)]
struct Case {
	localpart: &'static str,

	/// The login takes a refresh token.
	refreshing: bool,

	/// The login writes the device anew.
	creating: bool,
}

/// A new login on a device ends every token the device held, whether or not it
/// takes a refresh token and whether or not it writes the device anew.
///
/// A refresh preserves both access tokens. Another device's tokens stay valid.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn new_login_ends_the_session(services: &Services) -> Result {
	let plain = Case {
		localpart: "again-plain",
		refreshing: false,
		creating: false,
	};

	for case in [
		Case {
			localpart: "again-refreshing",
			refreshing: true,
			..plain
		},
		Case {
			localpart: "again-created",
			creating: true,
			..plain
		},
		Case {
			localpart: "again-created-refreshing",
			refreshing: true,
			creating: true,
		},
		plain,
	] {
		login_again(services, case).await?;
	}

	Ok(())
}

/// A session from the OAuth API marks its device.
///
/// A refresh continues that session and keeps the mark. A sign-in outside the
/// OAuth API replaces the session and clears it.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn the_oauth_mark_follows_the_session(services: &Services) -> Result {
	let device = device_id!("MARKEDDEVICE");
	let (user, _) = session(services, "marked", device).await?;
	let (access, _) = services.users.generate_access_token(false);
	let (later, _) = services.users.generate_access_token(false);
	let refresh_token = generate_refresh_token();
	let marked = async || {
		services
			.users
			.get_oidc_device_idp(&user, device)
			.await
	};

	if services.users.is_oidc_device(&user, device).await {
		return Err!("a plain session passes for one from the OAuth API");
	}

	let new_device = NewDevice {
		device_id: Some(device),
		access_token: Some(&access),
		refresh_token: Some(&refresh_token),
		oauth_idp: Some("provider"),
		..Default::default()
	};

	services
		.users
		.create_device(&user, new_device)
		.await?;

	if marked().await.as_deref().ne(&Some("provider")) {
		return Err!("the provider of a session from the OAuth API is not recorded");
	}

	refresh(services, &refresh_token).await?.1?;

	if marked().await.as_deref().ne(&Some("provider")) {
		return Err!("a refresh lost the provider of its session");
	}

	services
		.users
		.set_access_token(&user, device, &later, None, None)
		.await?;

	if services.users.is_oidc_device(&user, device).await {
		return Err!("a plain sign-in kept the mark of the session before it");
	}

	Ok(())
}

/// A revocation that waited for the device while a new login went first leaves
/// the new session alone.
///
/// A refresh holds the device lock until both are queued behind it, the login
/// ahead. The token to revoke still named a session when the revocation began.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn a_late_revocation_spares_the_new_session(services: &Services) -> Result {
	let device = device_id!("REVOKEDDEVICE");
	let (user, original, seen) = classified_session(services, "revoked-late", device).await?;
	let (gate, reached_gate, release) = parked_gate();
	let (access, _) = services.users.generate_access_token(false);
	let refresh = exchange_gated(services, &seen, &original, gate);
	let queue = async {
		reached_gate.await.ok();

		let login = services
			.users
			.set_access_token(&user, device, &access, None, None);

		let revocation = services.users.revoke_session(&original);
		let release = async {
			sleep(CONTENTION).await;
			release.send(()).ok();
		};

		let (login, ..) = join3(login, revocation, release).await;

		login
	};

	let (exchanged, login) = join(refresh, queue).await;
	let (_, refreshed) = exchanged?;

	refreshed?;
	login?;

	if !resolves(services, &access).await {
		return Err!("a revocation of the earlier session ended the new one");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn login_again(
	services: &Services,
	Case { localpart, refreshing, creating }: Case,
) -> Result {
	let device = device_id!("AGAINDEVICE");
	let (user, spent) = session(services, localpart, device).await?;
	let first = current_access(services, &user, device).await?;
	let (second, current) = refresh(services, &spent).await?;
	let current = current?;
	let (other, _) = services.users.generate_access_token(false);
	let other_refresh = generate_refresh_token();
	let other_device = NewDevice {
		device_id: Some(device_id!("OTHERDEVICE")),
		access_token: Some(&other),
		refresh_token: Some(&other_refresh),
		..Default::default()
	};

	services
		.users
		.create_device(&user, other_device)
		.await?;

	if !resolves(services, &first).await || !resolves(services, &second).await {
		return Err!("{localpart}: a refresh ended an access token");
	}

	services.users.mark_oidc_device(&user, device, "");

	let (access, expires_in) = services.users.generate_access_token(refreshing);
	let refresh_token = refreshing.then(generate_refresh_token);
	let refresh_token = refresh_token.as_deref();

	if creating {
		let new_device = NewDevice {
			device_id: Some(device),
			access_token: Some(&access),
			expires_in,
			refresh_token,
			..Default::default()
		};

		services
			.users
			.create_device(&user, new_device)
			.await?;
	} else {
		services
			.users
			.set_access_token(&user, device, &access, expires_in, refresh_token)
			.await?;
	}

	if services.users.is_oidc_device(&user, device).await {
		return Err!("{localpart}: the new session passes for one from the OAuth API");
	}

	for (name, token) in [("first", &first), ("second", &second), ("current", &current)] {
		if resolves(services, token).await {
			return Err!("{localpart}: the {name} token outlived a new login");
		}
	}

	if !matches!(classify(services, &spent).await, RefreshToken::Unknown) {
		return Err!("{localpart}: the spent refresh token is still known");
	}

	let rows = services.db["userdeviceidtoken_index"]
		.keys_prefix_raw(&(&user, device, Interfix))
		.count()
		.await;

	let kept = resolves(services, &access).await
		&& resolves(services, &other).await
		&& resolves(services, &other_refresh).await;

	if rows != 1 || !kept {
		return Err!("{localpart}: the new login or another device lost a token ({rows})");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn current_access(services: &Services, user: &UserId, device: &DeviceId) -> Result<String> {
	services.db["userdeviceid_token"]
		.qry(&(user, device))
		.await
		.deserialized()
}

/// A new login on the same device starts a new session deadline.
///
/// A deadline counts whole seconds, so more than one passes in between.
#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn new_login_starts_a_new_deadline(services: &Services) -> Result {
	let device = device_id!("DEADLINEDEVICE");
	let (user, original) = session(services, "renewed", device).await?;
	let first = deadline(services, &original).await?;

	sleep(Duration::from_millis(1100)).await;

	let (access, expires_in) = services.users.generate_access_token(true);
	let renewed = generate_refresh_token();

	services
		.users
		.set_access_token(&user, device, &access, expires_in, Some(&renewed))
		.await?;

	if deadline(services, &renewed).await? <= first {
		return Err!("a new login inherited the deadline of the session it ended");
	}

	Ok(())
}

#[tracing::instrument(level = "debug", skip_all)]
async fn deadline(services: &Services, token: &str) -> Result<Option<u64>> {
	services.db["token_userdeviceid"]
		.get(token)
		.await
		.deserialized()
		.map(|(_, _, expires_at): (Ignore, Ignore, Option<u64>)| expires_at)
}
