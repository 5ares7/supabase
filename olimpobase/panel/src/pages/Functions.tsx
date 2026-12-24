import { Play } from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link, useLocation, useParams } from 'wouter'
import { json, panel } from '../api'
import { Editor } from '../editor'
import { when } from '../format'
import { useLoad } from '../hooks'
import { Area, Button, Check, Confirm, CopyButton, Dialog, Empty, Input, Ready, Select, Table, Tabs, Tag, useAction } from '../ui'

interface Fn { slug: string; verify_jwt: boolean; version: number; updated_at: string; running: boolean }
interface FnDetail extends Fn { source: string }
interface FnLog { at: string; level: string; message: string }

const STARTER = `// Recibe una petición web y devuelve una respuesta.
Deno.serve(async (req: Request) => {
  const { nombre = 'mundo' } = await req.json().catch(() => ({}))
  return Response.json({ mensaje: \`Hola, \${nombre}\` })
})
`

export function Functions() {
  const slug = useParams<{ slug?: string }>().slug
  const [, go] = useLocation()
  const [dialog, setDialog] = useState<'new' | 'secrets'>()
  const list = useLoad(() => panel<{ available: boolean; functions: Fn[] }>('functions'), [])
  const current = list.data?.functions.find((f) => f.slug === slug)
  return (
    <div className="bench">
      <aside className="bench-side">
        <h1>Funciones</h1>
        <Button onClick={() => setDialog('new')}>Crear función</Button>
        <Button onClick={() => setDialog('secrets')}>Variables secretas</Button>
        <Ready of={list}>
          {({ available, functions }) => (
            <>
              {!available && <p className="problem">Este servidor no tiene instalado Deno, así que las funciones no se pueden ejecutar.</p>}
              <ul className="list">
                {functions.map((f) => <li key={f.slug}><Link href={`/funciones/${f.slug}`} aria-current={f.slug === slug ? 'page' : undefined}>{f.slug}{f.running && <Tag tone="good">activa</Tag>}</Link></li>)}
              </ul>
            </>
          )}
        </Ready>
      </aside>
      {current ? <FunctionView key={current.slug} fn={current} onChange={list.reload} onGone={() => { list.reload(); go('/funciones') }} /> : (
        <div className="bench-main">
          <Empty title={list.data?.functions.length ? 'Elija una función' : 'Aún no hay funciones'}>
            <p>Código TypeScript que corre en el servidor y responde en una dirección propia.</p>
            <Button tone="main" onClick={() => setDialog('new')}>Crear función</Button>
          </Empty>
        </div>
      )}
      {dialog === 'new' && <NewFunction onClose={() => setDialog(undefined)} onDone={(created) => { list.reload(); go(`/funciones/${created}`) }} />}
      {dialog === 'secrets' && <Secrets onClose={() => setDialog(undefined)} />}
    </div>
  )
}

function NewFunction({ onClose, onDone }: { onClose: () => void; onDone: (slug: string) => void }) {
  const [slug, setSlug] = useState('')
  return (
    <Dialog title="Crear función" onClose={onClose} submit={{ label: 'Crear función', action: async () => {
      await panel(`functions/${slug}`, json('PUT', { source: STARTER, verify_jwt: true, create: true }))
      onDone(slug)
    } }}>
      <Input label="Nombre" value={slug} onChange={(e) => setSlug(e.target.value.toLowerCase())} pattern="[a-z][a-z0-9_\-]{0,62}" required autoFocus hint="Minúsculas, números y guiones. Será parte de la dirección." />
    </Dialog>
  )
}

