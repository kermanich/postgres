# kermanich postgres

The add-on for the base resource `Postgres`. Part of [kermanich](https://github.com/kermanich/design/blob/main/IDEA.md), a planned replacement for Kubernetes and Terraform Enterprise.

**Build 1 is built and tested against PostgreSQL 18 in Docker, not yet together with the real core, node and courier.** The specs say what each 8-hour build produces. Numbers count builds of the whole system, so some are missing here.

```
kermanich-engine-postgres       # no arguments
```

| Setting | Default | Meaning |
|---|---|---|
| `KERMANICH_RUN` | `/run/kermanich` | listens on `engines/postgres.sock`, asks the courier on `courier.sock` in it |
| `KERMANICH_CALLERS` | the user `kermanich` and the engine's own user | user IDs that may call, separated by commas |
| `KERMANICH_POSTGRES_DIAL` | – | `host:port` to connect to instead of the service address. For tests and repairs |

`cargo test` needs Docker. It starts containers named `kerm-pg-…` and removes them. The `sdk` repository has to be next to this one.

- [`CUT1.md`](CUT1.md): what build 1 leaves out, and what was awkward in the engine interface
- [`spec1.md`](spec1.md): build 1
- [`spec5.md`](spec5.md): build 5

Licence: Apache-2.0.
