#!/bin/bash
# The guide `operate/backup-server.md`, carried out as a person would: the backup server on a machine of its own, the
# installation on others, and the person at one more. The database lives on m1, and another member leads all the time:
# m2, for a while m3 and m4. m4 becomes a member and m3 leaves while the database runs. With a real name, certificate, SSH and `kermanich`.
# Then: does the database really have a backup there, is the weekly test good, and can it be restored?
# Usage: run.sh <folder> with
#   out/        all programs for Linux, and `docs`, the example of kermanich-docs that carries guides out
#   units/      node/dist
#   base/       the image of PostgreSQL that is on this host: podman save --format oci-dir
#   approved/   the packages of pgBackRest and the archive of the S3 program
# HUB=1, only this, and with m1 as the only member: the machine fetches the layers of the base from Docker Hub by itself (175 MB), as a user's would.
# KEEP=1 leaves the VMs. Without HUB nothing is downloaded but Debian packages by `kermanich setup`. Only kerm-pgcut-* are touched.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd) W=$(cd "${1:?folder}" && pwd) passed=0 failed=0
A=(limactl shell --workdir /) MORE="m2 m3 m4"; [ -z "${HUB:-}" ] || MORE=
VMS="kerm-pgcut-m1 kerm-pgcut-backup kerm-pgcut-you"; for m in $MORE; do VMS="$VMS kerm-pgcut-$m"; done
say() { echo "$(date +%T) $*"; }
check() { local what=$1; shift; if "$@" > /tmp/two.out 2>&1; then passed=$((passed + 1)); echo "  PASS  $what"; else failed=$((failed + 1)); echo "  FAIL  $what"; tail -25 /tmp/two.out | cut -c1-400 | sed 's/^/        /'; fi; }
on() { local m=$1; shift; "${A[@]}" "kerm-pgcut-$m" -- sudo bash -c "$*" < /dev/null; }
into() { "${A[@]}" "kerm-pgcut-$1" -- sudo bash -c "$2"; }
until_ok() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 5; done; }
has() { local w=$1 o; shift; o=$("$@" 2>&1); echo "$o"; grep -qE -- "$w" <<< "$o"; }
cleanup() { [ -n "${KEEP:-}" ] || for v in $VMS; do limactl delete -f $v > /dev/null 2>&1; done; }
trap cleanup EXIT
die() { echo "$*"; exit 2; }

say "the machines: $VMS"
limactl disk delete kerm-pgcut-backups > /dev/null 2>&1
for v in $VMS; do
    limactl delete -f $v > /dev/null 2>&1
    limactl --tty=false clone kerm-base $v --memory $(case $v in (*-m1) echo 4 ;; (*-m?) echo 2 ;; (*) echo 1 ;; esac) --cpus 2 > /dev/null && limactl --tty=false start $v > /dev/null || die "$v does not start"
done
ip() { on "$1" "ip -4 -o route get 1.1.1.1" | sed -n 's/.* src \([0-9.]*\).*/\1/p'; }
M1=$(ip m1) BACKUP=$(ip backup)
[ -n "$M1" ] && [ -n "$BACKUP" ] || die "no addresses"
for m in m1 backup you $MORE; do on $m "hostnamectl set-hostname $m; grep -q ' $m\$' /etc/hosts || echo '127.0.1.1 $m' >> /etc/hosts"; done

say "a name for the backup server, as the DNS of a company would have it"
UP=$(on backup "resolvectl dns 2>/dev/null | grep -oE '[0-9]+(\.[0-9]+){3}' | head -1; grep -oE '^nameserver [0-9.]+' /etc/resolv.conf | cut -d' ' -f2 | grep -v ^127" | head -1)
into backup 'cat > /root/names.py' < "$HERE/names.py"
on backup "systemd-run --quiet --unit=names --property=Restart=always python3 -I /root/names.py $BACKUP $UP backup.example.com=$BACKUP" || die "no name server"
for m in m1 you $MORE; do on $m "rm -f /etc/resolv.conf; echo 'nameserver $BACKUP' > /etc/resolv.conf"; done
check "the name is known on the machine of the installation" has "$BACKUP" on m1 "getent hosts backup.example.com"

