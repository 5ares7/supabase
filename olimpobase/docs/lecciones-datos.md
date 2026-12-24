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
