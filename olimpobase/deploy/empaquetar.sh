#!/usr/bin/env bash
# Construye el paquete que se publica: panel, servidor, Deno e instalador.
#   ./deploy/empaquetar.sh [carpeta de salida]
# Necesita Rust, Node 22 y curl. Con OMITIR_COMPILAR=1 usa el binario existente.
set -euo pipefail
umask 022
cd "$(dirname "${BASH_SOURCE[0]}")/.."

DENO_VERSION=2.9.9
DENO_SHA512='sha512-4nHu+o07n/pof1W6x1gdZXkZ2r+5P1XOaNWxDS5hzUppR2CBA5pLby8qm7d8e/+XsJrwNJwJRhINia6OFeKHXg=='
SALIDA="$(mkdir -p "${1:-dist}" && cd "${1:-dist}" && pwd)"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' server/Cargo.toml | head -1)
[ -n "$VERSION" ] || { echo 'no se encontró la versión' >&2; exit 1; }

if [ "${OMITIR_COMPILAR:-0}" != 1 ]; then
  (cd panel && npm ci --no-audit --no-fund && npm run build)
  cargo build --release --locked
fi
[ -f panel/dist/index.html ] || { echo 'falta construir el panel' >&2; exit 1; }

temporal=$(mktemp -d)
trap 'rm -rf "$temporal"' EXIT
curl -fsSL --retry 3 -o "$temporal/deno.tgz" \
  "https://registry.npmjs.org/@deno/linux-x64-glibc/-/linux-x64-glibc-$DENO_VERSION.tgz"
obtenido="sha512-$(openssl dgst -sha512 -binary "$temporal/deno.tgz" | base64 -w0)"
[ "$obtenido" = "$DENO_SHA512" ] || { echo 'la huella de Deno no coincide' >&2; exit 1; }

nombre="olimpobase-$VERSION-linux-x86_64"
paquete="$temporal/$nombre"
mkdir "$paquete"
tar -C "$temporal" -xzf "$temporal/deno.tgz" package/deno
install -m 0755 "$temporal/package/deno" "$paquete/deno"
install -m 0755 "${CARGO_TARGET_DIR:-target}/release/olimpobase" deploy/instalar.sh deploy/olimpobase-ctl "$paquete/"
install -m 0644 deploy/*.service deploy/*.timer MANUAL.md "$paquete/"
tar -C "$temporal" --owner=0 --group=0 -czf "$SALIDA/$nombre.tar.gz" "$nombre"
install -m 0755 deploy/crear-ct.sh "$SALIDA/crear-ct.sh"
(cd "$SALIDA" && sha256sum "$nombre.tar.gz" crear-ct.sh > SHA256SUMS && cat SHA256SUMS)