say "the image of a copy, and the installation"
rm -rf "$W/image" "$W/licences"; mkdir "$W/licences"; echo test > "$W/licences/LICENSE"
blob() { python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))'"$2"'.split(":")[1])' "$1"; }
MANIFEST=$W/base/blobs/sha256/$(blob "$W/base/index.json" '["manifests"][0]["digest"]') || die "no base"
CONFIG=$W/base/blobs/sha256/$(blob "$MANIFEST" '["config"]["digest"]')
"$W/out/kermanich-postgres-image" 0.0.1 docker.io/library/postgres "$W/licences" "$W/image" amd64 "$MANIFEST" "$CONFIG" "$W/out/kermanich-postgres-agent" "$W/approved/debs" > "$W/digest" || die "no image"
IMAGE=docker.io/library/postgres@$(tail -1 "$W/digest")
tar -C "$W/image" -cf "$W/images.tar" $(ls "$W/image")   # without ./ before the names
P=/root/kermanich
on backup "mkdir -p $P"
for m in m1 $MORE; do
    on $m "mkdir -p $P/units"
    tar -C "$W/out" -c $(cd "$W/out" && ls -d kermanich*) | into $m "tar -x -C $P"; tar -C "$W/units" -c . | into $m "tar -x -C $P/units"
    into $m "cat > $P/images.tar" < "$W/images.tar"
done
tar -C "$W/out" -c kermanich | into backup "tar -x -C $P"
tar -C "$W/approved/versitygw" -c versitygw_v1.12.0_Linux_x86_64.tar.gz | into backup "tar -x -C $P"
into you "cat > /usr/local/bin/kermanich && chmod 755 /usr/local/bin/kermanich" < "$W/out/kermanich"
# A second disk for volumes, as the guide for production asks for: a restore needs room beside the old database.
on m1 "{ apt-get -qq update && DEBIAN_FRONTEND=noninteractive apt-get -qq install -y lvm2; } > /dev/null 2>&1; truncate -s 100G /var/volumes; vgcreate -q data \$(losetup --find --show /var/volumes) && mkdir -p /etc/kermanich && echo 'volumeGroup: data' >> /etc/kermanich/node.yaml" || die "no disk for volumes"
on m1 "$P/kermanich setup --from $P --installation home --address $M1" > "$W/setup.log" 2>&1 || { tail -30 "$W/setup.log"; die "no installation"; }
# The class is not open yet. The layers of the base come from this host and not from a registry.
engine() { on $1 "mkdir -p /etc/systemd/system/kermanich-engine-postgres.service.d; printf '[Service]\nEnvironment=KERMANICH_POSTGRES_TEST_IMAGE=$IMAGE\n' > /etc/systemd/system/kermanich-engine-postgres.service.d/test.conf; systemctl daemon-reload; systemctl restart kermanich-engine-postgres" || die "no engine on $1"; }
engine m1
json() { python3 -Ic "import json,sys; d=json.load(sys.stdin); print($1)"; }
leads() { on m1 'kermanich member list --json' | json 'next((m["name"] for m in d if m["leads"]), "")'; }
votes() { [ "$(on m1 'kermanich member list --json' | json 'sum(m["votes"] for m in d)')" = "$1" ]; }
# joins <machine>: one more member. It gets no copies, because the disks for volumes are on m1.
joins() {
    local token code
    token=$(on m1 "kermanich member add $1 --json" | json 'd["token"]') || return 1
    on $1 "$P/kermanich setup --from $P --join $token" > "$W/setup-$1.log" 2>&1 & local pid=$!
    for _ in $(seq 200); do
        code=$(sed -n 's/.*The code of this machine: \([0-9A-Z-]*\).*/\1/p' "$W/setup-$1.log" | tail -1)
        [ -z "$code" ] && kill -0 $pid 2> /dev/null || break; sleep 3
    done
    [ -n "$code" ] && on m1 "kermanich member accept $1 $code" > /dev/null; wait $pid || { tail -20 "$W/setup-$1.log"; return 1; }
    until_ok 60 on m1 "kermanich node close $1 --why 'the disks are on m1'" && engine $1
}
# led_by <machine>: this one leads, and not only for the moment.
led_by() {
    [ "$(leads)" = "$1" ] || until_ok 120 on m1 "kermanich member hand-over --to $1" || return 1
    until_ok 60 eval "[ \"\$(leads)\" = $1 ]" && sleep 10 && [ "$(leads)" = "$1" ]
}
if [ -n "$MORE" ]; then
    for m in m2 m3; do joins $m || die "$m does not join"; done
    check "three members that vote" until_ok 240 votes 3
    check "another machine leads than the one of the database" led_by m2
