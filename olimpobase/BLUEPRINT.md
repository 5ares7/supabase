# BLUEPRINT — Olimpobase

Plataforma backend sobre Postgres escrita en Rust: API REST autogenerada, autenticación con JWT,
Row Level Security, realtime y storage, empaquetados en **un solo binario**.

Este documento es autosuficiente: describe qué se construye, cómo encaja cada pieza, qué controles
de seguridad son obligatorios y en qué orden se construye, con un criterio de aceptación verificable
por paso.

---

## 1. Visión

Ofrecer las capacidades centrales de un backend-as-a-service (datos, auth, realtime, storage) con:

| Objetivo | Cómo se mide |
| --- | --- |
| Un binario en lugar de una docena de servicios | `olimpobase serve` levanta todo; solo depende de Postgres (y de un bucket S3 cuando se active storage) |
| Seguridad por defecto | Ninguna tabla queda expuesta sin `GRANT` explícito; toda petición exige JWT; sin escrituras masivas sin filtro |
| Rendimiento | El JSON lo arma Postgres (`json_agg`); el servidor no deserializa filas. Objetivo: p99 < 20 ms en lecturas simples con pool caliente |
| Operación simple | Configuración solo por variables de entorno; arranque idempotente (`db/bootstrap.sql`) |

## 2. Alcance

**v1 (este PR, fase 1):** núcleo HTTP, API REST sobre un esquema, JWT → roles de Postgres, RLS,
rate limiting, límites de cuerpo y de tiempo, health/readiness, recarga del cache de esquema,
CLI para emitir tokens.

**Fases siguientes:** servicio de auth (registro, login, refresh), RPC (`/rest/v1/rpc/{fn}`),
realtime por WebSocket, storage S3, OpenAPI, embebido de relaciones.

**Fuera de alcance:** panel web tipo Studio, multi-tenant con varios Postgres por proceso,
edge functions.

## 3. Stack

Versiones verificadas contra crates.io el 2026-12-16. Fijadas en `server/Cargo.toml` y `Cargo.lock`.

| Pieza | Elección | Versión | Por qué |
| --- | --- | --- | --- |
| Lenguaje | Rust, edición 2024 | MSRV 1.88 | Seguridad de memoria, binario único, `let`-chains |
| HTTP | axum | 0.8.9 | Ecosistema tower, extractores tipados |
| Runtime | tokio | 1.54.2 | Estándar de facto |
| Driver Postgres | tokio-postgres | 0.7.19 | Consultas dinámicas con parámetros, sin macros de compilación |
| Pool | deadpool-postgres | 0.15.0 | Pool async simple y probado |
| JWT | jsonwebtoken (backend `rust_crypto`) | 12.0.0 | HS256 hoy; RS256/ES256 disponibles para auth futuro |
| Middleware | tower-http | 0.7.1 | CORS, límite de cuerpo, timeout, request-id, catch-panic, trazas |
| Rate limiting | governor | 0.10.4 | Token bucket por IP sin dependencias externas |
| Logs | tracing + tracing-subscriber | 0.1.45 / 0.3.24 | Logs estructurados con filtro por entorno |
| Base de datos | PostgreSQL | 14+ (probado en 16) | RLS, `json_populate_recordset`, roles |

## 4. Arquitectura

```
cliente ──HTTP──▶ olimpobase (axum)
                   ├─ request-id · trazas · headers sensibles ocultos
                   ├─ catch-panic · CORS · timeout · límite de cuerpo
                   ├─ rate limit por IP (solo /rest y /admin)
                   ├─ JwtVerifier ── role ∈ {anon, authenticated, service_role}
                   ├─ SchemaCache ── valida tabla/columnas y da el tipo de cada columna
                   ├─ QuerySpec ──── query string → SQL con parámetros ($n::text::<tipo>)
                   └─ db::begin ──── BEGIN; set_config(role, claims, statement_timeout) local
                                        │
                                        ▼
                                  PostgreSQL (conexión como `authenticator`)
                                  RLS evalúa auth.uid() / auth.role() / auth.jwt()
```

Módulos (`server/src`): `config`, `error`, `sql`, `schema`, `query`, `auth`, `db`, `ratelimit`,
`api`, `lib` (estado y router), `main` (CLI: `serve`, `token`).

## 5. Modelo de datos y roles

`db/bootstrap.sql` (idempotente) crea:

