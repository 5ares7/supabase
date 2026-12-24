# Lecciones: identidad y almacenamiento

Errores reales encontrados durante el desarrollo de `/auth/v1` y `/storage/v1`.

## C-001 El tiempo de espera entre correos se saltaba con peticiones paralelas
- Síntoma: varias peticiones simultáneas a `/recover` enviaban más de un correo por dirección.
- Causa raíz: se comprobaba el último envío y luego se registraba el nuevo sin ningún bloqueo.
- Corrección: `cooling_down` toma un bloqueo consultivo por usuario y tipo hasta el fin de la transacción.
- Regla: comprobar y luego escribir exige un bloqueo; la prueba debe forzar el solapamiento, no confiar en `join!`.

## C-002 Dos registros simultáneos revelaban que la dirección existía
- Síntoma: con confirmación activada, la segunda petición recibía 422 en vez del usuario ficticio. `/otp` podía fallar igual.
- Causa raíz: la violación de unicidad de la carrera no se traducía a la respuesta opaca.
- Corrección: se responde como para cualquier dirección ocupada (`/otp`: `{}`).
- Regla: toda vía de "ya existe", también la del índice único, debe dar la misma respuesta.

## C-003 Orden de bloqueos invertido entre usuario, sesiones y tokens
- Síntoma: renovar, verificar o emitir un token bloqueaba la sesión o el token y luego el usuario; borrar o
  actualizar el usuario lo hacía al revés (riesgo de interbloqueo y 500).
- Causa raíz: cada ruta bloqueaba en el orden en que escribía.
- Corrección: orden único, primero la fila del usuario (`users::lock`; `for key share` al renovar), y el hueco de
  envío se reclama antes de la primera escritura.
- Regla: declarar un orden de bloqueo y probarlo con `for update nowait` mientras la petición espera.

## C-004 Descargar o copiar mientras se reemplazaba un objeto podía dar 404
- Síntoma: la fila leída apuntaba a una versión cuyo archivo ya se había borrado.
- Causa raíz: entre leer la fila y abrir el archivo otro proceso confirmaba y eliminaba la versión anterior.
- Corrección: los lectores toman el bloqueo de la clave en modo compartido hasta abrir (o enlazar) el archivo.
- Regla: quien borra archivos tras confirmar obliga a los lectores a coordinarse con el mismo bloqueo.

## C-005 Mover y copiar comprobaban las reglas del bucket sobre datos obsoletos o ausentes
- Síntoma: una fila sin `size`/`mimetype` pasaba el límite de tamaño; el origen podía cambiar tras la comprobación.
- Causa raíz: `unwrap_or_default` convertía el dato ausente en 0, y la fila se leía fuera de la transacción.
- Corrección: sin contenido registrado se responde 404; el origen se lee con su clave bloqueada.
- Regla: nunca sustituir un dato ausente por un valor que supere un control.

## C-006 Borrar una versión rompía la escritura simultánea del mismo objeto
- Síntoma: `persist` devolvía 500 de forma intermitente.
- Causa raíz: se eliminaba el directorio por objeto mientras otra petición creaba un archivo dentro.
- Corrección: `objects/<xx>/<id>.<version>`; no se borra ningún directorio.
- Regla: no borrar directorios que otra petición puede estar usando.

## C-007 Una respuesta perdida del COMMIT borraba el archivo de una fila confirmada
- Síntoma: ante un corte de red la fila quedaba sin contenido.
- Causa raíz: cualquier error de `commit` se trataba como transacción fallida.
- Corrección: solo se borra si la base de datos rechazó el commit; si el resultado es incierto queda un huérfano.
- Regla: un error de conexión en COMMIT no informa de si se confirmó.

## C-008 Los tokens de enlaces y URLs firmadas llegaban a las trazas
- Síntoma: con nivel `debug`, el span de cada petición incluía la URI completa.
- Causa raíz: `TraceLayer::new_for_http()` registra la query.
- Corrección: el span registra solo método y ruta.
- Regla: un secreto en la query obliga a revisar todo lo que registra URIs.

## C-009 El listado no ponía las carpetas primero
- Síntoma: `dir` salía después de los archivos.
- Causa raíz: el `order by` omitía `id is not null`.
- Corrección: añadido como primera clave.
- Regla: probar el orden exacto, no solo el conjunto.

## C-010 Valores inválidos o fallos que se ocultaban
- Síntoma: `page=abc` se trataba como página 1; un cambio de correo dentro de la espera respondía 200 sin enviar
  nada; un objeto sin `eTag` se servía con un `ETag` vacío; un fallo al construir el correo no decía la causa.
