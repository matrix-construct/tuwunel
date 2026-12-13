//! Exercises the boxed attribute's lifetime inference and its local, concrete
//! and debug forms.
//!
//! Each erased `#[boxed]` function that compiles checks the inference; the
//! assertions check each awaited result.

use std::rc::Rc;

use tokio::task::yield_now;

use crate::boxed;

/// A future borrowing nothing needs no declared lifetime.
#[tokio::test]
async fn owned_arguments() {
	#[boxed]
	async fn pair(a: u8, b: u8) -> (u8, u8) { (a, b) }

	assert_eq!(pair(1, 2).await, (1, 2));
}

/// Two elided borrows with unrelated lifetimes both outlive the inferred bound.
#[tokio::test]
async fn independent_borrows() {
	#[boxed]
	async fn matches(text: &str, bytes: &[u8]) -> bool { text.as_bytes() == bytes }

	assert!(matches("abc", b"abc").await);
}

/// An elided `&self` lifetime is named and bounded like any other borrow.
#[tokio::test]
async fn borrowed_receiver() {
	struct Prefix(char);

	impl Prefix {
		#[boxed]
		async fn matches(&self, text: &str) -> bool { text.starts_with(self.0) }
	}

	assert!(Prefix('a').matches("abc").await);
}

/// A declared lifetime and an elided one share the inferred bound.
#[tokio::test]
async fn declared_and_elided_borrows() {
	#[boxed]
	async fn strip<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
		text.strip_prefix(prefix)
	}

	assert_eq!(strip("abc", "a").await, Some("bc"));
}

/// A type parameter instantiated with a borrow outlives the inferred bound.
#[tokio::test]
async fn generic_argument() {
	#[boxed]
	async fn echo<T>(value: T) -> T
	where
		T: Send,
	{
		value
	}

	let text = String::from("abc");

	assert_eq!(echo(text.as_str()).await, "abc");
}

/// An elided lifetime inside a fn-pointer type stays higher-ranked.
#[tokio::test]
async fn higher_ranked_pointer() {
	#[boxed]
	async fn measure(length: fn(&str) -> usize) -> usize {
		let text = String::from("abc");

		length(&text)
	}

	assert_eq!(measure(str::len).await, 3);
}

/// `local` boxes a future holding a non-`Send` value across an await.
#[tokio::test]
async fn local_future() {
	#[boxed(local)]
	#[expect(
		clippy::future_not_send,
		reason = "exercise a local future across an await"
	)]
	async fn read(value: Rc<u8>) -> u8 {
		yield_now().await;

		*value
	}

	assert_eq!(read(Rc::new(7)).await, 7);
}

/// `concrete` keeps the future's type, so the caller still sees it is `Send`.
#[tokio::test]
async fn concrete_future() {
	fn assert_send<T: Send>(_: &T) {}

	#[boxed(concrete)]
	async fn length(text: &str) -> usize { text.len() }

	let future = length("abc");

	assert_send(&future);
	assert_eq!(future.await, 3);
}

/// `debug` keeps the function callable whether or not debug assertions box it.
#[tokio::test]
async fn debug_future() {
	#[boxed(debug)]
	async fn answer() -> u8 {
		yield_now().await;

		42
	}

	assert_eq!(answer().await, 42);
}
