#![allow(unused_features)] // 1.96.0-nightly 2026-03-07 bug
#![expect(clippy::needless_borrows_for_generic_args)]

mod cbor;
mod count;
mod open;
mod stream;
mod txn;

use std::{
	env::temp_dir,
	ffi::OsStr,
	fmt::Debug,
	fs::{read_dir, read_to_string, remove_dir_all},
	iter::repeat_with,
	path::{Path, PathBuf},
	process::id as process_id,
	sync::Arc,
};

use futures::{StreamExt, TryStreamExt};
use rocksdb::{
	WriteBatch,
	perf::{PerfMetric, PerfStatsLevel, set_perf_stats, with_thread_local},
};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tracing::subscriber::NoSubscriber;
use tuwunel_core::{
	Result, Server,
	arrayvec::ArrayVec,
	config::{Config, Figment, Sources},
	itertools::Itertools,
	log::{LogLevelReloadHandles, Logging, capture::State},
	metrics::Metrics,
	ruma::{EventId, OwnedEventId, RoomId, UserId, serde::Raw},
	utils::{BoolExt, rand::event_id as random_event_id, sys::maximize_fd_limit},
};

use crate::{
	Cbor, Database, Ignore, Interfix, Map, MapId, Txn,
	de::from_slice,
	keyval::{serialize_key, serialize_val},
	map,
	maps::{MAPS, descriptor},
	ser,
	ser::{Json, serialize_to_vec},
	txn::{Record, next_record},
};

#[tokio::test]
async fn catalog_handles_match_names() -> Result {
	let db = open_database("catalog-handles").await?;

	for (position, desc) in MAPS.iter().enumerate() {
		let Ok(map) = db.get(desc.name) else { continue };
		let id = MapId::named(desc.name);

		assert_eq!(id.0, position);
		assert!(Arc::ptr_eq(&db[id], map));
	}

	assert!(Arc::ptr_eq(&db[map!("pduid_pdu")], db.get("pduid_pdu")?));
	Ok(())
}

/// The database's own statistics are read without a map's handle.
///
/// RocksDB keeps them with the default column family, which no map uses.
#[tokio::test]
#[tracing::instrument(level = "debug")]
async fn database_statistics_are_kept_outside_the_maps() -> Result {
	const DB_STATS: &str = "rocksdb.dbstats";
	const NO_WRITES: &str = "Cumulative writes: 0 writes";

	let db = open_database("database-statistics").await?;
	let map = db.get("global")?;

	map.insert(b"statistics", b"one write");

	let database = db.engine.db_property(DB_STATS)?;
	let column = map.property(DB_STATS)?;

	assert!(database.contains("Cumulative writes: "), "{database}");
	assert!(!database.contains(NO_WRITES), "the write was not counted: {database}");
	assert!(
		column.contains(NO_WRITES),
		"RocksDB now counts writes in a map's family; `Map::property`'s doc and the split in \
		 `debug database-stats` can be revisited: {column}"
	);

	Ok(())
}

#[test]
fn descriptor_switches_default_off() {
	const DELTA_ENCODED: &[&str] = &[
		"roomcellposition_shorteventid",
		"roomcell_shorteventid",
		"roomgroupcellposition_shorteventid",
		"roomposition_changedcells",
	];

	const TOP_PINNED: &[&str] = &[
		"roomcellposition_shorteventid",
		"roomcell_shorteventid",
		"roomgroupcellposition_shorteventid",
		"roomposition_changedcells",
		"shortstatehash_statemeta",
	];

	for desc in MAPS {
		let name = desc.name;

		assert_eq!(desc.delta_encoding, DELTA_ENCODED.contains(&name), "{name}: delta_encoding");
		assert_eq!(desc.pin_top_index, TOP_PINNED.contains(&name), "{name}: pin_top_index");
	}
}

#[tokio::test]
async fn table_options_follow_descriptors() -> Result {
	let db = open_database("table-options").await?;
	let options = newest_options(&database_path("table-options"))?;

	MAPS.iter()
		.filter(|desc| !desc.dropped)
		.for_each(|desc| {
			let name = desc.name;
			let section = table_section(&options, name);
			let delta = format!("use_delta_encoding={}", desc.delta_encoding);
			let tier = desc.pin_top_index.copy_or("kNone", "kAll");
			let pinning = format!("top_level_index_pinning={tier};");

			assert!(section.lines().any(|line| line.trim() == delta), "{name}: {delta}");
			assert!(section.contains(&pinning), "{name}: {pinning}");
		});

	drop(db);
	Ok(())
}

/// The `OPTIONS-NNNNNN` file with the largest number at `path`, written last.
fn newest_options(path: &Path) -> Result<String> {
	let number = |name: &OsStr| -> Option<u64> {
		name.to_str()?
			.strip_prefix("OPTIONS-")?
			.parse()
			.ok()
	};

	let (_, newest) = read_dir(path)?
		.map_ok(|entry| entry.path())
		.filter_map_ok(|path| Some((number(path.file_name()?)?, path)))
		.fold_ok(None, |newest, options| newest.max(Some(options)))?
		.expect("RocksDB writes an options file on open");

	Ok(read_to_string(newest)?)
}

/// The family's table options, up to the next line that opens a section.
fn table_section<'a>(options: &'a str, name: &str) -> &'a str {
	let header = format!("[TableOptions/BlockBasedTable \"{name}\"]");
	let (_, section) = options
		.split_once(&header)
		.expect("every opened family has a table options section");

	section
		.split_once("\n[")
		.map_or(section, |(section, _)| section)
}

#[tokio::test]
async fn state_capacity_sizes_the_manifold_pool() -> Result {
	const MANIFOLD: [&str; 5] = [
		"roomcellposition_shorteventid",
		"roomcell_shorteventid",
		"roomgroupcellposition_shorteventid",
		"roomposition_changedcells",
		"shortstatehash_statemeta",
	];

	let path = database_path("state-capacity");
	let raw_config = base_config(&path).merge(("cache.state_capacity", 100_000));
	let db = Database::open(&new_server(&raw_config)?).await?;

	for name in MANIFOLD {
		let capacity = db
			.get(name)?
			.property_integer(c"rocksdb.block-cache-capacity")?;

		assert_eq!(capacity, 9 << 20, "{name}: 100,000 entries of 84 bytes, in whole MiB");
	}

	Ok(())
}

#[test]
#[cfg_attr(
	debug_assertions,
	should_panic(expected = "serializing string at the top-level")
)]
fn ser_str() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let s = serialize_to_vec(&user_id).expect("failed to serialize user_id");
	assert_eq!(&s, user_id.as_bytes());
}

#[test]
fn ser_tuple() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let mut a = user_id.as_bytes().to_vec();
	a.push(0xFF);
	a.extend_from_slice(room_id.as_bytes());

	let b = (user_id, room_id);
	let b = serialize_to_vec(&b).expect("failed to serialize tuple");

	assert_eq!(a, b);
}

