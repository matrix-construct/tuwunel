// Headroom outside CI's Cargo builds, which keep rustc's default as the alarm.
#![cfg_attr(not(tuwunel_strict_depth), recursion_limit = "256")]
#![expect(refining_impl_trait)]
// clippy before 1.94 flags libtest's generated test array as a large stack array
#![cfg_attr(
	test,
	allow(clippy::allow_attributes, clippy::large_stack_arrays)
)]

mod manager;
mod once_services;
mod service;
pub mod services;
#[cfg(test)]
mod test_utils;

pub mod account_data;
pub mod admin;
pub mod antispam;
pub mod appservice;
pub mod client;
pub mod config;
pub mod deactivate;
pub mod delayed_events;
pub mod emergency;
pub mod federation;
pub mod fetcher;
pub mod globals;
pub mod integrity;
pub mod key_backups;
#[cfg(feature = "livekit")]
pub mod livekit;
pub mod login_ratelimit;
pub mod media;
pub mod membership;
pub mod migrations;
pub mod oauth;
pub mod presence;
pub mod profile;
pub mod pusher;
pub mod registration_tokens;
pub mod rendezvous;
pub mod resolver;
pub mod rooms;
pub mod sending;
#[cfg_attr(not(feature = "email"), path = "sendmail/stub.rs")]
pub mod sendmail;
pub mod server_keys;
pub mod storage;
pub mod sync;
pub mod tasks;
pub mod threepid;
pub mod transaction_ids;
pub mod turn;
pub mod uiaa;
pub mod users;

pub(crate) use once_services::OnceServices;
pub(crate) use service::{Args, Service};

pub(crate) type SelfServices = std::sync::Arc<OnceServices>;

use log as _;

pub use crate::services::Services;

tuwunel_core::mod_ctor! {}
tuwunel_core::mod_dtor! {}
tuwunel_core::rustc_flags_capture! {}
