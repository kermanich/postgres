#!/bin/bash
# The core leads on one machine and a database runs on another. Does the engine still reach it, also when it is deleted?
# Usage: run.sh <folder with the Linux programs, and dist/> <folder with the images: layers, blobs, images.tar, image>
#   CLASS=dev|production   the class of the database. A production one needs `image` in the second folder.
#   OLD=1                  for the versions up to 2026-12-23: there the deletion hangs, and this shows what a person sees
#                          and tries two ways out: another machine leads, and another database in the namespace.
#   SECOND=1               the second part instead of the first: one database, on another machine, and for `dev` also new
#                          passwords twice within an hour, and an extension while nobody signs. It needs machines of its
#                          own, because the old disk is kept for 7 days and the next server would go to it.
#   KEEP=1                 leaves the VMs. Only kerm-pgcut-* are touched, and nothing comes from a registry of images.
set -uo pipefail
OUT=$(cd "${1:?folder with the programs}" && pwd) IMG=$(cd "${2:?folder with the images}" && pwd) CLASS=${CLASS:-dev} passed=0 failed=0
MORE= VMS="kerm-pgcut-m1 kerm-pgcut-m2 kerm-pgcut-m3" T=$(mktemp -d)
say() { echo "$(date +%T) $*"; }
on() { local m=$1; shift; limactl shell --workdir / "kerm-pgcut-$m" -- sudo bash -c "$*" < /dev/null; }
into() { limactl shell --workdir / "kerm-pgcut-$1" -- sudo bash -c "$2"; }
check() { local what=$1; shift; if "$@" > "$T/said" 2>&1; then passed=$((passed + 1)); echo "  PASS  $what"; else failed=$((failed + 1)); echo "  FAIL  $what"; tail -15 "$T/said" | cut -c1-300 | sed 's/^/        /'; return 1; fi; }
until_ok() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 3; done; }
has() { local w=$1 o; shift; o=$("$@" 2>&1); echo "$o"; grep -qE -- "$w" <<< "$o"; }
die() { say "STOPPED: $*"; exit 2; }
cleanup() { rm -rf "$T"; [ -n "${KEEP:-}" ] || for v in $VMS; do limactl delete -f $v > /dev/null 2>&1; done; }
trap cleanup EXIT
json() { python3 -Ic "import json,sys; d=json.load(sys.stdin); print($1)"; }
see() { echo "   > $*"; on m1 "$* 2>&1" | cut -c1-400 | sed 's/^/     /'; }

for i in 1 2 3; do
    limactl delete -f kerm-pgcut-m$i > /dev/null 2>&1
    limactl --tty=false clone kerm-base kerm-pgcut-m$i --memory 2 --cpus 2 --network lima:user-v2 > /dev/null && limactl --tty=false start kerm-pgcut-m$i > /dev/null || die "m$i does not start"
    # No registry of images can be reached by its name, so nothing can be fetched by mistake.
    on m$i "set -e; hostnamectl set-hostname m$i; echo '127.0.1.1 m$i' >> /etc/hosts; echo '127.0.0.1 registry-1.docker.io auth.docker.io docker.io' >> /etc/hosts
d=/etc/systemd/network/10-netplan-eth0.network.d; mkdir -p \$d; printf '[Network]\nAddress=10.77.0.$i/24\n' > \$d/address.conf
networkctl reload; networkctl reconfigure eth0; mkdir -p /root/kermanich/units" || die "m$i"
    tar -C "$OUT" -c $(cd "$OUT" && ls -d kermanich*) | into m$i 'tar -x --no-same-owner -C /root/kermanich' || die "programs on m$i"
    tar -C "$OUT/dist" -c . | into m$i 'tar -x --no-same-owner -C /root/kermanich/units'
    into m$i 'cat > /root/kermanich/images.tar' < "$IMG/images.tar"
