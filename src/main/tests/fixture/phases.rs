//! Runs the phases of a restart test, each in a child process of its own.
//!
//! A server stopped in this process still holds its database lock, so a test
//! that reopens a database boots each phase in a child. The server's argument
//! parser refuses a test selector, so the child runs the whole test binary, and
//! each binary using this harness holds one `#[test]`. A phase leaves what a
//! later one needs in a file inside the database directory.

use std::{
	env::{current_exe, var, var_os},
	path::{Path, PathBuf},
	process::Command,
};

use tuwunel_core::{Err, Result};

const PHASE_ENV: &str = "BOOT_TEST_PHASE";
const DATABASE_ENV: &str = "BOOT_TEST_DATABASE";

/// Names the phase this process was started to run, with its database.
///
/// The parent process, which runs the phases, gets nothing.
pub(crate) fn child_phase() -> Option<(String, PathBuf)> {
	let phase = var(PHASE_ENV).ok()?;
	let database = var_os(DATABASE_ENV).expect("a phase is given its database");

	Some((phase, database.into()))
}

/// Runs the phases in order on one database, up to the first that fails.
///
/// Returns everything the children printed. A failure reports the child's exit
/// status and output. The child's test harness captures nothing, so even one
/// that aborts leaves its output.
pub(crate) fn run_phases(database: &Path, phases: &[&str]) -> Result<String> {
	phases
		.iter()
		.map(|phase| run_phase(database, phase))
		.collect()
}

fn run_phase(database: &Path, phase: &str) -> Result<String> {
	let output = Command::new(current_exe()?)
		.env(PHASE_ENV, phase)
		.env(DATABASE_ENV, database)
		.env("RUST_TEST_NOCAPTURE", "1")
		.output()?;

	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	let printed = format!("stdout:\n{stdout}\nstderr:\n{stderr}\n");

	if !output.status.success() {
		return Err!("phase {phase} failed with {}\n{printed}", output.status);
	}

	Ok(printed)
}
