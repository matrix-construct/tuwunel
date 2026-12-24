#![cfg(feature = "ldap")]

use std::{collections::HashMap, time::Duration};

use ldap3::{
	Ldap, LdapConnAsync, LdapConnSettings, Scope, SearchEntry, SearchOptions, dn_escape,
	ldap_escape,
};
use ruma::UserId;
use tokio::{fs::read as read_file, task::JoinHandle};
use tuwunel_core::{Err, Result, debug, defer, err, error, implement, result::LogErr, trace};

/// Cap LDAP connection setup so a hung directory cannot pin a login attempt.
const CONN_TIMEOUT: Duration = Duration::from_secs(10);

/// Cap a directory search (in seconds) so a broad filter cannot make one login
/// scan the whole subtree unbounded.
const SEARCH_TIMELIMIT: i32 = 10;

/// Finds the DN a user binds as, and whether the directory calls the user an
/// admin.
///
/// A `{username}` template in `bind_dn` gives the DN without a search, and the
/// admin flag is then always false. Otherwise the directory is searched: nobody
/// by the name is `None`, and more than one match is an error.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%user_id,
	)
)]
pub async fn find_ldap_user(&self, user_id: &UserId) -> Result<Option<(String, bool)>> {
	if let Some(user_dn) = self.ldap_bind_dn(user_id.localpart()) {
		return Ok(Some((user_dn, false)));
	}

	debug!("Searching user in LDAP");

	let dns = self.search_ldap(user_id).await?;

	if dns.len() >= 2 {
		return Err!(Ldap("LDAP search returned two or more results"));
	}

	let entry = dns.into_iter().next();

	Ok(entry)
}

/// Performs a LDAP search for the given user.
///
/// Returns the list of matching users, with a boolean for each result set
/// to true if the user is an admin.
#[implement(super::Service)]
pub async fn search_ldap(&self, user_id: &UserId) -> Result<Vec<(String, bool)>> {
	let localpart = user_id.localpart().to_owned();
	let lowercased_localpart = localpart.to_lowercase();

	let config = &self.services.config.ldap;

	let (driver, mut ldap) = self.ldap_connect(user_id.as_str()).await?;
	let abort = driver.abort_handle();
	defer! {{ abort.abort(); }};

	match (&config.bind_dn, &config.bind_password_file) {
		| (Some(bind_dn), Some(bind_password_file)) => {
			let bind_pw = String::from_utf8(read_file(bind_password_file).await?)?;

			ldap.simple_bind(bind_dn, bind_pw.trim())
				.await
				.and_then(ldap3::LdapResult::success)
				.map_err(|e| {
					error!(%e, "LDAP bind error");
					err!(Ldap("LDAP bind failed"))
				})?;
		},
		| (..) => {},
	}

	let attr = [&config.uid_attribute];

	let escaped_localpart = ldap_escape(&lowercased_localpart);

	let user_filter = &config
		.filter
		.replace("{username}", &escaped_localpart);

	ldap.with_search_options(SearchOptions::new().timelimit(SEARCH_TIMELIMIT));

	let (entries, _result) = ldap
		.search(&config.base_dn, Scope::Subtree, user_filter, &attr)
		.await
		.and_then(ldap3::SearchResult::success)
		.inspect(|(entries, result)| trace!(?entries, ?result, "LDAP Search"))
		.map_err(|e| {
			error!(?attr, ?user_filter, %e, "LDAP search error");
			err!(Ldap("LDAP search failed"))
		})?;

	let mut dns: HashMap<String, bool> = entries
		.into_iter()
		.filter_map(|entry| {
			let search_entry = SearchEntry::construct(entry);
			debug!(?search_entry, "LDAP search entry");
			search_entry
				.attrs
				.get(&config.uid_attribute)
				.is_some_and(|ids| {
					ids.contains(&localpart) || ids.contains(&lowercased_localpart)
				})
				.then_some((search_entry.dn, false))
		})
		.collect();

	if !config.admin_filter.is_empty() {
		let admin_base_dn = if config.admin_base_dn.is_empty() {
			&config.base_dn
		} else {
			&config.admin_base_dn
		};

		let admin_filter = &config
			.admin_filter
			.replace("{username}", &escaped_localpart);

		ldap.with_search_options(SearchOptions::new().timelimit(SEARCH_TIMELIMIT));

		let (admin_entries, _result) = ldap
			.search(admin_base_dn, Scope::Subtree, admin_filter, &attr)
			.await
			.and_then(ldap3::SearchResult::success)
			.inspect(|(entries, result)| trace!(?entries, ?result, "LDAP Admin Search"))
			.map_err(|e| {
				error!(?attr, ?admin_filter, %e, "LDAP admin search error");
				err!(Ldap("LDAP admin search failed"))
			})?;

		dns.extend(admin_entries.into_iter().filter_map(|entry| {
			let search_entry = SearchEntry::construct(entry);
			debug!(?search_entry, "LDAP search entry");
			search_entry
				.attrs
				.get(&config.uid_attribute)
				.is_some_and(|ids| {
					ids.contains(&localpart) || ids.contains(&lowercased_localpart)
				})
				.then_some((search_entry.dn, true))
		}));
	}

	ldap.unbind().await.map_err(|e| {
		error!(%e, "LDAP unbind error");
		err!(Ldap("LDAP unbind failed"))
	})?;

	driver.await.log_err().ok();

	Ok(dns.drain().collect())
}

