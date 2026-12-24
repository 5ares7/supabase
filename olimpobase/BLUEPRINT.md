# BLUEPRINT — Olimpobase

Plataforma de datos propia, compatible con los clientes de Supabase, en **un solo servidor escrito
en Rust** sobre PostgreSQL. Este documento describe qué se construye, cómo encaja cada pieza, qué
controles de seguridad son obligatorios y qué queda fuera. La operación está en
[`MANUAL.md`](MANUAL.md).

## 1. Visión

| Objetivo | Cómo se comprueba |
| --- | --- |
| Usar las aplicaciones existentes sin cambiarlas | `compat/` ejecuta `@supabase/supabase-js` 2.104.1 contra el servidor |
| Un servicio en lugar de una docena de contenedores | Un binario, PostgreSQL y Deno para las funciones |
| Todo el código es propio | Panel, servicios y API de SQL no usan imágenes ni extensiones de terceros |
| Seguro sin configurar nada | Una tabla nueva no es visible hasta que se otorga permiso; todo secreto se genera al instalar |
| Operable por una persona | Instalar, actualizar, respaldar y restaurar son un comando cada uno |

## 2. Alcance

| Área del original | En Olimpobase | Módulo |
| --- | --- | --- |
| PostgREST | API REST: filtros, relaciones anidadas, RPC, OpenAPI | `rest/`, `schema/` |
| pg_graphql | GraphQL en `/graphql/v1` | `graphql/` |
| GoTrue | Correo y contraseña, enlaces, códigos, MFA, OAuth/OIDC, teléfono, administración | `identity/` |
| Storage | Depósitos, enlaces firmados, subida reanudable, S3, imágenes | `storage/` |
| Realtime | Mensajes, presencia y cambios de tablas filtrados por RLS | `realtime/` |
| Edge Functions | Funciones TypeScript en procesos Deno aislados | `functions/` |
| pg_cron, pg_net, pgmq, webhooks | Mismas funciones SQL, ejecutadas por el servidor | `automation/` |
| Vault | Secretos cifrados consultables desde SQL | `db/migrations/0008_vault.sql` |
| postgres-meta | API de SQL para administración, base del panel | `pgapi/` |
| Studio | **Olimpo**, panel propio en español | `panel/` |
| Logs y Advisors | Registro de peticiones y revisiones de seguridad y rendimiento | `logs.rs`, panel |

**Fuera de alcance**, por ser del servicio en la nube y no de la plataforma: facturación,
organizaciones, ramas de base de datos, réplicas de lectura administradas, almacenes analíticos y
vectoriales, y reenvío de registros a terceros. **No implementado:** SAML y WebAuthn salvo que la
sección 7 indique lo contrario, y un agrupador de conexiones externo (Supavisor); el servidor usa
su propio grupo de conexiones.

## 3. Stack

Las versiones exactas están en `Cargo.lock`, `panel/package-lock.json` y `compat/package-lock.json`.

| Pieza | Elección | Motivo |
| --- | --- | --- |
| Lenguaje | Rust 2024, MSRV 1.88 | Memoria segura y un solo binario |
| HTTP | axum 0.8, tower-http 0.7, tokio | Middleware componible y WebSocket |
| PostgreSQL | 17 en producción; se prueba también en 16 | Replicación lógica, RLS |
| Acceso a datos | tokio-postgres, deadpool | SQL dinámico siempre con parámetros |
| Criptografía | jsonwebtoken, argon2, aes-gcm, hkdf, hmac | Implementaciones en Rust mantenidas |
| Funciones | Deno 2.9.9, fijado por huella | Permisos por proceso |
| Panel | React 19, Vite 8, TypeScript 7, CodeMirror 6 | Se compila y viaja dentro del binario |
| Destino | Debian 13, systemd, LXC sin privilegios | Lo que ya opera el clúster |

## 4. Arquitectura

