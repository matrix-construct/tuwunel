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

## Disk ran out of space and now server livelocks with 100% CPU on startup

If the disk fills up while Tuwunel is running, a write to one of the
database's logs can fail partway and leave that log damaged. Tuwunel keeps
running, and the damage only shows at the next start: Tuwunel freezes, using
one CPU core at 100%, and never logs `Opened database.`. To avoid that, free up
space first, then run `!admin query raw flush` in the admin room or the server
console before you stop or restart Tuwunel. That saves everything held in
memory to the database files and retires the damaged log, so the next start
does not read it.

If Tuwunel already freezes on startup, the steps below fix it. Freeing space
and restarting does not help, and neither do the recovery modes or repair tools
under
[Database corruption](#database-corruption), because they all get stuck on the
same file.

That file is one of the database's write-ahead logs (its journal of recent
changes), the numbered `.log` files at the top of the database directory. When
the disk filled, one of them was written out of step, and RocksDB loops on it
forever instead of reporting the damage. The fix is to find that file and
replace its contents with zeros, keeping its size.

> [!IMPORTANT]
> Before step 1, free up disk space. If you have room for a copy, back up the
> whole database directory too.

**1. Find the stuck file.** Start the server and wait until one core is at
100%. While it spins, the stuck file is the only `.log` file it has open. The
commands below list it. If they print nothing, the server is not stuck yet, so
wait longer. With Docker, run the command on the host (the image has no shell),
replacing `<container>` with your container's name:

```
sudo ls -l /proc/$(sudo docker inspect -f '{{.State.Pid}}' <container>)/fd | grep '\.log'
```

With the systemd service:

```
sudo ls -l /proc/$(systemctl show -P MainPID tuwunel)/fd | grep '\.log'
```

The output ends with an arrow and the file's path, for example
`-> /var/lib/tuwunel/821827.log`. That folder is the database directory. Under
Docker the path is inside the container. To find the same folder on the host,
run `docker inspect -f '{{json .Mounts}}' <container>` and pick the mount whose
`Destination` begins that path (the longest one, if several do). On the host,
the folder is that mount's `Source` followed by the rest of the path. For
example, with `Destination` `/data` and `Source` `/srv/matrix`, the folder
`/data/tuwunel` is `/srv/matrix/tuwunel` on the host.

**2. Stop the server.** It writes nothing while it is stuck, so stopping it
without waiting is safe: `docker stop -t 0 <container>`. With systemd,
`sudo systemctl stop tuwunel` also works, but it can take up to two minutes
because a stuck server does not respond to a normal stop request.

**3. Keep a copy of the file, then replace it with zeros of the same size.** Do
not move or delete the file. The database directory is often readable only by
root, so open a root shell there first (`sudo -i`, then `cd` to the directory
from step 1). Then run these commands, with `f=` set to the file name from
step 1. If the copy or the size lookup fails, they stop before the file is
changed. Each run gives its copy a new, unique name, so running them again
never replaces an earlier copy:

```
f=821827.log
b=$(mktemp ~/"$f".bak.XXXXXX) &&
cp "$f" "$b" &&
size=$(stat -c %s "$f") &&
truncate -s 0 "$f" &&
truncate -s "$size" "$f"
```

Keep the copy outside the database directory. The server moves old logs into
`archive/` and replaces any file of the same name there.

Moving or deleting the file does not work because the database keeps a record
of each finished log and its size. It refuses to start with
`Corruption: Missing WAL with log number` when one is missing, or with
`Corruption: Size mismatch` when one is shorter. A file of zeros at the
original size passes that check, and RocksDB skips the zeros instead of getting
stuck on them.

**4. Start the server normally** (`docker start <container>` or
`sudo systemctl start tuwunel`). `Opened database.` appears in the log,
followed by the rest of the startup.

What is lost is whatever that one file held that had not yet been saved
elsewhere in the database: the activity from shortly before the disk filled. If
the server still does not start, keep the copy and ask in the Tuwunel support
room.

## Server restarts endlessly without an error (exit code 132)

The server exits at every start without logging an error, at once or within a
few seconds, and Docker or systemd restarts it in a loop. On a new install it
can begin as soon as the first account is created. Check how the process exits:

```
docker inspect -f '{{.State.ExitCode}}' <container>
```

