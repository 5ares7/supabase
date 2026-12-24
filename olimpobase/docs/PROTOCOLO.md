# Protocolo que consumen los clientes

Contrato HTTP y WebSocket que Olimpobase implementa para que `@supabase/supabase-js` funcione sin
cambios. Extraído del código fuente de los clientes instalados en este monorepo (versión 2.104.1);
ante la duda manda ese código: `node_modules/.pnpm/@supabase+<paquete>@2.104.1/`.

Rutas base: `/auth/v1`, `/rest/v1`, `/storage/v1`, `/realtime/v1`. Toda petición lleva `apikey` y
`Authorization: Bearer <jwt>`.

## 1. Auth (`/auth/v1`)

| Cliente | Petición | Respuesta |
| --- | --- | --- |
| `signUp` | `POST /signup` `{email,password,data,...}`; `redirect_to` en query | Sesión, o el usuario suelto si falta confirmar |
| `signInWithPassword` | `POST /token?grant_type=password` `{email,password}` | Sesión |
| `refreshSession` | `POST /token?grant_type=refresh_token` `{refresh_token}` | Sesión |
| PKCE | `POST /token?grant_type=pkce` `{auth_code,code_verifier}` | Sesión |
| `signInWithOtp` | `POST /otp` `{email,data,create_user,code_challenge,code_challenge_method}` | `{}` |
| `verifyOtp` | `POST /verify` `{type,token\|token_hash,email}` | Sesión |
| enlace de correo | `GET /verify?token=&type=&redirect_to=` | 303 con la sesión en el fragmento, o `?code=` si hubo PKCE |
| `resetPasswordForEmail` | `POST /recover` `{email,code_challenge,...}` | `{}` |
| `signOut` | `POST /logout?scope=global\|local\|others` | 204 |
| `getUser` / `updateUser` | `GET /user` / `PUT /user` `{email,password,data}` | Usuario |
| `admin.createUser` | `POST /admin/users` `{email,password,email_confirm,user_metadata,app_metadata,ban_duration,role}` | Usuario |
| `admin.listUsers` | `GET /admin/users?page=&per_page=` | `{users,aud}` + `x-total-count` + `Link` (`next`, `last`) |
| `admin.getUserById` / `updateUserById` / `deleteUser` | `GET` / `PUT` / `DELETE /admin/users/{id}` | Usuario |
| `getClaims` | `GET /.well-known/jwks.json` | `{keys:[]}` (HS256: el cliente cae a `GET /user`) |

| MFA | `POST /factors` `{factor_type:"totp",friendly_name}`, `POST /factors/{id}/challenge`, `POST /factors/{id}/verify` `{challenge_id,code}`, `DELETE /factors/{id}` | Factor con `totp:{qr_code,secret,uri}`; reto; sesión `aal2` |
| `admin.mfa` | `GET` / `DELETE /admin/users/{id}/factors[/{factor}]` | Factores |
| `signInWithOAuth` | `GET /authorize?provider=&redirect_to=&scopes=&code_challenge=` | 302 al proveedor; vuelve por `/callback` con `?code=` o la sesión en el fragmento |
| `signInWithIdToken` | `POST /token?grant_type=id_token` `{provider,id_token,nonce}` | Sesión |
| `linkIdentity` / `unlinkIdentity` | `GET /user/identities/authorize`, `DELETE /user/identities/{id}` | `{url}`; vacío |
| `reauthenticate` | `GET /reauthenticate` | `{}`; el código va en `nonce` al cambiar la contraseña |
| teléfono | `phone` en lugar de `email` en `/signup`, `/token`, `/otp`, `/resend`, `/verify` (`sms`, `phone_change`) y `/user` | Igual que con correo |

El SMS lo envía `OB_SMS_HOOK_URL`: recibe `{user, sms:{otp}}` firmado como Standard Webhooks. La
petición espera su respuesta, así que el tiempo puede revelar si un número recibe mensaje.
`OB_ACCESS_TOKEN_HOOK` recibe `{user_id, claims, authentication_method}` y devuelve `{claims}` o
`{error}`; si falla o quita un dato obligatorio, no se emite la sesión.

Sesión: `{access_token, token_type:"bearer", expires_in, expires_at, refresh_token, user}`.
Usuario: `{id, aud, role, email, email_confirmed_at, phone, confirmed_at, last_sign_in_at,
app_metadata:{provider,providers}, user_metadata, identities:[], created_at, updated_at,
is_anonymous}`.

Error: cabecera `X-Supabase-Api-Version: 2024-01-01` y cuerpo `{code:"<error_code>", message}`.
Códigos: `invalid_credentials`, `user_already_exists`, `email_not_confirmed`, `weak_password`,
`session_not_found`, `refresh_token_not_found`, `refresh_token_already_used`, `signup_disabled`,
`user_banned`, `otp_expired`, `over_request_rate_limit`, `not_admin`, `user_not_found`,
`validation_failed`, `same_password`.

## 2. REST (`/rest/v1`)