```
 aplicaciones (supabase-js, curl, S3)          administración (navegador)
                 │                                        │
                 ▼                                        ▼
┌──────────────────────────── olimpobase ───────────────────────────────┐
│ número de petición · trazas sin secretos · CORS · registro             │
│                                                                        │
│  límite por IP ─▶ /rest /graphql /auth /storage /realtime /functions    │
│                          │                   │            │            │
│  /panel (sesión) ────────┘ mismos servicios  │            ▼            │
│                                              │     proceso Deno por    │
│  tareas: cron · avisos · purgas · slot       │     función, sin        │
│          de replicación                      │     archivos ni entorno │
└──────────┬───────────────────────────────────┴─────────────────────────┘
           ▼ rol por transacción                       ▼
     PostgreSQL 17 (RLS, WAL lógico)          /var/lib/olimpobase
```

Cada petición abre una transacción, fija con `set_config(..., true)` el rol, los datos del token y
el tiempo máximo, y ejecuta una sola sentencia generada. PostgreSQL decide el acceso; el servidor
nunca filtra filas por su cuenta. El JSON lo arma PostgreSQL.

El panel no tiene privilegios especiales en el servidor: tras su propio acceso llama a los mismos
servicios, dentro del proceso, con un token `service_role` de 60 segundos que el navegador no ve.

## 5. Modelo de datos

| Esquema | Contenido | Quién llega |
| --- | --- | --- |
| `public` | Tablas del usuario | Según permisos y RLS |
| `auth` | Usuarios, identidades, sesiones, factores, `auth.uid()`, `auth.jwt()` | Funciones públicas; tablas solo el servidor |
| `storage` | Depósitos y objetos, con RLS | Según políticas |
| `realtime` | `realtime.messages` para canales privados, `realtime.send` | Según políticas |
| `cron`, `net`, `pgmq`, `supabase_functions` | Automatización | `postgres` y `service_role` |
| `vault` | Secretos cifrados | `postgres` y `service_role` |
| `olimpo` | Migraciones, registros, funciones, consultas guardadas | Solo el superusuario |

Roles: `authenticator` (el único que inicia sesión, sin permisos propios), `anon`, `authenticated`,
`service_role` (ignora RLS). Las migraciones están en `db/migrations`, van dentro del binario, se
aplican en orden con bloqueo y guardan su huella: una migración aplicada no se puede editar.

## 6. API

El contrato completo, con cabeceras, códigos y casos límite, está en
[`docs/PROTOCOLO.md`](docs/PROTOCOLO.md).

| Ruta | Servicio |
| --- | --- |
| `/rest/v1/{tabla}`, `/rest/v1/rpc/{función}` | REST |
| `/graphql/v1` | GraphQL |
| `/auth/v1/*` | Usuarios |
| `/storage/v1/*` | Archivos |
| `/realtime/v1/websocket`, `/realtime/v1/api/broadcast` | Tiempo real |
| `/functions/v1/{función}` | Funciones |
| `/pg/query` | SQL de administración; exige `service_role` y `OB_SQL_API_ENABLED` |
| `/panel/` | Panel; exige `OB_PANEL_PASSWORD` |
| `/health`, `/ready` | Vida del proceso; base alcanzable |

## 7. Autenticación

- Tokens HS256 de vida corta (una hora) con rol y sesión; el token de renovación es opaco, se guarda
  como huella y rota en cada uso. Reutilizar uno viejo cierra la sesión.
- Contraseñas con Argon2id. Las respuestas no revelan si una dirección está registrada, ni siquiera
  con peticiones simultáneas.
- Enlaces y códigos de un solo uso, con espera entre envíos y límite de intentos.
- Panel: usuario y contraseña propios, cookie firmada `HttpOnly`, `SameSite=Strict`, 12 horas.
  Cambiar la contraseña cierra todas las sesiones.

## 8. Autorización

1. **Permiso** (`GRANT`): sin él, la API responde 401 o 403. Las tablas nuevas no lo tienen.
2. **Política** (RLS): decide las filas. Con RLS y sin políticas nadie ve nada.
3. **Columnas**: los permisos por columna también se respetan en tiempo real.

Archivos usa políticas sobre `storage.objects`; los canales privados, sobre `realtime.messages`.

## 9. Protección de los servicios

