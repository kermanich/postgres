#!/bin/bash
# Runs as root in a throwaway container of run.sh: our copy agent makes the backups, and a second one restores.
set -uo pipefail
[ -d /debs ] && [ -f /run/.containerenv ] || { echo "only in the container of run.sh"; exit 1; }
failed=0
check() { local what=$1; shift; if "$@" > /tmp/out 2>&1; then echo "  PASS  $what"; else failed=1; echo "  FAIL  $what"; tail -30 /tmp/out | cut -c1-300 | sed 's/^/        /'; fi; }
until_ok() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 1; done; }
is() { local a; a=$("${@:2}"); [ "$1" = "$a" ] || { echo "$a, not $1"; return 1; }; }
if [ -d /files ]; then cp -r /files/. /; else dpkg --force-depends -i /debs/pgbackrest_*.deb /debs/libssh2*.deb > /dev/null 2>&1; fi
check "pgBackRest starts" pgbackrest version
mkdir -p /s/server /s/right /s/wrong /s/reader
for k in password agent; do head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > /s/server/$k; done
cp /login/{key,secret,ca} /s/right/; cp /login/reader/* /s/reader/; cp /s/right/* /s/wrong/; echo wrong > /s/wrong/secret; cp /login/cipher /s/; chown -R 999:999 /s; chmod -R u=rwX,go= /s
as() { setpriv --reuid=999 --regid=999 --clear-groups "$@"; }
# agent <name> <port> <login> <words...>
agent() {
    local d=/a/$1 port=$2 name=$1 login=$3 more=(); shift 3
    # The folder that a restore reads from, with a login that only reads, and its number.
    [ -z "${FROM:-}" ] || more=(KERMANICH_SOURCE_LOGIN="/s/${READER:-reader}" KERMANICH_SOURCE_CIPHER="${KEY:-/s/cipher}" KERMANICH_SOURCE_BUCKET="$BUCKET" \
        KERMANICH_SOURCE_ENDPOINT=s3.test KERMANICH_SOURCE_PORT="$PORT" KERMANICH_SOURCE_FOLDER="/pg/$FROM" KERMANICH_SOURCE_SYSTEM="${SYSTEM:-}")
    as env "${more[@]}" KERMANICH_BACKUP_BUCKET="$BUCKET" HOME=/tmp KERMANICH_DATA="$d/data" KERMANICH_WAL="$d/wal" KERMANICH_RUN="$d/run" KERMANICH_PORT="$port" \
        KERMANICH_SECRET=/s/server KERMANICH_BACKUP_LOGIN="/s/$login" KERMANICH_BACKUP_CIPHER="${CIPHER:-/s/cipher}" KERMANICH_BACKUP_ENDPOINT=s3.test \
        KERMANICH_BACKUP_PORT="$PORT" KERMANICH_BACKUP_FOLDER="/pg/${FOLDER:-$name}" /agent "$@"
}
prepare() { install -d -o 999 -g 999 -m 700 /a "/a/$1" "/a/$1/data" "/a/$1/wal" "/a/$1/run"; }
state() { agent "$1" "$2" right order state; }
phase() { state "$@" | sed -n 's/.*"phase":"\([a-z]*\)".*/\1/p'; }
word() { state "$@" | grep -o '"word":"[a-z ]*"' | head -1 | cut -d'"' -f4; } # the first one is that of the backup
sql() { as psql -XAtq -v ON_ERROR_STOP=1 -h "/a/$1/run/socket" -U postgres -c "$2"; }
stop() { pkill -TERM -x -f '/agent run'; for _ in $(seq 60); do pgrep -x postgres > /dev/null || return 0; sleep 1; done; return 1; }
refused_by_right() { local out; out=$(role "$1" app "ALTER TABLE t ADD y int" 2>&1) && return 1; echo "$out"; grep -q "must be owner" <<< "$out"; }
# sent <name>: the piece of the log that is written now, LAST, goes away within 100 s. If not, it says what went wrong.
gone() { [ -n "$LAST" ] && [[ ! $(sql "$1" "SELECT coalesce(last_archived_wal,'') FROM pg_stat_archiver") < $LAST ]]; }
sent() {
    until_ok 100 gone "$1" && return
    echo "waits for $LAST at $(date -u +%T)"; sql "$1" "SELECT 'archiver', * FROM pg_stat_archiver"; grep -ai "archive\|error" "/tmp/$1.log" | tail -25 | cut -c1-300
    return 1
}
refused() { local out; out=$("$@" 2>&1) && { echo "it was accepted: $out"; return 1; }; echo "$out"; grep -q "$WHY" <<< "$out"; }

