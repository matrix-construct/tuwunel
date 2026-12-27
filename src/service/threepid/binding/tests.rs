//! Tests for moving an email address between accounts.
//!
//! They cover the rows a move leaves, the writers that wait for an address, a
//! replaced list that names an address the account no longer holds, and rows
//! that cannot be read.

use tuwunel_core::{config::Figment, utils::ReadyExt};

use super::*;
use crate::{
	test_utils::{Warnings, alice, bob, fixture, released_after},
	threepid::Service,
};

const ADDRESS: &str = "shared@example.test";

/// A bound address moves to the next account whole.
///
/// The account that held it stops listing it, and a warning names both. Neither
/// binding it again nor a claim by the first account changes anything.
#[tokio::test]
async fn a_bound_address_moves_whole() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let threepid = &fixture.services.threepid;
	let warnings = Warnings::capture();

	put(threepid, alice()).await?;

	assert_eq!(warnings.count(), 0, "a free address was reported as moved");

	put(threepid, bob()).await?;

	assert!(!lists(threepid, alice()).await, "the first account still lists the address");
	assert!(lists(threepid, bob()).await);
	assert_eq!(owner(threepid).await?.as_deref(), Some(bob()));

	assert_eq!(warnings.count(), 1);
	assert!(warnings.warned("prior", alice().as_str()));
	assert!(warnings.warned("user_id", bob().as_str()));
	assert!(!warnings.contain(ADDRESS), "the address was logged");

	put(threepid, bob()).await?;

	assert_eq!(warnings.count(), 1, "the account's own address was reported as moved");

	let now = MilliSecondsSinceUnixEpoch::now();
	let claimed = threepid
		.bind_unclaimed(alice(), ADDRESS, Medium::Email, now, now)
		.await?;

	assert!(!claimed, "a held address was claimed");
	assert!(!lists(threepid, alice()).await);

	threepid.del_binding(bob(), ADDRESS).await?;

	assert!(!lists(threepid, bob()).await);
	assert_eq!(owner(threepid).await?, None);

	Ok(())
}

/// A writer that waited for an address acts on the owner it finds afterwards.
///
/// By the owner from before the wait, a move would leave the row of an account
/// bound meanwhile, and a removal would take the address from its new owner.
#[tokio::test]
async fn a_writer_waits_for_the_address() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let threepid = &fixture.services.threepid;
	let held = threepid.lock_binding(ADDRESS).await;
	let bound_meanwhile = async { threepid.write_binding(alice(), ADDRESS, binding(), None) };

	released_after(held, bound_meanwhile, put(threepid, bob())).await?;

	assert!(!lists(threepid, alice()).await, "the move missed the owner it waited for");
	assert_eq!(owner(threepid).await?.as_deref(), Some(bob()));

	put(threepid, alice()).await?;

	let held = threepid.lock_binding(ADDRESS).await;
	let moved_meanwhile =
		async { threepid.write_binding(bob(), ADDRESS, binding(), Some(alice())) };

	released_after(held, moved_meanwhile, threepid.del_binding(alice(), ADDRESS)).await?;

	assert!(lists(threepid, bob()).await);
	assert_eq!(owner(threepid).await?.as_deref(), Some(bob()));

	Ok(())
}

/// A replaced list is compared with the rows the account itself lists.
///
/// Older versions left the previous owner's row behind when an address moved. A
/// list that repeats such a row does not take the address back, and one without
/// it removes the row alone.
#[tokio::test]
async fn replacing_reads_the_accounts_own_rows() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let threepid = &fixture.services.threepid;
	let warnings = Warnings::capture();

	threepid.write_binding(alice(), ADDRESS, binding(), None);
	threepid.write_binding(bob(), ADDRESS, binding(), None);

	threepid
		.replace_emails(alice(), &[ADDRESS.to_owned()].into())
		.await?;

	assert_eq!(owner(threepid).await?.as_deref(), Some(bob()));

	assert!(lists(threepid, bob()).await, "an unchanged list took the address back");
	assert_eq!(warnings.count(), 0);

	threepid
		.replace_emails(alice(), &BTreeSet::new())
		.await?;

	assert!(!lists(threepid, alice()).await);
	assert!(lists(threepid, bob()).await);
	assert_eq!(owner(threepid).await?.as_deref(), Some(bob()));

	Ok(())
}

/// A writer that cannot read what is stored writes nothing.
///
/// Taking the failure for a free address, a bind would seize it from its owner;
/// taking it for an address of another account, a removal would leave the
/// address resolving to an account that no longer lists it. Only an erased
/// account's own row goes all the same.
#[tokio::test]
async fn an_unreadable_row_stops_its_writer() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let threepid = &fixture.services.threepid;

	put(threepid, alice()).await?;
	threepid
		.db
		.email_userid
		.insert(ADDRESS, "unreadable");

	assert!(put(threepid, bob()).await.is_err());
	assert!(!lists(threepid, bob()).await, "bound over an unreadable owner");
	assert!(
		threepid
			.del_binding(alice(), ADDRESS)
			.await
			.is_err()
	);

	assert!(lists(threepid, alice()).await, "removed under an unreadable owner");

	threepid.forget_binding(alice(), ADDRESS).await;

	assert!(!lists(threepid, alice()).await, "an erased account still lists the address");
	assert!(owner(threepid).await.is_err(), "erased an owner it could not read");

	threepid.write_binding(alice(), ADDRESS, binding(), None);

	threepid
		.db
		.userid_email
		.put_raw((alice(), "unreadable@example.test"), "unreadable");

	let replaced = threepid
		.replace_emails(alice(), &BTreeSet::new())
		.await;

	assert!(replaced.is_err(), "replaced a list that cannot be read");
	assert!(lists(threepid, alice()).await);

	Ok(())
}

async fn put(threepid: &Service, user_id: &UserId) -> Result {
	let now = MilliSecondsSinceUnixEpoch::now();

	threepid
		.put_binding(user_id, ADDRESS, Medium::Email, now, now)
		.await
}

async fn lists(threepid: &Service, user_id: &UserId) -> bool {
	threepid
		.get_bindings(user_id)
		.ready_any(|tpid| tpid.address == ADDRESS)
		.await
}

async fn owner(threepid: &Service) -> Result<Option<OwnedUserId>> {
	threepid.user_id_for_email(ADDRESS).await
}

fn binding() -> Binding {
	let now = MilliSecondsSinceUnixEpoch::now();

	Binding {
		medium: Medium::Email,
		validated_at: now,
		added_at: now,
	}
}
