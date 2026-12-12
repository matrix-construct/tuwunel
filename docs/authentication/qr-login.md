# QR Code Login

Tuwunel supports the unstable MSC4108 and MSC4388 rendezvous transports for QR
code login. A new device and an existing device exchange short-lived handshake
messages through a rendezvous session, then the OAuth device authorization
grant completes the sign-in.

## Requirements

QR code login requires the built-in OIDC authorization server and a configured
`well_known.client` URL. The approving step can use a configured
`identity_provider`. Without one, enable `oidc_native_auth` to authenticate the
approving user against this server's own accounts.

## Configuration

Both rendezvous transports are enabled by default and share one in-memory
session pool. These settings are reloadable:

- `rendezvous_enabled` defaults to `true`. It advertises and serves both MSC4108
  and MSC4388 rendezvous sessions.
- `rendezvous_session_max_bytes` defaults to `4096`. It limits one session's
  payload size. MSC4388 payloads remain capped at 4096 bytes when this setting
  is larger.
- `rendezvous_session_ttl` defaults to `600`. It sets the seconds a session
  lives, counted from creation. Each MSC4108 write restarts the count from the
  time of the write. An MSC4388 send does not. Devices also time the whole
  sign-in against the expiry advertised at creation, so the window covers an
  interactive login on the approval page.
- `rendezvous_max_sessions` defaults to `100`. It limits concurrent sessions
  before the oldest is evicted.
- `rendezvous_authenticated_only` defaults to `true`. It requires an access
  token to create an MSC4388 session. With this setting enabled, the discovery
  response tells a client without a token that it cannot create a session.
  MSC4108 remains open.
- `rendezvous_rc_per_second` defaults to `10`. It sets how many MSC4388
  requests each client IP address regains permission to send per second.
  A zero value is treated as one.
- `rendezvous_rc_burst_count` defaults to `20`. It sets how many MSC4388
  requests each client IP address can send in a burst before waiting for its
  allowance to refill. A zero value is treated as one.

Both transports share the configured session count, lifetime, eviction, and
restart behavior. Sessions are held in memory, cleared on restart, and removed
lazily after their lifetime expires. Creating a session above the configured
count evicts the oldest session.

An MSC4388 session records each accepted send for its lifetime. A new send
after 100 recorded ones ends the session. The MSC4388 request limiter is
separate from OIDC throttling.

## Approving from a signed-in browser

Skipping the password applies to accounts that sign in with a password on this
server. With an identity provider, the provider's own sign-in session decides
whether you type anything.

When you sign in with a password on the built-in login page, your browser stays
signed in for `authentication.oidc.browser_session_ttl` seconds, 30 days by
default. If you open a new device's approval page in that browser during this
time, you skip the password step. You still need to approve the request.

The lifetime counts from the password sign-in and is not extended by use.
Changing your password, deactivating your account or signing out of all devices
ends the browser session early.

To approve with a different account, select "Use another account" on the
approval page. This signs the browser out and returns you to the login page.

To turn off browser sign-in, set `authentication.oidc.browser_session_ttl` to
`0` in your Tuwunel configuration file and reload the configuration with
`!admin server reload-config` in the admin room. Browsers already signed in
then go back to the password page.

## Reverse proxies

Do not cache responses under either unstable rendezvous namespace:

- `/_matrix/client/unstable/org.matrix.msc4108/rendezvous`
- `/_matrix/client/unstable/io.element.msc4388/rendezvous`

For MSC4108, pass the `ETag`, `If-Match`, and `If-None-Match` headers through
unchanged. Browser clients also need the server's
`Access-Control-Expose-Headers: ETag` response header to reach the client
unchanged.

Do not compress responses under either namespace. A proxy that compresses a
session body has changed its bytes, so it downgrades the strong `ETag` to a weak
one of the form `W/"..."`. The scanning device reads the session, keeps that
weakened tag, and sends it back as `If-Match` when it writes its half of the
handshake. `If-Match` requires a strong match, so the write is refused with 412
and the sign-in fails immediately after the QR code is scanned. Clients report
this as a generic error with no further detail.

Tuwunel already sets `Cache-Control: no-store, no-transform` on every session
response, but not every proxy honors it. Session bodies are served as
`text/plain`, which several stock configurations compress by default. In nginx,
disable compression for the location:

```nginx
location /_matrix/client/unstable/org.matrix.msc4108/rendezvous {
    gzip off;
    proxy_pass http://tuwunel;
}
```

To confirm a proxy is the cause, request a session twice and compare the `ETag`
it returns under `Accept-Encoding: gzip` against `Accept-Encoding: identity`. A
`W/` prefix on the compressed response is the whole diagnosis.

For MSC4388, preserve the `Sec-Fetch-*` request headers. Tuwunel returns 403 for
browser navigation requests to session URLs.
