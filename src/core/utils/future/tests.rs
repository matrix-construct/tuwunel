//! Exercises the boxed attribute's lifetime inference.
//!
//! Each `#[boxed]` function that compiles checks the inference; the assertions
//! check each awaited result.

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
