import { Link } from 'wouter'
import { sql } from '../api'
import { bytes, count, when } from '../format'
import { useLoad } from '../hooks'
import { Empty, Marble, Ready, Table, Tag } from '../ui'

interface Facts {
  tables: number
  users: number
  objects: number
  size: number
  connections: number
  max_connections: number
  version: string
  started: string
  cache: number | null
}
interface Hour { hour: string; total: number; errors: number }

export function Home() {
  const facts = useLoad(
    () =>
      sql<Facts>(`select
        (select count(*)::int from pg_class c join pg_namespace n on n.oid = c.relnamespace
          where c.relkind in ('r','p') and n.nspname = 'public') as tables,
        (select count(*)::int from auth.users) as users,
        (select count(*)::int from storage.objects) as objects,
        pg_database_size(current_database()) as size,
        (select count(*)::int from pg_stat_activity where datname = current_database()) as connections,
        current_setting('max_connections')::int as max_connections,
        split_part(current_setting('server_version'), ' ', 1) as version,
        pg_postmaster_start_time() as started,
        (select round(100.0 * sum(blks_hit) / nullif(sum(blks_hit) + sum(blks_read), 0), 1)::float
          from pg_stat_database where datname = current_database()) as cache`).then((rows) => rows[0]!),
    [],
  )
  const traffic = useLoad(
    () =>
      sql<Hour>(`select h as hour, count(l.id)::int as total, count(l.id) filter (where l.status >= 500)::int as errors
        from generate_series(date_trunc('hour', now()) - interval '23 hours', date_trunc('hour', now()), interval '1 hour') h
        left join olimpo.request_logs l on l.at >= h and l.at < h + interval '1 hour'
        group by h order by h`),
    [],
  )
  const failures = useLoad(
    () => sql(`select at, method, path, status from olimpo.request_logs where status >= 500 order by at desc limit 8`),
    [],
  )
  return (
    <div className="page">
      <header className="banner">
        <Marble className="marble" />
        <h1>Olimpobase</h1>
        <p>{facts.data ? `PostgreSQL ${facts.data.version}, en marcha desde ${when(facts.data.started)}` : 'Su plataforma de datos'}</p>
      </header>
      <Ready of={facts}>
        {(f) => (
          <div className="figures">
            <Link href="/tablas"><strong>{count(f.tables)}</strong><span>Tablas</span></Link>
            <Link href="/usuarios"><strong>{count(f.users)}</strong><span>Usuarios</span></Link>
            <Link href="/archivos"><strong>{count(f.objects)}</strong><span>Archivos</span></Link>
            <Link href="/base"><strong>{bytes(f.size)}</strong><span>Tamaño de la base</span></Link>
            <Link href="/asesor"><strong>{f.connections} de {f.max_connections}</strong><span>Conexiones en uso</span></Link>
          </div>
        )}
      </Ready>
      <section className="section">
        <h2>Peticiones de las últimas 24 horas</h2>
        <Ready of={traffic}>
          {(hours) => {
            const top = Math.max(1, ...hours.map((h) => h.total))
            const total = hours.reduce((sum, h) => sum + h.total, 0)
            const errors = hours.reduce((sum, h) => sum + h.errors, 0)
            return (
              <>
                <div className="bars" role="img" aria-label={`${total} peticiones, ${errors} con error del servidor`}>
                  {hours.map((h) => (
                    <div key={h.hour} title={`${when(h.hour)}: ${count(h.total)} peticiones, ${count(h.errors)} con error`}>
                      <i className="errors" style={{ height: h.errors ? `${(100 * h.errors) / top}%` : 0, minHeight: h.errors ? 2 : 0 }} />
                      <i style={{ height: `${(100 * (h.total - h.errors)) / top}%` }} />
                    </div>
                  ))}
                </div>
                <p className="hint">{count(total)} peticiones; {count(errors)} con error del servidor, en dorado.</p>
              </>
            )
          }}
        </Ready>
      </section>
      <section className="section">
        <div className="spread"><h2>Errores recientes del servidor</h2><Link href="/registros">Ver los registros</Link></div>
        <Ready of={failures}>
          {(rows) =>
            rows.length === 0 ? (
              <Empty title="Ninguna petición ha fallado en los últimos siete días" />
            ) : (
              <Table rows={rows} columns={[
                { key: 'at', title: 'Hora', render: (r) => when(r.at) },
                { key: 'method', title: 'Método' },
                { key: 'path', title: 'Ruta', render: (r) => <code>{String(r.path)}</code> },
                { key: 'status', title: 'Estado', render: (r) => <Tag tone="bad">{String(r.status)}</Tag> },
              ]} />
            )
          }
        </Ready>
      </section>
    </div>
  )
}
