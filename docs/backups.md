# Backup and Recovery

Tuwunel offers two online ways to preserve a RocksDB database. The managed
backup system maintains a backup repository, verifies its contents, applies a
retention limit, and supports a built-in restore. Checkpoints are ordinary
RocksDB directories intended for operators who prefer to manage copying,
retention, and restoration themselves. A conventional offline copy remains the
simplest option when downtime is acceptable.

> [!WARNING]
> Online database backups and checkpoints do not include media. Back up the
> `media/` directory and every configured storage provider separately. A copy
> stored on the same disk as the live database also does not protect against
> disk loss.

## Choosing a method

| Method | Server downtime | Format | Retention and restore |
| --- | --- | --- | --- |
| Managed online backup | None while creating | RocksDB backup repository | Tuwunel manages retention, verification, and restore |
| Checkpoint | None while creating | Directly usable RocksDB directory | Operator manages copying, retention, and restore |
| Offline copy | Required | Copy of `database_path` | Operator manages retention and restore |

## Managed online backups

The managed system is the recommended choice when Tuwunel should own the
backup lifecycle. Configure a writable repository path and the number of
backups to retain:

```toml
database_backup_path = "/var/backups/tuwunel"
database_backups_to_keep = 7
```

Both settings are reloadable. The retention value must be at least one. After
each successful backup, RocksDB removes the oldest entries until the repository
is within the configured limit.

Create and inspect backups from the admin room:

```text
!admin server backup-database
!admin server list-backups
!admin server verify-backup
!admin server verify-backup 3
```

`verify-backup` selects the newest backup when its ID is omitted. Verification
confirms that every expected file is present with the recorded size. Restore
also verifies file checksums.

Backups can be removed independently of the configured retention limit. The
argument is the number of newest backups to keep, not a backup ID:

```text
!admin server delete-backups 3
```

A value of zero deletes every managed backup.

### Restoring a managed backup

The backup repository is not itself a directly usable database directory. Stop
Tuwunel, then start the binary once with `--restore-backup` to restore the most
recent backup into `database_path`:

```bash
tuwunel --restore-backup
```

Pass an ID from `list-backups` to select a specific backup:

```bash
tuwunel --restore-backup=3
```

Only this command-line argument can select a restore. Tuwunel refuses the
equivalent setting from configuration files, the environment, and `-O`, which
prevents an old setting from repeating a restore on a later restart.

> [!WARNING]
> Restore replaces the RocksDB files in `database_path`. Preserve the current
> database and media before proceeding so the operation can be reversed if the
> selected backup is not the intended one.

For a systemd installation, perform the one-time restore as the service user
while the normal service is stopped:

```bash
systemctl stop tuwunel
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml --restore-backup \
	--maintenance --execute "users clear-one-time-keys" \
	--execute "server advance-count" --execute "server shutdown"
systemctl start tuwunel
```

