#!/usr/bin/env bash
# Crea (o actualiza) el contenedor LXC de Olimpobase en un nodo Proxmox.
#
#   ./crear-ct.sh --paquete olimpobase-linux-x86_64.tar.gz [opciones]
#
#   --url URL          dirección pública (https://dominio), si se va a publicar
#   --almacen NOMBRE   almacenamiento del disco (por defecto local-zfs)
#   --id N             número del contenedor (por defecto, el siguiente libre)
#   --replica NODO     replica el disco cada 30 minutos a ese nodo (requiere ZFS)
#   --simular          mostrar lo que haría, sin cambiar nada
#
# Solo crea y usa su propio contenedor, identificado por el nombre
# "olimpobase". No modifica ningún otro ni la red del nodo.
set -euo pipefail
umask 022

NOMBRE=olimpobase
RESERVADOS=' 100 103 117 306 '
PAQUETE='' URL='' ALMACEN=local-zfs CTID='' REPLICA='' SIMULAR=0
EXTRA=()
while [ $# -gt 0 ]; do
  case "$1" in
    --paquete) PAQUETE="${2:?}"; shift 2 ;;
    --url) URL="${2:?}"; shift 2 ;;
    --almacen) ALMACEN="${2:?}"; shift 2 ;;
    --id) CTID="${2:?}"; shift 2 ;;
    --replica) REPLICA="${2:?}"; shift 2 ;;
    --simular) SIMULAR=1; shift ;;
    *) echo "opción desconocida: $1" >&2; exit 2 ;;
  esac
done

falla() { echo "ERROR: $*" >&2; exit 1; }
paso() { printf '\n==> %s\n' "$*"; }
hacer() { if [ "$SIMULAR" = 1 ]; then printf '  [simulado] %s\n' "$*"; else "$@"; fi; }

[ "$(id -u)" = 0 ] || falla 'hay que ejecutarlo como root en el nodo'
command -v pct >/dev/null || falla 'esto no es un nodo Proxmox'
[ -f "$PAQUETE" ] || falla 'falta --paquete con el archivo publicado'
[ -z "$URL" ] || EXTRA+=(--url "$URL")
nodo=$(hostname -s)

paso "Comprobaciones en $nodo"
pvesh get /cluster/status --output-format json |
  perl -MJSON -0ne 'my ($c) = grep { $_->{type} eq "cluster" } @{decode_json($_)}; exit(!$c || $c->{quorate} ? 0 : 1)' ||
  falla 'el clúster no tiene quórum'
existente=$(pvesh get /cluster/resources --type vm --output-format json |
  NOMBRE="$NOMBRE" perl -MJSON -0ne 'print join "\n", map { "$_->{vmid} $_->{node}" } grep { ($_->{name} // "") eq $ENV{NOMBRE} } @{decode_json($_)}')
[ "$(printf '%s' "$existente" | grep -c .)" -le 1 ] || falla "hay más de un contenedor llamado $NOMBRE"

if [ -n "$existente" ]; then
  read -r CTID donde <<< "$existente"
  [ "$donde" = "$nodo" ] || falla "el contenedor $CTID ya existe en $donde: ejecútelo allí"
  echo "el contenedor $CTID ya existe: se actualiza"
else
  CTID="${CTID:-$(pvesh get /cluster/nextid)}"
fi
[[ "$CTID" =~ ^[0-9]+$ ]] || falla "número no válido: $CTID"
[[ "$RESERVADOS" != *" $CTID "* ]] || falla "el contenedor $CTID está reservado"

if [ -z "$existente" ]; then
  pvesm status --storage "$ALMACEN" 2>/dev/null | awk 'NR==2 {exit $3 != "active"}' ||
    falla "el almacenamiento $ALMACEN no está activo en este nodo"
  plantilla=$(pveam list local | awk '/debian-13-standard/ {print $1}' | sort -V | tail -1)
  if [ -z "$plantilla" ]; then
    paso 'Descargando la plantilla de Debian 13'
    archivo=$(pveam available --section system | awk '/debian-13-standard/ {print $2}' | sort -V | tail -1)
    [ -n "$archivo" ] || falla 'no hay plantilla de Debian 13 disponible'
    hacer pveam download local "$archivo"
    plantilla="local:vztmpl/$archivo"
  fi
  paso "Creando el contenedor $CTID"
  hacer pct create "$CTID" "$plantilla" --hostname "$NOMBRE" --unprivileged 1 \
    --features nesting=1 --cores 2 --memory 4096 --swap 512 \
    --rootfs "$ALMACEN:32" --net0 name=eth0,bridge=vmbr0,ip=dhcp --onboot 1 \
    --description 'Olimpobase: datos, usuarios, archivos y tiempo real. Manual en el repositorio.'
else
  if [ "$(pct status "$CTID" | awk '{print $2}')" = running ]; then
    paso 'Punto de retorno'
    hacer pct snapshot "$CTID" "antes-$(date +%Y%m%d-%H%M%S)"
  fi
fi

[ "$SIMULAR" = 1 ] || [ "$(pct status "$CTID" | awk '{print $2}')" = running ] || pct start "$CTID"
if [ "$SIMULAR" = 0 ]; then
  paso 'Esperando la red'
  for i in $(seq 60); do
    pct exec "$CTID" -- getent hosts deb.debian.org >/dev/null 2>&1 && break
    [ "$i" -lt 60 ] || falla 'el contenedor no tiene red o DNS'
    sleep 1
  done
fi

paso 'Instalando dentro del contenedor'
hacer pct exec "$CTID" -- rm -rf /root/olimpobase-paquete
hacer pct exec "$CTID" -- mkdir -p /root/olimpobase-paquete
hacer pct push "$CTID" "$PAQUETE" /root/olimpobase-paquete/paquete.tar.gz
hacer pct exec "$CTID" -- tar -C /root/olimpobase-paquete --strip-components=1 -xzf /root/olimpobase-paquete/paquete.tar.gz
hacer pct exec "$CTID" -- /root/olimpobase-paquete/instalar.sh "${EXTRA[@]}"
hacer pct exec "$CTID" -- rm -rf /root/olimpobase-paquete

# La versión nueva ya responde: bastan los tres últimos puntos de retorno propios.
if [ -n "$existente" ]; then
  viejos=$(pct listsnapshot "$CTID" | sed -nE 's/.*(antes-[0-9]{8}-[0-9]{6}).*/\1/p' | sort -u | head -n -3)
  for punto in $viejos; do hacer pct delsnapshot "$CTID" "$punto"; done
fi

if [ -n "$REPLICA" ]; then
  replicas=$(pvesr list | awk '{print $1}')
  if grep -qx "$CTID-0" <<< "$replicas"; then
    echo "la réplica $CTID-0 ya existe"
  else
    paso "Réplica hacia $REPLICA"
    hacer pvesr create-local-job "$CTID-0" "$REPLICA" --schedule '*/30'
  fi
fi

[ "$SIMULAR" = 0 ] || exit 0
ip=$(pct exec "$CTID" -- hostname -I | awk '{print $1}')
paso 'Verificación desde el nodo'
curl -fsS -m 10 "http://$ip:8080/ready" >/dev/null || falla "el contenedor no responde en http://$ip:8080"
printf 'Olimpobase responde en http://%s:8080 (contenedor %s)\n' "$ip" "$CTID"
printf 'Credenciales: pct exec %s -- olimpobase-ctl credenciales\n' "$CTID"