prepare one; agent one 8111 right run > /tmp/one.log 2>&1 &
check "it waits for an order" until_ok 30 is empty phase one 8111
agent one 8111 right order make > /dev/null
check "a new database" until_ok 60 is running phase one 8111
check "a backup by itself" until_ok 120 is good word one 8111
SYSTEM=$(state one 8111 | sed -n 's/.*"system":"\([0-9]*\)".*/\1/p')
sql one "CREATE TABLE t AS SELECT generate_series(1,1000) n"; sleep 2
AT=$(date -u '+%Y-%m-%d %H:%M:%S+00'); sleep 2
sql one "INSERT INTO t SELECT generate_series(1001,1500)"
LAST=$(sql one "SELECT pg_walfile_name(pg_current_wal_lsn())")
check "the newest log goes away by itself within 100 s" sent one
# Some pieces that are full, with rows that can be compressed only a little.
[ -z "${MANY:-}" ] || sql one "CREATE TABLE filler AS SELECT n, md5(random()::text) a, md5(random()::text) b FROM generate_series(1, 500000) n"
for n in 1 2 3 4; do
    sql one "INSERT INTO t VALUES (-$n)"; LAST=$(sql one "SELECT pg_walfile_name(pg_current_wal_lsn())"); sql one "SELECT pg_switch_wal()" > /dev/null
done
check "and four more pieces" sent one
check "an orderly stop" stop

if [ -n "${MANY:-}" ]; then
    echo "== the weekly test with $MANY pieces of the log, as a database that writes all the time has after some months"
    # A piece a minute is 86,400 in 60 days. All have the content of the largest one, so its checksum in their names
    # is right. Links, because so many full ones have no room: each 500 are one file.
    all() { find "/objects/$BUCKET/pg/one/$SYSTEM/archive/main" -type f -regextype egrep -regex '.*/[0-9A-F]{24}-.*' "$@"; }
    LAST=$(all | sort | tail -1) FULL=$(all -printf '%s %p\n' | sort -n | tail -1 | cut -d' ' -f2-)
    [ -s "$LAST" ] && [ -s "$FULL" ] || { echo "  FAIL  no piece"; exit 1; }
    echo "        each piece has $(stat -c %s "$FULL") bytes, compressed and encrypted"
    copies() { # with the attributes, in which the S3 server keeps what it knows about a file
        perl -e 'my ($f, $n, $like) = @ARGV; $f =~ m{^(.*)/[0-9A-F]{16}/([0-9A-F]{8})([0-9A-F]{8})([0-9A-F]{8})-} or die; my ($d, $t, $at) = ($1, $2, hex($3) * 256 + hex($4));
            my ($end) = $like =~ m{/[0-9A-F]{24}(-[^/]*)$} or die;
            for my $i (1 .. $n) { my $s = $at + $i; printf "%s/%s%08X/%s%08X%08X%s\n", $d, $t, $s >> 8, $t, $s >> 8, $s & 255, $end }' "$LAST" "$MANY" "$FULL" > /tmp/names || return 1
        while read -r d; do mkdir -p "$d"; done < <(sed 's|/[^/]*$||' /tmp/names | uniq)
        xargs -d '\n' -P 8 -n 500 sh -c 'f=$1; shift; cp --preserve=all "$f" "$1" || exit 255; f=$1; shift; for t; do ln "$f" "$t" || exit 255; done' sh "$FULL" < /tmp/names
    }
    check "they are there" copies; echo "        $(find "/objects/$BUCKET/pg/one" -type f | wc -l) files"
    # The most that the agent and pgBackRest had together, each second.
    (m=0; while sleep 1; do n=0; for p in $(pgrep -x pgbackrest; pgrep -f '^/agent test'); do n=$((n + $(awk '/^VmRSS/{n = $2} END{print n + 0}' /proc/$p/status 2> /dev/null || echo 0))); done; [ $n -gt $m ] && { m=$n; echo $((m / 1024)) > /tmp/most; }; done) & SAMPLER=$!
    prepare many; SECONDS=0
    FROM=one check "the weekly test of a moment is good" agent many 8113 right test "$AT"
    echo "        $SECONDS s, at most $(cat /tmp/most) MiB"; grep "is good\|every file\|knows" /tmp/out | sed 's/^/  NOTE  /'
    kill $SAMPLER; echo 0 > /tmp/most; SECONDS=0
    agent one 8111 right run > /tmp/many.log 2>&1 &
    check "the database starts, and calls its backup good" until_ok 900 is good word one 8111; echo "        $SECONDS s"
    check "an orderly stop" stop
    exit $failed
