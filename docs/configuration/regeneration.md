# Configuration regeneration

Tuwunel can rebuild an existing configuration with the schema and documentation
compiled into the current binary. Explicitly configured values remain active,
aliases are rewritten to their canonical paths, and sections follow the current example configuration: global first, then each parent followed by its children, with siblings in alphabetical order. Unset fields remain commented so
that future default changes still apply. Dynamic sections such as identity
providers, appservices, and storage providers are rendered from their current
instances.

Regeneration only writes a configuration document. The standalone command exits
before normal server startup and does not open the database. The admin command
does not reload the generated file. Loading an existing configuration never rewrites it; regeneration is optional, and supported flat names continue to work throughout 2.x.

## Commands

| Goal | Command | Default destination |
| --- | --- | --- |
| Generate a pristine example | `tuwunel --generate-config` | Standard output. |
| Regenerate selected configuration files | `tuwunel --regenerate-config` | `<input>.new` beside a single input file. |
| Regenerate from a running server | `!admin server regenerate-config <path>` | The required absolute path on the server. |

An optional CLI destination must be attached to the command with `=`:

```console
tuwunel --generate-config=/etc/tuwunel/tuwunel-example.toml
tuwunel -c /etc/tuwunel/tuwunel.toml \
  --regenerate-config=/etc/tuwunel/tuwunel.toml.new
```

