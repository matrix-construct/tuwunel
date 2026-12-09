//! Database column descriptors
//!
//! Templates classifying column families along three axes:
//!
//! - Write pattern: `RANDOM` (writes scatter across the keyspace) vs
//!   `SEQUENTIAL` (writes append to the end). Drives compaction priority
//!   (`OldestSmallestSeqFirst` vs `OldestLargestSeqFirst`) and write-buffer
//!   sizing.
//! - Dataset size: plain (level compaction, MB-scale files) vs `_SMALL`
//!   (universal compaction, KB-scale files and blocks).
//! - Retention: plain (unbounded) vs `_CACHE` (FIFO eviction bounded by
//!   `limit_size` and `ttl`).
//!
//! Each CF in `maps::MAPS` picks one template and overrides individual
//! knobs as needed.

#![allow(unused)]

use rocksdb::{
	DBCompactionPri as CompactionPri, DBCompactionStyle as CompactionStyle,
	DBCompressionType as CompressionType,
};
use tuwunel_core::utils::string::EMPTY;

use super::cf_opts::SENTINEL_COMPRESSION_LEVEL;

/// Describes a column family and its RocksDB tuning.
///
/// Catalog entries inherit workload presets and override fields for their key,
/// value, cache, compaction, and compression characteristics. Lifecycle flags
/// identify families retained only for compatibility or removal.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Descriptor {
	pub(crate) name: &'static str,
	pub(crate) ignored: bool,
	pub(crate) dropped: bool,
	pub(crate) cache_disp: CacheDisp,
	pub(crate) key_size_hint: Option<usize>,
	pub(crate) val_size_hint: Option<usize>,
	pub(crate) block_size: usize,
	pub(crate) index_size: usize,
	pub(crate) write_size: usize,
	/// A forward seek or step passing more than this many invisible entries in
	/// the active memtable marks it for flush; zero disables the trigger.
	pub(crate) scan_flush_thresh: u32,
	pub(crate) cache_size: usize,
	pub(crate) level_size: u64,
	pub(crate) level_shape: [i32; 7],
	pub(crate) file_size: u64,
	pub(crate) file_shape: i32,
	pub(crate) level0_width: i32,
	pub(crate) merge_width: (i32, i32),
	pub(crate) prefix_size: usize,
	pub(crate) limit_size: u64,
	pub(crate) ttl: u64,
	pub(crate) compaction: CompactionStyle,
	pub(crate) compaction_pri: CompactionPri,
	pub(crate) compaction_size: u64,
	pub(crate) compression: CompressionType,
	pub(crate) compressed_index: bool,
	pub(crate) compression_shape: [i32; 7],
	pub(crate) compression_level: i32,
	pub(crate) bottommost_level: Option<i32>,
	pub(crate) access_pattern: AccessPattern,
	/// Stores each data-block key as its difference from the key before it.
	///
	/// It applies to keys only, never values. It shrinks the block cache share
	/// of neighbouring keys with long shared prefixes, but gives up zero-copy
	/// key references into the cache: `ReadOptions::pin_data` requires it off.
	pub(crate) delta_encoding: bool,

	/// Keeps the top level of a two-level index pinned in the block cache.
	///
	/// This saves a block cache lookup per seek; it has an effect only with a
	/// two-level index (`FromScan`, `ShortScan`) and a block cache.
	pub(crate) pin_top_index: bool,

	/// Most shards the column's own cache pool is divided into; a small pool
	/// gets fewer.
	pub(crate) cache_shards: u32,
	pub(crate) write_to_cache: bool,
	pub(crate) auto_readahead_thresh: u32,
	pub(crate) auto_readahead_init: usize,
	pub(crate) auto_readahead_max: usize,
}

/// Selects block-cache ownership for a column family.
///
/// A family can own a unique cache, join the global shared pool, or pair its
/// cache with one named family.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CacheDisp {
	Unique,
	Shared,
	SharedWith(&'static str),
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) enum AccessPattern {
	#[default]
	RandomScan, // binary + hash
	FastScan,   // binary + binary
	FromScan,   // twolev + binary
	ShortScan,  // twolev + hash
	PrefixScan, // hash + binary
	PointQuery, // hash + hash
}

/// Base descriptor supplying common defaults to all derived descriptors.
static BASE: Descriptor = Descriptor {
	name: EMPTY,
	ignored: false,
	dropped: false,
	cache_disp: CacheDisp::Shared,
	key_size_hint: None,
	val_size_hint: None,
	block_size: 1024 * 4,
	index_size: 1024 * 4,
	write_size: 1024 * 1024 * 2,
	scan_flush_thresh: 0,
	cache_size: 1024 * 1024 * 4,
	level_size: 1024 * 1024 * 8,
	level_shape: [1, 1, 1, 3, 7, 15, 31],
	file_size: 1024 * 1024,
	file_shape: 2,
	level0_width: 2,
	merge_width: (2, 16),
	prefix_size: 0,
	limit_size: 0,
	ttl: 60 * 60 * 24 * 21,
	compaction: CompactionStyle::Level,
	compaction_pri: CompactionPri::MinOverlappingRatio,
	compaction_size: 1024 * 1024 * 64,
	compression: CompressionType::Zstd,
	compressed_index: true,
	compression_shape: [0, 0, 0, 1, 1, 1, 1],
	compression_level: SENTINEL_COMPRESSION_LEVEL,
	bottommost_level: Some(SENTINEL_COMPRESSION_LEVEL),
	access_pattern: AccessPattern::RandomScan,
	delta_encoding: false,
	pin_top_index: false,
	cache_shards: 32,
	write_to_cache: false,
	auto_readahead_thresh: 0,
	auto_readahead_init: 1024 * 16,
	auto_readahead_max: 1024 * 1024 * 2,
};