| Rol | Login | Propósito |
| --- | --- | --- |
| `authenticator` | sí, `NOINHERIT` | Único usuario del pool. Sin privilegios propios; cambia de rol por petición |
| `anon` | no | Peticiones con la llave pública |
| `authenticated` | no | Usuario con sesión |
| `service_role` | no, `BYPASSRLS` | Backend de confianza |

Funciones para políticas: `auth.jwt()` (claims como `jsonb`), `auth.uid()` (`sub` como `uuid`, o
`NULL` si no es un uuid válido), `auth.role()`. Se revoca `CREATE` en `public` a `PUBLIC`.

Patrón de tabla recomendado:

```sql
create table public.todos (
  id bigint generated always as identity primary key,
  owner uuid not null default auth.uid(),
  title text not null
);
alter table public.todos enable row level security;
create policy todos_owner on public.todos for all to authenticated
  using (owner = auth.uid()) with check (owner = auth.uid());
grant select, insert, update, delete on public.todos to authenticated;
```

## 6. API REST

Base: `/rest/v1/{relación}` sobre el esquema `OB_DB_SCHEMA` (por defecto `public`).

| Método | Efecto | Reglas |
| --- | --- | --- |
| `GET` | Lee filas | Transacción `READ ONLY`; `limit` acotado por `OB_MAX_ROWS` |
| `POST` | Inserta un objeto o un arreglo de objetos | 201; no admite filtros |
| `PATCH` | Actualiza con un objeto | Exige ≥ 1 filtro |
| `DELETE` | Borra | Exige ≥ 1 filtro |

Query string:

| Parámetro | Ejemplo |
| --- | --- |
| `select` | `select=id,title` (también define el `RETURNING` de escrituras) |
| filtro | `priority=gte.3`, `title=ilike.*leche*`, `id=in.(1,2,3)`, `done=is.null`, `priority=not.eq.5` |
| `order` | `order=priority.desc.nullslast,id` |
| `limit` / `offset` | `limit=20&offset=40` |

Operadores: `eq neq gt gte lt lte like ilike in is`, con prefijo `not.` opcional. `*` equivale a
`%` en `like`/`ilike`.

Cabeceras: `Authorization: Bearer <jwt>` o `apikey: <jwt>`; `Prefer: return=minimal`
(sin cuerpo), `Prefer: count=exact` (total en `Content-Range: 0-9/42`).

Otras rutas: `GET /health`, `GET /ready` (hace `select 1`), `POST /admin/schema/reload`
(solo `service_role`).

Formato de error, siempre JSON: `{"code": "...", "message": "..."}`. Códigos propios `OB4xx/OB5xx`;
errores de Postgres con su SQLSTATE (`42501`, `23505`, `22P02`, ...).

## 7. Autenticación

- Toda petición a `/rest` y `/admin` exige un JWT HS256 firmado con `OB_JWT_SECRET` (≥ 32 bytes,
  validado al arrancar). Sin token → 401.
- Se valida firma, algoritmo (solo HS256; `alg: none` rechazado), `exp` obligatorio con 30 s de
  margen y, si se configura, `aud`.
- El claim `role` debe ser exactamente `anon`, `authenticated` o `service_role`. Cualquier otro
  valor (por ejemplo `postgres`) → 401: un token nunca puede elegir un rol arbitrario.
- `olimpobase token --role anon --days 365` emite la llave pública; `--role service_role` la de
  backend. **Fase 2** añade `/auth/v1` (registro, login con Argon2id, refresh tokens rotativos,
  revocación) sin cambiar este contrato.

## 8. Autorización

1. **Privilegios SQL** (`GRANT`): sin grant, el rol recibe 403 (`42501`).
2. **RLS**: las políticas filtran filas usando los claims de la transacción.
3. **Aplicación**: escrituras sin filtro rechazadas; columnas y tablas validadas contra el cache;
   recarga de esquema solo para `service_role`.

Los ajustes `role`, `request.jwt.claims` y `statement_timeout` se aplican con
`set_config(..., true)`: viven solo dentro de la transacción de la petición y no se filtran a la
siguiente petición que reutilice la conexión.

## 9. Protección de endpoints

