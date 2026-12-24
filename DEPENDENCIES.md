Direct dependencies beside the `sdk` crates. The tree below them is MIT, Apache-2.0, BSD, ISC, Zlib, Unicode or BlueOak, or offers one of these as a choice.

| Crate | Licence | Why |
|---|---|---|
| tokio | MIT | sockets and tasks |
| tokio-postgres 0.7.19, postgres-protocol 0.6.13 | MIT or Apache-2.0 | PostgreSQL client, SCRAM verifiers |
| tokio-postgres-rustls 0.14.0 | MIT | TLS for class `external` |
| rustls 0.23 with `ring` | Apache-2.0, ISC or MIT; ring Apache-2.0 and ISC | the same. The other provider includes code under the OpenSSL licence |
| rcgen 0.14 with `ring`, time 0.3 | MIT or Apache-2.0 | the authority and the certificate of each production database |
| ring 0.17 | Apache-2.0 and ISC | signed orders between engine and copy agent |
| rustix 1.1 | Apache-2.0 or MIT | signals, ended processes, free space |
| serde_json 1 | MIT or Apache-2.0 | orders and state of the copy, manifests of images |
| sha2 0.10, tar 0.4 | MIT or Apache-2.0 | our layer of the image |
| rustls-native-certs 0.8 | Apache-2.0, ISC or MIT | root certificates of the machine |

## In the image of `class: production`

Taken out of packages after their checksums were checked (`src/image.rs`, sizes and sources in `spec5.md`, section 13). The file `copyright` of each package is in the image, under `/usr/share/doc/<package>/`.

| Package | Licence | What of it |
|---|---|---|
| pgbackrest 2.60.2 | MIT, parts BSD-2-Clause or public domain | the program |
| libssh2-1t64 1.11.1 | BSD-3-Clause, parts ISC | the library, which pgBackRest needs to start |
| ca-certificates 20250419 | MPL-2.0 for the certificates (Mozilla's `certdata.txt`), GPL-2+ for the scripts | all of it, unmodified, and one file with all certificates one after the other |

The layers below are those of the published image `postgres`, unchanged.
