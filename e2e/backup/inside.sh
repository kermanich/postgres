#!/bin/bash
# Runs as root in the throwaway container of run.sh: PostgreSQL and pgBackRest against the S3 server.
# `inside.sh before` leaves a backup, `inside.sh after` restores what a thief has removed.
set -uo pipefail
[ -d /debs ] && [ -f /run/.containerenv ] || { echo "only in the container of run.sh"; exit 1; }
B=/usr/lib/postgresql/18/bin failed=0
check() { local what=$1; shift; if "$@" > /tmp/out 2>&1; then echo "  PASS  $what"; else failed=1; echo "  FAIL  $what"; tail -5 /tmp/out | sed 's/^/        /'; fi; }
pg() { setpriv --reuid=999 --regid=999 --clear-groups env HOME=/tmp "$@"; }
sql() { pg psql -XAtq -v ON_ERROR_STOP=1 -h /tmp -p "$1" -U postgres -c "$2"; }
rest() { pg pgbackrest --stanza=main "$@"; }
rows() { [ "$(sql "$1" 'SELECT count(*) FROM t')" = "$2" ] || { sql "$1" 'SELECT count(*) FROM t'; return 1; }; }
now() { date -u '+%Y-%m-%d %H:%M:%S+00'; }
# restore <folder> <port> <moment> <more...>
restore() {
    local to=$1 port=$2 at=$3; shift 3
    pg mkdir -m 700 "$to" && rest --pg1-path="$to" --type=time --target="$at" --target-action=promote "$@" restore &&
        pg $B/pg_ctl -D "$to" -w -t 120 -l "$to.log" -o "-p $port -k /tmp -c listen_addresses= -c archive_mode=off" start || { tail -5 "$to.log"; return 1; }
    for _ in $(seq 60); do [ "$(sql "$port" 'SELECT pg_is_in_recovery()')" = f ] && return; sleep 1; done; return 1
}
case $1 in
before)
    dpkg --force-depends -i /debs/pgbackrest_*.deb /debs/libssh2*.deb > /tmp/out 2>&1
    if ldd "$(command -v pgbackrest)" | grep 'not found'; then
        echo "  NOTE  the image lacks libraries; libxml2 is added"; dpkg --force-depends -i /debs/libxml2*.deb > /dev/null 2>&1
    else echo "  NOTE  libxml2 is in the image already"; fi
    check "pgBackRest starts: $(pgbackrest version)" pgbackrest version
    install -d -o 999 -g 999 /var/log/pgbackrest /var/spool/pgbackrest /etc/pgbackrest
    cat > /etc/pgbackrest/pgbackrest.conf <<C
[global]
repo1-type=s3
repo1-path=/pg/db1
repo1-s3-bucket=$BUCKET
repo1-s3-endpoint=s3.test
repo1-s3-region=us-east-1
repo1-s3-key=$PG_KEY
repo1-s3-key-secret=$PG_SECRET
repo1-s3-uri-style=path
repo1-storage-port=$PORT
repo1-storage-ca-file=/ca.pem
repo1-cipher-type=aes-256-cbc
repo1-cipher-pass=only-for-this-test
repo1-retention-full=1
start-fast=y
log-level-console=warn
lock-path=/tmp
[main]
pg1-path=/tmp/pg
pg1-port=5601
pg1-socket-path=/tmp
C
    chown 999:999 /etc/pgbackrest/pgbackrest.conf; chmod 600 /etc/pgbackrest/pgbackrest.conf
    check "a database" pg $B/initdb -D /tmp/pg -U postgres --data-checksums
    check "starts" pg $B/pg_ctl -D /tmp/pg -w -l /tmp/pg.log -o "-p 5601 -k /tmp -c listen_addresses= -c archive_mode=on -c wal_level=replica -c 'archive_command=pgbackrest --stanza=main archive-push %p'" start
    check "a place for its backups" rest stanza-create
    check "the log arrives there" rest check
    check "a full backup" rest --type=full backup
    sql 5601 "CREATE TABLE t AS SELECT generate_series(1,1000) n"
    sleep 2; now > /tmp/good; sleep 2
    sql 5601 "INSERT INTO t SELECT generate_series(1001,1500)"
    check "more log" rest check
    check "restore to a moment" restore /tmp/r1 5602 "$(cat /tmp/good)"
    check "it holds exactly what was there then" rows 5602 1000
    pg $B/pg_ctl -D /tmp/r1 -m immediate stop > /dev/null
    sleep 2; now > /tmp/whole; sleep 2
    check "a second full backup, and the first one expires with this login" rest --type=full backup
    check "one backup is left" test "$(rest --output=json info | grep -o '"type":"full"' | wc -l)" = 1
    ;;
after)
    check "without versions nothing is left to restore" test "$(rest --output=json info | grep -c '"type":"full"')" = 0
    check "restore from the bucket as it was before the thief and the expiry" restore /tmp/r2 5603 "$(cat /tmp/good)" --repo=1 --repo-target-time="$(cat /tmp/whole)"
    check "it holds exactly what was there then" rows 5603 1000
    ;;
esac
exit $failed