fi

if [ -d /files ]; then
    # The authority of this test stands for a public one: nothing here may reach a real service.
    echo "== a server with the certificate of a public authority, and no \`ca\` in the login"
    ALL=/etc/ssl/certs/ca-certificates.crt
    made() { mkdir -p /tmp/made; touch /tmp/none; LC_ALL=C /usr/sbin/update-ca-certificates --default --certsconf /tmp/none --etccertsdir /tmp/made; cmp /tmp/made/ca-certificates.crt $ALL; }
    check "the list of the image is what the script of Debian makes" made
    echo "        $(grep -c 'BEGIN CERT' $ALL) public authorities"
    cp -r /s/right /s/public; cp -r /s/reader /s/public-reader; rm /s/public/ca /s/public-reader/ca; chown -R 999:999 /s
    prepare public; agent public 8116 public run > /tmp/public.log 2>&1 &
    check "it waits for an order" until_ok 30 is empty phase public 8116
    agent public 8116 public order make > /dev/null
    check "with an unknown authority it says what to do" until_ok 120 eval 'state public 8116 | grep -q "signed by no public authority. If this server has an authority of its own, put its certificate into the secret with the login, as .ca."'
    check "and is not good" is "not known" word public 8116
    cat /login/ca >> $ALL
    check "once the authority is a public one, the backup is good" until_ok 180 is good word public 8116
    SYSTEM2=$(state public 8116 | sed -n 's/.*"system":"\([0-9]*\)".*/\1/p'); prepare public2
    check "an orderly stop" stop
    SYSTEM=$SYSTEM2 FROM=public READER=public-reader check "the weekly test as well" agent public2 8117 public test
    grep "is good" /tmp/out | sed 's/^/  NOTE  /'
    cp /files$ALL $ALL
fi

# Whoever reads the folder of another database, or of one that was deleted, changes nothing in it.
folder() { (cd "/objects/$BUCKET/pg/one" && find . -printf '%p %T@ %s\n' | sort && find . -type f -print0 | sort -z | xargs -0 sha256sum) | sha256sum; }
OLD=$(folder)
echo "== a restore that is killed in the middle"
cut_off() { for _ in $(seq 3000); do pgrep -x pgbackrest > /dev/null && { pkill -KILL -x -f '/agent run'; pkill -KILL -x pgbackrest; sleep 1; ! pgrep -x postgres; return; }; sleep 0.01; done; echo "it never ran"; return 1; }
prepare cut; FROM=one agent cut 8118 right run > /tmp/cut.log 2>&1 &
check "it waits for an order" until_ok 30 is empty phase cut 8118
FROM=one agent cut 8118 right order restore "$SYSTEM" "$AT" > /dev/null
check "it is killed while it reads" cut_off
check "the old folder is as it was" is "$OLD" folder
FROM=one agent cut 8118 right run >> /tmp/cut.log 2>&1 &
check "nothing half done counts: it waits for an order again" until_ok 30 is empty phase cut 8118
FROM=one agent cut 8118 right order restore "$SYSTEM" "$AT" > /dev/null
check "the second time it restores" until_ok 120 is running phase cut 8118
check "exactly the rows of that time" is 1000 sql cut "SELECT count(*) FROM t"
check "an orderly stop" stop

echo "== a new database from the state of $AT"
prepare two; FROM=one agent two 8112 right run > /tmp/two.log 2>&1 &
check "it waits for an order" until_ok 30 is empty phase two 8112
WHY='is no moment' check "and wants a moment with its zone" refused agent two 8112 right order restore "$SYSTEM" "${AT%+00}"
check "the order" agent two 8112 right order restore "$SYSTEM" "$AT"
check "it restores" until_ok 120 is running phase two 8112
check "exactly the rows of that time" is 1000 sql two "SELECT count(*) FROM t"
check "it is no standby any more" is f sql two "SELECT pg_is_in_recovery()"
check "it has backups of its own" until_ok 180 is good word two 8112
sql two "INSERT INTO t VALUES (0)"
pkill -KILL -x -f '/agent run'; pkill -KILL -x postgres; pkill -KILL -x pgbackrest; sleep 2
agent two 8112 right run >> /tmp/two.log 2>&1 &
check "all was killed: it is back with the same rows" until_ok 60 is 1001 sql two "SELECT count(*) FROM t"
check "an orderly stop" stop