Maintenance mode prevents the temporary process from serving clients. The
startup commands clear the restored one-time keys, as described in
[One-time keys after a restore](#one-time-keys-after-a-restore), advance the
restored count, as described in
[Sync tokens after a restore](#sync-tokens-after-a-restore), and shut the
process down after the restore completes.

With Docker or Podman, append `--restore-backup` to a one-time container
invocation that uses the normal configuration and volumes, then recreate the
regular container.

#### Manual recovery

Prefer the built-in restore whenever the Tuwunel binary can run. If it is not
available, a managed backup can be reconstructed manually:

1. Create a new, empty directory for the recovered database.
2. Copy the `.sst` files from
   `$DATABASE_BACKUP_PATH/shared_checksum` into it.
3. Rename each shared file from `######_sxxxxxxxxx.sst` to `######.sst`.
4. Copy every file from the selected numbered backup directory into the new
   directory.
5. Set `database_path` to the recovered directory, restore its ownership, and
   start Tuwunel.

For example, this shell loop performs the shared-file rename from inside the
new directory:

```bash
for file in *_s*.sst; do
	mv "$file" "$(printf '%s\n' "$file" | sed 's/_s.*/.sst/')"
done
```

## Checkpoints

A full checkpoint is a consistent, directly usable RocksDB directory. RocksDB
normally hard-links immutable SST files when the destination permits it, so a
checkpoint can be quick to create and initially consumes little additional
space. Copy it to independent storage if it must survive loss of the database
disk.

Create a checkpoint with the default settings:

```text
!admin server checkpoint-database
```

Without a path, Tuwunel creates
`<database_path>/checkpoint-<unix_timestamp>`. An explicit destination is often
more convenient for an external backup volume:

```text
!admin server checkpoint-database --path /var/backups/tuwunel/checkpoint-2026-08-22
```

The destination must be new. Tuwunel does not overwrite an existing directory.
The server does not track checkpoint directories or apply retention to them.

### Checkpoint options

`--log-size [bytes]` controls the write-ahead log threshold used for a full
database checkpoint. Omitting the option, writing it without a value, or
setting it to zero forces RocksDB to flush as needed before creating the
checkpoint. Keep this default unless retaining recent writes through copied WAL
files is a deliberate part of the backup design.

`--map <name>` exports one column family instead of the complete database.
`--column` is an alias for the same option. A map export always flushes that
column family, does not use `--log-size`, and is not a complete server backup.

### Deleting a checkpoint

A checkpoint has no registration or reference in Tuwunel. After it has expired
or been copied and verified elsewhere, remove its directory with normal
filesystem tools. Removing a checkpoint safely releases its hard links without
deleting the live database files.

> [!WARNING]
> Confirm the exact path before removing it. Never remove files from the live
> `database_path` individually. For a default checkpoint, the complete
> `checkpoint-<unix_timestamp>` child directory is the deletion boundary.

For example:

```bash
rm -r /var/lib/tuwunel/checkpoint-1755850800
```

### Restoring a checkpoint

Stop Tuwunel before opening or restoring a checkpoint. Either copy the complete
checkpoint into a new database directory and point `database_path` to it, or
replace the old database directory only after preserving it for rollback.
Restore directory ownership for the service account and restore media
separately. Clear the restored one-time keys as described in
[One-time keys after a restore](#one-time-keys-after-a-restore), and advance
the restored count as described in
[Sync tokens after a restore](#sync-tokens-after-a-restore). Then start
Tuwunel and verify the server before deleting the previous database or source
checkpoint.

### Scheduling checkpoints with a signal

On Unix systems, `admin_signal_execute` runs its configured admin commands when
Tuwunel receives `SIGUSR2`. Command strings omit the `!admin` prefix. This
configuration creates a timestamped checkpoint inside `database_path` for each
signal:

```toml
admin_signal_execute = ["server checkpoint-database"]
```

The setting is reloadable. After reloading the configuration or restarting the
server, test it once with systemd:

```bash
systemctl kill --kill-whom=main --signal=USR2 tuwunel.service
```

Tuwunel logs each command's result with its output: an INFO entry when the
command succeeds and an ERROR entry when it fails. A build with the admin
console prints the result instead when its standard input is a terminal and
systemd did not start it. Successful signal delivery only confirms that systemd
sent the signal, so check the log and confirm that the new checkpoint directory
exists.

In 2.1.0 and earlier, the release packages and container images print the
result on standard output instead of logging it, and log no ERROR entry of
their own when a command fails. Under systemd, read that output with
`journalctl -a -u tuwunel.service`. With Docker, it appears in `docker logs`.
The Arch package's unit sends standard output to `/dev/tty25`.

A root-owned cron file can request a checkpoint every day at 03:00 in the cron
daemon's local timezone:

```cron
# /etc/cron.d/tuwunel-checkpoint
SHELL=/bin/sh
PATH=/usr/bin:/bin

0 3 * * * root systemctl kill --kill-whom=main --signal=USR2 tuwunel.service
```

Adjust the unit name for the installation. Cron only triggers creation; it does
not copy, verify, or expire checkpoints. Add a separate retention process after
the checkpoints have reached their independent backup destination.

#### Waiting for a scheduled checkpoint

Once a checkpoint's directory exists, every file of the checkpoint is in place.
RocksDB writes the files into a temporary `<path>.tmp` directory beside the
destination and renames it to the destination when they are all written. It
then syncs the directory, and if that fails, the command still logs an ERROR
entry. A script can wait for the directory before copying the checkpoint. To
confirm that the command succeeded, check the log.

Give the command a fixed destination so the script knows which directory to
wait for:

```toml
admin_signal_execute = ["server checkpoint-database --path /var/lib/tuwunel/checkpoint-scheduled"]
```

Because the destination must be new, each finished checkpoint has to be moved
or removed before the next signal. Run one copy of this script at a time, and
let it finish copying and removing the checkpoint before the next run starts.
It refuses to run while the previous checkpoint is still there, requests a new
one, and waits up to an hour for it:

```sh
#!/bin/sh
set -eu

checkpoint=/var/lib/tuwunel/checkpoint-scheduled

if [ -e "$checkpoint" ]; then
	echo "$checkpoint still exists; move or remove it first." >&2
	exit 1
fi

systemctl kill --kill-whom=main --signal=USR2 tuwunel.service

waited=0
until [ -d "$checkpoint" ]; do
	if [ "$waited" -ge 3600 ]; then
		echo "No checkpoint after an hour; check the Tuwunel log." >&2
		exit 1
	fi
	sleep 10
	waited=$((waited + 10))
done

# Copy "$checkpoint" to independent storage here, then remove it.
```

Run the script from cron in place of the `systemctl kill` line above.

## Offline backups

For the simplest database copy, stop Tuwunel and copy the entire
`database_path` to independent storage. The copied RocksDB directory can be
restored without conversion. Copy the `media/` directory and any external media
storage providers as part of the same backup set.

After restoring a copy, clear its one-time keys and advance its count before
starting the service, as described in
[One-time keys after a restore](#one-time-keys-after-a-restore) and
[Sync tokens after a restore](#sync-tokens-after-a-restore).

## One-time keys after a restore

Devices upload one-time keys for end-to-end encryption. Restoring a managed
backup, a checkpoint, or an offline copy puts the keys claimed since the copy
was made back into the pool of available keys. The server would issue them
again, but their devices discarded the private halves when they first used
them, so a message encrypted with a reissued key cannot be decrypted. Clear
the pool before the restored server serves clients.

For a managed backup, use this command while the normal service is stopped.
It clears the keys in the one-time restore process before shutting it down:

```bash
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml --restore-backup \
	--maintenance --execute "users clear-one-time-keys" \
	--execute "server advance-count" --execute "server shutdown"
```

For a checkpoint or an offline copy, run the same one-time process without
`--restore-backup` after the files are in place and before starting the
service:

```bash
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml \
	--maintenance --execute "users clear-one-time-keys" \
	--execute "server advance-count" --execute "server shutdown"
```

The command reports how many keys it cleared and from how many devices. If
clearing fails, keep the normal service stopped, resolve the reported error,
and retry. An interrupted clearing leaves the pool intact for a retry.

If the restored server is already running, issue the same command in the admin
room as soon as possible:

```text
!admin users clear-one-time-keys
```

Each client sees a count of zero at its next sync and uploads new keys. Until
then a claim is served the device's fallback key, which the command keeps. A
device that never syncs, such as a dehydrated device, keeps only its fallback
key until its owner replaces it. A restored fallback key can itself be stale:
a client that rotated its fallback key after the backup was made no longer
holds the restored one, and clearing one-time keys does not change that.

## Sync tokens after a restore

Every event, to-device message and key change the server stores is numbered
by one global count, and the tokens clients sync from are positions in it.
Restoring a backup takes the count back to the backup's, while devices keep
the tokens they were issued since. The server would then number new events
beneath those tokens, and a device that asks for what is newer than its token
never receives them. To-device messages are lost outright: a device that
acknowledges a later token deletes the messages numbered before it unread, and
room keys travel as to-device messages, so a device stops decrypting new
messages until the count passes its token. Sliding sync answers an unknown
`pos` with `M_UNKNOWN_POS`, and the client starts a new connection, but the
to-device extension's token is kept across connections and is not reset.

Advance the count past every token issued before the restore, in the same
one-time process that clears the one-time keys:

```bash
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml \
	--maintenance --execute "server advance-count" --execute "server shutdown"
```

Without a value, the command advances the count to the current time in
milliseconds since the Unix epoch. That is past every token the backup's server
issued unless it dispatched more than one count per millisecond, on average,
since its count was last advanced; a count already past it is left as it is.
A value can be given instead:

```text
!admin server advance-count 1800000000000
```

The command reports the count before and after. Messages written between the
restore and the advance are not recovered by it; run it before the restored
server serves clients.
