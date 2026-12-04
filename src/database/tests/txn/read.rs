use std::{path::Path, pin::pin, sync::Arc};

use futures::{
	FutureExt, Stream, StreamExt, TryStreamExt,
	future::{try_join, try_join_all},
};
use tuwunel_core::{Result, config::Figment, result::NotFound};

use crate::{
	Database, Engine, Handle, Interfix, Map, Txn,
	tests::{database_path, new_server},
	txn::INDEX_THRESHOLD,
};

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

type Found = Result<Option<Vec<u8>>>;

/// A constructor picks the form of a transaction's batch.
type Form = fn(&Arc<Engine>) -> Txn;

/// Answers hold the point reads and the entries under a prefix, as one form
/// returns them.
type Answers = (Vec<Option<Vec<u8>>>, Entries);

/// A transcript records a form's answers at each stage, the keys its watchers
/// see, and what it stored.
type Transcript = (Vec<Answers>, Vec<(bool, Vec<u8>)>, [Entries; 2]);

/// Each run of the switch case stages plain, plain then indexed midway, or
/// indexed from the start.
#[derive(Clone, Copy)]
enum Switch {
	Plain,
	Promoted,
	Indexed,
}

const FORMS: [Form; 2] = [Txn::new, Txn::indexed];

/// Each form of the switch case stages into its own pair of maps, so their
/// stored rows compare.
const SWITCH_MAPS: [[&str; 2]; 3] = [
	["delayid_event", "delayid_finalised"],
	["dueat_delayid", "email_userid"],
	["lazyloadedids", "mediaid_user"],
];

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
	cases_after_reopen(&db).await
}

// The forms run in turn: each case reads what its earlier run left stored.
async fn cases_before_reopen(db: &Database) -> Result {
	for form in FORMS {
		cases_in_form(db, form).await?;
	}

	the_forms_answer_alike(db).await?;
	indexing_waits_for_a_point_read(db).await?;
	a_map_outside_the_catalog_stays_plain(db).await?;
	rows_stored_for_a_cold_seek(db)
}

async fn cases_in_form(db: &Database, form: Form) -> Result {
	point_reads_see_the_last_queued_operation(db, form).await?;
	prefix_reads_merge_in_key_order(db, form).await?;
	typed_prefix_reads_decode_queued_rows(db, form).await?;
	owned_keys_delete_each_distinct_row(db, form).await?;
	a_writer_holding_the_transaction_across_reads_is_send(db, form).await?;
	presence_is_read_from_the_batch(db, form).await
}