fi
python3 -I - "$MANIFEST" "$CONFIG" <<'Y' > "$W/layers"
import json, sys
m, c = (json.load(open(p)) for p in sys.argv[1:])
for l, d in zip(m["layers"], c["rootfs"]["diff_ids"]):
    print(l["digest"].split(":")[1], d.split(":")[1])
Y
LAYERS=$(on m1 'find /var/lib -type d -name layers -path "*kermanich*" | head -1')
[ -n "$LAYERS" ] || die "the node has no folder for layers"
[ -n "${HUB:-}" ] || while read -r blob plain; do
    into m1 "[ -d $LAYERS/$plain ] && exit; mkdir -p $LAYERS/../seed && $P/kermanich-node unpack $LAYERS/../seed $plain && mv $LAYERS/../seed $LAYERS/$plain" < "$W/base/blobs/sha256/$blob" || die "layer $blob"
done < "$W/layers"
base() { on m1 "n=0; for l in $(cut -d' ' -f2 "$W/layers" | tr '\n' ' '); do [ ! -d $LAYERS/\$l ] || n=\$((n + 1)); done; echo \$n"; }
# With HUB it would prove nothing if they were there already. So this looks before anything is fetched.
WANT=$(grep -c . "$W/layers"); [ -z "${HUB:-}" ] || WANT=0
[ "$(base)" = "$WANT" ] || die "$(base) layers of the base are there, not $WANT"

say "the person: a key for the installation, and one for the backup server"
KEY=$(on you "kermanich key new" 2>&1 | grep -oE '[0-9a-f]{64}' | head -1); [ -n "$KEY" ] || die "no key"
TOKEN=$(on m1 "kermanich key add ann $KEY && kermanich role grant ann owner" 2>&1 | grep -oE 'kermanich key use [^ ]+' | awk '{print $4}'); [ -n "$TOKEN" ] || die "no token"
on you "kermanich key use $TOKEN" || die "not signed in"
check "the person sees the installation from their own computer" has home on you "kermanich status"
on you "ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519"
PUB=$(on you "cat /root/.ssh/id_ed25519.pub"); on backup "mkdir -p /root/.ssh; echo '$PUB' >> /root/.ssh/authorized_keys"
on you "ssh -o StrictHostKeyChecking=accept-new root@backup.example.com true" || die "no SSH to the backup server"
DISK=$(on backup "truncate -s 150G /var/second-disk; losetup --find --show /var/second-disk")
[ -n "$DISK" ] || die "no second disk"
on backup "ln -s $DISK /dev/sdb"
on you "mkdir -p /root/shop/targets/home; ID=\$(kermanich id); printf 'target: %s\ninstallation: home\nnamespace: /shop\n' \$ID > /root/shop/targets/home/target.yaml"

say "the guide"
"$W/out/docs" run operate/backup-server.md --via 'limactl shell --workdir / {} -- sudo bash -s' \
    m1=kerm-pgcut-m1 backup=kerm-pgcut-backup you=kerm-pgcut-you
check "the guide was carried out" [ $? = 0 ]
[ $failed = 0 ] || { on m1 "kermanich get; kermanich get Postgres/orders; kermanich logs StatefulService/orders-pg | tail -30; journalctl -u kermanich-engine-postgres -n 20 --no-pager" 2>&1 | cut -c1-300; exit 1; }

if [ -n "${HUB:-}" ]; then
    check "all layers of the base are there now" [ "$(base)" = "$(grep -c . "$W/layers")" ]
    on m1 "journalctl -u kermanich-node -o short-iso --no-pager | grep 'library/postgres'" | cut -c1-300
    check "the image is ready" has "image .* is ready" on m1 "journalctl -u kermanich-node --no-pager | grep 'library/postgres'"
    check "and a database runs with it" has "orders in /shop: ready" on you "kermanich get Postgres/orders"
    echo "$passed passed, $failed failed"; exit $((failed > 0))
