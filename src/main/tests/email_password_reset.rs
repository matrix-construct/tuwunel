#![cfg(test)]
#![cfg(feature = "email")]
#![cfg(feature = "jwt_login")]

use harness::run as run_fixture;
use tuwunel_core::{
	Result,
	ruma::exports::serde::{Deserialize, Serialize},
};

#[expect(dead_code)]
// Only registration and the readiness probe are used from the client harness.
mod client;
#[path = "fixture/config.rs"]
mod config;
#[expect(dead_code)] // Only `boot_with` is used from the boot fixture.
mod fixture;
#[path = "email_password_reset/harness.rs"]
mod harness;
#[path = "email_password_reset/http.rs"]
mod http;
mod jwt;
#[path = "email_password_reset/locked.rs"]
mod locked;
#[path = "fixture/phases.rs"]
mod phases;
#[path = "email_password_reset/requests.rs"]
mod requests;
#[path = "fixture/restore.rs"]
mod restore;
#[path = "email_password_reset/scenarios.rs"]
mod scenarios;
mod smtp;

#[derive(Deserialize, Serialize)]
#[serde(crate = "tuwunel_core::ruma::exports::serde")]
struct RestartState {
	sid: String,
	b_session: String,
	b_device: String,
	a_password_hash: String,
	b_password_hash: String,
	masked: (u16, String),
	deactivated_sid: String,
}

#[derive(Clone, Copy)]
struct Substitution<'a> {
	session: &'a str,
	user: &'a str,
	email: &'a str,
	device: &'a str,
}

struct Reset<'a> {
	sid: &'a str,
	client_secret: &'a str,
	new_password: &'a str,
	logout_devices: Option<bool>,
	substitution: Substitution<'a>,
}

#[test]
fn logged_out_email_password_reset_is_single_use() -> Result { run_fixture() }
