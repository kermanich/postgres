#!/bin/bash
# One copy of the class `production`: the power of its machine is cut at random moments while clients write.
# Usage: run.sh <folder with kermanich-postgres-agent and ledger for Linux>
#   ROUNDS=200    power cuts with all protections on. No confirmed row may be missing.
#   CONTROL=8     the same with fsync off. The checker must find a loss, or the whole test counts as failed.
#   SEED=1 repeats the same moments. KEEP=1 leaves the VMs. After a loss it stops at once and leaves them too.
#   PODMAN="sudo podman" if the image is there.
#
# Two VMs are cloned from the stopped `kerm-base` (Debian 13): one with PostgreSQL, one with the checker. The
# published image must be on this host already; nothing is downloaded. Only VMs named kerm-pgcut-* are touched.
#
# What it does not show: killing a VM drops what the guest had not yet handed to its disk. What the host has
# in its own memory survives. So a disk that lies about flushing is not in this test.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd) OUT=${1:?the folder with the programs}
ROUNDS=${ROUNDS:-200} CONTROL=${CONTROL:-8} PODMAN=${PODMAN:-podman}
IMAGE=docker.io/library/postgres@sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579
DB=kerm-pgcut-db CLIENT=kerm-pgcut-client
RANDOM=${SEED:-1}
passed=0 failed=0 IP=
say() { echo "$(date +%T) $*"; }
check() { local what=$1; shift; if "$@"; then passed=$((passed + 1)); echo "  PASS  $what"; else failed=$((failed + 1)); echo "  FAIL  $what"; fi; }
on() { local vm=$1; shift; timeout 120 limactl shell --workdir / "$vm" -- sudo bash -c "$*" < /dev/null 2>/dev/null; }
db() { on $DB "$@"; }
client() { on $CLIENT "$@"; }
start() { timeout 300 ${KERM_VM_START:-limactl --tty=false start} "$1" > /dev/null 2>&1; }
until_ok() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 1; done; }
is() { [ "$1" = "$("${@:2}")" ]; }
phase() { db 'pg-agent order state' | sed -n 's/.*"phase":"\([a-z]*\)".*/\1/p'; }
# A machine that does not answer says neither yes nor no, so both answers are words.
no_server() { is none db 'pgrep -x postgres > /dev/null && echo some || echo none'; }
sound() { is "running 0" db 's=$(pg-agent order state) && echo "$(sed -n "s/.*\"phase\":\"\([a-z]*\)\".*/\1/p" <<< "$s") $(grep -c brokenSettings <<< "$s")"'; }
cleanup() { [ -n "${KEEP:-}" ] || for v in $DB $CLIENT; do limactl delete -f $v > /dev/null 2>&1; done; }
trap cleanup EXIT

for p in kermanich-postgres-agent ledger; do [ -x "$OUT/$p" ] || { echo "$OUT/$p is missing"; exit 2; }; done
$PODMAN image inspect $IMAGE > /dev/null 2>&1 || { echo "the image is not on this host: $IMAGE"; exit 2; }
for v in $DB $CLIENT; do
    limactl delete -f $v > /dev/null 2>&1
    limactl --tty=false clone kerm-base $v --memory 2 --cpus 2 --network lima:user-v2 > /dev/null || exit 2
    start $v || { echo "$v does not start"; exit 2; }
done
say "the content of the image goes to the VM"
c=$($PODMAN create $IMAGE) || exit 2
$PODMAN export "$c" | limactl shell --workdir / $DB -- sudo bash -c 'mkdir -p /pgroot && tar -x -C /pgroot' || exit 2
$PODMAN rm "$c" > /dev/null
put() { limactl shell --workdir / "$1" -- sudo bash -c "cat > $3 && chmod 755 $3" < "$2"; }
put $DB "$OUT/kermanich-postgres-agent" /pgroot/usr/local/bin/kermanich-postgres-agent || exit 2
put $DB "$HERE/inside.sh" /root/inside.sh || exit 2
put $CLIENT "$OUT/ledger" /usr/local/bin/ledger || exit 2
db 'bash /root/inside.sh' || { echo "the VM could not be prepared"; exit 2; }
IP=$(db "ip -4 -o addr show | awk '{print \$4}' | cut -d/ -f1 | grep -v '^127\|^192.168.5\.' | head -1")
[ -n "$IP" ] || { echo "no address between the VMs"; exit 2; }
PASSWORD=$(db 'cat /srv/pg/secret/password')
TO="host=$IP port=5432 user=postgres password=$PASSWORD dbname=postgres sslmode=require"

