#!/usr/bin/env bash
# Starts the built server on a throwaway database and drives it with the
# official client and with a browser.
#   OB_TEST_ADMIN_URL   superuser connection (scripts/dev-db.sh prints it)
#   OB_TEST_DENO        Deno executable
#   OB_BIN              server binary (default target/debug/olimpobase)
#   CHROME              browser executable (default: installed Google Chrome)
set -euo pipefail
umask 077
cd "$(dirname "${BASH_SOURCE[0]}")/.."
: "${OB_TEST_ADMIN_URL:?}" "${OB_TEST_DENO:?}"
BIN="${OB_BIN:-$PWD/target/debug/olimpobase}"
PORT="${OB_E2E_PORT:-18099}"
DB=ob_e2e
export PGOPTIONS='-c client_min_messages=warning'
work=$(mktemp -d)
server=''
stop() { [ -z "$server" ] || { kill "$server" 2>/dev/null; wait "$server" 2>/dev/null || true; }; rm -rf "$work"; }
trap stop EXIT

admin() { psql "$OB_TEST_ADMIN_URL" -Xqv ON_ERROR_STOP=1 "$@"; }
secret() { openssl rand -hex 24; }
url_for() { sed -E "s/dbname=[^ ]+/dbname=$DB/" <<< "$OB_TEST_ADMIN_URL"; }

admin -c "drop database if exists $DB with (force)" -c "create database $DB"
OB_ADMIN_DATABASE_URL=$(url_for)
OB_JWT_SECRET=$(secret)
OB_PANEL_PASSWORD=$(secret)
export OB_ADMIN_DATABASE_URL OB_JWT_SECRET OB_PANEL_PASSWORD
export OB_SQL_API_ENABLED=true OB_BIND_ADDR="127.0.0.1:$PORT" OB_EXTERNAL_URL="http://127.0.0.1:$PORT"
export OB_STORAGE_DIR="$work/storage" OB_FUNCTIONS_DIR="$work/functions" OB_DENO="$OB_TEST_DENO"
cd "$work" # no .env here
"$BIN" migrate > migrate.log || { cat migrate.log; exit 1; }
role_password=$(secret)
admin <<< "alter role authenticator password '$role_password'"
OB_DATABASE_URL="$(url_for | sed -E "s/user=[^ ]+/user=authenticator/; s/password=[^ ]+//") password=$role_password"
export OB_DATABASE_URL
"$BIN" serve > server.log 2>&1 & server=$!
for _ in $(seq 50); do curl -fso /dev/null "$OB_EXTERNAL_URL/ready" && break; sleep 0.2; done
curl -fso /dev/null "$OB_EXTERNAL_URL/ready" || { cat server.log; exit 1; }

cd "$OLDPWD"
failed=0
(cd compat && URL="$OB_EXTERNAL_URL" ANON_KEY="$("$BIN" token --role anon)" SERVICE_KEY="$("$BIN" token --role service_role)" npm test) || failed=1
(cd panel && PANEL_URL="$OB_EXTERNAL_URL" PANEL_PASSWORD="$OB_PANEL_PASSWORD" npm run e2e) || failed=1
if grep -E 'ERROR|panicked' "$work/server.log"; then echo 'the server logged errors' >&2; failed=1; fi
exit "$failed"