#[test]
fn ser_tuple_option() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut a = Vec::<u8>::new();
	a.push(0xFF);
	a.extend_from_slice(user_id.as_bytes());

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let b: (Option<&RoomId>, &UserId) = (None, user_id);
	let b = serialize_to_vec(&b).expect("failed to serialize tuple");
	assert_eq!(a, b);

	let bb: (Option<&RoomId>, &UserId) = (Some(room_id), user_id);
	let bb = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bb);
}

#[test]
#[should_panic(expected = "I/O error: failed to write whole buffer")]
fn ser_overflow() {
	const BUFSIZE: usize = 10;

	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	assert!(BUFSIZE < user_id.as_str().len() + room_id.as_str().len());
	let mut buf = ArrayVec::<u8, BUFSIZE>::new();

	let val = (user_id, room_id);
	_ = ser::serialize(&mut buf, val).unwrap();
}

#[test]
fn ser_complex() {
	use tuwunel_core::ruma::Mxc;

	#[derive(Debug, Serialize)]
	struct Dim {
		width: u32,
		height: u32,
	}

	let mxc = Mxc {
		server_name: "example.com".try_into().unwrap(),
		media_id: "AbCdEfGhIjK",
	};

	let dim = Dim { width: 123, height: 456 };

	let mut a = Vec::new();
	a.extend_from_slice(b"mxc://");
	a.extend_from_slice(mxc.server_name.as_bytes());
	a.extend_from_slice(b"/");
	a.extend_from_slice(mxc.media_id.as_bytes());
	a.push(0xFF);
	a.extend_from_slice(&dim.width.to_be_bytes());
	a.extend_from_slice(&dim.height.to_be_bytes());
	a.push(0xFF);

	let d: &[u32] = &[dim.width, dim.height];
	let b = (mxc, d, Interfix);
	let b = serialize_to_vec(b).expect("failed to serialize complex");

	assert_eq!(a, b);
}

#[test]
fn ser_json() {
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let serialized = serialize_to_vec(Json(&filter)).expect("failed to serialize value");

	let s = String::from_utf8_lossy(&serialized);
	assert_eq!(&s, r#"{"event_fields":["content.body"]}"#);
}

#[test]
fn ser_json_value() {
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let value = serde_json::to_value(filter).expect("failed to serialize to serde_json::value");
	let serialized = serialize_to_vec(Json(value)).expect("failed to serialize value");

	let s = String::from_utf8_lossy(&serialized);
	assert_eq!(&s, r#"{"event_fields":["content.body"]}"#);
}

#[test]
fn ser_json_macro() {
	use serde_json::json;

	#[derive(Serialize)]
	struct Foo {
		foo: String,
	}

	let content = Foo { foo: "bar".to_owned() };
	let content = serde_json::to_value(content).expect("failed to serialize content");
	let sender: &UserId = "@foo:example.com".try_into().unwrap();
	let serialized = serialize_to_vec(Json(json!({
		"content": content,
		"sender": sender,
	})))
	.expect("failed to serialize value");

	let s = String::from_utf8_lossy(&serialized);
	assert_eq!(&s, r#"{"content":{"foo":"bar"},"sender":"@foo:example.com"}"#);
}

#[test]
#[cfg_attr(
	debug_assertions,
	should_panic(expected = "serializing string at the top-level")
)]
fn ser_json_raw() {
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let value =
		serde_json::value::to_raw_value(&filter).expect("failed to serialize to raw value");
	let a = serialize_to_vec(value.get()).expect("failed to serialize raw value");
	let s = String::from_utf8_lossy(&a);
	assert_eq!(&s, r#"{"event_fields":["content.body"]}"#);
}

#[test]
#[cfg_attr(
	debug_assertions,
	should_panic(expected = "you can skip serialization instead")
)]
fn ser_json_raw_json() {
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let value =
		serde_json::value::to_raw_value(&filter).expect("failed to serialize to raw value");
	let a = serialize_to_vec(Json(value)).expect("failed to serialize json value");
	let s = String::from_utf8_lossy(&a);
	assert_eq!(&s, r#"{"event_fields":["content.body"]}"#);
}

#[test]
fn ser_cbor() {
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let serialized = serialize_to_vec(Cbor(&filter)).expect("failed to serialize cbor");
	let deserialized: FilterDefinition = from_slice::<Cbor<_>>(&serialized)
		.expect("failed to deserialize cbor")
		.0;

	assert_eq!(filter.event_fields, deserialized.event_fields);
}

#[test]
#[cfg(disable)]
fn ser_cbor_ruma_raw() {
	use serde_json::value::RawValue;
	use tuwunel_core::ruma::api::client::filter::FilterDefinition;

	struct Foo {
		a: String,
		b: Box<RawValue>,
	}

	let filter = FilterDefinition {
		event_fields: Some(vec!["content.body".to_owned()]),
		..Default::default()
	};

	let foo = Foo {
		a: "test".into(),
		b: serde_json::value::to_raw_value(&filter).expect("failed to serialize to raw value"),
	};

	let serialized = serialize_to_vec(Cbor(&foo)).expect("failed to serialize cbor");
	let deserialized: Foo = from_slice::<Cbor<_>>(&serialized)
		.expect("failed to deserialize cbor")
		.0;

	assert_eq!(foo.a, deserialized.a);
	assert_eq!(foo.a.get(), deserialized.b.get());
}

/// `Raw<T>` does NOT round-trip through `Cbor`: serialization succeeds but
/// the value is encoded as a CBOR newtype struct that the JSON-flavored
/// `RawValue` deserializer cannot consume. Use `Json(...)` (see
/// `ser_json_raw_field_roundtrip` below) when a value contains a `Raw<T>`
/// field.
#[test]
#[should_panic(expected = "expected any valid JSON value")]
fn ser_cbor_raw_field_roundtrip() {
	#[derive(Debug, Serialize, Deserialize)]
	struct Entry {
		key: Raw<serde_json::Value>,
		used: bool,
	}

	let entry = Entry {
		key: Raw::from_json_string(r#"{"hello":"world","n":42}"#.to_owned())
			.expect("construct Raw"),
		used: false,
	};

	let serialized = serialize_to_vec(Cbor(&entry)).expect("serialize cbor");

	let _: Entry = from_slice::<Cbor<_>>(&serialized)
		.expect("deserialize cbor")
		.0;
}

/// Round-trip the same `Raw<T>`-bearing struct through `Json`. This is the
/// supported path: `RawValue`'s special-case in `serde_json` preserves the
/// inner JSON bytes verbatim across both directions.
#[test]
fn ser_json_raw_field_roundtrip() {
	#[derive(Debug, Serialize, Deserialize)]
	struct Entry {
		key: Raw<serde_json::Value>,
		used: bool,
	}

	let original_json = r#"{"hello":"world","n":42}"#;
	let entry = Entry {
		key: Raw::from_json_string(original_json.to_owned()).expect("construct Raw"),
		used: false,
	};

	let serialized = serialize_to_vec(Json(&entry)).expect("serialize json");

	let deserialized: Entry = from_slice::<Json<_>>(&serialized)
		.expect("deserialize json")
		.0;

	assert_eq!(entry.used, deserialized.used);
	assert_eq!(
		entry.key.json().get(),
		deserialized.key.json().get(),
		"Raw<T> JSON did not round-trip through Json"
	);
}

#[test]
fn de_u8() {
	for byte in u8::MIN..=u8::MAX {
		assert_eq!(from_slice::<u8>(&[byte]).expect("decode byte"), byte);
	}

	from_slice::<u8>(&[]).expect_err("empty input has no byte");
}

#[test]
fn de_tuple() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF!room:example.com";
	let (a, b): (&UserId, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, room_id, "deserialized room_id does not match");
}

#[test]
#[should_panic(expected = "failed to deserialize")]
fn de_tuple_invalid() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF@user:example.com";
	let (a, b): (&UserId, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, room_id, "deserialized room_id does not match");
}

