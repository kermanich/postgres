#!/bin/bash
# Is Versity's S3 server good enough for backups, and does pgBackRest work with a login that cannot delete versions?
# With a second folder also our copy agent: it makes backups by itself, and a new database from one of them.
# Usage: run.sh <folder with pgbackrest/, libssh2/, libxml2/, ca-certificates/ and versitygw/> [<folder with kermanich-postgres-agent>]
#   MANY=200000, only this: how long the weekly test takes with so many pieces of the log, and with how much memory.
#   MOMENTS=5, how many states are restored and compared with what was confirmed then.
#   OLDER=<kermanich-engine-postgres of an earlier release>: it takes a half copy for its own, and nothing is lost with that.
#   PORT=17070 and the one after it, on 127.0.0.1 only. WORK=<folder on a disk with extended attributes>. KEEP=1 leaves everything.
# Downloads nothing. Makes one folder and one container of its own and removes them at the end.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd) FROM=$(cd "${1:?the folder with the downloads}" && pwd) || exit 2
IMAGE=docker.io/library/postgres@sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579
export PORT=${PORT:-17070} BUCKET=backup MOMENTS=${MOMENTS:-5}
if [ -z "${PODMAN:-}" ]; then PODMAN=podman; podman image inspect $IMAGE > /dev/null 2>&1 || PODMAN="sudo -n podman"; fi
$PODMAN image inspect $IMAGE > /dev/null 2>&1 || { echo "the image is not on this host: $IMAGE"; exit 2; }
while read -r sum file; do
    f=$(find "$FROM" -name "$file" -type f | head -1); [ -n "$f" ] || { echo "missing: $file"; exit 2; }
    echo "$sum  $f" | sha256sum -c --quiet || exit 2