echo "== the weekly test"
prepare three; FROM=one check "a moment: every index and every row was read" agent three 8113 right test "$AT"
grep "is good" /tmp/out | sed 's/^/  NOTE  /'
prepare four; FROM=one check "the newest state" agent four 8113 right test newest
grep "is good" /tmp/out | sed 's/^/  NOTE  /'
grep "knows\|does not take" /tmp/out | sed 's/^/  NOTE  /'
note() { local n="/objects/$BUCKET/good/pg/one/$SYSTEM"; [ -s "$n" ] && cat "$n" && [ $(($(date +%s) - $(stat -c %Y "$n"))) -lt "$1" ]; }
check "every file was read, and the backup server knows it" note 60
check "after all of this the old folder is as it was: each file, its time and its content" is "$OLD" folder
# A thief hides one piece of the log. A restore of the newest state ends there without a word, and `verify` of
# pgBackRest is content too.
PIECE=$(find "/objects/$BUCKET/pg/one/$SYSTEM/archive/main" -type f -regextype egrep -regex '.*/[0-9A-F]{24}-.*' | sort | tail -3 | head -1)
[ -n "$PIECE" ] && mv "$PIECE" /objects/hidden; sleep 61
prepare four2; WHY='gap after piece' FROM=one check "a missing piece of the log is found" refused agent four2 8113 right test newest
check "and the server is told nothing" eval '! note 60'
mv /objects/hidden "$PIECE"
prepare five; FROM=one check "a moment that nobody chose" agent five 8113 right test
WHY='not empty' FROM=one check "it does not write into folders that hold something" refused agent five 8113 right test
prepare six; SYSTEM=1 WHY='no backup' FROM=one check "no backup is no good backup" refused agent six 8113 right test

