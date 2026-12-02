# RocksDB

## Disk fills up but the database does not appear to grow

On btrfs, `du` can report a database of a few hundred megabytes while `df`
shows tens of gigabytes consumed and still climbing. RocksDB preallocates its
write-ahead logs with `fallocate(2)`, and Copy-on-Write keeps the whole
preallocated extent pinned after the log is truncated on close, so the space a
file occupies bears no relation to its length.
Set `rocksdb_allow_fallocate = false`; see
[the btrfs section of maintenance](../maintenance.md#btrfs) for how to confirm the
diagnosis and reclaim the space.

## Database corruption

Database corruption has many causes, and there are several ways to recover,
from a full recovery down to salvaging what data you can. Follow the steps
below from the top and stop as soon as the server starts. Each step explains
what it costs you.

> [!TIP]
> All command-line `-O` options can be expressed as environment variables or in
> the config file based on your deployment's requirements. `--maintenance`
> turns off `listening` and `startup_netburst` unless the configuration sets
> them. Storage providers skip their startup checks when maintenance mode is
> active.

> [!IMPORTANT]
> Always create a backup of the database before running any operation. This
> matters most for steps 3 and above.

**0. Start the server with the following options:**

`tuwunel --maintenance -O rocksdb_recovery_mode=0`

This step is a control, not a recovery method. If the server starts, either you
have no corruption, or the corruption is deep and RocksDB reports it with
specific corruption errors while the server runs. If you are certain the
corruption is deep, skip to step 4. Otherwise you are finished, and nothing was
modified.

**1. Start the server in Tolerate-Corrupted-Tail-Records mode:**

`tuwunel --maintenance -O rocksdb_recovery_mode=1`

The most common cause of corruption is a loss of power to the hardware. An
application crash can also cause it, but less often. This mode drops the most
recently written record. That loss is very unlikely to affect the server. Often
the same data is requested again over federation or replaced by a client. In the
worst case, clients need to clear their cache and reload. If the server starts,
you are finished.

**2. Start the server in Point-In-Time mode:**

`tuwunel --maintenance -O rocksdb_recovery_mode=2`

This mode handles more severe cases than step 1. It discards the most recent
records back to the point where there is no corruption. That loss is very
unlikely to affect the server, but clients are more likely than in step 1 to
need to clear their cache and reload to resynchronize with it.

**3. Start the server in Skip-Any-Corrupted-Record mode:**

> [!WARNING]
> Salvage mode can damage the server's ability to function. We cannot provide
> support for users who have entered this mode.

`tuwunel --maintenance -O rocksdb_recovery_mode=3`

This mode handles the most severe cases, and the database will be
inconsistent afterward. In the best case the server keeps working without
notable problems, but the effect is impossible to predict. If the server
starts, immediately export your messages, encryption keys and other data, and
prepare to reinstall.

**4. Start the server in repair mode.**

> [!WARNING]
> Salvage mode can damage the server's ability to function. We cannot provide
> support for users who have entered this mode.

> [!CAUTION]
> Always create a backup of the database before entering this mode. The repair
> is not configurable and not interactive. It may automatically remove more
> data than anticipated, preventing further salvage efforts.

`tuwunel --maintenance -O rocksdb_repair=true`

Use this for corruption in the bulk database tables, which no journal covers.
It leaves the database inconsistent and unpredictable. Depending on which
records were dropped, such as old historical records, the server may keep
operating. The impact is impossible to assess in advance, so after a successful
start, export your data before you reinstall.

Once finished, restart the server without `rocksdb_repair`. If no errors
persist, restart the server again without maintenance mode.

**5. Use an external repair tool.**

> [!WARNING]
> Salvage mode can damage the server's ability to function. We cannot provide
> support for users who have entered this mode.

```
git clone https://github.com/facebook/rocksdb
cd rocksdb
make -j$(nproc) ldb
./ldb repair --db=/var/lib/tuwunel/ 2>./repair-log.txt
```

Use this when repair mode in step 4 failed or produced unexpected results.
The `--db` path is the database directory, so change it if yours is elsewhere.
