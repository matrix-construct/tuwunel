#![cfg(test)]

#[cfg(all(not(feature = "cpu_affinity"), not(target_os = "openbsd")))]
use std::thread::available_parallelism as std_parallelism;
use std::{env::current_dir, iter::once, thread::spawn};

#[cfg(all(feature = "cpu_affinity", target_os = "linux"))]
use core_affinity::{CoreId, get_core_ids};
#[cfg(target_arch = "x86_64")]
use itertools::Itertools;

#[cfg(all(not(feature = "cpu_affinity"), not(target_os = "openbsd")))]
use super::compute::available_parallelism;
#[cfg(target_arch = "x86_64")]
use super::isa::{AVX, Cpu, FEATURES, Feature, cpu_runs_build, detect, missing, refuse};
use super::{
	compute::{CORES_MAX, cores_available, get_affinity, set_affinity},
	storage::available_space,
};

#[test]
fn available_space_reads_a_directory_and_fails_on_a_missing_one() {
	let here = current_dir().expect("current directory");
	let missing = here.join("no-such-directory-for-available-space");

	assert!(available_space(&here).expect("available space of the current directory") > 0);
	available_space(&missing).unwrap_err();
}

#[test]
fn set_affinity_records_mask() {
	on_last_core(|id| assert_eq!(get_affinity().collect::<Vec<_>>(), [id]));
}

#[test]
fn set_affinity_ignores_unavailable_cores() {
	on_last_core(|id| {
		let next = id.saturating_add(1).min(CORES_MAX - 1);

		for ids in [[id, next], [next, next]] {
			set_affinity(ids.into_iter());

			assert_eq!(get_affinity().collect::<Vec<_>>(), [id], "{ids:?}");
		}
	});
}

// A fresh thread starts with no recorded affinity, and its pin stays off the harness thread.
fn on_last_core<F>(check: F)
where
	F: FnOnce(usize) + Send + 'static,
{
	spawn(move || {
		let id = cores_available()
			.last()
			.expect("an available core");

		set_affinity(once(id));
		check(id);
	})
	.join()
	.expect("affinity thread");
}

#[test]
#[cfg(all(not(feature = "cpu_affinity"), not(target_os = "openbsd")))]
fn cores_available_counts_std_parallelism() {
	let n = std_parallelism().map_or(1, usize::from);

	assert_eq!(available_parallelism(), n);
	assert_eq!(cores_available().collect::<Vec<_>>(), (0..n).collect::<Vec<_>>());
}

#[test]
#[cfg(all(feature = "cpu_affinity", target_os = "linux"))]
fn set_affinity_pins_thread() {
	on_last_core(|id| assert_eq!(get_core_ids(), Some(vec![CoreId { id }])));
}

#[test]
#[cfg(target_arch = "x86_64")]
fn isa_passes_the_build_host() {
	assert!(cpu_runs_build());
}

#[test]
#[cfg(target_arch = "x86_64")]
fn isa_detection_agrees_with_std() {
	macro_rules! detected {
		($($name:tt)*) => { [$(($name, is_x86_feature_detected!($name))),*] };
	}

	// Without all three, std withholds features that the CPU reports.
	if !(is_x86_feature_detected!("avx")
		&& is_x86_feature_detected!("fma")
		&& is_x86_feature_detected!("f16c"))
	{
		return;
	}

	let cpu = detect();
	let ours = FEATURES
		.each_ref()
		.map(|feature| (feature.name, feature.supported(&cpu)));

	let expected = detected![
		"sse3" "ssse3" "cmpxchg16b" "sse4.1" "sse4.2" "popcnt" "fma" "movbe" "xsave" "avx"
		"f16c" "lzcnt" "bmi1" "avx2" "bmi2" "avx512f" "avx512dq" "avx512cd" "avx512bw"
		"avx512vl" "pclmulqdq" "aes"
	];

	assert_eq!(ours, expected);
}

#[test]
#[cfg(target_arch = "x86_64")]
fn isa_vector_features_need_their_register_state() {
	let refused = |xcr0| {
		let cpu = Cpu {
			leaf1_ecx: !0,
			leaf7_ebx: !0,
			extended1_ecx: !0,
			xcr0,
		};

		FEATURES
			.iter()
			.filter(|feature| !feature.supported(&cpu))
			.map(|feature| feature.name)
			.join(" ")
	};

	let avx512 = "avx512f avx512dq avx512cd avx512bw avx512vl";

	assert_eq!(refused(0b000), format!("fma xsave avx f16c avx2 {avx512}"));
	assert_eq!(refused(0b011), format!("fma avx f16c avx2 {avx512}"));
	assert_eq!(refused(0b111), avx512);
}

#[test]
#[cfg(target_arch = "x86_64")]
fn isa_refusal_names_the_compiled_features_the_cpu_lacks() {
	let feature = |name, mask, state| Feature {
		name,
		compiled: true,
		word: |cpu| cpu.leaf1_ecx,
		mask,
		state,
	};

	let features = [
		feature("no-bit", 0b01, 0),
		feature("no-state", 0b10, AVX),
		Feature {
			compiled: false,
			..feature("not-compiled", 0b01, 0)
		},
		feature("present", 0b10, 0),
	];

	let cpu = Cpu {
		leaf1_ecx: 0b10,
		leaf7_ebx: 0,
		extended1_ecx: 0,
		xcr0: 0b11,
	};

	let mut refusal = Vec::new(); // io::Write out-param

	refuse(missing(&features, &cpu), &mut refusal).expect("a buffer takes every write");

	let refusal = String::from_utf8(refusal).expect("the message is text");

	assert!(refusal.contains("does not support (no-bit, no-state), so"), "{refusal}");
	assert!(refusal.contains("x86_64-v1"), "{refusal}");
}
