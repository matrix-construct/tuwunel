mod report_event;
mod report_room;
mod report_user;

#[cfg(test)]
mod tests;

use std::{borrow::Cow, fmt::Arguments};

use ruma::{UserId, events::room::message::RoomMessageEventContent};
use tuwunel_core::utils::{
	html::escape,
	string::{single_line, truncate_chars},
};

pub(crate) use self::{
	report_event::report_event_route, report_room::report_room_route,
	report_user::report_user_route,
};

const REASON_MAX_LEN: usize = 2000;

const DETAIL_MAX_CHARS: usize = 500;

/// Builds the message that tells the administrators of a report.
///
/// Its text is literal in both bodies. The reason comes from `shown_reason`, and
/// each line of `details` keeps what a user or another server wrote to that one
/// line.
fn report_message(
	kind: &str,
	reporter: &UserId,
	reason: &str,
	details: Arguments<'_>,
) -> RoomMessageEventContent {
	let reporter = excerpt(reporter.as_str());
	let body = format!(
		"@room {kind} report received from {reporter}\nReport Reason: {reason}\n\n{details}"
	);

	let html = escape(&body).replace('\n', "<br>");

	RoomMessageEventContent::text_html(body, html)
}

/// The part of a report's reason that the notice and the log show.
///
/// It is on one line, and ends in a mark when the reason was longer.
fn shown_reason(reason: &str) -> Cow<'_, str> {
	let (shown, rest) = reason.split_at(reason.floor_char_boundary(REASON_MAX_LEN));
	let shown = single_line(shown);

	if rest.is_empty() {
		shown
	} else {
		format!("{shown} [cut]").into()
	}
}

// A user or event ID in a path may be of any length.
fn excerpt(value: &str) -> Cow<'_, str> { single_line(truncate_chars(value, DETAIL_MAX_CHARS)) }
