import { Download, Play, Save, Trash2 } from 'lucide-react'
import { useCallback, useEffect, useState } from 'react'
import { useLocation, useParams } from 'wouter'
import { sql, type Row } from '../api'
import { Editor } from '../editor'
import { count, csv, download, when } from '../format'
import { useLoad, useStored } from '../hooks'
import { Button, Confirm, Dialog, Empty, Input, Problem, Ready, Results, useToast } from '../ui'

interface Saved { id: number; name: string; content: string; updated_at: string }

export function Sql() {
  const selected = Number(useParams<{ query?: string }>().query) || undefined
  const [, go] = useLocation()
  const toast = useToast()
  const [draft, setDraft] = useStored('olimpo-sql', 'select now();')
  const [text, setText] = useState(draft)
  const [result, setResult] = useState<{ rows?: Row[]; plan?: string; error?: Error; ms: number }>()
  const [running, setRunning] = useState(false)
  const [dialog, setDialog] = useState<'save' | 'delete'>()
  const saved = useLoad(() => sql<Saved>('select * from olimpo.saved_queries order by name'), [])
  const current = saved.data?.find((q) => q.id === selected)
  const names = useLoad(
    async () => {
      const rows = await sql<{ t: string; c: string[] }>(`select table_schema || '.' || table_name as t, json_agg(column_name::text) as c
        from information_schema.columns where table_schema not in ('pg_catalog', 'information_schema') group by 1`)
      return Object.fromEntries(rows.flatMap(({ t, c }) => (t.startsWith('public.') ? [[t.slice(7), c], [t, c]] : [[t, c]])) as [string, string[]][])
    },
    [],
  )
  useEffect(() => {
    if (current) setText(current.content)
  }, [current?.id])

  const run = useCallback(async (query: string, explain = false) => {
    if (!query.trim()) return
    setRunning(true)
    const started = performance.now()
    try {
      const rows = await sql(explain ? `begin; explain (analyze, buffers) ${query.trim().replace(/;$/, '')}; rollback` : query)
      const ms = performance.now() - started
      setResult(explain ? { plan: rows.map((r) => r['QUERY PLAN']).join('\n'), ms } : { rows, ms })
    } catch (error) {
      setResult({ error: error as Error, ms: performance.now() - started })
    } finally {
      setRunning(false)
    }
  }, [])

  return (
    <div className="bench">
      <aside className="bench-side">
        <h1>SQL</h1>
        <Button onClick={() => { go('/sql'); setText('') }}>Consulta nueva</Button>
        <Ready of={saved}>
          {(list) =>
            list.length === 0 ? <p className="hint">Las consultas que guarde aparecen aquí.</p> : (
              <ul className="list">
                {list.map((q) => (
                  <li key={q.id}><button type="button" title={when(q.updated_at)} aria-current={q.id === selected ? 'true' : undefined} onClick={() => go(`/sql/${q.id}`)}>{q.name}</button></li>
                ))}
              </ul>
            )
          }
        </Ready>
      </aside>
      <div className="bench-main">
        <div className="bench-bar">
          <Button tone="main" disabled={running} onClick={() => void run(text)} title="Ctrl + Enter. Con texto seleccionado, solo ejecuta esa parte"><Play size={15} />{running ? 'Ejecutando…' : 'Ejecutar'}</Button>
          <Button disabled={running} onClick={() => void run(text, true)} title="Ejecuta la consulta y deshace sus cambios">Medir</Button>
          <Button onClick={() => {
            if (!current) return setDialog('save')
            void sql('update olimpo.saved_queries set content = $1, updated_at = now() where id = $2', [text, current.id])
              .then(() => { toast('Consulta guardada'); saved.reload() }, (e: Error) => toast(e.message, true))
          }}><Save size={15} />Guardar</Button>
          {current && <Button tone="quiet" aria-label="Borrar consulta guardada" onClick={() => setDialog('delete')}><Trash2 size={16} /></Button>}
          <span className="hint grow">{current?.name}</span>
          {result?.rows && result.rows.length > 0 && (
            <Button onClick={() => download('resultado.csv', csv(Object.keys(result.rows![0]!), result.rows!), 'text/csv')}><Download size={15} />CSV</Button>
          )}
        </div>
        <div className="sql">
          <Editor language="sql" label="Consulta SQL" value={text} schema={names.data}
            onChange={(value) => { setText(value); if (!current) setDraft(value) }}
            onRun={(selection) => void run(selection || text)} />
          <div className="bench-foot">
            {result ? `${result.error ? 'Falló' : result.rows ? `${count(result.rows.length)} filas` : 'Plan'} en ${Math.round(result.ms)} ms` : 'Se ejecuta como administrador, sin políticas RLS'}
          </div>
          <div className="sql-results">
            {result?.error && <Problem error={result.error} />}
            {result?.plan !== undefined && <pre className="block">{result.plan}</pre>}
            {result?.rows && <Results rows={result.rows} />}
            {!result && <Empty title="El resultado aparecerá aquí"><p>Ctrl + Enter ejecuta la consulta.</p></Empty>}
          </div>
        </div>
      </div>
      {dialog === 'save' && (
        <SaveQuery onClose={() => setDialog(undefined)} onSave={async (name) => {
          const rows = await sql<{ id: number }>('insert into olimpo.saved_queries (name, content) values ($1, $2) returning id', [name, text])
          saved.reload()
          go(`/sql/${rows[0]!.id}`)
        }} />
      )}
      {dialog === 'delete' && current && (
        <Confirm title={`Borrar ${current.name}`} label="Borrar consulta" onClose={() => setDialog(undefined)} action={async () => {
          await sql('delete from olimpo.saved_queries where id = $1', [current.id])
          go('/sql')
          saved.reload()
        }}><p>Solo se borra la consulta guardada; los datos no cambian.</p></Confirm>
      )}
    </div>
  )
}

function SaveQuery({ onClose, onSave }: { onClose: () => void; onSave: (name: string) => Promise<void> }) {
  const [name, setName] = useState('')
  return (
    <Dialog title="Guardar consulta" onClose={onClose} submit={{ label: 'Guardar', action: () => onSave(name) }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} required maxLength={200} autoFocus />
    </Dialog>
  )
}
