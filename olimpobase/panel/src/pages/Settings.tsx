import { panel } from '../api'
import { useLoad } from '../hooks'
import { Page, Ready } from '../ui'

const NAMES: Record<string, string> = {
  general: 'General', auth: 'Usuarios y acceso', storage: 'Archivos', realtime: 'Tiempo real', functions: 'Funciones',
  OB_EXTERNAL_URL: 'Dirección pública', OB_DB_SCHEMA: 'Esquema expuesto por la API', OB_MAX_ROWS: 'Máximo de filas por lectura',
  OB_STATEMENT_TIMEOUT_MS: 'Tiempo máximo de una consulta (ms)', OB_BODY_LIMIT_BYTES: 'Tamaño máximo de una petición (bytes)',
  OB_RATE_LIMIT_PER_SECOND: 'Peticiones por segundo y por IP', OB_CORS_ORIGINS: 'Sitios web que pueden llamar a la API',
  OB_SITE_URL: 'Sitio al que vuelven los enlaces de correo', OB_REDIRECT_URLS: 'Otras direcciones permitidas', OB_DISABLE_SIGNUP: 'Registro cerrado',
  OB_AUTOCONFIRM: 'Registro sin confirmar el correo', OB_PASSWORD_MIN_LENGTH: 'Longitud mínima de la contraseña',
  OB_ACCESS_TOKEN_TTL_SECS: 'Duración de la sesión corta (s)', OB_SMTP_HOST: 'Servidor de correo',
  OB_SECURE_EMAIL_CHANGE: 'Cambiar de correo exige aprobar desde el actual', OB_REQUIRE_REAUTHENTICATION: 'Cambiar la contraseña exige un código',
  OB_ANONYMOUS_USERS: 'Usuarios anónimos', OB_OAUTH: 'Proveedores externos', OB_SMS_HOOK_URL: 'Servicio que envía los SMS',
  OB_ACCESS_TOKEN_HOOK: 'Función que ajusta los datos de la sesión',
  OB_STORAGE_MAX_OBJECT_BYTES: 'Tamaño máximo de un archivo (bytes)', OB_REALTIME_POSTGRES_CHANGES: 'Cambios de tablas en vivo',
  OB_REALTIME_MAX_CONNECTIONS: 'Máximo de conexiones',
  OB_DENO: 'Programa que las ejecuta', OB_FUNCTIONS_TIMEOUT_SECS: 'Tiempo máximo por petición (s)', OB_FUNCTIONS_MEMORY_MB: 'Memoria máxima (MB)',
}
const show = (value: unknown) => (value === null || value === '' ? 'Sin configurar' : value === true ? 'Sí' : value === false ? 'No' : Array.isArray(value) ? value.join(', ') || 'Ninguno' : String(value))

export function SettingsPage() {
  const settings = useLoad(() => panel<Record<string, Record<string, unknown> | string>>('settings'), [])
  return (
    <Page title="Ajustes" lead="Valores con los que arrancó el servidor. Se cambian en /etc/olimpobase/olimpobase.env y se aplican al reiniciar el servicio.">
      <Ready of={settings}>
        {({ version, ...groups }) => (
          <>
            {Object.entries(groups).map(([group, values]) => (
              <section key={group} className="section">
                <h2>{NAMES[group] ?? group}</h2>
                <dl className="facts">
                  {Object.entries(values).map(([name, value]) => <div key={name} style={{ display: 'contents' }}><dt title={name}>{NAMES[name] ?? name}</dt><dd>{show(value)} <span className="hint"><code>{name}</code></span></dd></div>)}
                </dl>
              </section>
            ))}
            <p className="hint">Olimpo, sobre Olimpobase {String(version)}</p>
          </>
        )}
      </Ready>
    </Page>
  )
}
