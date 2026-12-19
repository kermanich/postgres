# postgres, build 1: the first add-on

Status: built, 2026-12-19. Cuts are in [`CUT1.md`](CUT1.md).

> **Changed while building.** `create-role-a` and `-b` became `create-roles`, one transaction for all nine roles. All three passwords of a generation are set in one call, `set-passwords <n>`. Each password is a child `Secret` named `<database>-<role>-<n>`: odd numbers belong to login `_a`, even ones to `_b`. A rotation adds the next three and drops the old three once nobody holds them. What is done is noted in comments on the database and the roles, in the same transaction as the change where PostgreSQL allows it, so the server itself says how far a killed engine came. The owner's logins act as `<database>_owner`, or tables would belong to a login that the next rotation locks.

An engine for the base resource [`Postgres`](https://github.com/kermanich/design/blob/main/base-resources/postgres.md), with the classes `dev` and `external`. Its second purpose is to test the add-on interface: **if this engine needs anything that [`sdk/spec1.md`](https://github.com/kermanich/sdk/blob/main/spec1.md) does not offer, the interface is wrong and is changed for everyone.**

## 1. Scope

**In:** class `dev` (one server per namespace and major version, no failover, no backup), class `external` (a server you already run), databases, roles, connections, password rotation, extensions, finding existing databases.
**Out:** the production class with failover, backup and restore (build 5), RDS (build 3), major version upgrades (5).

## 2. Class `dev`

`Children` returned by `Next`, owned by the first database that needs the server:

| Child | Content |
|---|---|
| `Volume/pg18-data` | 10 GiB, grows to 50 |
| `Service/pg18` | one copy, `oneVersionOnly: true`, the official `postgres:18` image by digest, port 5432 |
| `Secret/pg18-admin` | generated, readable by this engine only |

- The server belongs to the namespace, not to one database. Deleting one database never removes the server while another uses it.
- A single writer is guaranteed by `Volume`: the new copy cannot mount until the old one is gone.
- `shared_buffers` is 32 MB and `max_connections` 100. `fsync` stays on, also in `dev`.
- Shown in every plan: "class dev: no backup, not for production".

## 3. Class `external`

`provider: {external: {host, port, database, adminSecret, tls}}`. The engine creates roles and, only with `create: true`, the database. It never drops an external database. Removing the object removes the roles it made and nothing else.

## 4. Steps

Each row is one `Call`. All SQL names are quoted by the server's own `format('%I')`, never by joining text.

| Step | SQL or action | Safe to repeat because | Loss |
|---|---|---|---|
| `create-database` | `CREATE DATABASE`, with our object ID as comment | we choose the name. A database of that name **without** our ID leads to `Ask` | nothing |
| `create-role-a`, `create-role-b` | two login roles per access role (`app`, `reader`, `owner`) | name | nothing |
| `grant` | default privileges for tables that come later too | harmless | nothing |
| `set-password` | random 32 bytes from the secret service, sent as a SCRAM verifier, so the password never reaches the server's log | harmless | nothing |
| `extension` | `CREATE EXTENSION IF NOT EXISTS` | harmless | nothing |
| `drop-database` | `DROP DATABASE … WITH (FORCE)` | checked by ID in the comment first | **data** |
| `drop-role` | after no session uses it | name | nothing |

A crash between `CREATE DATABASE` and the comment leaves a database without our ID. So the engine first creates it under a fresh name that contains the ID, comments it, and then renames it.

**Rotation** uses the two roles: set a new password on the unused one, test a login, give out the new version, wait until no session uses the old role, then lock it. Programs see a normal rollout.

## 5. Connection

Delivers `host`, `port`, `database`, `username`, `password`, `uri` and the CA certificate, in the layout of `pod.md`. The host is `orders.postgres.shop.<installation>.internal`, a name that stays the same when the class changes later.

## 6. Operations

| Operation | Effect | Loses |
|---|---|---|
| `rotate` | acts | nothing |
| `shell` | opens a session as `reader`, or as `owner` with a reason | – |
| `dump`, `load` | to or from a file on the client | `load` into a database with tables: **data** |
| `adopt` | takes over an existing database by name | nothing |

## 7. When things fail

| Failure | Result |
|---|---|
| Server not reachable | `CannotTell`. Never "the database is gone" |
| Database is missing although it existed | `Ask`: create an empty one, or point to another. Never recreated silently |
| Disk full | condition `StorageFull`. The volume grows up to its limit |
| Engine killed at any step | the next step finds out what happened by name and comment |

## 8. Prior art read

| Source | Take | Do differently |
|---|---|---|
| CloudNativePG, the clone named in [`postgres.md`](https://github.com/kermanich/design/blob/main/base-resources/postgres.md) section 11 | managed roles and how it compares them with the catalogue | two login roles per access role, so that a rotation has no gap |
| PostgreSQL manual on [`CREATE DATABASE`](https://www.postgresql.org/docs/18/sql-createdatabase.html) and [`ALTER DEFAULT PRIVILEGES`](https://www.postgresql.org/docs/18/sql-alterdefaultprivileges.html) | – | – |

| CloudNativePG `3658afdc`, `internal/management/controller/roles/roles.go` (`evaluateNextRoleActions`) and `postgres.go` (`List`, `Update`, `GetLastTransactionID`) | a comparison without side effects that names the action for each role; only SCRAM verifiers are sent; `DROP ROLE IF EXISTS` | it remembers `pg_authid.xmin` and the version of the Kubernetes Secret in its own status. We note the secret version in the role's comment, so nothing has to be remembered. It ignores roles that it does not know by name. We refuse a role that has our name but not our mark. It sets one password in place, which breaks clients until they reload |

## 9. Tests

- All conformance tests of `sdk`, against a real PostgreSQL 18 in a container.
- A kill after every single step, for create, rotate and delete.
- 50 databases in one namespace share one server. Deleting 49 leaves the last one working.
- A rotation under load: no failed query.
- The server's log with `log_statement = all` contains no password.

## 10. Order of work and cut list

Hours 2–5, one agent. **Cut first:** `dump` and `load`, `external`, `extension`. **Never cut:** the kill tests, and the refusal to recreate a missing database.

Size: about 2,500 lines including tests *(estimate)*.
