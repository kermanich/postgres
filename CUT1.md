# What build 1 leaves out

| Left out | Why, and what happens instead |
|---|---|
| `dump`, `load` | cut first, as planned. They also need a stream between client and engine that the protocol does not have |
| `shell` | a session is the node's job, and the engine protocol has no streams |
| The name `<name>.postgres.<namespace>…` | `host` is the service name of the server, `pg18.<namespace parts, innermost first>.<installation>.internal`. The alias needs names that are not a `Service` |
| TLS and a CA certificate in class `dev` | there is no `Domain` yet. Traffic stays on one machine |
| `uri` with a password | a connection can hold a reference to a secret, not a text with one inside. `uri` is given without the password |
| Noticing a password that somebody changed by hand | CloudNativePG compares `pg_authid.xmin`. We compare the secret version that we noted beside the login |
| `external` with an administrator who is not a superuser | not tested. `ALTER DEFAULT PRIVILEGES FOR ROLE` needs membership in that role |
| `external` with `tls: verify` against a real certificate | only the refusal of a server without TLS is tested |
| `list` | always an error, never an empty list: without an object the engine knows no server. `find` works |
| Growing a full volume | the engine reports `StorageFull`. Growing is for the core, and `maxSize` comes later |
| An unfinished draft `kermanich-<object ID>` when a stranger takes the name between two statements | stays until a person removes it. It is empty |

## What was awkward in the engine interface

**Added to the sdk** (commits that start with "Contract:")
- `Subject.answers` and `Subject.operation`. Without them an `Ask` could never be answered, and `rotate` could not reach the engine.
- `Child.shared`. One object has one owner, but 50 databases share one server.
- `holders` in the status of a `Secret`. The server knows sessions, but not whether a program that is idle right now will come back with the old password.

**Still awkward**
1. `list(installation)` has no subject, and an engine without state knows no servers. Strays on a shared server can only be found per object, with `find`. A list of known servers, or a subject of the engine itself, would solve it.
2. `NotFound` carries no values. Once the database is dropped, `read` cannot say which roles are left, so `next` relies on `done` for `drop-roles`.
3. Letting the children go takes the way to the server with them. The next reading is then `CannotTell` for ever, and the engine has to remember in `engine_state` that it was finished.
4. A child `Secret` cannot be given a new version, so each rotation needs new child objects. The core must not ask a person about deleting the old ones: they have `onLoss: reissue`.
5. A connection can hold a reference to a secret, but no text with one inside. `uri` is therefore without its password.
6. `Next` cannot set a condition. "Storage is full" reaches people only as the fault of a refused call, and "no backup" only as a plan line.
7. A `create` that finds somebody else's object has no outcome of its own. We answer `Done` with its handle, and the next `next` asks.
8. Check 7 of the conformance tests (adoption without a write) cannot hold for a database: its users need new logins.
