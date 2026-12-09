use rocksdb::{
	BlockBasedIndexType, BlockBasedOptions, BlockBasedPinningTier, Cache,
	DBCompressionType as CompressionType, DataBlockIndexType, FifoCompactOptions,
	LruCacheOptions, Options, SliceTransform, UniversalCompactOptions,
	UniversalCompactionStopStyle,
};
use tuwunel_core::{
	Config, Result, err,
	utils::{BoolExt, math::Expected},
};

use super::{
	context::{ColCache, ColCaches, SHARED_POOL},
	descriptor::{AccessPattern, CacheDisp, Descriptor},
};
use crate::{Context, util::map_err};

pub(super) const SENTINEL_COMPRESSION_LEVEL: i32 = 32767;

/// Fewest bytes a block-cache shard is given.
///
/// RocksDB drops a block at its last release while the block's shard is over
/// capacity. A binary-search index is one block per table file, measured up to
/// 2.3 MiB, and a shard smaller than that would read it again each time a
/// lookup needs it.
const SHARD_SIZE_MIN: usize = 1024 * 1024 * 4;

/// Adjust options for the specific column by name. Provide the result of
/// db_options() as the argument to this function and use the return value in
/// the arguments to open the specific column.
pub(crate) fn cf_options(ctx: &Context, opts: Options, desc: &Descriptor) -> Result<Options> {
	let cache = get_cache(ctx, desc);
	let config = &ctx.server.config;
	descriptor_cf_options(opts, *desc, config, cache.as_ref())
}

fn descriptor_cf_options(
	mut opts: Options,
	mut desc: Descriptor,
	config: &Config,
	cache: Option<&Cache>,
) -> Result<Options> {
	set_compression(&mut desc, config);
	set_preview_retention(&mut desc, config.media.url_preview.cache_ttl);
	set_table_options(&mut opts, &desc, cache)?;

	opts.set_min_write_buffer_number(1);
	opts.set_max_write_buffer_number(2);
	opts.set_write_buffer_size(desc.write_size);
	opts.set_memtable_op_scan_flush_trigger(desc.scan_flush_thresh);

	opts.set_target_file_size_base(desc.file_size);
	opts.set_target_file_size_multiplier(desc.file_shape);

	opts.set_max_compaction_bytes(desc.compaction_size);
	opts.set_level_zero_file_num_compaction_trigger(desc.level0_width);
	opts.set_level_compaction_dynamic_level_bytes(false);
	opts.set_ttl(desc.ttl);

	opts.set_max_bytes_for_level_base(desc.level_size);
	opts.set_max_bytes_for_level_multiplier(1.0);
	opts.set_max_bytes_for_level_multiplier_additional(&desc.level_shape);

	opts.set_disable_auto_compactions(desc.ignored);
	opts.set_compaction_style(desc.compaction);
	opts.set_compaction_pri(desc.compaction_pri);
	opts.set_universal_compaction_options(&uc_options(&desc));
	opts.set_fifo_compaction_options(&fifo_options(&desc));

	let compression_shape: Vec<_> = desc
		.compression_shape
		.into_iter()
		.map(|val| (val > 0).then_some(desc.compression))
		.map(|val| val.unwrap_or(CompressionType::None))
		.collect();

	opts.set_compression_type(desc.compression);
	opts.set_compression_per_level(compression_shape.as_slice());
	opts.set_compression_options(-14, desc.compression_level, 0, 0); // -14 w_bits used by zlib.
	if let Some(&bottommost_level) = desc.bottommost_level.as_ref() {
		opts.set_bottommost_compression_type(desc.compression);
		opts.set_bottommost_zstd_max_train_bytes(0, true);
		opts.set_bottommost_compression_options(
			-14, // -14 w_bits is only read by zlib.
			bottommost_level,
			0,
			0,
			true,
		);
	}

	if desc.prefix_size > 0 {
		opts.set_prefix_extractor(SliceTransform::create_fixed_prefix(desc.prefix_size));
	}

	opts.set_options_from_string("{{arena_block_size=2097152;}}")
		.map_err(map_err)?;

	#[cfg(debug_assertions)]
	opts.set_options_from_string(
		"{{paranoid_checks=true;paranoid_file_checks=true;force_consistency_checks=true;\
		 verify_sst_unique_id_in_manifest=true;}}",
	)
	.map_err(map_err)?;

	Ok(opts)
}

