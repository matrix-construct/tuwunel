# Reloading configuration

Tuwunel re-reads its configuration on `SIGUSR1` without restarting or dropping
connections. The packaged service units wire `systemctl reload` to that signal:

```bash
systemctl reload tuwunel
```

If you run the binary directly, send the same signal by hand:

```bash
kill -USR1 "$(pidof tuwunel)"
```

For a container deployment, send the signal from the host with `docker kill`.
The release images have no shell, `kill` or `pidof` to run inside them. Their
entrypoint is `tuwunel`, so it receives the signal directly:

```bash
docker kill --signal=USR1 <container>
```

A reload rebuilds the configuration from the same sources the server started
with: the files named by `TUWUNEL_CONFIG` and by `--config`, the
`TUWUNEL_`-prefixed environment variables merged over them, and finally the
`-O` overrides from the command line. The result is swapped in atomically.

Since the command line is replayed rather than remembered, an option pinned
with `-O` stays pinned across a reload, and editing that key in the file has no
effect until the server is restarted without the override.

Configuration that fails to parse or fails validation is rejected and the
running configuration is kept, with the reason logged:

```
ERROR Reload failed, error: Configuration rejected: ...
```

Set `config_reload_signal = false` to make the server ignore `SIGUSR1`.

## Check that a reload worked

A reload that succeeds logs no confirmation. It can still log warnings and
errors about an appservice it loaded or removed. The server logs
`Received SIGUSR1` when the signal arrives, but that line does not show that a
reload ran. Under systemd, the unit's status line reports the outcome (see
below). In a container, or with the binary run directly, a reload that ran and a
signal that was lost can leave the same log.

To see the result, send this command in the admin room instead:

```
!admin server reload-config
```

It rebuilds the configuration the same way. It replies
`Successfully reconfigured.`, or with the error a failed reload logs. It works
even with `config_reload_signal = false`.

### Signals sent during startup

A signal sent before the server has opened the database and run any migrations
is lost. The server logs `Received SIGUSR1` and never reloads. That part of
startup can take a while after an upgrade. A signal sent later in startup
reloads as usual. To be safe, wait until the log shows `Listening on` before
you send the signal.

## How each package delivers the reload

The Arch unit uses `Type=notify-reload`, so `systemctl reload` waits for the
server to finish reloading before returning. That needs systemd 253.

The Debian and Red Hat units use `ExecReload=` instead, which works on every
systemd version but returns as soon as the signal is delivered. Debian 12 and
Enterprise Linux 9 both ship systemd 252, where an unrecognised `Type=` value
is ignored and the service silently falls back to `Type=simple`, so those two
units cannot use the newer mechanism.

Either way the reload reports success to systemd whether or not the new
configuration was accepted, because the server carries on serving the old one
and is therefore still healthy. The outcome travels in the unit's status line
instead of the exit code:

```console
$ systemctl status tuwunel
     Status: "Configuration rejected: There was a problem with your configuration file: ..."
```

A successful reload replaces it with `Configuration reloaded`. The line
describes only the last reload signal, and a failed reload also logs its reason.
With `config_reload_signal = false`, a signal sets it to
`Configuration reloading is disabled`. A reload from the admin room leaves the
line unchanged. A freshly started server reads `Running`.

## What a reload applies

Options documented `reloadable: yes` in `tuwunel-example.toml` take effect
immediately. A change to any of these is rejected outright, failing the whole
reload:

- `server_name`
- `ip_source`
- any `[global.storage_provider.<ID>]` section, whether added, removed or
  changed
- `connection_uri` and `sender` in `[global.smtp]`
- `url`, `api_key` and `api_secret` in `[global.livekit]`
- the `[global.telemetry.sentry]` settings

A reload also refuses `maintenance` and `database_restore_backup`, because the
server would refuse to start with them set in a file. Either one fails the
whole reload, not just its own key.

Anything else is accepted, but only takes effect where the server reads it.
Listening sockets are the case worth knowing. `address`, `port`,
`unix_socket_path` and the `[global.tls]` settings are read once during
startup, so changing them needs a restart. None of them are marked reloadable.

### Identity providers

A change to an [identity provider](../authentication/providers.md) applies from
the next sign-in. The first sign-in through each provider after a reload runs
discovery again, which reads the provider's published settings. A provider with
`discovery` turned off skips that step. A sign-in under way during the reload
may still use some of the earlier settings, or fail if the provider changed or
was removed.