- Causa raíz: valores por defecto y `.ok()` sobre errores reales.
- Corrección: 422 `validation_failed`, 429, sin `ETag`, y la causa en el registro.
- Regla: el valor por defecto es para lo ausente, no para lo erróneo.

## C-011 Clippy rechaza el proveedor `ring` de rustls en el relé de prueba

- Síntoma: `use of deprecated function ... ring::default_provider` y, al usar `ServerConfig::builder()`,
  `use of deprecated associated function`.
- Causa raíz: rustls 0.23.49 marca como obsoleto el proveedor `ring` (sin intercambio de claves
  poscuántico) y el constructor con proveedor implícito.
- Corrección: el relé de prueba usa `builder_with_provider` con `aws_lc_rs`, solo como dependencia de
  desarrollo. Producción no cambia (lettre elige su proveedor de forma explícita).
- Regla: ante una API obsoleta se migra a la recomendada; no se silencia el aviso.

## C-012 `PUT /user` bloqueaba la sesión antes que el usuario

- Síntoma: un cambio de datos propio podía chocar en bloqueo mutuo con un cambio de contraseña hecho
  por un administrador sobre el mismo usuario.
- Causa raíz: `update_user` tomaba la fila de la sesión (`for update`) y después escribía en
  `auth.users`; el resto de flujos bloquea primero el usuario (regla de C-003, que no se aplicó aquí).
- Corrección: `users::lock` antes de `require_session`. Prueba
  `updating_a_user_locks_the_user_before_the_session`, que falla sin la corrección.
- Regla: todo flujo que escriba en `auth.users` toma esa fila antes que sesiones o tokens.

## C-013 Un cambio de correo dejaba `providers` solo con `email`

- Síntoma: al aplicar un cambio de correo, `app_metadata.providers` se reescribía como `["email"]`,
  ocultando las identidades externas.
- Causa raíz: la lista se escribía como literal en vez de derivarse de `auth.identities`.
- Corrección: `users::refresh_providers` recalcula la lista desde las identidades en
  `set_identity`, al vincular y al desvincular. Aserción en `identities_are_linked_listed_and_unlinked`.
- Regla: un dato derivado se recalcula desde su origen, no se vuelve a escribir a mano.

## C-014 La clave de prueba "ES256" no era P-256

- Síntoma: `InvalidEcdsaKey` al firmar el ID token del proveedor falso.
- Causa raíz: con el backend aws-lc, `rcgen::KeyPair::generate()` entrega P-384.
- Corrección: `KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)`.
- Regla: en pruebas criptográficas pedir el algoritmo explícito.

## C-015 El disco se llenó durante la verificación

- Síntoma: `No space left on device`; se perdió la salida de la tanda de pruebas y no hubo commit.
- Causa raíz: `target/debug` de este árbol llegó a 10 GB (depuración completa, incremental y un
  binario por fichero de pruebas), sumado al del otro árbol de trabajo.
- Corrección: borrar solo la compilación propia y compilar con `CARGO_INCREMENTAL=0` y
  `CARGO_PROFILE_DEV_DEBUG=0`; repetir la verificación completa.
- Regla: con varios árboles de trabajo, compilar sin símbolos de depuración y revisar `df` antes de
  una tanda larga.

## C-016 Un registro anónimo podía cambiar la contraseña de una cuenta existente

- Síntoma: encontrado en revisión. Con una cuenta creada por un administrador con correo confirmado y
  teléfono sin confirmar, registrarse con ese teléfono sustituía su contraseña, y con ella se entraba
  por el correo. Lo mismo al revés.
- Causa raíz: «sin confirmar» se evaluaba solo para el dato usado en el registro, no para la cuenta.
- Corrección: `User::established`; un registro nunca toca una cuenta con otro dato probado o con ambos
  datos. Prueba `sign_up_never_replaces_the_password_of_an_existing_account`.
- Regla: antes de aceptar una credencial nueva se evalúa la cuenta entera, no el dato que llega.

## C-017 El borrado suave conservaba el teléfono

- Síntoma: encontrado en revisión: `should_soft_delete` borraba el correo pero no el número.
- Causa raíz: la lista de datos personales se escribió antes de que existiera el teléfono.
- Corrección: `phone` y `phone_change` también se borran.
- Regla: al añadir un dato personal se revisa el borrado.
