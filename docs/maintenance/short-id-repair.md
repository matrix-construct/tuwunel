# Short ID Repair

This page applies to databases created before 1.9.4. A database created by
1.9.4 or later skips all of it.

Short ids are the compact numbers the database stores in place of event ids
and, until its room state is migrated, state keys. Releases before 1.9.4 could
leave damage in them, so the first start on 1.9.4 or later checks them once and
repairs what it finds. You do not start this repair and cannot schedule it. You
wait for it to finish. Most databases need only a quick check, but some run a
full repair, which holds the first start for longer.

## Applicability

| Database | What its first start on 1.9.4 or later runs |
|---|---|
| Created by 1.9.4 or later | Nothing. A new database is recorded as clean when it is created. |
| Already has a recorded outcome from 1.9.4 or later | Nothing. The [outcome](#outcomes) is final. |
| Started on 1.9.0 to 1.9.3 | A quick check that reads each of the four short id tables at most once. If the tables disagree, the full repair follows. If the earlier release declined its own repair or did not finish it, the full repair runs without the check. |
| Last started on a release before 1.9.0, or migrated from conduwuit, Conduit or a fork | The full repair. |

The repair runs only when the database is writable and `database_migrations` is
enabled, which is the default. Otherwise the server skips it and tries again at
the next start that meets both conditions.

## During startup

The repair runs before the other database migrations and before the server opens
its listener, so the server does not answer requests until it finishes. It
reports progress the same way as any other migration. See
[the systemd service](../deploying/generic.md#setting-up-a-systemd-service) and
[stopping a container during a migration](../deploying/docker.md#stopping-during-a-migration).
The step is named `repair_short_injectivity_seen`. The quick check reports the
step alone, with a position that climbs across the four tables. The full repair
adds the pass it is in: `short ids`, `state snapshots`, `unreachable states`,
`rooms`, `references` and `verify`.

The quick check stops as soon as it finds a disagreement. The full repair does
more:

1. It discards the cached auth chains, which the server rebuilds as it needs
   them.
2. It repairs the short id tables so each event id and state key maps to one
   short id and back.
3. It rewrites stored room states that name a damaged short id.
4. It removes room states that nothing refers to any more.
5. It cleans up short room ids that purged rooms left behind.
6. It reads the tables, the room states and the rooms again to verify the
   result.

Both take longer the larger the database is. On a large database the full
repair can take many minutes.

### If the repair stops early

A stop request or a failure ends the repair without recording an outcome. After
a failure, startup continues without the repair. The next start runs it again
from the beginning, and each start pays that cost until one records an outcome.

The server migrates the room state to its current format after the repair, in
the same start. Migrated state uses neither the old room states nor the state
key table, so a repair that runs after that migration does less:

- The full repair leaves out steps 3 and 4, along with their `state snapshots`
  and `unreachable states` passes. Its other steps cover event ids and short
  room ids only.
- The quick check reads only the two event id tables, and its position climbs
  across those two.

## Outcomes

The repair records one of three outcomes.

| Outcome | What it means |
|---|---|
| Clean | The repair verified that nothing is left to repair. A new database is recorded as clean without a scan. |
| Settled | The quick check found that the tables agree after the repair of a release from 1.9.0 to 1.9.3. |
| Unfinished | The repair could not establish what some rows should be. It leaves each such row as it is rather than guess, and records how many it left of each kind. |

The outcome is final. No later start runs the repair again, and
`!admin integrity repair short-ids` refuses to schedule it. After it records an
outcome, the server also writes the markers releases 1.9.0 to 1.9.3 look for, so
starting one of those releases on the database later does not run their own
repair. That holds until the room state has migrated. The migration is one-way:
a release from before it refuses the database, and going back takes a backup
from before the upgrade.

### Checking what an unfinished repair left

Run the `short-ids` integrity check with the server stopped. The check compares
data across database columns, so it runs only when the database is opened
read-only. [Checking with the server stopped](../maintenance.md#checking-with-the-server-stopped)
explains the steps. For a systemd installation, name the check after
`integrity check`:

```bash
systemctl stop tuwunel
sudo -u tuwunel tuwunel --config /etc/tuwunel/tuwunel.toml --read-only \
	--execute "integrity check short-ids" --execute "server shutdown"
systemctl start tuwunel
```

The check reports the defects the repair's verification would find in the
database as it stands. It lists each once and names it by its kind. Once the
room state has migrated, it reports on event ids and short room ids only. Add
`--limit N` after the check name to show up to `N` findings (`8` by default).

The counts the repair recorded can be higher than what the check lists, even on
an unchanged database. For the event id and state key tables, verification
counts each malformed row a second time in a total. It also keeps what the
repair could not rule out before its own writes.

## Log lines

Search the server log for these lines.

| Log line | Meaning |
|---|---|
| `Short id families verified; the superseded repair's settlement stands.` | The check found that the tables agree. Nothing more runs. |
| `Short id families disagree after the superseded repair; running the full repair.` | The full repair follows. |
| `Short id family check failed; running the full repair.` | The check failed with the error shown. The full repair follows. |
| `Injectivity repair verified; ...` | The full repair finished. `outcome.counts` lists what is left of each kind; all zeros means clean. |
| `Injectivity repair interrupted; completion remains unestablished.` | A stop request or the error shown ended the repair. The next start runs it again. |
| `Injectivity repair cannot run on a read-only or secondary database.` | The repair was skipped. The next writable start runs it. |
| `Injectivity settlement record failed; the check repeats on the next start.` | The check found that the tables agree, but the outcome could not be recorded. |
