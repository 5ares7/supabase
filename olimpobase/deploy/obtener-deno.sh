#!/usr/bin/env bash
# Descarga la versión fijada de Deno, comprueba su huella e imprime su ruta.
#   deploy/obtener-deno.sh <carpeta>
set -euo pipefail
DENO_VERSION=2.9.9
DENO_SHA512='sha512-4nHu+o07n/pof1W6x1gdZXkZ2r+5P1XOaNWxDS5hzUppR2CBA5pLby8qm7d8e/+XsJrwNJwJRhINia6OFeKHXg=='

destino="${1:?falta la carpeta}"
mkdir -p "$destino"
curl -fsSL --retry 3 -o "$destino/deno.tgz" \
  "https://registry.npmjs.org/@deno/linux-x64-glibc/-/linux-x64-glibc-$DENO_VERSION.tgz"
obtenido="sha512-$(openssl dgst -sha512 -binary "$destino/deno.tgz" | base64 -w0)"
[ "$obtenido" = "$DENO_SHA512" ] || { echo 'la huella de Deno no coincide' >&2; exit 1; }
tar -C "$destino" --strip-components=1 -xzf "$destino/deno.tgz" package/deno
rm "$destino/deno.tgz"
chmod 0755 "$destino/deno"
echo "$(cd "$destino" && pwd)/deno"
