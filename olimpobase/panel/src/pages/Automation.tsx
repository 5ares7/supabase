import { useState } from 'react'
import { useLocation, useParams } from 'wouter'
import { id, lit, sql } from '../api'
import { INTERNAL } from '../catalog'
import { count, when } from '../format'
import { useLoad } from '../hooks'
import { Area, Button, Check, Confirm, Dialog, Input, Page, Ready, Select, Table, Tabs, Tag, useAction } from '../ui'

export function Automation() {
  const tab = useParams<{ tab?: string }>().tab ?? 'tareas'
  const [, go] = useLocation()
  return (
    <Page title="Automatizar">
      <Tabs label="Tipo de automatización" value={tab} onChange={(key) => go(`/automatizar/${key}`)} options={[['tareas', 'Tareas programadas'], ['colas', 'Colas'], ['avisos', 'Avisos a otros sistemas']]} />
      {tab === 'colas' ? <Queues /> : tab === 'avisos' ? <Webhooks /> : <Jobs />}
    </Page>
  )
}

interface Job { jobid: number; jobname: string | null; schedule: string; command: string; active: boolean; last: string | null; status: string | null }
const SCHEDULES: [string, string][] = [['* * * * *', 'Cada minuto'], ['*/15 * * * *', 'Cada 15 minutos'], ['0 * * * *', 'Cada hora'], ['0 6 * * *', 'Todos los días a las 6:00 UTC'], ['0 6 * * 1', 'Los lunes a las 6:00 UTC'], ['0 6 1 * *', 'El día 1 de cada mes']]

function Jobs() {
  const { run, busy } = useAction()
  const [form, setForm] = useState<Job | 'new'>()
  const [history, setHistory] = useState<Job>()
  const [dropping, setDropping] = useState<Job>()
  const jobs = useLoad(() => sql<Job>(`select j.jobid, j.jobname, j.schedule, j.command, j.active, d.start_time as last, d.status
    from cron.job j left join lateral (select start_time, status from cron.job_run_details d where d.jobid = j.jobid order by runid desc limit 1) d on true order by j.jobid`), [])
  return (
    <section className="section">
      <div className="spread"><p className="hint">Sentencias SQL que se ejecutan solas a una hora fija, en UTC.</p><Button tone="main" onClick={() => setForm('new')}>Programar tarea</Button></div>
      <Ready of={jobs}>
        {(rows) => <Table rows={rows} empty="No hay tareas programadas" onRow={setHistory} columns={[
          { key: 'jobname', title: 'Nombre', render: (j) => j.jobname ?? `Tarea ${j.jobid}` },
          { key: 'schedule', title: 'Cuándo', render: (j) => SCHEDULES.find(([s]) => s === j.schedule)?.[1] ?? <code>{j.schedule}</code> },
          { key: 'last', title: 'Última vez', render: (j) => j.last ? <>{when(j.last)} {j.status === 'failed' ? <Tag tone="bad">falló</Tag> : <Tag tone="good">bien</Tag>}</> : 'Aún no' },
          { key: 'active', title: 'Activa', render: (j) => <span onClick={(e) => e.stopPropagation()}><Check label={j.active ? 'Sí' : 'No'} checked={j.active} disabled={busy} onChange={() => void run(() => sql('update cron.job set active = $1 where jobid = $2', [!j.active, j.jobid]), j.active ? 'Tarea en pausa' : 'Tarea activa').then(jobs.reload)} /></span> },
          { key: 'edit', title: '', align: 'right', render: (j) => <span className="actions" onClick={(e) => e.stopPropagation()}><Button onClick={() => setForm(j)}>Editar</Button><Button onClick={() => setDropping(j)}>Borrar</Button></span> },
        ]} />}
      </Ready>
      {form && <JobForm job={form === 'new' ? undefined : form} onClose={() => setForm(undefined)} onDone={jobs.reload} />}
      {history && <JobHistory job={history} onClose={() => setHistory(undefined)} />}
      {dropping && <Confirm title="Borrar tarea" label="Borrar tarea" onClose={() => setDropping(undefined)} action={async () => { await sql(`select cron.unschedule(${dropping.jobid}::bigint)`); jobs.reload() }}><p>{dropping.jobname ?? `La tarea ${dropping.jobid}`} dejará de ejecutarse.</p></Confirm>}
    </section>
  )
}

