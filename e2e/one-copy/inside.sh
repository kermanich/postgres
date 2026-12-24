#!/bin/bash
# Runs in the throwaway VM of run.sh, as root. /pgroot holds the content of the published image and our agent.
set -euo pipefail
systemd-detect-virt -q --vm || { echo "this is no VM"; exit 1; }
[[ $(hostname) == *kerm-pgcut-* ]] || { echo "this VM was not made by run.sh"; exit 1; }
[ "$(systemctl --version | awk 'NR==1{print $2}')" -ge 257 ] || { echo "systemd 257 is needed for PrivatePIDs"; exit 1; }
# systemd looks the user up here and not in the image.
getent group 999 > /dev/null || groupadd -g 999 postgres
getent passwd 999 > /dev/null || useradd -M -u 999 -g 999 -d /nonexistent -s /usr/sbin/nologin postgres
mkdir -p /srv/pg/secret /pgroot/{data,wal,careless} /pgroot/secrets/server /pgroot/run/kermanich-postgres
for d in data wal; do install -d -o 999 -g 999 -m 700 /srv/pg/$d; done
for k in password agent; do head -c 32 /dev/urandom | base64 | tr -d '\n=+/' > /srv/pg/secret/$k; echo 0000 >> /srv/pg/secret/$k; done
chown -R 999:999 /srv/pg/secret; chmod 400 /srv/pg/secret/*
# The same server with a protection off. The last `-c` wins.
printf '#!/bin/sh\nexec /usr/lib/postgresql/18/bin/postgres "$@" -c fsync=off\n' > /pgroot/careless/postgres
ln -sf /usr/lib/postgresql/18/bin/initdb /pgroot/careless/initdb; chmod 755 /pgroot/careless/postgres
printf 'KERMANICH_NAMES=orders-pg.example.internal\n' > /srv/pg/env
unit() { cat > /etc/systemd/system/$1.service <<U
[Service]
RootDirectory=/pgroot
MountAPIVFS=yes
PrivatePIDs=yes
User=999
Group=999
EnvironmentFile=/srv/pg/env
$3
BindPaths=/srv/pg/data:/data /srv/pg/wal:/wal
BindReadOnlyPaths=/srv/pg/secret:/secrets/server
TemporaryFileSystem=/run/kermanich-postgres:mode=0700,uid=999,gid=999
ExecStart=/usr/local/bin/kermanich-postgres-agent
KillMode=mixed
TimeoutStopSec=120
Restart=$2
RestartSec=1
[Install]
WantedBy=multi-user.target
U
}
unit pg always ''; unit pg-second no Environment=KERMANICH_PORT=8199
cat > /usr/local/bin/pg-agent <<'A'
#!/bin/sh
KERMANICH_SECRET=/srv/pg/secret exec /pgroot/usr/local/bin/kermanich-postgres-agent "$@"
A
chmod 755 /usr/local/bin/pg-agent
systemctl daemon-reload; systemctl enable -q --now pg
sync
