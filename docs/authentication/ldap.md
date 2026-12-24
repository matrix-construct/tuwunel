# LDAP Authentication

Tuwunel can authenticate password logins against an LDAP directory. When a
user logs in with `m.login.password`, Tuwunel locates them in the directory,
verifies the password by binding as that user, and creates a Matrix account on
first successful login if one does not yet exist.

LDAP support is a **compile-time feature**. It is part of the default build;
a binary built with `--no-default-features` needs `--features ldap` before any
of the configuration below has effect.

## Enabling LDAP

LDAP is configured under a single `[global.ldap]` section. The minimum to
enable it is the `enable` flag and a `uri`:

```toml
[global.ldap]
enable = true
uri = "ldaps://ldap.example.org:636"
base_dn = "ou=users,dc=example,dc=org"
```

The URI scheme decides the transport: `ldap://` is plaintext, `ldaps://`
upgrades to TLS using the system's installed CAs.

When `enable = true`, every `m.login.password` request is routed through LDAP
first. Local password authentication still happens as a fallback when the
LDAP search returns zero matches — useful for the bootstrap admin account or
for service users that should not exist in the directory. If the LDAP search
returns two or more matches the login is rejected.

LDAP sign-ins count against the [login rate limits](legacy.md#login-rate-limits)
like local ones. An attempt over its budget is refused before Tuwunel contacts
the directory, and an account that has signed in too often is refused even
when the directory accepts its password.

## Bind modes

Tuwunel supports three bind strategies, selected by what you put in `bind_dn`
and `bind_password_file`.

### Search-then-bind (recommended)

A service account binds to the directory, searches for the user, then Tuwunel
re-binds as the user with the supplied password to verify it. This mode is
required if you want admin synchronization (see below).

```toml
[global.ldap]
enable = true
uri = "ldaps://ldap.example.org:636"
base_dn = "ou=users,dc=example,dc=org"
bind_dn = "cn=ldap-reader,dc=example,dc=org"
bind_password_file = "/etc/tuwunel/.ldap_bind_password"
filter = "(&(objectClass=person)(memberOf=cn=matrix,ou=groups,dc=example,dc=org))"
```

The bind password is read from `bind_password_file` rather than placed inline
in the config. The file must be readable by the Tuwunel process and must not
be empty.

### Anonymous search-then-bind

If your directory permits anonymous searches, omit both `bind_dn` and
`bind_password_file`. Tuwunel skips the initial bind and queries the
directory unauthenticated, then re-binds as the user to verify the password.

### Direct bind

If `bind_dn` contains the literal substring `{username}`, Tuwunel skips the
search entirely and binds directly with that DN, substituting the user's
localpart for `{username}` and using the supplied login password as the bind
password:

```toml
[global.ldap]
enable = true
uri = "ldaps://ldap.example.org:636"
bind_dn = "cn={username},ou=users,dc=example,dc=org"
```

This is the simplest mode, with three limitations:

- **No search filter.** Anyone in the bind DN's subtree can log in.
- **No admin synchronization.** Tuwunel never queries the directory under a
  service account, so it cannot tell who is an LDAP admin. Leave `admin_filter`
  empty in this mode; see [admin synchronization](#admin-synchronization) for
  what happens when it is set.
- **No local-password fallback.** The fallback happens when a search returns no
  matches, and this mode runs no search. Only the directory decides whether a
  password is correct, so an account that must keep a working local password,
  such as a bootstrap admin, cannot log in while direct-bind mode is active.

## Configuration reference

| Field | Default | Description |
|---|---|---|
| `enable` | `false` | Turns LDAP login on. Has no effect unless the binary was built with the `ldap` feature (on by default). |
| `uri` | none | LDAP server URI. `ldap://host:389` for plaintext, `ldaps://host:636` for TLS. |
| `base_dn` | `""` | Subtree under which user searches are rooted. |
| `bind_dn` | none | Distinguished name (DN), the full path of a directory entry, used for the initial bind. Contains `{username}` for direct-bind mode; otherwise identifies a service account. Omit for anonymous search. |
| `bind_password_file` | none | Path to a file containing the password for `bind_dn`. Ignored in direct-bind mode (the user's login password is used). |
| `filter` | `"(objectClass=*)"` | LDAP search filter for the user lookup. Tuwunel adds the match on `uid_attribute` to it, so the filter does not need to name the user. Supports `{username}` substitution. |
| `uid_attribute` | `"uid"` | Attribute that uniquely identifies the user. Returned entries must contain the user's localpart in this attribute. |
| `admin_base_dn` | `""` | Subtree for the admin search. Falls back to `base_dn` when empty. |
| `admin_filter` | `""` | Filter that selects administrative users. Empty disables admin synchronization entirely. Supports `{username}` substitution. |

Tuwunel puts the lowercased localpart (the `alice` in `@alice:example.org`)
in place of `{username}`. In the search modes, it accepts an entry only if
`uid_attribute` holds the localpart exactly as typed or its lowercased form. An
entry stored as `Alice` does not match a login typed as `alice`. Store the names
in `uid_attribute` in lowercase, because a
[password confirmation](#password-confirmation) matches only the lowercase form.

> [!WARNING]
> Leave `allow_invalid_tls_certificates` off in production. An LDAP simple bind
> carries the user's password over the directory connection.

No LDAP-specific option controls certificate verification for `ldaps://`. It
follows the server-wide `allow_invalid_tls_certificates` setting, which is meant
for development. When that setting is on, Tuwunel accepts an unvalidated
certificate on every outbound TLS connection, the directory included.

## Admin synchronization

Setting `admin_filter` to a non-empty value turns the LDAP directory into the
source of truth for who is a Tuwunel admin. On every successful LDAP login,
Tuwunel runs a second search rooted at `admin_base_dn` (or `base_dn` if
empty) using `admin_filter`. Membership in the result set is compared against
the user's current admin status in Tuwunel:

- In LDAP admin set, not a Tuwunel admin → granted admin.
- Not in LDAP admin set, currently a Tuwunel admin → admin revoked.
- Otherwise → no change.

Two examples:

```toml
# Admins are users with a custom objectClass.
admin_filter = "(objectClass=tuwunelAdmin)"

# Admins are members of an LDAP group, looked up under a different subtree.
admin_base_dn = "ou=admins,dc=example,dc=org"
admin_filter = "(uid={username})"
```

Admin synchronization only works in the search-then-bind modes. Direct-bind
mode runs no search, so every LDAP user counts as outside the admin set. With
`admin_filter` set in that mode, each admin who signs in through LDAP has admin
revoked, and the last admin cannot sign in at all, since the last admin cannot
be removed. Leave `admin_filter` empty in direct-bind mode and manage admins
manually with `!admin users make-user-admin` and `!admin users revoke-admin`.

## Account lifecycle

The first time a user signs in successfully through LDAP, Tuwunel creates a
local Matrix account for them. The account has the origin `"ldap"` and a
placeholder password value. LDAP login never checks that value, so these users
sign in with their directory password.

Later logins reuse the account. They update its admin status only if
`admin_filter` is set.

### Password confirmation

Some actions, such as removing a device, make the client ask for the password
again. For an account that LDAP created, Tuwunel checks that password against
the directory the same way it checks a login, in every bind mode. Direct-bind
mode applies no `filter` at login, so it applies none here either.

An account that had a local password before LDAP is different. The confirmation
checks its local password and does not contact the directory.

### Accounts that already existed locally

> [!WARNING]
> A directory entry claims any local account with the same localpart, whatever
> that account's origin. Whoever administers the directory can sign in as any
> Tuwunel user whose localpart they can add or control.

Say `alice` registered with a local password before you enabled LDAP, and the
directory also holds an entry for `alice`. From then on, her logins are verified
by binding against the directory, and login no longer consults her local
password. An account created through SSO is claimed the same way.

This is deliberate. Tuwunel treats the directory you configure as an authority
on identity, so a successful bind for a localpart proves that the caller is that
user. Before you enable LDAP on a server that already has accounts, narrow
`filter` if either of these is true:

- Your directory administrators are not also homeserver administrators.
- `filter` matches more people than your homeserver's own users.

Direct-bind mode does not apply `filter`, so it cannot limit who claims an
account there.

### Deactivation

Deactivation does not carry over between the directory and Tuwunel in either
direction.

Removing or disabling a user in LDAP does **not** deactivate or delete their
Matrix account, and their existing sessions and devices stay. To remove that
access, run `!admin users deactivate`.

The directory change stops future logins, with one exception. In the search
modes, an account that had a local password before LDAP can still sign in with
that password once the search no longer finds its entry. Deactivate that account
to block it.

A deactivated Matrix account is refused at login, even if its directory entry
still exists and its password still binds. Deactivation also revokes every
existing session, so tokens issued before it stop working.

## Admin commands for testing

Two admin commands invoke the LDAP code paths directly without going through
the login API. They are useful for verifying that `filter`, `uid_attribute`,
`bind_dn`, and TLS configuration produce the expected results.

| Command | Description |
|---|---|
| `!admin query users search-ldap @alice:example.org` | Run the configured search for a user and print the matching DNs along with their admin status. Returns an empty list if the filter matches nothing. |
| `!admin query users auth-ldap "cn=alice,ou=users,dc=example,dc=org" "<password>"` | Attempt a direct bind with the given DN and password. Use this to confirm credentials and TLS setup; the password is logged in plaintext to the admin room, so revoke or rotate afterwards. |

Both commands are gated by the `ldap` build feature.

## Disabling password login for non-LDAP users

In the search-then-bind modes, Tuwunel falls back to local password
verification when the LDAP search returns no matches. To enforce LDAP-only
login for everyone (apart from accounts that authenticate via SSO), pair LDAP
with a restrictive `filter` that matches every legitimate user, and remove or
invalidate local passwords for accounts that should no longer be able to log
in directly. Direct-bind mode already has no fallback, so it enforces this on
its own.

> [!WARNING]
> Setting `login_with_password = false` blocks LDAP logins as well as local
> password logins. Keep password login enabled if your users sign in through
> LDAP. With it disabled, only [identity provider](providers.md), JWT, token
> and appservice logins remain available.
