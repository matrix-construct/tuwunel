//! Tests the order of a listing, where a space's rooms come right after it.
//!
//! The walk has to end when spaces name each other, and to reach a room that only
//! the shorter of two paths leaves within its depth.

use tuwunel_core::Result;

use super::{super::client::field, boot_world, names, page, public, space, token_of};

/// A space's rooms are listed before the space's next sibling.
///
/// The tree is Complement's, with a loop from the innermost space back to the
/// root. The page token continues in the same order.
#[test]
fn a_space_is_listed_with_its_rooms_after_it() -> Result {
	boot_world("hierarchy-order", async |world| {
		let root = world.owner.create_room(&space("root")).await?;

		let r1 = world.child(&root, &public("r1"), "a").await?;

		let ss1 = world.child(&root, &space("ss1"), "b").await?;

		let r2 = world.child(&root, &public("r2"), "c").await?;

		let ss2 = world.child(&ss1, &space("ss2"), "a").await?;

		world.child(&ss2, &public("r3"), "a").await?;
		world.child(&ss2, &public("r4"), "b").await?;
		world.link_local(&ss2, &root, "c").await?;

		let whole = page(&world.reader, &root, "").await?;

		assert_eq!(names(&whole), ["root", "r1", "ss1", "ss2", "r3", "r4", "r2"]);

		let first = page(&world.reader, &root, "limit=4").await?;
		let token = field(&first, "next_batch")?;
		let second = page(&world.reader, &root, &format!("limit=4&from={token}")).await?;

		assert_eq!(names(&first), ["root", "r1", "ss1", "ss2"]);
		assert_eq!(names(&second), ["r3", "r4", "r2"]);

		// A breadth-first walk returned these rooms on its first page.
		let token = token_of(world, &[root.clone(), r1, ss1, r2]).await?;
		let resumed = page(&world.reader, &root, &format!("from={token}")).await?;

		assert_eq!(names(&resumed), ["ss2", "r3", "r4"]);

		Ok(())
	})
}

/// A space reachable by a long and a short path shows its rooms by the short.
///
/// The long path comes first and meets `c` at the greatest depth, where its
/// children are cut off. The root also names `c`, and by that path the room in
/// it is within reach. Neither is listed twice.
#[test]
fn a_shorter_path_still_shows_what_a_longer_one_cut_off() -> Result {
	boot_world("hierarchy-shortcut", async |world| {
		let root = world.owner.create_room(&space("root")).await?;
		let a = world.child(&root, &space("a"), "a").await?;
		let b = world.child(&a, &space("b"), "a").await?;
		let c = world.child(&b, &space("c"), "a").await?;

		world.child(&c, &public("room"), "a").await?;
		world.link_local(&root, &c, "b").await?;

		let listed = page(&world.reader, &root, "max_depth=3").await?;

		assert_eq!(names(&listed), ["root", "a", "b", "c", "room"]);

		Ok(())
	})
}
