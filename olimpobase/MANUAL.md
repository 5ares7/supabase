# Manual de procedimientos y recursos — Olimpobase

Cómo instalar, usar, mantener y desarrollar Olimpobase. La arquitectura está en
[`BLUEPRINT.md`](BLUEPRINT.md); el contrato de cada servicio, en
[`docs/PROTOCOLO.md`](docs/PROTOCOLO.md); los errores encontrados, en [`LECCIONES.md`](LECCIONES.md).

## 1. Recursos

| Recurso | Ubicación |
| --- | --- |
| Servidor | `server/src/`; una carpeta por servicio |
| Panel Olimpo | `panel/`; se compila y viaja dentro del binario |
| Migraciones | `db/migrations/`; van dentro del binario |
| Instalación y operación | `deploy/` |
| Pruebas con el cliente oficial | `compat/` |
| Integración y publicación | `../.github/workflows/olimpobase.yml` |

En el servidor instalado:

| Qué | Dónde |
| --- | --- |
| Configuración y secretos | `/etc/olimpobase/olimpobase.env` (solo `root`) |
| Archivos y funciones | `/var/lib/olimpobase` |
| Respaldos | `/var/backups/olimpobase` |
| Llave de los secretos de `vault` | `olimpo_vault.key`, en la carpeta de datos de PostgreSQL |
| Operación | `olimpobase-ctl` |

## 2. Instalar en el clúster

Se ejecuta en el nodo Proxmox donde vivirá el contenedor. Crea uno nuevo llamado `olimpobase`; no
toca ningún otro.

```bash
V=0.3.0; B=https://github.com/5ares7/supabase/releases/download/olimpobase-v$V
mkdir -p /root/olimpobase && cd /root/olimpobase
curl -fsSLO "$B/olimpobase-$V-linux-x86_64.tar.gz" && curl -fsSLO "$B/crear-ct.sh" && curl -fsSLO "$B/SHA256SUMS"
sha256sum -c SHA256SUMS && bash crear-ct.sh --paquete "olimpobase-$V-linux-x86_64.tar.gz"
```

| Opción | Efecto |
| --- | --- |
| `--simular` | Muestra lo que haría sin cambiar nada |
| `--url https://datos.ejemplo.com` | Dirección pública, cuando se publica por el túnel |
| `--almacen NOMBRE` | Almacenamiento del disco (`local-zfs` si no se indica) |
| `--replica NODO` | Copia el disco a otro nodo cada 30 minutos |
| `--id N` | Número del contenedor |

Al terminar imprime la dirección. Las credenciales se ven con:

```bash
pct exec <número> -- olimpobase-ctl credenciales
```

**Publicar en internet:** apuntar una ruta del túnel a `http://<contenedor>:8080` y volver a ejecutar
el mismo comando con `--url`. Así el servidor confía en la IP que informa el túnel y firma los
enlaces con la dirección correcta. No publique el puerto directamente.

**Sin Proxmox:** en cualquier Debian 13, descomprimir el paquete y ejecutar `./instalar.sh` como
`root`.

## 3. Actualizar y revertir

Es el mismo comando con la versión nueva. Antes de cambiar nada se toma un punto de retorno del
contenedor y un respaldo. Si la versión nueva no responde, el instalador repone la anterior.

Las migraciones solo avanzan. Para volver a una versión anterior después de que una versión nueva
haya funcionado, restaure el respaldo previo a la actualización.

## 4. Primeros pasos en el panel

1. **Tablas › Crear tabla.** Elija quién llega a ella por la API. Con RLS y sin políticas, nadie ve
   filas.
2. **Políticas › Crear política.** Hay ejemplos listos: cada usuario sus filas, lectura pública,
   administradores.
3. **API.** Dirección, llaves y ejemplos con sus propias tablas.

```js
import { createClient } from '@supabase/supabase-js'

const db = createClient('https://datos.ejemplo.com', LLAVE_PUBLICA)
await db.auth.signInWithPassword({ email, password })
const { data, error } = await db.from('pedidos').select('id, cliente(nombre)').limit(20)
```

La llave `anon` es pública y va en la aplicación. La `service_role` ignora las políticas: solo en
servidores propios.

| Sección | Para qué |
| --- | --- |
| Tablas, SQL, Base de datos | Datos, estructura, funciones, disparadores, índices, extensiones |
| Usuarios, Políticas | Quién entra y qué ve |
| Archivos | Depósitos, subida, enlaces |
| Funciones | Código TypeScript con su dirección, variables y registros |
| Tiempo real | Probar canales |
| Automatizar | Tareas a una hora, colas, avisos a otros sistemas |
| Secretos | Claves que usa el SQL |
| Registros, Asesor | Peticiones y revisiones de seguridad y rendimiento |

## 5. Correo