fi
echo "== afterwards"
sql() { on you "kermanich exec StatefulService/$1-pg -- psql -h /run/kermanich-postgres/socket -U postgres -XAtq -d $1 -c \"$2\""; }
get() { on you "kermanich get Postgres/$*"; }
# The word on the backup itself. The weekly test has a line "word: good" too, and it stays good while the server restarts.
backed_up() { get orders | awk '/^  [a-zA-Z]/ { its = ($1 == "backup:") } its && $1 == "word:" { print $2 }' | grep -qx good; }
F=/root/shop/targets/home
# The engine works beside the core that leads. It has to reach the database on m1 all the same.
engine_says() { on "$1" "journalctl -u kermanich-engine-postgres --since -$2 --no-pager -o cat" | grep -iE "cannot tell|connecting|timed out|refused|unreachable"; }
# Each answer of the copy says when it last asked the backup server, and the engine gets it over port 8099. So a time after
# the change of the lead shows that this engine has talked to it. Settled objects are looked at every five minutes.
asked_at() { get orders | awk '/^  [a-zA-Z]/ { its = ($1 == "backup:") } its && $1 == "asked:" { print $2 }'; }
newer() { local t; t=$(asked_at); echo "asked at ${t:-nothing}, wanted after $1"; [ "${t:-0}" -gt "$1" ]; }
orders_arrive() { # <who leads>: the engine there reaches the copy
    [ "$(leads)" = "$1" ] || { echo "$(leads) leads and not $1"; return 1; }
    until_ok 900 newer "$(on m1 'date +%s')" || return 1
    has "orders in /shop: ready" get orders || return 1
    ! get orders | grep -i "cannot tell" && [ "$(leads)" = "$1" ] && ! engine_says "$1" 3min
}
# Once with new passwords. A second time within the hour the old ones would wait for a signature, as many objects at once.
rotates() { on you "kermanich operate Postgres/orders rotate" && until_ok 200 eval 'get orders | grep -q "rotating: false" && get orders | grep -q "passwords: 2"'; }
AT=$(on you 'kermanich get StatefulService/orders-pg --json' | json '(d if isinstance(d, dict) else d[0])["status"]["addresses"]["0"]')
[ -n "$AT" ] || die "nobody knows the address of the copy"
port() { on $1 "timeout 3 bash -c '</dev/tcp/$AT/$2' 2> /dev/null && echo open || echo shut"; }
on m1 "ssh-keygen -q -t ed25519 -N '' -f /root/approver; kermanich approver add root /root/approver.pub --software"
# parts: what waits only because many objects go at once.
parts() { on m1 "kermanich status" | grep -A1 "objects of this target are to be deleted" | grep -oE 'kermanich approve op-[a-z0-9]+' | awk '{print $3}' | sort -u; }
echo "== another member leads than the one with the database"
check "the engine on m2 gives it work" orders_arrive m2
check "and new passwords" rotates
check "m3 leads" led_by m3
check "the engine on m3 gives it work" orders_arrive m3
check "m3 reaches the port for that" has open port m3 8099
check "m2 leads again" led_by m2
# Two voting members are not allowed, so another one comes first.
check "m4 becomes a member" joins m4
check "m3 leaves the members" until_ok 200 on m3 "kermanich member leave --yes"
check "three vote again" until_ok 240 votes 3
check "the engine on m2 still gives it work" orders_arrive m2
check "m3 without a core does not reach that port" until_ok 60 has shut port m3 8099
check "but m2 does" has open port m2 8099
check "m4 leads, which was no member when the database began" led_by m4
check "the engine there gives it work" orders_arrive m4
check "m2 leads for the rest" led_by m2
# Programs, in the namespace of the database and in another one, with rules that are as wide as people can write them.
knocks() { cat <<Y
kind: Job
name: knocks
spec:
  pod:
    containers:
      main:
        image: $IMAGE
        command: [bash, -c]
        args: ['for p in 5432 8099; do timeout 3 bash -c "</dev/tcp/$AT/\$p" 2> /dev/null && echo "\$p open" || echo "\$p shut"; done']
        user: 999
        resources: {cpu: 50m, memory: 64Mi}
Y
}
{ knocks; printf -- '---\nkind: NetworkPolicy\nname: wide\nspec:\n  allow:\n    - {from: any, to: any, why: a test}\n    - {from: any, to: Postgres/orders, port: 8099, why: a test}\n'; } | into you "cat > $F/knocks.yaml"
on you "mkdir -p /root/shop/targets/other; printf 'target: %s\ninstallation: home\nnamespace: /other\n' \$(kermanich id) > /root/shop/targets/other/target.yaml"
knocks | into you "cat > /root/shop/targets/other/knocks.yaml"
check "wide rules, and a program in each of two namespaces" on you "kermanich apply $F && kermanich apply /root/shop/targets/other"
heard() { local o; o=$(on you "export KERMANICH_NAMESPACE=$1; kermanich run Job/knocks > /dev/null; sleep 8; kermanich logs Job/knocks" 2>&1 | tail -2); echo "$o"; grep -q "5432 open" <<< "$o" && grep -q "8099 shut" <<< "$o"; }
check "a program of the same namespace reaches only the server" until_ok 90 heard /shop
check "so does one of another namespace" until_ok 90 heard /other
on you "rm $F/knocks.yaml; kermanich apply $F"
# The old passwords count too, so these two may wait for a signature: more than a fifth of the target within an hour.
tidy() { parts | while read -r o; do on m1 "kermanich approve $o --yes --key /root/approver" > /dev/null; done; ! on you "kermanich get" | grep -E "knocks|wide" | grep -v ^/other; }
check "both are gone again" until_ok 200 tidy
check "within two minutes its status shows them" until_ok 120 has "orders: ([1-9]|0\.[1-9])" on backup "kermanich backup-server status"
check "the database says that the key is not safe yet" has "the control plane has no backup" get orders
# The one that leads makes the backups, and each member can lead one day.
place() { on $1 "truncate -s 1G /var/lib/away.img && mkfs.ext4 -q /var/lib/away.img && mkdir -p /mnt/backup && mount -o loop /var/lib/away.img /mnt/backup"; }
L=$(leads); place "$L"
check "a backup of the control plane, as its guide says" on "$L" "kermanich backup setup --to /mnt/backup --key-file /root/recovery.key"
others() { local m; for m in $(on m1 'kermanich member list --json' | json '*[m["name"] for m in d]'); do [ "$m" = "$L" ] || { place $m && on "$L" "cat /root/recovery.key" | into $m "kermanich backup setup --to /mnt/backup --same-key" || return 1; }; done; }
check "and on the other members" others
check "now the backup is good" until_ok 400 backed_up
on you "kermanich run Job/orders-pg-test"
check "the weekly test is good" until_ok 400 has "lastGood" get orders
check "and the backup server knows it" has "every file of all backups was read, and the backup server knows it" on you "kermanich logs Job/orders-pg-test"
check "remove names the database that lives" has "WRITTEN IN THE LAST DAY.*of Postgres/orders" on backup "kermanich backup-server remove orders"

