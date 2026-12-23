#!/bin/bash
# Is Versity's S3 server good enough for backups, and does pgBackRest work with a login that cannot delete versions?
# Usage: run.sh <folder with pgbackrest/, libssh2/, libxml2/ and versitygw/>
#   PORT=17070, on 127.0.0.1 only. WORK=<folder on a disk with extended attributes>. KEEP=1 leaves everything.
# Downloads nothing. Makes one folder and one container of its own and removes them at the end.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd) FROM=$(cd "${1:?the folder with the downloads}" && pwd) || exit 2
IMAGE=docker.io/library/postgres@sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579
export PORT=${PORT:-17070} BUCKET=backup
if [ -z "${PODMAN:-}" ]; then PODMAN=podman; podman image inspect $IMAGE > /dev/null 2>&1 || PODMAN="sudo -n podman"; fi
$PODMAN image inspect $IMAGE > /dev/null 2>&1 || { echo "the image is not on this host: $IMAGE"; exit 2; }
while read -r sum file; do
    f=$(find "$FROM" -name "$file" -type f | head -1); [ -n "$f" ] || { echo "missing: $file"; exit 2; }
    echo "$sum  $f" | sha256sum -c --quiet || exit 2
done <<'L'
d970dfff4f7a2860c13e953b3c8f1fd9ae9d486328b980f8389d28f0d2714ef9 pgbackrest_2.60.2-1.pgdg13+1_amd64.deb
dbb1024c192d4d292b7cfa902b96076cfe81b56a5eed4fb28da36e8bf543e49a libssh2-1t64_1.11.1-1+deb13u2_amd64.deb
e0c6b63ce4602a036a526f60fe5e6c1586710688058d98fc1001b9b3147b7efd libxml2_2.12.7+dfsg+really2.9.14-2.1+deb13u3_amd64.deb
15b44981a0e50e3c96eaa44c416b396a12122fe3f625e71f2db1c26cf36d508e versitygw_v1.12.0_Linux_x86_64.tar.gz
L
if ss -Hltn "sport = :$PORT" | grep -q .; then echo "port $PORT is in use, choose another with PORT="; exit 2; fi
D=$(mktemp -d "${WORK:-/var/tmp}/kerm-pgbackup.XXXXXX") NAME=kerm-pgbackup-$$ GW=
cleanup() {
    [ -n "${KEEP:-}" ] && { echo "left: $D, container $NAME, server $GW"; return; }
    $PODMAN rm -f "$NAME" > /dev/null 2>&1; [ -n "$GW" ] && kill "$GW" 2> /dev/null; rm -rf "$D"
}
trap cleanup EXIT
mkdir "$D"/{unpacked,objects,versions,iam,debs}
tar -xzf "$(find "$FROM" -name 'versitygw_v1.12.0_Linux_x86_64.tar.gz' | head -1)" -C "$D/unpacked"
find "$FROM" -name '*.deb' -exec cp {} "$D/debs/" \;; chmod -R a+rX "$D/debs"
V=$(find "$D/unpacked" -name versitygw -type f | head -1); [ -x "$V" ] || { echo "no program in the archive"; exit 2; }
word() { head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
export ROOT_ACCESS_KEY=root ROOT_SECRET_KEY PG_KEY=pgdb1 PG_SECRET; ROOT_SECRET_KEY=$(word) PG_SECRET=$(word)
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=s3.test -addext 'subjectAltName=DNS:s3.test,IP:127.0.0.1' \
    -keyout "$D/key.pem" -out "$D/ca.pem" 2> /dev/null; chmod 644 "$D/ca.pem"
"$V" --port "127.0.0.1:$PORT" --iam-dir "$D/iam" --cert "$D/ca.pem" --key "$D/key.pem" \
    posix --versioning-dir "$D/versions" --fsync "$D/objects" > "$D/server.log" 2>&1 & GW=$!
export S3_URL=https://127.0.0.1:$PORT S3_CA=$D/ca.pem
for _ in $(seq 30); do ss -Hltn "sport = :$PORT" | grep -q . && break; sleep 1; done
kill -0 $GW 2> /dev/null || { echo "the server does not start:"; tail -20 "$D/server.log"; exit 1; }
ADMIN_ACCESS_KEY=root ADMIN_SECRET_KEY=$ROOT_SECRET_KEY "$V" admin --allow-insecure --endpoint-url "$S3_URL" \
    create-user --access "$PG_KEY" --secret "$PG_SECRET" --role user || { echo "no second login"; exit 1; }
failed=0
echo "== what the login may do"
python3 -I "$HERE/s3.py" rights || failed=1
echo "== pgBackRest with this login"
$PODMAN run -d --name "$NAME" --network host --add-host s3.test:127.0.0.1 --user 0 --shm-size 256m -e PORT -e BUCKET -e PG_KEY -e PG_SECRET \
    -v "$D/debs:/debs:ro" -v "$D/ca.pem:/ca.pem:ro" -v "$HERE/inside.sh:/inside.sh:ro" --entrypoint sleep $IMAGE 3600 > /dev/null || exit 1
$PODMAN exec "$NAME" bash /inside.sh before || failed=1
python3 -I "$HERE/s3.py" wipe || failed=1
$PODMAN exec "$NAME" bash /inside.sh after || failed=1
echo "== kept by the server: $(du -sh "$D/objects" | cut -f1) shown, $(du -sh "$D/versions" | cut -f1) hidden"
kill -0 $GW 2> /dev/null || { failed=1; echo "  FAIL  the server ended:"; tail -20 "$D/server.log"; }
[ $failed = 0 ] && echo "all right" || { echo "something failed; the server said:"; tail -10 "$D/server.log"; }
exit $failed