done
SETUP='/root/kermanich/kermanich setup --from /root/kermanich'
on m1 "$SETUP --installation home --address 10.77.0.1" > "$T/m1" 2>&1 || { tail -20 "$T/m1"; die "no installation"; }
for m in m2 m3; do
    token=$(on m1 "kermanich member add $m --json" | json 'd["token"]') || die "no token"
    on $m "$SETUP --join $token" > "$T/$m" 2>&1 & joins=$!
    for _ in $(seq 200); do
        code=$(sed -n 's/.*The code of this machine: \([0-9A-Z-]*\).*/\1/p' "$T/$m" | tail -1)
        [ -z "$code" ] && kill -0 $joins 2> /dev/null || break; sleep 3
    done
    [ -n "$code" ] && on m1 "kermanich member accept $m $code" > /dev/null; wait $joins || { tail -20 "$T/$m"; die "$m does not join"; }
done
for i in 1 2 3; do
    to=$(on m$i 'find /var/lib -type d -name layers -path "*kermanich*" | head -1'); [ -n "$to" ] || die "no folder for layers on m$i"
    while read -r blob plain; do
        into m$i "[ -d $to/$plain ] && exit; mkdir -p $to/../seed && /root/kermanich/kermanich-node unpack $to/../seed $plain && mv $to/../seed $to/$plain" < "$IMG/blobs/$blob" || die "layer $blob"
    done < "$IMG/layers"
    [ "$CLASS" = dev ] || on m$i "d=/etc/systemd/system/kermanich-engine-postgres.service.d; mkdir -p \$d; printf '[Service]\nEnvironment=KERMANICH_POSTGRES_TEST_IMAGE=$(cat "$IMG/image")\n' > \$d/test.conf; systemctl daemon-reload; systemctl restart kermanich-engine-postgres"
done
leads() { on m1 'kermanich member list --json' | json 'next((m["name"] for m in d if m["leads"]), "")'; }
where() { local i; for i in 1 2 3; do on m$i 'pgrep -x postgres > /dev/null' && echo m$i; done; }
is() { local want=$1 o; shift; o=$("$@"); echo "$o"; [ "$o" = "$want" ]; }
votes() { on m1 'kermanich member list --json' | json 'sum(m["votes"] for m in d)'; }
check "three members that vote" until_ok 240 is 3 votes || exit 1
on m1 "ssh-keygen -q -t ed25519 -N '' -f /root/approver; kermanich approver add root /root/approver.pub --software" > /dev/null
on m1 "mkdir -p /root/shop/targets/home; printf 'target: %s\ninstallation: home\nnamespace: /shop\n' \$(kermanich id) > /root/shop/targets/home/target.yaml"
# files <name of a database>...: these are in the files now, and nothing else.
files() {
    # MORE: more fields for each of them.
    { echo '{kind: Config, name: stays, spec: {values: {A: b}}}'; for n in "$@"; do printf -- '---\n{kind: Postgres, name: %s, spec: {class: %s%s}}\n' $n "$CLASS" "${MORE:-}"; done; } |
        into m1 "cat > /root/shop/targets/home/all.yaml; cd /root/shop && kermanich apply targets/home" 2>&1 | tail -6
}
ready() { has "$1 in /shop: ready" on m1 "kermanich get Postgres/$1"; }
# made <machine> <name>...: databases on this machine and no other
made() {
    local at=$1 m n; shift
    for m in m1 m2 m3; do [ $m = "$at" ] && on m1 "kermanich node open $m" > /dev/null 2>&1; [ $m = "$at" ] || on m1 "kermanich node close $m --why 'the database goes to $at'" > /dev/null 2>&1; done
    files "$@"; for n in "$@"; do check "$n is ready" until_ok 420 ready $n || { see kermanich why Postgres/$n; exit 1; }; done
    check "it runs on $at" is "$at" where || exit 1
}
# led_by <machine>. Older versions have no --to, so it asks until the right one leads.
led_by() { until_ok 150 eval "[ \"\$(leads)\" = $1 ] || { on m1 'kermanich member hand-over' > /dev/null 2>&1; sleep 8; false; }"; }
# More than a fifth of so few objects goes at once, so the core may ask for each part too. A person signs all of it here.
ops() { on m1 'kermanich status' | grep -oE 'kermanich approve op-[a-z0-9]+' | awk '{print $3}' | sort -u; }
sign() { local o; for o in $(ops); do on m1 "kermanich approve $o --yes --key /root/approver" > "$T/signed" 2>&1 && echo "   signed: $o"; done; }
gone() { sign; ! on m1 "kermanich get" | grep -qE "Postgres/$1 "; }
# goes <name> <seconds>: it is gone within this time. The first answer has to come first, so an error is not taken for "gone".
goes() { local t=$SECONDS; on m1 "kermanich get" | grep -q Config/stays || return 1; until_ok $2 gone $1 && echo "   $1 gone after $((SECONDS - t)) s" >&3; }
exec 3>&1