Regeneration requires at least one existing input file. Select files with `-c` or
`--config`, or through one of the supported configuration path environment
variables. Inputs use the same [source order](../configuration.md#relevance-of-configuration-settings)
as normal startup. Multiple input files are collapsed into one document and
therefore require an explicit destination.

### Create a config file from environment variables

Use these steps if your server has no config file and gets all its settings from
environment variables, as in the
[Compose examples](../deploying/docker.md#docker-compose). Regeneration needs a
file to start from, so you give it one that contains only `[global]`. The
`--include-env` option then writes your variables into the new file.

With Docker Compose:

1. In the directory that holds your `docker-compose.yml`, run these commands.
   `homeserver` is the name of the Tuwunel service in the example files.

   ```console
   echo '[global]' > empty.toml
   docker compose run --rm -v "$PWD:/config" homeserver -c /config/empty.toml \
     --regenerate-config=/config/tuwunel.toml --include-env
   ```

   A line that begins `Regenerated /config/tuwunel.toml with` means that it
   worked. The command does not replace a `tuwunel.toml` that already exists.

2. Review `tuwunel.toml`. It contains your secrets, such as the registration
   token. If Docker runs as `root`, the file belongs to `root` too, so open it
   with `sudo`.
3. In `docker-compose.yml`, remove the `#` in front of the
   `./tuwunel.toml:/etc/tuwunel.toml` line under `volumes` and in front of the
   `TUWUNEL_CONFIG` line under `environment`.
4. Remove every other `TUWUNEL_` variable from `docker-compose.yml`. Any that
   remain override the file.
5. Run `docker compose up -d` to recreate the container. Run
   `docker compose ps` to check that it reports `healthy`.

## Controls

| Control | Behavior |
| --- | --- |
| `--force` | Replace an existing destination after preserving it as `<destination>.bak`. |
| `--include-env` | Materialize configuration values supplied through the environment. |
| `--strip-unknown` | Comment out deprecated and unknown values instead of leaving them active. |

The admin command accepts the same controls after its destination path.
`--include-env` and `--strip-unknown` apply only to regeneration, not to
`--generate-config`.

Without `--include-env`, the output keeps the values from your files. Where an
environment variable supplies a value, a comment names the variable you used,
including a legacy spelling. This keeps a temporary environment override from
becoming permanent. Command-line overrides such as `-O` are never copied into
the generated file.

Using `--include-env` can copy secrets and temporary overrides from the process
environment into the file. Those values remain configured if you later remove
the environment variables. The comments still name the source variables,
including legacy spellings or a variable that supplied an entire table.

Deprecated and unknown keys remain active by default, with an explanatory
comment. Keeping them preserves the behavior and startup warnings of your input.
Valid but undocumented keys also remain active.

Regeneration never writes two settings, and the command summary names each one
it removes:

- `database_restore_backup` restores a database backup at startup. Only the
  `--restore-backup` startup argument may set it.
- `force_migration` is retired. Tuwunel ignores it.

## Output safety

> [!IMPORTANT]
> The generated document contains configuration secrets. Store and review it
> with the same protections as the active configuration.

Tuwunel applies the following safeguards:

- A new destination is created with mode `0600` on Unix.
- An existing destination is never replaced unless `--force` is supplied.
- Forced replacement preserves the destination's mode and ownership, and saves
  its previous contents to an adjacent `.bak` file. Replacement is refused if
  that backup already exists. Preserving the ownership of a destination owned by
  another account needs privilege the service rarely holds; see
  [Destinations under systemd](#destinations-under-systemd).
- On macOS, forced replacement also carries the destination's ACLs and extended
  attributes onto the replacement, and onto its backup on a best-effort basis.
- Nonregular destinations, including symbolic links, are refused.
- Forced replacement is supported on Linux and macOS. Other platforms can write
  a new destination and replace it manually after review.
- Writes use a temporary file in the destination directory and are installed
  atomically.
- The output is parsed and compared with the selected input values before and
  after installation.

The admin command returns only the destination and a summary. It does not send
the configuration or its secrets to the admin room.

## Destinations under systemd

The packaged units confine the server to a small set of writable paths, so
`ReadWritePaths=` decides where the admin command can write, not the file mode
alone. The Debian, Red Hat, and Arch units each grant `/etc/tuwunel`. A
destination outside every granted path is refused before anything is written,
however permissive its mode.

Regenerating to a new file never depends on ownership, but the granted directory
must also be writable by the service account. Forced replacement additionally
carries the existing file's ownership onto its replacement, which succeeds
without privilege only when that file already belongs to that account.

Under `DynamicUser=yes` the account is reallocated on every boot, so it owns
neither the configuration directory nor the file in it. Regeneration there needs
a destination the service can write, such as the directory named by
`StateDirectory=`, and forced replacement of the active configuration is not
available. [Review and adopt the result](#review-and-adopt-the-result) covers
installing the generated file afterwards.

The units also answer a blocked system call with `EPERM`, which reaches the log
as an ordinary permission error. When a regeneration failure reports a
permission problem on a path that looks writable, compare it against the unit's
`ReadWritePaths=` and `SystemCallFilter=` settings before changing anything on
disk:

```console
systemctl show tuwunel -p ReadWritePaths -p SystemCallFilter -p User
```

## Limitations

- Handwritten comments are not carried into the generated document. The default
  `.new` output leaves the original available, while forced replacement retains
  it as `.bak`.
- Lexical formatting can change even when the TOML values are equivalent.
- Headerless input is normalized into `[global]`. Named profiles other than
  `default` and `global` are refused.
- Multiple input files lose their layer boundaries in the combined output.
- Named identity provider tables, such as `[global.identity_provider.google]`,
  come out as `[[global.identity_provider]]` tables, ordered by name. The names
  are not kept.
- Regeneration uses the schema of the binary that runs the command. Canonical output from a 2.x binary is intended for 2.x; it is not promised to load on 1.x. Retain the original configuration or its backup if you need to roll back to 1.x.
- The generated file is not reloaded or adopted automatically.

### Errors that stop regeneration

Tuwunel writes no file when it reports either of these errors.

An empty header for a dynamic section, or an empty list of tables, stops
regeneration with `Regenerated configuration failed its semantic round-trip
check.` Look for a header with no entries under it, such as
`[global.registration_terms]`, or a list such as `rooms = []` under an
appservice. Remove it and run the command again.

`Identity providers are set both by tables in the configuration file and by
environment variables.` means that your file has named provider tables, such as
`[global.identity_provider.google]`, and environment variables set providers
too. Move every [identity provider](../authentication/providers.md) into the
file, or every one into environment variables. Then run the command again.

## Review and adopt the result

The safest workflow leaves the active file untouched:

```console
tuwunel -c /etc/tuwunel/tuwunel.toml --regenerate-config
diff -u /etc/tuwunel/tuwunel.toml /etc/tuwunel/tuwunel.toml.new
```

Keep the original file available while reviewing any operational notes it
contains.

On Linux and macOS, an explicit forced replacement can install the reviewed form
while retaining the previous file:

```console
tuwunel -c /etc/tuwunel/tuwunel.toml \
  --regenerate-config=/etc/tuwunel/tuwunel.toml --force
```

This creates `/etc/tuwunel/tuwunel.toml.bak`. Remove or archive an existing
backup before repeating a forced replacement. Restart Tuwunel or use
[configuration reload](../deploying/configuration-reload.md) only after
reviewing the generated file.

For a running server, write to a new absolute path the service can reach, per
[Destinations under systemd](#destinations-under-systemd):

```text
!admin server regenerate-config /etc/tuwunel/tuwunel.toml.new
```

Review that server-local file before replacing or reloading the active
configuration.
