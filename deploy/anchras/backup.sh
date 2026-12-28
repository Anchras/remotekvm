# Writes a finished dump of the database to /backups every hour and keeps the newest 48.
# Anchras copies that volume to another machine, never the volume of the running database.
# Runs in the PostgreSQL image, whose shell is BusyBox. `once` makes one dump and stops.
set -u
umask 077
exec 2>&1
listener=

say() { echo "backup: $*"; }
# In the background, so a stop does not wait for a long dump.
run() { "$@" & wait $!; }
# Anchras calls the container ready while this port takes a connection and holds it for a moment.
ready() { [ -n "$listener" ] || { nc -lk -p 8081 -e sleep 5 & listener=$!; }; }
not_ready() { [ -z "$listener" ] || { kill "$listener"; wait "$listener"; listener=; }; }
trap 'not_ready; exit 0' INT TERM

dump() {
  rm -f /backups/partial
  # Every step has a time limit: one that hangs would leave the container ready with old dumps.
  size=$(timeout 30 psql -qAtc 'SELECT pg_database_size(current_database()) / 1024') || return 1
  free=$(df -Pk /backups | awk 'END { print $4 }')
  # The volume can share its disk with the database, which stops without room.
  [ "$free" -gt $((size + 262144)) ] || { say "only $free KiB free"; return 1; }
  # The second command reads every row back, so a damaged dump is never kept.
  run timeout 1800 pg_dump --format=custom --file=/backups/partial &&
    run timeout 1800 pg_restore --file=/dev/null /backups/partial &&
    sync &&
    mv /backups/partial "/backups/remotekvm-$(date -u +%Y%m%dT%H%M%SZ).dump" || return 1
  find /backups -name 'remotekvm-*.dump' | sort -r | tail -n +49 | xargs -r rm --
}

while :; do
  if dump; then
    say "done"
    [ "${1:-}" != once ] || exit 0
    ready
    pause=3600
  else
    rm -f /backups/partial
    say "FAILED, NO dump was made"
    [ "${1:-}" != once ] || exit 1
    [ -n "$(find /backups -name 'remotekvm-*.dump' -mmin -180)" ] || not_ready
    pause=60
  fi
  run sleep "$pause"
done