check "m1 leads" led_by m1 || exit 1
if [ -z "${SECOND:-}" ]; then
made m2 notes more
say "== one of two databases leaves the files, the other one stays"
files notes; check "it goes by itself" goes more 180
check "the other one is as before" ready notes
say "== the last one leaves"
files; sleep 5
if [ -z "${OLD:-}" ]; then
    check "it goes by itself" goes notes 180 || { see kermanich status; see kermanich why Postgres/notes; }
else
    check "it does not go within three minutes" eval '! goes notes 180'; see kermanich get; see kermanich why Postgres/notes
    check "the way out: m2, where it runs, leads" led_by m2; check "then it goes" goes notes 420
fi
no_server() { sign; ! on m1 "kermanich get" | grep -q Service/pg18; }
[ "$CLASS" != dev ] || check "the server goes too" until_ok 300 no_server || see kermanich get
else
say "== one database on m3, with $(leads) as the leader"
[ "$(leads)" != m3 ] || led_by m1; L=$(leads)
made m3 notes; check "$L leads and not m3" is "$L" leads
if [ -z "${OLD:-}" ] && [ "$CLASS" = dev ]; then
    say "== new passwords twice within the hour, and then an extension, while nobody signs"
    # rotated <generation>
    rotated() { on m1 "kermanich operate Postgres/notes rotate" && until_ok 200 eval "on m1 'kermanich get Postgres/notes' > $T/now; grep -q 'passwords: $1' $T/now && grep -q 'rotating: false' $T/now"; }
    waiting() { local n; n=$(ops | wc -l); echo "$n wait"; [ "$n" -ge "$1" ]; }
    extended() { [ "$(on m1 "kermanich exec Service/pg18 -- psql -U postgres -XAtq -d notes -c \"SELECT extname FROM pg_extension WHERE extname = 'pg_trgm'\"")" = pg_trgm ]; }
    check "new passwords" rotated 2; check "and once more" rotated 3 || see kermanich why Postgres/notes
    check "old passwords wait for a signature" until_ok 60 waiting 3
    check "the database is ready all the same" ready notes
    check "and says what waits" has "kermanich approve op-" on m1 "kermanich why Postgres/notes"
    check "it has no extension yet" eval '! extended'
    MORE=', extensions: [pg_trgm]'; files notes
    check "the extension comes" until_ok 120 extended || see kermanich why Postgres/notes
    check "nobody has signed until now" waiting 3
    check "no plan is called wrong" eval '! on m1 "kermanich status; kermanich get Postgres/notes" | grep "the plan promised"'
    settled() { sign; ! waiting 1; }
    check "with the signatures the old ones go" until_ok 200 settled
fi
files; sleep 5
if [ -z "${OLD:-}" ]; then check "it goes by itself" goes notes 180 || see kermanich status
else
    check "it does not go within a minute" eval '! goes notes 60'
    # Both use one server, and its port is open to the machines as long as one of its databases is wanted.
    files other
    check "the other way out: another small database in the same namespace" goes notes 420 || { see kermanich status; see kermanich why Postgres/notes; see kermanich why Postgres/other; }
    check "that one is ready" until_ok 200 ready other
fi
fi
echo "$passed passed, $failed failed"; [ $failed = 0 ]