#[test]
#[should_panic(expected = "failed to deserialize")]
fn de_tuple_incomplete() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, _): (&UserId, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
}

#[test]
fn de_tuple_incomplete_default() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, b): (&UserId, &str) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, "", "deserialized defaulted str does not match");
}

#[test]
#[should_panic(expected = "failed to deserialize")]
fn de_tuple_incomplete_nodefault() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, _): (&UserId, u64) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
}

#[test]
fn de_tuple_incomplete_option() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, b): (&UserId, Option<&str>) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, None, "deserialized defaulted Option does not match");
}

#[test]
fn de_tuple_incomplete_str() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, b): (&UserId, &str) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, "", "trailing &str defaulted from missing input");
}

#[test]
fn de_tuple_incomplete_bytes() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com";
	let (a, b): (&UserId, &[u8]) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert!(b.is_empty(), "trailing &[u8] defaulted from missing input");
}

#[test]
fn de_tuple_incomplete_str_after_sep() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF";
	let (a, b): (&UserId, &str) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, "", "trailing &str defaulted from empty record after sep");
}

#[test]
fn serde_tuple_additive_evolution() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let count: u64 = 42;

	let old_bytes =
		serialize_to_vec(&(room_id, count, user_id)).expect("failed to serialize old key");

	let (r, c, u, tail): (&RoomId, u64, &UserId, &str) =
		from_slice(&old_bytes).expect("failed to deserialize old key as new type");

	assert_eq!(r, room_id);
	assert_eq!(c, count);
	assert_eq!(u, user_id);
	assert_eq!(tail, "", "tail must default to empty for old rows");

	let new_bytes =
		serialize_to_vec(&(room_id, count, user_id, "")).expect("failed to serialize new key");

	assert_eq!(&new_bytes[..old_bytes.len()], &*old_bytes);
	assert_eq!(new_bytes.len(), old_bytes.len() + 1);
	assert_eq!(*new_bytes.last().unwrap(), 0xFF);

	let (r, c, u, tail): (&RoomId, u64, &UserId, &str) =
		from_slice(&new_bytes).expect("failed to deserialize new key");

	assert_eq!(r, room_id);
	assert_eq!(c, count);
	assert_eq!(u, user_id);
	assert_eq!(tail, "");
}

#[test]
fn serde_tuple_additive_evolution_option() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let count: u64 = 42;

	let old_bytes = serialize_to_vec(&(room_id, count)).expect("failed to serialize old key");

	let (r, c, tail): (&RoomId, u64, Option<&UserId>) =
		from_slice(&old_bytes).expect("failed to deserialize");

	assert_eq!(r, room_id);
	assert_eq!(c, count);
	assert_eq!(tail, None);
}

#[test]
fn serde_tuple_additive_evolution_u64_option() {
	let count: u64 = 42;
	let ts: u64 = 1_700_000_000_000;

	// Old rows wrote a bare u64 count; reading as the evolved
	// (count, Option<ts>) tuple lands the tail at None.
	let old_bytes = serialize_to_vec(&count).expect("failed to serialize old value");

	let (c, tail): (u64, Option<u64>) =
		from_slice(&old_bytes).expect("failed to deserialize old value as new type");

	assert_eq!(c, count);
	assert_eq!(tail, None, "ts tail must default to None for old rows");

	// New rows write (count, ts); the fixed-width tail round-trips as Some
	// even though its leading big-endian byte is 0x00 (never the 0xFF separator).
	let new_bytes = serialize_to_vec(&(count, ts)).expect("failed to serialize new value");

	assert_eq!(&new_bytes[..old_bytes.len()], &*old_bytes);
	assert_eq!(new_bytes[old_bytes.len()], 0xFF, "separator precedes the ts tail");
	assert_eq!(new_bytes.len(), old_bytes.len() + 1 + size_of::<u64>());

	let (c, tail): (u64, Option<u64>) =
		from_slice(&new_bytes).expect("failed to deserialize new value");

	assert_eq!(c, count);
	assert_eq!(tail, Some(ts));
}

#[test]
fn login_token_purpose_tail_bytes() -> Result {
	let user: &UserId = "@u:x".try_into()?;
	let before_provider = b"\x00\x00\x00\x00\x00\x00\x00\x01\xff@u:x";
	let with_provider = b"\x00\x00\x00\x00\x00\x00\x00\x01\xff@u:x\xffidp";
	let without_provider = b"\x00\x00\x00\x00\x00\x00\x00\x01\xff@u:x\xff";
	let purpose_without_provider = b"\x00\x00\x00\x00\x00\x00\x00\x01\xff@u:x\xff\xfflogin";
	let purpose_with_provider = b"\x00\x00\x00\x00\x00\x00\x00\x01\xff@u:x\xffidp\xfflogin";

	assert_eq!(
		serialize_to_vec(&(1_u64, user, None::<&str>, "login"))?.as_slice(),
		purpose_without_provider
	);

	assert_eq!(
		serialize_to_vec(&(1_u64, user, Some("idp"), "login"))?.as_slice(),
		purpose_with_provider
	);

	for (bytes, provider, purpose) in [
		(before_provider.as_slice(), None, None),
		(with_provider.as_slice(), Some("idp"), None),
		(without_provider.as_slice(), None, None),
		(purpose_without_provider.as_slice(), None, Some("login")),
		(purpose_with_provider.as_slice(), Some("idp"), Some("login")),
	] {
		let decoded: (u64, &UserId, Option<&str>, Option<&str>) = from_slice(bytes)?;

		assert_eq!(decoded, (1, user, provider, purpose), "login token row did not decode");
	}

	Ok(())
}

