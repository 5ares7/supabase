#!/usr/bin/env bash
# Start a throwaway local Postgres for development and tests.
# Usage: scripts/dev-db.sh [start|stop|status]
set -euo pipefail

PGBIN="${PGBIN:-$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)}"
DATA="${RB_DEV_PGDATA:-/var/tmp/rustbase-pg}"
PORT="${RB_DEV_PGPORT:-54329}"
RUN_AS=()
if [ "$(id -u)" = "0" ]; then RUN_AS=(su postgres -c); fi

run() {
  if [ ${#RUN_AS[@]} -gt 0 ]; then "${RUN_AS[@]}" "$*"; else bash -c "$*"; fi
}

case "${1:-start}" in
  start)
    mkdir -p "$DATA"
    [ ${#RUN_AS[@]} -gt 0 ] && chown postgres "$DATA"
    if [ ! -f "$DATA/PG_VERSION" ]; then
      run "$PGBIN/initdb -D $DATA -A trust -U postgres" >/dev/null
    fi
    run "$PGBIN/pg_ctl -D $DATA -o '-p $PORT -k /tmp' -l $DATA/server.log -w start"
    echo "export RB_TEST_ADMIN_URL='host=/tmp port=$PORT user=postgres dbname=postgres'"
    ;;
  stop) run "$PGBIN/pg_ctl -D $DATA -m fast stop" ;;
  status) run "$PGBIN/pg_ctl -D $DATA status" ;;
  *) echo "usage: $0 [start|stop|status]" >&2; exit 2 ;;
esac