function FunctionView({ fn, onChange, onGone }: { fn: Fn; onChange: () => void; onGone: () => void }) {
  const { run, busy } = useAction()
  const [tab, setTab] = useState<'code' | 'logs'>('code')
  const [source, setSource] = useState<string>()
  const [verify, setVerify] = useState(fn.verify_jwt)
  const [dialog, setDialog] = useState<'test' | 'delete'>()
  const detail = useLoad(() => panel<FnDetail>(`functions/${fn.slug}`), [fn.slug])
  const logs = useLoad(() => panel<FnLog[]>(`functions/${fn.slug}/logs`), [fn.slug, tab])
  const keys = useLoad(() => panel<{ url: string }>('keys'), [])
  useEffect(() => {
    if (detail.data && source === undefined) setSource(detail.data.source)
  }, [detail.data])
  const dirty = detail.data !== undefined && (source !== detail.data.source || verify !== detail.data.verify_jwt)
  const address = `${keys.data?.url ?? ''}/functions/v1/${fn.slug}`
  return (
    <div className="bench-main">
      <div className="bench-bar">
        <h2>{fn.slug}</h2>
        <Button tone="main" disabled={busy || !dirty} onClick={() => void run(() => panel(`functions/${fn.slug}`, json('PUT', { source, verify_jwt: verify })), 'Función publicada').then((ok) => { if (ok) { detail.reload(); onChange() } })}>Publicar</Button>
        <Button onClick={() => setDialog('test')} disabled={dirty} title={dirty ? 'Publique los cambios antes de probar' : undefined}><Play size={15} />Probar</Button>
        <Check label="Exigir sesión o llave" checked={verify} onChange={(e) => setVerify(e.target.checked)} />
        <span className="grow" />
        <Button onClick={() => setDialog('delete')}>Borrar</Button>
      </div>
      <div className="bench-bar" style={{ paddingBlock: 0 }}>
        <Tabs label="Vista de la función" value={tab} onChange={setTab} options={[['code', 'Código'], ['logs', 'Registros']]} />
        <span className="grow" />
        <code>{address}</code><CopyButton value={address} label="Copiar dirección" />
      </div>
      {tab === 'code' ? (
        <Ready of={detail}>{() => <div className="grow" style={{ minHeight: 0 }}><Editor language="typescript" label={`Código de ${fn.slug}`} value={source ?? ''} onChange={setSource} /></div>}</Ready>
      ) : (
        <Ready of={logs}>
          {(rows) => <Table rows={rows} empty="Esta función aún no ha escrito nada" columns={[
            { key: 'at', title: 'Hora', render: (r) => when(r.at) },
            { key: 'level', title: 'Origen', render: (r) => (r.level === 'error' ? <Tag tone="bad">error</Tag> : <Tag>salida</Tag>) },
            { key: 'message', title: 'Mensaje', render: (r) => <code>{r.message}</code> },
          ]} />}
        </Ready>
      )}
      <div className="bench-foot">Versión {fn.version}, publicada {when(fn.updated_at)}{dirty && '. Hay cambios sin publicar.'}</div>
      {dialog === 'test' && <TryFunction slug={fn.slug} onClose={() => setDialog(undefined)} />}
      {dialog === 'delete' && (
        <Confirm title={`Borrar ${fn.slug}`} label="Borrar función" type={fn.slug} onClose={() => setDialog(undefined)} action={async () => { await panel(`functions/${fn.slug}`, { method: 'DELETE' }); onGone() }}>
          <p>Su dirección dejará de responder.</p>
        </Confirm>
      )}
    </div>
  )
}

function TryFunction({ slug, onClose }: { slug: string; onClose: () => void }) {
  const [method, setMethod] = useState('POST')
  const [body, setBody] = useState('{ "nombre": "Olimpo" }')
  const [answer, setAnswer] = useState<{ status: number; text: string; ms: number }>()
  const { run, busy } = useAction()
  return (
    <Dialog wide title={`Probar ${slug}`} onClose={onClose}>
      <Select label="Método" value={method} onChange={(e) => setMethod(e.target.value)}>{['GET', 'POST', 'PUT', 'PATCH', 'DELETE'].map((m) => <option key={m}>{m}</option>)}</Select>
      {method !== 'GET' && <Area label="Contenido" value={body} onChange={(e) => setBody(e.target.value)} />}
      <div><Button tone="main" disabled={busy} onClick={() => void run(async () => {
        const started = performance.now()
        const res = await fetch(`/panel/api/service/functions/v1/${slug}`, { method, headers: { 'content-type': 'application/json' }, body: method === 'GET' ? undefined : body })
        setAnswer({ status: res.status, text: await res.text(), ms: Math.round(performance.now() - started) })
      })}>{busy ? 'Enviando…' : 'Enviar'}</Button></div>
      {answer && (
        <div className="stack">
          <p><Tag tone={answer.status < 400 ? 'good' : 'bad'}>{answer.status}</Tag> en {answer.ms} ms</p>
          <pre className="block">{answer.text || 'Respuesta vacía'}</pre>
        </div>
      )}
    </Dialog>
  )
}

function Secrets({ onClose }: { onClose: () => void }) {
  const { run, busy } = useAction()
  const [name, setName] = useState('')
  const [value, setValue] = useState('')
  const list = useLoad(() => panel<{ name: string; updated_at: string }[]>('function-secrets'), [])
  return (
    <Dialog wide title="Variables secretas" onClose={onClose}>
      <p className="hint">Todas las funciones las leen con Deno.env.get. El valor se guarda cifrado y no se vuelve a mostrar.</p>
      <Ready of={list}>
        {(rows) => rows.length === 0 ? <p>Aún no hay variables.</p> : <Table rows={rows} columns={[
          { key: 'name', title: 'Nombre', render: (r) => <code>{r.name}</code> },
          { key: 'updated_at', title: 'Cambiada', render: (r) => when(r.updated_at) },
          { key: 'drop', title: '', align: 'right', render: (r) => <Button disabled={busy} onClick={() => void run(() => panel(`function-secrets/${r.name}`, { method: 'DELETE' }), 'Variable borrada').then(list.reload)}>Borrar</Button> },
        ]} />}
      </Ready>
      <div className="pair">
        <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value.toUpperCase())} />
        <Input label="Valor" type="password" autoComplete="off" value={value} onChange={(e) => setValue(e.target.value)} />
      </div>
      <div><Button tone="main" disabled={busy || !name || !value} onClick={() => void run(() => panel(`function-secrets/${name}`, json('PUT', { value })), 'Variable guardada').then((ok) => { if (ok) { setName(''); setValue(''); list.reload() } })}>Guardar variable</Button></div>
    </Dialog>
  )
}
