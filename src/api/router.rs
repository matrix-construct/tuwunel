mod args;
pub(crate) mod auth;
mod client_ip;
mod handler;
mod html;
mod proxy;
mod request;
mod response;
pub mod state;
mod user_agent;

pub use client_ip::{ConfiguredIpSource, TrustedPeerSubnets};

#[cfg(feature = "jwt_login")]
pub use self::auth::jwt::validate_user;
pub use self::{
	args::{Args as Ruma, ArgsAdmin as RumaAdmin, ArgsInline as RumaInline},
	auth::{admin::require_admin, auth_uiaa, uiaa_stages},
	client_ip::{ClientIp, RateLimitIp},
	handler::{Boxed, RouterExt, RumaHandler},
	html::{ACCOUNT_HEAD, TOKEN_FIELD, error_block, message_page, provider_links, terms_block},
	proxy::proxy,
	request::{read_body, read_body_limited},
	response::RumaResponse,
	state::State,
	user_agent::UserAgent,
};
