# Lecciones aprendidas

Cada error encontrado se registra con su causa raíz, la corrección y la regla que evita repetirlo.

## L-001 — `.env` con espacios se ignoraba en silencio

- **Síntoma:** al arrancar, `missing required environment variable OB_DATABASE_URL` aunque la
  variable estaba en `.env`.
- **Causa raíz:** el valor (`host=... port=... user=...`) contenía espacios sin comillas;
  `dotenvy` no pudo parsear el archivo y el código descartaba ese error con `let _ =`.
- **Corrección:** `.env.example` cita el valor; `main.rs` aborta con `could not parse .env file`
  si el archivo existe pero es inválido (solo se tolera que no exista).
- **Regla:** nunca descartar un error de configuración; distinguir "no existe" de "es inválido".

## L-002 — `jsonwebtoken` 12 cambió su API

- **Síntoma:** errores de compilación en `DecodingKey::from_secret` / `EncodingKey::from_secret`.
- **Causa raíz:** desde la versión 12 ambas devuelven `Result`, y el crate exige elegir un backend
  criptográfico (`rust_crypto` o `aws_lc_rs`).
- **Corrección:** feature `rust_crypto`, `JwtVerifier::new` devuelve `Result` y el error se reporta
  al arrancar.
- **Regla:** verificar versión y API contra el registro y el código fuente del crate antes de
  fijar una dependencia; no asumir la API de memoria.

## L-003 — Resolución de dependencias atada al MSRV

- **Síntoma:** `failed to select a version for ctutils` con `rust-version = "1.85"`.
- **Causa raíz:** el resolver de cargo respeta el MSRV declarado y algunas dependencias
  transitivas recientes exigen una versión de Rust mayor. Además, el código usa `let`-chains, que
  requieren 1.88.
- **Corrección:** `rust-version = "1.88"` y lockfile regenerado.
- **Regla:** el MSRV declarado debe coincidir con las funciones del lenguaje que se usan; cuando
  falla la resolución, revisar primero el MSRV.

## L-004 — El empaquetado buscaba la versión donde no está

- **Síntoma:** `no se encontró la versión` al construir el primer paquete.
- **Causa raíz:** se leía `server/Cargo.toml`, que hereda la versión del `Cargo.toml` de la raíz.
- **Corrección:** se lee del archivo raíz; el script se detiene si queda vacía.
- **Regla:** un dato se lee de donde se define, y su ausencia detiene la publicación.

## L-005 — El límite de peticiones bloqueaba el propio panel

- **Síntoma:** abrir una página del panel respondía 429.
- **Causa raíz:** el límite por IP contaba cada archivo de la página como una petición a la API.
- **Corrección:** el límite cubre los servicios y los intentos de acceso fallidos, no el panel con
  sesión.
- **Regla:** un límite se define por lo que protege, no por «todo el router».

## L-006 — Una segunda base por prueba se ignoraba en silencio

- **Síntoma:** una prueba recibía 503 al usar una base que nadie había preparado.
- **Causa raíz:** el arnés preparaba la base una sola vez y no avisaba si el nombre cambiaba.
- **Corrección:** el arnés falla si un mismo binario pide dos bases.
- **Regla:** un arnés que no puede cumplir lo pedido debe fallar, no seguir.

## L-007 — Un 401 de un servicio cerraba la sesión del panel

- **Síntoma:** al agregar un usuario, el panel volvía a la pantalla de acceso.
- **Causa raíz:** dos fallos juntos. El panel enviaba la llave solo en `Authorization` y el servicio
  de usuarios la exige en `apikey`; además, el navegador tomaba cualquier 401 por sesión vencida.
- **Corrección:** se envían ambas cabeceras y la sesión terminada se señala con
  `x-panel-session-ended`.
- **Prueba:** `server/tests/panel.rs`, `panel/src/api.test.ts` y el recorrido con navegador.
- **Regla:** un código de estado no identifica quién lo emitió; las capas que se apilan necesitan
  una señal propia.

## L-008 — Las filas se ordenaban como texto

- **Síntoma:** el panel mostraba 1, 10, 100, 101…
- **Causa raíz:** la consulta convierte cada columna a texto con el mismo nombre, y en `order by` un
  nombre suelto se refiere a la columna de salida.
- **Corrección:** el orden usa la columna de la tabla (`t."id"`).
- **Regla:** en SQL generado, calificar siempre las columnas.

## L-009 — Un servicio definido pero no montado

- **Síntoma:** todas las pruebas de funciones recibían 404.
- **Causa raíz:** la edición automática que añadía las rutas no encontró su texto y no avisó.
- **Corrección:** rutas montadas; las ediciones por script comprueban que hubo un reemplazo.
- **Regla:** toda sustitución automática verifica que ocurrió.

## L-010 — Una prueba de aislamiento que no probaba el aislamiento

- **Síntoma:** ejecutar `id` desde una función devolvía `NotFound`, no un rechazo de permiso.
- **Causa raíz:** el proceso no tiene `PATH`, así que fallaba antes de llegar al control.
- **Corrección:** la prueba usa la ruta absoluta `/usr/bin/id` y exige `NotCapable`.
- **Regla:** una prueba de seguridad comprueba el motivo del rechazo, no solo que falló.

## L-011 — Una página servida por una función compartía origen con el panel

- **Síntoma:** encontrado en la revisión de seguridad, antes de publicar.
- **Causa raíz:** funciones y panel viven en el mismo dominio. Un HTML devuelto por una función, o un
  dato que esta reflejara, podía llamar al panel con la sesión abierta del administrador.
- **Corrección:** las funciones responden con `Content-Security-Policy: sandbox` sin
  `allow-same-origin` (los archivos ya lo hacían) y todo el servidor envía `nosniff`.
- **Prueba:** `pages_from_functions_cannot_act_as_the_panel`.
- **Regla:** todo contenido ajeno servido en el dominio del panel va aislado.

## L-012 — Una migración publicada se editó en la rama

- **Síntoma:** la versión 0.2.0 se publicó mientras la rama seguía ampliando `0009`. Quien la tuviera
  instalada no habría podido actualizar: `migration … was modified`.
- **Causa raíz:** la regla «una migración publicada no se edita» dependía de la memoria.
- **Corrección:** lo añadido pasó a `0011`, y `db/migrations/publicadas.sha256` fija las publicadas.
- **Prueba:** `published_migrations_never_change`, más el ensayo de actualización desde 0.2.0.
- **Regla:** al publicar una versión, sus migraciones entran en esa lista.

## L-013 — Quedaban consultas ajenas en un proyecto declarado propio

- **Síntoma:** el plano decía «todo el código es propio», pero `db/pgmeta/` tenía once consultas
  tomadas de postgres-meta.
- **Causa raíz:** se incorporaron para el panel original; al escribir Olimpo dejaron de usarse y nadie
  las retiró.
- **Corrección:** eliminadas junto con sus rutas. Olimpo usa solo `/pg/query`.
- **Regla:** antes de afirmar la autoría se busca código de origen externo en todo el árbol.
