# Legacy Authentication

By default, registration is disabled. You must explicitly enable it and choose
what conditions, if any, a prospective user must meet before an account is
created.

## Enabling registration

Set `allow_registration = true` to enable registration. On its own this is not
enough; you must also configure at least one of the following:

- A registration token (recommended)
- [Required email at registration](#requiring-email-at-registration), with an
  SMTP `connection_uri` set
- The open-registration confirmation flag (not recommended)

Password registration also needs `login_with_password` left at its default of
`true`. With it disabled, only identity providers can register new accounts.

### Token-based registration

A registration token acts as a shared secret that prospective users must
supply when creating an account. This is the recommended approach for private
or invite-only servers.

**Static token** — set a single token directly in the config:

```toml
allow_registration = true
registration_token = "o.uCtes4HPf0Vu~F20jQeeWE7"
```

Use 1 to 64 letters, digits and `.`, `_`, `~` or `-`. The specification allows no other
characters, so a client may refuse a token that has them; Tuwunel accepts it and warns at startup.

**File-based tokens** — read tokens from a file, one per line or separated by
whitespace. Useful for rotating tokens without restarting the server:

```toml
allow_registration = true
registration_token_file = "/etc/tuwunel/.reg_tokens"
```

Both options can be set at the same time; tokens from both are accepted.

**Admin-issued tokens** — generate short-lived or single-use tokens from the
admin room without touching the config file:

| Command | Description |
|---|---|
| `!admin token issue` | Issue a token with no restrictions. |
| `!admin token issue --once` | Issue a single-use token (shorthand for `--max-uses 1`). |
| `!admin token issue --max-uses <N>` | Issue a token that expires after N uses. |
| `!admin token issue --max-age <duration>` | Issue a token that expires after a duration (e.g. `30m`, `7d`). |
| `!admin token revoke <token>` | Revoke a token immediately. |
| `!admin token list` | List all active tokens. |

### Open registration

To allow anyone to register without a token, you must set an additional
confirmation flag that acknowledges the abuse risk:

```toml
allow_registration = true
yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse = true
```

This is not recommended for public-facing servers. Consider token-based
registration or SSO providers instead.

## Email verification

Tuwunel can check that a user controls an email address. It sends a single-use
confirmation link through your own SMTP relay, the mail server that delivers
outgoing messages for you. No external identity server is involved, and each
verified address belongs to one local account. Email is the only supported
medium, so phone numbers cannot be verified. Tuwunel uses verification to add
an address to an account and to reset a forgotten password. Users can also sign
in with a verified address in place of their user name, if their app offers it.
You can also [require email at registration](#requiring-email-at-registration).

Add your SMTP relay and sender mailbox to your configuration file. Also set
`well_known.client` to an address your users can open in a browser, because the
confirmation link is built from it:

```toml
[global.smtp]
connection_uri = "smtps://noreply%40example.com:password@mail.example.com:465"
sender = "Example <noreply@example.com>"

[global.well_known]
client = "https://matrix.example.com"
```

> [!IMPORTANT]
> Restart Tuwunel after you add or change `connection_uri` or `sender`. A
> configuration reload that changes either one is refused, and nothing else in
> that reload applies.

| Option | Default | Description |
|---|---|---|
| `connection_uri` | (unset) | Connection URL for the outbound SMTP relay. Setting it turns email verification on. |
| `sender` | (unset) | The mailbox verification messages are sent from. Accepts a bare address or a display-name form (`Example <noreply@example.com>`). Required whenever `connection_uri` is set. |

Email verification is off by default, and Tuwunel sends no mail until
`connection_uri` is set. While it is off, a client's request to verify an email
is rejected with `M_THREEPID_DENIED`.

Put the relay's host and your login inside `connection_uri`, as in
`smtps://user:pass@host:port`. The user name and password are URL-encoded, so
write an `@` in the user name as `%40`. The form of the URL decides how the
connection is encrypted:

| URL form | Default port | Encryption |
|---|---|---|
| `smtps://` | 465 | Implicit TLS |
| `smtp://` with `?tls=required`, as in `smtp://user:pass@host:587?tls=required` | 587 | STARTTLS |
| bare `smtp://` | 25 | None |

> [!WARNING]
> A bare `smtp://` URL is never encrypted. Use it only for a relay on the same
> host. Relays that require TLS refuse to log in over it, and others may receive
> your password in the clear. Tuwunel warns at startup when a bare `smtp://` URL
> carries a password.

Verification requests are limited per client address and per email address to
five at once, then one every five seconds. Opening the emailed link also counts
against the client address. As with the login rate limits, IPv6 addresses in the
same /64 share one client-address allowance.

The client address comes from `http.ip_source`, as it does for the
[login rate limits](#login-rate-limits). Without that setting, Tuwunel uses the
TCP peer address. A reverse proxy connecting over loopback, or any client of
the Unix socket, is then limited only per email address. Every user behind a
proxy that connects from another address shares one client-address allowance.
This includes a proxy on another host or in a container on a bridge network.
When the selected forwarding header is missing, the request is refused.

## Requiring email at registration

These options gate registration on a verified email address. Both default to
off, and both require the email verification subsystem above to be configured.

| Option | Default | Description |
|---|---|---|
| `require_email_for_registration` | `false` | Require a verified email address to complete registration. When set, the registration flow does not finish until the user proves control of an email address. |
| `require_email_for_token_registration` | `false` | Require a verified email address when registering with a [registration token](#token-based-registration). When set, token-based registration also demands a verified email address. |

## Guest registration

Guest accounts are anonymous sessions that some clients (e.g. Element) create
automatically before a user logs in. Guest registration is separate from
normal registration and is disabled by default.

| Option | Default | Description |
|---|---|---|
| `allow_guest_registration` | `false` | Allow guest account creation. |
| `log_guest_registrations` | `false` | Log each guest registration to the admin room. May be noisy on public servers. |
| `allow_guests_auto_join_rooms` | `false` | Allow guest users to auto-join rooms listed in `auto_join_rooms`. |

## Login options

These options control which login methods are accepted regardless of how
accounts were created.

| Option | Default | Description |
|---|---|---|
| `login_with_password` | `true` | Accept username and password login. Set to `false` to enforce SSO-only login; password registration is then refused too, and so are password changes and resets by the users themselves, while identity providers can still register new accounts. |
| `login_via_token` | `true` | Accept `m.login.token` login tokens. Legacy SSO completes with such a token, so with this disabled clients are no longer offered SSO at `/login` either. Sign-in through [OAuth](oidc-server.md) is unaffected. |
| `login_via_existing_session` | `true` | Allow an authenticated session to mint a login token that a second client can use to log in. Requires interactive re-authentication. Disable if you want to prevent clients from spawning additional sessions this way. |
| `authentication.password_min_length` | `8` | Fewest characters in a password that a person chooses when registering, or when changing or resetting their own. A shorter one is refused. Existing passwords, and those an administrator sets, are not checked. Set to `0` to accept any length. |

## Login rate limits

Tuwunel limits password attempts to slow down guessing. Each limit is a budget
of tokens that refills over time. A refused attempt gets `M_LIMIT_EXCEEDED`,
with the time to wait in the `Retry-After` header (in seconds) and in
`retry_after_ms` (in milliseconds). The built-in OIDC login page shows the
refusal as a message on the page, with the same `Retry-After` header. Existing
sessions and non-password login methods (`m.login.token`, SSO and JWT) are
unaffected.

Password sign-in has three limits:

| Limit | What it counts | Default allowance |
|---|---|---|
| `failed` | Wrong passwords, for each pair of account and client address | 3 at once, then about one every six seconds |
| `address` | All password attempts from one client address, across accounts | 20 at once, then one per second |
| `account` | Successful sign-ins to one account, from any address | 5 at once, then about one every five and a half minutes |

Each limit has its own config section, shown here with its defaults:

```toml
[global.rate_limiting.login.failed]
per_second = 0.17
burst_count = 3

[global.rate_limiting.login.account]
per_second = 0.003
burst_count = 5

[global.rate_limiting.login.address]
per_second = 1.0
burst_count = 20
```

Setting either `burst_count` or `per_second` to `0` disables that limit. A
configuration reload applies changes to these values.

### How each limit counts

The `failed` limit reserves a token before the password is checked. A correct
password returns the token. Any attempt whose password does not verify keeps
it, including one for an unknown account or an account with no password. Once
the budget is exhausted, that account and address pair is refused until a token
refills, even with the correct password. Attempts from another address still
have their own allowance. Concurrent attempts each reserve a token, so they
cannot bypass the limit.

The `address` limit is charged before verification, and a successful attempt
does not return the token. It bounds password spraying (trying one password
against many accounts) and the work of checking passwords.

Only a verified password consumes the `account` budget. Wrong guesses never
consume it, but an account that has signed in too often is refused even with
the correct password.

Separate budgets for each address stop guesses from one address from using up
an account's allowance at another. It also means guesses spread over many
addresses have separate `failed` budgets.

A sign-in by email address counts against the account the address belongs to. An
address that belongs to nobody gets the same answers and limits as an unknown
user name.

The public `/login` endpoint and the built-in OIDC login page share the
`failed` and `address` budgets. Password re-entry for sensitive actions (UIAA)
has its own `failed` and `address` budgets with the same settings, so public
login attempts cannot exhaust its allowance. The `account` limit does not apply
to UIAA. Unlike sign-in, re-entry returns the `failed` token when there is no
password to check, meaning no local password and no LDAP account to bind.

LDAP sign-ins at `/login` count against all three limits like any other
password sign-in. Each attempt takes its `failed` token before Tuwunel contacts
the directory. If the directory does not find the name, Tuwunel checks the
local password instead, and that check uses the same token, so the attempt
counts once.

### Client addresses and reverse proxies

If you run Tuwunel behind a reverse proxy, do all of these:

1. Under `[global.http]` in your configuration file, set `ip_source` to match
   the header your proxy controls. [Client IP source](../deploying/generic.md#client-ip-source)
   lists the value for common proxies.
2. Restrict access to Tuwunel to trusted proxies, so clients cannot connect to
   it directly.
3. Have the proxy replace that forwarding header with a verified address. Do
   not accept client-supplied forwarding headers unchanged.
4. Restart Tuwunel. A configuration reload cannot change `ip_source`.

This also applies the `address` limit behind a local proxy or the Unix socket.

By default the address comes from the socket peer, the machine or process that
connects to Tuwunel. A loopback peer, such as a reverse proxy connecting over
loopback or any client of the Unix socket, stands for every client behind it.
Its attempts are not limited per address and keep only the `failed` and
`account` limits. At startup and on reload, a warning says when a Unix socket
or loopback listener is not limited per client address. A proxy that connects
from a non-loopback address, including a container on a bridge network, gives
all its users one address and allowance unless you set it up as above.

Once `http.ip_source` is set, password login and password UIAA require the
selected source even for loopback peers and peers listed in
`http.ip_source_trusted_subnets`, which skip it for other requests. A missing
or invalid selected source refuses authentication.

IPv4 addresses have individual budgets. IPv4-mapped IPv6 addresses use their
IPv4 identity, and other IPv6 addresses share budgets within each /64. Clients
sharing a NAT address also share its `address` budget. Users who share an
address or IPv6 /64 can affect one another.

### When a limit's memory is full

Tuwunel keeps the budgets in memory, and a restart resets them. Each table of
budgets holds at most 65536 entries. Fully refilled entries can be removed to
make room, and entries still limiting are retained. When a `failed` or
`address` table is full, Tuwunel admits untracked pairs and addresses until
room frees up, while existing entries stay limited. When the `account` table is
full, Tuwunel refuses untracked accounts. A full table logs a warning.

## Token and session lifetimes

| Option | Default | Description |
|---|---|---|
| `login_token_ttl` | `120000` | Lifetime of `m.login.token` tokens in milliseconds (default: 2 minutes). |
| `access_token_ttl` | `604800` | Lifetime of access tokens in seconds for clients that support refresh tokens. After expiry the client is soft-logged-out until it refreshes. [`jwt.expire_access_token`](jwt.md#session-lifetime) applies it to JWT logins too (default: 7 days). |
| `openid_token_ttl` | `3600` | Lifetime of OpenID 1.0 tokens in seconds. These are used for Matrix account integrations such as Vector Integrations in Element, **not** for OIDC/OpenID Connect logins (default: 1 hour). |

## Emergency password

If you can no longer use your admin room, the emergency password lets you log
in to the server bot account. By default that account is
`@conduit:<server_name>`.

Add this line under `[global]` in your configuration file, with a long password
you choose. Then restart the server, log in to the account from a web client
with that password, and invite yourself back to the admin room.

```toml
emergency_password = "<a long password you generate>"
```

Tuwunel does not start if the value is empty, is `*`, or is the example password
shown in `tuwunel-example.toml`. While LDAP is enabled, Tuwunel ignores this
option and logs a warning.

> [!IMPORTANT]
> Once you have regained access, remove this option and restart the server. The
> restart logs out every session of the bot account. A configuration reload does
> not.

See the [troubleshooting guide](../troubleshooting.md) for other recovery
methods.