async fn point_reads_see_the_last_queued_operation(db: &Database, form: Form) -> Result {
	let map = db.get("alias_roomid")?;
	let other = db.get("alias_userid")?;

	Txn::insert(map, [(b"stored".as_slice(), b"base".as_slice()), (b"shown", b"base")]).execute();

	let mut txn = form(&db.engine);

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

async fn prefix_reads_merge_in_key_order(db: &Database, form: Form) -> Result {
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

	let mut txn = form(&db.engine);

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

async fn typed_prefix_reads_decode_queued_rows(db: &Database, form: Form) -> Result {
	let map = db.get("bannedroomids")?;
	let target = map.as_ref();

	Txn::put_each([(target, ("room", "@a"), 1_u64), (target, ("room", "@c"), 3_u64)]).execute();

	let mut txn = form(&db.engine);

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

async fn owned_keys_delete_each_distinct_row(db: &Database, form: Form) -> Result {
	let map = db.get("disabledroomids")?;
	let stored: [(&[u8], &[u8]); 3] = [(b"k1", b""), (b"k2", b""), (b"k3", b"")];

	Txn::insert(map, stored).execute();

	let mut txn = form(&db.engine);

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

async fn a_writer_holding_the_transaction_across_reads_is_send(
	db: &Database,
	form: Form,
) -> Result {
	let map = db.get("backupid_etag")?;
	let stored: [(&[u8], &[u8]); 2] = [(b"k1", b"copied"), (b"k2", b"")];

	Txn::insert(map, stored).execute();

	let mut txn = form(&db.engine);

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

async fn presence_is_read_from_the_batch(db: &Database, form: Form) -> Result {
	let map = db.get("backupkeyid_backup")?;
	let mut txn = form(&db.engine);

	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(map, b"gone", b"value");
	txn.del_raw(map, b"gone");

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"gone")).await?, None);

	txn.execute();

	Ok(())
}

/// Stages the same operations plain, plain then indexed midway, and indexed
/// from the start, each on its own maps.
///
/// Every read answers alike in the three forms, before and after the midway
/// index; the forms queue the same watcher keys, each commit wakes a watcher on
/// the prefix, and the forms store the same rows.
async fn the_forms_answer_alike(db: &Database) -> Result {
	let [plain_maps, promoted_maps, indexed_maps] = SWITCH_MAPS;
	let plain = transcript(db, Switch::Plain, plain_maps).await?;
	let promoted = transcript(db, Switch::Promoted, promoted_maps).await?;
	let indexed = transcript(db, Switch::Indexed, indexed_maps).await?;

	assert_eq!(promoted, plain, "promotion changed an answer");
	assert_eq!(indexed, plain, "the indexed form answered differently");

	let (answers, ..) = plain;
	let found = |val: &[u8]| Some(val.to_vec());

	assert_eq!(answers[2].0, [
		found(b"third"),
		found(b""),
		None,
		found(b""),
		found(b"base"),
		None,
		found(b"queued"),
		None,
		found(b"queued"),
		None,
		found(b"returned"),
		found(b"base"),
	]);

	assert_eq!(answers[2].1, [
		(b"r1".to_vec(), b"queued".to_vec()),
		(b"r3".to_vec(), b"queued".to_vec())
	]);

	Ok(())
}

/// Runs the switch case's operations in one form on its own pair of maps.
async fn transcript(
	db: &Database,
	switch: Switch,
	[map, other]: [&str; 2],
) -> Result<Transcript> {
	let map = db.get(map)?;
	let other = db.get(other)?;
	let base: [(&[u8], &[u8]); 4] =
		[(b"stored", b"base"), (b"shown", b"base"), (b"r2", b"base"), (b"r4", b"base")];

	Txn::insert(map, base).execute();
	Txn::insert(other, [(b"stored", b"base")]).execute();

	let mut txn = match switch {
		| Switch::Plain | Switch::Promoted => db.txn(),
		| Switch::Indexed => Txn::indexed(&db.engine),
	};

	stage_first(&mut txn, map, other);

	let first = answers(&txn, map, other).await?;

	if matches!(switch, Switch::Promoted) {
		assert!(!txn.is_indexed(), "a small batch was indexed");
		txn.index();
		assert!(txn.is_indexed(), "promotion left the batch plain");
	}

	let midway = answers(&txn, map, other).await?;

	stage_second(&mut txn, map, other);

	let last = answers(&txn, map, other).await?;
	let keys = txn
		.keys()
		.map(|(watched, key)| (Arc::ptr_eq(&watched, other), key.to_vec()))
		.collect();

	let woken = map.watch_raw_prefix(b"r");

	txn.execute();

	assert!(woken.now_or_never().is_some(), "the commit did not wake a watcher");

	let stored = stored(map, other).await?;

	Ok((vec![first, midway, last], keys, stored))
}

fn stage_first(txn: &mut Txn, map: &Map, other: &Map) {
	txn.insert_raw(map, b"put", b"first");
	txn.insert_raw(map, b"put", b"second");
	txn.del_raw(map, b"stored");
	txn.del_raw(map, b"again");
	txn.insert_raw(map, b"again", b"back");
	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(other, b"put", b"elsewhere");
	txn.insert_raw(map, b"r1", b"queued");
	txn.del_raw(map, b"r2");
}

fn answers<'a>(
	txn: &'a Txn,
	map: &'a Arc<Map>,
	other: &'a Arc<Map>,
) -> impl Future<Output = Result<Answers>> + Send + 'a {
	let points: [(&Arc<Map>, &[u8]); 12] = [
		(map, b"put"),
		(map, b"stored"),
		(map, b"again"),
		(map, b"empty"),
		(map, b"shown"),
		(map, b"absent"),
		(map, b"r1"),
		(map, b"r2"),
		(map, b"r3"),
		(map, b"r4"),
		(other, b"put"),
		(other, b"stored"),
	];

	let points = try_join_all(points.map(|(map, key)| read(txn.get(map, key))));
	let entries = txn
		.raw_stream_prefix(map, b"r")
		.map_ok(|(key, val)| (key.to_vec(), val.to_vec()))
		.try_collect::<Entries>();

	try_join(points, entries)
}