| Control | Valor por defecto | Variable |
| --- | --- | --- |
| Rate limit por IP (token bucket) | 50/s, ráfaga 100 → 429 + `Retry-After` | `OB_RATE_LIMIT_PER_SECOND`, `OB_RATE_LIMIT_BURST` |
| IP real tras proxy | desactivado | `OB_TRUST_PROXY_HEADERS` |
| Tamaño máximo de cuerpo | 1 MiB → 413 | `OB_BODY_LIMIT_BYTES` |
| Timeout de petición | 15 s → 504 | `OB_REQUEST_TIMEOUT_MS` |
| Timeout de sentencia SQL | 8 s → 504 | `OB_STATEMENT_TIMEOUT_MS` |
| Filas máximas por lectura | 1000 | `OB_MAX_ROWS` |
| CORS | ningún origen permitido | `OB_CORS_ORIGINS` |
| Pánicos | capturados → 500 genérico | — |

Inyección SQL: los identificadores solo llegan al SQL después de validarse contra el catálogo y se
citan con `quote_ident`; los tipos salen de `format_type` del catálogo; todos los valores viajan
como parámetros. Los límites `limit`/`offset` se parsean como enteros.

## 10. Datos sensibles y secretos

- Secretos solo por entorno o `.env` local (ignorado por git, permisos `600`). `.env.example`
  documenta las variables sin valores reales.
- La contraseña de `authenticator` no está en ningún archivo del repo; se fija con
  `alter role ... password` desde el gestor de secretos.
- `Authorization` y `apikey` se marcan como cabeceras sensibles: no aparecen en las trazas.
- Los errores de Postgres devuelven `code` y `message`, nunca `DETAIL` (que puede contener valores
  de filas, por ejemplo `Key (email)=(...)`). El detalle completo solo va a logs en nivel `debug`.
- Un `.env` mal formado detiene el arranque con un error explícito (ver `LECCIONES.md`).

## 11. Realtime (fase 3)

- Replicación lógica con `pgoutput` sobre una publicación `olimpobase_realtime`.
- Endpoint `GET /realtime/v1` (WebSocket). El cliente se suscribe a `tabla` + filtro (misma
  gramática que REST).
- Autorización por evento: antes de entregar un cambio, se comprueba visibilidad ejecutando
  `select 1 from tabla where pk = $1` en una transacción con el rol y claims del suscriptor
  (RLS real, sin reimplementar políticas). Lotes por tabla para no hacer una consulta por evento y
  por cliente.
- Límites: suscripciones por conexión, mensajes por segundo, tamaño de cola por cliente
  (desconexión si se llena).

## 12. Storage (fase 4)

- Backend S3-compatible (crate `object_store`) configurado por entorno.
- Metadatos en `storage.buckets` y `storage.objects` con RLS; la API consulta esos metadatos como
  el rol de la petición antes de tocar el bucket.
- URLs firmadas con HMAC-SHA256 y expiración; validación de tipo MIME y tamaño máximo por bucket;
  nombres de objeto normalizados (sin `..`, sin rutas absolutas).

## 13. Observabilidad

- Logs estructurados (`OB_LOG`, sintaxis `EnvFilter`), con `x-request-id` propagado en la
  respuesta.
- `/health` (proceso vivo) y `/ready` (Postgres responde) para orquestadores.
- Fase 5: métricas Prometheus en un puerto aparte (latencia por ruta, errores por código, uso del
  pool, rechazos por rate limit).

## 14. Despliegue

- Binario: `cargo build --release` → `target/release/olimpobase`.
- Pasos de despliegue: aplicar `db/bootstrap.sql` y las migraciones de la aplicación como
  superusuario, fijar la contraseña de `authenticator`, arrancar `olimpobase serve`, llamar a
  `POST /admin/schema/reload` tras cada migración.
- Detrás de un proxy TLS (Caddy, nginx). Olimpobase escucha en `127.0.0.1` por defecto.
- Fase 5: imagen de contenedor `distroless`, usuario no root.

## 15. Orden de construcción

Cada paso cabe en una sesión, tiene criterio en forma *CUANDO … EL SISTEMA DEBE …* y un comando
que sale con código 0. `OB_TEST_ADMIN_URL` viene de `scripts/dev-db.sh start`.