echo "== the way out: to this server alone, and only for the programs of the database"
# The server of `orders` by the name of its copy, and never the one of `orders-again`.
pick() { echo 'n=; for p in $(pgrep -x postgres); do [ "$(nsenter -t $p -u hostname)" = orders-pg-0 ] && { n=$p; break; }; done; [ -n "$n" ] || { echo no server; exit 1; }; '; }
shut() { into m1 "bash -s" <<< "$(pick) nsenter -t \$n -n timeout 3 bash -c '</dev/tcp/$1/$2' && echo open || echo shut"; }
check "the backup server is open" has '^open' shut "$BACKUP" 7443
check "another port of it is not" has '^shut' shut "$BACKUP" 22
YOU=$(ip you)
check "nor another machine" has '^shut' shut "$YOU" 22
# Somebody listens at each place where the name will lead. So a refusal is one of ours.
listen() { on "$1" "systemd-run --quiet --unit=listens python3 -I -m http.server 7443 --bind 0.0.0.0 --directory /mnt"; }
listen you; listen m1; on m1 "ip address add 169.254.169.254/32 dev lo"
for a in "$M1" 169.254.169.254; do check "somebody listens at $a" on m1 "timeout 3 bash -c '</dev/tcp/$a/7443'"; done
moved() { on backup "echo 'backup.example.com=$1 elsewhere.example.com=$YOU' > /root/names"; sleep 3; }
# As the program itself: its network, its files, our resolver.
asks() { into m1 "bash -s" <<< "$(pick) nsenter -t \$n -n -m getent ahostsv4 $1 | head -1; nsenter -t \$n -n -m timeout 3 bash -c '</dev/tcp/$1/7443' && echo open || echo shut"; }
to() { local o; o=$(asks backup.example.com 2>&1); echo "$o"; grep -qF -- "$1 " <<< "$o" && grep -q "^$2" <<< "$o"; }
check "before the name moves, the other machine is closed" has '^shut' shut "$YOU" 7443
moved "$YOU"
check "the name has a new address: it opens" to "$YOU" open
check "the old one stays for an upload that still runs" has '^open' shut "$BACKUP" 7443
moved "$M1"
check "the name leads to a machine of the installation: closed" to "$M1" shut
moved 169.254.169.254
check "the name leads to 169.254.169.254: closed" to 169.254.169.254 shut
moved "$BACKUP"
check "the name is right again" to "$BACKUP" open

