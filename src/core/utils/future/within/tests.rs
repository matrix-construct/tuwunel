use std::{
	future::{pending, ready},
	rc::Rc,
	time::Duration,
};

use super::within;

#[tokio::test]
async fn resolves_before_the_deadline() {
	let result = within(Duration::from_secs(10), ready(7), "never").await;

	assert!(matches!(result, Ok(7)));
}

#[tokio::test]
async fn fails_with_the_message_once_elapsed() {
	let error = within(Duration::ZERO, pending::<()>(), "the step never finished")
		.await
		.unwrap_err();

	assert_eq!(error.to_string(), "the step never finished");
}

#[tokio::test]
async fn accepts_a_future_that_is_not_send() {
	let shared = Rc::new(7);
	let result = within(Duration::from_secs(10), async move { *shared }, "never").await;

	assert!(matches!(result, Ok(7)));
}