fn stage_second(txn: &mut Txn, map: &Map, other: &Map) {
	txn.insert_raw(map, b"put", b"third");
	txn.del_raw(map, b"empty");
	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(map, b"stored", b"");
	txn.del_raw(other, b"put");
	txn.insert_raw(other, b"put", b"returned");
	txn.insert_raw(map, b"r3", b"queued");
	txn.del_raw(map, b"r4");
	txn.del_raw(map, b"again");
}

async fn stored(map: &Arc<Map>, other: &Arc<Map>) -> Result<[Entries; 2]> {
	let (map, other) = try_join(rows(map), rows(other)).await?;

	Ok([map, other])
}

fn rows(map: &Arc<Map>) -> impl Future<Output = Result<Entries>> + Send + '_ {
	map.raw_stream()
		.map_ok(|(key, val)| (key.to_vec(), val.to_vec()))
		.try_collect()
}

/// Neither staging alone nor a prefix read indexes a batch.
///
/// The first staging after a point read that finds the batch holding the
/// threshold indexes it; an empty value queued before still answers, and a
/// delete and a reinsert staged across it take effect. Clearing keeps the
/// indexed form and forgets the reads before it.
async fn indexing_waits_for_a_point_read(db: &Database) -> Result {
	let map = db.get("oauthid_session")?;
	let fill = |count: usize| (0..count).map(move |i| (map.as_ref(), i.to_be_bytes(), b""));
	let mut scanned = db.txn();

	scanned.insert_raw(map, b"scanned", b"");
	scanned.extend(fill(INDEX_THRESHOLD.saturating_mul(2)));

	assert!(!scanned.is_indexed(), "a batch never read was indexed");

	let keys: Vec<Vec<u8>> = scanned
		.raw_keys_prefix(map, b"scanned")
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await?;

	assert_eq!(keys, [b"scanned".to_vec()]);

	scanned.insert_raw(map, b"after", b"");

	assert!(!scanned.is_indexed(), "a prefix read armed promotion");

	let mut txn = db.txn();

	txn.insert_raw(map, b"empty", b"");
	txn.insert_raw(map, b"deleted", b"value");
	txn.insert_raw(map, b"again", b"old");
	txn.extend(fill(INDEX_THRESHOLD.saturating_sub(4)));

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert!(!txn.is_indexed(), "a read indexed the batch");

	txn.del_raw(map, b"deleted");

	assert!(!txn.is_indexed(), "a batch short of the threshold was indexed");

	txn.del_raw(map, b"again");

	assert!(txn.is_indexed(), "a batch read through at the threshold stayed plain");

	txn.insert_raw(map, b"again", b"new");

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"deleted")).await?, None);
	assert_eq!(read(txn.get(map, b"again")).await?, Some(b"new".to_vec()));

	txn.try_write()?;

	assert_eq!(map.get(b"empty").await?.as_ref(), b"");
	assert!(map.get(b"deleted").await.is_not_found());
	assert_eq!(map.get(b"again").await?.as_ref(), b"new");

	let mut cleared = Txn::indexed(&db.engine);

	cleared.insert_raw(map, b"cleared", b"queued");
	cleared.clear();

	assert!(cleared.is_empty(), "clearing kept an operation");
	assert!(cleared.is_indexed(), "clearing changed the form");
	assert_eq!(read(cleared.get(map, b"cleared")).await?, None);

	cleared.execute();

	assert!(map.get(b"cleared").await.is_not_found());

	let mut refilled = db.txn();

	assert_eq!(read(refilled.get(map, b"cleared")).await?, None);

	refilled.clear();
	refilled.extend(fill(INDEX_THRESHOLD.saturating_add(1)));

	assert!(!refilled.is_indexed(), "a read before clearing armed promotion");

	Ok(())
}