| # | Paso | Criterio de aceptación | Verificación | Estado |
| --- | --- | --- | --- | --- |
| 1 | Workspace, configuración y errores | CUANDO falta `OB_JWT_SECRET` o mide < 32 bytes EL SISTEMA DEBE negarse a arrancar | `cargo build` | ✅ |
| 2 | Bootstrap de roles y helpers `auth.*` | CUANDO se aplica dos veces EL SISTEMA DEBE terminar sin error | `psql -v ON_ERROR_STOP=1 -f db/bootstrap.sql` (dos veces) | ✅ |
| 3 | JWT → rol | CUANDO llega un token con `role=postgres`, `alg=none`, expirado o de otra firma EL SISTEMA DEBE responder 401 | `cargo test --lib auth` | ✅ |
| 4 | Cache de esquema y traductor de query | CUANDO un filtro trae una columna inexistente o un valor con `';drop` EL SISTEMA DEBE rechazarla o pasarlo como parámetro | `cargo test --lib query` | ✅ |
| 5 | Lecturas, inserciones, updates y deletes | CUANDO el usuario B consulta filas de A EL SISTEMA DEBE devolver `[]`, y CUANDO `PATCH`/`DELETE` no traen filtro EL SISTEMA DEBE responder 400 | `cargo test --test rest_api` | ✅ |
| 6 | Protección de endpoints | CUANDO se supera la ráfaga EL SISTEMA DEBE responder 429; CUANDO el cuerpo supera el límite, 413 | `cargo test --test rest_api rate_limit oversized` | ✅ |
| 7 | CI | CUANDO se abre un PR que toca `olimpobase/` EL SISTEMA DEBE correr fmt, clippy y tests contra Postgres | workflow `olimpobase` en verde | ✅ |
| 8 | RPC `POST /rest/v1/rpc/{fn}` | CUANDO se llama una función sin `EXECUTE` para el rol EL SISTEMA DEBE responder 403 | `cargo test --test rpc` | ⏳ |
| 9 | Auth: registro y login | CUANDO un usuario se registra y hace login EL SISTEMA DEBE emitir un JWT `authenticated` con `sub` = id del usuario; contraseñas con Argon2id | `cargo test --test auth_api` | ⏳ |
| 10 | Auth: refresh y revocación | CUANDO se reutiliza un refresh token ya rotado EL SISTEMA DEBE revocar toda la familia | `cargo test --test auth_refresh` | ⏳ |
| 11 | OpenAPI | CUANDO `service_role` pide `GET /rest/v1/` EL SISTEMA DEBE devolver un documento OpenAPI 3.1 válido | `cargo test --test openapi` | ⏳ |
| 12 | Embebido de relaciones por FK | CUANDO `select=*,author(name)` EL SISTEMA DEBE anidar el registro relacionado respetando RLS | `cargo test --test embed` | ⏳ |
| 13 | Realtime | CUANDO A inserta una fila visible solo para A EL SISTEMA DEBE entregarla a A y no a B | `cargo test --test realtime` | ⏳ |
| 14 | Storage | CUANDO se pide un objeto sin permiso en `storage.objects` EL SISTEMA DEBE responder 403 sin contactar el bucket | `cargo test --test storage` | ⏳ |
| 15 | Métricas e imagen de contenedor | CUANDO se consulta `/metrics` EL SISTEMA DEBE exponer latencias por ruta | `cargo test --test metrics && docker build .` | ⏳ |

## 16. Restricciones, riesgos y decisiones

| Decisión | Motivo | Alternativa descartada |
| --- | --- | --- |
| `tokio-postgres` en vez de `sqlx` | Las consultas son dinámicas (tabla y columnas en tiempo de ejecución); las macros de `sqlx` no aportan | `sqlx` |
| JSON armado por Postgres | Evita mapear cada tipo de Postgres a Rust y es más rápido | Serializar filas en Rust |
| Valores como `text` + cast al tipo del catálogo | Un único camino de parámetros para cualquier tipo, incluidos enums y dominios | `ToSql` por tipo |
| Token obligatorio también para `anon` | Igual que una llave de proyecto: permite rotarla y limitarla | Acceso anónimo sin llave |
| Escrituras masivas solo con filtro explícito | Un `PATCH` sin filtro es casi siempre un error | Permitirlo como PostgREST |

Riesgos conocidos:

- En inserciones por lote, una columna ausente en un objeto pero presente en otro queda en `NULL`,
  no en su `DEFAULT`. Mitigación: enviar objetos homogéneos; opción `missing=default` en el paso 8.
- El cache de esquema no se recarga solo. Mitigación: `POST /admin/schema/reload` tras migrar;
  fase 3 escuchará eventos DDL.
- El rate limit es por proceso; con varias réplicas, el límite efectivo se multiplica.