The built-in [OIDC server](../authentication/oidc-server.md) is created only at
startup. It needs `well_known.client`, plus an identity provider or
`native_auth`. If the server started without them, restart it after you add
them.

### Appservice registrations

A reload rebuilds the registrations of your [appservices](../appservices.md),
such as bridges, from three places:

- the inline `[global.appservice]` tables
- every YAML file under `appservice_dir`
- the registrations stored by `!admin appservices register`

A registration that is gone from the new set stops receiving events, and the
transactions queued for it are dropped. A failure to drop them is logged and
does not fail the reload.

One registration that cannot be loaded refuses the whole new set. These cause
that:

- a file that cannot be read or does not parse
- an `id` key that does not match its table
- an id or `as_token` that another registration already uses, a stored one
  included

When this happens, the new configuration still takes effect and the previous
registrations stay in service. A reload started by a signal reports this error
in the log and in the unit's status line. The admin command replies with it:

```
Configuration reloaded, but kept the previous appservice registrations: ...
```

The same mistakes at startup do not stop the server, but they leave some
registrations out. The log reports `service "appservice" aborted:` with the
reason. Tuwunel then holds room events for every appservice, including those
that did load. Correct the mistake, then reload or restart. Once every
registration has loaded, each held event goes to the registrations it matches
at that time. Other traffic, such as to-device messages, is not held, so a
left-out registration misses it.

## Secrets kept in their own files

Several secrets can live in a file of their own rather than inline in the
configuration:

| Option | Contents |
|---|---|
| `registration_token_file` | registration tokens, separated by whitespace |
| `registration_shared_secret_file` | shared secret for `/_synapse/admin/v1/register` |
| `turn_secret_file` | TURN HMAC secret |
| `ldap.bind_password_file` | LDAP bind password |
| `identity_provider.<id>.client_secret_file` | OIDC client secret |

Each of these is read at the point it is used, so replacing the contents of the
file takes effect on the next request that needs it. No reload and no restart
is required. A reload is only needed to change *which* path an option names.

### A registration token file with no token

The file gives no token when it is empty, holds only whitespace, is missing or
cannot be read. Registration then still asks for a token. It accepts only
`registration_token` from the configuration, or a token issued by an
administrator, for example with `!admin token issue`. Setting
`yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`
does not lift this requirement. The log reports either
`The registration token file holds no token.` or
`Failed to read the registration token file`.

Startup and reload both refuse a file that is empty, missing or unreadable,
so no other change reloads until you fix it. A file that holds only whitespace
passes with a warning.

> [!WARNING]
> Removing the option can open registration. With registration enabled, no
> `registration_token` and no required email verification, the result depends
> on `yes_i_am_very_very_sure_i_want_an_open_registration_server_prone_to_abuse`.
> If it is set, anyone can register without a token, unless a token issued by
> an administrator is still valid. If it is not set, the reload is refused.

To fix it, do one of these:

- Put a token in the file. This needs no reload.
- Remove `registration_token_file` from the configuration, then reload.

## Systemd credentials

Secrets can be handed to the service by systemd rather than left readable on
disk. Add a drop-in with `systemctl edit tuwunel.service` and point one of the
`_file` options above at the credentials directory, which the `%d` specifier
expands to:

```ini
[Service]
LoadCredential=turn_secret:/etc/tuwunel/turn_secret
Environment=TUWUNEL_TURN_SECRET_FILE=%d/turn_secret
```

Systemd copies the credential into a private tmpfs readable only by the
service, so the source file can stay owned by root and unreadable by the
`tuwunel` user. `LoadCredentialEncrypted=` and `ImportCredential=` work the
same way, as does setting the path in the configuration file directly instead
of through the environment.

Credentials are re-materialised each time the service starts, so
`systemctl restart tuwunel` always picks up a changed source file. Having
`systemctl reload` refresh them as well takes `RefreshOnReload=`, which systemd
applies before signalling the server, so the configuration and the secret files
are both current by the time the reload runs.

The Arch unit sets it already. It needs systemd 260, which rules it out of the
Debian and Red Hat units, since Debian 12 and 13 ship 252 and 257 and
Enterprise Linux 9 and 10 ship 252 and 257. On a host new enough to have it,
add it in the same drop-in:

```ini
[Service]
RefreshOnReload=yes
```

Older versions log `Unknown key name 'RefreshOnReload'` and carry on, leaving
restart as the way to pick up a rotated credential.

Prefer `yes` over the narrower `RefreshOnReload=credentials`. The latter warns
on every load when the unit has no credentials configured, and masks the
credentials tree in that case.
