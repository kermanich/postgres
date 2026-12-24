# postgres, build 5: production on your own machines

Status: rewritten on 2026-12-22. **Only parts of steps 1 to 3 are written** (section 11). Nothing else described here exists. Section 14 has the decisions. Numbers marked *(goal)* or *(estimate)* are not measured.

Adds the class `production`: three copies on three machines, no confirmed commit lost when one machine dies, restore to any second. The design is [`postgres.md`](https://github.com/kermanich/design/blob/main/base-resources/postgres.md). Two things differ from it: the copy agent and not the node agent ends a hung copy (section 4), and `from` in the spec instead of only an operation (section 7).

## 1. Scope

**In:** class `production` with one or three copies, failover without the core, backup to S3, also on a server of your own elsewhere, restore to a new database, a weekly restore test, minor updates, switch over, rebuilding a copy, the way from `dev`.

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

**The first way**, agreed with the release. The layers of the Postgres image stay as they are, byte for byte. A small program of ours, `kermanich-postgres-image`, takes pgBackRest and one library out of the listed Debian packages after checking their checksums, adds the agent and the licences, and writes one uncompressed layer with fixed order, owners and times. Two builds are equal, and no container builder is needed. It uses no network and no clock, needs the program `xz`, and refuses a package that is missing or has other bytes than the list says. So far the list has only amd64. Steps 1 to 4 need only pgBackRest and the agent in it.

- **How it gets onto the machines.** `kermanich-postgres-image postgres …` adds the image to the `images.tar` of a release, and takes no other base than the one listed in `src/image.rs`. The engine is built with its digest and names it `docker.io/library/postgres@sha256:<digest>`: our part comes from `images.tar`, and the layers of the base, which we do not hand out, from their own registry. An engine that was built without a digest refuses `production`. It never falls back to a tag or to another image. Built and tried with the real base; no release carries it yet (planned). No test has fetched the base from Docker Hub under our digest. Before 2026-12-23 it would have failed on a machine that had asked Docker Hub for nothing before: the agent sent no token there when the manifest came from `images.tar`. A test with a registry that wants a token shows the repair (`node`, `images.rs`: `what_the_release_lacks_comes_from_a_registry_that_wants_a_token`).
- **A new release does not restart databases.** The image that a database runs is kept in its state. When a release brought another one, `status.update` says so, and `kermanich operate Postgres/orders update` takes it, with one restart. `images.tar` has only the image of its own release. So a machine that never had the older one cannot start such a database, for example after a dead machine; the reason then names this command. The weekly test always takes the image of the release and needs no order.
- **During an upgrade** the engine is new before the last agent is. A new database or a weekly test then waits on a machine whose agent is not upgraded yet, and the reason says that. A waiting test does not count as a bad backup.
- An update stays within one version of PostgreSQL, because there is only 18. Three things hold it there: the program that makes our image takes no base of another version, the engine offers no image of another one as an update (`names::MAJOR`), and a `version` other than 18 in the files is refused.
- **Our image exists for `amd64` only.** The engine says so in `processors` of the pod, so the copies, their disks and the weekly test go only to such machines. **The word alone never restarts a database:** the core leaves it out of the pod of a part that was made without it, and during an upgrade out of every new pod, because the programs of the release before cannot read it. The engine takes a pod without it as it is. The plan refuses a new database if there is none (`core/spec4.md`, section 5).
- **The engine is on another machine than the copy** as soon as another member leads. It talks to the server on 5432 and to the copy agent on 8099. Only 5432 is published, because no program needs the other one. The rules for both are made by the core (`core/crates/control/src/network.rs`):
  - A port that a part names and does not publish, today only 8099, is open for **the machines with a core** and for nobody else: not for other programs, other machines or callers from outside. A rule that people write opens the published ports of such a copy, and never this one, also with `to: any` or with its number.
  - Which machines have a core comes from the last list of members that was known, not from who leads. So nothing changes when the lead moves. If no list was ever known, every machine of the installation counts, and nothing but machines ever does. What 8099 takes is signed all the same.
  - Agents of the published version understand it: the machines with a core are in the picture as the copies of one more sender, not as a new word, for which they would refuse the whole picture.
  - It is not a port in the `StatefulService`: its ports are part of the version of the pod, so that would restart every running database.
  - Both ports stay open while the database is on its way out, because the engine still has to end what is in it.

  Before 2026-12-23 neither was so: 8099 was closed for every other machine, and 5432 closed as soon as a database was to be deleted. The repair has a unit test; its run on several machines is still to come.
- **An upgrade of the engine never restarts a database that nobody asked to restart.** `tests/published/<commit>/` holds databases as the engine of a published state made them: the object, what the engine remembers, and all parts. `tests/published.rs` lets this engine take them over, and no part may change. So far there are the six kinds that 528fa67 can make: classes `dev` and `production`, each plain, with an extension, and after a rotation. Backups came later. Before each publication the engine that goes out writes its own folder, and all folders stay.
- **The public authorities** come from Debian's package `ca-certificates`, because the base holds none. It is in the image whole and unmodified. Beside it lies `/etc/ssl/certs/ca-certificates.crt`, one file with all of them, which Debian's script would make when the package is installed; ours has the same bytes as that script with `LC_ALL=C`, and the test compares them. So a login needs `ca` only for a server with an authority of its own. With a certificate that nobody known has signed, the object says so and names `ca`. The list is as old as the image: a new one comes only with a release.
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

### The way out

`backup.to` is the first declared target that opens a way out for programs. OIDC providers and registries are called by the core and the agents themselves. Others will copy this, so this is the rule:

- **Exactly one server and one port:** those that stand in `backup.to`. No patterns, no ranges.
- **Only the programs of this database:** its `StatefulService` and the `Job` of its weekly test. A database that begins with the backups of another one may reach that one's server until the restore is done, and only if the other one agrees (`role: restore`).
- **Only while `backup.to` stands.** Taken out of the file, the way closes at once. A database that is being deleted keeps it until its last program has ended, because that one still sends the end of the log.
- **The plan says it** in a line of its own when the way opens, changes or closes. It also names machines whose agent is too old for it. In a namespace that is open anyway it says nothing.
- **A name instead of an address** counts for the addresses that our resolver told this program. If the name changes its address, the new one opens with the next question, and the old one stays for 48 hours, so that a long upload goes on. A name that leads to an address inside of the installation, to a machine or to 169.254.169.254 opens nothing. How: `node/spec7.md`, section 7.
- **When `deny` comes to `NetworkPolicy`** (planned; today the field is refused, so nothing can forbid this way), a `deny` has to win over it, and the plan has to say then that the backup will not work.

## 6. Backup

```yaml
kind: Postgres
name: orders
spec:
  class: production
  backup:
    to:
      endpoint: s3.example.com
      bucket: orders-backup
      login: Secret/backup-login    # keys: key, secret, ca. For StatefulService/orders-pg
      reader: Secret/backup-reader  # can only read, for Job/orders-pg-test and for restores
    days: 14
```

- **Where to:** an S3 bucket outside this installation. The plan refuses a `Bucket` of the same installation, unless it has a copy elsewhere.
- **What:** the log continuously, at least every 60 s. PostgreSQL can only restore to a moment that has a change after it, so an idle database gets an empty one each minute; a full backup each week, a difference each day. From the primary, with low priority. Backups from a standby come later.
- **A difference holds only the changed blocks** (`repo-block`), and small files travel together (`repo-bundle`). Without this one changed page would send a whole file of up to 1 GB each day, and a new database would be a thousand files.
- **A key never goes because our own store knows of no backup.** Its deletion always waits for a signature. After a restore of the control plane the store may be from before the first backup, or name another place than the one where the backups are. So a deleted database is noted down also when no moment of its backups is known, the question says that and names every earlier place as well, and the restore looks into the folder itself. If one folder has noted moments and a newer one has none, `newest` means the one with moments. **Tested** in `core/crates/control/src/tests/origin.rs` (`a_key_whose_backups_nobody_has_noted_is_kept_as_well`, `the_key_of_a_deleted_database_never_becomes_the_one_of_the_next`). **Not run yet:** a control plane that is restored to a random moment between the key and the third backup, with real backups in the folder.
- **The list of folders** in the state of the database says which keys are still needed. An entry that cannot be read is no missing folder: the engine then stops, changes nothing and says which entry it is. If an older engine has left the list out, the folders are known again by the names of their keys (`decide.rs`: `a_folder_that_cannot_be_read_stops_everything`, `folders_are_known_by_their_keys`).
- **Encrypted before it leaves the machine** (pgBackRest, AES-256). The key is a `Secret`, and so it is part of the backup of the control plane. **A backup counts as `good` only when a backup of the control plane holds its key,** or all of it could be lost together with the machines. That one is made every 15 minutes when something changed. Until then the status is `never` and says why, and after an hour there is an alert. (planned) A plan for `production` is refused if the control plane has no backup elsewhere.
- **Against a thief or a mistake:** the bucket needs versions, and the login must not be allowed to delete versions. Both are checked at the first use and each day, by trying it on an object of ours. pgBackRest can read a bucket as it was at an earlier moment.
- **On a machine of your own:** `kermanich backup-server` (core, `crates/setup/src/keeper.rs`), which installs the Versity S3 Gateway 1.12.0, unmodified, on a machine that is not part of the installation. It takes the place of the keeper for NFS that stood here before, so there is one way for databases and volumes. Only local disks, no NFS.
  - **Rights:** each folder is a bucket of its own, with a login that writes and one that reads. Neither can remove a version. Logins are made over a port that only that machine reaches. One bucket for all would not do: the server keeps the table of rights in an attribute of the folder, and ext4 has 4 KiB for all attributes of a file.
  - **Each folder has a limit,** or a stolen login could fill the disk with junk that never goes. The server has no limits of its own; it only passes on what the quota of the file system says, and that is off on most disks. So a watcher takes the right to write from a login whose folder is above its limit, and gives it back when it is below. Reading, restores and the note about a good check go on. It looks every 20 s and counts when the disk got so much fuller that somebody may have reached the limit, and otherwise after a hundred times the time that a count takes, between a minute and an hour. Unfinished uploads count, which no list of files shows. Each file counts for at least 16 KiB, because many tiny files use up the entries of ext4 and not its bytes. All limits together are at most 90 % of the disk, and below 5 % free nobody may write, so that the server itself always can. Unfinished uploads go after two days.
  - **The agent reads this status** every five minutes. From 80 % of the limit or 90 % of the disk on, the backup is `behind` with the reason. pgBackRest itself would only see a broken connection.
  - **Removing a folder or an old history** is a command on that machine, with its name typed again. It is outside of the installation, so no signature of the installation is asked for. Before that it names the databases that wrote there in the last day (the weekly test writes the name of its database into its note; nothing is decided by it). Then the login stops, and the daily look deletes everything after 7 days, counted by the clock and by its own runs, whichever is later. `backup-server keep` takes it back until then, `--now` deletes at once. An old history that somebody wrote to in the last day stays after the 7 days too: then it was the wrong one.
  - **Old versions** pile up, because this server knows no lifecycle rules (501). So a timer removes them, with the login of root that never leaves the machine. A version goes only if it has been hidden for 30 days, 30 daily looks lie after that, and a check that began after it was hidden was good, is at most 15 days old, and says that the window is still whole. Such a check read only what is visible, so it proves that the hidden version is not needed. The server needs no key for that.
  - **A file whose content was ever changed loses no version,** except `backup.info` and `archive.info`. A thief could delete a file and then write junk, or the other way round, and the good version would look merely deleted.
  - **The note about the check** is `good/<path of the repository>`, and only the reading login may write it. So the weekly test reads every file of all backups there (`pgbackrest verify`). It also looks for gaps in the log: `verify` does not call a missing piece an error (pgbackrest/pgbackrest, `release/2.60.2`, `src/command/verify/verify.c`, "Need to do the final reconciliation"), and a restore of the newest state ends at the gap without a word.
  - **The last note.** A repository that somebody gave up, as the volume of a deleted service, gets no check any more, and its hidden files would stay for ever. So the reading login may write `"gone": true` once its last backup is hidden. It counts only while this server itself sees nothing visible below that path; then the hidden files go after the same 30 days and 30 looks, however old the note is. A repository without any note is named by `status`.
  - Lists go folder by folder: for each page of 1,000 names the server walks through the whole tree from the start (versity/versitygw, `v1.12.0`, `backend/walk.go`, `WalkVersions`), so one list of all takes time with the square of the number.
  - It runs with `--fsync`, or a confirmed object can be lost with the power. arm64 is refused until its program is approved.
- **Tested on 2026-12-22** with pgBackRest 2.60.2 and Versity's server, a small database and one machine (`e2e/backup/run.sh`): the login cannot delete a version, switch versions off, change the policy or reach another folder; backup, expiry and restore to a moment work with it. After somebody with the login had deleted everything, a restore from the bucket as of an earlier moment gave exactly the rows of that time.
- **The backup server on a machine of its own** (Debian 13, x86-64, a disk with ext4, `core/e2e/backup-server/run.sh`, 2026-12-22): 20 power cuts lost none of the confirmed files (3,118 files were compared after the last one, 620 of them hidden); without `--fsync` a confirmed deletion was gone after the first cut. A lost machine with its disk saved, and a lost disk, come back as the guide says. A login that writes without end was stopped after 20 to 40 s with up to 0.4 GiB in a folder of 0.2 GiB, by files, by unfinished uploads, and by 2,271 tiny files at a limit of 2,048; the other logins went on. On a disk without one free byte it refuses with 507 and keeps nothing half. **From the release 1.11.0 to 1.12.0 and back** (2026-12-23, on such a virtual machine): a client went on writing, 2 of its calls failed during the restart, and each file that the server had confirmed was there with its content: 803 after the update, 158 of them hidden, and 1,069 after the way back, 210 of them hidden. Keys and logins stayed the same, and each login may do what it did before. Not tested: arm64.
- **Two machines and a person** (`e2e/two-machines/run.sh`, 2026-12-22): the runner of the docs carries out the guide `operate/backup-server.md` as it stands, with the installation, the backup server and the computer of the person on three VMs, a real name, certificate, SSH and key. Then the weekly test, a restore, and a server that is away for some minutes. A new installation lets no program out. On that day the guide had a `NetworkPolicy` for it. Since 2026-12-23 `backup.to` opens the way by itself (see "The way out"), and the test tries this too (34 checks): another port and another machine stay closed; a name that moves opens its new address, and the old one stays; a name that leads to a machine of the installation or to 169.254.169.254 opens nothing, although somebody listens there; a changed `endpoint`, and a removed `backup.to`, close the way at once while the same server runs on; a restore finds its way as well.
- **How long the weekly test takes** (`MANY=` of `e2e/backup/run.sh`, server, database and test on one machine with 24 threads, 2026-12-23): 10,000 full pieces of the log, 7.1 MB each after compression, 207 s and at most 74 MiB for agent and pgBackRest together, so about 340 MB/s. 200,000 nearly empty ones 1,187 s. All pieces had the same content and lay in the memory of the machine, so real disks and networks are slower. The `Job` may take 12 hours: with 1 Gbit/s that is enough for about 4 TB of backups (calculated). If it does not finish, nothing is removed on the backup server and the object says that the test failed. More than that needs another way (planned).
- **A restore that fails is tried again** when the copy says that both disks are still empty, and the object shows why the last try failed.
- **Each database has a key and a folder of its own,** `<folder>/postgres/<ID>/<system identifier>/`. A database that was made anew has another identifier, so two histories never mix.
- **If the settings or the login are wrong,** the database runs and keeps its log until it can go. The status says why. An answer that cannot be read is "not known", never "no backup".
- **The key of a folder cannot change;** a new folder begins with a new key. With another key the agent writes nothing, says "not known" and keeps the log.
- **When somebody has seen the key:** `kermanich operate Postgres/orders new-backup-key`. The database restarts once, begins the folder `<ID>-2` with a key of its own, and makes a whole copy at once. The old folder and its key stay as long as a moment in the window needs them. A restore takes the folder that holds its moment. **Between the change and the end of that first copy no moment can be restored;** `status.backup.gaps` names this time, and the plan refuses a `from` in it. What lies in the old folder can still be read by whoever has the old key: delete it in the bucket if that is worse than losing those days.
- We never set `archive-push-queue-max`: it throws the log away and reports success.

**The gap after a failover.** With `archive_mode=on` a new primary does not archive what the old one had not yet sent. The agent of the new primary therefore compares the archive with its own log, sends what is missing, and only then calls the restore window whole. Standbys keep the log until it is in the archive.

**What a person sees:**

```
Postgres/orders   Ready   primary orders-2, 3 of 3 copies up to date
  backup          restore to any second from 2026-12-08 03:10 to 2026-12-22 14:31:40
  last full       2026-12-20 03:10, 41 GiB        last tested   2026-12-21 04:00, 18 min
```

| What | Shown | Alert |
|---|---|---|
| the oldest log waits for more than 5 min, or a backup failed | `status.backup.word: behind`, with the reason | `backup:…/data`, urgent, after 10 more minutes |
| the place does not answer, or its answer is not understood | `not known` | the same, after 30 min |
| there is none yet | `never` | the same, after an hour |
| a restore test failed | `status.backupTest.word: failed`, with the reason | `backup:…/test`, at once |
| no good restore test for 14 days | `lastGood` | `backup:…/test` |
| the volume for the log is over 50 % full (planned) | the time left | urgent |

The database keeps running in all these cases.

## 7. Restore

```yaml
kind: Postgres
name: orders-restored
spec:
  class: production
  from: Postgres/orders@2026-12-22T14:20:00Z
```

- **Always a new database.** The old one is never written over. `from` is read once, when the database is made, and may stay in the file. Changed later, it is refused. `@newest` takes all that arrived.
- **The old one has to agree:** its `access` lists the new one as `restore`. This role opens the key of its backups and nothing else, also not to the same namespace. Without it the plan refuses and shows the line to add. The `Secret` in `reader` has to name `StatefulService/orders-restored-pg`.
- **The new one is independent.** It has its own key, logins, folder and history. The engine renames the database and its roles in one transaction and gives new passwords. Once it is made it no longer needs the old one.
- Before it starts, the plan checks that the moment is not before the oldest backup. (planned) Is the archive whole up to there, and is there room.
- Programs move over by changing `ref`. That is an ordinary commit with a plan.
- **An empty database is made, or one is restored, only if** both disks are empty and this object never had a database. **"Cannot be read" is not "empty":** the copy waits and says why. If the disks of a known database are empty, the state is `Missing` and a person decides. Then `from` does not count again.

**If all copies are gone, the same object can come back in its place** (built, tested with unit tests; the test on machines is in `e2e/two-machines/run.sh` and **not run yet**). To the question `Missing` comes the answer `from-backup`, or `from-backup@<moment>`, so no program needs another `ref`. It writes nothing over, because it counts only while the copy itself says that both disks are empty. If the server runs and only the database in it is gone, somebody dropped it, and the way stays a new object. Each lost `Volume` asks first, and is answered with `create-empty`: only then does the copy see empty disks. (planned: one answer for all, with `core/spec17-full-restore.md`)

- **The question comes back** when no restore has worked for an hour, with `from-backup` (also another moment) and `recreate`. The reason stands in the log of the copy.
- **If the server runs and only the database in it is gone,** the answer changes nothing and says so.
- **A new folder and a new key**, as after `new-backup-key`. The restored database has the identifier of the old one, and the old one may still be alive: two that write their log into one folder destroy each other's history. The number of the folder comes after the highest one in the state. (planned, for a control plane that was itself restored: after the highest one **in the place**, because the state may then be older than the last change of the key.) If the place holds a folder that the state does not know, the question says that newer backups are there and cannot be read.
- **New passwords** for all roles, because those in the backup and those in the restored secrets may be of different days.
- `dataGeneration` rises: a migration that ran after that moment is missing.
- The question names the first moment that can be restored, and that everything after the chosen one is lost. (planned) It names the last one too. In a drill it writes no backups.

**If the old object was deleted** (built 2026-12-23: `core/crates/control/src/past.rs`; unit tests there and in `src/decide.rs`, `e2e/backup/agent.sh` for the folder. **Not run yet** on machines with a deleted database). The database goes with one signature, and each of its keys only with another one. If more than a fifth of the objects of its target go at once, the brake for mass deletions asks for each of its parts as well. In the same step in which the database goes, the core writes a record:

- ID, name and class, and the namespace as (ID, `made_at`), as for volumes (`core/spec16-volume-backup.md`)
- the number that PostgreSQL gave it: without it a restore cannot begin
- `backup.to`: server, port, bucket, region, and the names of the two login Secrets, but no login
- for each folder its number, a reference to its key (never the key), and the moments: from when, and **at least until** when. Pieces of the log may have arrived after the core heard of the folder for the last time, so a restore looks into the folder itself
- when it was deleted, and who signed

No rows, no sizes, no names of roles, no password. It stays as long as one of its keys, and `status` counts such records, with ID and moments. A database without `system` was never made, and leaves none. **If the list of the folders cannot be read,** or an entry in it, the database does not go: it says `NotUnderstood`. Before 2026-12-23 such an entry was left out without a word, and a run on machines, with an older engine beside a newer core, lost the record that way (the key and the backups were still there).

- **The key has the ID of its database in its name** (`orders-pg-backup-<8 characters>`). Before, a database that was made again under the same name took the old key for its own, and whoever signed that one away later would have lost both.
- **The key waits for the record.** Until the database is gone nobody can sign for its key, because nobody could say yet what goes with it. After that the question names the database and the moments of this folder, and for the last key that nobody can bring this database back afterwards. The record goes with it. The audit log keeps which database that was, who signed, and when.
- **Who may bring it back.** (1) The same namespace, if it is still there: whoever may write a `Postgres` there, with `from: Postgres/<ID>@newest` or a moment. The old name gives a refusal that names the ID. Nobody is left who could agree, so it needs a **signature** before the engine sees anything (step `read-deleted-database`); the question names the database, the day of its end and the moments. (2) A namespace that was made again under the old name: only an owner of the installation, with a reason, by `kermanich backup adopt <namespace>`, which lists volumes and databases together; and then the signature as in (1). The name alone opens nothing, and a `made_at` of 0 is refused. (3) Any other namespace: nobody.
- **It becomes a new object** with a key and a folder of its own. For the old key it gets a `Secret` that only leads to it (`again-pg-source-<8 characters>-<folder>`), and that goes when the new database is born. Two people may ask for the same old one at once: both get theirs, each with a signature.
- **While somebody has signed for a restore, the key cannot go,** also not with a signature that was given before.
- **The old folder is only read,** also when a restore is broken off in the middle: no `expire`, no `stanza-create`, no file of ours. It gets the login `reader`, which the server lets write nothing there. The test kills a restore while it reads, and compares name, time and content of every file before and after.
- **Databases that were deleted before this** leave no record, and none is made for them. The guide says so.
- **Not covered:** an older backup of the control plane still holds a key that was signed away since. (planned: say so in the question)

**If everything is gone:** first the control plane is restored from its own backup, which holds the keys. Then this is the ordinary case. So a backup of a database is called good only when a backup of the control plane has its key (section 6).

**Restore test, each week:** the `Job` `orders-pg-test` restores a state into empty folders that are thrown away, compares every index with its table (`pg_amcheck --heapallindexed`) and reads every row (`pg_dumpall`). One time in two it takes the newest state, else a moment that nobody chose. It needs free space for the whole database on one machine.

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

A new object, as for a restore, so nothing is written over and the old one is a way back. Both live in one namespace.

```yaml
kind: Postgres
name: orders-prod
spec:
  class: production
  from: Postgres/orders      # no moment: the living database
```

1. The old one lists the new one in its `access` as `restore`. This gives the new one the login that only reads, until the copy is done.
2. **Rehearsal:** the whole copy with every comparison, while the old one stays open. `status.copy` says how long it took and how large it was. Both sides are read in the state of one moment, so rows that are written meanwhile are no difference.
3. **The real run** begins with one line in the old one: `movedTo: Postgres/orders-prod`. The plan refuses it before the rehearsal was good, and says for about how long writes will stop. That is the time of the rehearsal, so it is an estimate: a database that has grown takes longer.
4. The old one is closed: a trigger refuses each new login of `app` and `owner` with `moved to Postgres/orders-prod`, at once and not after a time-out, and the open sessions end. `reader` may still read.
5. `pg_dump` and `pg_restore` copy it into an empty database, and every table is compared by its number of rows and a sum over all of them. Sequences are compared too.
6. **Any difference, or a failure: the old one is opened again** by itself, and the status names the table. Nothing is tried again before a person says so. Nobody ever gets a connection to a copy that is not whole.
7. Equal: programs move over by changing `ref`. Writes stop until that commit is out.
8. The old one stays, closed, until its deletion is signed. **If the new one is given up,** the line `movedTo` is taken out, and the old one takes writes again. What was written to the new one is not in it, and the plan says so.

**When a copy may be thrown away.** Each try begins with an empty database, so the one before it is dropped, without a signature. That is right only as long as nobody but the engine has ever had a login there. The mark `copying <number>` of the database does not prove it: an engine of a release before 2026-12-23 does not know the mark, takes the half copy for its own database and gives it to programs. The proof is in the catalogue of the server: our logins are made closed and without a password, and only one that is given out gets a password.
- Is a login open, the engine drops nothing and asks (`HalfCopy`). `keep` goes on with the database as it is, `again` throws it away and copies anew. For `again` somebody has to sign, and programs keep their connection until then.
- The server looks once more, under the lock under which logins are opened, right before the drop. It refuses if a program ever had a password there, or if any login exists that is neither ours nor an administrator.
- The mark is in the catalogue and not in the database: PostgreSQL makes no database inside a transaction, and what lies inside is replaced by the copy. The database gets its mark under a name with our ID, and its real name after that, so none without a mark ever has that name.
- **Tested:** both answers with the state that the older engine writes (`decide.rs`). With the published engine itself (528fa67), a real server, a real agent and a program that writes: `OLDER=` of `e2e/backup/run.sh`, passed on 2026-12-23. The old engine took the half copy for its own and gave a password out. The new one asked and ordered nothing that drops, its server refused `renew` without a signature, and after `keep` the row of the program was there, with the same login.

Limits: large objects (`lo_create`) are not copied, because the login that reads may not see them; then the copy fails and says so. Roles, grants and event triggers that somebody made by hand are not copied. If the core cannot see the other object, nothing is closed and nothing is opened.

For large databases the time without writes is long. Logical replication without the pause comes later. `copies: 1` to `copies: 3` works in place, without a pause.

## 10. What must fit later

- **A standby in a second cluster.** It starts from the bucket, follows by streaming, and is **not a voter**, so it never slows or blocks a commit. Only a person who signs makes it primary. It takes a timeline above that of the old side, so the old side can only come back as a standby. A planned switch closes writes first and loses nothing.
- **Shared recovery markers.** The agent gets two calls: `hold` (new commits wait, at most 5 s, then it lets go by itself) and `mark <name>` (`pg_create_restore_point`, then the log is sent at once). A restore can name the marker instead of a time. The second cluster holds each marker until all databases have it.
- **What this asks of us now:** `from` accepts more than a time, the agent's protocol has a version, and nobody but the agent talks to Patroni.

## 11. Order of work

**Step 1 so far:** the copy agent for one copy, the signed orders, the certificates, our image, the engine's side, the checker and the test script `e2e/one-copy/run.sh`. A short run with 5 power cuts lost no confirmed row, and with `fsync` off the checker found the loss at once. **200 power cuts of a virtual machine lost none of 1.34 million confirmed rows** (2026-12-22, one copy, one host; a disk that lies about its cache is not covered). Missing: a release that carries the image, the list of packages for arm64, a choice of sizes and settings, and a run on a whole installation.

**Step 2 so far:** the agent makes backups by itself and restores a new database on a signed order. The engine has `backup`, `from` and `new-backup-key`, the core checks `from` in the plan and has two alerts, `backup:…/data` and `backup:…/test`. Missing: the default place of the installation, histories of deleted databases, and the gap check, which only matters with three copies.

**Step 3 so far:** the weekly test as a `Job`, and the way from `dev` to `production`.

**Tested on 2026-12-22** with real programs in one container (`e2e/backup/run.sh`: PostgreSQL 18.7, pgBackRest 2.60.2, Versity's server, the engine and its agents, small databases): a restore gives exactly the rows of its moment, also after everything was killed; the weekly test finds an index that no longer fits its table, which neither PostgreSQL nor a dump notices; with a wrong login or key the database runs on and keeps its log; a database restored through the engine has new names, logins and a folder of its own; the way from `dev` with a rehearsal under writes, a failure in the middle, the refusal and the way back. **Not tested:** a whole installation with the core, large databases, a slow or full bucket.

**Found by these tests:** libpq cannot log in to a server whose certificate is signed with Ed25519, because the password is tied to the certificate and that signature names no digest. So each copy signs its certificate with a P-256 key of its own, between it and the authority of the database. Programs need a TLS library that can check Ed25519 for the authority. OpenSSL can since 1.1.1. Older Java versions cannot; which ones was not tried.

**The authority never changes from one release to the next,** because programs keep it and check every later certificate with it. A test holds its bytes (`agent/keys.rs`). It did change once, before the class was open: the authority of the releases before 2026-12-23 allows no certificate in between, so OpenSSL refuses the copies of today with it ("certificate verify failed"), and rustls accepts them. Found with the published engine and a new agent on 2026-12-23. No user has such an authority, because those releases refuse `class: production`.

**`archive_timeout` can sleep after a restart.** PostgreSQL 18 starts its checkpointer before the recovery ends. If that process goes to sleep before then, it sleeps for `checkpoint_timeout` (15 minutes with our settings) and does not look at `archive_timeout` (postgres/postgres, `REL_18_STABLE`, `src/backend/postmaster/checkpointer.c`, `if (XLogArchiveTimeout > 0 && !RecoveryInProgress())`, read on 2026-12-22). Measured with plain servers and `archive_timeout=10s`: after an orderly restart 10 of 12 sent nothing for 40 s, and all of them after `pg_reload_conf()`. So the agent wakes that one process with SIGHUP once after each start. Without it a machine that breaks soon after a restart could lose up to 15 minutes instead of about one.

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
| 8 | The backup server on a machine of your own, guides, runbooks, reference | postgres, site | each guide run once by the test |

**After step 3 there is something useful:** one server with tested backups. Size: 6,000–8,000 lines with tests *(estimate)*.

**Needed from others**
- **node, core, sdk:** `questions` and the address (step 4) are not built today. An agent without them is refused by the plan, until `upgrade finish`.
- **sdk:** `Volume.maxSize`; the fields `backup`, `copies`, `maintenance`, `from`; the operations of section 8.
- **release:** runs our image program and builds the engine with the digest that it prints (section 2). The complete image in a registry of ours, `ghcr.io/kermanich/postgres`, waits for the open question in section 14 (planned).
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

On 2026-12-22 the owner approved the packages of step 2 and the test server for amd64; they lie on the test host. On 2026-12-23 `ca-certificates` was approved, to ship it unmodified. Not approved: arm64 of step 2, and everything of step 5. Sizes and checksums (SHA-256) come from the package lists of the makers, read on 2026-12-22. The image holds amd64 and arm64.

| For | What | Source | Bytes | SHA-256 |
|---|---|---|---|---|
| step 1 | `postgres:18.7-trixie`, index | docker.io/library/postgres | – | `5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579` (the one `dev` uses) |
| | the same, amd64 | | 168,623,404 | `07315615d76e42127d2030b527f049d8a0af49e64f2b6fe6fcde26f9ce4bf786` |
| | the same, arm64 | | 167,134,141 | `3f8da32bcff266c1338a4b719adafc9d7935e589a8ceb689c68ff3fa550ddc7e` |
| step 2 | `pgbackrest_2.60.2-1.pgdg13+1_amd64.deb` | apt.postgresql.org | 511,816 | `d970dfff4f7a2860c13e953b3c8f1fd9ae9d486328b980f8389d28f0d2714ef9` |
| | the same, arm64 | | 453,852 | `241a6df5141c3c521567143321d34dbced69638df6c12faeb998d6591d1c101b` |
| | `libssh2-1t64_1.11.1-1+deb13u2_amd64.deb`, needed by pgBackRest | deb.debian.org | 245,240 | `dbb1024c192d4d292b7cfa902b96076cfe81b56a5eed4fb28da36e8bf543e49a` |
| | the same, arm64 | | 236,268 | `245565f4ce5493d67a3c54e26bc3d9cf28b1b70eeb912de7cda61af52268017d` |
| | `ca-certificates_20250419+deb13u1_all.deb`, the public authorities, for both processors. MPL-2.0 for the certificates, GPL-2+ for the scripts | deb.debian.org | 160,720 | `c10585ac22c7f617a73d394eea29ba71d0356f350ae973b19043d1b017f80f54` |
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

### Ready, with something left to clean up

Old passwords can wait for a signature, as after two rotations within an hour. The answer `from-backup` counts as a rotation. The database is `ready` all the same: it takes connections, sends its log and has its new passwords. `kermanich why` names each old password that waits and the command that signs it, and `kermanich status` shows the questions as before. The brake itself is the same.

- **The engine** waits only for the parts that it still wants. Until 2026-12-23 it also waited for those on their way out, so a database that worked said "not ready" until somebody signed.
- **The core** adds to `why` of an object that is ready the parts of it that are on their way out and wait for a person. This holds for every kind.

Unit tests show both. The run on several machines with it is still to come.

### Open, for the owner: one signature for a database with all its parts

Nothing of this is built. It would change what goes without a signature of its own, so it is not ours to decide.

**Today** the gate of the core asks for every single object once more than 10 objects of a target, or more than a fifth of them, are to go within an hour (`core/crates/control/src/gate.rs`). On 2026-12-23 a database was deleted from a target with 24 objects. It has seven parts or more, so after the signature for the database there were five more for parts without any data: its `StatefulService`, a `Job` and three logins. The question for the key of its backups stood between them. That is the danger: whoever has signed five harmless questions does not read the sixth.

**It also stops passwords.** A rotation makes three new passwords and deletes the three before them, and the brake counts these. On 2026-12-23, in a target with 18 objects, the second `rotate` within an hour waited for three signatures: "6 of 18 objects of this target are to be deleted". Nothing was lost, and programs had the new passwords. Whether an old password that nobody uses any more shall count is part of the same question.

**Suggested:**

1. **One question** names the database and every part that goes with it: kind, name, ID and step. What is not in it stands below: "these ask on their own".
2. **One signature over exactly this list.** It answers only the brake, only for these IDs and steps, only for this plan, and for one hour like every other.
3. **What comes later or differs asks anew:** a part that was made after the question, that has another ID, or that goes by another step.
4. **A loss is never covered.** Keys, volumes and backups each ask on their own, as today. If a part gets something to lose after the signature, it asks.
5. **Only parts that belong to nobody else.** One that a second object owns too stays, and is not in the list.
6. The parts still count for the rest of the target. A second database that goes in the same hour meets the brake sooner, and not later.
7. "The plan that was expected did not contain this delete" still stops everything, also a part in the list.

**What is given up:** the brake looks a second time at each part. With one signature, whoever signs without reading loses all parts without data at once, and the database stands still. It can be made again from the files, because disks, keys and backups are still there.

| | One deletion and its parts | Many at once | Data |
|---|---|---|---|
| Kubernetes `7a1b75d94198`, Apache-2.0: `apimachinery/pkg/apis/meta/v1/types.go` (`DeletionPropagation`), `pkg/controller/garbagecollector/garbagecollector.go` (`attemptToDeleteItem`) | whoever deletes the owner deletes all that names it as its owner and has no other. `Background` and `Foreground` only choose the order, `Orphan` leaves the parts. Parts that are made later go too | this code counts nothing and asks nobody | makes no difference here |
| OpenTofu `4a6a490e3ab9`, MPL-2.0, read only: `internal/backend/local/backend_apply.go`, `backend_local.go`, `internal/tofu/node_resource_abstract_instance.go` | the plan lists every object, and one `yes` is for all of them. A saved plan is refused once the state has changed ("Saved plan is stale") | the same one `yes` | in the same `yes`. `prevent_destroy` makes the whole plan fail instead of asking, and is gone together with the block that has it |
| Suggested | the list and the one answer as in OpenTofu, tied to IDs and not to a whole state: what somebody else changes elsewhere does not make it void | the brake stays, and sees the parts as one decision | always a signature of its own |

**A second case for the same decision,** seen in a test on 2026-12-23. If the database cannot be read at the moment when its delete is ordered, for example because it is just restarting, nobody knows yet what is lost. The question then says only "this may lose data". After that signature a second question comes, "this loses the whole database orders", and it wants a signature too. That is safe, but one person signs twice for one thing.

**Before it is built:** the table of all combinations in `gate.rs` gets the new input "named in a signature for its owner", and a test tries a part that was swapped, one that came later, one that is shared, and one that has something to lose.

## 15. Prior art read

Read for ideas; no code was taken.

| Source, commit, licence | Files | We take | We do differently |
|---|---|---|---|
| Patroni 5.0.0 `b9178e7f`, 4.1.6 `6510101a`, MIT | `patroni/ha.py` (`_is_healthiest_node`, `enforce_primary_role`), `quorum.py`, `postgresql/sync.py`, `postgresql/rewind.py` (`_archive_ready_wals`), `dcs/etcd3.py` (`_update_leader`); `postgresql/__init__.py` (`pgcommand`, `_pre_promote`, `promote`); `docs/dcs_failsafe_mode.rst`, `replication_modes.rst`, `watchdog.rst`, `yaml_configuration.rst`; issues 3828, 3872, 3875; changes 3803, 3815, 3837 | all of it, as a program | the etcd leader is moved away; a guard before the rewind; the agent instead of a watchdog device |
| etcd 3.6.18 `b75920ea`, Apache-2.0 | `server/etcdserver/server.go` (`MoveLeader`), `server/etcdserver/api/v3rpc/maintenance.go`; issue 22714, pull request 22850 | all of it, as a program; only the leader itself accepts the order to hand over | – |
| CloudNativePG 1.31.0 `a2a22c88`, Apache-2.0 | `docs/src/recovery.md` | a restore is a new cluster, also from the store of one that is gone, and refuses to write its log into a place that has some | there a person has to have kept the place and the secrets; here the core writes them down when the database goes |
| CloudNativePG 1.31.0 `a2a22c88`, Apache-2.0 | `docs/src/failover.md`, `instance_manager.md`, `wal_archiving.md` | wait until all receivers have ended before promotion; refuse an archive that has history | no Kubernetes API; the copies decide |
| CloudNativePG `e316505c`, Apache-2.0 | `pkg/resources/status/transactions.go` (`SetClusterReadyCondition`), `api/v1/cluster_types.go` (`DanglingPVC`) | `Ready` is one condition, and disks that nobody uses are listed beside it in the status | there `Ready` is the phase "healthy" of the whole cluster; here it means the parts that are still wanted, and what waits stands in `why` with the command that ends it |
| Kubernetes `e44457dc`, Apache-2.0 | `pkg/controller/deployment/sync.go` (`calculateStatus`), `util/deployment_util.go` (`DeploymentComplete`) | "available" counts what serves; that old copies are gone is another question ("complete") | one condition and `why`, not two conditions |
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
