import { useState } from 'react'
import { id, lit, sql, type Row } from '../api'
import { INTERNAL } from '../catalog'
import { count } from '../format'
import { useLoad } from '../hooks'
import { Button, Confirm, Empty, Page, Ready, Table, Tabs, Tag, useAction } from '../ui'

const hidden = `('pg_catalog', 'information_schema', 'pg_toast', ${INTERNAL.map(lit).join(', ')})`
interface Finding { target: string; fix: string | null }
interface Rule { title: string; why: string; tone: 'bad' | 'warn'; query: string; kind: 'security' | 'speed' }

const RULES: Rule[] = [
  {
    kind: 'security', tone: 'bad', title: 'Tablas abiertas sin RLS',
    why: 'La API llega a estas tablas y nada filtra sus filas: quien tenga la llave pública las ve o cambia todas.',
    query: `select format('%I.%I', n.nspname, c.relname) as target, format('alter table %I.%I enable row level security', n.nspname, c.relname) as fix
      from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind in ('r', 'p') and not c.relrowsecurity and n.nspname not in ${hidden}
      and has_schema_privilege('anon', n.oid, 'usage') and (has_table_privilege('anon', c.oid, 'select, insert, update, delete') or has_table_privilege('authenticated', c.oid, 'select, insert, update, delete'))`,
  },
  {
    kind: 'security', tone: 'bad', title: 'Vistas que se saltan las políticas',
    why: 'Una vista lee con los permisos de su dueño, salvo que se indique lo contrario.',
    query: `select format('%I.%I', n.nspname, c.relname) as target, format('alter view %I.%I set (security_invoker = on)', n.nspname, c.relname) as fix
      from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind = 'v' and n.nspname not in ${hidden}
      and not coalesce(c.reloptions::text ~* 'security_invoker=(on|true)', false) and (has_table_privilege('anon', c.oid, 'select') or has_table_privilege('authenticated', c.oid, 'select'))
      and not exists (select 1 from pg_depend d where d.objid = c.oid and d.deptype = 'e')`,
  },
  {
    kind: 'security', tone: 'warn', title: 'Funciones con permisos del dueño y ruta de búsqueda libre',
    why: 'Otro usuario podría colocar un objeto con el mismo nombre y lograr que la función lo use.',
    query: `select p.oid::regprocedure::text as target, format('alter function %s set search_path = %L', p.oid::regprocedure, '') as fix
      from pg_proc p join pg_namespace n on n.oid = p.pronamespace where p.prosecdef and n.nspname not in ${hidden}
      and not coalesce(array_to_string(p.proconfig, ',') ~ 'search_path=', false) and not exists (select 1 from pg_depend d where d.objid = p.oid and d.deptype = 'e')`,
  },
  {
    kind: 'security', tone: 'warn', title: 'Tablas con RLS y sin políticas',
    why: 'Solo el servidor ve sus filas. Es correcto si así lo quería.',
    query: `select format('%I.%I', n.nspname, c.relname) as target, null as fix from pg_class c join pg_namespace n on n.oid = c.relnamespace
      where c.relkind in ('r', 'p') and c.relrowsecurity and n.nspname not in ${hidden} and not exists (select 1 from pg_policy p where p.polrelid = c.oid)`,
  },
  {
    kind: 'speed', tone: 'warn', title: 'Relaciones sin índice',
    why: 'Borrar o buscar por esta relación recorre la tabla completa.',
    query: `select k.conrelid::regclass::text || ' (' || a.attname || ')' as target, format('create index on %s (%I)', k.conrelid::regclass, a.attname) as fix
      from pg_constraint k join pg_class c on c.oid = k.conrelid join pg_namespace n on n.oid = c.relnamespace join pg_attribute a on a.attrelid = k.conrelid and a.attnum = k.conkey[1]
      where k.contype = 'f' and n.nspname not in ${hidden} and not exists (select 1 from pg_index i where i.indrelid = k.conrelid and i.indkey[0] = k.conkey[1])`,
  },
  {
    kind: 'speed', tone: 'warn', title: 'Tablas sin clave primaria',
    why: 'Sin ella no se pueden editar filas desde el panel ni seguir sus cambios en vivo.',
    query: `select format('%I.%I', n.nspname, c.relname) as target, null as fix from pg_class c join pg_namespace n on n.oid = c.relnamespace
      where c.relkind in ('r', 'p') and not c.relispartition and n.nspname not in ${hidden} and not exists (select 1 from pg_index i where i.indrelid = c.oid and i.indisprimary)`,
  },
  {
    kind: 'speed', tone: 'warn', title: 'Políticas que repiten el cálculo en cada fila',
    why: 'auth.uid() sin (select …) se evalúa una vez por fila en lugar de una vez por consulta.',
    query: `select format('%I.%I: %s', schemaname, tablename, policyname) as target, null as fix from pg_policies
      where schemaname not in ('pg_catalog', 'information_schema') and schemaname not in ${hidden}
      and regexp_replace(concat_ws(' ', qual, with_check), 'select\\s+auth\\.\\w+\\(\\)', '', 'gi') ~ 'auth\\.\\w+\\(\\)'`,
  },
  {
    kind: 'speed', tone: 'warn', title: 'Índices que nadie usa',
    why: 'Ocupan espacio y frenan las escrituras. Compruebe que la base lleve varios días en uso antes de borrarlos.',
    query: `select format('%I.%I', s.schemaname, s.indexrelname) as target, format('drop index %I.%I', s.schemaname, s.indexrelname) as fix
      from pg_stat_user_indexes s join pg_index i on i.indexrelid = s.indexrelid where s.idx_scan = 0 and not i.indisunique and s.schemaname not in ${hidden}
      and pg_relation_size(s.indexrelid) > 1048576`,
  },
]

