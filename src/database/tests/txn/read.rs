use std::{path::Path, pin::pin, sync::Arc};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt};
use tuwunel_core::{Result, config::Figment, result::NotFound};

use crate::{
	Database, Handle, Interfix, Map, Txn,
	tests::{database_path, new_server},
};

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

type Found = Result<Option<Vec<u8>>>;

#[tokio::test]
async fn reads_through_queued_operations() -> Result {
	let path = database_path("txn-read");

	// One database for every case, each on its own maps: every open database holds
	// hundreds of file descriptors while the crate's tests run in parallel.
	let db = open_at(&path, &["fresh"]).await?;
	let before_reopen = cases_before_reopen(&db).await;

	drop(db);

	// Reopened even after a failure, so the database is removed when it closes.
	let db = open_at(&path, &["cleanup"]).await?;

	before_reopen?;
	presence_survives_commit_and_reopen(&db).await?;
	a_dropped_read_leaves_the_transaction_whole(&db).await
}

async fn cases_before_reopen(db: &Database) -> Result {
	point_reads_see_the_last_queued_operation(db).await?;
	prefix_reads_merge_in_key_order(db).await?;
	typed_prefix_reads_decode_queued_rows(db).await?;
	owned_keys_delete_each_distinct_row(db).await?;
	a_writer_holding_the_transaction_across_reads_is_send(db).await?;
	presence_is_read_from_the_batch(db).await?;
	rows_stored_for_a_cold_seek(db)
}

async fn point_reads_see_the_last_queued_operation(db: &Database) -> Result {
	let map = db.get("alias_roomid")?;
	let other = db.get("alias_userid")?;

	Txn::insert(map, [(b"stored".as_slice(), b"base".as_slice()), (b"shown", b"base")]).execute();

	let mut txn = db.txn();

	txn.insert_raw(map, b"put", b"first");
	txn.insert_raw(map, b"put", b"second");
	txn.del_raw(map, b"stored");
	txn.del_raw(map, b"again");
	txn.insert_raw(map, b"again", b"back");
	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(other, b"put", b"elsewhere");
	txn.put(map, ("room", 1_u64), 7_u64);

	assert_eq!(read(txn.get(map, b"put")).await?, Some(b"second".to_vec()));
	assert_eq!(read(txn.get(map, b"stored")).await?, None);
	assert_eq!(read(txn.get(map, b"shown")).await?, Some(b"base".to_vec()));
	assert_eq!(read(txn.get(map, b"again")).await?, Some(b"back".to_vec()));
	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"absent")).await?, None);
	assert_eq!(read(txn.get(other, b"put")).await?, Some(b"elsewhere".to_vec()));
	assert_eq!(read(txn.get(other, b"stored")).await?, None);
	assert_eq!(txn.qry(map, &("room", 1_u64)).await?.as_ref(), 7_u64.to_be_bytes());

	Txn::insert(map, [(b"shown", b"changed")]).execute();

	assert_eq!(read(txn.get(map, b"shown")).await?, Some(b"changed".to_vec()));

	txn.execute();

	assert_eq!(map.get(b"put").await?.as_ref(), b"second");
	assert_eq!(map.get(b"empty").await?.as_ref(), b"");
	assert!(map.get(b"stored").await.is_not_found());

	Ok(())
}

