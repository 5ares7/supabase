# Manual de procedimientos y recursos — Olimpobase

Guía operativa: cómo levantar el entorno, probar, configurar, desplegar y mantener Olimpobase.
La arquitectura y las decisiones están en [`BLUEPRINT.md`](BLUEPRINT.md); los errores encontrados y
sus causas, en [`LECCIONES.md`](LECCIONES.md).

## 1. Recursos

| Recurso | Ubicación | Uso |
| --- | --- | --- |
| Código del servidor | `server/src/` | Ver mapa de módulos abajo |
| Bootstrap de la base | `db/bootstrap.sql` | Roles y funciones `auth.*`; idempotente |
| Fixtures de prueba | `server/tests/fixtures.sql` | Tablas `todos` (RLS) y `notes` (pública) |
| Tests de integración | `server/tests/rest_api.rs` | API completa contra Postgres real |
| Postgres local | `scripts/dev-db.sh` | Inicia un clúster desechable en el puerto 54329 |
| Variables de entorno | `.env.example` | Plantilla; el `.env` real nunca se versiona |
| CI | `../.github/workflows/olimpobase.yml` | fmt + clippy + tests con Postgres 16 |

Mapa de módulos:

| Módulo | Responsabilidad |
| --- | --- |
| `config.rs` | Lee y valida variables `OB_*` |
| `error.rs` | Errores de la API y traducción de SQLSTATE a HTTP |
| `sql.rs` | Citado de identificadores |
| `schema.rs` | Cache de tablas, vistas y columnas del esquema expuesto |
| `query.rs` | Gramática de `select`, filtros, `order`, `limit`, `offset` → SQL parametrizado |
| `auth.rs` | Verificación de JWT, roles permitidos, emisión de tokens |
| `db.rs` | Transacción por petición con rol, claims y timeout locales |
| `ratelimit.rs` | Token bucket por IP |
| `api.rs` | Handlers HTTP |
| `lib.rs` | Estado compartido y router con middleware |
| `main.rs` | CLI: `serve` y `token` |

## 2. Requisitos

- Rust ≥ 1.88 (`rustup update stable`).
- PostgreSQL ≥ 14 con binarios `initdb`, `pg_ctl`, `psql`.

## 3. Entorno local paso a paso

```bash
cd olimpobase

# 1. Postgres desechable. Imprime la variable OB_TEST_ADMIN_URL a exportar.
eval "$(scripts/dev-db.sh start)"

# 2. Base de desarrollo con roles y tablas de ejemplo.
psql -h /tmp -p 54329 -U postgres -c "create database olimpobase_dev"
psql -h /tmp -p 54329 -U postgres -d olimpobase_dev -v ON_ERROR_STOP=1 \
  -f db/bootstrap.sql -f server/tests/fixtures.sql
PW=$(openssl rand -hex 24)
psql -h /tmp -p 54329 -U postgres -c "alter role authenticator password '$PW'"

# 3. Archivo .env (ignorado por git). Los valores con espacios van entre comillas.
cp .env.example .env
#   OB_DATABASE_URL="host=127.0.0.1 port=54329 user=authenticator password=<PW> dbname=olimpobase_dev"
#   OB_JWT_SECRET=<salida de: openssl rand -base64 48>
chmod 600 .env

# 4. Arrancar.
cargo run --release -- serve
```

## 4. Uso de la API

```bash
set -a; . ./.env; set +a
ANON=$(cargo run -q --release -- token --role anon --days 365)
USER=$(cargo run -q --release -- token --role authenticated \
        --sub 11111111-2222-4333-8444-555555555555 --days 1)

curl -s localhost:8080/rest/v1/notes?select=slug -H "apikey: $ANON"
curl -s -X POST 'localhost:8080/rest/v1/todos?select=id,title' \
     -H "authorization: Bearer $USER" -H 'content-type: application/json' \
     -d '{"title":"comprar pan"}'
curl -s 'localhost:8080/rest/v1/todos?done=is.false&order=id.desc&limit=10' \
     -H "authorization: Bearer $USER" -H 'prefer: count=exact' -i
curl -s -X PATCH 'localhost:8080/rest/v1/todos?id=eq.1' \
     -H "authorization: Bearer $USER" -H 'content-type: application/json' -d '{"done":true}'
curl -s -X DELETE 'localhost:8080/rest/v1/todos?id=eq.1' -H "authorization: Bearer $USER"
```