echo "== a restore, as the page says"
sql orders "CREATE TABLE t AS SELECT 7 AS n"; sleep 75
into you "cat > $F/again.yaml" <<'Y'
kind: Postgres
name: orders-again
spec:
  class: production
  from: Postgres/orders@newest
Y
plan() { on you "kermanich plan $F" 2>&1; }
check "the plan names the line that is missing" has "to: Postgres/orders-again, role: restore" plan
on you "sed -i 's|^  class: production|&\n  access:\n    - {to: Postgres/orders-again, role: restore}|' $F/orders.yaml"
check "then the access to the login that reads" has "of Secret/backup-reader: .to: StatefulService/orders-again-pg" plan
on you "sed -i 's|^    - {to: Job/orders-pg-test}.*|&\n    - {to: StatefulService/orders-again-pg}|' $F/backup.yaml"
check "both changes" on you "kermanich apply $F"
check "the new database is there" until_ok 400 has "orders-again in /shop: ready" get orders-again
check "with the rows of the old one" has '^7$' sql orders-again "SELECT n FROM t"

echo "== the backup server is away for a while"
on backup "systemctl stop kermanich-backup-server"
check "the database says so" until_ok 600 has "backup.example.com:7443 cannot be reached" get orders
check "and goes on" has '^7$' sql orders "SELECT n FROM t"
on backup "systemctl start kermanich-backup-server"
check "after that all is good again by itself" until_ok 600 backed_up

echo "== both disks of the database are lost, and it comes back from its backups"
sql orders "INSERT INTO t VALUES (8)"; sleep 75
vol() { on you "kermanich get Volume/orders-pg-$1-0 -o json" | grep -oE '^  "id": "[^"]+"' | cut -d'"' -f4; }
GONE="$(vol data) $(vol wal)"; [ "$(wc -w <<< "$GONE")" = 2 ] || die "no disks: $GONE"
for v in $GONE; do on m1 "lvs data/vol-$v" > /dev/null || die "the disk of volume $v is not where this test looks for it"; done
# Also out of the copies: `halt` ends the programs and leaves the mounts, because the machine goes down after it.
on m1 "systemctl stop kermanich-node; $P/kermanich-node halt; for v in $GONE; do for t in \$(findmnt -rno TARGET -S /dev/mapper/kermanich-vol-\$v); do umount \$t; done; cryptsetup close kermanich-vol-\$v && lvremove -fq data/vol-\$v; done" 2>&1 | tail -5
LEFT=$(on m1 "lvs --noheadings -o lv_name data") || die "the group cannot be read"
for v in $GONE; do grep -q "vol-$v" <<< "$LEFT" && die "the disk of volume $v is still there"; done
on m1 "systemctl start kermanich-node"
# As a person does it: status names the question.
asked() { on you "kermanich status" | grep -A4 -F "$1 in /shop: $2 waits" | grep -oE 'kermanich answer [^ ]+' | head -1; }
replies() { local q; q=$(asked "$1" "$2"); [ -n "$q" ] && on you "$q $3"; }
none_made() { local now; now=$(on m1 "lvs --noheadings -o lv_name data") && [ "$now" = "$LEFT" ]; }
check "both disks ask" until_ok 400 eval '[ -n "$(asked Volume/orders-pg-data-0 DataMissing)" ] && [ -n "$(asked Volume/orders-pg-wal-0 DataMissing)" ]'
sleep 60; check "and a minute later no new disk was made without an answer" none_made
for v in data wal; do check "the disk for $v asks" until_ok 400 replies "Volume/orders-pg-$v-0" DataMissing create-empty; done
check "then the database asks, and is answered with from-backup" until_ok 400 replies Postgres/orders Missing from-backup
check "it is ready again" until_ok 600 has "orders in /shop: ready" get orders
# `rotate` and then `from-backup` within an hour: the brake for many deletes asks for each of the three old passwords.
# The database is ready all the same, and says what waits. A person signs.
old() { on you "kermanich why Postgres/orders" | grep -oE 'kermanich approve op-[a-z0-9]+' | sort -u | wc -l; }
check "three old passwords wait for a signature, and it says so" until_ok 120 eval '[ "$(old)" = 3 ]'
check "it is ready with them" has "orders in /shop: ready" get orders
parts | while read -r o; do on m1 "kermanich approve $o --yes --key /root/approver" > /dev/null; done
check "they go with the signatures" until_ok 120 eval '! on you "kermanich get" | grep -E "Secret/orders-(app|owner|reader)-2 "'
check "with all rows, also the last one" has '^7 8 $' sql orders "SELECT string_agg(n::text, ' ' ORDER BY n) || ' ' FROM t"
check "it is new data for jobs, and there are new passwords" has "dataGeneration: 2" get orders
check "its backups are good again, in a new folder" until_ok 600 backed_up
check "a new row" sql orders "INSERT INTO t VALUES (9)"

