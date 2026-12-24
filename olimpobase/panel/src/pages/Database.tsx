import { useState, type ReactNode } from 'react'
import { useLocation, useParams } from 'wouter'
import { id, lit, sql, type Row } from '../api'
import { INTERNAL } from '../catalog'
import { bytes, count, when } from '../format'
import { useLoad } from '../hooks'
import { Button, Check, Confirm, Dialog, Page, Ready, Table, Tabs, Tag, useAction, type Column } from '../ui'

const internal = INTERNAL.map(lit).join(', ')
const visible = (column: string) => `${column} !~ '^pg_' and ${column} not in ('information_schema', ${internal})`
const code = (key: string) => (row: Row) => <code>{String(row[key] ?? '')}</code>

interface Listing {
  title: string
  lead?: string
  query: string
  columns: Column<Row>[]
  empty: string
  /** Statement that opens in the SQL editor to create one. */
  template?: string
  /** Definition shown when a row is chosen. */
  definition?: (row: Row) => string
  drop?: (row: Row) => string
}

const LISTINGS: Record<string, Listing> = {
  funciones: {
    title: 'Funciones',
    lead: 'Las del esquema public se llaman desde la API como rpc.',
    empty: 'No hay funciones propias',
    query: `select n.nspname as schema, p.proname as name, pg_get_function_identity_arguments(p.oid) as arguments,
      pg_get_function_result(p.oid) as result, l.lanname as language, p.prosecdef as definer, p.prokind = 'p' as procedure,
      pg_get_functiondef(p.oid) as definition
      from pg_proc p join pg_namespace n on n.oid = p.pronamespace join pg_language l on l.oid = p.prolang
      where ${visible('n.nspname')} and p.prokind in ('f', 'p')
        and not exists (select 1 from pg_depend d where d.objid = p.oid and d.deptype = 'e') order by 1, 2`,
    columns: [
      { key: 'name', title: 'Nombre', render: (r) => <>{String(r.schema)}.{String(r.name)} {Boolean(r.definer) && <Tag tone="warn">permisos del dueño</Tag>}</> },
      { key: 'arguments', title: 'Argumentos', render: code('arguments') },
      { key: 'result', title: 'Devuelve', render: code('result') },
      { key: 'language', title: 'Lenguaje' },
    ],
    definition: (r) => String(r.definition),
    drop: (r) => `drop ${r.procedure ? 'procedure' : 'function'} ${id(String(r.schema))}.${id(String(r.name))}(${r.arguments})`,
    template: `create or replace function public.saludar(nombre text)\nreturns text\nlanguage sql stable\nas $$\n  select 'Hola, ' || nombre\n$$;\n\ngrant execute on function public.saludar(text) to authenticated;`,
  },
  disparadores: {
    title: 'Disparadores',
    lead: 'Funciones que se ejecutan al cambiar una tabla.',
    empty: 'No hay disparadores propios',
    query: `select n.nspname as schema, c.relname as table, t.tgname as name, t.tgenabled <> 'D' as enabled, pg_get_triggerdef(t.oid, true) as definition
      from pg_trigger t join pg_class c on c.oid = t.tgrelid join pg_namespace n on n.oid = c.relnamespace
      where not t.tgisinternal and ${visible('n.nspname')} order by 1, 2, 3`,
    columns: [
      { key: 'name', title: 'Nombre' },
      { key: 'table', title: 'Tabla', render: (r) => `${r.schema}.${r.table}` },
      { key: 'enabled', title: 'Estado', render: (r) => (r.enabled ? <Tag tone="good">activo</Tag> : <Tag>pausado</Tag>) },
    ],
    definition: (r) => String(r.definition),
    drop: (r) => `drop trigger ${id(String(r.name))} on ${id(String(r.schema))}.${id(String(r.table))}`,
    template: `create or replace function public.marcar_cambio() returns trigger\nlanguage plpgsql as $$\nbegin\n  new.updated_at := now();\n  return new;\nend $$;\n\ncreate trigger marcar_cambio before update on public.mi_tabla\n  for each row execute function public.marcar_cambio();`,
  },
  indices: {
    title: 'Índices',
    empty: 'No hay índices',
    query: `select s.schemaname as schema, s.relname as table, s.indexrelname as name, s.idx_scan as scans, pg_relation_size(s.indexrelid) as size,
      i.indisprimary or i.indisunique as unique, i.indisvalid as valid, pg_get_indexdef(s.indexrelid) as definition
      from pg_stat_user_indexes s join pg_index i on i.indexrelid = s.indexrelid
      where ${visible('s.schemaname')} order by 1, 2, 3`,
    columns: [
      { key: 'name', title: 'Nombre', render: (r) => <>{String(r.name)} {!r.valid && <Tag tone="bad">inválido</Tag>}</> },
      { key: 'table', title: 'Tabla', render: (r) => `${r.schema}.${r.table}` },
      { key: 'unique', title: 'Único', render: (r) => (r.unique ? 'Sí' : 'No') },
      { key: 'scans', title: 'Usos', align: 'right', render: (r) => count(r.scans) },
      { key: 'size', title: 'Tamaño', align: 'right', render: (r) => bytes(r.size) },
    ],
    definition: (r) => String(r.definition),
    drop: (r) => `drop index ${id(String(r.schema))}.${id(String(r.name))}`,
    template: 'create index concurrently on public.mi_tabla (mi_columna);',
  },
  tipos: {
    title: 'Listas de valores',
    lead: 'Tipos enum: una columna solo admite uno de sus valores.',
    empty: 'No hay listas de valores',
    query: `select n.nspname as schema, t.typname as name, string_agg(e.enumlabel, ', ' order by e.enumsortorder) as values
      from pg_type t join pg_enum e on e.enumtypid = t.oid join pg_namespace n on n.oid = t.typnamespace
      where ${visible('n.nspname')} group by 1, 2 order by 1, 2`,
    columns: [{ key: 'name', title: 'Nombre', render: (r) => `${r.schema}.${r.name}` }, { key: 'values', title: 'Valores' }],
    drop: (r) => `drop type ${id(String(r.schema))}.${id(String(r.name))}`,
    template: `create type public.estado as enum ('pendiente', 'activo', 'cerrado');`,
  },
  roles: {
    title: 'Roles',
    lead: 'La API usa anon, authenticated y service_role.',
    empty: 'No hay roles',
    query: `select r.rolname as name, r.rolcanlogin as login, r.rolsuper as super, r.rolbypassrls as bypass,
      (select count(*) from pg_stat_activity a where a.usename = r.rolname) as connections
      from pg_roles r where r.rolname !~ '^pg_' order by 1`,
    columns: [
      { key: 'name', title: 'Nombre' },
      { key: 'login', title: 'Puede conectarse', render: (r) => (r.login ? 'Sí' : 'No') },
      { key: 'bypass', title: 'Permisos especiales', render: (r) => <>{Boolean(r.super) && <Tag tone="bad">administrador</Tag>} {Boolean(r.bypass) && <Tag tone="warn">ignora RLS</Tag>}</> },
      { key: 'connections', title: 'Conexiones', align: 'right' },
    ],
  },
  migraciones: {
    title: 'Migraciones',
    lead: 'Cambios de la plataforma aplicados a esta base. Se aplican solos al actualizar.',
    empty: 'No hay migraciones',
    query: 'select name, applied_at, left(checksum, 12) as checksum from olimpo.migrations order by name',
    columns: [
      { key: 'name', title: 'Nombre' }, { key: 'applied_at', title: 'Aplicada', render: (r) => when(r.applied_at) },
      { key: 'checksum', title: 'Huella', render: code('checksum') },
    ],
  },
}