fn set_table_options(opts: &mut Options, desc: &Descriptor, cache: Option<&Cache>) -> Result {
	let mut table = table_options(desc, cache.is_some());

	if let Some(cache) = cache {
		table.set_block_cache(cache);
	} else {
		table.disable_cache();
	}

	let prepopulate = if desc.write_to_cache { "kFlushOnly" } else { "kDisable" };

	let string = format!(
		"{{block_based_table_factory={{num_file_reads_for_auto_readahead={0};\
		 max_auto_readahead_size={1};initial_auto_readahead_size={2};\
		 enable_index_compression={3};prepopulate_block_cache={4}}}}}",
		desc.auto_readahead_thresh,
		desc.auto_readahead_max,
		desc.auto_readahead_init,
		desc.compressed_index,
		prepopulate,
	);

	// The options string amends the installed table factory, so install it first.
	opts.set_block_based_table_factory(&table);

	opts.set_options_from_string(&string)
		.map_err(map_err)?;

	Ok(())
}

fn set_compression(desc: &mut Descriptor, config: &Config) {
	// A column opting out of compression is never overridden by the config.
	if desc.compression == CompressionType::None {
		return;
	}

	desc.compression = match config.rocksdb.compression_algo.as_ref() {
		| "snappy" => CompressionType::Snappy,
		| "zlib" => CompressionType::Zlib,
		| "bz2" => CompressionType::Bz2,
		| "lz4" => CompressionType::Lz4,
		| "lz4hc" => CompressionType::Lz4hc,
		| "none" => CompressionType::None,
		| _ => CompressionType::Zstd,
	};

	let can_override_level = config.rocksdb.compression_level == SENTINEL_COMPRESSION_LEVEL
		&& desc.compression == CompressionType::Zstd;

	if !can_override_level {
		desc.compression_level = config.rocksdb.compression_level;
	}

	let can_override_bottom = config.rocksdb.bottommost_compression_level
		== SENTINEL_COMPRESSION_LEVEL
		&& desc.compression == CompressionType::Zstd;

	if !can_override_bottom {
		desc.bottommost_level = Some(config.rocksdb.bottommost_compression_level);
	}

	if !config.rocksdb.bottommost_compression {
		desc.bottommost_level = None;
	}
}

/// Raise the preview columns' FIFO ttl to the configured preview lifetime
/// when it exceeds their floor.
///
/// A preview evicted before it expires is fetched from the origin again, and
/// one whose lazy media mapping went with it serves an `mxc://` URI that no
/// longer resolves, so the configured lifetime raises both columns. Only the
/// time arm moves: `limit_size` still caps each column, and evicts oldest
/// first once reached.
pub(super) fn set_preview_retention(desc: &mut Descriptor, configured: u64) {
	if matches!(desc.name, "url_preview" | "mediaid_lazy") {
		desc.ttl = desc.ttl.max(configured);
	}
}

fn fifo_options(desc: &Descriptor) -> FifoCompactOptions {
	let mut opts = FifoCompactOptions::default();
	opts.set_max_table_files_size(desc.limit_size);
	opts.set_allow_compaction(true);

	opts
}

fn uc_options(desc: &Descriptor) -> UniversalCompactOptions {
	let mut opts = UniversalCompactOptions::default();
	opts.set_stop_style(UniversalCompactionStopStyle::Total);
	opts.set_min_merge_width(desc.merge_width.0);
	opts.set_max_merge_width(desc.merge_width.1);
	opts.set_max_size_amplification_percent(10000);
	opts.set_compression_size_percent(-1);
	opts.set_size_ratio(1);

	opts
}

fn table_options(desc: &Descriptor, has_cache: bool) -> BlockBasedOptions {
	let mut opts = BlockBasedOptions::default();

	opts.set_block_size(desc.block_size);
	opts.set_metadata_block_size(desc.index_size);

	opts.set_cache_index_and_filter_blocks(has_cache);
	opts.set_pin_top_level_index_and_filter(false);
	opts.set_pin_l0_filter_and_index_blocks_in_cache(false);
	opts.set_partition_pinning_tier(BlockBasedPinningTier::None);
	opts.set_unpartitioned_pinning_tier(BlockBasedPinningTier::None);
	opts.set_top_level_index_pinning_tier(
		desc.pin_top_index
			.copy_or(BlockBasedPinningTier::None, BlockBasedPinningTier::All),
	);

	opts.set_partition_filters(true);
	opts.set_use_delta_encoding(desc.delta_encoding);

	opts.set_index_type(match desc.access_pattern {
		| AccessPattern::ShortScan | AccessPattern::FromScan =>
			BlockBasedIndexType::TwoLevelIndexSearch,
		| AccessPattern::RandomScan | AccessPattern::FastScan =>
			BlockBasedIndexType::BinarySearch,
		| AccessPattern::PointQuery | AccessPattern::PrefixScan =>
			BlockBasedIndexType::HashSearch,
	});

	opts.set_data_block_index_type(match desc.access_pattern {
		| AccessPattern::PrefixScan | AccessPattern::FromScan | AccessPattern::FastScan =>
			DataBlockIndexType::BinarySearch,
		| AccessPattern::PointQuery | AccessPattern::ShortScan | AccessPattern::RandomScan =>
			DataBlockIndexType::BinaryAndHash,
	});

	opts
}