- Error: `{code, details, hint, message}`.
- `.single()` → `Accept: application/vnd.pgrst.object+json`; 406 `PGRST116` si no hay exactamente
  una fila. `.csv()` → `Accept: text/csv`.
- `select()` tras escribir → `Prefer: return=representation`; sin él, `return=minimal` es el valor
  por defecto.
- `upsert` → `POST` + `Prefer: resolution=merge-duplicates|ignore-duplicates`, `on_conflict=`,
  `columns=` (lista citada), `Prefer: missing=default`.
- `count` → `Prefer: count=exact|planned|estimated`; se lee de `Content-Range`. `head: true` → `HEAD`.
- `range` → `offset` y `limit`; con tabla embebida, prefijo `<tabla>.` (también `<tabla>.order` y
  `<tabla>.or`).
- `rpc` → `POST /rpc/{fn}` con JSON; con `get`/`head`, argumentos en la query.
- Esquema → `Accept-Profile` en lecturas, `Content-Profile` en escrituras.
- Filtros: `or=(a.eq.1,b.gt.2)`, `cs.`, `cd.`, `ov.`, `fts|plfts|phfts|wfts` con `(config)`.

## 3. Storage (`/storage/v1`)

- Error: `{statusCode:"404", error, message}`.
- Buckets: `GET /bucket`, `GET /bucket/{id}`, `POST /bucket`
  `{id,name,public,file_size_limit,allowed_mime_types}`, `PUT /bucket/{id}`,
  `POST /bucket/{id}/empty`, `DELETE /bucket/{id}`.
- Subida: `POST /object/{bucket}/{ruta}` (crea; `x-upsert: true` reemplaza) o `PUT` (reemplaza).
  Cuerpo crudo con `content-type` y `cache-control: max-age=N`, o multipart con `cacheControl`,
  `metadata` y el archivo en el campo de nombre vacío. Respuesta `{Id, Key}` (`Key` =
  `bucket/ruta`).
- Descarga: `GET /object/{b}/{r}` y `GET /object/authenticated/{b}/{r}`; pública
  `GET /object/public/{b}/{r}`; `HEAD` para `exists`; `GET /object/info/{b}/{r}`.
  `?download=nombre` fuerza `Content-Disposition: attachment`.
- URL firmada: `POST /object/sign/{b}/{r}` `{expiresIn}` → `{signedURL:"/object/sign/b/r?token="}`;
  en lote `POST /object/sign/{b}` `{expiresIn,paths}` → `[{signedURL,path,error}]`; se lee con
  `GET /object/sign/{b}/{r}?token=`.
- Subida firmada: `POST /object/upload/sign/{b}/{r}` → `{url:"/object/upload/sign/b/r?token="}`;
  `PUT` a esa ruta → `{Key}`.
- `POST /object/list/{b}` `{prefix,limit,offset,sortBy:{column,order},search}` → arreglo de
  `{name,id,updated_at,created_at,last_accessed_at,metadata}`; las carpetas llevan `id: null`.
- `POST /object/move` y `/object/copy` `{bucketId,sourceKey,destinationKey,destinationBucket}`;
  `DELETE /object/{b}` `{prefixes:[]}` → objetos borrados.
- Subida reanudable (TUS 1.0.0; extensiones `creation`, `creation-with-upload`, `termination`,
  `expiration`): `POST /upload/resumable` con `Upload-Length` y `Upload-Metadata`
  (`bucketName`, `objectName`, `contentType`, `cacheControl` en segundos, `metadata` JSON;
  `x-upsert: true` reemplaza) → `201` con `Location`; `HEAD`, `PATCH`
  (`application/offset+octet-stream`, `Upload-Offset`) y `DELETE` sobre esa URL. Permisos (RLS) al
  crear y al terminar; solo la identidad que la creó puede continuarla. Con una URL de subida
  firmada: `/upload/resumable/sign` y cabecera `x-signature`. Caduca a las 24 h (`410`);
  `423` si otra petición está escribiendo la misma subida; `409` si el desplazamiento no coincide.

## 4. Realtime (`/realtime/v1`)

- `GET /realtime/v1/websocket?apikey=<jwt>&vsn=2.0.0` (por defecto) o `1.0.0`.
- vsn 2: texto `[join_ref, ref, topic, event, payload]`. vsn 1: objeto con esas mismas claves.
- Binario (solo vsn 2). Cliente → servidor, tipo 3:
  `[3, lenJoinRef, lenRef, lenTopic, lenEvent, lenMeta, encoding]` + join_ref, ref, topic, event,
  metadata JSON, payload. Servidor → cliente, tipo 4: `[4, lenTopic, lenEvent, lenMeta, encoding]` +
  topic, event, metadata, payload. `encoding`: 1 JSON, 0 binario.
- Los topics llevan prefijo `realtime:`; la difusión HTTP lo omite.
- `phx_join`: `{config:{broadcast:{ack,self},presence:{key,enabled},postgres_changes:[{event,schema,
  table,filter}],private},access_token}` → `phx_reply` `{status:"ok",response:{postgres_changes:[{id,
  event,schema,table,filter}]}}`. El cliente compara por posición: hay que devolver los mismos
  campos y en el mismo orden, omitiendo los que no llegaron.
