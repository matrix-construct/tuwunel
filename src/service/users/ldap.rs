#![cfg(feature = "ldap")]

use std::time::Duration;

use ldap3::{
	Ldap, LdapConnAsync, LdapConnSettings, Scope, SearchEntry, SearchOptions, dn_escape,
	ldap_escape,
};
use ruma::UserId;
use tokio::{fs::read as read_file, task::JoinHandle};
use tuwunel_core::{
	Err, Result, debug, defer, err, error, implement, itertools::Itertools, result::LogErr, trace,
};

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

	let users = self
		.search_entries(&mut ldap, &config.base_dn, &config.filter, user_id)
		.await?;

	let admin_base_dn = if config.admin_base_dn.is_empty() {
		&config.base_dn
	} else {
		&config.admin_base_dn
	};

	let admins = if config.admin_filter.is_empty() {
		Vec::new()
	} else {
		self.search_entries(&mut ldap, admin_base_dn, &config.admin_filter, user_id)
			.await?
	};

	ldap.unbind().await.map_err(|e| {
		error!(%e, "LDAP unbind error");
		err!(Ldap("LDAP unbind failed"))
	})?;

	driver.await.log_err().ok();

	// An entry both searches find is an admin's, so the admins come first.
	let dns = admins
		.into_iter()
		.map(|dn| (dn, true))
		.chain(users.into_iter().map(|dn| (dn, false)))
		.unique_by(|(dn, _)| dn.clone())
		.collect();

	Ok(dns)
}

/// Lists the entries under a base that match a filter and name the user.
///
/// Directories commonly ignore case where this server does not, so the entries
/// they return are checked again here.
#[implement(super::Service)]
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		%base_dn,
		%user_id,
	)
)]
async fn search_entries(
	&self,
	ldap: &mut Ldap,
	base_dn: &str,
	filter: &str,
	user_id: &UserId,
) -> Result<Vec<String>> {
	let uid_attribute = &self.services.config.ldap.uid_attribute;
	let localpart = user_id.localpart();
	let lowercased = localpart.to_lowercase();
	let filter = named_filter(filter, uid_attribute, localpart, &lowercased);
	let is_named = |id: &String| id == localpart || *id == lowercased;

	ldap.with_search_options(SearchOptions::new().timelimit(SEARCH_TIMELIMIT));

	let (entries, _result) = ldap
		.search(base_dn, Scope::Subtree, &filter, [uid_attribute])
		.await
		.and_then(ldap3::SearchResult::success)
		.inspect(|(entries, result)| trace!(?entries, ?result, "LDAP Search"))
		.map_err(|e| {
			error!(%base_dn, %filter, %e, "LDAP search error");
			err!(Ldap("LDAP search failed"))
		})?;

	let dns = entries
		.into_iter()
		.map(SearchEntry::construct)
		.inspect(|entry| debug!(?entry, "LDAP search entry"))
		.filter(|entry| {
			entry
				.attrs
				.get(uid_attribute)
				.is_some_and(|ids| ids.iter().any(is_named))
		})
		.map(|entry| entry.dn)
		.collect();

	Ok(dns)
}

/// Narrows a configured filter to the entries holding a user's name.
///
/// Without this a broad filter returns the whole subtree, which directories
/// refuse past a size limit. A filter may be configured without its outer
/// parentheses, but not nested without them.
fn named_filter(filter: &str, uid_attribute: &str, localpart: &str, lowercased: &str) -> String {
	let localpart = ldap_escape(localpart);
	let lowercased = ldap_escape(lowercased);
	let filter = filter.replace("{username}", &lowercased);
	let (open, close) = match filter.starts_with('(') {
		| true => ("", ""),
		| false => ("(", ")"),
	};

	format!(
		"(&{open}{filter}{close}(|({uid_attribute}={localpart})({uid_attribute}={lowercased})))"
	)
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

#[cfg(test)]
mod tests;