echo "== the same with a database that is damaged: an index that no longer fits its table"
agent two 8112 right run >> /tmp/two.log 2>&1 &
check "the database runs" until_ok 60 is running phase two 8112
# PostgreSQL itself does not notice this, and a dump does not either.
sql two "CREATE FUNCTION f(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT \$1'; CREATE INDEX i ON t (f(n));
    CREATE OR REPLACE FUNCTION f(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT \$1 + 1'"; sleep 2
AT=$(date -u '+%Y-%m-%d %H:%M:%S+00') BEFORE=$(sql two "SELECT count(*) FROM t"); sleep 2; sql two "INSERT INTO t VALUES (2)"
SYSTEM=$(state two 8112 | sed -n 's/.*"system":"\([0-9]*\)".*/\1/p'); LAST=$(sql two "SELECT pg_walfile_name(pg_current_wal_lsn())")
check "its log goes away" sent two
check "an orderly stop" stop
prepare seven; WHY='index' FROM=two check "the test finds it" refused agent seven 8114 right test "$AT"
grep "failed" /tmp/out | cut -c1-300 | sed 's/^/  NOTE  /'

echo "== the backup server lost its disk"
agent one 8111 right run > /tmp/lost.log 2>&1 &
check "the database runs" until_ok 60 is running phase one 8111
check "its backups are good" until_ok 120 is good word one 8111
rm -rf "/objects/$BUCKET/pg/one"
# It looks every five minutes, and then makes the place anew on its second try.
check "a whole new backup by itself, in the empty place" until_ok 480 eval 'ls /objects/$BUCKET/pg/one/*/backup/main/backup.info'
check "which is good" until_ok 120 is good word one 8111
sql one "INSERT INTO t VALUES (7)"; LAST=$(sql one "SELECT pg_walfile_name(pg_current_wal_lsn())")
check "and the log goes there again" sent one
check "an orderly stop" stop
echo "== a login that no longer works"
agent two 8112 wrong run > /tmp/wrong.log 2>&1 &
check "the database runs all the same" until_ok 60 is running phase two 8112
trouble() { state two 8112 | grep -q '"trouble":'; }
check "it says that something is wrong" until_ok 90 trouble
check "and calls it neither good nor never" is "not known" word two 8112
state two 8112 | sed -n 's/.*"trouble":"\([^"]*\)".*/  NOTE  \1/p' | cut -c1-200
kept() { sql two "INSERT INTO t VALUES (-1); SELECT pg_switch_wal()" > /dev/null; ls /a/two/data/pg/pg_wal/archive_status | grep -q '\.ready'; }
check "the log is kept until it can go" until_ok 30 kept
check "an orderly stop" stop
echo "== a backup server that is full"
MARK=/objects/$BUCKET/server/status; HAD=$(cat "$MARK")
echo '{"size": 1000, "free": 500, "used": 200, "limit": 200, "closed": "it holds 200 of 200"}' > "$MARK"
agent two 8112 right run > /tmp/full.log 2>&1 &
check "the database runs all the same" until_ok 60 is running phase two 8112
check "it says what the server said" until_ok 90 eval 'state two 8112 | grep -q "takes nothing more: it holds 200 of 200"'
check "and calls it behind" is behind word two 8112
echo '{"size": 1000, "free": 500, "used": 170, "limit": 200}' > "$MARK"; check "an orderly stop" stop
agent two 8112 right run > /tmp/full.log 2>&1 &
check "it warns before the server is full" until_ok 120 eval 'state two 8112 | grep -q "85 % of what the backup server allows"'
echo "$HAD" > "$MARK"; check "an orderly stop" stop
echo "== another key for the encryption"
cp /s/cipher /s/cipher.good; as sh -c 'printf 0123456789012345678901234567890123456789 > /s/cipher'
agent two 8112 right run > /tmp/key.log 2>&1 &
check "the database runs all the same" until_ok 60 is running phase two 8112
check "it says that something is wrong" until_ok 90 trouble
check "and calls it neither good nor never" is "not known" word two 8112
check "an orderly stop" stop
cp /s/cipher.good /s/cipher
agent two 8112 right run >> /tmp/key.log 2>&1 &
check "with the right key again all is good, so nothing was written over" until_ok 180 is good word two 8112
check "an orderly stop" stop

echo "== a new folder with a new key"
head -c 48 /dev/urandom | od -An -tx1 | tr -d ' \n' > /s/cipher2; chown 999:999 /s/cipher2; chmod 600 /s/cipher2
FOLDER=two-2 CIPHER=/s/cipher2 agent two 8112 right run > /tmp/folder.log 2>&1 &
check "the database runs" until_ok 60 is running phase two 8112
SYSTEM=$(state two 8112 | sed -n 's/.*"system":"\([0-9]*\)".*/\1/p')
check "a whole backup by itself, in the new folder" until_ok 180 is good word two 8112
sql two "INSERT INTO t VALUES (77)"; sleep 2; NEW=$(date -u '+%Y-%m-%d %H:%M:%S+00'); sleep 2; sql two "INSERT INTO t VALUES (78)"
LAST=$(sql two "SELECT pg_walfile_name(pg_current_wal_lsn())") ROWS=$(($(sql two "SELECT count(*) FROM t") - 1))
check "its log goes there" sent two
check "an orderly stop" stop
# back <name> <folder> <key> <moment> <rows>
back() {
    prepare "$1"; FROM=$2 KEY=$3 agent "$1" 8115 right run > "/tmp/$1.log" 2>&1 &
    until_ok 30 is empty phase "$1" 8115 && FROM=$2 KEY=$3 agent "$1" 8115 right order restore "$SYSTEM" "$4" > /dev/null &&
        until_ok 120 is running phase "$1" 8115 && is "$5" sql "$1" "SELECT count(*) FROM t"
}
check "a moment after the change, from the new folder" back eight two-2 /s/cipher2 "$NEW" "$ROWS"; check "an orderly stop" stop
check "a moment before the change, from the old one with the old key" back nine two /s/cipher "$AT" "$BEFORE"; check "an orderly stop" stop

# A client notes for each row when it was sent and when it was confirmed. A state is right if it has each row that
# was confirmed before the moment and none that was sent after it.
echo "== ${MOMENTS:=5} moments that nobody chose"
prepare m; agent m 8131 right run > /tmp/m.log 2>&1 &
until_ok 30 is empty phase m 8131; agent m 8131 right order make > /dev/null; until_ok 60 is running phase m 8131
sql m "CREATE TABLE n (n int PRIMARY KEY)"; until_ok 180 is good word m 8131 || { failed=1; echo "  FAIL  no backup"; }
END=$((SECONDS + 100)) n=0; : > /tmp/notes; FIRST=$(($(date +%s) + 5))
while [ $SECONDS -lt $END ]; do
    n=$((n + 1)) a=$(date +%s%N); sql m "INSERT INTO n VALUES ($n)" || { failed=1; echo "  FAIL  row $n"; break; }
    echo "$n $a $(date +%s%N)" >> /tmp/notes; [ $((n % 200)) != 0 ] || sql m "SELECT pg_switch_wal()" > /dev/null
done
LATEST=$(($(date +%s) - 5)) SYSTEM=$(state m 8131 | sed -n 's/.*"system":"\([0-9]*\)".*/\1/p') LAST=$(sql m "SELECT pg_walfile_name(pg_current_wal_lsn())")
check "$n rows, and their log goes away" sent m
check "an orderly stop" stop
right=0
for i in $(seq "$MOMENTS"); do
    T=$((FIRST + (RANDOM * 32768 + RANDOM) % (LATEST - FIRST))); prepare r
    FROM=m agent r 8132 right run > /tmp/r.log 2>&1 &
    until_ok 30 is empty phase r 8132; FROM=m agent r 8132 right order restore "$SYSTEM" "$(date -u -d "@$T" '+%Y-%m-%d %H:%M:%S+00')" > /dev/null
    until_ok 120 is running phase r 8132; HAS=$(sql r "SELECT count(*) || ' ' || coalesce(max(n), 0) FROM n")
    if [ -n "$HAS" ] && awk -v t="${T}000000000" -v has="$HAS" 'BEGIN { split(has, h, " ") } $3 < t { must = $1 } $2 <= t { may = $1 }
        END { exit !(NR > 0 && h[1] == h[2] && h[1] + 0 >= must + 0 && h[1] + 0 <= may + 0) }' /tmp/notes; then right=$((right + 1)); else failed=1; echo "  FAIL  the moment $T has '$HAS'"; tail -5 /tmp/r.log; fi
    stop || echo "  FAIL  it does not stop"; rm -rf /a/r
done
check "all $MOMENTS states have exactly the rows of their moment" is "$MOMENTS" echo "$right"

if [ -f /engine ]; then
    echo "== the same through the engine: orders, and orders-again from its backup"
    install -d -o 999 -g 999 -m 700 /e /e/server; cp /s/server/* /e/server/; chown -R 999:999 /e
    # The place for backups as a user writes it. The engine makes the settings of the agent from it.
    place="{\"to\":{\"endpoint\":\"s3.test\",\"port\":$PORT,\"bucket\":\"$BUCKET\",\"folder\":\"/pg/e2e\",\"login\":\"Secret/a\",\"reader\":\"Secret/b\"}}"
    # with <file with settings> <name of the folders> <port> <words...>: the agent as the machine would start it
    with() {
        local file=$1 d=/a/$2 port=$3 vars; shift 3; mapfile -t vars < "$file"
        as env "${vars[@]}" HOME=/tmp KERMANICH_DATA="$d/data" KERMANICH_WAL="$d/wal" KERMANICH_RUN="$d/run" KERMANICH_PORT="$port" KERMANICH_SECRET="${KERMANICH_SECRET:-/s/server}" \
            KERMANICH_BACKUP_LOGIN=/s/right KERMANICH_BACKUP_CIPHER=/s/cipher KERMANICH_SOURCE_LOGIN=/s/reader KERMANICH_SOURCE_CIPHER=/s/cipher /agent "$@"
    }
    finds() { with "/e/$1.StatefulService.env" "$1" "$2" order state | grep -o '"word":"[a-z ]*"' | head -1 | grep -q '"good"'; }
    role() { psql -XAtq -v ON_ERROR_STOP=1 "$(< "/e/$1.$2")" -c "$3"; }
    prepare orders; prepare orders-again
    as env HOME=/tmp /engine /e orders "{\"class\":\"production\",\"backup\":$place,\"access\":[{\"to\":\"Postgres/orders-again\",\"role\":\"restore\"}]}" 8121 > /tmp/engine1.log 2>&1 & E=$!
    check "the engine asks for a server" until_ok 60 test -f /e/orders.StatefulService.env
    with /e/orders.StatefulService.env orders 8121 run > /tmp/orders.log 2>&1 &
    check "it makes the database and its roles" wait $E; sed 's/^/  NOTE  /' /tmp/engine1.log | tail -2
    check "the owner makes a table" role orders owner "CREATE TABLE t (n int); INSERT INTO t SELECT generate_series(1,100)"
    check "a program writes" role orders app "INSERT INTO t VALUES (101)"
    check "a backup by itself" until_ok 180 finds orders 8121
    sleep 2; AT=$(date -u +%Y-%m-%dT%H:%M:%SZ); sleep 2
    role orders app "DELETE FROM t"; LAST=$(sql orders "SELECT pg_walfile_name(pg_current_wal_lsn())")
    check "after the moment $AT all rows are deleted, and that goes away too" sent orders
    check "an orderly stop" stop
    prepare weekly; check "the weekly test with the settings of the engine" with /e/orders.Job.env weekly 8123 test newest
    as env HOME=/tmp /engine /e orders-again "{\"class\":\"production\",\"from\":\"Postgres/orders@$AT\",\"backup\":$place}" 8122 /e/orders.json > /tmp/engine2.log 2>&1 & E=$!
    check "the engine asks for a server" until_ok 60 test -f /e/orders-again.StatefulService.env
    with /e/orders-again.StatefulService.env orders-again 8122 run > /tmp/again.log 2>&1 &
    check "it restores and takes the database over" wait $E; sed 's/^/  NOTE  /' /tmp/engine2.log | tail -2
    check "the rows of that moment, for a program with a new login" is 101 role orders-again app "SELECT count(*) FROM t"
    check "the owner may still change the old table" role orders-again owner "ALTER TABLE t ADD x int"
    check "a program still may not" refused_by_right orders-again
    check "no name of the old one is left" is 0 sql orders-again "SELECT (SELECT count(*) FROM pg_database WHERE datname = 'orders') + (SELECT count(*) FROM pg_roles WHERE rolname LIKE 'orders\\_%')"
    old() { sed 's/dbname=orders /dbname=orders-again /' "/e/orders.app" > /e/old; ! psql -XAtq "$(< /e/old)" -c "SELECT 1"; }
    check "the login of the old one is worth nothing here" old
    check "it has backups in a folder of its own" until_ok 180 finds orders-again 8122
    check "an orderly stop" stop

    echo "== from dev to production, with both at once"
    install -d -o 999 -g 999 -m 700 /e/m /e/m/server; cp /s/server/agent /e/m/server/; cp /login/dev /e/m/server/password; chown -R 999:999 /e/m; prepare moved
    as env HOME=/tmp /engine move /e/m "$DEV" 8141 > /tmp/move.log 2>&1 & E=$!
    check "the engine asks for a server" until_ok 90 test -f /e/m/moved.StatefulService.env
    # Two servers have the same secret here, so both get the password of the first one.
    KERMANICH_SECRET=/e/m/server KERMANICH_LIVING_PORT=${DEV#*:} KERMANICH_LIVING_PASSWORD_FILE=/e/m/living.password with /e/m/moved.StatefulService.env moved 8141 run > /tmp/moved.log 2>&1 &
    check "the whole way, with a failure in the middle" wait $E; grep "^good\|^BAD\|settle" /tmp/move.log | sed 's/^/  NOTE  /'
    check "an orderly stop" stop
fi
if [ -f /engine ] && [ -f /engine-older ]; then
    echo "== an engine of an earlier release takes a half copy for its own database"
    install -d -o 999 -g 999 -m 700 /e/o /e/o/server; cp /s/server/agent /e/o/server/; cp /login/dev /e/o/server/password; chown -R 999:999 /e/o; prepare half
    as env HOME=/tmp /engine older /e/o "$DEV" 8099 /engine-older > /tmp/older.log 2>&1 & E=$!
    check "the engine asks for a server" until_ok 90 test -f /e/o/half.StatefulService.env
    KERMANICH_SECRET=/e/o/server KERMANICH_LIVING_PORT=${DEV#*:} KERMANICH_LIVING_PASSWORD_FILE=/e/o/living.password with /e/o/half.StatefulService.env half 8099 run > /tmp/half.log 2>&1 &
    check "what programs have written is still there, and a person was asked" wait $E; grep "^good\|^BAD\|settle\|it did" /tmp/older.log | sed 's/^/  NOTE  /'
    check "an orderly stop" stop
fi
[ $failed = 0 ] || for f in one two wrong key m engine1 orders engine2 again move moved older half; do [ -f /tmp/$f.log ] || continue; echo "-- $f"; tail -12 /tmp/$f.log; done
exit $failed
