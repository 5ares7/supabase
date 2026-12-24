# Olimpobase

Plataforma de datos propia sobre PostgreSQL, escrita en Rust. Un solo servidor ofrece la API de
datos (REST y GraphQL), usuarios, archivos, tiempo real, funciones TypeScript, automatización y un
panel web de administración, **Olimpo**. Habla el mismo protocolo que Supabase: el cliente oficial
`@supabase/supabase-js` funciona sin cambios.

![Panel](docs/panel.png)

| Documento | Contenido |
| --- | --- |
| [`BLUEPRINT.md`](BLUEPRINT.md) | Arquitectura, seguridad, alcance y decisiones |
| [`MANUAL.md`](MANUAL.md) | Instalar, usar, respaldar, actualizar y resolver problemas |
| [`docs/PROTOCOLO.md`](docs/PROTOCOLO.md) | Contrato de cada servicio con sus clientes |
| [`LECCIONES.md`](LECCIONES.md) | Errores encontrados, causa y regla que los evita |

Desarrollo:

```bash
eval "$(scripts/dev-db.sh start)"
export OB_TEST_DENO=$(deploy/obtener-deno.sh target/deno)
(cd panel && npm ci && npm run build)
cargo test
(cd compat && npm ci) && cargo build && scripts/e2e.sh
```
