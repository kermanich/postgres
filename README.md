# kermanich postgres

The add-on behind `kind: Postgres`: databases, a login of its own for each program that uses one, and passwords that nobody has to see.

Part of [kermanich](https://github.com/kermanich), one control plane for a cluster and the cloud around it. **Early work: not ready for production.**

It runs PostgreSQL 18 on your own machines, one server for each namespace, without replicas yet. A database that vanished is never quietly made again, empty: it asks a person first. A class for Amazon RDS is designed but not built.

```
kermanich-engine-postgres       # no arguments
```

| Setting | Default | Meaning |
|---|---|---|
| `KERMANICH_RUN` | `/run/kermanich` | listens on `engines/postgres.sock`, asks the courier on `courier.sock` in it |
| `KERMANICH_CALLERS` | the user `kermanich` and the engine's own user | user IDs that may call, separated by commas |
| `KERMANICH_POSTGRES_TEST_IMAGE` | – | only for tests: opens the unfinished `class: production` with this image, named by its digest |
| `KERMANICH_POSTGRES_DIAL` | – | `host:port` to connect to instead of the service address. For tests and repairs |

`cargo test` needs Docker. It starts containers named `kerm-pg-…` and removes them. The `sdk` repository has to be next to this one.


## Specs

[`spec1.md`](spec1.md) · [`spec5.md`](spec5.md) · what is left out: [`CUT1.md`](CUT1.md)

## Licence

Apache-2.0, see [`LICENSE`](LICENSE).
