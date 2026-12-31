# OIDC Authorization Server (Next-Gen Auth)

Tuwunel ships a built-in OAuth 2.0 / OpenID Connect authorization server. This
is the server side of Matrix "next-generation authentication": clients that
support it talk OAuth to Tuwunel directly instead of using the legacy
`m.login.password` or `m.login.sso` flows.

Tuwunel plays two roles here, and they are easy to confuse:

- **As an authorization server**, Tuwunel is what a Matrix client authenticates
  against. It issues authorization codes, access tokens, and refresh tokens,
  and it publishes OAuth discovery metadata. That is what this page documents.
- **As a relying party**, Tuwunel can delegate authentication to a configured
  upstream identity provider (GitHub, Google, Keycloak, Authelia, your own
  Matrix Authentication Service, and so on), covered on the
  [Identity Providers](providers.md) page. Native authentication instead
  checks local account passwords.

So the OIDC server is the Matrix-facing OAuth layer, while the actual login
happens through either native authentication or an upstream identity provider.

## Standards implemented

The authorization server implements the following Matrix proposals and IETF
specifications. The MSCs define the Matrix profile; the RFCs define the
underlying OAuth behavior.

| Spec | Purpose |
|---|---|
| MSC3861 | Next-generation auth for Matrix, the umbrella proposal |
| MSC2964 | OAuth 2.0 authorization-code and refresh-token grants |
| MSC2965 | Authorization server metadata discovery (`auth_metadata`) |
| MSC2966 | Dynamic client registration |
| MSC2967 | OAuth 2.0 API and device scopes for Matrix |
| MSC3824 | OIDC-aware client hint (`oidc_aware_preferred`) |
| MSC4191 | Account-management URL and actions |
| MSC4312 | Cross-signing reset requiring SSO re-authentication |
| MSC4341 | Device authorization grant (RFC 8628) |
| RFC 6749 | The OAuth 2.0 authorization framework |
| RFC 8414 | Authorization server metadata document |
| RFC 7591 | Dynamic client registration |
| RFC 7636 | Proof Key for Code Exchange (PKCE) |
| RFC 7009 | Token revocation |
| RFC 8628 | Device authorization grant |

## Enabling the server

The OIDC server needs a client well-known base URL, which becomes the OAuth
**issuer** URL:

```toml
[global.well_known]
client = "https://matrix.example.com"
```

It then activates once at least one way to authenticate users is configured.
Choose either or both:

1. **Native accounts.** Set `oidc_native_auth = true` to let clients register
   and log in against this server's own accounts, with no third-party provider
   (see [Native authentication](#native-authentication)).
2. **An upstream identity provider.** Add at least one
   `[[global.identity_provider]]` block (see [Identity Providers](providers.md))
   to broker authentication to an external IdP.

If `well_known.client` is set but neither source is configured, the server logs
a warning at startup and does not start. Legacy SSO (the `m.login.sso` flow)
keeps working regardless.

```
OIDC server (Next-gen auth) requires `well_known.client` to be configured.
```

## How a login flows

For an interactive (browser) client, the authorization-code grant runs like
this:

1. The client fetches the metadata document from
   `/_matrix/client/v1/auth_metadata` to learn the issuer and every endpoint URL.
2. The client (registering itself first if needed, see
   [Dynamic client registration](#dynamic-client-registration)) sends the user
   to `GET /_tuwunel/oidc/authorize` with a PKCE `code_challenge`.
3. Tuwunel validates the request. With native authentication enabled, the
   browser sees a page offering password login and each configured upstream
   provider. Otherwise Tuwunel redirects to the default provider's SSO flow
   (`/_matrix/client/v3/login/sso/redirect/<provider>`). A client may request a
   specific provider with an `idp_id` query parameter to skip the chooser.
4. The user signs in with a local password or an upstream provider. Tuwunel
   finishes the exchange at `GET /_tuwunel/oidc/_complete`.
5. Tuwunel returns an authorization code to the client, which the client
   exchanges at `POST /_tuwunel/oidc/token` for an access token, a refresh
   token, and (when `openid` was requested) an ID token.

The device that results is tagged with the provider that authenticated it, so
later step-up actions (see [Cross-signing protection](#cross-signing-protection))
re-authenticate against the same provider.

When native authentication is enabled and the request selects no upstream
provider, step 3 serves the local login/registration page at
`GET /_tuwunel/oidc/native`. The user can authenticate against a local account
or choose one of the configured providers. The flow rejoins at `_complete`.
See [Native authentication](#native-authentication).

## Endpoints

### Discovery

| Endpoint | Description |
|---|---|
| `GET /.well-known/openid-configuration` | OIDC discovery document (RFC 8414) |
| `GET /_matrix/client/v1/auth_metadata` | Authorization server metadata (MSC2965) |
| `GET /_matrix/client/unstable/org.matrix.msc2965/auth_issuer` | Unstable issuer endpoint |
| `GET /_matrix/client/unstable/org.matrix.msc2965/auth_metadata` | Unstable metadata endpoint |

The metadata document advertises `response_types_supported = ["code"]`,
`code_challenge_methods_supported = ["S256"]`, ID tokens signed with `ES256`,
and the three grant types `authorization_code`, `refresh_token`, and the device
grant.

### Authorization server

| Method | Endpoint | Description |
|---|---|---|
| `GET` | `/_tuwunel/oidc/authorize` | Authorization endpoint; starts the code flow |
| `GET`/`POST` | `/_tuwunel/oidc/_complete` | Completes authorization after the provider callback; the POST is the approval form's target |
| `GET`/`POST` | `/_tuwunel/oidc/native` | Native login/registration page and submission (no upstream IdP) |
| `POST` | `/_tuwunel/oidc/token` | Token endpoint; exchanges codes, refresh tokens, and device codes |
| `POST` | `/_tuwunel/oidc/device_authorization` | Device authorization request (RFC 8628) |
| `GET` | `/_tuwunel/oidc/device` | User-code verification page |
| `GET`/`POST` | `/_tuwunel/oidc/device_callback` | Device consent and approval |
| `POST` | `/_tuwunel/oidc/revoke` | Token revocation (RFC 7009) |
| `GET` | `/_tuwunel/oidc/jwks` | JSON Web Key Set; public keys for verifying issued JWTs |
| `GET`/`POST` | `/_tuwunel/oidc/userinfo` | Userinfo claims for a bearer token |
| `POST` | `/_tuwunel/oidc/registration` | Dynamic client registration (RFC 7591) |

### Account management

| Endpoint | Description |
|---|---|
| `GET /_tuwunel/oidc/account` | Account-management page (MSC4191) |

## Grant types

### Authorization code

The default grant for clients that can open a browser, described in
[How a login flows](#how-a-login-flows) above. PKCE with the `S256` method is
required by default; see `oidc_require_pkce`.

### Device authorization grant (RFC 8628)

The device grant is for clients that have no good way to receive a browser
redirect, such as a TV app, a command-line tool or a constrained device. A
client that uses only this grant registers `grant_types` of
`urn:ietf:params:oauth:grant-type:device_code` and `refresh_token`. It needs no
`redirect_uris`.

1. The device calls `POST /_tuwunel/oidc/device_authorization` with its
   `client_id` and `scope`. The scope must ask for API access (see
   [Authorization hardening](#authorization-hardening)). Tuwunel responds with a
   `device_code`, a short human-readable `user_code`, a `verification_uri`
   (`/_tuwunel/oidc/device`), a `verification_uri_complete` that embeds the
   user code, an `expires_in`, and a polling `interval`.
2. The device shows the user the `user_code` and asks them to visit the
   verification URI on another device (phone or laptop).
3. The user opens the page and enters the code, unless the link already
   includes it. With `native_auth` enabled, they sign in on the built-in login
   page. Otherwise, they sign in through the identity provider. A browser
   already signed in to the built-in login page skips the password (see
   [QR code login](qr-login.md#approving-from-a-signed-in-browser)).
4. Tuwunel checks the code after sign-in. The user then approves the request
   on the consent page.
5. Meanwhile the device polls `POST /_tuwunel/oidc/token` with
   `grant_type=urn:ietf:params:oauth:grant-type:device_code`, its
   `device_code` and its `client_id`. Once the user approves, the endpoint
   returns the tokens.

While the request waits for the user, the token endpoint answers
`authorization_pending`. A device that polls again less than four seconds after
its last `authorization_pending` gets `slow_down`.

The endpoint answers `access_denied` if the user refuses the request, and
`expired_token` once the grant has expired. The device gets these two answers
however soon it polls. After either one, it has to start again at step 1.

User codes are ten characters drawn from a twenty-letter consonant alphabet and
displayed grouped with a single hyphen (for example `BCDFG-HJKLM`). Case,
spaces and hyphens do not matter when the user types a code. A grant lives for
thirty minutes, and the suggested poll interval is five seconds. Each grant also
limits how many times its code can be brought to the consent step. Past that
limit, the grant stops working.

The device authorization, verification and consent endpoints limit how many
requests one IP address may make. This limit is always on (see
[Rate limiting](#rate-limiting)).

## Configuration reference

Every option below is hot-reloadable: changing it in the config and reloading
takes effect without a restart. All default to preserving the current open
behavior, so an existing deployment is unaffected until you opt in.

### Token and session lifetimes

A signed-in client sends an access token with each request. When that token
expires, the client trades its refresh token for a new pair. The options below
set how long each one lasts and what happens when a refresh token expires or is
used twice.

Set them under `[global]` in your configuration file. Log messages use longer
names for the same settings: `authentication.access_token_ttl`, and
`authentication.refresh_token.ttl` (likewise `idle_only`, `hard_logout`,
`reuse_grace` and `reuse_revoke`) for the `refresh_token_*` options.

| Option | Default | What it sets |
|---|---|---|
| `access_token_ttl` | `604800` | Access-token lifetime in seconds (7 days). |
| `refresh_token_ttl` | `0` | Refresh-token lifetime in seconds. `0` disables refresh-token expiry entirely. |
| `refresh_token_idle_only` | `true` | Whether that lifetime limits idle time (`true`) or the age of the session (`false`). |
| `refresh_token_hard_logout` | `false` | Whether an expired refresh token also deletes the device. |
| `refresh_token_reuse_grace` | `15` | Time in seconds during which a client can retry a refresh after losing the response. `0` disables this grace window. |
| `refresh_token_reuse_revoke` | `true` | Whether a used refresh token sent again outside the grace window removes the device. |

#### Access token lifetime

`access_token_ttl` applies to sessions that hold a refresh token. After the
access token expires, a refresh-capable client is soft-logged-out until it
refreshes. A soft logout tells the client that it can keep its device and
encryption keys.

A refresh does not end the earlier access token. `access_token_ttl` therefore
also bounds how long a leaked access token works. The setting is shared with
legacy (non-OAuth) logins that use refresh tokens, and with JWT logins under
[`jwt.expire_access_token`](jwt.md#session-lifetime).

#### Idle and fixed expiry

A nonzero `refresh_token_ttl` gives each refresh token a deadline, the time at
which it expires. `refresh_token_idle_only` sets whether that deadline moves
when the client refreshes. With the default `refresh_token_ttl = 0`, there is no
deadline.

With `refresh_token_idle_only = true`, each new refresh token moves the deadline
forward, so a session in continuous use never expires. A
[retry](#retries-and-reused-refresh-tokens) that returns the same replacement
token leaves the deadline where it was.

In this mode `refresh_token_ttl` has to exceed `access_token_ttl`, because a
client may refresh only once its access token has expired. Twice as long is
always enough. With the default access-token lifetime, twice as long is
`1209600` (14 days).

Tuwunel raises a value that is too short to keep a session in use alive. The
minimum is `access_token_ttl` plus the same amount again, where the added part
is at most `259200` (3 days). With the default `access_token_ttl`, the minimum
is `864000` (10 days). When Tuwunel raises your value, the log warns that
`authentication.refresh_token.ttl is too short beside
authentication.access_token_ttl`.

An idle session ends some time after its last use. The earliest is
`refresh_token_ttl` minus `access_token_ttl`, and the latest is
`refresh_token_ttl`, counting the raised value if Tuwunel raised yours. To keep
a short idle limit, set `access_token_ttl` to half of it or less.

With `refresh_token_idle_only = false`, the deadline is fixed when the first
refresh token is issued. The user must sign in again after `refresh_token_ttl`,
however active they are. Tuwunel uses your value as written. An access token
issued before the deadline can still work until it expires, so the user may stay
signed in for up to `access_token_ttl` after the deadline.

#### Signing in again on a device

When a new sign-in names the ID of an existing device, Tuwunel ends the session
that device had. All access and refresh tokens issued to it before stop working
at once. The device keeps its encryption keys. This applies to OAuth and legacy
logins alike.

Two programs that sign in as the same user with the same device ID therefore
sign each other out. Give each program its own device ID.

#### When a refresh token expires

With `refresh_token_hard_logout = false`, Tuwunel removes only the refresh
token. The device stays, so the client keeps its end-to-end encryption keys and
can resume the same device after the user logs in again.

With `refresh_token_hard_logout = true`, expiry deletes the device. The next
session is a new device.

A refresh with the expired token through `POST /_matrix/client/v3/refresh` is
rejected with `M_UNKNOWN_TOKEN`. The error carries `soft_logout: true` only when
the device stays. The OAuth token endpoint answers `400 invalid_grant` under
either setting and sends no `soft_logout` field.

#### Retries and reused refresh tokens

A client that loses the response to a refresh may send the same refresh token
again. Tuwunel can then issue a fresh access token and keep the replacement
refresh token. The retry must arrive within `refresh_token_reuse_grace`, and the
replacement token must still be current and unexpired.

If the replacement token has expired, a retry within the grace window triggers
the logout that `refresh_token_hard_logout` selects. If Tuwunel can no longer
look up the replacement token, it rejects the retry without changing anything.

A used token sent again outside the grace window removes the device when
`refresh_token_reuse_revoke` is `true`. When it is `false`, Tuwunel rejects the
request and leaves the device in place. You may prefer that if you use
another OAuth client.

Tuwunel remembers only one used token for each device, the most recent. It
rejects any older token as unknown and leaves the device in place, whether
`refresh_token_reuse_revoke` is `true` or `false`.

Two requests can also try to refresh the same token at the same time. The
request that loses that race can be rejected without revoking the device, even
when `refresh_token_reuse_grace` is `0`.

### Native authentication

| Option | Default | Description |
|---|---|---|
| `oidc_native_auth` | `false` | When `true`, the OIDC server serves a login and registration page for clients that select no upstream provider. The login page offers local accounts alongside configured identity providers. Requires `well_known.client`. |

With native auth enabled, an authorization request that selects no provider is
served `GET /_tuwunel/oidc/native` instead of an automatic SSO redirect. With
`single_sso` or `sso_custom_providers_page` set, the page offers one single
sign-on entry for the default provider in place of the provider list. Once a
provider is chosen, the request can only finish through that provider.

A request with `prompt=create` and no `idp_id` opens the registration view.
A provider chosen on the built-in page receives no sign-up hint. Registration
in this view enforces the same `allow_registration`, registration-token, and
`registration_terms` policy as the Matrix registration endpoint. The metadata
document advertises `prompt_values_supported = ["create"]` so clients can offer
account creation.

The page offers no registration, and `create` is not advertised, in these cases:

- Registration is disabled (`allow_registration`).
- Registration requires an email address, which the page cannot collect. The
  settings are `require_email_for_registration` and, when registration uses
  tokens, `require_email_for_token_registration`. Both are under
  `[global.smtp]` and apply once `connection_uri` is set there.
- `login_with_password` is `false`. The page also drops its password form and
  offers only the configured providers.

With native auth disabled, a request that selects no provider goes to the
default provider. That is the one marked `default = true`, or else the
[first one](providers.md#multiple-providers). Tuwunel advertises `create` if
both `forward_action_prompt` and `registration` are enabled on it. See
[Registration hints](providers.md#registration-hints-for-oauth-aware-clients).

> [!NOTE]
> If the OIDC server was not already running, enabling `oidc_native_auth` takes
> effect on the next restart.

### Authorization hardening

Every sign-in must ask for the `urn:matrix:client:api:*` scope, or its older
spelling `urn:matrix:org.matrix.msc2967.client:api:*`. Tuwunel refuses one that
does not with `invalid_scope`, whatever the settings below say.

| Option | Default | Description |
|---|---|---|
| `oidc_require_pkce` | `true` | Require a PKCE `code_challenge` with the `S256` method on the authorization-code grant. The `plain` method is always rejected regardless of this setting. Disable only as a transition aid for a legacy client that cannot send a challenge. |
| `oidc_require_device_scope` | `false` | When `false`, a client that omits the MSC2967 device scope is assigned a server-generated device id, echoed back in the granted scope. When `true`, the grant is rejected unless the client supplies its own device scope. |
| `oidc_strict_scope` | `false` | When `false`, an unrecognized scope token is dropped and the narrowed scope is echoed back to the client (RFC 6749). When `true`, an unrecognized scope is rejected outright. `openid` and the MSC2967 api and device scopes (both spellings) are always recognized. |

### Dynamic registration controls

| Option | Default | Description |
|---|---|---|
| `oidc_registration_access_token` | (unset) | When set, the registration endpoint requires callers to present this value as an `Authorization: Bearer` credential. Matrix clients have no way to supply one, so any value here blocks next-gen auth for every ordinary client. Leave it unset unless the only callers are ones you register yourself. |
| `oidc_registration_allowed_redirect_hosts` | `[]` | When non-empty, every `redirect_uri` presented at registration must match this list and the [accepted redirect URI rules](#accepted-redirect-uris), or the registration is rejected. An `https` URI matches an entry naming its host. An `http` URI to a loopback host matches an entry naming its host; any other `http` URI never matches. A URI of any other scheme, such as a private-use scheme (RFC 8252), matches an entry naming that scheme with a trailing colon: `io.element.android:` matches `io.element.android:/callback`. An entry without the colon names a host and a scheme alike. Matching ignores case. Empty imposes no restriction at registration and vouches for no client. A legacy SSO sign-in (one made through an identity provider, without next-gen auth) bound for a matching destination also returns there without a confirmation page. |
| `authentication.oidc.approved_redirect_hosts` | `[]` | Redirect targets the operator vouches for, matched by the rules of `oidc_registration_allowed_redirect_hosts`. A sign-in bound for a match skips the approval page, and a legacy SSO sign-in its confirmation page. Unlike `oidc_registration_allowed_redirect_hosts`, it places no limit on registration: clients it does not name still register, and their users still see the approval page. |
| `oidc_registration_require_client_uri` | `false` | Refuse a registration that carries no `client_uri`, so every client is held to the host rules in [Accepted redirect URIs](#accepted-redirect-uris). When false, a client may omit it, and one that supplies it is still held to those rules. |
| `oidc_require_client_approval` | `true` | Show the user an approve/deny page naming the client before an authorization code is issued to a client the operator has not vetted. A client is vetted when its redirect URI matches `oidc_registration_allowed_redirect_hosts` or `authentication.oidc.approved_redirect_hosts`, by the rule the former describes. |

### Rate limiting

A throttle refuses requests from a client that sends too many too fast. Tuwunel
has two for the OIDC server, and both count by client IP address.

The first is yours to configure, and it is off by default. It covers the
authorize, token, registration, and sign-in endpoints. Here the sign-in
endpoints are the ones that submit the built-in login page, send the browser to
a provider chosen there, and receive the answer from the
[approval page](#approving-an-unvetted-client).

To turn it on, set both options below above `0` under `[global]`.

| Option | Default | Description |
|---|---|---|
| `oidc_rc_per_second` | `0` | Token-bucket refill rate in requests per second. `0` disables the throttle, preserving open access. |
| `oidc_rc_burst_count` | `0` | Burst depth: how many requests one IP may make before the refill rate governs. `0` also disables the throttle. Ignored while `oidc_rc_per_second` is `0`. |

Many users can share one IP address, for example behind a home or office router
(NAT). A rate low enough to slow someone guessing passwords can also throttle
all of those legitimate users. If you enable the throttle, size the burst with
them in mind.

The second throttle covers the device authorization, verification and consent
endpoints of the [device grant](#device-authorization-grant-rfc-8628). It is
always on and has no option. One client IP may make 60 requests at once, then
one a second. A request over that limit is refused with HTTP `429`, and the
`Retry-After` header says how long to wait.

Submitting the form of the built-in login page counts against both throttles.
Choosing a provider on that page, and a device that polls for its tokens, count
against the first one only.

## Dynamic client registration

Matrix clients that support next-gen auth register themselves with Tuwunel
before starting the authorization flow, using RFC 7591 at
`POST /_tuwunel/oidc/registration`. By default no pre-configuration of clients
is required: any client that supports dynamic registration can authenticate.

To bound which clients may register, use
`oidc_registration_allowed_redirect_hosts`. It refuses a registration naming any
`redirect_uri` you do not list, and ordinary Matrix clients keep working so long
as they appear in it. List a web client by host and a mobile client by its
private-use scheme with a trailing colon, so a deployment serving Element X on
both platforms reads:

```toml
oidc_registration_allowed_redirect_hosts = ["element.io", "io.element.android:"]
```

An entry that ends in a colon names a URI scheme and nothing else. It matches
that scheme with or without an authority, so an `element:` entry covers a
legacy SSO destination such as `element://connect`. Registration still applies
the [accepted redirect URI rules](#accepted-redirect-uris), so
`io.element.android:` admits a client registering
`io.element.android:/callback`.

An entry without the colon names a host and a scheme alike. `io.element.android`
alone also trusts an `https` site of that name, which belongs to whoever owns
that domain, and `element.io` also names a URI scheme of that spelling. Add the
colon to every scheme entry.

The list checks only the redirect URIs a client registers. A client that
registers none, because it signs in through the device grant alone, is not
turned away by it. Such a client cannot use the authorization-code flow, and
each of its sign-ins asks for the user's approval on the consent page, which
neither `oidc_registration_allowed_redirect_hosts` nor
`authentication.oidc.approved_redirect_hosts` waives.

### Accepted redirect URIs

Registration applies the redirect URI rules of the Matrix specification
(MSC2966, after RFC 8252 §7), which tie each `redirect_uri` to the host of the
client's `client_uri`. The binding keeps the website a client names consistent
with where it receives the sign-in. A request that breaks a rule is refused
with HTTP 400 and an `invalid_redirect_uri` or `invalid_client_metadata` error
whose description names the rule.

No `redirect_uri` may carry a fragment. Beyond that, what a client may register
depends on its `application_type`:

| `application_type` | Redirect URI | Rule |
|---|---|---|
| `web` (or absent) | `https` | No userinfo; the host is the `client_uri` host or a subdomain of it. |
| `native` | Claimed `https` (a universal or app link) | The same rule as `web`. |
| `native` | `http` on the loopback interface | The host is `localhost`, an IPv4 loopback address such as `127.0.0.1`, or `[::1]`. No port is registered, and any port is accepted at sign-in. |
| `native` | Private-use scheme | No authority (`com.example.app:/callback`, not `com.example.app://callback`), and the scheme begins with the `client_uri` host in reverse-DNS order (`com.example` or `com.example.app` for `https://example.com`). |

`client_uri` is optional unless `oidc_registration_require_client_uri` is set.
When present it must be an `https` URL with a host and no userinfo, and
`logo_uri`, `tos_uri` and `policy_uri` must sit on its host or a subdomain, as
redirects do. A client that sends no `client_uri` has no host to share, so its
`https` redirects may name any host and any private-use scheme containing a dot
is accepted; the approval page then shows the redirect target as the client's
website.

A web client served from your own domain registers that domain as its
`client_uri`. One that keeps its vendor's homepage there while redirecting to
your domain is refused with `redirect_uri host must share the client_uri host`,
whichever `application_type` it sends. Configure the client with its own
origin: for FluffyChat Web, set `website`, `logoUrl`, `tos` and `privacyPolicy`
in its `config.json` to URLs on the domain serving it.

### Approving an unvetted client

Open registration means anyone can register a client pointing at a redirect
target they control, then send one of your users an authorization link for it.
Nothing in the registration rules can tell that client apart from a legitimate
one: they only require a client's own metadata to be self-consistent, and an
attacker's metadata describes an attacker's domain consistently.

So by default Tuwunel asks. When the redirect target of a sign-in is not vetted,
the user sees a page naming the client, its website, and where the sign-in is
about to be handed, with Continue and Cancel buttons. Tuwunel creates the
authorization code only on Continue. Cancel shows a "Sign-in cancelled" page,
with a link that takes the refusal back to the application.

A client counts as vetted when its redirect URI matches
`oidc_registration_allowed_redirect_hosts` or
`authentication.oidc.approved_redirect_hosts`. An initial access token (see
[Closing registration entirely](#closing-registration-entirely)) deliberately
does not vet anything. Closing registration says nothing about the clients that
were already registered when you closed it.

To remove the extra step, list the clients you serve. Which list to use depends
on whether registration stays open:

- If your server serves only the clients you list, use
  `oidc_registration_allowed_redirect_hosts`. It turns away every client whose
  redirect URI it does not name.
- If your server stays open to every Matrix client, use
  `authentication.oidc.approved_redirect_hosts`. It places no limit on
  registration.

> [!WARNING]
> An entry in either list vouches for more than it may appear to. A scheme entry
> covers any app on the device that claims that scheme (RFC 8252 §8.6). A host
> entry covers every path and port on that exact host, an open redirector or a
> page of user content included, but none of its subdomains. Listing the
> server's own host vouches for everything served there, so list it only when no
> path on it serves content that untrusted users can script or redirects to an
> address taken from the request. See the warning under
> [Protocol flow reference](providers.md#protocol-flow-reference).

For example, a server that stays open and serves Element Web on its own host,
`matrix.example.com`, sets:

```toml
[global.authentication.oidc]
approved_redirect_hosts = ["matrix.example.com"]
```

Users of Element Web on that host then sign in with no extra step. Registration
stays open, and every sign-in whose redirect URI matches neither list shows the
prompt, each time, as Matrix Authentication Service does for every
authorization-code sign-in.

The user has `login_token_ttl` to answer the prompt, two minutes by default.
Someone who leaves the page open longer has to start the sign-in again. Raise
the setting on a server that shows the prompt routinely.

> [!WARNING]
> Set `oidc_require_client_approval` to `false` only if you accept that any
> registered client can be handed a user's authorization code on a single click.
> Tuwunel logs a warning naming the option at startup and on every configuration
> reload while it is disabled.

### Closing registration entirely

`oidc_registration_access_token` is a stricter control that carries a cost worth
understanding before you enable it. RFC 7591 §3 makes the initial access token
optional and asks the registration endpoint to allow requests that carry none,
and MSC2966 defines no such token, so no current Matrix client sends the
`Authorization` header this gate checks. Set it only where every OAuth client is
registered out of band by something you operate, and expect ordinary client
logins to stop working.

While it is set, Tuwunel logs a warning naming the option at startup and on
every configuration reload, and a client that tries to register is refused with
`M_FORBIDDEN: A valid initial access token is required; this server has
oidc_registration_access_token set`. Element X surfaces that as a failure to get
an OAuth URL and never reaches the login page. Check the environment as well as
the configuration file, since the same option is set by
`TUWUNEL_OIDC_REGISTRATION_ACCESS_TOKEN` and by its `CONDUWUIT_` and `CONDUIT_`
legacy equivalents. `!admin server show-config` masks the value, so the startup
warning is what tells you the option is set.

## Account management

Tuwunel serves a built-in account-management page at `/_tuwunel/oidc/account`
for users authenticated through the OIDC server. From it a user can:

- View their active OIDC sessions and see which client and identity provider
  each belongs to
- Sort their sessions by name, device ID, IP address, or last activity
- End individual sessions, or select several and end them together
- Edit their profile

To end several sessions together, confirm your selection within
`login_token_ttl` (two minutes by default) of signing in to the
account-management page. If that time has passed, sign in again and select the
sessions again.

The page URL is advertised to clients as `account_management_uri` in the
authorization server metadata (MSC4191).

## Cross-signing protection

Devices created through the OIDC server are tracked as OIDC devices, whether the
user signed in through an identity provider or on the built-in login page.

When such a device tries to reset cross-signing keys (the user's identity in
encrypted chats), Tuwunel sends the user to the account management page
(MSC4312). There the user signs in again, by password or through a provider, and
approves the reset. The approval lasts ten minutes and covers all of the
account's OIDC devices. Whoever holds only an access token cannot approve a
reset, but could use one that the user has just approved.

A device that signed in on the built-in login page before Tuwunel tracked such
devices goes on asking for the account's password until it signs in again.

To stop selected accounts from resetting their keys until you allow it,
[protect their cross-signing keys](cross-signing-protection.md). The account
management page then refuses to approve a reset for them.

Administrators can see which devices are OIDC devices through the OAuth admin
query commands.

## Signing keys

On first startup Tuwunel generates and persists an ECDSA (`ES256`) signing key.
The public half is published at `/_tuwunel/oidc/jwks` and is used to verify the
ID tokens issued by the token endpoint. The key is kept across restarts, so the
JWKS URI is stable.

## Admin commands

OAuth sessions, provider associations, and revocations are managed from the
admin room. The `!admin query oauth` command family is documented alongside the
provider configuration on the [Identity Providers](providers.md#admin-commands)
page.
