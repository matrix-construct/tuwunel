# JSON web token for enterprise

Tuwunel can accept signed JSON Web Tokens as proof of identity, both as a
login flow (`POST /_matrix/client/v3/login` with `type = org.matrix.login.jwt`)
and as a User-Interactive Authentication step for sensitive operations.

This is an **enterprise feature** intended for managed deployments where
identity is owned by an external system. Two typical uses:

- **Externalized user management.** A hosting provider or corporate
  identity service mints short-lived JWTs for its users; Tuwunel becomes
  a stateless consumer of those tokens and creates Matrix accounts on
  first login.

- **Account override.** An operator-controlled signing key can mint a
  token that authenticates as any user for password resets, key recovery,
  or legal compliance without modifying the user's credentials.

JWT login requires the `jwt_login` build feature, which is included in the
default build. If you build without the default features and need JWT login,
include `jwt_login` in your feature selection.

> [!WARNING]
> A binary built without `jwt_login` refuses to start with `enable = true`
> in `[global.jwt]`.


## Enabling JWT

The minimum configuration to accept JWTs is `enable = true` and a `key`:

```toml
[global.jwt]
enable = true
key = "yJKn0!E2g$5Hs!rUv9NQwL@ZmpQ3xVT"
```

With these defaults, Tuwunel will accept an HS256-signed token whose
`sub` claim is the localpart of an MXID on this server, as long as the
token carries no `aud` claim (see
[Audience and issuer validation](#audience-and-issuer-validation)) and is
currently valid, meaning it has not expired and its start time has passed,
give or take 60 seconds (see [Time-bounded tokens](#time-bounded-tokens)).

`POST /_matrix/client/v3/login` then accepts:

```json
{
  "type": "org.matrix.login.jwt",
  "token": "<jwt>"
}
```

`GET /_matrix/client/v3/login` advertises the flow as long as
`enable = true`.

The `sub` (subject) claim is the **localpart** of the user's MXID. Tuwunel
combines it with this server's `server_name` to form the full MXID. The
subject is lowercased before lookup.

For a server with `server_name = "matrix.example.org"`, a token with
`"sub": "alice"` authenticates as `@alice:matrix.example.org`. The token
issuer must agree with the server on this naming.


## Configuration reference

| Field | Default | Description |
|---|---|---|
| `enable` | `false` | Master switch for JWT login. Also gates the UIAA flow. |
| `key` | `""` | Verification key. Plaintext, base64, or PEM depending on `format`. **Sensitive**: keep private when used as an HMAC secret. |
| `format` | `"HMAC"` | One of `HMAC`, `B64HMAC`, `ECDSA`, `EDDSA`, in any case (`HMACB64` is also accepted for `B64HMAC`). Selects how `key` is decoded. |
| `algorithm` | `"HS256"` | JWT `alg` header value. Must be compatible with `format`. |
| `register_user` | `true` | Auto-create a Matrix account on first valid login if the user doesn't already exist. Set to `false` to require pre-existing accounts. |
| `expire_access_token` | `false` | Expire the access token of a JWT login after `access_token_ttl` and withhold its refresh token, so the token issuer decides how long a login lasts. See [Session lifetime](#session-lifetime). |
| `audience` | `[]` | Optional list of accepted `aud` claim values. When non-empty, tokens must claim at least one entry; `aud` becomes a required claim. |
| `issuer` | `[]` | Optional list of accepted `iss` claim values. When non-empty, tokens must claim at least one entry; `iss` becomes a required claim. |
| `require_exp` | `false` | If `true`, tokens without an `exp` claim are rejected. Defaults to `false` for Synapse compatibility. |
| `require_nbf` | `false` | If `true`, tokens without an `nbf` claim are rejected. |
| `validate_exp` | `true` | When `exp` is present, enforce that the token has not expired. |
| `validate_nbf` | `true` | When `nbf` or `iat` is present, refuse the token until that time. See [Time-bounded tokens](#time-bounded-tokens). |

`key` is also accepted under the alias `secret` to match Synapse config
files.


## Migrating from Synapse

Synapse's JWT support uses a configuration of similar shape. To migrate
a Synapse `experimental_features.jwt_config` block:

| Synapse | Tuwunel |
|---|---|
| `enabled` | `enable` |
| `secret` | `key` (also accepted as `secret` for direct migration) |
| `algorithm` | `algorithm` |
| `audiences` | `audience` |
| `issuer` | `issuer` (now a list; wrap a single value as `["..."]`) |

Synapse defaults to optional `exp`/`nbf` and accepts the localpart in
the `sub` claim. Tuwunel matches both behaviors out of the box, so a
straight key+algorithm port should authenticate the same set of tokens.


## Account lifecycle

The first time a token authenticates as a user that does not yet exist:

- If `register_user = true`, Tuwunel creates the account with origin
  `"jwt"` and a placeholder password marker. The local password field is
  never read for a JWT-authenticated user; they can only re-authenticate
  by presenting another valid JWT.
- If `register_user = false`, the request fails with `M_NOT_FOUND` and
  the account is not created.

Subsequent logins reuse the existing account. A deactivated account is
refused with `M_USER_DEACTIVATED`; a valid token does not bring it back.

JWT does not synchronize admin status, group membership, or display
names; the token grants login only. If you need ongoing identity
attribute synchronization, use [LDAP](ldap.md) or an
[OIDC identity provider](providers.md) instead.


## Session lifetime

A JWT is checked once, at login. The session it opens then follows the
usual rules: the access token never expires unless the client asks for a
refresh token, and a refresh token keeps the session going for as long as
it lasts, which by default is indefinitely. The JWT's own `exp` has no say,
so a login can far outlast the token that opened it.

> [!WARNING]
> A client that cannot obtain a fresh JWT would be signed out for good.
> This is why `expire_access_token` is off by default.
>
> When you enable the option, remove the devices of earlier sessions once.
> A new login ends the earlier tokens of its own device only.
> A client that only refreshes never logs in again and can keep refreshing.
> An access token issued without an expiry also keeps working.

Set `expire_access_token` to let the token issuer decide instead:

```toml
[global.jwt]
enable = true
key = "..."
expire_access_token = true
require_exp = true
```

Every JWT login then gets an access token that expires after
`access_token_ttl`, and no refresh token, even when the client asks for one.
Once the token expires the client is soft-logged-out: its requests fail with
`M_UNKNOWN_TOKEN` and `soft_logout: true`, and it keeps its device and
encryption keys. To stay signed in, it logs in with a fresh JWT and the same
`device_id`.

The option also has limits to plan around:

- **The lifetime is server-wide.** It comes from `access_token_ttl` in
  `[global.authentication]` (7 days by default), not from the JWT's `exp`,
  and the same setting governs every session holding a refresh token.
- **The JWT itself must expire.** A client can log in again with any JWT that
  is still valid, so have the issuer set `exp`, and keep `require_exp = true`
  to refuse a token without one.
- **Other sign-in routes stay open.** Password, LDAP and SSO logins keep their
  usual lifetimes. A fresh JWT also passes the interactive authentication of
  `/login/get_token`, and the login token it yields opens a session outside
  this option. To hold a JWT-only deployment to the issuer's decision, close
  both:

  ```toml
  [global.authentication.login]
  via_existing_session = false
  with_password = false
  ```

  `with_password = false` also turns off [LDAP](ldap.md) sign-in.


## UIAA: JWT for account override

When `enable = true`, the `m.login.jwt` UIAA stage becomes available
alongside `m.login.password` and `m.login.sso` for sensitive operations
that require interactive re-authentication (deactivate account, change
password, add 3PID, etc.).

A JWT presented at the UIAA stage validates the *user* but does **not**
auto-register: the token's subject must already exist as a Matrix
account. This restriction prevents an account-override flow from
accidentally creating new accounts when an operator intends only to
substitute identity for an existing one.

A typical operator workflow for a forced password reset, which needs
password login enabled (`login_with_password`, the default):

1. Sign a JWT with `sub` set to the target user's localpart.
2. Submit it as the `auth` field of `POST /_matrix/client/v3/account/password`.
   The request must carry an access token; without one it is refused with
   `401 M_MISSING_TOKEN`. An operator with no session can open one by
   logging in with a JWT for the same user (`org.matrix.login.jwt`, above).
   That login adds a device to the user's account, so log it out
   (`POST /_matrix/client/v3/logout`) once the password is changed.

   ```json
   {
     "auth": {
       "type": "org.matrix.login.jwt",
       "token": "<jwt>"
     },
     "new_password": "<new password>"
   }
   ```

3. Tuwunel validates the signature, confirms the user exists, and
   completes the password change without ever consulting the user's
   existing credentials.

Limit access to the signing key accordingly. Anyone with the HMAC
secret, or the matching ECDSA/EdDSA private key, can authenticate as any
user on the server.


## Key formats and algorithms

`format` selects how `key` is interpreted. `algorithm` selects the JWT
signing algorithm. The two must agree. Format names are case-insensitive.
`HMACB64` is also accepted for `B64HMAC`.

> [!WARNING]
> While `enable = true`, Tuwunel refuses to start or reload its
> configuration if `key` is empty or `format` is not one of the supported
> names below.

If `key` cannot be decoded or `algorithm` does not suit the format,
Tuwunel reports the error at each login instead.

| Format | Algorithm | Key content |
|---|---|---|
| `HMAC` (default) | `HS256`, `HS384`, `HS512` | Plaintext shared secret. |
| `B64HMAC` | `HS256`, `HS384`, `HS512` | Base64-encoded shared secret, in the standard alphabet (`+` and `/`) with `=` padding. Use this when the secret contains non-printable bytes. |
| `ECDSA` | `ES256`, `ES384` | PEM-encoded ECDSA public key. |
| `EDDSA` | `EdDSA` | PEM-encoded Ed25519 public key. |

For asymmetric formats (`ECDSA`, `EDDSA`) the `key` is the **public** key:
Tuwunel only verifies, it never signs. The corresponding private key
stays with the issuer.

```toml
# HMAC shared secret (Synapse-compatible default)
format = "HMAC"
algorithm = "HS256"
key = "..."

# ECDSA public-key
format = "ECDSA"
algorithm = "ES256"
key = """-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE...
-----END PUBLIC KEY-----"""
```

## Time-bounded tokens

A token can carry three times, each a number of seconds since January 1,
1970 UTC (Unix time). `exp` is when it expires, `nbf` (not-before) is when it
starts to work, and `iat` (issued-at) is when the issuer created it. The
settings below go in `[global.jwt]`.

If your issuer always sets `exp`, set `require_exp = true` to refuse any
token without one. Otherwise, keep the defaults, `require_exp = false` and
`validate_exp = true`. They match Synapse. `exp` is optional, and Tuwunel
enforces it when present. A token without `exp` never expires, so use such
tokens with caution.

`require_nbf` and `validate_nbf` do the same for `nbf`. Most deployments
leave `nbf` unset on both the issuer and Tuwunel.

`validate_nbf` also covers `iat`. While it is `true`, Tuwunel refuses a token
whose `nbf` or `iat` is in the future, or whose `iat` is not a number. Setting
it to `false` turns off the checks on both. A token may leave `iat` out, and an
`iat` of `null` counts as left out.

Every time check allows 60 seconds for clocks that disagree. Tuwunel accepts
a token until 60 seconds after its `exp`, and from 60 seconds before its
`nbf` or `iat`.


## Audience and issuer validation

By default Tuwunel does not check `iss`, and it refuses any token that
carries an `aud` claim, because with no `audience` configured no audience
is acceptable. To accept only tokens issued by, or destined for, specific
systems, set the respective config field:

```toml
audience = ["https://matrix.example.org"]
issuer   = ["https://idp.example.org"]
```

When set, the corresponding claim becomes **required** in addition to
being checked against the allowed list. Multiple values are treated as
"any of these is acceptable."

Tuwunel also refuses a token whose `aud` is neither a string nor a list of
strings, whether or not `audience` is set. It refuses a token whose `iss`
is neither only when `issuer` is set. A claim set to `null` counts as
absent, and a claim given as a list passes when any of its entries is in
the allowed list.