function JobForm({ job, onClose, onDone }: { job?: Job; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState(job?.jobname ?? '')
  const [schedule, setSchedule] = useState(job?.schedule ?? '0 6 * * *')
  const [command, setCommand] = useState(job?.command ?? '')
  return (
    <Dialog wide title={job ? 'Editar tarea' : 'Programar tarea'} onClose={onClose} submit={{ label: job ? 'Guardar cambios' : 'Programar tarea', action: async () => {
      if (job) await sql(`select cron.alter_job(job_id := ${job.jobid}::bigint, schedule := ${lit(schedule)}, command := ${lit(command)})`)
      else await sql(`select cron.schedule(${lit(name)}, ${lit(schedule)}, ${lit(command)})`)
      onDone()
    } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} disabled={job !== undefined} required />
      <Input label="Cuándo" list="schedules" value={schedule} onChange={(e) => setSchedule(e.target.value)} required hint="Formato cron: minuto, hora, día, mes y día de la semana." />
      <datalist id="schedules">{SCHEDULES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}</datalist>
      <Area label="Qué ejecuta" value={command} onChange={(e) => setCommand(e.target.value)} required rows={6} placeholder="delete from public.sesiones where vence < now();" />
    </Dialog>
  )
}

function JobHistory({ job, onClose }: { job: Job; onClose: () => void }) {
  const runs = useLoad(() => sql(`select start_time, end_time, status, return_message from cron.job_run_details where jobid = ${job.jobid} order by runid desc limit 50`), [job.jobid])
  return (
    <Dialog wide title={job.jobname ?? `Tarea ${job.jobid}`} onClose={onClose}>
      <pre className="block">{job.command}</pre>
      <Ready of={runs}>{(rows) => <Table rows={rows} empty="Aún no se ha ejecutado" columns={[
        { key: 'start_time', title: 'Inicio', render: (r) => when(r.start_time) },
        { key: 'status', title: 'Resultado', render: (r) => (r.status === 'failed' ? <Tag tone="bad">falló</Tag> : <Tag tone="good">{r.status === 'running' ? 'en curso' : 'bien'}</Tag>) },
        { key: 'return_message', title: 'Mensaje' },
      ]} />}</Ready>
    </Dialog>
  )
}

interface Queue { queue_name: string; queue_length: number; oldest_msg_age_sec: number | null; total_messages: number }

function Queues() {
  const [creating, setCreating] = useState(false)
  const [open, setOpen] = useState<Queue>()
  const [dropping, setDropping] = useState<Queue>()
  const queues = useLoad(() => sql<Queue>('select queue_name, queue_length, oldest_msg_age_sec, total_messages from pgmq.metrics_all() order by 1'), [])
  return (
    <section className="section">
      <div className="spread"><p className="hint">Trabajos en espera que otro proceso toma de uno en uno, sin perder ninguno.</p><Button tone="main" onClick={() => setCreating(true)}>Crear cola</Button></div>
      <Ready of={queues}>
        {(rows) => <Table rows={rows} empty="No hay colas" onRow={setOpen} columns={[
          { key: 'queue_name', title: 'Nombre' },
          { key: 'queue_length', title: 'En espera', align: 'right', render: (q) => count(q.queue_length) },
          { key: 'oldest_msg_age_sec', title: 'El más antiguo espera', align: 'right', render: (q) => (q.oldest_msg_age_sec === null ? '' : `${count(q.oldest_msg_age_sec)} s`) },
          { key: 'total_messages', title: 'Total recibido', align: 'right', render: (q) => count(q.total_messages) },
          { key: 'drop', title: '', align: 'right', render: (q) => <Button onClick={(e) => { e.stopPropagation(); setDropping(q) }}>Borrar</Button> },
        ]} />}
      </Ready>
      {creating && <NewQueue onClose={() => setCreating(false)} onDone={queues.reload} />}
      {open && <QueueDialog queue={open} onClose={() => { setOpen(undefined); queues.reload() }} />}
      {dropping && <Confirm title={`Borrar ${dropping.queue_name}`} label="Borrar cola" type={dropping.queue_name} onClose={() => setDropping(undefined)} action={async () => { await sql('select pgmq.drop_queue($1)', [dropping.queue_name]); queues.reload() }}><p>Se pierden los mensajes en espera y los archivados.</p></Confirm>}
    </section>
  )
}

function NewQueue({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState('')
  return (
    <Dialog title="Crear cola" onClose={onClose} submit={{ label: 'Crear cola', action: async () => { await sql('select pgmq.create($1)', [name]); onDone() } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value.toLowerCase())} pattern="[a-z][a-z0-9_]{0,46}" required autoFocus hint="Minúsculas, números y guion bajo." />
    </Dialog>
  )
}

function QueueDialog({ queue, onClose }: { queue: Queue; onClose: () => void }) {
  const { run, busy } = useAction()
  const [message, setMessage] = useState('{}')
  const name = queue.queue_name
  const rows = useLoad(() => sql(`select msg_id, read_ct, enqueued_at, vt, message from pgmq.${id(`q_${name}`)} order by msg_id limit 50`), [name])
  return (
    <Dialog wide title={name} onClose={onClose}>
      <Ready of={rows}>{(list) => <Table rows={list} empty="La cola está vacía" columns={[
        { key: 'msg_id', title: 'Número' },
        { key: 'enqueued_at', title: 'Llegó', render: (r) => when(r.enqueued_at) },
        { key: 'read_ct', title: 'Intentos', align: 'right' },
        { key: 'message', title: 'Contenido', render: (r) => <code>{JSON.stringify(r.message)}</code> },
        { key: 'drop', title: '', render: (r) => <Button disabled={busy} onClick={() => void run(() => sql(`select pgmq.archive(${lit(name)}, ${r.msg_id}::bigint)`), 'Mensaje archivado').then(rows.reload)}>Archivar</Button> },
      ]} />}</Ready>
      <Area label="Mensaje nuevo" value={message} onChange={(e) => setMessage(e.target.value)} hint="En formato JSON." />
      <div className="actions">
        <Button tone="main" disabled={busy} onClick={() => void run(() => sql(`select pgmq.send(${lit(name)}, ${lit(message)}::jsonb)`), 'Mensaje enviado').then(rows.reload)}>Enviar</Button>
        <Button disabled={busy} onClick={() => void run(() => sql('select pgmq.purge_queue($1)', [name]), 'Cola vacía').then(rows.reload)}>Vaciar cola</Button>
      </div>
    </Dialog>
  )
}

interface Hook { schema: string; table: string; name: string; enabled: boolean; events: string; args: string[] }
const EVENTS = ['insert', 'update', 'delete'] as const
const EVENT_NAMES = { insert: 'Agregar', update: 'Cambiar', delete: 'Borrar' }

function Webhooks() {
  const { run, busy } = useAction()
  const [creating, setCreating] = useState(false)
  const [dropping, setDropping] = useState<Hook>()
  const hooks = useLoad(() => sql<Hook>(`select n.nspname as schema, c.relname as table, t.tgname as name, t.tgenabled <> 'D' as enabled,
      concat_ws(', ', case when t.tgtype & 4 > 0 then 'agregar' end, case when t.tgtype & 16 > 0 then 'cambiar' end, case when t.tgtype & 8 > 0 then 'borrar' end) as events,
      (select json_agg(a) from unnest(string_to_array(encode(t.tgargs, 'escape'), '\\000')) with ordinality x(a, i) where i <= t.tgnargs) as args
    from pg_trigger t join pg_class c on c.oid = t.tgrelid join pg_namespace n on n.oid = c.relnamespace
    where t.tgfoid = to_regproc('supabase_functions.http_request') and not t.tgisinternal order by 1, 2, 3`), [])
  const calls = useLoad(() => sql('select id, status_code, error_msg, created from net._http_response order by id desc limit 30'), [])
  const relation = (h: Hook) => `${id(h.schema)}.${id(h.table)}`
  return (
    <>
      <section className="section">
        <div className="spread"><p className="hint">Cuando una tabla cambia, el servidor avisa a la dirección que elija.</p><Button tone="main" onClick={() => setCreating(true)}>Crear aviso</Button></div>
        <Ready of={hooks}>
          {(rows) => <Table rows={rows} empty="No hay avisos" columns={[
            { key: 'name', title: 'Nombre' },
            { key: 'table', title: 'Tabla', render: (h) => `${h.schema}.${h.table}` },
            { key: 'events', title: 'Al' },
            { key: 'args', title: 'Avisa a', render: (h) => <code>{h.args?.[0]}</code> },
            { key: 'enabled', title: 'Activo', render: (h) => <Check label={h.enabled ? 'Sí' : 'No'} checked={h.enabled} disabled={busy} onChange={() => void run(() => sql(`alter table ${relation(h)} ${h.enabled ? 'disable' : 'enable'} trigger ${id(h.name)}`), h.enabled ? 'Aviso en pausa' : 'Aviso activo').then(hooks.reload)} /> },
            { key: 'drop', title: '', align: 'right', render: (h) => <Button onClick={() => setDropping(h)}>Borrar</Button> },
          ]} />}
        </Ready>
      </section>
      <section className="section">
        <div className="spread"><h2>Últimos envíos</h2><Button onClick={calls.reload}>Actualizar</Button></div>
        <Ready of={calls}>
          {(rows) => <Table rows={rows} empty="Aún no se ha enviado ninguno" columns={[
            { key: 'created', title: 'Hora', render: (r) => when(r.created) },
            { key: 'status_code', title: 'Respuesta', render: (r) => <Tag tone={Number(r.status_code) >= 200 && Number(r.status_code) < 300 ? 'good' : 'bad'}>{String(r.status_code ?? 'sin respuesta')}</Tag> },
            { key: 'error_msg', title: 'Error' },
          ]} />}
        </Ready>
      </section>
      {creating && <NewWebhook onClose={() => setCreating(false)} onDone={hooks.reload} />}
      {dropping && <Confirm title={`Borrar ${dropping.name}`} label="Borrar aviso" onClose={() => setDropping(undefined)} action={async () => { await sql(`drop trigger ${id(dropping.name)} on ${relation(dropping)}`); hooks.reload() }}><p>{dropping.args?.[0]} dejará de recibir los cambios de {dropping.table}.</p></Confirm>}
    </>
  )
}

function NewWebhook({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState('')
  const [table, setTable] = useState('')
  const [events, setEvents] = useState<Set<(typeof EVENTS)[number]>>(new Set(['insert']))
  const [url, setUrl] = useState('')
  const [headers, setHeaders] = useState('{"Content-Type": "application/json"}')
  const tables = useLoad(() => sql<{ full: string }>(`select format('%I.%I', schemaname, tablename) as full from pg_tables
    where schemaname not in ('pg_catalog', 'information_schema', ${INTERNAL.map(lit).join(', ')}) order by 1`), [])
  return (
    <Dialog title="Crear aviso" onClose={onClose} submit={{ label: 'Crear aviso', disabled: events.size === 0, action: async () => {
      let parsed: string
      try {
        parsed = JSON.stringify(JSON.parse(headers))
      } catch {
        throw new Error('Las cabeceras no son un JSON válido')
      }
      await sql(`create trigger ${id(name)} after ${[...events].join(' or ')} on ${table} for each row
        execute function supabase_functions.http_request(${lit(url)}, 'POST', ${lit(parsed)}, '{}', '5000')`)
      onDone()
    } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} required autoFocus />
      <Select label="Tabla" value={table} onChange={(e) => setTable(e.target.value)} required>
        <option value="" disabled>Elija una tabla</option>
        {tables.data?.map((t) => <option key={t.full}>{t.full}</option>)}
      </Select>
      <div className="field">
        <span>Avisar al</span>
        <div className="actions">{EVENTS.map((e) => <Check key={e} label={EVENT_NAMES[e]} checked={events.has(e)} onChange={() => { const next = new Set(events); if (!next.delete(e)) next.add(e); setEvents(next) }} />)}</div>
      </div>
      <Input label="Dirección" type="url" value={url} onChange={(e) => setUrl(e.target.value)} required placeholder="https://" />
      <Area label="Cabeceras" value={headers} onChange={(e) => setHeaders(e.target.value)} />
    </Dialog>
  )
}