| Riesgo | Control |
| --- | --- |
| Inyección SQL | Identificadores validados contra el esquema y citados; valores siempre como parámetros |
| Consultas abusivas | Máximo de filas, tiempo máximo por sentencia, límite de cuerpo, límite por IP |
| Borrado masivo por error | `PATCH` y `DELETE` sin filtro se rechazan |
| Ruta de archivo maliciosa | El nombre nunca forma la ruta en disco: se usa un identificador |
| Contenido ajeno en el dominio del panel | Archivos y funciones se sirven con CSP `sandbox` y `nosniff` |
| Peticiones cruzadas al panel | `SameSite=Strict`, `Sec-Fetch-Site` y `Origin` |
| Función hostil o rota | Proceso sin archivos, programas ni entorno del servidor; límites de memoria y tiempo |
| Disco lleno por un suscriptor caído | `max_slot_wal_keep_size`; el slot es temporal |
| Suplantar la IP | `X-Forwarded-For` solo se lee con `OB_TRUST_PROXY_HEADERS=true`, y solo su último valor |

## 10. Secretos

| Secreto | Dónde vive |
| --- | --- |
| Clave JWT, contraseñas de base y panel | `/etc/olimpobase/olimpobase.env`, `root`, modo 600 |
| Variables de las funciones | En la base, cifradas con AES-256-GCM; la clave deriva de la JWT |
| `vault` | En la base, cifrado; la llave está en un archivo aparte |
| Llaves `anon` y `service_role` | No se guardan: se firman al pedirlas |

Ningún secreto se escribe en registros, argumentos de comandos ni respuestas de error. El registro
de peticiones guarda la ruta sin sus parámetros. El repositorio solo contiene `.env.example`.

## 11. Tiempo real

Protocolo Phoenix, versiones 1 y 2. Un slot lógico temporal por servidor, creado solo mientras hay
suscriptores. Cada cambio se vuelve a leer con el rol de cada suscriptor antes de entregarse. Si se
pierde un tramo del flujo, los clientes reciben un aviso `system`.

Mensajes y presencia viven en la memoria del proceso: **se ejecuta una sola instancia activa**. La
alta disponibilidad es activa-pasiva, con réplica del contenedor.

## 12. Archivos y funciones

- Un archivo se escribe aparte, se sincroniza, se confirma su fila y solo entonces sustituye al
  anterior. Un limpiador recoge restos de subidas interrumpidas.
- Cada función arranca con la primera petición y se detiene sin uso. Escucha en un socket privado.
  Publicar una versión no corta las peticiones en curso.

## 13. Observabilidad

`journalctl -u olimpobase`, `olimpo.request_logs` (siete días, visible en el panel), registros por
función, historial de tareas y de avisos, y las revisiones del asesor. Cada respuesta lleva
`x-request-id`.

## 14. Despliegue

Contenedor LXC sin privilegios en el clúster, con PostgreSQL nativo y servicio systemd endurecido.
`deploy/crear-ct.sh` crea o actualiza el contenedor; `deploy/instalar.sh` hace el resto y revierte
el binario si la versión nueva no responde. Al fusionar en `master` una versión nueva, CI publica el
paquete con sus huellas. Respaldo diario con siete copias.

## 15. Calidad

| Capa | Comprobación |
| --- | --- |
| Unidad e integración | `cargo test` contra PostgreSQL real; ninguna prueba se omite si falta |
| Compatibilidad | Cliente oficial sin modificar (`compat/`) |
| Panel | Pruebas de unidad y recorrido completo con navegador (`panel/e2e/`) |
| Estilo | `cargo fmt`, `clippy -D warnings`, `tsc`, `shellcheck` |
| Instalación | Ensayo en Debian 13 con systemd: instalar, repetir, reiniciar, restaurar, revertir |

## 16. Decisiones y riesgos

| Decisión | Motivo | Consecuencia |
| --- | --- | --- |
| Un proceso en lugar de microservicios | Operación por una persona | Escala vertical |
| Sin extensiones en C de terceros | Funciona con cualquier PostgreSQL | `cron`, `pgmq` y `vault` son propios; no todas sus funciones raras existen |
| Tablas nuevas sin permisos para `anon` | El error más común del original es exponerlas | Hay que otorgar acceso: el panel lo hace al crear la tabla |
| Funciones en Deno | Compatibles con el original | Hay un ejecutable de 95 MB en el paquete |
| Una instancia activa | Sin coordinación entre nodos | Un fallo del nodo interrumpe el servicio hasta que arranca la réplica |
| HS256 con clave única | Igual que el original autoalojado | Cambiarla invalida todas las llaves |