const TABS: [string, string][] = [
  ['funciones', 'Funciones'], ['disparadores', 'Disparadores'], ['indices', 'Índices'], ['tipos', 'Listas de valores'],
  ['extensiones', 'Extensiones'], ['publicaciones', 'Cambios en vivo'], ['roles', 'Roles'], ['actividad', 'Actividad'], ['migraciones', 'Migraciones'],
]

export function DatabasePage() {
  const tab = useParams<{ tab?: string }>().tab ?? 'funciones'
  const [, go] = useLocation()
  const listing = LISTINGS[tab]
  return (
    <Page title="Base de datos">
      <Tabs label="Objetos de la base" value={tab} options={TABS} onChange={(key) => go(`/base/${key}`)} />
      {listing ? <ListingView key={tab} listing={listing} />
        : tab === 'extensiones' ? <Extensions />
        : tab === 'publicaciones' ? <Publications />
        : <Sessions />}
    </Page>
  )
}

function Section({ title, lead, action, children }: { title: string; lead?: string; action?: ReactNode; children: ReactNode }) {
  return (
    <section className="section">
      <div className="spread"><h2>{title}</h2>{action}</div>
      {lead && <p className="hint">{lead}</p>}
      {children}
    </section>
  )
}

function ListingView({ listing }: { listing: Listing }) {
  const [, go] = useLocation()
  const rows = useLoad(() => sql(listing.query), [listing.query])
  const [open, setOpen] = useState<Row>()
  const [dropping, setDropping] = useState<Row>()
  const inEditor = (statement: string) => {
    try {
      localStorage.setItem('olimpo-sql', statement)
    } catch {
      // The editor opens with its previous content.
    }
    go('/sql')
  }
  return (
    <Section title={listing.title} lead={listing.lead} action={listing.template && <Button onClick={() => inEditor(listing.template!)}>Crear con SQL</Button>}>
      <Ready of={rows}>
        {(data) => <Table rows={data} columns={listing.columns} empty={listing.empty} onRow={listing.definition || listing.drop ? setOpen : undefined} />}
      </Ready>
      {open && (
        <Dialog wide title={String(open.name)} onClose={() => setOpen(undefined)}>
          {listing.definition && <pre className="block">{listing.definition(open)}</pre>}
          <div className="actions">
            {listing.definition && <Button onClick={() => inEditor(listing.definition!(open))}>Abrir en SQL</Button>}
            {listing.drop && <Button tone="danger" onClick={() => { setDropping(open); setOpen(undefined) }}>Borrar</Button>}
          </div>
        </Dialog>
      )}
      {dropping && (
        <Confirm title={`Borrar ${dropping.name}`} label="Borrar" onClose={() => setDropping(undefined)} action={async () => { await sql(listing.drop!(dropping)); rows.reload() }}>
          <p>Se ejecutará:</p><pre className="block">{listing.drop!(dropping)}</pre>
        </Confirm>
      )}
    </Section>
  )
}