echo "== another server in backup.to, and none"
pid() { into m1 "bash -s" <<< "$(pick) echo \$n"; }
closes() { local t=$SECONDS; until_ok 60 has '^shut' shut "$1" 7443 && echo "   closed after at most $((SECONDS - t)) s, server before: $PID now: $(pid)" >&3; }
exec 3>&1
on you "cp $F/orders.yaml /root/orders.before"
check "the old address is open" has '^open' shut "$BACKUP" 7443
PID=$(pid)
on you "sed -i 's|endpoint: backup.example.com|endpoint: elsewhere.example.com|' $F/orders.yaml"
check "the plan says which way closes and which opens" has "no longer connect to backup.example.com, port 7443" plan
on you "kermanich apply $F"
check "the old address closes at once, and not after 48 hours" closes "$BACKUP"
on you "cp /root/orders.before $F/orders.yaml; kermanich apply $F"
check "back again" until_ok 120 to "$BACKUP" open
PID=$(pid)
on you "sed -i '/^  backup:/,\$d' $F/orders.yaml; cat $F/orders.yaml; kermanich plan $F; kermanich apply $F"
check "without backup.to it closes at once" closes "$BACKUP"

echo "== the database is deleted, and comes back as a new one"
on you "cp /root/orders.before $F/orders.yaml; kermanich apply $F"
check "it has backups once more" until_ok 600 backed_up
on you "sed -i 's/^spec:.*/&\\n  extensions: [pg_trgm]/' $F/orders.yaml; kermanich apply $F"
check "an extension is added" until_ok 200 eval 'sql orders "SELECT extname FROM pg_extension" | grep -qx pg_trgm'
check "a last row" until_ok 300 sql orders "INSERT INTO t VALUES (10)"; sleep 75
check "no plan is called wrong" eval '! on you "kermanich status" | grep "the plan promised"'
check "and the server is not restarting" until_ok 300 eval 'backed_up && get orders | grep -q "orders in /shop: ready"'
OLD=$(get orders -o json | grep -oE '^  "id": "[^"]+"' | cut -d'"' -f4); [ -n "$OLD" ] || die "no ID"
# waits <label>: the operation that waits for a signature. signs <label>: a person signs exactly this one.
waits() { on m1 "kermanich status" | grep -A4 -F "$1" | grep -oE 'kermanich approve op-[a-z0-9]+' | awk '{print $3}' | head -1; }
signs() { local o; o=$(waits "$1"); [ -n "$o" ] && on m1 "kermanich approve $o --print; kermanich approve $o --yes --key /root/approver"; }
on you "rm $F/orders.yaml; kermanich apply $F"
check "the question says what is lost" until_ok 60 has "loses the whole database orders" on m1 "kermanich status"
check "the database goes with a signature" until_ok 200 signs "Postgres/orders in /shop"
check "it is gone" until_ok 300 eval '! get orders'
# More than a fifth of the objects of this small target goes at once, so the core asks for each part too. The keys ask
# with other words ("this loses the secret value"), and nobody signs for them here.
for n in 1 2 3 4 5 6; do
    for o in $(parts); do on m1 "kermanich approve $o --yes --key /root/approver" > /dev/null && echo "   a part was signed: $o"; done; sleep 10