#[implement(super::Service)]
pub async fn auth_ldap(&self, user_dn: &str, password: &str) -> Result {
	// An empty password performs an unauthenticated bind (RFC 4513 5.1.2).
	if password.trim().is_empty() {
		return Err(err!(Request(Forbidden(debug_error!(
			"LDAP authentication error: empty password"
		)))));
	}

	let (driver, mut ldap) = self.ldap_connect(user_dn).await?;
	let abort = driver.abort_handle();
	defer! {{ abort.abort(); }};

	ldap.simple_bind(user_dn, password)
		.await
		.and_then(ldap3::LdapResult::success)
		.map_err(|e| {
			debug!(%e, "LDAP authentication error");
			err!(Request(Forbidden("Invalid username or password.")))
		})?;

	ldap.unbind().await.map_err(|e| {
		error!(%e, "LDAP unbind error");
		err!(Ldap("LDAP unbind failed"))
	})?;

	driver.await.log_err().ok();

	Ok(())
}

#[implement(super::Service)]
async fn ldap_connect(&self, principal: &str) -> Result<(JoinHandle<()>, Ldap)> {
	let uri = self
		.services
		.config
		.ldap
		.uri
		.as_ref()
		.ok_or_else(|| err!(Ldap(error!("LDAP URI is not configured."))))?;

	if uri.scheme().starts_with("ldaps") {
		self.services.globals.init_rustls_provider()?;
	}

	let settings = LdapConnSettings::new()
		.set_conn_timeout(CONN_TIMEOUT)
		.set_no_tls_verify(
			self.services
				.config
				.network
				.http
				.allow_invalid_tls_certificates,
		);

	debug!(?uri, "LDAP creating connection...");
	let (conn, ldap) = LdapConnAsync::from_url_with_settings(settings, uri)
		.await
		.map_err(|e| {
			error!(?principal, %e, "LDAP connection setup error");
			err!(Ldap("LDAP connection failed"))
		})?;

	let driver = self.services.server.runtime().spawn(async move {
		match conn.drive().await {
			| Err(e) => error!("LDAP connection error: {e}"),
			| Ok(()) => debug!("LDAP connection completed."),
		}
	});

	Ok((driver, ldap))
}

/// Builds a user's bind DN from the configured `bind_dn` template.
///
/// The localpart is lowercased, escaped and put in place of `{username}`. It
/// is `None` when `bind_dn` lacks the variable.
#[implement(super::Service)]
fn ldap_bind_dn(&self, localpart: &str) -> Option<String> {
	self.services
		.server
		.config
		.ldap
		.bind_dn
		.as_ref()
		.filter(|template| template.contains("{username}"))
		.map(|template| template.replace("{username}", &dn_escape(localpart.to_lowercase())))
}