#[test]
fn invite_count_event_tail_bytes() -> Result {
	let id: &EventId = "$i".try_into()?;
	let present = b"\x00\x00\x00\x00\x00\x00\x00\xff\xff$i";
	let absent = b"\x00\x00\x00\x00\x00\x00\x00\xff\xff";
	let legacy = b"\x00\x00\x00\x00\x00\x00\x00\xff";

	assert_eq!(serialize_to_vec(&(255_u64, Some(id)))?.as_slice(), present);
	assert_eq!(serialize_to_vec(&(255_u64, None::<&EventId>))?.as_slice(), absent);

	for (bytes, expected) in [
		(present.as_slice(), Some(id)),
		(absent.as_slice(), None),
		(legacy.as_slice(), None),
	] {
		let decoded: (u64, Option<&EventId>) = from_slice(bytes)?;

		assert_eq!(decoded, (255, expected), "invite count tail did not decode");
	}

	Ok(())
}

#[test]
fn ser_de_eventid_backoff_record() {
	let event_id: &EventId = "$evt:example.com".try_into().unwrap();
	let ctx: u8 = 2;
	let bucket: u32 = 0x2A2B_2C2D;

	// The production read path deserializes the value; it must round-trip.
	let val = serialize_to_vec(&(1_u64, 1_717_171_717_u64)).expect("failed to serialize value");
	let (class, secs): (u64, u64) = from_slice(&val).expect("failed to deserialize value");
	assert_eq!(class, 1, "class byte does not round-trip");
	assert_eq!(secs, 1_717_171_717, "timestamp does not round-trip");

	// The bucket key carries the (ctx, event_id) prefix the scan and delete use.
	let key = serialize_to_vec(&(ctx, event_id, bucket)).expect("failed to serialize key");
	let prefix =
		serialize_to_vec(&(ctx, event_id, Interfix)).expect("failed to serialize prefix");
	assert!(key.starts_with(&prefix), "bucket key does not carry its prefix");

	// The trailing separator bounds the scan: a longer id sharing a byte-prefix
	// must not match.
	let longer: &EventId = "$evt:example.computer".try_into().unwrap();
	let longer_key =
		serialize_to_vec(&(ctx, longer, bucket)).expect("failed to serialize longer");
	assert!(!longer_key.starts_with(&prefix), "prefix bleeds into a longer id");
}

#[test]
#[should_panic(expected = "failed to deserialize")]
fn de_tuple_incomplete_non_tolerant_tail() {
	let raw: &[u8] = b"@user:example.com";
	let _: (&UserId, u64) = from_slice(raw).expect("failed to deserialize");
}

#[test]
#[should_panic(expected = "failed to deserialize")]
fn de_tuple_incomplete_with_sep() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF";
	let (a, _): (&UserId, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
}

#[test]
#[cfg_attr(
	debug_assertions,
	should_panic(expected = "deserialization failed to consume trailing bytes")
)]
fn de_tuple_unfinished() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF!room:example.com\xFF@user:example.com";
	let (a, b): (&UserId, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(b, room_id, "deserialized room_id does not match");
}

#[test]
fn de_tuple_ignore() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let raw: &[u8] = b"@user:example.com\xFF@user2:example.net\xFF!room:example.com";
	let (a, _, c): (&UserId, Ignore, &RoomId) = from_slice(raw).expect("failed to deserialize");

	assert_eq!(a, user_id, "deserialized user_id does not match");
	assert_eq!(c, room_id, "deserialized room_id does not match");
}

#[test]
fn de_json_array() {
	let a = &["foo", "bar", "baz"];
	let s = serde_json::to_vec(a).expect("failed to serialize to JSON array");

	let b: Raw<Vec<Raw<String>>> = from_slice(&s).expect("failed to deserialize");

	let d: Vec<String> =
		serde_json::from_str(b.json().get()).expect("failed to deserialize JSON");

	for (i, a) in a.iter().enumerate() {
		assert_eq!(*a, d[i]);
	}
}

#[test]
fn de_json_raw_array() {
	let a = &["foo", "bar", "baz"];
	let s = serde_json::to_vec(a).expect("failed to serialize to JSON array");

	let b: Raw<Vec<Raw<String>>> = from_slice(&s).expect("failed to deserialize");

	let c: Vec<Raw<String>> =
		serde_json::from_str(b.json().get()).expect("failed to deserialize JSON");

	for (i, a) in a.iter().enumerate() {
		let c = serde_json::to_value(c[i].json()).expect("failed to deserialize JSON to string");
		assert_eq!(*a, c);
	}
}

#[test]
fn ser_array_integer() {
	let a: u64 = 123_456;
	let b: u64 = 987_654;

	let arr: &[u64] = &[a, b];
	let vec: Vec<u64> = vec![a, b];
	let arv: ArrayVec<u64, 2> = [a, b].into();

	let mut v = Vec::new();
	v.extend_from_slice(&a.to_be_bytes());
	v.extend_from_slice(&b.to_be_bytes());

	let s = serialize_to_vec(arr).expect("failed to serialize");
	assert_eq!(&s, &v, "serialization does not match");

	let s = serialize_to_vec(arv.as_slice()).expect("failed to serialize arrayvec");
	assert_eq!(&s, &v, "arrayvec serialization does not match");

	let s = serialize_to_vec(&vec).expect("failed to serialize borrowed vec");
	assert_eq!(&s, &v, "borrowed vec serialization does not match");

	let s = serialize_to_vec(vec).expect("failed to serialize vec");
	assert_eq!(&s, &v, "vec serialization does not match");
}

#[test]
fn ser_array_string() {
	let a = "foo";
	let b = "bar";

	let arr_str: &[&str] = &[a, b];
	let arr_string: &[String] = &[a.to_owned(), b.to_owned()];
	let vec_str: Vec<&str> = vec![a, b];
	let vec_string: Vec<String> = vec![a.to_owned(), b.to_owned()];
	let arv_str: ArrayVec<&str, 2> = [a, b].into();
	let arv_string: ArrayVec<String, 2> = [a.to_owned(), b.to_owned()].into();

	let v = b"foo\xFFbar";

	let s = serialize_to_vec(arr_str).expect("failed to serialize arr_str");
	assert_eq!(&s, &v, "arr_str serialization does not match");

	let s = serialize_to_vec(arr_string).expect("failed to serialize arr_string");
	assert_eq!(&s, &v, "arr_string serialization does not match");

	let s = serialize_to_vec(vec_str).expect("failed to serialize vec_str");
	assert_eq!(&s, &v, "vec_str serialization does not match");

	let s = serialize_to_vec(vec_string).expect("failed to serialize vec_string");
	assert_eq!(&s, &v, "vec_string serialization does not match");

	let s = serialize_to_vec(arv_str).expect("failed to serialize arv_str");
	assert_eq!(&s, &v, "arv_str serialization does not match");

	let s = serialize_to_vec(arv_string).expect("failed to serialize arv_string");
	assert_eq!(&s, &v, "arv_string serialization does not match");
}

