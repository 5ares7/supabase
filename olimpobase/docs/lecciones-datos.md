# Lecciones aprendidas: REST y Realtime

Cada error encontrado se registra con su causa raíz, la corrección, el test que lo cubre y la regla
que evita repetirlo.

## D-001 — `::text` se aplicaba a la clave y no al resultado

- **Síntoma:** pedir un solo objeto (`.single()`) fallaba con `error deserializing column 0`.
- **Causa raíz:** en `json_agg(_r)->0::text` el cast liga más fuerte que `->`, así que se leía
  `->('0'::text)`, una búsqueda por clave que devuelve `json`.
- **Corrección:** el agregado va entre paréntesis antes del cast (`rest/respond.rs`).
- **Test:** `counts_ranges_single_objects_and_csv`.
- **Regla:** al castear una expresión con operadores en SQL generado, parentizarla siempre.

## D-002 — Una comilla dentro de un valor sin comillas daba 400

- **Síntoma:** `in.(5" pipe,x)` y `or=(name.eq.5" pipe,…)` respondían `unterminated quote`,
  mientras `eq.5" pipe` funcionaba. `postgrest-js` envía esos valores tal cual.
- **Causa raíz:** el parser (heredado de la versión inicial) abría una cadena entrecomillada en
  cualquier `"`. PostgREST solo la considera tal si el valor empieza por `"` y la comilla de
  cierre lo termina.
- **Corrección:** `rest/lex.rs::quoted_prefix` y `rest/filter.rs::list_item`. `""` deja de ser un
  escape; el escape es `\"`, como en PostgREST.
- **Test:** `a_quote_inside_an_unquoted_value_is_literal` y
  `extended_operators_json_paths_and_logic`.
- **Regla:** probar los parsers con lo que envía el cliente real, no solo con entradas bien
  formadas escritas a mano.
- **Limitación del cliente:** `postgrest-js` 2.104.1 no escapa comillas en valores de `in()` que
  además tienen `,()`; ese caso no puede expresarse.

## D-003 — Un cuerpo no objeto no llegaba al parámetro sin nombre

- **Síntoma:** `POST /rpc/fn` con `[1,2]` para `fn(jsonb)` respondía 400.
- **Causa raíz:** se buscaba la función con un argumento llamado `""`, que coincidía por nombre y
  marcaba el cuerpo como objeto de argumentos.
- **Corrección:** un cuerpo no objeto no aporta nombres; solo puede ir al parámetro sin nombre.
- **Test:** `resolves_arguments_defaults_and_overloads`.
- **Regla:** no usar un valor centinela (`""`) donde el caso es distinto.

## D-004 — Tests que compartían filas y fallaban según el orden

- **Síntoma:** `left: [12, 60, 61]`, `right: [12]`.
- **Causa raíz:** un test insertaba en `books` mientras otro, en la misma base, las listaba.
- **Corrección:** las escrituras usan su propia tabla (`notes`); no se aflojó la aserción.
- **Regla:** en una base compartida, cada test escribe solo en tablas que nadie más cuenta.

## D-005 — `http::Uri` rechaza `{`, `}` y `"`

- **Síntoma:** `InvalidUri(InvalidUriChar)` al construir peticiones de prueba.
- **Causa raíz:** el helper no codificaba la URL como lo hace un navegador.
- **Corrección:** `tests/support/mod.rs` codifica esos caracteres.
- **Regla:** los helpers de test codifican igual que el cliente.

## D-006 — Avisos silenciados y un valor por defecto que ocultaba un fallo

- **Síntoma:** `#[allow]` para `too_many_arguments` y `dead_code`; un plan sin estimación de filas
  se contaba como 0.
- **Causa raíz:** atajos propios al escribir `rpc.rs`, `read.rs` y el soporte de tests.
- **Corrección:** struct `Invocation`, `service()` movido al test que lo usa, y error interno si el
  plan no trae `Plan Rows`.
- **Test:** `cargo clippy --all-targets -- -D warnings` sin `allow` nuevos; el caso del plan no
  tiene test porque Postgres siempre envía el campo.
- **Regla:** resolver el aviso; un dato ausente que no debería faltar es un error, no un 0.

## D-007 — Permiso de presence que no se recuperaba al renovar el token