- Después del join con cambios de tabla: evento `system` `{status:"ok",extension:"postgres_changes",
  message:"Subscribed to PostgreSQL",channel}`.
- `postgres_changes`: `{ids:[...],data:{schema,table,commit_timestamp,type,columns:[{name,type}],
  record,old_record,errors}}`.
- `broadcast`: `{type:"broadcast",event,payload}`; `phx_reply` solo si `ack`; eco al emisor solo si
  `self`. HTTP: `POST /realtime/v1/api/broadcast` `{messages:[{topic,event,payload,private}]}` → 202.
- `presence`: `{type:"presence",event:"track"|"untrack",payload}` → `presence_state`
  (`{clave:{metas:[{phx_ref,...}]}}`) y `presence_diff` (`{joins,leaves}`).
- `heartbeat` en el topic `phoenix` cada 25 s → `phx_reply` `ok`. `access_token` renueva el JWT del
  canal. `phx_leave` → `phx_reply` `ok` + `phx_close`.

## 5. Automatización (`cron`, `net`, `supabase_functions`, `pgmq`)

Solo `postgres` y `service_role` tienen permisos. El trabajo fuera de la base lo hace el servidor, con `OB_ADMIN_DATABASE_URL`; sin esa variable no se ejecutan tareas ni se envían peticiones.

- `cron.schedule`, `cron.alter_job`, `cron.unschedule`, `cron.job`, `cron.job_run_details`. Horario en UTC: cinco campos, `$` (último día del mes) o `N seconds` (1 a 59, alineado al reloj). Solo en la base actual.
- Una tarea corre con los permisos de su `username`. Si no es superusuario, el servidor abre una sesión autenticada con un rol `olimpo_cron_<hash>` que solo puede iniciar sesión mientras se abre la conexión; `pg_hba.conf` debe admitir contraseña para ese rol desde el servidor. Límite de una hora por ejecución.
- `net.http_get|http_post|http_delete` envían al confirmarse la transacción, como máximo una vez. Se siguen hasta 5 redirecciones `http`/`https`. Se rechazan direcciones link-local y de metadatos; las redes privadas están permitidas. Respuesta máxima 5 MiB; se conservan 6 horas. No usa proxy HTTP y solo confía en autoridades públicas.
- `supabase_functions.http_request(url, método, cabeceras, parámetros, timeout_ms)` como disparador `after ... for each row`.
- `pgmq.*` y los envoltorios `pgmq_public.*`. Para usarlos desde `supabase-js`, añada `pgmq_public` a `OB_DB_SCHEMA`.

## 6. Secretos (`vault`)

`vault.create_secret`, `vault.update_secret` (un argumento nulo no cambia nada), `vault.secrets` y la vista `vault.decrypted_secrets`, solo para `postgres` y `service_role`. Cifrado AES-256-CBC con HMAC-SHA-256 sobre el identificador de la fila, el de la llave, el nonce y el texto cifrado.

La llave **no está en la base**: es `olimpo_vault.key` (0600) en el directorio de datos de Postgres. La crea `olimpobase migrate` si falta y nunca la reemplaza; si falta y hay secretos, `migrate` y las lecturas fallan. **Un respaldo sin ese archivo no permite descifrar los secretos.** `olimpobase-ctl respaldar` y `restaurar` lo incluyen; las copias propias de la base deben guardarlo aparte y protegido. Varias bases del mismo clúster comparten la llave.

## 7. GraphQL (`/graphql/v1`)

`POST` con `{query, variables, operationName}`; `GET` con los mismos parámetros (sin mutaciones: 405). Misma transacción, rol, claims y RLS que REST. Las respuestas con errores son HTTP 200 `{"data": null, "errors": [{"message": ...}]}`; un token inválido es 401. El esquema se construye por rol con sus privilegios y se renueva al recargar la caché tras un DDL.

Como `pg_graphql`: solo tablas con clave primaria (las vistas con `@graphql({"primary_key_columns": [...]})`), nombres sin inflexión salvo `inflect_names`, colecciones con `first/last/before/after/offset/filter/orderBy`, 30 filas por defecto (`max_rows`), `totalCount` por directiva, `nodeId`/`node`, relaciones en ambos sentidos (`foreign_keys`, `local_name`, `foreign_name`), `insertInto…`, `update…`, `deleteFrom…` con `atMost` (1 por defecto) y funciones como campos (`stable`/`immutable` en `Query`, el resto en `Mutation`). Cada campo raíz es una sola sentencia SQL.

Diferencias: la introspección está siempre activa; no hay `aggregate`; no se ordena por columnas JSON ni arrays; un `null` explícito en un filtro no coincide con nada; los cursores son opacos y no intercambiables con los de `pg_graphql`. Las funciones sobrecargadas, variádicas, `void` o con argumentos compuestos o enumerados no se exponen.

Límites: 100 kB de consulta, 64 niveles de paréntesis, 16 de selección, 5000 campos y fragmentos expandidos.