/// Placeholder descriptor for existing columns which have no description.
/// Automatically generated on db open; should not appear in any schema.
pub(crate) static IGNORED: Descriptor = Descriptor { ignored: true, ..BASE };

/// Tombstone descriptor for columns which have been or will be deleted.
/// Descriptors of this kind are explicitly set to delete data. Care should be
/// taken when using this as it inhibits downgrading and other migrations.
pub(crate) static DROPPED: Descriptor = Descriptor { dropped: true, ..IGNORED };

/// Descriptor for large datasets where writes scatter across the keyspace.
pub(crate) static RANDOM: Descriptor = Descriptor {
	compaction_pri: CompactionPri::OldestSmallestSeqFirst,
	compaction_size: 1024 * 1024 * 256,
	write_size: 1024 * 1024 * 32,
	cache_shards: 64,
	compression_level: -3,
	bottommost_level: Some(2),
	compressed_index: true,
	..BASE
};

/// Descriptor for large datasets where writes append to the end of the
/// keyspace.
pub(crate) static SEQUENTIAL: Descriptor = Descriptor {
	compaction_pri: CompactionPri::OldestLargestSeqFirst,
	compaction_size: 1024 * 1024 * 512,
	write_size: 1024 * 1024 * 64,
	level_size: 1024 * 1024 * 32,
	file_size: 1024 * 1024 * 2,
	cache_size: 1024 * 1024 * 8,
	compression_level: -2,
	bottommost_level: Some(2),
	compression_shape: [0, 0, 1, 1, 1, 1, 1],
	compressed_index: false,
	access_pattern: AccessPattern::FromScan,
	..BASE
};

/// Descriptor for small datasets where writes scatter across the keyspace.
pub(crate) static RANDOM_SMALL: Descriptor = Descriptor {
	compaction: CompactionStyle::Universal,
	compaction_size: 1024 * 1024 * 128,
	write_size: 1024 * 1024 * 16,
	level_size: 1024 * 512,
	file_size: 1024 * 128,
	file_shape: 3,
	index_size: 512,
	block_size: 512,
	compression_level: -4,
	bottommost_level: Some(-1),
	compression_shape: [0, 0, 0, 0, 0, 1, 1],
	compressed_index: false,
	..RANDOM
};

/// Descriptor for small datasets where writes append to the end of the
/// keyspace.
pub(crate) static SEQUENTIAL_SMALL: Descriptor = Descriptor {
	compaction: CompactionStyle::Universal,
	compaction_size: 1024 * 1024 * 128,
	write_size: 1024 * 1024 * 16,
	level_size: 1024 * 1024,
	file_size: 1024 * 512,
	file_shape: 3,
	block_size: 512,
	compression_level: -4,
	bottommost_level: Some(-2),
	compression_shape: [0, 0, 0, 0, 1, 1, 1],
	compressed_index: false,
	access_pattern: AccessPattern::FastScan,
	..SEQUENTIAL
};

/// Descriptor for large persistent caches where writes scatter across the
/// keyspace. Oldest entries are evicted by FIFO compaction once `limit_size`
/// is reached.
pub(crate) static RANDOM_CACHE: Descriptor = Descriptor {
	compaction: CompactionStyle::Fifo,
	compaction_size: 1024 * 1024 * 32,
	limit_size: 1024 * 1024 * 1024 * 2,
	ttl: 60 * 60 * 24 * 180,
	..RANDOM
};

/// Descriptor for large persistent ring/queue caches where writes append to
/// the end of the keyspace. Lowest keys are evicted off the front once
/// `limit_size` is reached.
pub(crate) static SEQUENTIAL_CACHE: Descriptor = Descriptor {
	cache_disp: CacheDisp::Unique,
	compaction: CompactionStyle::Fifo,
	compaction_size: 1024 * 1024 * 64,
	limit_size: 1024 * 1024 * 1024 * 2,
	ttl: 60 * 60 * 24 * 180,
	..SEQUENTIAL
};

/// Descriptor for small persistent caches where writes scatter across the
/// keyspace. Oldest entries are evicted by FIFO compaction once `limit_size`
/// is reached.
pub(crate) static RANDOM_SMALL_CACHE: Descriptor = Descriptor {
	compression: CompressionType::None,
	compaction: CompactionStyle::Fifo,
	compaction_size: 1024 * 1024 * 16,
	limit_size: 1024 * 1024 * 64,
	ttl: 60 * 60 * 24 * 180,
	file_shape: 2,
	..RANDOM_SMALL
};

/// Descriptor for small persistent ring/queue caches where writes append to
/// the end of the keyspace. Lowest keys are evicted off the front once
/// `limit_size` is reached.
pub(crate) static SEQUENTIAL_SMALL_CACHE: Descriptor = Descriptor {
	cache_disp: CacheDisp::Unique,
	compression: CompressionType::None,
	compaction: CompactionStyle::Fifo,
	compaction_size: 1024 * 1024 * 16,
	limit_size: 1024 * 1024 * 64,
	ttl: 60 * 60 * 24 * 180,
	file_shape: 2,
	..SEQUENTIAL_SMALL
};