Sin correo no llegan las confirmaciones ni la recuperación de contraseña. En
`/etc/olimpobase/olimpobase.env`:

```
OB_SMTP_HOST=smtp.ejemplo.com
OB_SMTP_PORT=587
OB_SMTP_USER=usuario
OB_SMTP_PASSWORD=clave
OB_SMTP_FROM=Mi aplicación <no-responder@ejemplo.com>
```

```bash
systemctl restart olimpobase
```

## 6. Configuración

Todas las variables, con su valor por defecto y su explicación, están en
[`.env.example`](.env.example). Los valores en uso se ven en **Ajustes**. Un cambio se aplica al
reiniciar el servicio.

## 7. Respaldar y restaurar

Hay un respaldo diario a las 03:17; se conservan siete. Incluye base, archivos, configuración y la
llave de `vault`, con sus huellas. **Contiene todos los secretos:** trátelo como la propia
configuración.

```bash
olimpobase-ctl respaldar
```

```bash
olimpobase-ctl restaurar /var/backups/olimpobase/<fecha>
```

Restaurar comprueba las huellas y prepara la base aparte antes de cambiarla. La anterior queda como
`olimpobase_previa_<fecha>` hasta que decida borrarla. Los respaldos viven en el mismo contenedor: el
respaldo del clúster los lleva fuera del nodo.

## 8. Operación diaria

| Tarea | Comando |
| --- | --- |
| Estado | `olimpobase-ctl estado` |
| Registro del servicio | `journalctl -u olimpobase -n 100` |
| Usuario y contraseña del panel, llaves | `olimpobase-ctl credenciales` |
| Reiniciar | `systemctl restart olimpobase` |
| ¿Responde? | `curl -s localhost:8080/ready` |

## 9. Cambiar secretos

| Secreto | Procedimiento | Efecto |
| --- | --- | --- |
| Contraseña del panel | Editar `OB_PANEL_PASSWORD` (16 caracteres o más) y reiniciar | Cierra todas las sesiones del panel |
| Clave JWT | Editar `OB_JWT_SECRET` y reiniciar | Invalida las llaves y las sesiones; las variables de las funciones deben guardarse de nuevo |
| Contraseñas de PostgreSQL | Editarlas en el archivo y volver a ejecutar `instalar.sh` | Sin corte apreciable |

## 10. Solución de problemas

| Síntoma | Causa probable | Acción |
| --- | --- | --- |
| 401 o 403 al leer una tabla | Falta el permiso | Tablas › Estructura y acceso |
| Lista vacía sin error | RLS sin política que alcance la fila | Políticas |
| 404 en una tabla nueva | El esquema se recarga solo en un segundo | Reintentar; revisar que esté en `public` |
| 429 | Límite por IP | `OB_RATE_LIMIT_PER_SECOND`; tras un túnel, `OB_TRUST_PROXY_HEADERS=true` |
| 504 | Consulta lenta | Asesor › Consultas lentas; crear un índice |
| Función con `BOOT_ERROR` | El código no arranca | Funciones › Registros |
| No llegan cambios en vivo | La tabla no está marcada | Base de datos › Cambios en vivo |
| No llega el correo | Falta configurarlo | Sección 5; `journalctl -u olimpobase` |
| `migration … was modified` | Se editó una migración ya aplicada | Restaurar el archivo y crear una migración nueva |
| `vault key file … is missing` | Falta la llave | Copiarla desde el respaldo |

## 11. Desarrollo

Requisitos: Rust estable, Node 22, PostgreSQL 16 o 17 y Chrome.

```bash
eval "$(scripts/dev-db.sh start)"
```

```bash
export OB_TEST_DENO=$(deploy/obtener-deno.sh target/deno)
```

```bash
(cd panel && npm ci && npm test && npm run build)
```

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

```bash
(cd compat && npm ci) && cargo build && scripts/e2e.sh
```

Para trabajar en el panel: `cargo run -- serve` con un `.env` y, aparte, `npm run dev` en `panel/`.

Reglas:

- Todo identificador se valida contra el esquema y se cita; todo valor es un parámetro.
- Un cambio de comportamiento lleva una prueba contra PostgreSQL real.
- Una migración publicada no se edita: se crea otra.
- Un error se corrige en su causa, con prueba y entrada en `LECCIONES.md`. No se silencian avisos ni
  se omiten pruebas.
- Ningún secreto en código, pruebas, registros ni documentos.

## 12. Publicar una versión

1. Subir `version` en `Cargo.toml` y `panel/package.json`.
2. Fusionar en `master` con las comprobaciones en verde.
3. CI construye el paquete y publica `olimpobase-v<versión>` con `SHA256SUMS`. Una versión publicada
   no se reemplaza.

Localmente: `deploy/empaquetar.sh` deja lo mismo en `dist/`.