async fn prefix_reads_merge_in_key_order(db: &Database) -> Result {
	let map = db.get("aliasid_alias")?;
	let other = db.get("alias_userid")?;
	let stored: [(&[u8], &[u8]); 6] = [
		(b"a", b"0"),
		(b"a1", b"1"),
		(b"a3", b"3"),
		(b"a5", b"5"),
		(b"a7", b"7"),
		(b"b1", b"b"),
	];

	Txn::insert(map, stored).execute();

	let mut txn = db.txn();

	txn.insert_raw(map, b"a", b"staged");
	txn.insert_raw(map, b"a0", b"queued");
	txn.insert_raw(map, b"a2", b"first");
	txn.insert_raw(map, b"a2", b"queued");
	txn.insert_raw(map, b"a3", b"replaced");
	txn.insert_raw(map, b"a6", b"first");
	txn.del_raw(map, b"a6");
	txn.del_raw(map, b"a7");
	txn.insert_raw(map, b"a7", b"back");
	txn.insert_raw(map, b"a\xFF", b"queued");
	txn.del_raw(map, b"a5");
	txn.del_raw(map, b"a4");
	txn.insert_raw(map, b"b0", b"queued");
	txn.insert_raw(other, b"a2", b"other");

	let entries: Entries = txn
		.raw_stream_prefix(map, b"a")
		.map_ok(|(key, val)| (key.to_vec(), val.to_vec()))
		.try_collect()
		.await?;

	let expected: [(&[u8], &[u8]); 7] = [
		(b"a", b"staged"),
		(b"a0", b"queued"),
		(b"a1", b"1"),
		(b"a2", b"queued"),
		(b"a3", b"replaced"),
		(b"a7", b"back"),
		(b"a\xFF", b"queued"),
	];

	assert_eq!(entries, expected.map(|(key, val)| (key.to_vec(), val.to_vec())));

	let keys: Vec<Vec<u8>> = txn
		.raw_keys_prefix(map, b"a")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	assert_eq!(keys, expected.map(|(key, _)| key.to_vec()));

	let keys: Vec<Vec<u8>> = txn
		.raw_keys_prefix(map, b"b")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	assert_eq!(keys, [b"b0".to_vec(), b"b1".to_vec()]);

	Ok(())
}

async fn typed_prefix_reads_decode_queued_rows(db: &Database) -> Result {
	let map = db.get("bannedroomids")?;
	let target = map.as_ref();

	Txn::put_each([(target, ("room", "@a"), 1_u64), (target, ("room", "@c"), 3_u64)]).execute();

	let mut txn = db.txn();

	txn.put(map, ("room", "@b"), 2_u64);
	txn.del(map, ("room", "@c"));
	txn.put(map, ("roomy", "@d"), 4_u64);

	let keys: Vec<(String, String)> = txn
		.keys_prefix(map, &("room", Interfix))
		.map_ok(|(room, user): (&str, &str)| (room.to_owned(), user.to_owned()))
		.try_collect()
		.await?;

	assert_eq!(keys, [
		("room".to_owned(), "@a".to_owned()),
		("room".to_owned(), "@b".to_owned())
	]);

	let values: Vec<u64> = txn
		.stream_prefix(map, &("room", Interfix))
		.map_ok(|(_, val): ((&str, &str), u64)| val)
		.try_collect()
		.await?;

	assert_eq!(values, [1, 2]);

	Ok(())
}

async fn owned_keys_delete_each_distinct_row(db: &Database) -> Result {
	let map = db.get("disabledroomids")?;
	let stored: [(&[u8], &[u8]); 3] = [(b"k1", b""), (b"k2", b""), (b"k3", b"")];

	Txn::insert(map, stored).execute();

	let mut txn = db.txn();

	txn.insert_raw(map, b"k4", b"");

	let keys: Vec<Vec<u8>> = txn
		.raw_keys_prefix(map, b"k")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	assert_eq!(keys, [b"k1".to_vec(), b"k2".to_vec(), b"k3".to_vec(), b"k4".to_vec()]);

	txn.extend(keys.iter().map(|key| (map.as_ref(), key)));

	for key in &keys {
		assert_eq!(read(txn.get(map, key)).await?, None, "{key:?} survived its delete");
	}

	let left = txn.raw_keys_prefix(map, b"k").count().await;

	assert_eq!(left, 0, "a queued delete left its row visible");

	txn.execute();

	let left = map.raw_keys_prefix(b"k").count().await;

	assert_eq!(left, 0, "a committed delete left its row stored");

	Ok(())
}

/// Stores rows in a table file before the database closes.
///
/// A flush reads its table back into the block cache, and the reopened database
/// starts with an empty one, so the first seek over these rows goes to the pool.
fn rows_stored_for_a_cold_seek(db: &Database) -> Result {
	let map = db.get("backupid_algorithm")?;
	let stored: [(&[u8], &[u8]); 2] = [(b"p1", b"1"), (b"p3", b"3")];

	Txn::insert(map, stored).execute();
	map.sort()
}