function Extensions() {
  const { run, busy } = useAction()
  const [search, setSearch] = useState('')
  const [removing, setRemoving] = useState<string>()
  const rows = useLoad(
    () => sql<{ name: string; installed: string | null; version: string; comment: string }>(
      'select name, installed_version as installed, default_version as version, comment from pg_available_extensions order by installed_version is null, name'),
    [],
  )
  return (
    <Section title="Extensiones" action={<input className="input input-inline" type="search" placeholder="Buscar" aria-label="Buscar extensiones" value={search} onChange={(e) => setSearch(e.target.value)} />}>
      <Ready of={rows}>
        {(data) => (
          <Table rows={data.filter((r) => `${r.name} ${r.comment}`.toLowerCase().includes(search.toLowerCase()))} columns={[
            { key: 'name', title: 'Nombre', render: (r) => <strong>{r.name}</strong> },
            { key: 'comment', title: 'Para qué sirve' },
            { key: 'version', title: 'Versión', render: (r) => r.installed ?? r.version },
            { key: 'installed', title: '', align: 'right', render: (r) => r.installed
              ? <Button disabled={busy || r.name === 'plpgsql'} onClick={() => setRemoving(r.name)}>Quitar</Button>
              : <Button disabled={busy} onClick={() => void run(() => sql(`create extension ${id(r.name)} with schema extensions cascade`), `${r.name} instalada`).then(rows.reload)}>Instalar</Button> },
          ]} />
        )}
      </Ready>
      {removing && (
        <Confirm title={`Quitar ${removing}`} label="Quitar" onClose={() => setRemoving(undefined)} action={async () => { await sql(`drop extension ${id(removing)}`); rows.reload() }}>
          <p>Si alguna tabla o función la usa, no se quitará.</p>
        </Confirm>
      )}
    </Section>
  )
}

