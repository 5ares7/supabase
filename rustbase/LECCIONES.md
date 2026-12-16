# Lecciones aprendidas

Cada error encontrado se registra con su causa raíz, la corrección y la regla que evita repetirlo.

## L-001 — `.env` con espacios se ignoraba en silencio

- **Síntoma:** al arrancar, `missing required environment variable RB_DATABASE_URL` aunque la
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