## 5. Exponer una tabla nueva

1. Crear la tabla con una migración (como superusuario o dueño del esquema).
2. Si guarda datos por usuario: `enable row level security` y políticas con `auth.uid()`.
3. `GRANT` solo lo necesario a `anon` / `authenticated` / `service_role`. Sin grant, la API
   responde 403.
4. Recargar el cache: `curl -X POST localhost:8080/admin/schema/reload -H "apikey: $SERVICE"`.

## 6. Pruebas

```bash
eval "$(scripts/dev-db.sh start)"      # define OB_TEST_ADMIN_URL
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                             # unitarios + integración
```

Los tests de integración crean y borran la base `olimpobase_test`. Si `OB_TEST_ADMIN_URL` no está
definida, fallan con un mensaje explícito en lugar de saltarse.

## 7. Configuración

Todas las variables están en `.env.example` con su valor por defecto. Las críticas:

| Variable | Obligatoria | Nota |
| --- | --- | --- |
| `OB_DATABASE_URL` | sí | Debe autenticar como `authenticator` |
| `OB_JWT_SECRET` | sí | ≥ 32 bytes; rotarlo invalida todos los tokens |
| `OB_CORS_ORIGINS` | no | Vacío = sin acceso cross-origin |
| `OB_TRUST_PROXY_HEADERS` | no | Activar solo detrás de un proxy propio; si no, cualquiera falsea su IP |

## 8. Despliegue

1. `cargo build --release`.
2. Aplicar `db/bootstrap.sql` y las migraciones.
3. Fijar la contraseña de `authenticator` desde el gestor de secretos.
4. Definir las variables `OB_*` en el servicio (systemd `EnvironmentFile` con permisos `600`, o
   secretos del orquestador).
5. Arrancar `olimpobase serve` detrás de un proxy TLS; sondas en `/health` y `/ready`.
6. Emitir la llave `anon` (pública, va en el cliente) y la `service_role` (privada, solo backend).

## 9. Rotación de secretos

- **JWT:** cambiar `OB_JWT_SECRET`, reiniciar, reemitir llaves `anon`/`service_role` y forzar nuevo
  login. No hay periodo de gracia en la fase 1.
- **Contraseña de `authenticator`:** `alter role authenticator password '...'`, actualizar
  `OB_DATABASE_URL`, reiniciar.

## 10. Solución de problemas

| Síntoma | Causa probable | Acción |
| --- | --- | --- |
| `could not parse .env file` | Valor con espacios sin comillas | Encerrar el valor entre comillas dobles |
| `missing required environment variable` | Variable sin definir | Revisar `.env` o el entorno del servicio |
| 401 `token role is not allowed` | Claim `role` distinto de los tres permitidos | Emitir el token con `olimpobase token` |
| 403 `42501` | Falta `GRANT` o la política RLS bloquea | Revisar grants y políticas |
| 404 en una tabla recién creada | Cache de esquema sin recargar | `POST /admin/schema/reload` |
| 504 | Consulta más lenta que `OB_STATEMENT_TIMEOUT_MS` | Añadir índices o acotar filtros |

## 11. Convenciones de desarrollo

- Ningún identificador entra al SQL sin pasar por `SchemaCache` y `quote_ident`; ningún valor se
  concatena: siempre parámetro.
- Cada cambio de comportamiento lleva test de integración contra Postgres real.
- `cargo fmt`, `clippy -D warnings` y `cargo test` en verde antes de cada commit.
- Cada error encontrado se documenta en `LECCIONES.md` con causa raíz y regla nueva.
- Secretos jamás en código, commits, tests de producción ni documentación.