/** Tables whose changes are sent to realtime subscribers. */
function Publications() {
  const { run, busy } = useAction()
  const rows = useLoad(
    () => sql<{ schema: string; name: string; published: boolean; identity: string }>(
      `select n.nspname as schema, c.relname as name, c.relreplident as identity,
         exists (select 1 from pg_publication_tables p where p.pubname = 'supabase_realtime' and p.schemaname = n.nspname and p.tablename = c.relname) as published
       from pg_class c join pg_namespace n on n.oid = c.relnamespace
       where c.relkind in ('r', 'p') and not c.relispartition and ${visible('n.nspname')} order by 1, 2`),
    [],
  )
  return (
    <Section title="Cambios en vivo" lead="Las aplicaciones suscritas reciben cada cambio de las tablas marcadas, si las políticas RLS les permiten ver la fila.">
      <Ready of={rows}>
        {(data) => (
          <Table rows={data} empty="No hay tablas" columns={[
            { key: 'name', title: 'Tabla', render: (r) => `${r.schema}.${r.name}` },
            { key: 'published', title: 'Enviar cambios', render: (r) => (
              <Check label={r.published ? 'Sí' : 'No'} checked={r.published} disabled={busy} onChange={() =>
                void run(() => sql(`alter publication supabase_realtime ${r.published ? 'drop' : 'add'} table ${id(r.schema)}.${id(r.name)}`),
                  r.published ? 'Los cambios ya no se envían' : 'Los cambios se enviarán en vivo').then(rows.reload)} />
            ) },
            { key: 'identity', title: 'Incluir la fila anterior', render: (r) => (
              <Check label={r.identity === 'f' ? 'Sí' : 'No'} checked={r.identity === 'f'} disabled={busy} onChange={() =>
                void run(() => sql(`alter table ${id(r.schema)}.${id(r.name)} replica identity ${r.identity === 'f' ? 'default' : 'full'}`), 'Guardado').then(rows.reload)} />
            ) },
          ]} />
        )}
      </Ready>
    </Section>
  )
}

function Sessions() {
  const { run, busy } = useAction()
  const rows = useLoad(
    () => sql<Row & { pid: number }>(`select pid, usename as role, application_name as app, state, wait_event_type = 'Lock' as blocked,
      pg_blocking_pids(pid)::text as blockers, round(extract(epoch from now() - query_start)::numeric, 1) as seconds, left(query, 400) as query
      from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid() and backend_type = 'client backend'
      order by state = 'active' desc, query_start desc`),
    [],
  )
  return (
    <Section title="Actividad" lead="Conexiones abiertas y lo último que ejecutó cada una." action={<Button onClick={rows.reload}>Actualizar</Button>}>
      <Ready of={rows}>
        {(data) => (
          <Table rows={data} empty="No hay otras conexiones" columns={[
            { key: 'role', title: 'Rol' },
            { key: 'state', title: 'Estado', render: (r) => r.blocked ? <Tag tone="bad">espera a {String(r.blockers)}</Tag> : r.state === 'active' ? <Tag tone="good">trabajando</Tag> : <Tag>{r.state === 'idle' ? 'en espera' : String(r.state ?? '')}</Tag> },
            { key: 'seconds', title: 'Desde hace', align: 'right', render: (r) => `${r.seconds} s` },
            { key: 'query', title: 'Consulta', render: code('query') },
            { key: 'pid', title: '', render: (r) => r.state === 'active' && <Button disabled={busy} onClick={() => void run(() => sql(`select pg_cancel_backend(${r.pid})`), 'Consulta cancelada').then(rows.reload)}>Cancelar</Button> },
          ]} />
        )}
      </Ready>
    </Section>
  )
}

