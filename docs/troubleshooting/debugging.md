# Debugging

Most operators never need this page. If you debug a problem and find the cause,
tell us, along with how we can fix it. The `!admin debug` commands hold more
debugging tools. Send them as messages to the admin room, or run them in the
Tuwunel console.

## Debug/Trace log level

The `debug` and `trace` log levels are not available in a default build. We
compile them out to save CPU time and to shorten compile times. To use them,
build without the `release_max_log_level` feature, or use our provided
release-logging binaries and images.

## Changing log level dynamically

You can change the log level while the server runs, without a restart. Send
`!admin debug change-log-level <log env filter>` to the admin room. The filter
is a string **without quotes**, in the same format as the `log` config option.

Example: `!admin debug change-log-level debug`

It also accepts complex filters, such as:
`!admin debug change-log-level info,conduit_service[{dest="example.com"}]=trace,ruma_state_res=trace`
`!admin debug change-log-level info,conduit_service[{dest="example.com"}]=trace,conduit_service[send{dest="example.org"}]=trace`

To go back to the level set at startup or at the last config load, pass the
`--reset` flag:

`!admin debug change-log-level --reset`

## Pinging servers

Run `!admin debug ping <server>` to check that Tuwunel can reach another
server. The command takes a server name, finds the server the same way
federation does, and queries `/_matrix/federation/v1/version`. It prints any
error it hits.

The reply includes the request latency, but that number says little about
either server's performance. The endpoint needs no authentication and returns a
fixed string, so it costs almost nothing in bandwidth or processing.

## Allocator memory stats

`!admin server memory-usage` reports the memory held by Tuwunel's caches and
the database, not the allocator's own figures.

Developers can view jemalloc's raw report with `!admin debug memory-stats`.
The output is very large, so you may only see all of it in the Tuwunel console,
because of PDU size limits in rooms. It is hard to read without allocator
knowledge. When jemalloc is built as part of Tuwunel, statistics collection is
disabled, so the report shows the allocator's configuration but no usage
counters.

## Matrix RTC test tool

[testmatrix](https://pypi.org/project/testmatrix/) is a command line tool that
tests a Matrix server and guides debugging. For Matrix RTC (voice and video
calls), see the [chapter on troubleshooting](../calls/matrix_rtc/troubleshooting.md).