async fn a_dropped_read_leaves_the_transaction_whole(db: &Database) -> Result {
	let map = db.get("backupid_algorithm")?;
	let mut txn = db.txn();

	txn.insert_raw(map, b"p2", b"queued");

	let polled = poll_once(txn.raw_keys_prefix(map, b"p"));

	assert!(
		polled.is_none(),
		"the flushed rows did not send the seek to the pool: {polled:?}"
	);

	let first = first_key(txn.raw_keys_prefix(map, b"p")).await?;

	assert_eq!(first, Some(b"p1".to_vec()));

	txn.insert_raw(map, b"p4", b"queued");

	let keys: Vec<Vec<u8>> = txn
		.raw_keys_prefix(map, b"p")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	assert_eq!(keys, [b"p1".to_vec(), b"p2".to_vec(), b"p3".to_vec(), b"p4".to_vec()]);

	txn.execute();

	let key_count = map.raw_keys_prefix(b"p").count().await;

	assert_eq!(key_count, 4);

	Ok(())
}

async fn a_writer_holding_the_transaction_across_reads_is_send(db: &Database) -> Result {
	let map = db.get("backupid_etag")?;
	let stored: [(&[u8], &[u8]); 2] = [(b"k1", b"copied"), (b"k2", b"")];

	Txn::insert(map, stored).execute();

	let mut txn = db.txn();

	sent(copy_first_value(&mut txn, map)).await?;
	txn.execute();

	assert_eq!(map.get(b"k2").await?.as_ref(), b"copied");

	Ok(())
}

/// Copies the first key's value to every key under the prefix.
///
/// The future holds the transaction by `&mut` across its reads.
async fn copy_first_value(txn: &mut Txn, map: &Arc<Map>) -> Result {
	let keys: Vec<Vec<u8>> = txn
		.raw_keys_prefix(map, b"k")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	let value = txn.get(map, b"k1").await?.to_vec();

	txn.extend(keys.iter().map(|key| (map.as_ref(), key, &value)));

	Ok(())
}

fn sent<T: Send>(value: T) -> T { value }

async fn presence_is_read_from_the_batch(db: &Database) -> Result {
	let map = db.get("backupkeyid_backup")?;
	let mut txn = db.txn();

	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(map, b"gone", b"value");
	txn.del_raw(map, b"gone");

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"gone")).await?, None);

	txn.execute();

	Ok(())
}

async fn presence_survives_commit_and_reopen(db: &Database) -> Result {
	let map = db.get("backupkeyid_backup")?;
	let txn = db.txn();

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"gone")).await?, None);

	Ok(())
}

async fn read<'a, F>(get: F) -> Found
where
	F: Future<Output = Result<Handle<'a>>> + Send,
{
	get.map(|result| {
		result
			.present()
			.map(|handle| handle.map(Vec::from))
	})
	.await
}

/// Polls a merged prefix stream once, then drops it.
///
/// `None` is a pending poll: the stream drops while its database seek waits on
/// the pool.
fn poll_once<'a, S>(stream: S) -> Option<Found>
where
	S: Stream<Item = Result<&'a [u8]>>,
{
	pin!(stream)
		.map_ok(<[u8]>::to_vec)
		.next()
		.now_or_never()
		.map(Option::transpose)
}

/// Polls a merged prefix stream to its first key, then drops it mid-stream.
///
/// The key is copied before the stream drops, since a database key borrows the
/// cursor the drop releases.
async fn first_key<'a, S>(stream: S) -> Found
where
	S: Stream<Item = Result<&'a [u8]>> + Send,
{
	pin!(stream)
		.map_ok(<[u8]>::to_vec)
		.try_next()
		.await
}

async fn open_at(path: &Path, test: &[&str]) -> Result<Arc<Database>> {
	let config = Figment::new()
		.merge(("server_name", "localhost"))
		.merge(("database_path", path))
		.merge(("test", test));

	Database::open(&new_server(&config)?).await
}
