//! Startup check of the CPU features an x86-64 build was compiled to use.
//!
//! The compiler emits a target feature's instructions without testing for them,
//! so a CPU that lacks one stops the process with an illegal instruction. The
//! standard library's detection macro cannot report this: it answers `true` for
//! every compiled-in feature, so this module reads CPUID itself.
//!
//! The check runs in a constructor, ahead of `main`. Constructors in shared
//! libraries can run before it.

use std::{
	arch::x86_64::{__cpuid_count, _xgetbv, CpuidResult},
	io::{self, Write, stderr},
};

use ctor::ctor;
use libc::_exit;

pub(super) struct Feature {
	pub(super) name: &'static str,
	pub(super) compiled: bool,
	pub(super) word: fn(&Cpu) -> u32,
	pub(super) mask: u32,
	pub(super) state: u64, // the `XCR0` bits the operating system must have enabled
}

pub(super) struct Cpu {
	pub(super) leaf1_ecx: u32,
	pub(super) leaf7_ebx: u32,
	pub(super) extended1_ecx: u32,
	pub(super) xcr0: u64,
}

const OSXSAVE: u32 = 1 << 27;
const EXTENDED: u32 = 0x8000_0000;

// `XCR0` bits. AVX needs the SSE and AVX registers saved; AVX-512 adds three more sets.
const NONE: u64 = 0;
const X87: u64 = 0x01;
pub(super) const AVX: u64 = 0x06;
const AVX512: u64 = 0xE6;

macro_rules! feature {
	($name:tt, $word:ident, $bit:literal, $state:ident) => {
		Feature {
			name: $name,
			compiled: cfg!(target_feature = $name),
			word: |cpu| cpu.$word,
			mask: 1 << $bit,
			state: $state,
		}
	};
}

// The features of x86-64-v2 to v4, then two that builds for a named CPU commonly add.
pub(super) static FEATURES: [Feature; 22] = [
	feature!("sse3", leaf1_ecx, 0, NONE),
	feature!("ssse3", leaf1_ecx, 9, NONE),
	feature!("cmpxchg16b", leaf1_ecx, 13, NONE),
	feature!("sse4.1", leaf1_ecx, 19, NONE),
	feature!("sse4.2", leaf1_ecx, 20, NONE),
	feature!("popcnt", leaf1_ecx, 23, NONE),
	feature!("fma", leaf1_ecx, 12, AVX),
	feature!("movbe", leaf1_ecx, 22, NONE),
	feature!("xsave", leaf1_ecx, 26, X87),
	feature!("avx", leaf1_ecx, 28, AVX),
	feature!("f16c", leaf1_ecx, 29, AVX),
	feature!("lzcnt", extended1_ecx, 5, NONE),
	feature!("bmi1", leaf7_ebx, 3, NONE),
	feature!("avx2", leaf7_ebx, 5, AVX),
	feature!("bmi2", leaf7_ebx, 8, NONE),
	feature!("avx512f", leaf7_ebx, 16, AVX512),
	feature!("avx512dq", leaf7_ebx, 17, AVX512),
	feature!("avx512cd", leaf7_ebx, 28, AVX512),
	feature!("avx512bw", leaf7_ebx, 30, AVX512),
	feature!("avx512vl", leaf7_ebx, 31, AVX512),
	feature!("pclmulqdq", leaf1_ecx, 1, NONE),
	feature!("aes", leaf1_ecx, 25, NONE),
];

// Runs before the other constructors, which already use the instructions being checked.
#[ctor(unsafe, priority = early)]
fn check_cpu() {
	if !cpu_runs_build() {
		// SAFETY: `_exit` has no precondition. Teardown could use unsupported instructions.
		unsafe { _exit(1) }
	}
}

pub(super) fn cpu_runs_build() -> bool {
	let cpu = detect();
	let runs = missing(&FEATURES, &cpu).next().is_none();

	if !runs {
		refuse(missing(&FEATURES, &cpu), &mut stderr()).ok();
	}

	runs
}

pub(super) fn detect() -> Cpu {
	let leaf1_ecx = read(1).map_or(0, |leaf| leaf.ecx);
	let osxsave = leaf1_ecx & OSXSAVE != 0;

	// SAFETY: OSXSAVE says the operating system has enabled XGETBV.
	let xcr0 = osxsave
		.then(|| unsafe { _xgetbv(0) })
		.unwrap_or(0);

	Cpu {
		leaf1_ecx,
		leaf7_ebx: read(7).map_or(0, |leaf| leaf.ebx),
		extended1_ecx: read(EXTENDED | 1).map_or(0, |leaf| leaf.ecx),
		xcr0,
	}
}

// A CPU answers a leaf above its highest one with unrelated data.
fn read(leaf: u32) -> Option<CpuidResult> {
	// Unsafe on the pinned toolchain and safe on newer ones; the pointer type fits both.
	let count: unsafe fn(u32, u32) -> CpuidResult = __cpuid_count;

	// SAFETY: every x86-64 CPU has the CPUID instruction.
	let cpuid = |leaf| unsafe { count(leaf, 0) };
	let highest = cpuid(leaf & EXTENDED).eax;

	highest.ge(&leaf).then(|| cpuid(leaf))
}

pub(super) fn missing<'a, I>(features: I, cpu: &Cpu) -> impl Iterator<Item = &'static str>
where
	I: IntoIterator<Item = &'a Feature>,
{
	features
		.into_iter()
		.filter(|feature| feature.compiled && !feature.supported(cpu))
		.map(|feature| feature.name)
}

impl Feature {
	pub(super) fn supported(&self, cpu: &Cpu) -> bool {
		(self.word)(cpu) & self.mask != 0 && cpu.xcr0 & self.state == self.state
	}
}

// Written in pieces: an error value or formatting would compile to the missing instructions.
pub(super) fn refuse<Out: Write>(
	names: impl Iterator<Item = &'static str>,
	out: &mut Out,
) -> io::Result<()> {
	out.write_all(
		b"Error: This build uses processor instructions that this CPU does not support (",
	)?;

	names.enumerate().try_for_each(|(i, name)| {
		if i != 0 {
			out.write_all(b", ")?;
		}

		out.write_all(name.as_bytes())
	})?;

	out.write_all(
		b"), so it cannot run here. Use the x86_64-v1 build of the same version, which runs on \
		  any x86_64 CPU: the release file or container image tag with x86_64-v1 in its name. \
		  In a virtual machine, setting the CPU type to pass through the host CPU may also fix \
		  this.\n",
	)
}