With systemd, `systemctl status tuwunel` shows `status=4/ILL` in place of exit
code 132.

Exit code 132 (or `status=4/ILL`) means the process ran an instruction your CPU
could not execute. It happens when the build you installed needs instructions
your CPU lacks. This applies to x86_64 CPUs only. If the exit code differs and
the server prints no error about processor instructions, the cause is something
else, so ask in the Tuwunel support room.

To fix it, switch to the `x86_64-v1` build of the same version, which runs on
any 64-bit x86 CPU. For Docker, that is the tag ending in
`-release-default-x86_64-v1-linux-gnu`, for example (use your own version in
place of `v2.1.0`):

```
image: jevolk/tuwunel:v2.1.0-release-default-x86_64-v1-linux-gnu
```

If you use `latest` or another tag without a CPU level in its name, change the
image to the `x86_64-v1` tag instead. For packages and binaries, download the
release files with `x86_64-v1` in their name.
[Older CPUs and virtual machines](../deploying/docker.md#older-cpus-and-virtual-machines)
describes the levels. If the `x86_64-v1` build exits the same way, the cause
is something else, so ask in the Tuwunel support room.

In a virtual machine, you can instead set the machine's CPU type to pass
through the host CPU, if the host CPU has the instructions.

> [!IMPORTANT]
> If the crash happened during the server's very first start, setup did not
> finish. The admin room was never created, and the first account does not
> become an admin. On a new install, start the `x86_64-v1` build with an empty
> database and register again.

The `x86_64-v2` and `x86_64-v3` builds need instructions that older and
low-power CPUs lack, and that a virtual machine can hide. In Tuwunel 2.1.1 and
earlier, they also use the `pclmulqdq` instruction for RocksDB's checksums
without checking for it. Those builds can crash on a CPU that otherwise meets
their level, the first time the server writes a large enough record. To check
for that case, run:

```
grep -c pclmulqdq /proc/cpuinfo
```

A count of `0` means your CPU lacks it.

Releases after 2.1.1 do not use `pclmulqdq`. They also check the CPU when they
start. If the CPU lacks an instruction, they stop with an error that begins
`This build uses processor instructions that this CPU does not support` and
names the missing instructions. Part of the program runs before that check, so
a build that is too new for the CPU can still exit with code 132 and no error.

## Database corruption

Database corruption has many causes, and there are several ways to recover,
from a full recovery down to salvaging what data you can. Follow the steps
below from the top and stop as soon as the server starts. Each step explains
what it costs you.

If the server hangs on startup after the disk filled, with one CPU core at 100%
and no `Opened database.` log message, these steps will not help. See
[Disk ran out of space and now server livelocks with 100% CPU on startup](#disk-ran-out-of-space-and-now-server-livelocks-with-100-cpu-on-startup).

> [!TIP]
> All command-line `-O` options can be expressed as environment variables or in
> the config file based on your deployment's requirements. `--maintenance`
> turns off `listening` and `startup_netburst` unless the configuration sets
> them. Storage providers skip their startup checks when maintenance mode is
> active. The Docker image has no shell, so `docker exec` cannot run these
> commands. Stop the container, then start it with the options after the image
> name in a `docker run` command (with the same volumes and config as your
> normal setup), or run
> `docker compose run --rm <service> --maintenance -O rocksdb_recovery_mode=0`.

> [!IMPORTANT]
> Always create a backup of the database before running any operation. This
> matters most for steps 3 and above.

> [!NOTE]
> Steps 0 to 2 work as described only when `rocksdb_paranoid_file_checks` is
> `true`, and it is `false` by default. With the default, modes 0, 1 and 2 skip
> a damaged record in a write-ahead log (the journal RocksDB replays at startup)
> and keep reading, as step 3 does. The skipped data can include intact records
> near the damage. So a server that starts in step 0 may already have lost
> records, step 1 can drop more than the most recent record, and step 2 does not
> stop at the damage.

**0. Start the server with the following options:**

`tuwunel --maintenance -O rocksdb_recovery_mode=0`

This step is a control, not a recovery method. With
`rocksdb_paranoid_file_checks` set to `true`, a server that starts means one of
two things. Either RocksDB found no damage in the write-ahead logs, or the
corruption is deep and RocksDB reports it with specific corruption errors while
the server runs. If you are certain the corruption is deep, skip to step 4.
Otherwise you are finished.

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
