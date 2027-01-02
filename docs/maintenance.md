# Maintaining your Tuwunel setup

## Moderation

The [Policy and Moderation](moderation.md) chapter covers admin room commands
and server blocklists. Commands that take a list of rooms, users or media, such
as `ban-list-of-rooms`, are explained in
[Admin Commands](moderation/admin-commands.md).

## Database (RocksDB)

Tuwunel stores its data in RocksDB, and you need to do very little to look
after it. [Compaction][rocksdb-compaction], the background work that merges
and cleans up data files, runs automatically on thresholds tuned for Tuwunel to
keep I/O overhead low. Do not run compaction by hand or on a timer. It adds
unnecessary I/O. RocksDB is built with io_uring support via liburing for
improved read performance.

RocksDB troubleshooting can be found
[on the RocksDB troubleshooting page](troubleshooting/rocksdb.md).

### Compression

You can change some RocksDB settings, such as the compression method. See the
RocksDB section in the [example config](configuration/examples.md).

btrfs users have reported that database compression does not need to be disabled
on Tuwunel, because the filesystem does not compress these files. To check, run
`filefrag -v` on a `.SST` file in your database and confirm the
`physical_offset` values match (no filesystem compression). Filesystem
compression on the database is very important to avoid. It can render unbuffered
Direct IO inoperable and significantly slow down reads and writes. See
<https://btrfs.readthedocs.io/en/latest/Compression.html#compatibility>

> [!IMPORTANT]
> Compression is done using the COW mechanism so it’s incompatible with
> nodatacow. Direct IO read works on compressed files but will fall back to
> buffered writes and leads to no compression even if force compression is set.
> Currently nodatasum and compression don’t work together.

### btrfs

btrfs is Copy-on-Write, which interacts badly with the way RocksDB allocates
its write-ahead logs. Set `rocksdb_allow_fallocate = false` in `tuwunel.toml`.
Preallocation cannot reserve in-place write space on a CoW filesystem anyway,
so there is nothing to lose by turning it off there. Tuwunel warns at startup
when `database_path` is on btrfs and the option is still enabled.

RocksDB preallocates each WAL with `fallocate(2)`, writes to it, then truncates
it to the written length on close. btrfs does not split the preallocated extent
on truncation: for as long as the file references any part of it, the whole
extent stays allocated. A WAL holding a few kilobytes of records can pin tens
of megabytes of disk this way.

Obsolete WALs compound it. They are moved to `database_path/archive` and reaped
only once the archive passes 1 GB, which RocksDB measures from the length of
the files rather than the space they occupy. Truncated WALs therefore sit there
far longer than their real cost warrants, and they accumulate quickly on a
server taking live traffic.