- **Síntoma:** un canal privado que ganaba permiso de presence con `access_token` no recibía nada.
- **Causa raíz:** `receives_presence &= permitido` solo podía quitar permisos.
- **Corrección:** el canal recuerda si pidió presence y, al ganar el permiso, recibe
  `presence_state`.
- **Test:** `a_refreshed_token_can_gain_and_lose_presence`.
- **Regla:** al reautorizar, recalcular desde la petición original y no desde el estado anterior.

## D-008 — Filtro aceptado que nunca coincidía

- **Síntoma:** `raw=eq.{}` sobre una columna `json` respondía `ok` y no entregaba nada.
- **Causa raíz:** al unirse solo se validaba el cast del valor, no que existiera el operador.
- **Corrección:** el join evalúa el filtro completo (`Filter::evaluate`), la misma función que se
  usa al entregar.
- **Test:** `changes_hide_forbidden_columns_and_tables`.
- **Regla:** validar ejecutando la misma operación que se ejecutará después.

## D-009 — Cambios perdidos sin avisar al reconectar

- **Síntoma:** si caía la conexión del slot, se perdían cambios y el cliente no se enteraba.
- **Causa raíz:** el fallo solo se registraba en el log del servidor.
- **Corrección:** evento `system` `error` a los suscriptores y `ok` al recuperarse.
- **Test:** `the_slot_lives_only_while_needed_and_recovers`.
- **Regla:** un hueco en un flujo se comunica a quien depende de él.

## D-010 — Búsqueda sin índice en la entrega de `realtime.send`

- **Síntoma:** detectado en revisión: `where id::text = $1` recorre la tabla por cada mensaje.
- **Causa raíz:** el cast estaba en la columna en vez de en el parámetro.
- **Corrección:** `where id = $1::text::uuid`.
- **Test:** `sql_send_reaches_subscribers` cubre el resultado; el plan de consulta no se comprueba.
- **Regla:** castear el parámetro, nunca la columna indexada.

## D-011 — `SET ROLE` no aísla una tarea programada

- **Síntoma:** detectado al diseñar: un comando ejecutado tras `set role` en una sesión de superusuario puede hacer `reset role` y recuperar el superusuario.
- **Causa raíz:** el límite de una sesión es quien la autenticó, no el rol activo.
- **Corrección:** las tareas de roles sin superusuario usan una sesión autenticada con un rol que solo tiene la membresía de `username`.
- **Test:** `a_job_cannot_rise_above_its_role` (incluye un disparador diferido que corre al confirmar).
- **Regla:** para ejecutar SQL ajeno, la sesión debe autenticarse sin privilegios de más.

## D-012 — Editar una tarea ajena era una escalada

- **Síntoma:** detectado al diseñar los permisos: con `UPDATE` sobre `cron.job`, `service_role` podría cambiar el comando de una tarea de `postgres`.
- **Causa raíz:** el permiso de tabla no distingue de quién es la fila, y `service_role` salta RLS.
- **Corrección:** disparador `cron._guard_job`: solo un superusuario toca tareas de otro rol.
- **Test:** `only_superusers_touch_jobs_of_other_roles`.
- **Regla:** lo que una fila hará ejecutar a otro rol se protege con un disparador, no con RLS.

## D-013 — `total_messages` podía ser 0 sin error

- **Síntoma:** detectado en revisión: `pg_sequence_last_value` devuelve NULL sin permisos sobre la secuencia y el `coalesce` lo convierte en 0.
- **Causa raíz:** la función devuelve NULL tanto si no hay permiso como si no se usó.
- **Corrección:** `pgmq._create` concede `select, usage` sobre la secuencia a `service_role`.
- **Test:** `names_are_restricted_and_roles_are_checked` lee la métrica como `service_role`.
- **Regla:** antes de un `coalesce`, comprobar por qué puede llegar un NULL.

## D-014 — rustls marcó obsoleto el proveedor `ring`

