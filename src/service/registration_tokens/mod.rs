//! Registration token validation and lifecycle management.
//!
//! The service combines static configuration tokens with database-backed tokens whose stored use
//! count or expiration time can invalidate them. Validation, consumption, listing, update, and
//! revocation share one interface.

mod data;
#[cfg(test)]
mod tests;

use std::{
	collections::{HashMap, HashSet},
	fmt::Display,
	net::IpAddr,
	sync::{Arc, Mutex},
};

use data::Data;
/// Database-backed registration token metadata and expiration policy.
///
/// These types form the stored representation and are also exposed to administrative callers.
pub use data::{DatabaseTokenInfo, TokenExpires};
use futures::{Stream, StreamExt, pin_mut};
use tuwunel_core::{
	Err, Result,
	config::IpSource,
	error,
	utils::{
		IterStream, random_string,
		string::{REGISTRATION_TOKEN_MAX_LENGTH, is_registration_token},
	},
	warn,
};

use crate::{
	login_ratelimit::address_key,
	threepid::{Ratelimiter, ratelimit::check_bucket},
};

const RANDOM_TOKEN_LENGTH: usize = 16;

/// Refills per second, and the burst, of each address's questions about a
/// token's validity: Synapse's figures for the same route.
const VALIDITY_RC_PER_SECOND: f64 = 0.1;
const VALIDITY_RC_BURST: f64 = 5.0;

/// Manages configured and database-backed registration tokens.
///
/// Configured tokens are read from the active configuration and optional token file on demand.
/// Database tokens retain use counts and expiration limits in persistent storage.
pub struct Service {
	db: Data,
	services: Arc<crate::services::OnceServices>,

	/// One bucket for each address, at most 65536 of them.
	///
	/// At capacity the table drops refilled buckets or, if none has refilled, the
	/// one used longest ago. A restart empties it.
	validity_ratelimiter: Ratelimiter<IpAddr>,

	/// Source of the addresses the validity limit receives; fixed at startup,
	/// since a reload cannot change it.
	ip_source: IpSource,
}

/// Registration token returned by the valid-token stream.
///
/// The accompanying metadata identifies whether the token came from configuration or persistent
/// storage.
#[derive(Debug)]
pub struct ValidToken {
	/// Literal token accepted during registration.
	pub token: String,

	/// Origin and metadata associated with the token.
	pub info: TokenInfo,
}

impl Display for ValidToken {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "`{}` --- {}", self.token, self.info)
	}
}

impl PartialEq<str> for ValidToken {
	fn eq(&self, other: &str) -> bool { self.token == other }
}

/// Describes the origin and stored metadata of a registration token.
///
/// Configuration tokens have no mutable counters or expiry. Database tokens carry their current
/// stored metadata, which callers may inspect independently of validity checks.
#[derive(Clone, Copy, Debug)]
pub enum TokenInfo {
	/// Static token supplied by the homeserver configuration.
	Config,

	/// Metadata loaded for a database-backed token.
	Database(DatabaseTokenInfo),
}

impl Display for TokenInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			| Self::Config => write!(f, "Token defined in config file"),
			| Self::Database(info) => info.fmt(f),
		}
	}
}

impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		let ip_source = args
			.server
			.config
			.http
			.ip_source
			.unwrap_or_default();

		Ok(Arc::new(Self {
			db: Data::new(args.db),
			services: args.services.clone(),
			validity_ratelimiter: Mutex::new(HashMap::new()),
			ip_source,
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Creates a database-backed registration token.
	///
	/// A supplied token is stored verbatim; otherwise a random token of `length` characters is
	/// generated, defaulting to the service length. Existing database tokens are rejected, as are
	/// a token outside the specification's grammar and a length it does not allow.
	pub async fn create_token(
		&self,
		token: Option<&str>,
		length: Option<usize>,
		expires: TokenExpires,
	) -> Result<(String, DatabaseTokenInfo)> {
		let length = length.unwrap_or(RANDOM_TOKEN_LENGTH);
		let lengths = 1..=REGISTRATION_TOKEN_MAX_LENGTH;
		let token = match token {
			| Some(token) if is_registration_token(token) => token.to_owned(),
			| None if lengths.contains(&length) => random_string(length),

			| _ => return outside_grammar(),
		};

		let info = self.db.save_token(&token, expires).await?;

		Ok((token, info))
	}

	/// Returns a token's origin and stored metadata.
	///
	/// Configured tokens return [`TokenInfo::Config`]. Database metadata is returned without a
	/// validity check, while unknown tokens produce a not-found request error.
	pub async fn get_token_info(&self, token: &str) -> Result<TokenInfo> {
		if self.get_config_tokens().await.contains(token) {
			return Ok(TokenInfo::Config);
		}

		self.db
			.get_token_info(token)
			.await
			.map(TokenInfo::Database)
	}

	/// Replaces a database token's expiration policy.
	///
	/// The existing use counter is preserved. Configured tokens cannot be updated, and unknown
	/// database tokens produce a not-found request error.
	pub async fn update_token(
		&self,
		token: &str,
		expires: TokenExpires,
	) -> Result<DatabaseTokenInfo> {
		if self.get_config_tokens().await.contains(token) {
			return Err!(Request(Forbidden(
				"The token set in the config file cannot be updated"
			)));
		}

		self.db.update_token(token, expires).await
	}

	/// Reports whether registration asks for a token.
	///
	/// A configured token or token file always does, even while the file yields no token. Without
	/// either, one valid stored token is enough, and invalid entries met before it are removed.
	pub async fn is_enabled(&self) -> bool {
		if self
			.services
			.config
			.registration
			.has_token_source()
		{
			return true;
		}

		let stored = self.db.iterate_and_clean_tokens();

		pin_mut!(stored);

		stored.next().await.is_some()
	}

	/// Loads every registration token supplied by configuration.
	///
	/// Whitespace-delimited tokens are read from the optional token file and combined with the inline
	/// token. A file that cannot be read or holds no token is logged and leaves only other
	/// configured tokens.
	pub async fn get_config_tokens(&self) -> HashSet<String> {
		let mut tokens = HashSet::new();

		if let Some(file) = &self.services.config.registration.token_file {
			match tokio::fs::read_to_string(file).await {
				| Err(e) => error!("Failed to read the registration token file: {e}"),
				| Ok(text) if text.trim_ascii().is_empty() =>
					warn!("The registration token file holds no token."),
				| Ok(text) => tokens.extend(
					text.split_ascii_whitespace()
						.map(ToOwned::to_owned),
				),
			}
		}

		if let Some(token) = &self.services.config.registration.token {
			tokens.insert(token.to_owned());
		}

		tokens
	}

	/// Applies the limit on asking whether a token is valid, for one client
	/// address.
	///
	/// It keeps a caller from finding a short token by trying many. A loopback peer
	/// with no header source configured may stand for every client of a local proxy
	/// and is not limited. IPv6 clients in one /64 share an allowance. An exhausted
	/// one's error names the wait for its next question.
	pub fn check_validity_rate_limit(&self, client: IpAddr) -> Result {
		if !self.ip_source.identifies_client(client) {
			return Ok(());
		}

		let client = address_key(client);
		let (rate, burst) = (VALIDITY_RC_PER_SECOND, VALIDITY_RC_BURST);

		check_bucket(&self.validity_ratelimiter, &client, || client, rate, burst)
	}

	/// Validates a registration token without consuming a use.
	///
	/// Configuration tokens are always valid. Invalid database tokens are removed and reported as a
	/// forbidden request.
	pub async fn is_token_valid(&self, token: &str) -> Result { self.check(token, false).await }

	/// Validates a registration token and consumes one permitted use.
	///
	/// Configuration tokens are accepted without mutation. A database token is removed when its
	/// updated count reaches the stored threshold. Concurrent consumers are not serialized and can
	/// share a prior count. Invalid tokens are reported as forbidden.
	pub async fn try_consume(&self, token: &str) -> Result { self.check(token, true).await }

	async fn check(&self, token: &str, consume: bool) -> Result {
		if self.get_config_tokens().await.contains(token)
			|| self.db.check_token(token, consume).await
		{
			return Ok(());
		}

		Err!(Request(Forbidden("Registration token not valid")))
	}

	/// Revokes a database-backed registration token.
	///
	/// Configuration tokens cannot be revoked through this service. An unknown database token
	/// produces a not-found request error.
	pub async fn revoke_token(&self, token: &str) -> Result {
		if self.get_config_tokens().await.contains(token) {
			return Err!(Request(Forbidden(
				"The token set in the config file cannot be revoked. Edit the config file to \
				 change it."
			)));
		}

		self.db.revoke_token(token).await
	}

	/// Streams every currently valid registration token.
	///
	/// Configuration tokens are yielded first, followed by valid database tokens. Invalid stored
	/// tokens are removed while the database stream is consumed.
	pub async fn iterate_tokens(&self) -> impl Stream<Item = ValidToken> + Send + '_ {
		let config_tokens = self
			.get_config_tokens()
			.await
			.into_iter()
			.map(|token| ValidToken { token, info: TokenInfo::Config })
			.stream();

		let db_tokens = self
			.db
			.iterate_and_clean_tokens()
			.map(|(token, info)| ValidToken {
				token: token.to_owned(),
				info: TokenInfo::Database(info),
			});

		config_tokens.chain(db_tokens)
	}
}

fn outside_grammar<T>() -> Result<T> {
	Err!(Request(InvalidParam(
		"A registration token has 1 to {REGISTRATION_TOKEN_MAX_LENGTH} characters from \
		 [0-9a-zA-Z._~-]."
	)))
}
