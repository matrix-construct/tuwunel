use tuwunel_core::{Err, Result};

use crate::{admin_command, utils::parse_existing_local_user_id};

#[admin_command]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn reactivate(&self, user_id: String) -> Result {
	let user_id = parse_existing_local_user_id(self.services, &user_id).await?;
	let users = &self.services.users;

	// The locked result decides: another writer may have activated it meanwhile.
	if !users.was_deactivated(&user_id).await || !users.reactivate_account(&user_id).await? {
		return Err!(
			"User {user_id} is not deactivated. Appservice users, guests and the server user \
			 have no password by design."
		);
	}

	write!(
		self,
		"User {user_id} has been reactivated without a password. They can sign in through a \
		 linked identity provider, LDAP or JWT, or with a password once you set one with `users \
		 reset-password`. Their devices are gone. Their rooms, profile and admin rights are \
		 gone too, unless the account was deactivated with --no-leave-rooms."
	)
	.await?;

	if users.is_erased(&user_id).await {
		write!(
			self,
			" The account is still marked erased, so their messages, new ones included, are \
			 pruned for anyone who was not in the room at the time. The erasure also removed \
			 their email addresses and account data. `users unerase {user_id}` clears the mark."
		)
		.await?;
	}

	Ok(())
}