- **Síntoma:** clippy: `default_provider` obsoleto (sin intercambio de claves poscuántico), y `ClientConfig::builder` también.
- **Causa raíz:** rustls 0.23.48/0.23.49 retiran el camino implícito y el proveedor `ring`.
- **Corrección:** el cliente de `net` usa `aws-lc-rs` nombrado de forma explícita. `lettre` sigue con `ring` porque nombra su proveedor.
- **Test:** `cargo clippy --all-targets -- -D warnings`.
- **Regla:** un aviso de obsolescencia se resuelve cambiando de API, no con `allow`.

## D-015 — Avisos de código sin usar en el módulo común de pruebas

- **Síntoma:** un binario nuevo que usa parte de `tests/support` produjo 6 avisos.
- **Causa raíz:** cada binario de pruebas compila el módulo entero.
- **Corrección:** la misma excepción declarada y justificada que ya tiene `tests/common`; el código sí se usa en otros binarios.
- **Test:** `cargo clippy --all-targets -- -D warnings`.
- **Regla:** la única excepción aceptada es la de un módulo compartido entre binarios, con su motivo.

## D-016 — El respaldo no habría permitido descifrar los secretos

- **Síntoma:** detectado al añadir `vault`: `olimpobase-ctl respaldar` solo guardaba volcado, archivos y entorno.
- **Causa raíz:** la llave vive fuera de la base a propósito y ningún paso la copiaba.
- **Corrección:** `respaldar` copia `olimpo_vault.key` y `restaurar` la instala, conservando la anterior.
- **Test:** `bash -n`; el guion necesita systemd y root y no se ejecutó aquí.
- **Regla:** todo estado fuera de la base entra en el respaldo el mismo día en que se crea.

## D-017 — Una prueba migraba sin el cerrojo de roles

- **Síntoma:** detectado en revisión: la prueba de llave perdida migra una base propia mientras otros binarios migran.
- **Causa raíz:** los roles son del clúster y solo el arnés tomaba el cerrojo 727272.
- **Corrección:** la prueba toma el mismo cerrojo alrededor de su migración.
- **Test:** la suite completa en paralelo.
- **Regla:** toda migración de prueba se hace con el cerrojo del arnés.

## D-018 — La paginación con `offset` devolvía páginas vacías

- **Síntoma:** `first: 2, offset: 2` sobre cuatro filas devolvía `edges: []`.
- **Causa raíz:** `row_number()` se calcula antes de que `offset` descarte filas, y la página se recortaba con `_ob_rn <= tamaño`.
- **Corrección:** el corte es `offset + tamaño`, también para `hasNextPage`.
- **Test:** `pages_forwards_and_backwards_with_ties_and_nulls`.
- **Regla:** las funciones de ventana numeran antes de `limit`/`offset`; probar cada combinación de paginación.

## D-019 — Un campo inexistente con argumentos daba un error engañoso

- **Síntoma:** `rename_author(target: 1)` en `Query` respondía «unknown field "target"» en vez de decir que el campo no existe.
- **Causa raíz:** los argumentos se coercían contra una lista vacía antes de comprobar el campo.
- **Corrección:** el campo se comprueba primero.
- **Test:** `functions_become_fields`.
- **Regla:** validar el nombre antes que sus partes.

## D-020 — Los enumerados podían romper el esquema o revelar tipos ajenos

- **Síntoma:** detectado en revisión: se publicaban todos los enumerados de la base, incluidos los de esquemas no expuestos, y uno con etiquetas no válidas dejaba columnas apuntando a un tipo inexistente.
- **Causa raíz:** el catálogo de enumerados no se filtraba por uso ni por nombre.
- **Corrección:** solo se publican los que alcanza el rol; los innombrables son `Opaque`; las tablas no pueden tomar nombres reservados.
- **Test:** `names_graphql_cannot_express_do_not_break_the_schema`.
- **Regla:** lo que se publica en un esquema se deriva de lo que el rol ve, no del catálogo entero.

## D-021 — Disco lleno durante la compilación (entorno)

- **Síntoma:** «No space left on device» al ejecutar clippy.
- **Causa raíz:** varios árboles de trabajo compilan a la vez, cada `target` de 7 a 19 GB.
- **Corrección:** se borró la caché incremental propia y se compila con `CARGO_INCREMENTAL=0`; no se tocaron los `target` ajenos.
- **Test:** compilación y pruebas posteriores completas.
- **Regla:** en máquinas compartidas, compilar sin incremental y vigilar el disco.