#[test]
fn ser_array_one_string() {
	let a = "foo";

	let arr_str: &[&str] = &[a];
	let arr_string: &[String] = &[a.to_owned()];
	let vec_str: Vec<&str> = vec![a];
	let vec_string: Vec<String> = vec![a.to_owned()];
	let arv_str: ArrayVec<&str, 1> = [a].into();
	let arv_string: ArrayVec<String, 1> = [a.to_owned()].into();

	let v = b"foo";

	let s = serialize_to_vec(arr_str).expect("failed to serialize arr_str");
	assert_eq!(&s, &v, "arr_str serialization does not match");

	let s = serialize_to_vec(arr_string).expect("failed to serialize arr_string");
	assert_eq!(&s, &v, "arr_string serialization does not match");

	let s = serialize_to_vec(vec_str).expect("failed to serialize vec_str");
	assert_eq!(&s, &v, "vec_str serialization does not match");

	let s = serialize_to_vec(vec_string).expect("failed to serialize vec_string");
	assert_eq!(&s, &v, "vec_string serialization does not match");

	let s = serialize_to_vec(arv_str).expect("failed to serialize arv_str");
	assert_eq!(&s, &v, "arv_str serialization does not match");

	let s = serialize_to_vec(arv_string).expect("failed to serialize arv_string");
	assert_eq!(&s, &v, "arv_string serialization does not match");
}

#[test]
#[ignore = "does not work yet. TODO! Fixme!"]
fn de_array_integer() {
	let a: u64 = 123_456;
	let b: u64 = 987_654;

	let mut v: Vec<u8> = Vec::new();
	v.extend_from_slice(&a.to_be_bytes());
	v.extend_from_slice(&b.to_be_bytes());

	let arv: ArrayVec<u64, 2> = from_slice::<ArrayVec<u64, 2>>(v.as_slice())
		.map(TryInto::try_into)
		.expect("failed to deserialize to arrayvec")
		.expect("failed to deserialize into");

	assert_eq!(arv[0], a, "deserialized arv [0] does not match");
	assert_eq!(arv[1], b, "deserialized arv [1] does not match");

	let arr: [u64; 2] = from_slice::<[u64; 2]>(v.as_slice())
		.map(TryInto::try_into)
		.expect("failed to deserialize to array")
		.expect("failed to deserialize into");

	assert_eq!(arr[0], a, "deserialized arr [0] does not match");
	assert_eq!(arr[1], b, "deserialized arr [1] does not match");

	let vec: Vec<u64> = from_slice(v.as_slice()).expect("failed to deserialize to vec");

	assert_eq!(vec[0], a, "deserialized vec [0] does not match");
	assert_eq!(vec[1], b, "deserialized vec [1] does not match");
}

#[test]
fn de_array_string() {
	let a = "foo";
	let b = "bar";
	let v = b"foo\xFFbar";

	let arv: ArrayVec<&str, 2> = from_slice::<ArrayVec<&str, 2>>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to arrayvec")
		.expect("failed to deserialize into");
	assert_eq!(arv[0], a, "deserialized arv [0] does not match");
	assert_eq!(arv[1], b, "deserialized arv [1] does not match");
	assert_eq!(arv.len(), 2);

	let arv: ArrayVec<String, 2> = from_slice::<ArrayVec<String, 2>>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to arrayvec")
		.expect("failed to deserialize into");
	assert_eq!(arv[0], a, "deserialized arv [0] does not match");
	assert_eq!(arv[1], b, "deserialized arv [1] does not match");
	assert_eq!(arv.len(), 2);

	let arr: [&str; 2] = from_slice::<[&str; 2]>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to array")
		.expect("failed to deserialize into");
	assert_eq!(arr[0], a, "deserialized arr [0] does not match");
	assert_eq!(arr[1], b, "deserialized arr [1] does not match");

	let arr: [String; 2] = from_slice::<[String; 2]>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to array")
		.expect("failed to deserialize into");
	assert_eq!(arr[0], a, "deserialized arr [0] does not match");
	assert_eq!(arr[1], b, "deserialized arr [1] does not match");

	let vec: Vec<&str> = from_slice(v).expect("failed to deserialize to vec");
	assert_eq!(vec[0], a, "deserialized vec [0] does not match");
	assert_eq!(vec[1], b, "deserialized vec [1] does not match");
	assert_eq!(vec.len(), 2);

	let vec: Vec<String> = from_slice(v).expect("failed to deserialize to vec");
	assert_eq!(vec[0], a, "deserialized vec [0] does not match");
	assert_eq!(vec[1], b, "deserialized vec [1] does not match");
	assert_eq!(vec.len(), 2);
}

#[test]
fn de_array_one_string() {
	let a = "foo";
	let v = b"foo";

	let arv: ArrayVec<&str, 1> = from_slice::<ArrayVec<&str, 1>>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to arrayvec")
		.expect("failed to deserialize into");
	assert_eq!(arv[0], a, "deserialized arv [0] does not match");
	assert_eq!(arv.len(), 1);

	let arv: ArrayVec<String, 1> = from_slice::<ArrayVec<String, 1>>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to arrayvec")
		.expect("failed to deserialize into");
	assert_eq!(arv[0], a, "deserialized arv [0] does not match");
	assert_eq!(arv.len(), 1);

	let arr: [&str; 1] = from_slice::<[&str; 1]>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to array")
		.expect("failed to deserialize into");
	assert_eq!(arr[0], a, "deserialized arr [0] does not match");

	let arr: [String; 1] = from_slice::<[String; 1]>(v)
		.map(TryInto::try_into)
		.expect("failed to deserialize to array")
		.expect("failed to deserialize into");
	assert_eq!(arr[0], a, "deserialized arr [0] does not match");

	let vec: Vec<&str> = from_slice(v).expect("failed to deserialize to vec");
	assert_eq!(vec[0], a, "deserialized vec [0] does not match");
	assert_eq!(vec.len(), 1);

	let vec: Vec<String> = from_slice(v).expect("failed to deserialize to vec");
	assert_eq!(vec[0], a, "deserialized vec [0] does not match");
	assert_eq!(vec.len(), 1);
}

