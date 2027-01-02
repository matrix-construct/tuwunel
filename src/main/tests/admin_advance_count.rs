#![cfg(test)]

use tuwunel_admin::{fini, init};
use tuwunel_core::{Err, Result, utils::time::now_millis};
use tuwunel_service::Services;

use self::maintain::maintain;

#[path = "fixture/maintain.rs"]
mod maintain;

/// `server advance-count` moves the count past the time it ran and stores it,
/// and a count already past the floor it is given is left alone.
///
/// The count is read from the service and from the record a restart resumes
/// from, and the reply names the count before and after.
#[test]
fn admin_advance_count() -> Result { maintain("admin-advance-count", [], exercise) }

async fn exercise(services: &Services) -> Result {
	init(&services.admin);

	let outcome = advances_and_leaves(services).await;

	fini(&services.admin);

	outcome
}

async fn advances_and_leaves(services: &Services) -> Result {
	let before = services.globals.current_count();
	let floor = now_millis();
	let reply = run(services, "server advance-count").await?;
	let advanced = services.globals.current_count();

	if advanced < floor {
		return Err!("the count {advanced} is past the time the command ran, {floor}");
	}

	if !reply.starts_with("Advanced the count from ")
		|| !reply.ends_with(&format!(" to {advanced}."))
	{
		return Err!("the advance names the count before and after: {reply}");
	}

	if stored(services)? != advanced {
		return Err!("the stored count is the advanced one");
	}

	let reply = run(services, &format!("server advance-count {before}")).await?;

	if !reply.contains(&format!("Left the count at {advanced}")) {
		return Err!("a lower floor leaves the count: {reply}");
	}

	if services.globals.current_count() != advanced {
		return Err!("a lower floor moved the count");
	}

	Ok(())
}

async fn run(services: &Services, command: &str) -> Result<String> {
	match services
		.admin
		.command_in_place(command.into())
		.await
	{
		| Ok(Some(output)) => Ok(output.as_str().to_owned()),
		| Ok(None) => Err!("{command:?} succeeded without output"),
		| Err(output) => Err!("{command:?} was refused: {}", output.as_str()),
	}
}

/// The count as recorded in the database, which a restart reads.
fn stored(services: &Services) -> Result<u64> {
	let record = services.db["global"].get_blocking(b"c")?;

	Ok(u64::from_be_bytes(record.as_ref().try_into()?))
}
