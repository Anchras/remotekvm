# Writes a finished dump of the database to /backups every hour and keeps the newest 48.
# Anchras copies that volume to another machine, never the volume of the running database.
# Runs in the PostgreSQL image, whose shell is BusyBox. `once` makes one dump and stops.
set -u
umask 077
exec 2>&1
listener=
child=

say() { echo "backup: $*"; }
# In the background, so a stop does not wait for a long dump.
run() {
  "$@" &
  child=$!
  wait "$child"
  rc=$?
  child=
  return "$rc"
}
# Anchras calls the container ready while this port takes a connection and holds it for a moment.
ready() {
  if [ -n "$listener" ] && kill -0 "$listener" 2>/dev/null; then
    return 0
  fi
  listener=
  nc -lk -p 8081 -e sleep 5 &
  listener=$!
}
not_ready() {
  if [ -n "$listener" ]; then
    kill "$listener" 2>/dev/null || :
    wait "$listener" 2>/dev/null || :
    listener=
  fi
}
stop() {
  if [ -n "$child" ]; then
    kill "$child" 2>/dev/null || :
    wait "$child" 2>/dev/null || :
    child=
  fi
  not_ready
  rm -f /backups/partial
  exit 0
}
trap stop INT TERM

dump() {
  rm -f /backups/partial
  # Every step has a time limit: one that hangs would leave the container ready with old dumps.
  size=$(PGCONNECT_TIMEOUT=10 timeout 30 psql -qAtc 'SELECT pg_database_size(current_database()) / 1024') || return 1
  free=$(df -Pk /backups | awk 'END { print $4 }') || return 1
  case "$size" in
    ''|*[!0-9]*) say "unexpected database size ($size)"; return 1 ;;
  esac
  case "$free" in
    ''|*[!0-9]*) say "unexpected free space ($free)"; return 1 ;;
  esac
  # The volume can share its disk with the database, which stops without room.
  [ "$free" -gt $((size + 262144)) ] || { say "only $free KiB free"; return 1; }
  # The second command reads every row back, so a damaged dump is never kept.
  run env PGCONNECT_TIMEOUT=10 timeout 1800 pg_dump --no-password --lock-wait-timeout=30000 --format=custom --file=/backups/partial &&
    run timeout 1800 pg_restore --file=/dev/null /backups/partial &&
    sync || return 1
  target="/backups/remotekvm-$(date -u +%Y%m%dT%H%M%SZ).dump"
  mv /backups/partial "$target" || return 1
  find /backups -maxdepth 1 -type f -name 'remotekvm-*.dump' | sort -r | tail -n +49 | while IFS= read -r old; do
    [ -n "$old" ] && rm -f -- "$old"
  done || say "warning: failed to prune old dumps"
  return 0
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
    [ -n "$(find /backups -maxdepth 1 -type f -name 'remotekvm-*.dump' -mmin -180)" ] || not_ready
    pause=60
  fi
  run sleep "$pause"
done
