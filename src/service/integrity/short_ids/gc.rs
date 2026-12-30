use std::collections::BTreeSet;

use futures::TryStreamExt;
use tuwunel_core::{Result, utils::IterStream};
use tuwunel_database::{Cbor, deserialize_from_slice};

use super::{
	short_of,
	state::{Parents, ancestors, decode, depth},
	sweep,
};
use crate::{Services, rooms::state::event_row::State as EventState, sync::Connection};

#[derive(Default)]
pub(crate) struct Collected {
	pub(crate) deleted: u64,
	pub(crate) unfinished: BTreeSet<u64>,
	pub(crate) unknown: bool,
}

#[derive(Default)]
pub(crate) struct Graph {
	pub(crate) parents: Parents,
	held: BTreeSet<u64>,
	pub(crate) unknown: bool,
	malformed: bool,
}

pub(crate) const ROOTS: [&str; 4] = [
	"roomid_shortstatehash",
	EVENT_ROWS,
	"eventid_resolvedstate",
	"statehash_shortstatehash",
];

const EVENT_ROWS: &str = "shorteventid_shortstatehash";

/// The column where sliding sync connections are stored.
///
/// Each names the state it last delivered for every room, which may be the only
/// reference to that state.
pub(crate) const CONNECTIONS: &str = "userdeviceconnid_conn";

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn inspect(services: &Services) -> Result<Collected> {
	Ok(pending(&census(services).await?))
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn census(services: &Services) -> Result<Graph> {
	let graph = sweep(services, "shortstatehash_statediff", Graph::default(), index).await?;

	let graph = ROOTS
		.try_stream()
		.try_fold(graph, async |graph, column| {
			sweep(services, column, graph, |graph, _, value| root(graph, column, value)).await
		})
		.await?;

	sweep(services, CONNECTIONS, graph, |graph, _, value| {
		connection(graph, deserialize_from_slice(value))
	})
	.await
}

fn index(graph: Graph, key: &[u8], value: &[u8]) -> Graph {
	let id = short_of(key).filter(|id| *id != 0);
	let parent = value.get(..8).and_then(short_of);
	let malformed = id.is_none() || decode(value).is_none();

	record(graph, id, parent, malformed)
}

fn record(mut graph: Graph, id: Option<u64>, parent: Option<u64>, malformed: bool) -> Graph {
	graph.unknown |= parent.is_none();
	let parent = parent.filter(|id| *id != 0);

	if let Some(id) = id {
		graph.parents.insert(id, parent);
	}

	if malformed {
		graph.malformed = true;
		graph.held.extend(id.into_iter().chain(parent));
	}

	graph
}

/// Holds the states a root row names.
///
/// Every root names a state in its first 8 bytes and is exactly 8 bytes long,
/// but for an event's row, which must decode as one and may also name the state
/// after its event.
fn root(graph: Graph, column: &str, value: &[u8]) -> Graph {
	let row = column
		.eq(EVENT_ROWS)
		.then(|| EventState::decode(value));

	let malformed = row
		.as_ref()
		.map_or(value.len() != 8, Result::is_err);

	let after = row.and_then(Result::ok).and_then(|row| row.after);

	hold(graph, value.get(..8).and_then(short_of), after, malformed)
}

fn hold(mut graph: Graph, before: Option<u64>, after: Option<u64>, malformed: bool) -> Graph {
	graph.malformed |= malformed;

	match before {
		| None | Some(0) => graph.unknown = true,
		| Some(id) => {
			graph.held.insert(id);
		},
	}

	graph.held.extend(after);
	graph
}

/// Holds every state a stored sliding sync connection names as a room's delta
/// base.
///
/// A handle of 0 names no state. A row that does not decode may hold any state,
/// so it stops collection.
fn connection(mut graph: Graph, row: Result<Cbor<Connection>>) -> Graph {
	let Ok(Cbor(connection)) = row else {
		graph.unknown = true;
		return graph;
	};

	let handles = connection
		.rooms
		.into_values()
		.map(|room| room.shortstatehash);

	graph.held.extend(handles.filter(|id| *id != 0));
	graph
}

pub(crate) fn pending(graph: &Graph) -> Collected {
	let broken: Vec<_> = graph
		.parents
		.keys()
		.copied()
		.filter(|id| depth(&graph.parents, *id).is_none())
		.collect();

	let retained = retained(graph, &broken);
	let unfinished = graph
		.parents
		.keys()
		.copied()
		.filter(|id| !retained.contains(id))
		.collect();

	Collected {
		deleted: 0,
		unfinished,
		unknown: graph.unknown || graph.malformed || !broken.is_empty(),
	}
}

fn retained(graph: &Graph, broken: &[u64]) -> BTreeSet<u64> {
	graph
		.held
		.iter()
		.chain(broken)
		.flat_map(|id| ancestors(&graph.parents, *id))
		.collect()
}
