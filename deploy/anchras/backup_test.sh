#!/bin/sh
# Dumps a throwaway database with backup.sh, restores the dump and compares. Needs Docker.
set -eu
cd "$(dirname "$0")/../.."
image=$(sed -n 's/^POSTGRES = "\(.*\)"$/\1/p' deploy/anchras/catalog.py)
name=rkvm-backup-test-$$
trap 'docker rm -fv $name-db $name-run >/dev/null 2>&1 || :; docker volume rm $name >/dev/null 2>&1 || :; docker network rm $name >/dev/null 2>&1 || :' EXIT
fail() { echo "FAIL: $*" >&2; docker logs "$name-run" 2>&1 | tail -20 >&2 || :; exit 1; }
sql() { docker exec -i "$name-db" psql -qAt -v ON_ERROR_STOP=1 -U remotekvm "$@"; }
backup() {
  mode=$1; shift
  docker run "$@" --network "$name" -v "$name:/backups" -e PGHOST=db -e PGUSER=remotekvm -e PGDATABASE=remotekvm \
    -e PGPASSWORD=test --entrypoint /bin/sh "$image" -c "$(cat deploy/anchras/backup.sh)" sh "$mode"
}
volume() { docker run --rm -i -v "$name:/backups" --entrypoint /bin/sh "$image" -c "$1"; }
until_true() { for _ in $(seq 60); do if "$@" >/dev/null 2>&1; then return 0; fi; sleep 0.5; done; return 1; }

docker network create "$name" >/dev/null
docker volume create "$name" >/dev/null
docker run -d --name "$name-db" --network "$name" --network-alias db \
  -e POSTGRES_USER=remotekvm -e POSTGRES_PASSWORD=test "$image" >/dev/null
# Over TCP: the first start of the image answers on its socket only and then restarts.
until_true docker exec "$name-db" pg_isready -h 127.0.0.1 -U remotekvm || fail "PostgreSQL did not start"
cat apps/server/migrations/*.sql | sql >/dev/null
sql <<'SQL'
INSERT INTO users (workos_user_id, email, first_name) SELECT 'anchras:' || n, n || '@example.com', E'Zoë "\n' || n FROM generate_series(1, 2000) n;
INSERT INTO organizations (workos_org_id, name, slug) VALUES ('o', 'Test', 'test');
INSERT INTO organization_members (organization_id, user_id) SELECT o.id, u.id FROM organizations o, users u;
SQL

# 48 are kept, the newest ones.
volume 'for i in $(seq 100 159); do touch /backups/remotekvm-20200101T000$i.dump; done; touch /backups/partial'
backup once --rm || fail "the dump failed"
[ "$(volume 'ls /backups | wc -l')" = 48 ] || fail "not 48 files"
[ "$(volume 'ls /backups | grep -c -e 000112 -e partial')" = 0 ] || fail "an old or unfinished dump was kept"

sql -c 'CREATE DATABASE restored TEMPLATE template0'
volume 'cat "$(ls /backups/*.dump | tail -1)"' |
  docker exec -i "$name-db" pg_restore --exit-on-error -U remotekvm -d restored
content() { docker exec "$name-db" pg_dump --restrict-key=test -U remotekvm "$1"; }
[ "$(content remotekvm | wc -l)" -gt 4000 ] || fail "the test database is empty"
[ "$(content remotekvm | sha256sum)" = "$(content restored | sha256sum)" ] || fail "the restored database differs"

# It answers its readiness port once there is a dump, and stops quickly.
backup loop -d --name "$name-run" >/dev/null
until_true docker exec "$name-run" nc -z 127.0.0.1 8081 || fail "never ready"
# Anchras wants the connection held, so a second of reading has to run into the time limit (143 in BusyBox).
held=0; docker exec "$name-run" timeout 1 nc 127.0.0.1 8081 </dev/null || held=$?
[ "$held" = 143 ] || fail "the readiness connection was not held ($held)"
docker stop -t 8 "$name-run" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name-run")" = 0 ] || fail "did not stop by itself"
docker rm "$name-run" >/dev/null

# A database that hangs. The first step gives up after 30 seconds, and a stop is not held up for longer.
docker pause "$name-db" >/dev/null
if backup once --rm; then fail "a dump of a database that hangs"; fi
docker unpause "$name-db" >/dev/null

# Without a database there is no new dump. It is ready only while the newest dump is fresh.
docker stop "$name-db" >/dev/null
before=$(volume 'ls /backups | sha256sum')
if backup once --rm; then fail "a dump without a database"; fi
[ "$before" = "$(volume 'ls /backups | sha256sum')" ] || fail "a failed dump changed the files"
volume 'touch -d 2020-01-01 /backups/*.dump'
backup loop -d --name "$name-run" >/dev/null
until_true sh -c "docker logs $name-run 2>&1 | grep -q FAILED" || fail "the failure is not in the log"
if docker exec "$name-run" nc -z 127.0.0.1 8081; then fail "ready with old dumps only"; fi
echo "OK: dumped, restored, compared"
