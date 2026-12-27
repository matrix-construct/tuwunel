# Identity Providers

Tuwunel can delegate login to external OAuth/OIDC identity providers. Each
configured provider appears as an option on the client's login page. Users are
redirected to the provider to authenticate, then returned to Tuwunel which
maps their identity to a Matrix account.

The same providers serve two login paths. Legacy clients use them directly
through the `m.login.sso` flow. Next-generation clients reach them indirectly:
Tuwunel's built-in [OIDC Authorization Server](oidc-server.md) is what those
clients authenticate against, and it in turn redirects the user to a provider
configured here to perform the actual login. A working next-gen setup therefore
needs at least one provider on this page plus the issuer URL described on the
OIDC server page.

### Provider guides

- [Authelia](providers/authelia.md)
- [Authentik](providers/authentik.md)
- [Keycloak](providers/keycloak.md)
- [Matrix Authentication Service (MAS)](providers/mas.md)
- _Please contribute documentation for yours here!_

## Configuring Tuwunel

Each provider is a `[[global.identity_provider]]` table in your configuration
file. Multiple providers can be configured by repeating the table header. Container users
please refer to the section on [environment variables](#configuring-via-environment-variables) instead.

### Required fields

| Field | Description |
|---|---|
| `brand` | Brand name of the provider: `Apple`, `Facebook`, `GitHub`, `GitLab`, `Google`, `Keycloak`, `MAS`, `Twitter`, or any custom string. Case-insensitive. Known brands get built-in defaults and workarounds. |
| `client_id` | The OAuth application ID issued by the provider. This becomes the provider's unique ID within Tuwunel and **must never change**: Tuwunel associates stored identities to it. Clients see it as the provider's ID, or a digest of it if it holds characters other than `0-9 a-z A-Z . _ ~ -` or is longer than 255 characters. |

### Authentication

| Field | Default | Description |
|---|---|---|
| `client_secret` | none | OAuth client secret issued by the provider. |
| `client_secret_file` | none | Path to a file containing the client secret. Ignored when `client_secret` is also set. Example: `/etc/tuwunel/.github_secret` |

### Discovery

| Field | Default | Description |
|---|---|---|
| `issuer_url` | brand default | Provider's OIDC issuer URL. Pre-supplied for GitHub, GitLab, and Google. Required for every other provider. Must match exactly what the provider expects and **must never change**. |
| `base_path` | none | Extra path after `issuer_url` leading to the `.well-known` directory. Set it if discovery does not find the document directly under `issuer_url`. End it with `/`. A path that starts with `/` replaces any path in `issuer_url`. |
| `discovery_url` | none | Fully overrides the `.well-known/openid-configuration` location. For developers or non-standard providers. |
| `discovery` | `true` | Whether to perform OIDC discovery at all. When `false`, each endpoint comes from its URL override, or else from its default, which for most endpoints is a path under `issuer_url`. |

### Callback

The callback URL is where the provider returns the browser after sign-in.

> [!WARNING]
> If `callback_url` is unset and `well_known.client` is set, Tuwunel derives
> the new URL from `well_known.client`, and nothing warns at startup. Before
> upgrading, register the new URL with the provider (most providers accept
> several), or set `callback_url` to the old URL. Otherwise sign-in through
> that provider fails on the provider's page.

1. Your reverse proxy must forward `/_tuwunel/` to Tuwunel.
2. Register `https://<your-matrix-server>/_tuwunel/sso/callback/<client_id>`
   as the callback URL in the provider's OAuth application settings. Replace
   `<your-matrix-server>` with your Matrix server's public hostname and
   `<client_id>` with this provider's configured `client_id`.
3. Set `callback_url` in the provider's `[[global.identity_provider]]` table
   to exactly the same URL.
4. [Reload the configuration](../deploying/configuration-reload.md) or restart
   Tuwunel.

The legacy path `/_matrix/client/unstable/login/sso/callback/<client_id>`
keeps working until `3.0` in either of these cases:

- `callback_url` names the legacy path.
- Neither `callback_url` nor `well_known.client` is set. The provider returns
  users to the URL registered with it.

Tuwunel logs a warning at startup in both cases. Follow the steps above to
switch to the new URL.

> [!IMPORTANT]
> If you change your settings so that either case applies, restart Tuwunel.
> It adds the legacy path only at startup, when some provider needs it then, so
> a reload may not be enough. A reload applies other changes to `callback_url`.

### Login behavior

| Field | Default | Description |
|---|---|---|
| `default` | `false` | Set to `true` to make this the provider that `/_matrix/client/v3/login/sso/redirect` (the endpoint without a provider ID) sends users to. If exactly one provider is configured it is implicitly the default. With several and none marked, that endpoint shows a page where the user chooses one, with the exceptions under [Multiple providers](#multiple-providers). |
| `name` | `brand` | Display name shown on the login page. Useful when multiple providers share the same brand. |
| `icon` | *(none)* | `mxc://` address of the provider's icon. An address in another form is not sent to clients. |
| `scope` | `openid email profile`; MAS: `openid` | List of OAuth scopes to request. An empty array uses the default shown here. Users can further restrict scopes during authorization. |
| `forward_action_prompt` | `false` | Open this provider's sign-up screen when a client asks to register. Tuwunel turns `action=register` on the SSO redirect endpoints into the OpenID Connect `prompt=create` parameter and leaves `action=login` unforwarded. It also forwards `prompt=create` from a client of the [OIDC server](oidc-server.md), in the cases under [Registration hints](#registration-hints-for-oauth-aware-clients). Only enable it for providers that support the OIDC `prompt=create` ("Initiating User Registration") extension. |

**(Experimental)** Multiple providers can share `default = true`. All must
authorize successfully in sequence.

#### Provider selection for re-authentication

When a user must sign in again through single sign-on (SSO), Tuwunel uses the
provider recorded for their device. If the device has no recorded provider
and the account is an SSO account on a server with exactly one provider,
Tuwunel uses that provider.

If neither case applies, Tuwunel checks which providers are linked to the
account. A sign-in creates a link once the provider authenticates the user
and Tuwunel stores the identity the provider returns. A sign-in still waiting
at the provider does not create a link.

Tuwunel first looks for links that match a configured provider's `client_id`.
Some older links identify the provider by `brand`. Tuwunel considers those
links only if it finds no `client_id` match, and a brand matches only if
exactly one configured provider uses it.

If the default provider is among the matches, Tuwunel uses it. Otherwise,
it uses the first matching provider in [provider order](#multiple-providers).

### User ID mapping

| Field | Default | Description |
|---|---|---|
| `userid_claims` | all | Claims Tuwunel may use to compute the Matrix localpart. It tries them in a [fixed order](#how-tuwunel-derives-matrix-user-ids-from-claims), whatever their order in this list. When empty, Tuwunel avoids generated IDs where possible. The special value `"unique"` forces generated IDs exclusively. The claim `"sub"` takes precedence over all others when listed. |
| `trusted` | `false` | Lets a claim name an existing account: where Tuwunel otherwise skips a claim naming an existing user, a trusted provider grants access to that account. Claims are still tried in their fixed order, so an earlier claim naming an available username registers a new account instead. It never matches a username that `registration.forbidden_usernames` matches or that an appservice reserves as its sender user or within its exclusive user namespace. **Only set this for providers you self-host and fully control. Never use with public providers (GitHub, GitLab, Google, etc.); it enables account takeover.** For migrated databases, prefer durable bulk adoption or individual association to temporarily enabling this option. A trusted provider's `email` claim is also bound to a new account when it sends no `email_verified` claim, and it names an existing account only when the provider does not report the address unverified. |
| `unique_id_fallbacks` | `true` | When no claim is accepted, create the account at a localpart derived from the provider identity, the same one on every sign-in. Set to `false` on private servers where such usernames are undesirable; a misconfiguration then produces an error instead. |
| `registration` | `true` | Whether this provider can create new Matrix accounts. Set to `false` to restrict the provider to existing users only. |

A new account takes its display name from the `name` claim and its avatar from
`avatar_url` or `picture`, and later sign-ins refresh both (see
[Profile refresh](#profile-refresh)). The `email` claim becomes the account's
email address when the provider sends a true `email_verified` claim (a boolean,
or the string `"true"` in any letter case), or when the provider is `trusted`
and sends no `email_verified` claim or a `null` one. Any other `email_verified`
value counts as unverified. An address another account already holds stays
with that account.

### Profile refresh

To choose how sign-in updates an existing account's display name and avatar,
set each field separately in the provider's `[[global.identity_provider]]`
table in your configuration file.

| Field | Default | Claim (value the provider sends) |
|---|---|---|
| `update_displayname` | `"if_matching"` | `name` |
| `update_avatar` | `"if_matching"` | `avatar_url` or `picture` |

Both fields accept the same values.

| Value | What happens at sign-in |
|---|---|
| `"if_matching"` | Tuwunel updates the field if it still holds the last value the account and provider agreed on. A user or admin edit stays in place, even if the user removed the avatar. Updates resume when the field matches the provider again. |
| `"always"` | Tuwunel replaces even a user or admin edit with the provider's value. |
| `"never"` | Tuwunel leaves the field alone after registration. |

A refresh never clears a field. If the provider omits `name` or sends a blank
name, the display name stays as it is. If Tuwunel can't fetch a picture, the
avatar stays as it is.

As at registration, Tuwunel shortens names longer than `256` characters.
It adds a space and `registration.displayname_suffix` only if both fit within
that limit.

Tuwunel compares pictures by their bytes. An unchanged picture causes no
avatar write or room member event. If the bytes change on every download,
set `update_avatar = "never"` or each sign-in imports a new avatar.

To stop users from changing their name or avatar in a client, turn off
`profile.enable_set_displayname` or `profile.enable_set_avatar_url`,
respectively. Sign-in still refreshes those fields. Under `"if_matching"`,
turning off client edits leaves existing differences in place.

#### Where Tuwunel fetches pictures from

If a picture fails to load, check its URL. A picture shares the provider's
origin if its scheme, host and port match those of the provider's issuer,
token, userinfo, revocation or introspection endpoint.

Tuwunel fetches pictures on those origins without checking
`network.http.ip_range_denylist`. It follows redirects on the same origin.
If a redirect leaves that origin, the destination must pass the denylist
check. The same check applies to pictures hosted elsewhere, so Tuwunel
refuses pictures on another private host if the denylist blocks its address.

The entire download, including redirects, must finish within `10` seconds.
The response body must be nonempty and no larger than `http.max_request_size`.
Tuwunel checks the `Content-Type` header for `image/` followed by a subtype,
regardless of case. It doesn't check whether the bytes form a valid image.

#### Limits of the refresh

Only a new sign-in refreshes the profile. Using a refresh token to keep a
session open leaves the old values in place. To change them immediately,
use the Synapse admin API (`PUT /_synapse/admin/v2/users/{user_id}`).

A suspended account can still sign in, but sign-in leaves its name and avatar
as they are, whatever `update_displayname` and `update_avatar` say. The first
sign-in after the suspension is lifted follows those settings again.

If you set `registration.displayname_suffix`, a name you send through that
API should include the suffix when it fits. Omitting it changes the name
Tuwunel compares. Under `"if_matching"`, updates stop until the names match
again. Under `"always"`, Tuwunel restores the suffix at the next sign-in
if the provider sends a name with room for it.

Tuwunel keeps a separate record of the last matching name and avatar for
each identity linked to the account. An identity pairs the issuer with the
subject (`sub`, the provider's identifier for the user). Tuwunel uses
`issuer_url` as the issuer, except for GitHub, where it always uses
`https://github.com/`. Two `[[global.identity_provider]]` tables that use
the same issuer share a record for the same subject.

Under `"if_matching"`, a second identity that supplies a different name
leaves the first identity's name in place. If both use `"always"`, the
most recent sign-in wins.

If an admin, a trusted claim or adoption from a migrated database links
an existing account to a provider, `"if_matching"` preserves the account's
name and avatar. Each field starts following the provider when it first
matches the provider's value.

There's one exception. If the last sign-in through that provider predates
these records, Tuwunel uses the claims from that sign-in as its starting
point. An account without an avatar takes the provider's picture. This
also applies to linked or adopted accounts that signed in that way.
Tuwunel can't distinguish them from accounts the provider registered.

### URL overrides

These override endpoints that are normally discovered automatically. Only use
them for non-standard or undiscoverable providers.

| Field | Description |
|---|---|
| `authorization_url` | Override the authorization endpoint. |
| `token_url` | Override the token endpoint. |
| `revocation_url` | Override the token revocation endpoint. |
| `introspection_url` | Override the token introspection endpoint. |
| `userinfo_url` | Override the userinfo endpoint. |

### Session

Set these fields in the provider's `[[global.identity_provider]]` table.

| Field | Default | Description |
|---|---|---|
| `grant_session_duration` | `300` | Seconds the authorization session stays valid before expiring (default: 5 minutes). |
| `check_cookie` | `true` | Verify the redirect cookie during the callback for CSRF protection. Disable only if a reverse proxy strips cookies. |
| `check_id_token` | `true` | Check the subject, issue time, issuer, audience, authorized party, expiry and nonce of the ID token the provider returns at sign-in. Disable only for a provider whose ID token does not conform. |

> [!WARNING]
> Give the provider's URLs as `https`. The ID token check does not verify the
> token's signature and relies on TLS to the provider. Over plain HTTP, anyone
> able to alter the connection can forge a sign-in. Tuwunel logs a warning for
> each provider URL that uses `http`.


## Configuring via environment variables

For container deployments (Docker Compose, Podman, Kubernetes) where mounting a
configuration file is inconvenient, every provider field can be set via
environment variables instead.

The variable name is built from three parts joined by `__` (double underscore):

```
TUWUNEL_IDENTITY_PROVIDER__<index>__<FIELD>
```

- `TUWUNEL_IDENTITY_PROVIDER` is the fixed prefix that maps to the
  `[[global.identity_provider]]` table array.
- `<index>` is an arbitrary string (such as `0`, `1`, `2`) that groups
  variables belonging to the same provider. All variables sharing the same
  index are treated as a single `[[global.identity_provider]]` entry. Indexes
  are sorted lexicographically, so numeric indexes give a predictable order.
- `<FIELD>` is the field name from the tables above, uppercased.

Multiple providers are expressed by using different indexes:

```env
# First provider — GitHub
TUWUNEL_IDENTITY_PROVIDER__0__BRAND="github"
TUWUNEL_IDENTITY_PROVIDER__0__CLIENT_ID="Ov23liYourGitHubClientId"
TUWUNEL_IDENTITY_PROVIDER__0__CLIENT_SECRET="your_github_secret"
TUWUNEL_IDENTITY_PROVIDER__0__CALLBACK_URL="https://matrix.example.com/_tuwunel/sso/callback/Ov23liYourGitHubClientId"

# Second provider — Google (marked as default)
TUWUNEL_IDENTITY_PROVIDER__1__BRAND="google"
TUWUNEL_IDENTITY_PROVIDER__1__CLIENT_ID="123456789-abc.apps.googleusercontent.com"
TUWUNEL_IDENTITY_PROVIDER__1__CLIENT_SECRET="GOCSPX-your_secret"
TUWUNEL_IDENTITY_PROVIDER__1__CALLBACK_URL="https://matrix.example.com/_tuwunel/sso/callback/123456789-abc.apps.googleusercontent.com"
TUWUNEL_IDENTITY_PROVIDER__1__DEFAULT="true"
```

Every field listed in the tables above has a matching environment variable. For
example, `trusted = true` in TOML becomes
`TUWUNEL_IDENTITY_PROVIDER__0__TRUSTED="true"`.

## Example configurations

### GitHub

```toml
[[global.identity_provider]]
brand = "GitHub"
client_id = "Ov23liYourGitHubClientId"
client_secret = "your_github_client_secret"
callback_url = "https://matrix.example.com/_tuwunel/sso/callback/Ov23liYourGitHubClientId"
```

GitHub's `issuer_url` is pre-configured. `client_id` doubles as the provider ID
in the callback URL.

### Google

```toml
[[global.identity_provider]]
brand = "Google"
client_id = "123456789-abc.apps.googleusercontent.com"
client_secret = "GOCSPX-your_secret"
callback_url = "https://matrix.example.com/_tuwunel/sso/callback/123456789-abc.apps.googleusercontent.com"
```

### Self-hosted Keycloak

```toml
[[global.identity_provider]]
brand = "Keycloak"
client_id = "tuwunel"
client_secret = "your_keycloak_secret"
issuer_url = "https://sso.example.com/realms/myrealm"
callback_url = "https://matrix.example.com/_tuwunel/sso/callback/tuwunel"
trusted = true
```

With `trusted = true`, users whose Keycloak username matches an existing Matrix
localpart are granted access to that account. This does not apply when the
`registration.forbidden_usernames` setting matches that localpart or an
appservice reserves it. Only use `trusted` when you control the identity
provider.

### Matrix Authentication Service (MAS)

```toml
[[global.identity_provider]]
brand = "MAS"
client_id = "01J44Q10GR4AMTFZEEF936DTCM"
client_secret = "<client_secret>"
issuer_url = "https://auth.example.com"
callback_url = "https://matrix.example.com/_tuwunel/sso/callback/01J44Q10GR4AMTFZEEF936DTCM"
```

MAS attaches as an upstream provider; Tuwunel remains its own next-generation
auth issuer. See the [MAS guide](providers/mas.md) for the full topology, the
client registration on the MAS side, and why `authorization_url` must stay
unset.

## Common setup patterns

### Linking existing users to an identity provider

When SSO is added to a server that already has password-based accounts, the
central question is: how does Tuwunel know which provider identity belongs to
which existing Matrix account?

The most direct approach is to set `trusted = true` and list `"sub"` in
`userid_claims`. The `sub` claim is the stable, globally unique user
identifier that every OIDC provider is required to maintain. Listing it in
`userid_claims` tells Tuwunel to use it as the authoritative match key.
Marking the provider as trusted then inverts Tuwunel's normal logic: instead
of registering a new account when it finds no existing match, it looks for an
existing Matrix account whose localpart equals the `sub` value and grants
access to it. Logging in through the provider then picks up the user's
existing account. A localpart an appservice reserves is
never matched this way, though an identity already linked to such an account
still signs in to it:

```toml
[[global.identity_provider]]
brand = "Keycloak"
client_id = "tuwunel"
# ...
trusted = true
userid_claims = ["sub"]
```

For this to work, the `sub` value the provider returns for each user must
match that user's Matrix localpart exactly. If your provider allows you to
set `sub` to an arbitrary value, aligning it with the Matrix localpart is
the cleanest path. If it does not (for example, if `sub` is an opaque UUID),
you can use a different claim (such as `preferred_username`) as the match
key, or pre-register the link with the admin command described below.

Trust decides only how a provider identity is matched to an account the first
time it signs in. An identity that has signed in before stays linked to the
account it reached, whatever `trusted` or `userid_claims` say later; see
[Moving a provider identity to another account](#moving-a-provider-identity-to-another-account).

**Only ever set `trusted = true` for identity providers you self-host and
fully control.** In trusted mode, anyone who can present a matching provider
identity gains access to the corresponding Matrix account. Public providers
such as GitHub and Google must never be trusted.

#### Admin-approved association for untrusted providers

When the provider is not trusted, such as a public service like GitHub or
Google where `trusted = true` would be unsafe, you can still link an existing
Matrix account to a specific provider identity by having an admin pre-approve
the connection before the user's next login.

The admin command registers a set of claims to watch for from that provider.
When the user next authenticates, Tuwunel checks the claims returned by the
provider against any pending approvals. An approval matches when every claim
in it equals what the provider returns. If exactly one approval matches and
the sign-in can use it, the accounts are linked and the approval is consumed,
unless that provider identity is already linked to an account.

```
!admin query oauth associate <provider_id> @alice:example.com --claim sub=550e8400-e29b-41d4-a716-446655440000
```

Specify whichever claims uniquely identify the user on that provider. `sub`
is the most reliable because every OIDC provider guarantees it is stable and
unique per user. An approval can name `sub`, `preferred_username`, `username`,
`nickname`, `name`, `given_name`, `family_name`, `email`, `avatar_url` and
`picture`. The command refuses any other claim, such as `email_verified` or
`login`, which no sign-in can match, before `--force` unlinks anything.

An approval that names an `email` claim works only when the provider vouches
for the address, by the same rule that decides whether a [new account takes
the address](#user-id-mapping). Without that, the sign-in is refused and the
approval stays. The value must equal what the provider sends, letter case
included. If your provider does not vouch for addresses, approve on `sub`
instead.

A new approval for the same user and provider replaces the earlier one. If a
run records no approval, the earlier one stays. That happens when the command
is refused, and when the identity its `sub` claim names is already linked to
that user.

A user can change some claims at the provider, such as `preferred_username`,
`username`, `nickname` and `name`. Do not use them as an approval's only
claims, because anyone who sets the same value at that provider can present
them.

An approval links one sign-in only. Once it is used, a later sign-in with the
same claims is treated like any other unlinked identity.

Tuwunel picks the account for a sign-in from the first of these that applies:

1. When providers authorize in sequence (several `default = true` providers,
   or `single_sso = true`), each provider after the first takes the account
   chosen before it. Its identity is then linked to that account, even if it
   was linked to another one. The sequence moves forward from the provider it
   started at, in [provider order](#multiple-providers).
2. An identity that is already linked keeps its account, even a deactivated
   one; see
   [Moving a provider identity to another account](#moving-a-provider-identity-to-another-account).
3. A pending approval that matches the sign-in.
4. Otherwise, the provider's claims, as described in
   [How Tuwunel derives Matrix user IDs from claims](#how-tuwunel-derives-matrix-user-ids-from-claims).

Pending approvals stay in place in the first two cases. They also stay when a
sign-in matches approvals for more than one account, or matches a single
approval that names an `email` claim the provider does not vouch for. Tuwunel
refuses both of those sign-ins with `M_FORBIDDEN`.

To withdraw a wrong approval, run
`!admin query oauth delete @user:example.com --force` for that account. This
also deletes all of that user's OAuth sessions and withdraws their pending
approvals at every provider.

**Pending approvals are held in memory, not the database.** An approval lapses
24 hours after the command is run, and a restart clears every approval. The
affected user must complete their login within that window, or the command
must be run again.

After a supported database migration, stored provider mappings can be adopted
in bulk from the source database. This one-time procedure has additional safety
requirements and must be completed before migrated users sign in. See
[Migrating Databases](migrating.md).

### Moving a provider identity to another account

Read this section if a user signed in through a provider and landed in the
wrong account, usually a new one. That happens when the first sign-in came
before the provider was trusted or before `userid_claims` was set, so Tuwunel
created an account instead of reaching the user's existing one.

The first sign-in links the provider identity to the account it reached. Every
later sign-in by that identity goes to the same account, unless it follows
another provider in a sequence (the first case in the
[account order](#admin-approved-association-for-untrusted-providers)).
Changing `trusted` or `userid_claims` does not move it, and neither does an
approval. Deactivating the account does not unlink the identity either. Its
sign-ins are refused with `M_USER_DEACTIVATED`, so a deactivated user cannot
sign straight back in. `!admin users reactivate` brings the account back with
its link, so to give the identity another account, move it instead.

#### Move the identity with an approval

Approve the account the identity should have, on the identity's `sub` claim,
with `--force`:

```
!admin query oauth associate <provider_id> @alice:example.com --claim sub=550e8400-e29b-41d4-a716-446655440000 --force
```

With `--force`, the command records the approval and then unlinks the identity
from the account it is linked to. The identity's next sign-in through
`<provider_id>` then reaches the approval, which links it to
`@alice:example.com`. If that sign-in follows another provider in a sequence,
the sequence picks the account first (see the
[account order](#admin-approved-association-for-untrusted-providers)).

An approval belongs to the provider it names, but a link belongs to the
provider's issuer. If several providers share an issuer, a sign-in through one
of the others cannot use this approval. It makes its own link, and that link
then decides sign-ins through `<provider_id>` too. Have the user sign in
through `<provider_id>`.

Without `--force`, the command names the account the identity is linked to,
says whether that account is deactivated, and changes nothing. If the identity
is already linked to `@alice:example.com`, the command says so and records
nothing, so an earlier approval for that account stays as it was.

To find the identity's `sub`, run `!admin query oauth show-user @old:example.com`
for the account it is linked to now. Each provider session that completed a
sign-in shows the `sub` it signed in with and its session ID. A session left by
an unfinished sign-in through a sequence of providers shows no `sub`, and has
no identity to move.

You can run `associate` without a `sub` claim, but it unlinks nothing, even
with `--force`. It reports the linked identities that presented those claims at
their last sign-in, with their `sub`. It also records an approval on those
claims, which any unlinked identity presenting them can use. Use `show-user`
instead.

#### Remove the link instead

You can remove the link and let the next sign-in be decided like a first one.

- `!admin query oauth delete <session_id> --force` removes the link that
  session ID names. Get the ID from `show-user`.
- `!admin query oauth delete @old:example.com --force` removes every provider
  link listed for the old account and withdraws its pending approvals.

An identity adopted from a migrated database is listed under its account only
after it has signed in. Remove such a link by the session ID that `associate`
names.

A first sign-in takes its account by the
[account order](#admin-approved-association-for-untrusted-providers): a sequence
of providers or a pending approval that matches it comes first, and otherwise
the provider's claims decide, as
[How Tuwunel derives Matrix user IDs from claims](#how-tuwunel-derives-matrix-user-ids-from-claims)
describes. A trusted provider whose claims name an existing account therefore
signs the identity in to that account, unless an approval for another account
matches the sign-in first.

> [!WARNING]
> Have the user sign in soon after either step. An approval lapses after 24
> hours and at a restart. An unlinked identity without an approval is matched by
> its claims like a new one, and under an untrusted provider that can link it
> back to the account it was first given.

### How Tuwunel derives Matrix user IDs from claims

When a user authenticates through a provider for the first time and no
existing account is linked, Tuwunel must compute a Matrix localpart from the
claims in the provider's userinfo response. It tries each of the following in
order, using the first claim that is present and yields a valid, available
username:

1. `preferred_username`
2. `username`
3. `nickname`
4. `login`
5. `email` — only the portion before the `@` is used

The `sub` claim is deliberately excluded from this default sequence because
it is typically an opaque identifier rather than a human-readable name. It is
only consulted when explicitly listed in `userid_claims`, where it always
takes precedence over every other claim regardless of list order.

A candidate is skipped, under a trusted provider too, when it is neither a
valid localpart nor a user ID on this server, when
`registration.forbidden_usernames` matches its localpart, or when an
appservice reserves it: the appservice's own sender user, or any user in its
exclusive user namespace. Otherwise a candidate naming no account is accepted
for a new account, and one naming an existing account is accepted only by a
trusted provider, which grants that account. The `email` candidate names an
existing account only when that provider does not report the address
unverified (`email_verified` false); otherwise it is skipped. It uses only the
part before the `@`, so an address at any domain names the same localpart:
unless the provider restricts which addresses its users can hold, set
`userid_claims` to a list that leaves out `email` (an empty list allows every
claim).

A provider of brand `appleoidc` reads its claims from the ID token, which
carries no names, so Tuwunel copies the address's localpart into
`preferred_username` and `username`, and those two name an existing account
only as `email` would. To keep the address out of such a provider's account
names, set a list that leaves out all three, such as `["sub"]`.

When no claim is accepted, Tuwunel falls back to a localpart derived from the
provider identity, the same one on every sign-in. That last candidate is
checked like the others: when it is skipped too, or names an account this
identity cannot claim, the sign-in fails with `M_USER_IN_USE`.
`unique_id_fallbacks`, which defaults to `true`, controls whether a new account
may be created at that localpart. On private servers where silent
identity-derived usernames are unacceptable, set it to `false`, and Tuwunel
returns an error instead of creating one.

**Make sure user profiles on your identity provider contain at least one of
the five claims above.** If a profile has none of them, Tuwunel has nothing
to work with and will resort to the identity-derived fallback. The safest
choice is to ensure `preferred_username` is populated on every account, as it
is the first claim Tuwunel checks and tends to hold a recognisable,
human-readable name that also makes a reasonable Matrix localpart.

The `userid_claims` field lets you restrict which claims Tuwunel considers.
It still tries them in the order above, whatever their order in the list. For
example, to use only `preferred_username` and fall
back to the local part of the email address, and never silently create an
account at an identity-derived ID:

```toml
userid_claims = ["preferred_username", "email"]
unique_id_fallbacks = false
```

Listing `"sub"` anywhere in `userid_claims` elevates it to the highest
priority, overriding all other entries. The special value `"unique"` used
alone instructs Tuwunel to always use the identity-derived localpart and
never attempt to derive one from claims at all.

### Registration hints for OAuth-aware clients

A client can tell Tuwunel that the user wants to create an account. With
`forward_action_prompt` enabled on a provider, Tuwunel passes this on, and the
provider opens its sign-up screen instead of its sign-in screen. It applies to
you if users create accounts through an identity provider.

The option is off by default because not every provider supports it. It relies
on `prompt=create`, from the OpenID Connect "Initiating User Registration"
extension. A provider without that extension may ignore the parameter or reject
the request. To turn it on:

1. Open the provider's OIDC discovery document, at
   `<issuer_url>/.well-known/openid-configuration` or at its `discovery_url` if
   you set one. Continue only if `prompt_values_supported` lists `create`.
2. Set `forward_action_prompt = true` in the provider's
   `[[global.identity_provider]]` table.
3. [Reload the configuration](../deploying/configuration-reload.md) or restart
   Tuwunel.

If the provider then rejects the request or still shows its sign-in screen when
a user asks to register, set the option back to `false`.

#### Clients that use the SSO redirect

Clients that implement MSC3824 (OAuth-aware login) can append an `action`
parameter to the SSO redirect endpoint. It says whether the user means to log
in or to register:

```
/_matrix/client/v3/login/sso/redirect?action=register
```

Set `oidc_aware_preferred = true` under
[Global SSO options](#global-sso-options) to advertise that Tuwunel understands
this.

Tuwunel shows no registration page of its own here. It only passes the request
to the provider. For `action=register`, the `prompt=create` it sends takes
precedence over a `prompt` set in `extra_authorization_parameters`. For
`action=login` or no `action`, Tuwunel adds no `prompt`, so your configured one
still applies.

#### Clients that use the OIDC server

Clients that sign in through Tuwunel's [OIDC server](oidc-server.md) send
`prompt=create` to its authorization endpoint instead. The same
`forward_action_prompt` option passes it to the provider in these cases:

- The request names the provider with `idp_id`.
- The request names no provider, `authentication.oidc.native_auth` is off, and
  this is the [default provider](#multiple-providers).

With `authentication.oidc.native_auth` on, a request that names no provider
opens Tuwunel's [built-in page](oidc-server.md#native-authentication). A
provider chosen there receives no sign-up hint.

With native auth off, Tuwunel's own metadata advertises `create` to clients
only when the default provider has both `forward_action_prompt` and
`registration` enabled.

## Multiple providers

When multiple providers are configured, each appears separately on the
client's login page, unless `single_sso` or `sso_custom_providers_page`
replaces the list with one button (see [Global SSO options](#global-sso-options)).
The `default` field controls which provider
`/_matrix/client/v3/login/sso/redirect` (without a provider ID) redirects to:

```toml
[[global.identity_provider]]
brand = "GitHub"
client_id = "github_client_id"
# ...
default = true   # this provider handles the bare SSO redirect

[[global.identity_provider]]
brand = "Google"
client_id = "google_client_id"
# ...
```

If no provider is marked `default`, that endpoint shows a page where the user
chooses one. There are two exceptions:

- With `single_sso = true`, it starts the sequence at the first provider.
- With `sso_custom_providers_page = true`, the page is yours to serve from your
  reverse proxy.

A next-generation (OAuth) sign-in can show a choice only on Tuwunel's
[built-in login page](oidc-server.md). That page is off by default
(`authentication.oidc.native_auth = false`). While it is off, an OAuth sign-in
that names no provider goes to the provider marked `default`. If none is marked,
it goes to the first one in provider order.

When several providers are configured and none is marked `default`, Tuwunel logs
a warning at startup, unless `sso_custom_providers_page` is on.

Providers are ordered by key, compared as text rather than as numbers. In the
configuration file, an entry's key is its position among the
`[[global.identity_provider]]` entries, counted from `0`. With
[environment variables](#configuring-via-environment-variables), it is the
`<index>`. So with eleven or more entries, the eleventh (`10`) comes before
the third (`2`).

## Global SSO options

These top-level options control how SSO providers are presented to clients.

| Option | Default | Description |
|---|---|---|
| `single_sso` | `false` | **(Experimental)** Replace the provider list with a single "Sign in with single sign-on" button at `/_matrix/client/v3/login/sso/redirect`. Providers are attempted in sequence, starting at the default provider and moving forward in [provider order](#multiple-providers), and all must succeed. Providers that come before the default in that order are not attempted. |
| `sso_custom_providers_page` | `false` | Replace the provider list with a single button and expect a reverse proxy to intercept `/_matrix/client/v3/login/sso/redirect` and serve a custom provider-selection page. Each entry on that page should link to `/_matrix/client/v3/login/sso/redirect/<client_id>`. |
| `oidc_aware_preferred` | `false` | Advertise OIDC as the preferred login method (MSC3824). Clients that support next-gen auth will present it as the only option. |

## Admin commands

These admin room commands help manage OAuth state:

| Command | Description |
|---|---|
| `!admin query oauth list-providers` | List all configured providers and their `provider_id`. |
| `!admin query oauth list-users` | List all users with an active OAuth session. |
| `!admin query oauth list-sessions [--user @user:example.com]` | List `session_id`, optionally filtered by user. |
| `!admin query oauth show-provider <provider_id>` | Show the active configuration for a provider. |
| `!admin query oauth show-user @user:example.com` | Show OAuth sessions for a user. |
| `!admin query oauth associate <provider_id> @user:example.com --claim key=value` | Associate an existing Matrix account with future OAuth claims from a provider. Useful for onboarding existing users to SSO. A key is one of `sub`, `preferred_username`, `username`, `nickname`, `name`, `given_name`, `family_name`, `email`, `avatar_url` or `picture` ([details](#admin-approved-association-for-untrusted-providers)). With a `sub` claim and the `force` option, it records the approval and then unlinks that identity from the account it is linked to ([details](#moving-a-provider-identity-to-another-account)). |
| `!admin query oauth adopt <provider_id>` | Adopt stored provider mappings in bulk after a supported database migration. See [Migrating Databases](migrating.md). |
| `!admin query oauth revoke <session_id\|@user:example.com>` | Revoke tokens for a session or all sessions of a user. |
| `!admin query oauth delete <session_id\|@user:example.com>` | Remove OAuth state entirely (destructive). Given a user, it also withdraws their pending approvals. Requires the `force` option. |

## Protocol flow reference

1. The client fetches `/_matrix/client/v3/login` and finds an `m.login.sso`
   entry listing configured providers.
2. The user selects a provider; the client redirects to
   `/_matrix/client/v3/login/sso/redirect/<id>`, with the ID from that list.
3. Tuwunel redirects the user to the provider's authorization endpoint.
4. The provider authenticates the user and redirects back to
   `/_tuwunel/sso/callback/<client_id>`.
5. Tuwunel exchanges the code for tokens, fetches user claims, and maps them to
   a Matrix user ID.
6. Tuwunel sends the browser back to the client with a login token. Its own
   sign-in pages, and destinations matching
   [`oidc_registration_allowed_redirect_hosts` or `authentication.oidc.approved_redirect_hosts`](oidc-server.md#dynamic-registration-controls),
   continue directly. Every other destination, including other addresses on the
   server's own origin, first shows a **Continue sign-in** page that asks the
   user to confirm it.

The login token is issued when the user continues from that page, so time spent
reading it does not count against `authentication.login.token_ttl`. The page
itself lasts 10 minutes, or `authentication.login.token_ttl` if that is longer.
After that it answers `This page has expired. Go back to your app and sign in
again.`

> [!WARNING]
> Never serve content that untrusted users can script from the homeserver's own
> origin. The confirmation page cannot protect a sign-in from script running
> there.

The public SSO redirect endpoint ignores `loginToken`. When providers authorize
in sequence, Tuwunel itself carries the signed-in account from one provider to
the next. Every step of the sequence requires the browser's grant cookie, even
for a provider with `check_cookie = false`.