#[test]
#[ignore = "does not work yet. TODO! Fixme!"]
fn de_complex() {
	type Key<'a> = (&'a UserId, ArrayVec<u64, 2>, &'a RoomId);

	let user_id: &UserId = "@user:example.com".try_into().unwrap();
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let a: u64 = 123_456;
	let b: u64 = 987_654;

	let mut v = Vec::new();
	v.extend_from_slice(user_id.as_bytes());
	v.extend_from_slice(b"\xFF");
	v.extend_from_slice(&a.to_be_bytes());
	v.extend_from_slice(&b.to_be_bytes());
	v.extend_from_slice(b"\xFF");
	v.extend_from_slice(room_id.as_bytes());

	let arr: &[u64] = &[a, b];
	let key = (user_id, arr, room_id);
	let s = serialize_to_vec(&key).expect("failed to serialize");

	assert_eq!(&s, &v, "serialization does not match");

	let key = (user_id, [a, b].into(), room_id);
	let arr: Key<'_> = from_slice(&v).expect("failed to deserialize");

	assert_eq!(arr, key, "deserialization does not match");

	let arr: Key<'_> = from_slice(&s).expect("failed to deserialize");

	assert_eq!(arr, key, "deserialization of serialization does not match");
}

#[test]
fn serde_tuple_option_value_some() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (&RoomId, Option<&UserId>) = (room_id, Some(user_id));
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (&RoomId, Option<&UserId>) = from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(bb.1, cc.1);
	assert_eq!(cc.0, bb.0);
}

#[test]
fn serde_tuple_option_value_none() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);

	let bb: (&RoomId, Option<&UserId>) = (room_id, None);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (&RoomId, Option<&UserId>) = from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(None, cc.1);
	assert_eq!(cc.0, bb.0);
}

#[test]
fn serde_tuple_option_none_value() {
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (Option<&RoomId>, &UserId) = (None, user_id);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, &UserId) = from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(None, cc.0);
	assert_eq!(cc.1, bb.1);
}

#[test]
fn serde_tuple_option_some_value() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (Option<&RoomId>, &UserId) = (Some(room_id), user_id);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, &UserId) = from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(bb.0, cc.0);
	assert_eq!(cc.1, bb.1);
}

#[test]
fn serde_tuple_option_value_incomplete() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (&RoomId, &UserId) = (room_id, user_id);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (&RoomId, &UserId, Option<u64>) =
		from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(bb.0, cc.0);
	assert_eq!(bb.1, cc.1);
	assert_eq!(cc.2, None);
}

#[test]
fn serde_tuple_option_some_some() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (Option<&RoomId>, Option<&UserId>) = (Some(room_id), Some(user_id));
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, Option<&UserId>) =
		from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(cc.0, bb.0);
	assert_eq!(bb.1, cc.1);
}

#[test]
fn serde_tuple_option_none_none() {
	let aa = vec![0xFF];

	let bb: (Option<&RoomId>, Option<&UserId>) = (None, None);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, Option<&UserId>) =
		from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(cc.0, bb.0);
	assert_eq!(None, cc.1);
}

#[test]
fn serde_tuple_option_some_none_some() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut aa = Vec::<u8>::new();
	aa.extend_from_slice(room_id.as_bytes());
	aa.push(0xFF);
	aa.push(0xFF);
	aa.extend_from_slice(user_id.as_bytes());

	let bb: (Option<&RoomId>, Option<&EventId>, Option<&UserId>) =
		(Some(room_id), None, Some(user_id));

	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, Option<&EventId>, Option<&UserId>) =
		from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(bb.0, cc.0);
	assert_eq!(None, cc.1);
	assert_eq!(bb.1, cc.1);
	assert_eq!(bb.2, cc.2);
}

#[test]
fn serde_tuple_option_none_none_none() {
	let aa = vec![0xFF, 0xFF];

	let bb: (Option<&RoomId>, Option<&EventId>, Option<&UserId>) = (None, None, None);
	let bbs = serialize_to_vec(&bb).expect("failed to serialize tuple");
	assert_eq!(aa, bbs);

	let cc: (Option<&RoomId>, Option<&EventId>, Option<&UserId>) =
		from_slice(&bbs).expect("failed to deserialize tuple");

	assert_eq!(None, cc.0);
	assert_eq!(bb, cc);
}

#[test]
fn serde_u32_i32() -> Result {
	for (value, expected) in [(0_u32, [0; 4]), (1, [0, 0, 0, 1]), (u32::MAX, [0xFF; 4])] {
		let bytes = serialize_to_vec(&value)?;
		let decoded: u32 = from_slice(&bytes)?;

		assert_eq!(bytes, expected);
		assert_eq!(decoded, value);
	}

	for (value, expected) in [
		(i32::MIN, [0x80, 0, 0, 0]),
		(-1, [0xFF; 4]),
		(0, [0; 4]),
		(i32::MAX, [0x7F, 0xFF, 0xFF, 0xFF]),
	] {
		let bytes = serialize_to_vec(&value)?;
		let decoded: i32 = from_slice(&bytes)?;

		assert_eq!(bytes, expected);
		assert_eq!(decoded, value);
	}

	Ok(())
}

#[test]
fn serde_tuple_u32() -> Result {
	let value = (u32::MAX, "text");
	let bytes = serialize_to_vec(&value)?;
	let decoded: (u32, &str) = from_slice(&bytes)?;

	assert_eq!(bytes, b"\xFF\xFF\xFF\xFF\xFFtext");
	assert_eq!(decoded, value);

	let value = ("text", u32::MAX);
	let bytes = serialize_to_vec(&value)?;
	let decoded: (&str, u32) = from_slice(&bytes)?;

	assert_eq!(bytes, b"text\xFF\xFF\xFF\xFF\xFF");
	assert_eq!(decoded, value);

	let value = (1_u64, u32::MAX);
	let bytes = serialize_to_vec(&value)?;
	let decoded: (u64, u32) = from_slice(&bytes)?;

	assert_eq!(bytes, b"\x00\x00\x00\x00\x00\x00\x00\x01\xFF\xFF\xFF\xFF\xFF");
	assert_eq!(decoded, value);
	Ok(())
}

#[test]
fn de_u32_i32_underflow() {
	let unsigned = from_slice::<u32>(&[0; 3])
		.unwrap_err()
		.to_string();

	let signed = from_slice::<i32>(&[0; 3])
		.unwrap_err()
		.to_string();

	assert!(unsigned.contains("u32 buffer underflow"));
	assert!(signed.contains("i32 buffer underflow"));
}

#[test]
fn serde_tuple_integer_string() {
	let integer: u64 = 123_456;
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut a = integer.to_be_bytes().to_vec();
	a.push(0xFF);
	a.extend_from_slice(user_id.as_bytes());

	let b = (integer, user_id);
	let s = serialize_to_vec(&b).expect("failed to serialize (integer,string) tuple");

	assert_eq!(a, s);

	let c: (u64, &UserId) = from_slice(&s).expect("failed to deserialize (integer,string) tuple");

	assert_eq!(c, b, "deserialized (integer,string) tuple did not match");
}

