use std::fmt;

use futures::{Stream, StreamExt, TryStreamExt, stream::once};
use tuwunel_core::{
	Result,
	utils::{BoolExt, IterStream, TryReadyExt, u64_from_bytes},
};

use super::{Check, Report, tally};
use crate::{
	Services,
	migrations::{
		DATABASE_VERSION, MARKERS, marker_present,
		markers::{
			class_label, shown as shown_name, stranded as stranded_markers,
			unknown as unknown_markers,
		},
	},
};

pub(super) static CHECK: Check = Check {
	name: "schema",
	about: "The schema version matches this build, a fresh database's markers are stamped, and \
	        every namespaced marker is known",
	quiescent: false,
	walk: |services, limit| tally(scan(services), limit),
};

/// A way the database's schema departs from this build's.
///
/// None is damage in itself. Each says the rows may not be in the shape this
/// build reads.
#[derive(Clone)]
pub enum Finding {
	/// The stored schema version is not this build's.
	Version {
		/// The version stored in the database.
		stored: u64,
	},

	/// No schema version is stored.
	Unversioned,

	/// The stored schema version is not eight bytes.
	Malformed,

	/// A migration has not stamped its marker.
	Pending {
		/// The marker of the step, which is also its name.
		step: &'static str,
	},

	/// A namespaced marker this build does not know, with its stored class.
	///
	/// Every build stamps only markers it knows, and the set of known markers
	/// only grows, so a newer release stamped it; its class let the boot
	/// proceed.
	Unknown {
		/// The marker's stored name, an empty one quoted.
		name: String,

		/// The marker's stored class.
		class: &'static str,
	},

	/// A marker stamped loose on a database whose markers are namespaced.
	///
	/// This build reads only the namespace, so the loose key goes unread. Only
	/// a writer unaware of the namespace stamps one there: an older build, or a
	/// sibling server stamping a name it shares.
	Loose {
		/// The marker of the step, which is also its name.
		step: &'static str,
	},
}

/// Streams each departure of the stored schema from this build's.
///
/// A version mismatch comes first. Between it and the pending steps a reader can
/// tell a database that was never upgraded from one a build abandoned partway,
/// including after a downgrade. Unknown and stranded markers follow. A failed
/// read yields an error rather than a finding, so an unreadable record is never
/// reported as a version.
#[tracing::instrument(level = "trace", skip_all)]
pub fn scan(services: &Services) -> impl Stream<Item = Result<Finding>> + Send + '_ {
	let version = once(version(services)).ready_try_filter_map(Ok);

	let pending = MARKERS
		.iter()
		.copied()
		.stream()
		.then(async |step| Ok((step, marker_present(services, step).await?)))
		.ready_try_filter_map(|(step, present)| {
			Ok(present
				.is_false()
				.then_some(Finding::Pending { step: step.name }))
		});

	let unknown = unknown_markers(&services.db).map_ok(|(name, class)| Finding::Unknown {
		name: shown_name(name).into_owned(),
		class: class_label(class),
	});

	let stranded =
		stranded_markers(&services.db).map_ok(|marker| Finding::Loose { step: marker.name });

	version
		.chain(pending)
		.chain(unknown)
		.chain(stranded)
}

impl Report for Finding {
	fn kind(&self) -> &'static str {
		match self {
			| Self::Version { .. } => "schema-version",
			| Self::Unversioned => "missing-version",
			| Self::Malformed => "malformed-version",
			| Self::Pending { .. } => "pending-migration",
			| Self::Unknown { .. } => "unknown-marker",
			| Self::Loose { .. } => "loose-marker",
		}
	}
}

impl fmt::Display for Finding {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			| Self::Version { stored } => {
				write!(f, "schema version is {stored}; this build uses {DATABASE_VERSION}")
			},
			| Self::Unversioned => write!(f, "no schema version is stored"),
			| Self::Malformed => write!(f, "the stored schema version does not decode"),
			| Self::Pending { step } => write!(f, "migration {step} is not stamped"),
			| Self::Unknown { name, class } => {
				write!(f, "marker {name} ({class}) is unknown to this build")
			},
			| Self::Loose { step } => write!(
				f,
				"marker {step} is stamped loose on a database whose markers are namespaced"
			),
		}
	}
}

#[tracing::instrument(level = "debug", skip_all)]
async fn version(services: &Services) -> Result<Option<Finding>> {
	match services
		.globals
		.db
		.database_version_record()
		.await
	{
		| Err(error) if error.is_not_found() => Ok(Some(Finding::Unversioned)),
		| Err(error) => Err(error),
		| Ok(record) => Ok(match u64_from_bytes(&record) {
			| Ok(DATABASE_VERSION) => None,
			| Ok(stored) => Some(Finding::Version { stored }),
			| Err(_) => Some(Finding::Malformed),
		}),
	}
}
