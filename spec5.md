# postgres, build 5: production on your own machines

Status: rewritten on 2026-12-22. **Only a part of step 1 is written** (section 11), and it has not run against a real server yet. Nothing else described here exists. Section 14 has the decisions. Numbers marked *(goal)* or *(estimate)* are not measured.

Adds the class `production`: three copies on three machines, no confirmed commit lost when one machine dies, restore to any second. The design is [`postgres.md`](https://github.com/kermanich/design/blob/main/base-resources/postgres.md). Two things differ from it: the copy agent and not the node agent ends a hung copy (section 4), and `from` in the spec instead of only an operation (section 7).

## 1. Scope

**In:** class `production` with one or three copies, failover without the core, backup to S3 or to an NFS folder elsewhere, restore to a new database, a weekly restore test, minor updates, switch over, rebuilding a copy, the way from `dev`.

**Out, but it must fit (section 10):** a standby in a second cluster, shared recovery markers.

**Out:** new major versions, `pooling`, `readers`, RDS, `kind: Migration`.

## 2. What runs in each copy

One copy of a `StatefulService` is **one container** with our **copy agent** (Rust) as its first program. The agent starts the others as its children and is the only one the rest of kermanich talks to. If the agent ends, the container ends, and Postgres with it. Two local volumes: `data` (with the small store of etcd) and `wal`.

| Part | Version | Licence | Maintained? (looked up 2026-12-22) | With `copies: 1` |
|---|---|---|---|---|
| PostgreSQL | 18.7, 2026-11-12, supported until 2030-11 | PostgreSQL | yes | yes |
| pgBackRest | 2.60.2, 2026-12-21. Never below 2.59.3, which fixed weak encryption keys | MIT | yes, with several sponsors since May 2026, but mostly one author. Fallback: WAL-G | yes |
| Copy agent | ours | Apache-2.0 | – | yes |
| Patroni | **5.0.0**, 2026-12-16, unmodified | MIT; needs Python 3.13, psycopg2 (LGPL), python-etcd (0.4.5, dormant) | yes | no |
| etcd | 3.6.18, 2026-12-16, unmodified | Apache-2.0 | yes | no |

Patroni elects the primary, with an etcd member beside each copy, as the design says. Failover works while the core is down. With one copy there is nothing to elect, so the agent runs Postgres itself.

### Which version of Patroni

Faults that could lose confirmed writes with quorum commit were fixed in the last weeks. We looked for each change in the code of both releases:

| Change | 4.1.6 | 5.0.0 |
|---|---|---|
| [3803](https://github.com/patroni/patroni/pull/3803): a copy on an older timeline no longer stands in the way of the healthiest one | yes | yes |
| [3815](https://github.com/patroni/patroni/pull/3815): a standby counts only when commits really wait for it | **no** | yes |
| [3837](https://github.com/patroni/patroni/pull/3837) (replaces 3817): the list of voters is loosened only after the standbys have caught up | **no** | yes |
| Strict mode never falls back to "any receiver will do" (`*`) | no | yes |

So it has to be **5.0.0, although it is a few days old**. That is a risk of its own. The gate below is the answer to it, and each later release of Patroni goes through the same gate.

Known and open: [3828](https://github.com/patroni/patroni/issues/3828). After two losses in a row, strict mode can stay without a primary although a good copy is there. Nothing is lost, but a person has to decide (`force-primary`, section 4). The report is about `synchronous_mode: true`; whether it also happens with `quorum` is a case for test B.

### A known hole, and what we do about it

- **[Patroni 3875](https://github.com/patroni/patroni/issues/3875), open.** A primary was frozen for longer than its lock is valid. Meanwhile another copy was promoted and confirmed writes. The first one wakes up, finds the lock absent, and writes it again. The confirmed writes of the other one are thrown away, also with quorum commit.
- **Why the lock is absent: [etcd 22714](https://github.com/etcd-io/etcd/issues/22714), open.** An etcd leader that was frozen too revokes locks that are valid. The fix, [22850](https://github.com/etcd-io/etcd/pull/22850), is not merged, and 3.6.18 and 3.7.5 do not contain it.
- **So it takes both on one machine:** the primary and the leader of etcd.

| Who measured | Leader of etcd beside the primary | Elsewhere |
|---|---|---|
| the author of 3875, with real faults | lost in 1 of 9, 2 of 7 and 1 of 4 runs | 0 of 4 |
| another user, in etcd 22714 | lost in 8 of 26 runs | 0 of 30 after moving the leader |

**What the maintainer of Patroni answers** ([2026-12-20](https://github.com/patroni/patroni/issues/3875#issuecomment-7886661769)): "the scenario is quite artificial, and we are not going to change Patroni for it". The rough numbers there assume 3 freezes longer than the lock per 100 cluster-years, no watchdog, and etcd on the three database machines, so that both leaders share a machine one time in three:

| | Cases in a million cluster-years |
|---|---|
| without the fix in etcd | about 1,000–3,000 |
| with the fix | about 0.0001 with three copies |

And: "Until then, keeping the etcd raft leader on a different host and site from the PostgreSQL primary should avoid the problem". The writing of an absent lock is there on purpose: a primary keeps its lock after one slow round, and failsafe mode relies on it. **So we do not patch it.** 1,000 to 3,000 in a million means one case in 300 to 1,000 years for one database.

We do three things, all with Patroni and etcd as published:

1. **The etcd leader is kept off the machine of the primary** (section 4).
2. **A guard before every rewind** (section 4). It is meant to keep the confirmed writes even if the first measure fails.
3. **A watch on 22850.** Test 4 of section 12 runs in the bad layout on purpose. When a new etcd no longer loses there, the fix has arrived. Before each release of ours somebody reads the two issues again.

**The gate.** Three copies go into production only after the disturbances 1 to 5 of section 12, 500 in all, without a lost row, and only if the same checker finds the known loss in the bad layout. If a row is lost, we look for the cause first. Only then a patch, or the way in the appendix, is considered.

### Also looked at

| Alternative | Why not |
|---|---|
| Our own election in the agent | a later way, see the appendix. Several thousand new lines without a year in production are the larger risk today |
| The store of the core elects | failover has to work while the core is down |
| Our own etcd interface for Patroni | new code in the most dangerous place, for the same lock |
| A moving address (VRRP) says who leads | holding an address does not prove having the data, and it needs one flat network |
| A replicated volume (Ceph) with one Postgres | possible later as a cheap shape. Failover needs proof that the old machine is off, and a recovery after a crash |
| CloudNativePG, Zalando's operator | need the Kubernetes API |
| Stolon | last commit in 2023 |
| pg_auto_failover | needs a monitor, which is one more thing to keep alive |
| Barman | GPL-3 |

### How the programs get into the container

| | An image of our own: the Postgres image and one layer on top | Mount our files into the unmodified image |
|---|---|---|
| New on the machines | nothing | a new way to bring files of a release into a container, on every machine |
| New Postgres version | the digest of the base changes, our layer stays | the digest changes |
| New Patroni or pgBackRest | a new layer | a new archive |
| Python with its packages, pgBackRest with its library | installed where they expect to be | need their own places and search paths |

**The first way**, agreed with the release. The layers of the Postgres image stay as they are, byte for byte. A small program of ours, `kermanich-postgres-image`, unpacks the listed Debian packages after checking their checksums (planned, step 2: so far it takes no packages), adds the agent and the licences, and writes one uncompressed layer with fixed order, owners and times. Two builds are equal, and no container builder is needed. It uses no network and no clock, and refuses a package that is not on the list. Steps 1 to 4 need only pgBackRest and the agent in it.

- The release writes the digest of the image into `images.json`. If that file is missing or cannot be read, the engine refuses `production` and says so. It never falls back to a tag or to another image.
- **A new release does not restart databases.** The image that a database runs is kept in its state and changes only as an ordered update.
- Without internet: (planned). There is no command yet that puts an image from a file into a registry.

## 3. The promise

**A confirmed commit is on disk on two machines. Losing any one machine loses no confirmed commit.** Exceptions, all part of Postgres. The guide for users has to list them:

- A session that sets `synchronous_commit` to `off` or `local` gives up the promise for itself.
- A commit that is **cancelled while it waits** (also by `statement_timeout`) is reported as done, with the warning `canceling wait for synchronous replication`. It may exist on one machine only. Our test program counts it as not confirmed.
- If the connection breaks during a commit, the outcome is unknown.
- Unlogged tables are empty after a failover.
- Reads: a program that is still connected to a cut-off old primary can read old data for up to about 30 s, until its lock has run out. It cannot confirm a write there.

With `copies: 1` the promise is smaller: the database survives the process, not the machine. Plan and status say so each time.

## 4. Failover

### Settings

`synchronous_mode: quorum`, `synchronous_node_count: 1`, `synchronous_mode_strict: true`, `failsafe_mode: true`, `check_timeline: true`, `ttl: 30`, `loop_wait: 10`, `retry_timeout: 10`, `primary_start_timeout: 30`, `use_pg_rewind: true`, `remove_data_directory_on_rewind_failure: false`, `remove_data_directory_on_diverged_timelines: false`.
Postgres: `synchronous_commit=on`, `fsync=on`, `full_page_writes=on`, `archive_mode=on`, data checksums.

Users cannot change them. The agent reads them back from the running system every minute, and a difference is an alert.

### Keeping the etcd leader off the primary's machine

- **Who:** the agent beside the primary. etcd accepts the order to hand over only on the leader itself, and that is on the same machine, so nobody else has to be reached.
- **When:** once a second, if the local etcd leads and the local Postgres is primary, or is about to be. It hands over to the member that is up and furthest along.
- **Before a promotion:** Patroni runs our `pre_promote` hook when a copy has the lock and is not promoted yet. The hook moves the etcd leader first. It has 3 s. If it cannot, the promotion goes on, because a database without a primary is worse than a rare risk, and the time for the alert below starts.
- **In the seconds between:** etcd may elect any member, also the one beside the primary. Until the next look, about 2 s *(goal)*, the bad layout exists. It does harm only if exactly then the whole machine freezes for longer than 30 s. The guard is meant for this case as well.
- **It cannot flap:** the leader is only moved away from the primary, never towards anything.
- **Alert:** both on one machine for more than 60 s, with the reason, for example "no other member is up". The time in the bad layout is counted and shown in the status, so that the claim can be checked.

### The guard: a promise from the other copy

The idea was to ask a second copy for a promise before a promotion: "I will not go back to the old primary". Patroni has a hook for asking (`pre_promote`). It has none for keeping the promise: after a wrong lock, Patroni on the other copies follows the old primary and rewinds them. **The rewind is the moment in which confirmed writes are lost**, and that step can be guarded without a patch: `postgresql.bin_name.pg_rewind` is a documented setting for the name of the program. We put our agent there. It asks before it calls the real one:

| The source has | Answer |
|---|---|
| the same or a higher timeline than this copy | rewind. This is the normal case, an old primary comes back |
| a lower one, and the third copy has nothing of the newer timeline | rewind. Nothing on it can have been confirmed, because that takes two copies |
| a lower one, and the third copy has part of the newer timeline | **refuse.** Writes on it may be confirmed |
| a lower one, and the third copy cannot be asked | refuse for now, ask again |

After a refusal nothing new is confirmed: the old primary needs a standby for that, and both refuse. The agents of the two tell the agent of the old primary. It ends Patroni and Postgres there and starts them again as a standby, and a copy with the newer timeline should win the next election. Every refusal is an alert.

This is a design, not a proven thing. Test B goes through each row of the table with the real `pg_rewind` and the real Patroni, and looks for a way around it.

### A hung copy

- The agent looks at the time of Patroni's last round. Older than 25 s while Postgres is primary: the agent ends Patroni and Postgres. This takes the place of a watchdog device, which would reset the whole machine with everyone else's work on it.
- If the whole container is frozen, the agent is frozen too. The others elect after 30 s. When the container wakes up, the agent sees the gap in its own clock and ends Patroni and Postgres before they go on, if it is fast enough. **This is a race and no protection**; the protection is the quorum, the place of the etcd leader, and the guard.
- The check `stuck` of the node agent starts a container again whose agent does not answer. It is a second line only: it waits while the machine is short of memory.
- A frozen virtual machine may not see a gap at all, if its clock stood still. The tests freeze both ways.

### What a person may do

`operate Postgres/orders force-primary`, with a signature, when no copy may be elected. The plan shows timeline and position of each copy that answers, and what may be missing.

## 5. How a program connects

Nothing changes for the program: `uses: [{ref: Postgres/orders, as: DB}]` gives the same variables as in `dev`, and `DB_HOST` stays the same for the life of the database. Added: `DB_CA` for `verify-full`.

- Each machine with callers asks the three copies about once a second who leads. It accepts only a copy that says it is primary and holds a valid lock, and of several the highest timeline. It sends new connections there and cuts the old ones. **The core is not needed.**
- If no copy answers, the last answer stays. A lower timeline than the last one never wins, also after a restart of the machine.
- **The address protects nothing.** An old primary that is cut off can still be reached by some callers. What keeps it from confirming a write is Postgres itself, which waits for a second copy (section 4).
- Programs have to connect again after a failover. The guide says so, and what to do with a commit whose answer was lost.
- The certificate comes from an authority of this one database, kept as a `Secret`. The 24-hour certificates of copies are not enough: they run out if OpenBao is away for a day, and the database would stop with them.

## 6. Backup

```yaml
kind: Postgres
name: orders
spec:
  class: production
  backup:
    to: {bucket: orders-backup, endpoint: https://s3.example.com, login: Secret/backup-login}
    window: 14d
```

- **Where to:** an S3 bucket, or a folder on an NFS server. Both have to be outside this installation. The plan refuses a `Bucket` of the same installation, unless it has a copy elsewhere.
- **What:** the log continuously, at least every 60 s; a full backup each week, a difference each day. From the primary, with low priority. Backups from a standby come later.
- **Encrypted before it leaves the machine** (pgBackRest, AES-256). The key is a `Secret`, and so it is part of the backup of the control plane. **A plan for `production` is refused if the control plane has no backup elsewhere**, because then the key could be lost together with the machines.
- **Against a thief or a mistake:** the bucket needs versions, and the login must not be allowed to delete versions. Both are checked at the first use and each day, by trying it on an object of ours. pgBackRest can read a bucket as it was at an earlier moment.
- **NFS** *(step 8)*: a database copy never mounts the folder, because a server that is away would hang it. A small copy of its own, the keeper, mounts it and receives the backups with TLS. If NFS is away, only the backups wait. A folder has no versions, so it protects less against a thief. The status says that.
- **Old versions have to go some day.** The login cannot remove them, so the server does, by a lifecycle rule. Versity's server 1.12.0 has none for a folder (looked up in its source, `backend/posix/posix.go`): there old versions pile up until somebody with the first login removes them. It also needs `--fsync`, or a confirmed object can be lost with the power. `e2e/backup/run.sh` tests this server, the rights and pgBackRest (not run yet).
- We never set `archive-push-queue-max`: it throws the log away and reports success.

**The gap after a failover.** With `archive_mode=on` a new primary does not archive what the old one had not yet sent. The agent of the new primary therefore compares the archive with its own log, sends what is missing, and only then calls the restore window whole. Standbys keep the log until it is in the archive.

**What a person sees:**

```
Postgres/orders   Ready   primary orders-2, 3 of 3 copies up to date
  backup          restore to any second from 2026-12-08 03:10 to 2026-12-22 14:31:40
  last full       2026-12-20 03:10, 41 GiB        last tested   2026-12-21 04:00, 18 min
```

| Behind | Shown | Alert |
|---|---|---|
| oldest log not sent > 5 min | condition `BackupBehind`, with the reason in plain words and the time left until the disk is full | – |
| > 15 min | the same | yes |
| WAL volume over 50 %, or a gap in the archive | the same, "restore is not possible between … and …" | urgent |
| no successful restore test for 14 days | `restoreWindow` is broken; plans that require it fail | yes |

The database keeps running in all these cases.

## 7. Restore

```yaml
kind: Postgres
name: orders-restored
spec:
  class: production
  from: Postgres/orders@2026-12-22T14:20:00Z
```

- **Always a new database.** The old one is never written over. `from` is read once, when the database is made, as with `Volume`, and cannot be changed later. The design feared that a restore in the spec could run twice. It cannot, because of the last point below. (planned) `kermanich operate Postgres/orders restore --at …` proposes this object.
- `from` can also name a bucket directly, for the day when the old installation is gone.
- Before it starts: is the moment inside the window, is the archive whole up to there, is there room. Afterwards the status shows the last transaction it contains and its time.
- Programs move over by changing `ref`. That is an ordinary commit with a plan.
- **`initdb` and `restore` run only if** the volumes are empty, no other copy answers with data, the status remembers no system identifier, and the place for backups has no history under this name. **"Cannot be read" counts as "has history":** the copy waits and says why. If all copies are gone the state is `Missing`, and a person decides.

**Restore test, each week:** a `Job` restores a random moment into scratch space, runs `pg_amcheck`, reads every row, and notes how long it took. It needs free space for the whole database on one machine. Without it, the test does not run and the status says so.

## 8. When things fail

"Lost" means confirmed commits. All times are goals until section 12 has measured them.

| What happens | Lost | Writes stop | Who decides |
|---|---|---|---|
| Machine of the primary dies | nothing | ≤ 60 s | the copies |
| Machine of a standby dies | nothing | no | nobody. A person confirms that the machine is gone, then `replace` builds a new copy |
| Primary is cut off, the others see each other | nothing | ≤ 60 s | the copies. The old one confirms nothing from the first moment |
| All three cut off from each other | nothing | until two see each other | the copies |
| Two losses in a row, and Patroni refuses the copy that is left (issue 3828) | nothing | until another one is back | a person may `force-primary` |
| Core, OpenBao or engine down | nothing | no; failover works | – |
| Primary hangs, or its machine is frozen | nothing | ≤ 60 s | the copies |
| WAL disk full | nothing | until there is room | **no failover**, the others fill up too. At 85 % the volume grows up to `maxSize` and an alert goes out; at 95 % programs may only read |
| Data disk broken | nothing | ≤ 60 s | the copy stops itself; then as "machine dies" |
| Both standbys gone | nothing | **until one is back** | a person may sign `allow-solo`: writes go on with one machine for a limited time |
| All copies gone | up to 60–90 s | until restored | a person. State `Missing`, never an empty database |
| An old primary comes back | nothing confirmed | no | the copies. `pg_rewind`, or a rebuild. Writes that were never confirmed go; their files are kept for 7 days |
| Machine is emptied or updated | nothing | ≤ 5 s | the engine hands over first, and only if the other two are up to date. If not, the update waits and says why |
| Minor version of Postgres | nothing | ≤ 5 s | in the `maintenance` window: standbys, hand over, old primary last |
| The whole site loses power | nothing | until two machines are up, and up to 2 min more without a core | the copies |
| Backup place away | nothing | no, until the WAL disk is full | alert with the time left |

With exactly three machines a lost one cannot be replaced elsewhere. The database runs on with two copies, and the next loss stops writes.

## 9. From `dev` to `production`

Change `class: dev` to `class: production` in Git. The reverse is refused.

1. The plan shows the size, the time without writes *(estimate from the size)*, and what blocks: extensions, too few machines, no place for backups.
2. The engine makes the new server and its first backup.
3. It closes the old database for writes, copies it with `pg_dump` and `pg_restore`, and compares every table by count and checksum.
4. **Any difference: the old one is opened again,** nothing was switched, and the status names the table.
5. Equal: consumers get the new address and start again one after the other, as with any changed `Secret`.
6. The old database stays, closed, until a person signs its deletion.

For large databases the time without writes is long. Logical replication without the pause comes later. `copies: 1` to `copies: 3` works in place, without a pause.

## 10. What must fit later

- **A standby in a second cluster.** It starts from the bucket, follows by streaming, and is **not a voter**, so it never slows or blocks a commit. Only a person who signs makes it primary. It takes a timeline above that of the old side, so the old side can only come back as a standby. A planned switch closes writes first and loses nothing.
- **Shared recovery markers.** The agent gets two calls: `hold` (new commits wait, at most 5 s, then it lets go by itself) and `mark <name>` (`pg_create_restore_point`, then the log is sent at once). A restore can name the marker instead of a time. The second cluster holds each marker until all databases have it.
- **What this asks of us now:** `from` accepts more than a time, the agent's protocol has a version, and nobody but the agent talks to Patroni.

## 11. Order of work

**Step 1 so far:** the copy agent for one copy, the signed orders, the certificates, our image without added packages, the engine's side, the checker and the test script `e2e/one-copy/run.sh`. Unit tests only. Missing: the 200 power cuts, `images.json`, a choice of sizes and settings, and a run on a whole installation.

Each step is shared and tested alone. `production` with one copy opens after step 3, with three copies after step 7. Before that it is refused, unless a setting for tests allows it.

| # | Step | Repositories | Done when |
|---|---|---|---|
| 1 | Our image, and the agent with one copy: start, stop, settings, health, never empty | postgres, release | 200 power cuts at random moments, no confirmed row lost |
| 2 | Backup to S3, restore to a second, the gap check, alerts | postgres, sdk, core | 20 random moments equal to what was confirmed then |
| 3 | Weekly restore test, `dev` → `production` with `copies: 1` | postgres | a damaged backup is found; a difference stops the switch |
| 4 | `questions` (`role`, `mayStop`, `handOver`), and an address that asks the copies | sdk, node, core | with a small test program, not Postgres; core switched off |
| 5 | Patroni and etcd under the agent: settings, place of the etcd leader, the guard | postgres | section 12, A and B, with the known loss found in the bad layout |
| 6 | Three copies on machines: rebuild, change of members, certificates | postgres | section 12, C. **The gate of section 2** |
| 7 | Hand over, updates, `replace`, disks, `allow-solo`, `force-primary` | postgres, core, node | all of section 12 |
| 8 | NFS keeper, guides, runbooks, reference | postgres, site | each guide run once by the test |

**After step 3 there is something useful:** one server with tested backups. Size: 6,000–8,000 lines with tests *(estimate)*.

**Needed from others**
- **node, core, sdk:** `questions` and the address (step 4) are not built today. An agent without them is refused by the plan, until `upgrade finish`.
- **sdk:** `Volume.maxSize`; the fields `backup`, `copies`, `maintenance`, `from`; the operations of section 8.
- **release:** runs our image program, lists and signs its layer, writes `images.json`. The complete image goes to a registry, `ghcr.io/kermanich/postgres` (planned). The address can be replaced, for example in a test.
- **node:** no change to the rule that a machine short of memory does not restart copies.

## 12. Tests

**The checker.** Several clients write numbered rows and note, on another machine, what was sent, what was confirmed and what is unknown. Some rows are changed often, to see older values come back. At the end: every confirmed row is there, no row appears that was never sent, no value goes back.

**The checker is tested too.** It has to find a loss with a protection switched off: asynchronous commit; `fsync=off` with a power cut; and **the loss of issue 3875 in the bad layout** (etcd leader kept on the machine of the primary, guard off, the machine frozen for 60 s). If the runs without protection never lose a row, the test proves nothing and counts as failed. The checker and the disturbances know nothing of Patroni, so they serve for whatever elects.

- **A. Simulator:** the decisions of our agent (place of the etcd leader, the guard, hung or not, may a copy start empty) with a made-up network, clock and disk. All orders for small cases, random ones for large cases, each repeatable by its number. Patroni itself is not in it.
- **B. Real programs:** three copies as containers on the AMD host, frozen and cut off by hand. The guard, rewind, issue 3828, cancelled commits, the gap in the archive.
- **C. Virtual machines** on the AMD host, three of them and one for the clients:

1. Cut the power of the primary, 200 times.
2. Cut the network of the primary, also in one direction only, 100 times. There are never two that confirm.
3. The same with core, OpenBao and engine switched off, 50 times.
4. Freeze the machine of the primary for 1 to 2 minutes and let it go on, 100 times: the whole virtual machine, and only its containers. Also only the agent, only Patroni, only etcd, only Postgres. The bad layout for the counter-check belongs here.
5. Two disturbances at once, or one during an election or a rebuild, 50 times.
6. Both standbys gone: reads work, writes wait, nothing is confirmed.
7. Restore to 20 random moments, half of them close to a failover.
8. Delete the volume of a copy, then of all copies. Never an empty primary.
9. Fill the WAL disk. No failover, an alert, and writes return when there is room.
10. Update every machine and Postgres itself under load.
11. Break the bucket for an hour, delete objects in it, change the key.

## 13. Downloads

On 2026-12-22 the owner approved the packages of step 2 and the test server for amd64; they lie on the test host. Not approved: arm64 of step 2, and everything of step 5. Sizes and checksums (SHA-256) come from the package lists of the makers, read on 2026-12-22. The image holds amd64 and arm64.

| For | What | Source | Bytes | SHA-256 |
|---|---|---|---|---|
| step 1 | `postgres:18.7-trixie`, index | docker.io/library/postgres | – | `5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579` (the one `dev` uses) |
| | the same, amd64 | | 168,623,404 | `07315615d76e42127d2030b527f049d8a0af49e64f2b6fe6fcde26f9ce4bf786` |
| | the same, arm64 | | 167,134,141 | `3f8da32bcff266c1338a4b719adafc9d7935e589a8ceb689c68ff3fa550ddc7e` |
| step 2 | `pgbackrest_2.60.2-1.pgdg13+1_amd64.deb` | apt.postgresql.org | 511,816 | `d970dfff4f7a2860c13e953b3c8f1fd9ae9d486328b980f8389d28f0d2714ef9` |
| | the same, arm64 | | 453,852 | `241a6df5141c3c521567143321d34dbced69638df6c12faeb998d6591d1c101b` |
| | `libssh2-1t64_1.11.1-1+deb13u2_amd64.deb`, needed by pgBackRest | deb.debian.org | 245,240 | `dbb1024c192d4d292b7cfa902b96076cfe81b56a5eed4fb28da36e8bf543e49a` |
| | the same, arm64 | | 236,268 | `245565f4ce5493d67a3c54e26bc3d9cf28b1b70eeb912de7cda61af52268017d` |
| | `libxml2_2.12.7+dfsg+really2.9.14-2.1+deb13u3_amd64.deb`, only if the image lacks it | deb.debian.org | 699,724 | `e0c6b63ce4602a036a526f60fe5e6c1586710688058d98fc1001b9b3147b7efd` |
| | the same, arm64 | | 631,428 | `a66b9c960acef8ed9653223cbd00b155a92ebb758ea13a788c41609246c23bc7` |
| tests only | `versitygw_v1.12.0_Linux_x86_64.tar.gz`, an S3 server (Apache-2.0). To check: versions, and logins that may not delete them | github.com/versity/versitygw | 35,272,879 | `15b44981a0e50e3c96eaa44c416b396a12122fe3f625e71f2db1c26cf36d508e` |
| step 5 | `patroni_5.0.0-1.pgdg13+1_all.deb` | apt.postgresql.org | 329,144 | `51ce932bec696bfe985910fa2698a8bba58091d0ce611091492198f817586ce8` |
|  | `libexpat1_2.9.0-1~deb13u1_amd64.deb` | deb.debian.org | 125,744 | `feff874772cae904ae4d24e917b35664952bec4b4ae9100a4edda5a7fa746832` |
|  | `libffi8_3.4.8-2_amd64.deb` | deb.debian.org | 24,144 | `0ebdc340de33333639c3c63874cd4b15ac2e83dfa1ef3053b7eefaf4919f4f68` |
|  | `libpython3-stdlib_3.13.5-1_amd64.deb` | deb.debian.org | 10,180 | `7e142ed64a81ccdd39714f213467bd365736ef341adb2be11be981f638b9175f` |
|  | `libpython3.13-minimal_3.13.5-2+deb13u5_amd64.deb` | deb.debian.org | 863,168 | `a4aa6a9a8c77f87bfe545e1d14ec42c001d189ace90e3aa75deec882b39dee49` |
|  | `libpython3.13-stdlib_3.13.5-2+deb13u5_amd64.deb` | deb.debian.org | 1,958,624 | `db161322a3481d2c0c3b9a3b9a03c3ab0e2b1718f54b88755fb4a3f939165b84` |
|  | `libyaml-0-2_0.2.5-2_amd64.deb` | deb.debian.org | 52,524 | `8a5475402801de445a17887bb72d03613565a6a84b216b4b606d1462c613eeb2` |
|  | `media-types_13.0.0_all.deb` | deb.debian.org | 29,336 | `0788e4b0b72db1bcf74a19cb24c3511e7770ad0b341f0f30e361701c3072f53e` |
|  | `python3-cdiff_1.4.2-1_all.deb` | deb.debian.org | 4,656 | `4e552941429ba7e0d9a1731326d8cba5e8bd76dcc402093b16d5dc2d0402a8f8` |
|  | `python3-click_8.2.0+0.really.8.1.8-1_all.deb` | deb.debian.org | 95,388 | `a464c9b11930f293c8808cc5ea049830d8645a0d314bfa7e294803cb983ee15e` |
|  | `python3-dateutil_2.9.0-4_all.deb` | deb.debian.org | 79,372 | `c86f3b7e878e8035b0850cd4e0d0ee014a4b5ee4a8fb7386d8998e100452d06c` |
|  | `python3-dnspython_2.7.0-1+deb13u1_all.deb` | deb.debian.org | 164,704 | `fddc901e463ed50c09e6b2a4cf197dc5ba4aebbbb96cf4475e88b306aa43f676` |
|  | `python3-etcd_0.4.5-6_all.deb` | deb.debian.org | 31,592 | `7a67156c5afbe4e74f37c8b53df87667f83dd8d9b68c8cd7c64c2c9ae5629a09` |
|  | `python3-minimal_3.13.5-1_amd64.deb` | deb.debian.org | 27,248 | `a5d2371bebf3689f676e3f3bae800371bcc4392a8a51269e23d528249b399615` |
|  | `python3-prettytable_3.15.1-1_all.deb` | deb.debian.org | 41,788 | `0b4c499b6aa636ecba48e5e19419dc98750def3023939f47c43bf77854f1262b` |
|  | `python3-psutil_7.0.0-2_amd64.deb` | deb.debian.org | 220,368 | `6ff93ff86128c8cd8bfbd72350ca5eede97a174a1f990d80403a0b9c4edf85e0` |
|  | `python3-psycopg2_2.9.10-1.pgdg130+2_amd64.deb` | apt.postgresql.org | 131,896 | `94df971101a31cf54d2d6b15533f0985141af8ecfe82e8f375b3d5ad35eca8ab` |
|  | `python3-systemd_235-1+b6_amd64.deb` | deb.debian.org | 40,816 | `6907472cad15b1e73d640b53ee0f5a09b7738d0f1393ddd7167bb074e93134f3` |
|  | `python3-urllib3_2.3.0-3+deb13u2_all.deb` | deb.debian.org | 115,344 | `8132c30c09060562e540025a5d5b1ee9dd3496234c36eab57339e8b94f9e6b38` |
|  | `python3-wcwidth_0.2.13+dfsg1-1_all.deb` | deb.debian.org | 24,936 | `99b3595507a172f006953cc83821d207a85295d59be43a726c442b15acf146c2` |
|  | `python3-yaml_6.0.2-1+b2_amd64.deb` | deb.debian.org | 136,500 | `0019c4e7848c83a0d6bcb78cca902b5cdb1714aa6370ba01955b1fed6f667056` |
|  | `python3-ydiff_1.4.2-1_all.deb` | deb.debian.org | 20,868 | `a190592dd43cc4e3a751133d407ae27d9275f896fe7a0c263461e87aabc8148e` |
|  | `python3.13-minimal_3.13.5-2+deb13u5_amd64.deb` | deb.debian.org | 2,224,552 | `c1fda9e7b1bf15b2fa75a238d8a8710e142fe14c722fc650c5fc614f078c9073` |
|  | `python3.13_3.13.5-2+deb13u5_amd64.deb` | deb.debian.org | 757,492 | `460c1fd72845516ac3ce9d1686916f3ab2e4c86f8a9746e14d26243a47e2b98d` |
|  | `python3_3.13.5-1_amd64.deb` | deb.debian.org | 28,244 | `c1388174dc7140e6c19a6dd39f8a0dcb38a835cd66c65644e0dded43d5223cb0` |
| | `libexpat1_2.9.0-1~deb13u1_arm64.deb` | deb.debian.org | 113,920 | `d9e1c50fcdad079fe16d77f1578adcc763be1bf7f2da7fa8adca7010b0c84c83` |
| | `libffi8_3.4.8-2_arm64.deb` | deb.debian.org | 21,260 | `d84a783b818f2386627604e64b793eb4ac5bb9ea1ba321a194a1c9c82fe09a01` |
| | `libpython3-stdlib_3.13.5-1_arm64.deb` | deb.debian.org | 10,180 | `0e5b09b3c90f34399a357c32e1be08a3f31b39d3c615464f00354b309f82e732` |
| | `libpython3.13-minimal_3.13.5-2+deb13u5_arm64.deb` | deb.debian.org | 856,328 | `3655ef258b19142cf6fe38ef89731d5c630b2cf3309632494a720b28c1cfcd85` |
| | `libpython3.13-stdlib_3.13.5-2+deb13u5_arm64.deb` | deb.debian.org | 1,894,712 | `d1178d24e4d143cc6c577d9dc0f26dd982efccc2e600d25ce86361f168a22be0` |
| | `libyaml-0-2_0.2.5-2_arm64.deb` | deb.debian.org | 49,164 | `c81500b4c93e29ac28cdded7ec5bf9950c75f8c76c386669ccb6fb854c4daf72` |
| | `python3_3.13.5-1_arm64.deb` | deb.debian.org | 28,244 | `8d5be256bf3bb4f07afce1aa86f0595c6939e1a6c2ea939bdcb7b36351cbe021` |
| | `python3-minimal_3.13.5-1_arm64.deb` | deb.debian.org | 27,244 | `b1dff61d3e68c83c747b03399356ba707d491bcaf6e495b575d46be3143cdec8` |
| | `python3-psutil_7.0.0-2_arm64.deb` | deb.debian.org | 220,204 | `95ba29d7142893a04c8f1e4024985f4981f8a31a9a1f03a5c647df872921452f` |
| | `python3-psycopg2_2.9.10-1.pgdg130+2_arm64.deb` | apt.postgresql.org | 136,872 | `fd5f69756015e32e346f4efb2ed86f803b7930d9fc34a924d32a90cfb574e128` |
| | `python3-systemd_235-1+b7_arm64.deb` | deb.debian.org | 40,436 | `7a0e982f284b1e62d4f2ae6be5226b7c9778302db54ea375615bf2f59f5e01ea` |
| | `python3-yaml_6.0.2-1+b2_arm64.deb` | deb.debian.org | 121,812 | `b83a9ccdc2d1d1f2e36c7c333d36b0151cc89f1d45568e28bcab1f00c72a3498` |
| | `python3.13_3.13.5-2+deb13u5_arm64.deb` | deb.debian.org | 757,492 | `3d027394c6afd08a2663c3da588824aa9ee0c54e3c2b4382bb9f644584bc99a1` |
| | `python3.13-minimal_3.13.5-2+deb13u5_arm64.deb` | deb.debian.org | 2,008,016 | `95237a3ad99bf9366308e16f7c79449c9371c4cff9c883772fb7c254652467eb` |
| | `etcd-v3.6.18-linux-amd64.tar.gz` | github.com/etcd-io/etcd | 25,330,468 | `3482439e0971c6f538b477356fc86825c3a792d2a8d5e67b15550b552e35f3cb` |
| | `etcd-v3.6.18-linux-arm64.tar.gz` | | 23,099,556 | `99804bec39d07ab315e28e37c0428d6da995908d81b8a21a5cfd91b2f3a5c577` |

Step 5 needs Patroni with everything it depends on. The list was computed from the package lists of Debian 13 and PGDG, and leaves out what the packages of the Postgres image need themselves; it has to be compared with the image first. The packages with `_all` serve both processors. No new crate is planned; `rcgen` for the certificates is already used by the core.

## 14. Decisions

Taken on 2026-12-22 by the coordinator of the work:

1. **Patroni with etcd elects**, as the design says. Our own election is a later way (appendix).
2. **`copies: 1` counts as `production`**, with tested backups. Plan and status say each time that it does not survive a machine.
3. **A dead standby is not replaced without a person.** Later perhaps, if the machine is proven off.
4. **A backup elsewhere is required.** Without it, also for the control plane, the plan refuses `production`.
5. **`dev` → `production` in place**, with a pause in writes.

Open, for the owner: a complete image in our registry hands out Debian with its GPL programs. What does that ask of us (source, notices), and may the image be published at `ghcr.io/kermanich/postgres`? Steps 1 to 4 can be built and tested without it.

## 15. Prior art read

Read for ideas; no code was taken.

| Source, commit, licence | Files | We take | We do differently |
|---|---|---|---|
| Patroni 5.0.0 `b9178e7f`, 4.1.6 `6510101a`, MIT | `patroni/ha.py` (`_is_healthiest_node`, `enforce_primary_role`), `quorum.py`, `postgresql/sync.py`, `postgresql/rewind.py` (`_archive_ready_wals`), `dcs/etcd3.py` (`_update_leader`); `postgresql/__init__.py` (`pgcommand`, `_pre_promote`, `promote`); `docs/dcs_failsafe_mode.rst`, `replication_modes.rst`, `watchdog.rst`, `yaml_configuration.rst`; issues 3828, 3872, 3875; changes 3803, 3815, 3837 | all of it, as a program | the etcd leader is moved away; a guard before the rewind; the agent instead of a watchdog device |
| etcd 3.6.18 `b75920ea`, Apache-2.0 | `server/etcdserver/server.go` (`MoveLeader`), `server/etcdserver/api/v3rpc/maintenance.go`; issue 22714, pull request 22850 | all of it, as a program; only the leader itself accepts the order to hand over | – |
| CloudNativePG 1.31.0 `a2a22c88`, Apache-2.0 | `docs/src/failover.md`, `instance_manager.md`, `wal_archiving.md` | wait until all receivers have ended before promotion; refuse an archive that has history | no Kubernetes API; the copies decide |
| Zalando operator 2.0.3 `6e13f570`, MIT | `docs/administrator.md` | hand over before a machine is emptied | through `questions` |
| Stolon 0.17.0 `bcea7a75`, Apache-2.0 | `doc/syncrepl.md` | after a restart, commits that waited become visible: only our own connections until a majority has them | the address leads there only after a first write on the new timeline is confirmed |
| pg_auto_failover 2.2 `12335c68`, PostgreSQL licence | `docs/fault-tolerance.rst` | its list of failures | no monitor |
| Multigres 0.1.0 `f3b396b8`, Apache-2.0 | `docs/ha/consensus-overview.md`, `state-model.md`, `rule-change.md`, `recovery.md` | only for the appendix: cut first, then promise; the voter list in the log | the copies elect, no separate coordinator; the timeline is the term |
| PostgreSQL 18.7 `f5c41f66`, PostgreSQL licence | `src/backend/access/transam/timeline.c`, `src/backend/replication/syncrep.c`, `walreceiver.c`; manual 26.2.9 | what a cancelled wait does; what a new primary archives | – |
| pgBackRest 2.60.2 `82d723fd`, MIT | configuration reference | `repo-target-time`; what `archive-push-queue-max` does | the gap check after a failover |
| Raft, [the paper](https://raft.github.io/raft.pdf) | sections 5.4 and 6 | only for the appendix | the log is Postgres's |

## Appendix: a later way, the copies elect themselves

**Not planned.** It gets its turn only if the disturbances of section 12 lose a row with Patroni, or after a long proof beside it.

With Patroni two votes have to agree: a lock with a time limit says who leads, and the Postgres log says what is confirmed. The hole in section 2 is a case where they do not. With the rules of Raft and **the Postgres log as the Raft log** there is one vote: a commit is confirmed by a majority, and only a majority makes a new primary, so every election meets a copy that has the commit. It would replace Patroni, Python and etcd by about 4,000–6,000 lines of ours *(estimate)*, without a year in production.

Each agent keeps on disk a **promise**: the highest term it agreed to, and for whom. Terms count up. Agents talk to each other every second with TLS on both sides.

| # | Rule |
|---|---|
| 1 | **Promise first, on disk.** A copy that promises term 7 writes that down before it answers, once per term. After a restart it still holds |
| 2 | **Cut before promising.** It first stops receiving from the old primary and waits until the receiver has ended. If it was primary, it stops Postgres |
| 3 | **Never back.** It never again receives from a primary with a lower term |
| 4 | **Only a log that is as new.** It votes only for a copy whose last timeline and position are at least its own |
| 5 | **The timeline is the term.** Postgres then sees by itself which log is newer, and two primaries never share a timeline |
| 6 | **An old commit counts only under a new one.** A new primary is announced when the first record of its own term is on a majority |
| 7 | **An emptied copy does not vote** until it has caught up. The mark is written before anything is deleted |
| 8 | **Voters change one at a time.** The list is a row in the database, so it is in the log. The next change waits until the last one is on a majority |

An old primary that was frozen or cut off needs no killing by a deadline. It cannot confirm anything, because after an election a majority no longer receives from it. Timeouts only decide how *fast* we react, never what is safe.

**Checked so far.** A throwaway model of rules 1 to 8 tried every order of events for three copies, 4 terms, 5 log entries and one emptied copy: 10,032,615 states, 537,020 elections, no lost commit. With any one of the rules 1 to 8 switched off it finds a loss, after 7 to 16 steps. **Changes of voters are checked less:** with a fourth copy and one change, all 3,793,788 states of a small case (2 terms, 4 entries) are without loss. The larger cases (3 terms, up to two changes) were stopped after 30 and 50 million states, without a loss but not complete.
What it does not cover: Postgres itself, `pg_rewind`, disks that lie about flushing. The model is not in the repository.

**To prove on a real Postgres before anything is built on it:** promotion chooses the next free timeline by looking for history files (`timeline.c`, `findNewestTimeLine`). To get timeline 7 after 4, the agent puts placeholder files for 5 and 6 there and takes them away afterwards. If this fails, the term goes into a row that the new primary writes first, and rule 4 compares that.