#[test]
fn serde_tuple_string_integer_string() {
	let room_id: &RoomId = "!room:example.com".try_into().unwrap();
	let integer: u64 = 123_456;
	let user_id: &UserId = "@user:example.com".try_into().unwrap();

	let mut a = Vec::new();
	a.extend_from_slice(room_id.as_bytes());
	a.push(0xFF);
	a.extend_from_slice(&integer.to_be_bytes());
	a.push(0xFF);
	a.extend_from_slice(user_id.as_bytes());

	let b = (room_id, integer, user_id);
	let s = serialize_to_vec(&b).expect("failed to serialize (string,integer,string) tuple");

	assert_eq!(a, s);

	let c: (&RoomId, u64, &UserId) =
		from_slice(&s).expect("failed to deserialize (integer,string) tuple");

	assert_eq!(c, b, "deserialized (string,integer,string) tuple did not match");
}

#[test]
fn lazy_media_outlives_url_preview() {
	assert!(
		descriptor("mediaid_lazy").ttl >= descriptor("url_preview").ttl,
		"a served preview's mxc must still resolve while the preview is cached"
	);
}

#[test]
fn txn_record_golden() {
	let mut batch = WriteBatch::default();
	batch.put(b"key", b"value");
	batch.delete(b"deleted");
	batch.put(b"empty", b"");

	let data = batch.data();
	let mut records = data
		.get(12..)
		.expect("batch shorter than its header");

	assert_eq!(next_record(&mut records), Some(put_record(0, b"key", b"value")));
	assert_eq!(next_record(&mut records), Some(del_record(0, b"deleted")));
	assert_eq!(next_record(&mut records), Some(put_record(0, b"empty", b"")));
	assert!(records.is_empty(), "{records:?}");
}

#[test]
fn txn_record_golden_long_key() {
	let long = [0xAA_u8; 300];

	let mut batch = WriteBatch::default();
	batch.put(long.as_slice(), b"");

	let data = batch.data();
	let mut records = data
		.get(12..)
		.expect("batch shorter than its header");

	assert_eq!(next_record(&mut records), Some(put_record(0, &long, b"")));
	assert!(records.is_empty(), "{records:?}");
}

#[test]
fn txn_record_cf() {
	// kTypeColumnFamilyValue cf=200 "k"="v", then kTypeColumnFamilyDeletion cf=9
	// "del"
	let mut records: &[u8] =
		&[0x5, 0xC8, 0x1, 0x1, b'k', 0x1, b'v', 0x4, 0x9, 0x3, b'd', b'e', b'l'];

	assert_eq!(next_record(&mut records), Some(put_record(200, b"k", b"v")));
	assert_eq!(next_record(&mut records), Some(del_record(9, b"del")));
	assert!(records.is_empty(), "{records:?}");
}

#[test]
fn txn_record_unrecognized() {
	let mut records: &[u8] = &[0x2, 0x1, b'k', 0x1, b'v'];

	assert_eq!(next_record(&mut records), None);
}

#[test]
fn txn_record_truncated() {
	let mut records: &[u8] = &[0x1, 0x5, b'k'];

	assert_eq!(next_record(&mut records), None);
}

fn put_record<'a>(cf_id: u32, key: &'a [u8], val: &'a [u8]) -> Record<'a> {
	Record { cf_id, key, val: Some(val) }
}

fn del_record(cf_id: u32, key: &[u8]) -> Record<'_> { Record { cf_id, key, val: None } }

#[tokio::test]
async fn txn_insert_raw_preserves_bytes() -> Result {
	let database = open_database("txn").await?;

	let first = database.get("alias_roomid")?;
	let second = database.get("alias_userid")?;
	let first_key: &[u8] = b"\0raw\xFF:key";
	let first_value: &[u8] = b"\xFE\0value";
	let second_key: &[u8] = b"\xFFother\0key";
	let second_value: &[u8] = b"value\0\xFD";
	let put_raw_key = ("mixed", 1_u64);
	let put_raw_value: &[u8] = b"raw\0value\xFC";
	let raw_put_key: &[u8] = b"raw\0key\xFB";
	let raw_put_value = 2_u64;
	let encoded_put_raw_key = serialize_key(put_raw_key)?;
	let encoded_raw_put_value = serialize_val(raw_put_value)?;

	let mut txn = Txn::insert_each([
		(first.as_ref(), first_key, first_value),
		(second.as_ref(), second_key, second_value),
	]);

	txn.put_raw(first, put_raw_key, put_raw_value);
	txn.raw_put(second, raw_put_key, raw_put_value);

	let mut keys = txn.keys();
	let (map, key) = keys.next().expect("first queued key");

	assert!(Arc::ptr_eq(&map, first));
	assert_eq!(key, first_key);

	let (map, key) = keys.next().expect("second queued key");

	assert!(Arc::ptr_eq(&map, second));
	assert_eq!(key, second_key);

	let (map, key) = keys.next().expect("serialized queued key");

	assert!(Arc::ptr_eq(&map, first));
	assert_eq!(key, encoded_put_raw_key.as_ref());

	let (map, key) = keys.next().expect("raw queued key");

	assert!(Arc::ptr_eq(&map, second));
	assert_eq!(key, raw_put_key);
	assert!(keys.next().is_none());
	drop(keys);

	txn.execute();

	assert_eq!(first.get(&first_key).await?.as_ref(), first_value);
	assert_eq!(second.get(&second_key).await?.as_ref(), second_value);
	assert_eq!(first.get(&encoded_put_raw_key).await?.as_ref(), put_raw_value);
	assert_eq!(second.get(&raw_put_key).await?.as_ref(), encoded_raw_put_value.as_ref());

	let watch = first.watch_raw_prefix(first_key);
	let mut txn = database.txn();

	txn.extend([
		(first.as_ref(), first_key),
		(second.as_ref(), second_key),
		(first.as_ref(), encoded_put_raw_key.as_ref()),
		(second.as_ref(), raw_put_key),
	]);

	txn.execute();

	watch.await;

	assert!(
		first
			.get(&first_key)
			.await
			.unwrap_err()
			.is_not_found()
	);

	assert!(
		second
			.get(&second_key)
			.await
			.unwrap_err()
			.is_not_found()
	);

	assert!(
		first
			.get(&encoded_put_raw_key)
			.await
			.unwrap_err()
			.is_not_found()
	);

	assert!(
		second
			.get(&raw_put_key)
			.await
			.unwrap_err()
			.is_not_found()
	);

	drop(database);

	Ok(())
}