The gap between those two numbers is what makes this hard to recognize. `du`
reports the small one; only `df` or `btrfs filesystem usage` shows the disk
filling. `compsize` reports both for a directory. Defragmenting does not give
the space back, so the files have to be rewritten or removed: setting the
option stops any further growth, and an offline copy of `database_path` (see
[Offline backups](backups.md#offline-backups)) reclaims what has already
accumulated.

### ZFS

ZFS has several quirks that interact badly with RocksDB defaults. Apply both
the Tuwunel config changes and the dataset properties below.

In `tuwunel.toml`:

- `rocksdb_direct_io = false`. OpenZFS prior to 2.3 silently ignored
  `O_DIRECT` and fell back to buffered. OpenZFS 2.3+ honors `O_DIRECT` only
  when requests are page-aligned and a multiple of the recordsize, which
  RocksDB cannot guarantee.
- `rocksdb_allow_fallocate = false`. OpenZFS does not implement
  `fallocate(2)` preallocation; only `FALLOC_FL_PUNCH_HOLE` and
  `FALLOC_FL_ZERO_RANGE` are supported. Tuwunel warns at startup while this
  is left enabled on ZFS.
- Leave `rocksdb_optimize_for_spinning_disks = false` on NVMe or SSD pools,
  even when running on ZFS.

On the dataset hosting `database_path`:

| Property | Value | Reason |
|---|---|---|
| `recordsize` | `128K` (or `64K`) | Match RocksDB's working set. `16K` causes severe write amplification on compaction. |
| `primarycache` | `metadata` | Tuwunel's block cache already serves data; ARC caching of data duplicates RAM. |
| `compression` | `off` | RocksDB SSTs are already zstd-compressed by Tuwunel. |
| `atime` | `off` | Avoid an FS write per read. |
| `logbias` | `throughput` | Route ZIL through the normal txg path, which suits append-only WAL traffic. |

`recordsize` takes effect only on files written after the property is
changed. After adjusting it, dump the database (offline copy out, wipe the
dataset, copy back) so existing SSTs adopt the new recordsize. Without a
dump-and-reload, compaction will gradually rewrite into the new recordsize
over weeks; pre-existing files keep the old size in the meantime.

For sync write latency, in order of preference: a separate SLOG vdev, then
`logbias=throughput`, then `sync=disabled` (only if you accept that a host
crash may discard the WAL tail; Tuwunel recovers cleanly from this via
`rocksdb_recovery_mode=1`, the default).

### Power loss

By default Tuwunel answers a send as soon as the operating system holds the
event. The event then survives a crash of Tuwunel, but not a power loss, a
kernel crash or a hard stop of a virtual machine. Those can lose up to about
the last 35 seconds of events with Linux's default writeback settings, and
clients do not send an answered event again.

Set `rocksdb.fsync_local_events = true` in `tuwunel.toml` to write each event
your users send to the disk before it is answered. Sending then takes one fsync
longer, and events sent at the same moment wait for each other's fsync. On a
disk whose fsync takes 10 ms, all users together can send about 100 events a
second.

### Files in database

Do not touch any of the files in the database directory. The `.log` files in
it look like server logs or database logs, but they are RocksDB files that track
the write-ahead log (WAL). Deleting them can damage your database.

The only files you can safely delete are the `LOG` files (all caps). These are
the RocksDB telemetry files. Tuwunel already keeps only up to 3 of them, because
they are rarely useful unless you are troubleshooting something low-level. To
keep nearly none, see the `rocksdb_max_log_files` config option.

### Integrity checks

Use the `!admin integrity` commands in the admin room to check your database
for problems. The checks do not change the database.

1. Run `!admin integrity list` to see every check and what it verifies.
2. Run `!admin integrity check` to run every check available on the open
   database. To run only certain checks, add their names after the command.
   Add `--limit N` to show up to `N` findings from each check (`8` by default).

A check reports `clean` when it finds no problems. Otherwise, it reports
the number of findings and a sample, or `failed` with the error.

Checks marked `(read-only open)` compare data across database columns.
Writes during a check could look like defects, so these checks run only
when the database is opened read-only. On a writable database,
`!admin integrity check` skips them and lists them at the end. If you
request one by name, it reports that it needs a read-only open.

#### Checking with the server stopped

To run the `(read-only open)` checks, stop the server and open its database
read-only for the check.

> [!WARNING]
> Stop the server before opening its database read-only. RocksDB documents a
> read-only open beside a running server as undefined behavior, and Tuwunel
> does not refuse one.

Before you run the commands below, check your Tuwunel configuration file and
any `TUWUNEL_` environment variables. An explicit setting takes precedence over
`--read-only`, and two settings matter here:

- `read_only = false` under `[global.rocksdb]` keeps the database writable. The
  read-only open checks are then reported as skipped.
- `database_migrations = true` keeps startup migrations on, and they cannot run
  on a read-only database.

For the offline run, remove such a setting, or override it by adding
`-O rocksdb.read_only=true` or `-O database_migrations=false` to the command.

For a systemd installation, run the following commands on the server host.
The example uses the `tuwunel` service and user, and the configuration file
`/etc/tuwunel/tuwunel.toml`. Adjust these to match your installation.

```bash
systemctl stop tuwunel
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml --read-only \
	--execute "integrity check" --execute "server shutdown"
systemctl start tuwunel
```

The temporary process prints the findings, then
`--execute "server shutdown"` shuts it down. The last command starts the
normal service again. The `--read-only` option opens the database read-only
and skips startup migrations, which write to the database. The settings above
can override both.

If startup reports that the required local state memo invalidation has not
run, start once normally, with a writable database and `database_migrations`
enabled, before trying again.

#### Scheduling a repair

To schedule a repair, run
`!admin integrity repair NAME --yes-i-know-what-im-doing` in the admin room.
Replace `NAME` with one of the supported check names below.

- `pdu-room-ids`
- `private-reads` (removes private read markers stored at a backfilled
  position; a marker whose value is too short to read stays for inspection)
- `highlight-keys`
- `relation-index`
- `thread-summaries` (also rebuilds the thread activity index)
- `thread-activity`

The repair runs on the next start with `database_migrations` enabled,
before the server begins serving. The command refuses to schedule a repair
without the confirmation flag, on a database it cannot write, or for a
check whose repair step is not safe to run twice. It gives the reason
when it refuses.

### Short ID repair

On the first start on 1.9.4 or later, the server checks the database's short
ids once. On some databases it then runs a longer repair that delays startup.
The [Short ID Repair](maintenance/short-id-repair.md) page covers which
databases run it, what it logs, and what it leaves behind. The `short-ids`
integrity check reports what the repair left, but you cannot schedule its repair
with the command above.

### Backups

Database backup, checkpoint, and restore procedures are documented on the
[Backups](backups.md) page.

## Media

Media still needs various work, however Tuwunel implements media deletion via:

- MXC URI or Event ID (unencrypted and attempts to find the MXC URI in the
event)
- Delete list of MXC URIs
- Delete remote media in the past `N` seconds/minutes via filesystem metadata on
the file created time (`btime`) or file modified time (`mtime`)

See the `!admin media` command for further information. All media in Tuwunel
is stored at `$DATABASE_DIR/media`. This will be configurable soon.

If you are finding yourself needing extensive granular control over media, we
recommend looking into [Matrix Media
Repo](https://github.com/t2bot/matrix-media-repo). Tuwunel intends to
implement various utilities for media, but MMR is dedicated to extensive media
management.

Built-in S3 support is also planned, but for now using a "S3 filesystem" on
`media/` works. Tuwunel also sends a `Cache-Control` header of 1 year and
immutable for all media requests (download and thumbnail) to reduce unnecessary
media requests from browsers, reduce bandwidth usage, and reduce load.

[rocksdb-compaction]: https://github.com/facebook/rocksdb/wiki/Compaction