echo "== start and stop"
check "both disks are empty: it waits for an order" until_ok 60 is empty phase
[ $failed = 0 ] || { echo "the agent does not run, so nothing else is tried:"; db 'systemctl status pg --no-pager | tail -5; journalctl -u pg --no-pager | tail -15'; exit 1; }
sleep 5; check "and starts no server by itself" no_server
db 'pg-agent order make' > /dev/null
check "after the order there is a database" until_ok 120 is running phase
check "the promise is read back from the server" sound
check "clients get in over TLS" client "ledger prepare '$TO'"
check "and not without" is refused client "ledger prepare '${TO/sslmode=require/sslmode=disable}' > /dev/null 2>&1 && echo in || echo refused"
db 'systemctl stop pg'; check "an orderly stop ends the server" no_server
check "with a checkpoint" db "journalctl -u pg --no-pager | grep -q 'database system is shut down'"
db 'systemctl start pg'; check "it is back" until_ok 60 is running phase
db 'pkill -KILL -o -x postgres'; sleep 3
check "the server was killed: the agent ends too and starts a clean one" until_ok 90 is running phase
echo "== lost disks"
for lost in data wal; do
    db "systemctl stop pg; mv /srv/pg/$lost /srv/pg/$lost.away; install -d -o 999 -g 999 -m 700 /srv/pg/$lost; systemctl start pg"
    check "$lost is lost: it says so" until_ok 60 is unclear phase
    db 'pg-agent order make' > /dev/null
    sleep 3; check "and makes nothing new, not even when ordered" no_server
    db "systemctl stop pg; rmdir /srv/pg/$lost && mv /srv/pg/$lost.away /srv/pg/$lost; systemctl start pg"
    check "with the disk it is back" until_ok 60 is running phase
done
echo "== a second agent on the same disks"
db 'systemctl start pg-second'; sleep 5
check "stays away" db "journalctl -u pg-second --no-pager | grep -q 'another agent uses'"
db 'systemctl stop pg-second'; check "the first one goes on" is running phase

# cuts <rounds> <file>: prints a line for each round in which something was lost.
cuts() {
    local n moment early out
    for n in $(seq 1 "$1"); do
        # Each fifth cut comes early, while the server may still read its log.
        moment=$((RANDOM % 9 + 1)).$((RANDOM % 10)) early=$((n % 5 == 0))
        client "systemctl reset-failed writer 2>/dev/null; systemd-run -q --unit=writer --collect ledger write '$TO' $2 6 60"
        sleep "$moment"
        limactl stop -f $DB > /dev/null 2>&1
        start $DB || { echo "LOST round $n: the machine does not start"; return; }
        if [ $early = 1 ]; then sleep "0.$((RANDOM % 10))"; limactl stop -f $DB > /dev/null 2>&1; start $DB; fi
        client 'systemctl stop writer'
        until_ok 180 is running phase || { echo "LOST round $n: the server does not come back: $(db 'pg-agent order state')"; return; }
        # The word at the end shows that the checker really ran.
        out=$(client "ledger verify '$TO' $2 && echo whole"); [ "$(tail -1 <<< "$out")" = whole ] || { echo "LOST round $n after $moment s: $(grep BAD <<< "$out" | head -3 | tr '\n' ';')${out:-the checker did not answer}"; [ -n "${ONCE:-}" ] && return; }
        [ $((n % 10)) = 0 ] && echo "  round $n: $(tail -2 <<< "$out" | head -1)" >&2
    done
}
echo "== $ROUNDS power cuts, SEED=${SEED:-1}"
lost=$(ONCE=1 cuts "$ROUNDS" /root/notes); echo "$lost"
check "no confirmed row was lost" [ -z "$lost" ]
if [ -n "$lost" ]; then
    # This one case is worth more than all others: both machines stay as they are, switched off.
    KEEP=1; W=$(mktemp -d "${WORK:-/var/tmp}/kerm-pgcut-lost.XXXXXX")
    client 'cat /root/notes' > "$W/notes"; db 'journalctl --no-pager -o short-precise -u pg' > "$W/journal"
    db 'pg-agent order state' > "$W/state"; for v in $DB $CLIENT; do limactl stop -f $v > /dev/null 2>&1; done
    say "kept: the VMs $DB and $CLIENT, and $W"; exit 1
fi
check "rows were confirmed at all" client "[ \$(grep -c ^confirmed /root/notes) -gt $((ROUNDS * 10)) ]"

echo "== the checker is tested: $CONTROL power cuts with fsync off"
db "systemctl stop pg; echo KERMANICH_BIN=/careless >> /srv/pg/env; systemctl start pg"
check "it starts" until_ok 60 is running phase
check "the agent says that a protection is off" until_ok 90 db "pg-agent order state | grep -q 'fsync is off'"
lost=$(ONCE=1 cuts "$CONTROL" /root/notes); echo "$lost"
check "the checker finds the loss" grep -q 'BAD\|does not come back' <<< "$lost"
say "passed: $passed, failed: $failed"
[ $failed = 0 ]
