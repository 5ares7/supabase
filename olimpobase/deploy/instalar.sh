#!/usr/bin/env bash
# Instala Olimpobase en un Debian 13 limpio (LXC o VM). Es repetible: conserva
# secretos y datos existentes, y sirve también para actualizar.
#
#   ./instalar.sh [--url https://api.ejemplo.com]
#
# Se ejecuta como root desde la carpeta del paquete publicado.
set -euo pipefail
umask 022
export DEBIAN_FRONTEND=noninteractive LC_ALL=C.UTF-8

AQUI="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENV_FILE=/etc/olimpobase/olimpobase.env
DATOS=/var/lib/olimpobase

URL=''
while [ $# -gt 0 ]; do
  case "$1" in
    --url) URL="${2:?falta la dirección}"; shift 2 ;;
    *) echo "opción desconocida: $1" >&2; exit 2 ;;
  esac
done
URL="${URL%/}"

paso() { printf '\n==> %s\n' "$*"; }
falla() { echo "ERROR: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || falla 'hay que ejecutarlo como root'
[ -x "$AQUI/olimpobase" ] || falla "falta el binario en $AQUI"
[ -x "$AQUI/deno" ] || falla "falta deno en $AQUI"
if [ -n "$URL" ]; then
  [[ "$URL" =~ ^https?://[A-Za-z0-9.-]+(:[0-9]+)?$ ]] || falla 'la dirección debe ser https://dominio'
fi

paso 'Paquetes del sistema'
apt-get update -q
paquetes=(postgresql postgresql-contrib postgresql-17-pgvector ca-certificates curl openssl)
apt-get install -yq --no-install-recommends "${paquetes[@]}"

paso 'PostgreSQL'
PGV=$(find /etc/postgresql -mindepth 1 -maxdepth 1 -printf '%f\n' | sort -V | tail -1)
[ -n "$PGV" ] || falla 'no hay un clúster de PostgreSQL'
memoria_mb=$(awk '/MemTotal/ {print int($2/1024)}' /proc/meminfo)
if [ -r /sys/fs/cgroup/memory.max ] && [ "$(cat /sys/fs/cgroup/memory.max)" != max ]; then
  memoria_mb=$(($(cat /sys/fs/cgroup/memory.max) / 1048576))
fi
compartida=$((memoria_mb / 4)); [ "$compartida" -gt 4096 ] && compartida=4096
nueva=$(mktemp)
cat > "$nueva" <<CONF
# Gestionado por el instalador de Olimpobase.
listen_addresses = 'localhost'
password_encryption = 'scram-sha-256'
wal_level = logical
max_replication_slots = 10
max_wal_senders = 10
# Un suscriptor caído nunca puede llenar el disco.
max_slot_wal_keep_size = 1GB
shared_buffers = ${compartida}MB
shared_preload_libraries = 'pg_stat_statements'
CONF
destino="/etc/postgresql/$PGV/main/conf.d/olimpobase.conf"
if ! cmp -s "$nueva" "$destino"; then
  install -m 0644 "$nueva" "$destino"
  systemctl restart "postgresql@$PGV-main"
fi
rm -f "$nueva"
systemctl enable -q --now postgresql
for _ in $(seq 30); do pg_isready -q -h /var/run/postgresql && break; sleep 1; done
como_pg() { runuser -u postgres -- psql -X -q -v ON_ERROR_STOP=1 "$@"; }

paso 'Usuario, carpetas y secretos'
id olimpobase >/dev/null 2>&1 || useradd --system --home-dir "$DATOS" --shell /usr/sbin/nologin olimpobase
install -d -m 0750 -o olimpobase -g olimpobase "$DATOS" "$DATOS/storage"
install -d -m 0750 -o root -g olimpobase /etc/olimpobase
install -d -m 0700 /var/backups/olimpobase

ip_local=$(hostname -I 2>/dev/null | awk '{print $1}')
if [ ! -f "$ENV_FILE" ]; then
  publica="${URL:-http://${ip_local:-127.0.0.1}:8080}"
  confiar=false; [ -n "$URL" ] && confiar=true
  (
    umask 077
    cat > "$ENV_FILE.tmp" <<CONF
OB_DATABASE_URL="host=127.0.0.1 port=5432 user=authenticator password=$(openssl rand -hex 24) dbname=olimpobase"
OB_ADMIN_DATABASE_URL="host=127.0.0.1 port=5432 user=postgres password=$(openssl rand -hex 24) dbname=olimpobase"
OB_JWT_SECRET=$(openssl rand -hex 32)
OB_BIND_ADDR=0.0.0.0:8080
OB_EXTERNAL_URL=$publica
OB_SITE_URL=$publica
OB_CORS_ORIGINS=*
OB_TRUST_PROXY_HEADERS=$confiar
OB_STORAGE_DIR=$DATOS/storage
OB_SQL_API_ENABLED=true
OB_DENO=/usr/local/bin/olimpobase-deno
OB_FUNCTIONS_DIR=$DATOS/functions
OB_PANEL_USER=admin
OB_PANEL_PASSWORD=$(openssl rand -hex 16)
CONF
    mv "$ENV_FILE.tmp" "$ENV_FILE"
  )
elif [ -n "$URL" ]; then
  # Los sitios propios que ya se hayan configurado no se tocan.
  anterior=$(sed -n 's/^OB_EXTERNAL_URL=//p' "$ENV_FILE")
  sed -i "s|^OB_EXTERNAL_URL=.*|OB_EXTERNAL_URL=$URL|; s|^OB_SITE_URL=$anterior\$|OB_SITE_URL=$URL|; s|^OB_TRUST_PROXY_HEADERS=.*|OB_TRUST_PROXY_HEADERS=true|" "$ENV_FILE"
fi
chown root:root "$ENV_FILE"; chmod 0600 "$ENV_FILE"

paso 'Base de datos'
[ "$(como_pg -Atc "select 1 from pg_database where datname='olimpobase'")" = 1 ] ||
  runuser -u postgres -- createdb -E UTF8 -T template0 olimpobase
clave_de() { sed -n "s/^$1=.*password=\([0-9a-f]*\).*/\1/p" "$ENV_FILE"; }
# Las claves viajan por la entrada estándar, nunca como argumento.
como_pg <<SQL
do \$\$ begin
  if not exists (select 1 from pg_roles where rolname = 'authenticator') then
    create role authenticator login noinherit;
  end if;
end \$\$;
set log_statement = 'none';
alter role authenticator password '$(clave_de OB_DATABASE_URL)';
alter role postgres password '$(clave_de OB_ADMIN_DATABASE_URL)';
SQL

paso 'Binario y servicio'
if [ -x /usr/local/bin/olimpobase ] && ! cmp -s "$AQUI/olimpobase" /usr/local/bin/olimpobase; then
  /usr/local/sbin/olimpobase-ctl respaldar
  cp -p /usr/local/bin/olimpobase /usr/local/bin/olimpobase.anterior
fi
install -m 0755 "$AQUI/olimpobase" /usr/local/bin/olimpobase.nuevo
mv /usr/local/bin/olimpobase.nuevo /usr/local/bin/olimpobase
# Ejecuta el código de las funciones.
install -m 0755 "$AQUI/deno" /usr/local/bin/olimpobase-deno
install -m 0755 "$AQUI/olimpobase-ctl" /usr/local/sbin/olimpobase-ctl
install -m 0644 "$AQUI"/olimpobase.service "$AQUI"/olimpobase-respaldo.service "$AQUI"/olimpobase-respaldo.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable -q olimpobase olimpobase-respaldo.timer
systemctl start olimpobase-respaldo.timer
if ! systemctl restart olimpobase || ! olimpobase-ctl esperar; then
  journalctl -u olimpobase -n 20 --no-pager >&2
  if [ -x /usr/local/bin/olimpobase.anterior ]; then
    cp -p /usr/local/bin/olimpobase.anterior /usr/local/bin/olimpobase
    systemctl restart olimpobase && olimpobase-ctl esperar && falla 'la versión nueva no arrancó; se restauró la anterior'
  fi
  falla 'el servicio no arrancó'
fi
# Estadísticas de consultas que muestra el panel.
como_pg -d olimpobase -c 'create extension if not exists pg_stat_statements with schema extensions'

paso 'Listo'
olimpobase-ctl estado