/// Promotion has no handle to replay a map outside the startup catalog with.
///
/// The batch stays plain and still reads and commits every operation, and a
/// transaction indexed from the start accepts the map.
async fn a_map_outside_the_catalog_stays_plain(db: &Database) -> Result {
	let outside = db
		.open_cf("default")?
		.expect("the default column family is open");

	let map = db.get("openidtoken_expiresatuserid")?;
	let fill = (0..INDEX_THRESHOLD).map(|i| (map.as_ref(), i.to_be_bytes(), b""));
	let mut txn = db.txn();

	txn.insert_raw(&outside, b"plain", b"queued");
	txn.extend(fill);

	assert_eq!(read(txn.get(&outside, b"plain")).await?, Some(b"queued".to_vec()));

	txn.insert_raw(map, b"after", b"queued");
	txn.index();

	assert!(!txn.is_indexed(), "a map outside the catalog was replayed");
	assert_eq!(read(txn.get(&outside, b"plain")).await?, Some(b"queued".to_vec()));
	assert_eq!(read(txn.get(map, b"after")).await?, Some(b"queued".to_vec()));

	txn.execute();

	assert_eq!(outside.get(b"plain").await?.as_ref(), b"queued");
	assert_eq!(map.get(b"after").await?.as_ref(), b"queued");

	let mut txn = Txn::indexed(&db.engine);

	txn.insert_raw(&outside, b"indexed", b"queued");

	assert_eq!(read(txn.get(&outside, b"indexed")).await?, Some(b"queued".to_vec()));

	txn.try_execute()?;

	assert_eq!(outside.get(b"indexed").await?.as_ref(), b"queued");

	Ok(())
}

/// Stores rows in table files before the database closes.
///
/// A flush reads its table back into the block cache, and the reopened database
/// starts with an empty one, so the first read of these rows goes to the pool.
/// Each map serves one cold read.
fn rows_stored_for_a_cold_seek(db: &Database) -> Result {
	let stored: [(&[u8], &[u8]); 2] = [(b"p1", b"1"), (b"p3", b"3")];

	["backupid_algorithm", "userid_blurhash", "userid_erased"]
		.into_iter()
		.try_for_each(|name| {
			let map = db.get(name)?;

			Txn::insert(map, stored).execute();
			map.sort()
		})
}

async fn cases_after_reopen(db: &Database) -> Result {
	for form in FORMS {
		presence_survives_commit_and_reopen(db, form).await?;
	}

	the_forms_stored_alike(db).await?;
	a_dropped_read_leaves_the_transaction_whole(db, Txn::new, "backupid_algorithm").await?;
	a_dropped_read_leaves_the_transaction_whole(db, Txn::indexed, "userid_blurhash").await?;
	an_indexed_miss_reads_through_the_pool(db).await
}

async fn presence_survives_commit_and_reopen(db: &Database, form: Form) -> Result {
	let map = db.get("backupkeyid_backup")?;
	let txn = form(&db.engine);

	assert_eq!(read(txn.get(map, b"empty")).await?, Some(Vec::new()));
	assert_eq!(read(txn.get(map, b"gone")).await?, None);

	Ok(())
}

async fn the_forms_stored_alike(db: &Database) -> Result {
	let [plain_maps, promoted_maps, indexed_maps] = SWITCH_MAPS;
	let plain = stored_in(db, plain_maps).await?;

	assert_eq!(stored_in(db, promoted_maps).await?, plain, "promotion stored differently");
	assert_eq!(stored_in(db, indexed_maps).await?, plain, "the indexed form stored differently");

	Ok(())
}

async fn stored_in(db: &Database, [map, other]: [&str; 2]) -> Result<[Entries; 2]> {
	stored(db.get(map)?, db.get(other)?).await
}

async fn a_dropped_read_leaves_the_transaction_whole(
	db: &Database,
	form: Form,
	name: &str,
) -> Result {
	let map = db.get(name)?;
	let mut txn = form(&db.engine);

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

/// Reads a cold row an indexed batch lacks.
///
/// The row was flushed before the reopen, so the cache-tier read misses, and a
/// pending first poll shows the read went to the pool.
async fn an_indexed_miss_reads_through_the_pool(db: &Database) -> Result {
	let map = db.get("userid_erased")?;
	let mut txn = Txn::indexed(&db.engine);

	txn.insert_raw(map, b"p2", b"queued");

	let mut get = pin!(read(txn.get(map, b"p3")));

	assert!(
		get.as_mut().now_or_never().is_none(),
		"the flushed row did not send the read to the pool"
	);

	assert_eq!(get.await?, Some(b"3".to_vec()));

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