fn get_cache(ctx: &Context, desc: &Descriptor) -> Option<Cache> {
	if desc.dropped {
		return None;
	}

	// Capacity is configured in entries, converted to bytes against the
	// descriptor's size hints; the lookup by column name is legacy-compat.
	let config = &ctx.server.config;
	let cap = match desc.name {
		| "eventid_pduid" => Some(config.cache.eventid_pdu_capacity),
		| "eventid_shorteventid" => Some(config.cache.eventidshort_capacity),
		| "eventid_backoff" => Some(config.cache.eventid_backoff_capacity),
		| "shorteventid_eventid" => Some(config.cache.shorteventid_capacity),
		| "shortstatekey_statekey" => Some(config.cache.shortstatekey_capacity),
		| "statekey_shortstatekey" => Some(config.cache.statekeyshort_capacity),
		| "roomcellposition_shorteventid" => Some(config.cache.state_capacity),
		| "servernameevent_data" => Some(config.cache.servernameevent_data_capacity),
		| "servername_destination" | "servername_override" =>
			Some(config.cache.resolver_capacity),
		| "servername_status" => Some(config.cache.servername_status_capacity),
		| "mediaid_lazycontent" => Some(config.cache.mediaid_lazycontent_capacity),
		| "pduid_pdu" | "eventid_outlierpdu" => Some(config.cache.pdu_capacity),
		| "authchainkey_authchain" => Some(config.cache.auth_chain_capacity),
		| _ => None,
	}
	.map(TryInto::try_into)
	.transpose()
	.expect("u32 to usize");

	let ent_size: usize = desc
		.key_size_hint
		.unwrap_or_default()
		.expected_add(desc.val_size_hint.unwrap_or_default());

	let size = match cap {
		// Whole MiB, so reported capacities stay round and divide evenly across the shards.
		| Some(cap) => cache_size(config, cap, ent_size).next_multiple_of(1 << 20),
		| _ => desc.cache_size,
	};

	let shard_bits = shard_bits(size, desc.cache_shards);

	debug_assert!(shard_bits <= 10, "cache shards probably too large");
	let mut cache_opts = LruCacheOptions::default();
	cache_opts.set_num_shard_bits(shard_bits);
	cache_opts.set_capacity(size);

	let mut caches = ctx.col_cache.lock().expect("locked");
	register_pool(&mut caches, desc, || Cache::new_lru_cache_opts(&cache_opts))
}

/// Divides a cache pool into as many shards as its capacity supports.
///
/// Returns the base-two logarithm of the shard count, as RocksDB takes it.
/// `max_shards` is the ceiling; below it every shard holds at least
/// [`SHARD_SIZE_MIN`], and a pool smaller than that stays whole.
pub(super) fn shard_bits(capacity: usize, max_shards: u32) -> i32 {
	u32::try_from(capacity / SHARD_SIZE_MIN)
		.unwrap_or(max_shards)
		.clamp(1, max_shards)
		.ilog2()
		.try_into()
		.expect("u32 to i32 conversion")
}

/// Returns the cache for `desc`'s pool; `build_cache` is invoked only when a
/// new pool must be created.
pub(crate) fn register_pool(
	caches: &mut ColCaches,
	desc: &Descriptor,
	build_cache: impl FnOnce() -> Cache,
) -> Option<Cache> {
	match desc.cache_disp {
		| CacheDisp::Unique if desc.cache_size == 0 => None,
		| CacheDisp::Unique => {
			let cache = build_cache();
			caches.insert(desc.name, ColCache {
				cache: cache.clone(),
				participants: vec![desc.name],
			});

			Some(cache)
		},

		| CacheDisp::SharedWith(other) => Some(match caches.get_mut(other) {
			| Some(pool) => {
				pool.participants.push(desc.name);
				pool.cache.clone()
			},
			| None => {
				let new = build_cache();
				caches.insert(desc.name, ColCache {
					cache: new.clone(),
					participants: vec![desc.name],
				});

				new
			},
		}),

		| CacheDisp::Shared => {
			let pool = caches
				.get_mut(SHARED_POOL)
				.expect("shared cache must already exist");

			pool.participants.push(desc.name);
			Some(pool.cache.clone())
		},
	}
}

pub(crate) fn cache_size(config: &Config, base_size: u32, entity_size: usize) -> usize {
	cache_size_f64(config, f64::from(base_size), entity_size)
}

#[expect(
	clippy::as_conversions,
	clippy::cast_sign_loss,
	clippy::cast_possible_truncation
)]
pub(crate) fn cache_size_f64(config: &Config, base_size: f64, entity_size: usize) -> usize {
	let ents = base_size * config.cache.capacity_modifier;

	(ents as usize)
		.checked_mul(entity_size)
		.ok_or_else(|| err!(Config("cache.capacity_modifier", "Cache size is too large.")))
		.expect("invalid cache size")
}
