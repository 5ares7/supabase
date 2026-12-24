# Olimpobase

Backend sobre Postgres escrito en Rust: API REST autogenerada con JWT y Row Level Security, en un
solo binario.

- Arquitectura, seguridad y hoja de ruta: [`BLUEPRINT.md`](BLUEPRINT.md)
- Procedimientos (entorno, pruebas, despliegue, rotación de secretos): [`MANUAL.md`](MANUAL.md)
- Errores encontrados y sus causas: [`LECCIONES.md`](LECCIONES.md)

```bash
eval "$(scripts/dev-db.sh start)"
cargo test
cargo run --release -- serve
```