done
check "its server is gone too" until_ok 300 eval '! on you "kermanich get StatefulService/orders-pg"'
check "status counts it, with its ID" until_ok 60 has "1 deleted database can still be brought back.*$OLD" on you "kermanich status"
into you "cat > $F/back.yaml" <<'Y'
kind: Postgres
name: orders-back
spec:
  class: production
  from: Postgres/orders@newest
Y
check "the old name leads to the ID" has "from: Postgres/$OLD@newest" plan
on you "sed -i 's|Postgres/orders@newest|Postgres/$OLD@newest|' $F/back.yaml"
check "the plan names the access to the login that reads" has "to: StatefulService/orders-back-pg" plan
on you "sed -i 's|^    - {to: Job/orders-pg-test}.*|&\n    - {to: StatefulService/orders-back-pg}|' $F/backup.yaml; kermanich apply $F"
# On the disk of the backup server: name, time and content of every file of the old database, in both of its folders.
folder() { on backup "cd /srv/backups/objects/orders && find . -path '*$OLD*' -type f -printf '%p %T@ %s\n' | sort; find . -path '*$OLD*' -type f -print0 | sort -z | xargs -0 sha256sum" | sha256sum; }
BEFORE=$(folder)
check "nothing is read before somebody signs" until_ok 100 waits "Postgres/orders-back in /shop"
check "it has no server yet" eval '! on you "kermanich get StatefulService/orders-back-pg"'
check "a person signs" signs "Postgres/orders-back in /shop"
check "the new database is there" until_ok 600 has "orders-back in /shop: ready" get orders-back
check "with all rows, also the last one" has '^7 8 9 10 $' sql orders-back "SELECT string_agg(n::text, ' ' ORDER BY n) || ' ' FROM t"
check "the old folder is as it was: each file, its time and its content" [ "$BEFORE" = "$(folder)" ]
# This comes within an hour of the deletion, so the brake for many deletes asks for the access to the old backups too, which
# this one no longer needs. Nobody has signed that yet, and a program of a user gets its login all the same.
SOURCE="Secret/orders-back-pg-source-"
check "the access to the old backups waits for a signature" until_ok 100 waits "$SOURCE"
into you "cat > $F/asks.yaml" <<Y
kind: Job
name: asks
spec:
  pod:
    containers:
      main:
        image: $IMAGE
        command: [sh, -c]
        args: ['PGPASSWORD="\$DB_PASSWORD" psql "\$DB_URI" -XAtc "SELECT current_user || chr(32) || current_database()"']
        user: 999
        resources: {cpu: 50m, memory: 64Mi}
  uses:
    - {ref: Postgres/orders-back, as: DB}
Y
check "a program that uses the new database" on you "kermanich apply $F"
logs_in() { on you "kermanich run Job/asks > /dev/null; sleep 8; kermanich logs Job/asks" 2>&1 | tail -3; }
check "it logs in before anybody signs" until_ok 200 has "^orders-back_app_a orders-back$" logs_in
check "the question is still there" waits "$SOURCE"
check "the database is ready and names it" eval 'has "orders-back in /shop: ready" get orders-back && has "kermanich approve op-" on you "kermanich why Postgres/orders-back"'
check "a person signs that as well" signs "$SOURCE"
check "the way to the old key is gone again" until_ok 200 eval '! on you "kermanich get" | grep -q orders-back-pg-source'
check "the key of one folder goes, and the question says that another one stays" until_ok 200 has "other keys of it stay" signs "Secret/orders-pg-backup-"
sleep 30
check "the last one, and the question says what that means" until_ok 200 has "nobody can ever bring this database back" signs "Secret/orders-pg-backup-"
check "status counts none any more" until_ok 200 eval '! on you "kermanich status" | grep -q "can still be brought back"'
check "the plan finds nothing any more" has "there is no such database here" on you "sed 's/orders-back/orders-late/' $F/back.yaml > $F/late.yaml; kermanich plan $F"
# As the guide says, `from` may stay in the file of the one that was restored. The line in `access` has done its work too.
check "without that file the plan is accepted, with \`from\` still in the file" on you "rm $F/late.yaml; sed -i '/StatefulService.orders-back-pg/d' $F/backup.yaml; grep -q 'from: Postgres/$OLD' $F/back.yaml && ! grep -q orders-back-pg $F/backup.yaml && kermanich plan $F && kermanich apply $F"
check "and the new database goes on" has '^10$' sql orders-back "SELECT max(n) FROM t"
echo; say "passed: $passed, failed: $failed"
[ $failed = 0 ]
