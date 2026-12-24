import { useState } from 'react'
import { panel } from '../api'
import { columns as loadColumns, tables as loadTables } from '../catalog'
import { useLoad } from '../hooks'
import { Button, CopyButton, Empty, Page, Ready, Select, Table, Tabs } from '../ui'

interface Keys { url: string; anon: string; service_role: string }

export function ApiDocs() {
  const keys = useLoad(() => panel<Keys>('keys'), [])
  return (
    <Page title="API" lead="Dirección, llaves y ejemplos para conectar sus aplicaciones.">
      <Ready of={keys}>{(k) => <><KeyList keys={k} /><Examples keys={k} /></>}</Ready>
    </Page>
  )
}

function KeyList({ keys }: { keys: Keys }) {
  const [shown, setShown] = useState(false)
  return (
    <section className="section">
      <h2>Conexión</h2>
      <dl className="facts">
        <dt>Dirección</dt><dd><code>{keys.url}</code> <CopyButton value={keys.url} /></dd>
        <dt>Llave pública</dt><dd><code>{keys.anon}</code> <CopyButton value={keys.anon} /><p className="hint">Va en la aplicación. Solo alcanza lo que permitan los permisos y las políticas.</p></dd>
        <dt>Llave del servidor</dt>
        <dd>
          {shown ? <><code>{keys.service_role}</code> <CopyButton value={keys.service_role} /></> : <Button onClick={() => setShown(true)}>Mostrar llave</Button>}
          <p className="hint">Ignora las políticas. Nunca la ponga en una página web ni en una aplicación móvil.</p>
        </dd>
      </dl>
    </section>
  )
}

const Snippet = ({ title, code }: { title: string; code: string }) => (
  <div className="stack"><div className="spread"><h3>{title}</h3><CopyButton value={code} /></div><pre className="block">{code}</pre></div>
)

function Examples({ keys }: { keys: Keys }) {
  const [lang, setLang] = useState<'js' | 'curl'>('js')
  const list = useLoad(() => loadTables('public'), [])
  const [chosen, setChosen] = useState('')
  const table = chosen || list.data?.[0]?.name || ''
  const columns = useLoad(() => (table ? loadColumns('public', table) : Promise.resolve([])), [table])
  const names = columns.data?.map((c) => c.name) ?? []
  const key = columns.data?.find((c) => c.primary)?.name ?? names[0] ?? 'id'
  const body = Object.fromEntries((columns.data ?? []).filter((c) => !c.default && !c.identity && !c.generated).slice(0, 3).map((c) => [c.name, /int|numeric|double|real/.test(c.type) ? 1 : c.type === 'boolean' ? true : 'texto']))
  const data = JSON.stringify(body)
  const curl = (method: string, path: string, extra = '') => `curl${method === 'GET' ? '' : ` -X ${method}`} '${keys.url}${path}' \\\n  -H "apikey: $LLAVE_PUBLICA"${extra}`
  const send = ` \\\n  -H 'content-type: application/json' \\\n  -d '${data.replaceAll("'", "'\\''")}'`
  return (
    <section className="section">
      <h2>Ejemplos</h2>
      <Tabs label="Lenguaje" value={lang} onChange={setLang} options={[['js', 'JavaScript'], ['curl', 'Línea de comandos']]} />
      {lang === 'js' && <Snippet title="Conectar" code={`import { createClient } from '@supabase/supabase-js'\n\nconst db = createClient('${keys.url}', LLAVE_PUBLICA)`} />}
      <Ready of={list}>
        {(tables) => tables.length === 0 ? <Empty title="Cree una tabla en public para ver sus ejemplos" /> : (
          <>
            <Select label="Tabla" value={table} onChange={(e) => setChosen(e.target.value)}>{tables.map((t) => <option key={t.name}>{t.name}</option>)}</Select>
            <Table rows={columns.data ?? []} columns={[
              { key: 'name', title: 'Columna' }, { key: 'type', title: 'Tipo', render: (c) => <code>{c.type}</code> },
              { key: 'nullable', title: 'Obligatoria', render: (c) => (c.nullable || c.default || c.identity ? 'No' : 'Sí') },
            ]} />
            {lang === 'js' ? (
              <>
                <Snippet title="Leer" code={`const { data, error } = await db\n  .from('${table}')\n  .select('${names.slice(0, 4).join(', ')}')\n  .order('${key}')\n  .limit(20)`} />
                <Snippet title="Agregar" code={`const { data, error } = await db.from('${table}').insert(${data}).select()`} />
                <Snippet title="Cambiar" code={`const { error } = await db.from('${table}').update(${data}).eq('${key}', 1)`} />
                <Snippet title="Borrar" code={`const { error } = await db.from('${table}').delete().eq('${key}', 1)`} />
                <Snippet title="Seguir los cambios" code={`db.channel('cambios')\n  .on('postgres_changes', { event: '*', schema: 'public', table: '${table}' }, console.log)\n  .subscribe()`} />
              </>
            ) : (
              <>
                <Snippet title="Leer" code={curl('GET', `/rest/v1/${table}?select=${names.slice(0, 4).join(',')}&order=${key}&limit=20`)} />
                <Snippet title="Agregar" code={curl('POST', `/rest/v1/${table}`, send)} />
                <Snippet title="Cambiar" code={curl('PATCH', `/rest/v1/${table}?${key}=eq.1`, send)} />
                <Snippet title="Borrar" code={curl('DELETE', `/rest/v1/${table}?${key}=eq.1`)} />
              </>
            )}
          </>
        )}
      </Ready>
    </section>
  )
}