#[tokio::test]
async fn raw_stream_range_bounds() -> Result {
	let database = open_database("raw-stream-range").await?;
	let map = database.get("presenceid_presence")?;
	let rows = [
		(0_u64, "zero"),
		(1, "one"),
		(2, "two-a"),
		(2, "two-b"),
		(3, "three"),
		(u64::MAX, "last"),
	];

	for row in rows {
		let key = serialize_key(row)?;

		map.insert(&key, b"value");
	}

	for count in 4_u64..10 {
		let key = serialize_key((count, "deleted"))?;

		map.insert(&key, b"value");
	}

	database.engine.sort()?;

	for count in 4_u64..10 {
		let key = serialize_key((count, "deleted"))?;

		map.remove(&key);
	}

	for _ in 0..2 {
		let stream = {
			let upper = 3_u64.to_be_bytes();

			map.raw_stream_range(&1_u64.to_be_bytes(), Some(&upper))
		};

		let keys: Vec<_> = stream
			.map_ok(|(key, _)| key.to_owned())
			.try_collect()
			.await?;

		let expected: Vec<_> = rows[1..4]
			.iter()
			.copied()
			.map(|row| serialize_key(row).map(|key| key.as_ref().to_owned()))
			.collect::<Result<Vec<_>>>()?;

		assert_eq!(keys, expected);

		assert_eq!(
			map.raw_stream_range(&3_u64.to_be_bytes(), Some(&3_u64.to_be_bytes()))
				.take(1)
				.count()
				.await,
			0
		);

		assert_eq!(
			map.raw_stream_range(&4_u64.to_be_bytes(), Some(&10_u64.to_be_bytes()))
				.take(1)
				.count()
				.await,
			0
		);

		let last: Vec<_> = map
			.raw_stream_range(&u64::MAX.to_be_bytes(), None)
			.map_ok(|(key, _)| key.to_owned())
			.try_collect()
			.await?;

		assert_eq!(last, [serialize_key(rows[5])?.as_ref().to_owned()]);
		database.engine.sort()?;
	}

	Ok(())
}

async fn open_database(name: &str) -> Result<Arc<Database>> {
	let path = database_path(name);
	let server = new_server(&base_config(&path))?;

	Database::open(&server).await
}

async fn open_at(path: &Path, test: &[&str]) -> Result<Arc<Database>> {
	Database::open(&new_server(&config_at(path, test))?).await
}

fn database_path(name: &str) -> PathBuf {
	temp_dir()
		.join("tuwunel")
		.join(format!("database-{name}-{}", process_id()))
}

fn base_config(path: &Path) -> Figment { config_at(path, &["fresh", "cleanup"]) }

fn config_at(path: &Path, test: &[&str]) -> Figment {
	Figment::new()
		.merge(("server_name", "localhost"))
		.merge(("database_path", path))
		.merge(("test", test))
}

fn new_server(raw_config: &Figment) -> Result<Arc<Server>> {
	// Concurrent database tests can exhaust the process's descriptor limit.
	maximize_fd_limit()?;

	// Uncapped, the worker pools of concurrent database tests stall each other.
	let raw_config = raw_config
		.clone()
		.join(("database.pool.max_workers", 64));

	let config = Config::new(&raw_config)?;
	let runtime = Handle::current();
	let logging = Logging {
		subscriber: Arc::new(NoSubscriber::new()),
		reload: LogLevelReloadHandles::default(),
		capture: Arc::new(State::new()),
	};

	let metrics = Metrics::new(Some(&runtime));
	let server = Server::new(config, Sources::default(), Some(&runtime), logging, metrics);

	Ok(Arc::new(server))
}

#[tokio::test]
async fn a_restore_is_not_repeated_on_reopen() -> Result {
	let path = database_path("restore");
	let backups = path.with_extension("backups");
	let raw_config = base_config(&path)
		.merge(("database.backup.path", &backups))
		.merge(("database_restore_backup", 1));

	let server = new_server(&raw_config)?;

	// No such backup exists, so the open which claims the restore fails; the
	// reopen declines the claim and succeeds on the very same configuration.
	Database::open(&server)
		.await
		.map(drop)
		.expect_err("the claimed restore has no backup to find");

	Database::open(&server).await?;

	// The backup engine creates its directory on open; cleanup removes only
	// the database path.
	remove_dir_all(&backups).ok();

	Ok(())
}

#[tokio::test]
async fn sort_flushes_every_column_family() -> Result {
	let database = open_database("sort").await?;

	let first = database.get("alias_roomid")?;
	let second = database.get("alias_userid")?;
	let entries = |map: &Map| map.property_integer(c"rocksdb.num-entries-active-mem-table");

	first.insert(b"first", b"value");
	second.insert(b"second", b"value");

	assert_eq!(entries(first)?, 1);
	assert_eq!(entries(second)?, 1);

	database.engine.sort()?;

	assert_eq!(entries(first)?, 0);
	assert_eq!(entries(second)?, 0);
	assert_eq!(first.get(b"first").await?.as_ref(), b"value");
	assert_eq!(second.get(b"second").await?.as_ref(), b"value");

	drop(database);

	Ok(())
}

/// Small cache pools, private and shared alike, still keep an index block.
///
/// RocksDB drops a block at its last release while the block's shard is over
/// capacity, so with a shard smaller than the index block, every lookup that
/// reaches the table reads that block again.
#[tokio::test]
async fn small_pools_keep_index_blocks() -> Result {
	const READS: usize = 1_000;
	const BYTES_MAX: u64 = 8192 * 1_000; // 8 KiB a lookup, room for a data block

	// Either pool gets 1 MiB: the private one by its column's size hints, the
	// shared one as half of the configured capacity.
	let path = database_path("small-pools");
	let raw_config = base_config(&path)
		.merge(("cache.eventid_pdu_capacity", 16 * 1024))
		.merge(("rocksdb.cache_capacity_mb", 2.0));

	let server = new_server(&raw_config)?;
	let database = Database::open(&server).await?;

	// Column, rows, bytes in a value; both write an index of over 20 KiB.
	let columns = [("eventid_pduid", 20_000, 16), ("alias_roomid", 2_000, 4096)];

	for (name, rows, value_size) in columns {
		let map = database.get(name)?;
		let keys: Vec<_> = repeat_with(random_event_id).take(rows).collect();

		for key in &keys {
			map.insert(key, vec![0_u8; value_size]);
		}

		// One flush writes one file, whose index is one block.
		database.engine.sort()?;

		// The row cache answers a repeated key, so the measured keys are new ones.
		let (warm_up, rest) = keys.split_at(READS);
		let (measured, _) = rest.split_at(READS);

		set_perf_stats(PerfStatsLevel::EnableCount);
		block_bytes_read(map, warm_up)?;
		let bytes = block_bytes_read(map, measured)?;

		assert!(bytes > 0, "{name}: the lookups read no block at all");
		assert!(bytes < BYTES_MAX, "{name}: {READS} lookups read {bytes} bytes of blocks");
	}

	Ok(())
}

/// Counts the bytes of blocks read from storage while looking up the keys.
///
/// RocksDB counts per thread, so the lookups run on the caller's own.
fn block_bytes_read(map: &Map, keys: &[OwnedEventId]) -> Result<u64> {
	with_thread_local(|context| {
		for key in keys {
			map.get_blocking(key)?;
		}

		Ok(context.metric(PerfMetric::BlockReadByte))
	})
}
