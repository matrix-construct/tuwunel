use std::{
	cmp::Ordering::{self, Equal, Greater, Less},
	pin::Pin,
	task::ready,
};

use futures::{
	Stream, StreamExt,
	stream::{Fuse, FusedStream},
	task::{Context, Poll},
};
use pin_project_lite::pin_project;

use super::poll_head;

pin_project! {
	struct UnionSortedStream2By<A, B, Item, F> {
		#[pin] a: Fuse<A>,
		#[pin] b: Fuse<B>,
		peeked_a: Option<Item>,
		peeked_b: Option<Item>,
		cmp: F,
	}
}

/// Merges two ascending streams, taking the item from `b` when heads compare
/// equal.
///
/// Both streams must be ascending under `cmp`. Each item of `b` displaces at
/// most one item of `a`, so the union keeps the larger multiplicity.
pub fn union_sorted_stream2_by<Item, A, B, F>(
	a: A,
	b: B,
	cmp: F,
) -> impl Stream<Item = Item> + Send
where
	A: Stream<Item = Item> + Send,
	B: Stream<Item = Item> + Send,
	F: Fn(&Item, &Item) -> Ordering + Send,
	Item: Send,
{
	UnionSortedStream2By {
		a: a.fuse(),
		b: b.fuse(),
		peeked_a: None,
		peeked_b: None,
		cmp,
	}
}

impl<A, B, Item, F> Stream for UnionSortedStream2By<A, B, Item, F>
where
	A: Stream<Item = Item>,
	B: Stream<Item = Item>,
	F: Fn(&Item, &Item) -> Ordering,
{
	type Item = Item;

	fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.project();
		let a = ready!(poll_head(this.a, this.peeked_a, cx));
		let b = ready!(poll_head(this.b, this.peeked_b, cx));
		let order = match (a, b) {
			| (None, None) => return Poll::Ready(None),
			| (Some(a), Some(b)) => (this.cmp)(a, b),
			| (Some(_), None) => Less,
			| (None, Some(_)) => Greater,
		};

		match order {
			| Less => Poll::Ready(this.peeked_a.take()),
			| Greater => Poll::Ready(this.peeked_b.take()),
			| Equal => {
				*this.peeked_a = None;
				Poll::Ready(this.peeked_b.take())
			},
		}
	}
}

impl<A, B, Item, F> FusedStream for UnionSortedStream2By<A, B, Item, F>
where
	A: Stream<Item = Item>,
	B: Stream<Item = Item>,
	F: Fn(&Item, &Item) -> Ordering,
{
	fn is_terminated(&self) -> bool {
		self.peeked_a.is_none()
			&& self.peeked_b.is_none()
			&& self.a.is_terminated()
			&& self.b.is_terminated()
	}
}