export function Advisor() {
  const [tab, setTab] = useState<'security' | 'speed' | 'queries'>('security')
  return (
    <Page title="Asesor" lead="Revisa la base y propone correcciones.">
      <Tabs label="Tipo de revisión" value={tab} onChange={setTab} options={[['security', 'Seguridad'], ['speed', 'Rendimiento'], ['queries', 'Consultas lentas']]} />
      {tab === 'queries' ? <SlowQueries /> : <Findings key={tab} kind={tab} />}
    </Page>
  )
}

function Findings({ kind }: { kind: Rule['kind'] }) {
  const [fixing, setFixing] = useState<Finding & { title: string }>()
  const found = useLoad(
    () => Promise.all(RULES.filter((r) => r.kind === kind).map(async (rule) => ({ rule, findings: await sql<Finding>(rule.query) }))),
    [kind],
  )
  return (
    <Ready of={found}>
      {(all) => {
        const pending = all.filter((f) => f.findings.length > 0)
        return (
          <>
            {pending.length === 0 && <Empty title="No hay nada que corregir"><p>Se hicieron {all.length} revisiones.</p></Empty>}
            {pending.map(({ rule, findings }) => (
              <section key={rule.title} className="section">
                <h2>{rule.title} <Tag tone={rule.tone}>{findings.length}</Tag></h2>
                <p className="hint">{rule.why}</p>
                <Table rows={findings} columns={[
                  { key: 'target', title: 'Dónde', render: (f) => <code>{f.target}</code> },
                  { key: 'fix', title: '', align: 'right', render: (f) => f.fix && <Button onClick={() => setFixing({ ...f, title: rule.title })}>Corregir</Button> },
                ]} />
              </section>
            ))}
            {fixing && <Confirm title={fixing.title} label="Aplicar corrección" onClose={() => setFixing(undefined)} action={async () => { await sql(fixing.fix!); found.reload() }}><p>Se ejecutará:</p><pre className="block">{fixing.fix}</pre></Confirm>}
          </>
        )
      }}
    </Ready>
  )
}

function SlowQueries() {
  const { run, busy } = useAction()
  const installed = useLoad(() => sql<{ schema: string }>(`select n.nspname as schema from pg_extension e join pg_namespace n on n.oid = e.extnamespace where extname = 'pg_stat_statements'`), [])
  const schema = installed.data?.[0]?.schema
  const rows = useLoad<Row[]>(
    () => schema ? sql(`select query, calls, round(total_exec_time::numeric) as total, round(mean_exec_time::numeric, 2) as mean, rows
      from ${id(schema)}.pg_stat_statements where dbid = (select oid from pg_database where datname = current_database()) and query !~* '^(begin|commit|rollback|discard|set|show)'
      order by total_exec_time desc limit 50`) : Promise.resolve([]),
    [schema],
  )
  return (
    <Ready of={installed}>
      {() => schema ? (
        <section className="section">
          <div className="spread"><p className="hint">Ordenadas por el tiempo total que han ocupado.</p><Button disabled={busy} onClick={() => void run(() => sql(`select ${id(schema)}.pg_stat_statements_reset()`), 'Medición reiniciada').then(rows.reload)}>Reiniciar medición</Button></div>
          <Ready of={rows}>{(list) => <Table rows={list} empty="Aún no hay mediciones" columns={[
            { key: 'query', title: 'Consulta', render: (r) => <code>{String(r.query).slice(0, 600)}</code> },
            { key: 'calls', title: 'Veces', align: 'right', render: (r) => count(r.calls) },
            { key: 'mean', title: 'Promedio', align: 'right', render: (r) => `${r.mean} ms` },
            { key: 'total', title: 'Total', align: 'right', render: (r) => `${count(r.total)} ms` },
          ]} />}</Ready>
        </section>
      ) : (
        <Empty title="La medición de consultas no está activada">
          <p>Usa la extensión pg_stat_statements, que PostgreSQL debe cargar al arrancar.</p>
          <Button disabled={busy} onClick={() => void run(() => sql('create extension pg_stat_statements with schema extensions'), 'Medición activada').then(installed.reload)}>Activar</Button>
        </Empty>
      )}
    </Ready>
  )
}
