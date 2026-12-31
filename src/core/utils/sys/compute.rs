//! CPU topology, affinity, and parallelism utilities.
//!
//! The helpers inspect logical-core availability and derive sibling sets for
//! simultaneous multithreading and hardware nodes. Platform-specific
//! implementations provide available parallelism and current-CPU data.

#[cfg(all(not(feature = "cpu_affinity"), not(target_os = "openbsd")))]
use std::thread::available_parallelism as std_parallelism;
use std::{cell::Cell, fmt::Debug, path::PathBuf, sync::LazyLock, thread};

#[cfg(all(feature = "cpu_affinity", not(target_os = "openbsd")))]
use core_affinity::get_core_ids;
#[cfg(feature = "cpu_affinity")]
use core_affinity::{CoreId, set_each_for_current, set_for_current};

use crate::{Result, is_equal_to};

type Id = usize;

type Mask = u128;
type Masks = [Mask; MASK_BITS];

const MASK_BITS: usize = CORES_MAX;

/// Maximum number of cores we support; for now limited to bits of our mask
/// integral.
pub const CORES_MAX: usize = 128;

/// Whether `cores_available` lists the operating system's CPU IDs.
///
/// Builds without the `cpu_affinity` feature, and OpenBSD, list nominal IDs
/// `0..n` instead, which hardware topology such as a storage queue's CPU list
/// cannot be matched against.
pub const CORE_IDS_FROM_OS: bool =
	cfg!(all(feature = "cpu_affinity", not(target_os = "openbsd")));

/// The mask of logical cores available to the process (at startup).
static CORES_AVAILABLE: LazyLock<Mask> = LazyLock::new(|| into_mask(query_cores_available()));

/// Stores the mask of logical-cores with thread/HT/SMT association. Each group
/// here makes up a physical-core.
static SMT_TOPOLOGY: LazyLock<Masks> = LazyLock::new(init_smt_topology);

/// Stores the mask of logical-core associations on a node/socket. Bits are set
/// for all logical cores within all physical cores of the node.
static NODE_TOPOLOGY: LazyLock<Masks> = LazyLock::new(init_node_topology);

thread_local! {
	/// Tracks the affinity for this thread. This is updated when affinities
	/// are set via our set_affinity() interface.
	static CORE_AFFINITY: Cell<Mask> = const { Cell::new(0) };
}

/// Sets the core affinity for this thread.
///
/// IDs not listed in `CORES_AVAILABLE` are ignored, so a thread never leaves the
/// cores the process was given; input with none left is a no-op that leaves the
/// prior affinity unchanged. The mask is always recorded for `get_affinity`, but
/// the thread is pinned only in builds with the `cpu_affinity` feature.
#[tracing::instrument(
	level = "debug",
	skip_all,
	fields(
		id = ?thread::current().id(),
		name = %thread::current().name().unwrap_or("None"),
		set = ?ids.clone().collect::<Vec<_>>(),
		CURRENT = %format!("[b{:b}]", CORE_AFFINITY.get()),
		AVAILABLE = %format!("[b{:b}]", *CORES_AVAILABLE),
	),
)]
pub fn set_affinity<I>(ids: I)
where
	I: Iterator<Item = Id> + Clone + Debug,
{
	let mask = into_mask(ids) & *CORES_AVAILABLE;

	if mask != 0 {
		pin(mask);
		CORE_AFFINITY.set(mask);
	}
}

#[cfg(feature = "cpu_affinity")]
fn pin(mask: Mask) {
	// set_each_for_current is a no-op off Linux and Android; set_for_current is not.
	if mask.count_ones() > 1 {
		set_each_for_current(from_mask(mask).map(|id| CoreId { id }));
	} else if let Some(id) = from_mask(mask).next() {
		set_for_current(CoreId { id });
	}
}

#[cfg(not(feature = "cpu_affinity"))]
fn pin(_mask: Mask) {}

/// Get the core affinity for this thread.
pub fn get_affinity() -> impl Iterator<Item = Id> {
	CORE_AFFINITY
		.get()
		.ne(&0)
		.then_some(from_mask(CORE_AFFINITY.get()))
		.or_else(|| Some(from_mask(*CORES_AVAILABLE)))
		.into_iter()
		.flatten()
}

/// List the cores sharing SMT-tier resources
pub fn smt_siblings() -> impl Iterator<Item = Id> {
	from_mask(get_affinity().fold(0_u128, |mask, id| {
		mask | SMT_TOPOLOGY
			.get(id)
			.expect("ID must not exceed max cpus")
	}))
}

/// List the cores sharing Node-tier resources relative to this threads current
/// affinity.
pub fn node_siblings() -> impl Iterator<Item = Id> {
	from_mask(get_affinity().fold(0_u128, |mask, id| {
		mask | NODE_TOPOLOGY
			.get(id)
			.expect("Id must not exceed max cpus")
	}))
}