done <<'L'
d970dfff4f7a2860c13e953b3c8f1fd9ae9d486328b980f8389d28f0d2714ef9 pgbackrest_2.60.2-1.pgdg13+1_amd64.deb
dbb1024c192d4d292b7cfa902b96076cfe81b56a5eed4fb28da36e8bf543e49a libssh2-1t64_1.11.1-1+deb13u2_amd64.deb
e0c6b63ce4602a036a526f60fe5e6c1586710688058d98fc1001b9b3147b7efd libxml2_2.12.7+dfsg+really2.9.14-2.1+deb13u3_amd64.deb
c10585ac22c7f617a73d394eea29ba71d0356f350ae973b19043d1b017f80f54 ca-certificates_20250419+deb13u1_all.deb
15b44981a0e50e3c96eaa44c416b396a12122fe3f625e71f2db1c26cf36d508e versitygw_v1.12.0_Linux_x86_64.tar.gz
L
if ss -Hltn "sport = :$PORT" | grep -q .; then echo "port $PORT is in use, choose another with PORT="; exit 2; fi
D=$(mktemp -d "${WORK:-/var/tmp}/kerm-pgbackup.XXXXXX") NAME=kerm-pgbackup-$$ GW=
cleanup() {
    [ -n "${KEEP:-}" ] && { echo "left: $D, container $NAME, server $GW"; return; }
    $PODMAN rm -f -v "$NAME" "$NAME-dev" > /dev/null 2>&1; [ -n "$GW" ] && kill "$GW" 2> /dev/null; rm -rf "$D"
}
trap cleanup EXIT
mkdir "$D"/{unpacked,objects,versions,iam,debs,login}
tar -xzf "$(find "$FROM" -name 'versitygw_v1.12.0_Linux_x86_64.tar.gz' | head -1)" -C "$D/unpacked"
find "$FROM" -name '*.deb' -exec cp {} "$D/debs/" \;; chmod -R a+rX "$D/debs"
V=$(find "$D/unpacked" -name versitygw -type f | head -1); [ -x "$V" ] || { echo "no program in the archive"; exit 2; }
word() { head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
export ROOT_ACCESS_KEY=root ROOT_SECRET_KEY PG_KEY=pgdb1 PG_SECRET READ_KEY=pgdb1-read READ_SECRET; ROOT_SECRET_KEY=$(word)
# Both logins as files, as our agent gets them: one for backups, and one that only reads, for restores.
mkdir "$D/login/reader"; printf pgdb1 > "$D/login/key"; printf pgdb1-read > "$D/login/reader/key"
for f in secret reader/secret cipher; do word > "$D/login/$f"; done; chmod -R a+rX "$D/login"
PG_SECRET=$(< "$D/login/secret") READ_SECRET=$(< "$D/login/reader/secret")
# An authority and a certificate that it signed, as `kermanich backup-server` makes them.
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=authority -addext keyUsage=critical,keyCertSign -keyout "$D/ca.key" -out "$D/ca.pem" 2> /dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=s3.test -keyout "$D/key.pem" 2> /dev/null | openssl x509 -req -days 2 -CA "$D/ca.pem" \
    -CAkey "$D/ca.key" -extfile <(printf 'subjectAltName=DNS:s3.test,IP:127.0.0.1\nauthorityKeyIdentifier=keyid') -out "$D/cert.pem" 2> /dev/null
chmod 644 "$D/ca.pem"
cp "$D/ca.pem" "$D/login/ca"; cp "$D/ca.pem" "$D/login/reader/ca"
"$V" --port "127.0.0.1:$PORT" --iam-dir "$D/iam" --cert "$D/cert.pem" --key "$D/key.pem" \
    posix --versioning-dir "$D/versions" --fsync "$D/objects" > "$D/server.log" 2>&1 & GW=$!
export S3_URL=https://127.0.0.1:$PORT S3_CA=$D/ca.pem
for _ in $(seq 30); do ss -Hltn "sport = :$PORT" | grep -q . && break; sleep 1; done
kill -0 $GW 2> /dev/null || { echo "the server does not start:"; tail -20 "$D/server.log"; exit 1; }
user() {
    ADMIN_ACCESS_KEY=root ADMIN_SECRET_KEY=$ROOT_SECRET_KEY "$V" admin --allow-insecure --endpoint-url "$S3_URL" \
        create-user --access "$1" --secret "$2" --role user || { echo "no login $1"; exit 1; }
}
user "$PG_KEY" "$PG_SECRET"; user "$READ_KEY" "$READ_SECRET"
failed=0
echo "== what the login may do" # and it makes the bucket
python3 -I "$HERE/s3.py" rights || { echo "the rights are not as planned, so nothing else is tried"; exit 1; }
if [ -z "${MANY:-}" ]; then
echo "== pgBackRest with this login"
$PODMAN run -d --name "$NAME" --network host --add-host s3.test:127.0.0.1 --user 0 --shm-size 256m -e PORT -e BUCKET -e PG_KEY -e PG_SECRET \
    -v "$D/debs:/debs:ro" -v "$D/ca.pem:/ca.pem:ro" -v "$HERE/inside.sh:/inside.sh:ro" --entrypoint sleep $IMAGE 10800 > /dev/null || exit 1
$PODMAN exec "$NAME" bash /inside.sh before || failed=1
python3 -I "$HERE/s3.py" wipe || failed=1
$PODMAN exec "$NAME" bash /inside.sh after || failed=1
fi
if [ -n "${2:-}" ]; then
    echo "== our copy agent"
    AGENT=$(cd "$2" && pwd)/kermanich-postgres-agent ENGINE=()
    # `cargo build --release --example engine`, for the part that goes through the engine.
    [ ! -f "$(dirname "$AGENT")/engine" ] || ENGINE=(-v "$(dirname "$AGENT")/engine:/engine:ro")
    $PODMAN rm -f "$NAME" > /dev/null 2>&1
    # With the program that makes our image: exactly the files that will be in it, and not the whole packages.
    if [ -f "$(dirname "$AGENT")/kermanich-postgres-image" ]; then
        mkdir "$D/files"; "$(dirname "$AGENT")/kermanich-postgres-image" packages amd64 "$D/debs" "$D/files" || exit 1
        chmod -R a+rX "$D/files"; ENGINE+=(-v "$D/files:/files:ro"); echo "  NOTE  pgBackRest as in our image"
    fi
    if [ -f "$(dirname "$AGENT")/engine" ]; then
        # A server as the class dev makes it, for the way from there to production.
        word > "$D/login/dev"; chmod a+r "$D/login/dev"
        DEV=127.0.0.1:$((PORT + 1)); ss -Hltn "sport = :${DEV#*:}" | grep -q . && { echo "port ${DEV#*:} is in use, choose another PORT="; exit 2; }
        $PODMAN run -d --name "$NAME-dev" --network host --user 999:999 -e PGPORT="${DEV#*:}" -e POSTGRES_PASSWORD_FILE=/login/dev -e POSTGRES_INITDB_ARGS="--auth-host=scram-sha-256 --data-checksums" \
            -v "$D/login:/login:ro" $IMAGE -c listen_addresses=127.0.0.1 > /dev/null || exit 1
        ENGINE+=(-e "DEV=$DEV" --add-host pg18.conform.conform.internal:127.0.0.1)
        # OLDER=<program>: `kermanich-engine-postgres` of an earlier release, for the case that it leads again for a while.
        [ -z "${OLDER:-}" ] || ENGINE+=(-v "$(realpath "$OLDER"):/engine-older:ro")
    fi
    # bash as the first process, because it also collects what the agents leave when they are killed.
    $PODMAN run -d --name "$NAME" --network host --add-host s3.test:127.0.0.1 --user 0 -e PORT -e BUCKET -e MOMENTS -e MANY="${MANY:-}" -v "$D/login:/login:ro" -v "$D/objects:/objects" \
        -v "$D/debs:/debs:ro" -v "$D/ca.pem:/ca.pem:ro" -v "$HERE/agent.sh:/agent.sh:ro" -v "$AGENT:/agent:ro" "${ENGINE[@]}" --entrypoint bash $IMAGE -c 'trap exit TERM; sleep 10800 & wait' > /dev/null || exit 1
    $PODMAN exec "$NAME" bash /agent.sh || failed=1
fi
echo "== kept by the server: $(du -sh "$D/objects" | cut -f1) shown, $(du -sh "$D/versions" | cut -f1) hidden"
kill -0 $GW 2> /dev/null || { failed=1; echo "  FAIL  the server ended:"; tail -20 "$D/server.log"; }
[ $failed = 0 ] && echo "all right" || { echo "something failed; the server said:"; tail -10 "$D/server.log"; }
exit $failed
