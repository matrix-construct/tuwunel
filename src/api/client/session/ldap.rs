use std::net::IpAddr;

use ruma::{OwnedUserId, UserId};
use tuwunel_core::{Err, Result, debug};
use tuwunel_service::{Services, users::Register};

use super::password::password_login_reserved;

/// Authenticates the given user through the configured LDAP server.
///
/// Creates the user if the user is found in the LDAP and do not already have an
/// account. A deactivated local account is refused after a successful bind.
/// Each attempt takes the password sign-in limits before the directory is
/// contacted, and a name the directory does not find is checked locally under
/// the same reservation.
#[tracing::instrument(skip_all, fields(%user_id), name = "ldap")]
pub(super) async fn ldap_login(
	services: &Services,
	user_id: &UserId,
	lowercased_user_id: &UserId,
	password: &str,
	client: IpAddr,
) -> Result<OwnedUserId> {
	// Before the directory is contacted, so every search and bind is counted.
	let reservation = services
		.login_ratelimit
		.reserve_login_attempt(user_id, client)?;

	let bind_dn = services
		.users
		.ldap_bind_dn(lowercased_user_id.localpart());

	let (user_dn, is_ldap_admin) = match bind_dn {
		| Some(user_dn) => (user_dn, false),
		| None => {
			debug!("Searching user in LDAP");

			let dns = services.users.search_ldap(user_id).await?;
			if dns.len() >= 2 {
				return Err!(Ldap("LDAP search returned two or more results"));
			}

			let Some((user_dn, is_admin)) = dns.first() else {
				return password_login_reserved(services, user_id, password, reservation).await;
			};

			(user_dn.clone(), *is_admin)
		},
	};

	let user_id = services
		.users
		.auth_ldap(&user_dn, password)
		.await
		.map(|()| lowercased_user_id.to_owned())?;

	services
		.login_ratelimit
		.record_login(reservation)?;

	services
		.users
		.check_ldap_login(lowercased_user_id)
		.await?;

	// LDAP users are automatically created on first login attempt. This is a very
	// common feature that can be seen on many services using a LDAP provider for
	// their users (synapse, Nextcloud, Jellyfin, ...).
	//
	// LDAP users are created with a dummy password but non-empty because an empty
	// password is reserved for deactivated accounts. The tuwunel password field
	// will never be read to login a LDAP user so it's not an issue.
	if !services.users.exists(lowercased_user_id).await {
		services
			.users
			.full_register(Register {
				user_id: Some(lowercased_user_id),
				password: Some("*"),
				origin: Some("ldap"),
				..Default::default()
			})
			.await?;
	}

	// only perform admin add/remove check if admin_filter is set
	if !services.config.ldap.admin_filter.is_empty() {
		let is_tuwunel_admin = services
			.admin
			.user_is_admin(lowercased_user_id)
			.await;

		if is_ldap_admin && !is_tuwunel_admin {
			services
				.admin
				.make_user_admin(lowercased_user_id)
				.await?;
		} else if !is_ldap_admin && is_tuwunel_admin {
			services
				.admin
				.revoke_admin(lowercased_user_id)
				.await?;
		}
	}

	Ok(user_id)
}
