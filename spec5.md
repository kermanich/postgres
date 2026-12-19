# postgres, build 5: production on your own machines

Status: scope, interfaces and final test are fixed, 2026-12-19. Details follow from `LESSONS4.md`.

Adds the class `production`: three copies on three machines, no confirmed commit lost when one machine dies, restore to any second. The design is [`postgres.md`](https://github.com/kermanich/design/blob/main/base-resources/postgres.md) sections 6 and 7; this document says what is built first.

## 1. Scope

**In:** Patroni with etcd beside each copy, quorum commit, failover without the core, pgBackRest to a `Bucket`, restore to a new database, weekly restore test, minor updates, switch over, rebuild of a copy.
**Out:** major versions and other migrations between classes, pooling, `readers`, region followers, RDS.

## 2. Parts per copy

One copy of a `StatefulService` with `order: owner`: PostgreSQL 18, Patroni, an etcd member, pgBackRest, and our **copy agent** in Rust. Two local volumes, data and WAL. The images are built by us from pinned sources and are part of the installation bundle.

The engine never decides who is primary. It writes desired state and reads the truth from the copy agents. With the engine and the core switched off, failover must still work.

## 3. Settings that carry the promise

`synchronous_mode: quorum`, `synchronous_node_count: 1`, `synchronous_mode_strict: true`, `failsafe_mode: true`, `check_timeline: true`, `ttl: 30`, `loop_wait: 10`, `retry_timeout: 10`, `primary_start_timeout: 30`.

A user cannot change them. A test reads them back from the running system after every change.

## 4. Address

`orders.postgres.…` follows the primary. Nodes with clients ask the three copies directly who leads, once a second, accept only an answer with the highest timeline, and cut old connections on a change. Nothing in this path needs the core.

## 5. Backup and restore

- WAL continuously, a full backup weekly, differences daily, encrypted before it leaves the machine.
- The key is in OpenBao **and** in the recovery kit. A backup whose key lives only in the cluster it protects is refused by the plan. So is a `Bucket` that lives on the same machines, unless it has a copy elsewhere; the plan then says what is not covered.
- `restore at=<moment>` always makes a new database and proposes a switch. It never writes over the old one.
- **Restore test every week:** a random moment, on a temporary server, `pg_amcheck`, read every row, record the duration. No success for 14 days: the promise `restoreWindow` counts as broken, and plans that need it fail.

## 6. Never start empty

`initdb` is allowed once, only if status, etcd and backup repository all have no history. A copy whose system identifier differs stops. If all copies are gone the state is `Missing`, and a person decides.

## 7. Final test

On three VMs, with a program that writes numbered rows and remembers which were confirmed:

1. Cut the power of the primary 50 times. **No confirmed row is missing.** Writes return within 60 s *(target)*.
2. Cut the network of the primary instead. It confirms nothing while cut off, and there are never two that accept writes.
3. The same with core, OpenBao and engine switched off.
4. Freeze the primary for 2 minutes and let it continue. No row is lost.
5. Both standbys gone: reads work, writes wait, and nothing is confirmed.
6. Restore to 20 random moments. The content matches what was confirmed at that time.
7. Delete one volume. The copy is rebuilt and never becomes an empty primary.
8. Fill the WAL volume. No failover, a clear alarm, and recovery after it grows.
9. A minor update under load: less than 10 s without writes *(target)*.

## 8. Prior art to read before coding

Patroni at the commit named in `postgres.md`: `ha.py`, `quorum.py`, failsafe. CloudNativePG: how it keeps an empty volume from becoming primary. The pgBackRest manual on `archive-push-queue-max`. Record file and commit here.

## 9. Order of work and cut list

One agent, 8 hours. Tests 1 and 2 must run by hour 4, because they decide whether the rest is worth doing.

**Cut first:** minor updates, the weekly schedule (the restore test itself stays), extensions with preloading.
**Never cut:** tests 1, 2, 3 and 6.

Size: 5,000–6,000 lines including tests *(estimate)*.