/// Get the cores sharing SMT resources relative to id.
#[inline]
pub fn smt_affinity(id: Id) -> impl Iterator<Item = Id> {
	from_mask(
		*SMT_TOPOLOGY
			.get(id)
			.expect("ID must not exceed max cpus"),
	)
}

/// Get the cores sharing Node resources relative to id.
#[inline]
pub fn node_affinity(id: Id) -> impl Iterator<Item = Id> {
	from_mask(
		*NODE_TOPOLOGY
			.get(id)
			.expect("ID must not exceed max cpus"),
	)
}

/// Scales a count by the number of threads which could execute in parallel.
///
/// The product saturates at `u32::MAX`.
#[inline]
#[must_use]
pub fn parallelism_scaled_u32(val: u32) -> u32 {
	u32::try_from(available_parallelism())
		.unwrap_or(u32::MAX)
		.saturating_mul(val)
}

/// Get the number of threads which could execute in parallel based on hardware
/// constraints of this system.
#[cfg(not(target_os = "openbsd"))]
#[inline]
#[must_use]
pub fn available_parallelism() -> usize { cores_available().count() }

/// Reports the number of CPUs OpenBSD currently has online.
///
/// The count is read from the system directly rather than from the core mask
/// recorded at startup, and is not narrowed by process affinity, which OpenBSD
/// does not expose.
#[cfg(target_os = "openbsd")]
#[inline]
#[must_use]
pub fn available_parallelism() -> usize { num_cpus::get() }

/// Gets the ID of the nth core available. This bijects our sequence of cores to
/// actual ID's which may have gaps for cores which are not available.
#[inline]
#[must_use]
pub fn nth_core_available(i: usize) -> Option<Id> { cores_available().nth(i) }

/// Determine if core (by id) is available to the process.
#[inline]
#[must_use]
pub fn is_core_available(id: Id) -> bool { cores_available().any(is_equal_to!(id)) }

/// Get the list of cores available. The values were recorded at program start.
#[inline]
pub fn cores_available() -> impl Iterator<Item = Id> { from_mask(*CORES_AVAILABLE) }

/// Returns the logical CPU currently executing the calling thread.
///
/// The value is a point-in-time scheduler observation and may become stale on
/// the next instruction boundary. Linux obtains it through `sched_getcpu()`.
#[cfg(target_os = "linux")]
#[inline]
pub fn getcpu() -> Result<usize> {
	use crate::{Error, utils::math};

	// SAFETY: This is part of an interface with many low-level calls taking many
	// raw params, but it's unclear why this specific call is unsafe. Nevertheless
	// the value obtained here is semantically unsafe because it can change on the
	// instruction boundary trailing its own acquisition and also any other time.
	let ret: i32 = unsafe { libc::sched_getcpu() };

	#[cfg(target_os = "linux")]
	// SAFETY: On modern linux systems with a vdso if we can optimize away the branch checking
	// for error (see getcpu(2)) then this system call becomes a memory access.
	unsafe {
		std::hint::assert_unchecked(ret >= 0);
	};

	if ret == -1 {
		return Err(Error::from_errno());
	}

	math::try_into(ret)
}

/// Reports that current-CPU queries are unsupported on this platform.
///
/// No scheduler observation is attempted. The result contains an I/O error with
/// the unsupported error kind.
#[cfg(not(target_os = "linux"))]
#[inline]
pub fn getcpu() -> Result<usize> { Err(crate::Error::Io(std::io::ErrorKind::Unsupported.into())) }

#[cfg(all(feature = "cpu_affinity", not(target_os = "openbsd")))]
fn query_cores_available() -> impl Iterator<Item = Id> {
	get_core_ids()
		.unwrap_or_default()
		.into_iter()
		.map(|core_id| core_id.id)
}

// Nominal IDs: without the feature nothing is pinned to them.
#[cfg(all(not(feature = "cpu_affinity"), not(target_os = "openbsd")))]
fn query_cores_available() -> impl Iterator<Item = Id> {
	0..std_parallelism().map_or(1, usize::from)
}

#[cfg(target_os = "openbsd")]
fn query_cores_available() -> impl Iterator<Item = Id> { 0..num_cpus::get() }

fn init_smt_topology() -> [Mask; MASK_BITS] { [Mask::default(); MASK_BITS] }

fn init_node_topology() -> [Mask; MASK_BITS] { [Mask::default(); MASK_BITS] }

fn into_mask<I>(ids: I) -> Mask
where
	I: Iterator<Item = Id>,
{
	ids.inspect(|&id| {
		debug_assert!(id < MASK_BITS, "Core ID must be < Mask::BITS at least for now");
	})
	.fold(Mask::default(), |mask, id| mask | (1 << id))
}

fn from_mask(v: Mask) -> impl Iterator<Item = Id> {
	(0..MASK_BITS).filter(move |&i| (v & (1 << i)) != 0)
}

fn _sys_path(id: usize, suffix: &str) -> PathBuf {
	format!("/sys/devices/system/cpu/cpu{id}/{suffix}").into()
}
