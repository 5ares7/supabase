import { ArrowDown, ArrowUp, Download, Filter, Plus, RefreshCw, Trash2, X } from 'lucide-react'
import { useEffect, useMemo, useState } from 'react'
import { Link, useLocation, useParams } from 'wouter'
import { id, lit, sql, type Row } from '../api'
import { access, columns as loadColumns, editable, schemas, tables as loadTables, TYPES, type Access, type ColumnInfo, type TableInfo } from '../catalog'
import { cell, count, csv, download } from '../format'
import { useLoad, type Loaded } from '../hooks'
import { Button, Check, Confirm, Dialog, Empty, Input, Problem, Ready, Select, Table, Tabs, Tag, useAction, Value } from '../ui'

const PAGE = 100

export function Tables() {
  const params = useParams<{ schema?: string; table?: string }>()
  const schema = decodeURIComponent(params.schema ?? 'public')
  const name = params.table && decodeURIComponent(params.table)
  const [, go] = useLocation()
  const [search, setSearch] = useState('')
  const [creating, setCreating] = useState(false)
  const all = useLoad(schemas, [])
  const list = useLoad(() => loadTables(schema), [schema])
  const table = list.data?.find((t) => t.name === name)
  return (
    <div className="bench">
      <aside className="bench-side">
        <h1>Tablas</h1>
        <select className="input" aria-label="Esquema" value={schema} onChange={(e) => go(`/tablas/${encodeURIComponent(e.target.value)}`)}>
          {(all.data ?? [schema]).map((s) => <option key={s}>{s}</option>)}
        </select>
        <Button onClick={() => setCreating(true)}><Plus size={16} />Crear tabla</Button>
        <input className="input" type="search" placeholder="Buscar" aria-label="Buscar tablas" value={search} onChange={(e) => setSearch(e.target.value)} />
        <Ready of={list}>
          {(items) => (
            <ul className="list">
              {items.filter((t) => t.name.toLowerCase().includes(search.toLowerCase())).map((t) => (
                <li key={t.name}>
                  <Link href={`/tablas/${encodeURIComponent(schema)}/${encodeURIComponent(t.name)}`} aria-current={t.name === name ? 'page' : undefined}>
                    {t.name}
                    {(t.kind === 'v' || t.kind === 'm') && <Tag>vista</Tag>}
                    {editable(t) && !t.rls && (t.anon || t.authenticated) && <Tag tone="warn">sin RLS</Tag>}
                  </Link>
                </li>
              ))}
            </ul>
          )}
        </Ready>
      </aside>
      {table ? (
        <TableView key={`${schema}.${table.name}`} table={table} refresh={list.reload} />
      ) : (
        <div className="bench-main">
          {name && list.data ? (
            <Empty title={`No hay una tabla llamada ${name} en ${schema}`} />
          ) : (
            <Empty title={list.data?.length === 0 ? 'Este esquema aún no tiene tablas' : 'Elija una tabla de la lista'}>
              <Button tone="main" onClick={() => setCreating(true)}>Crear tabla</Button>
            </Empty>
          )}
        </div>
      )}
      {creating && (
        <CreateTable schema={schema} onClose={() => setCreating(false)} onCreated={(created) => {
          list.reload()
          go(`/tablas/${encodeURIComponent(schema)}/${encodeURIComponent(created)}`)
        }} />
      )}
    </div>
  )
}

type View = 'rows' | 'structure'

function TableView({ table, refresh }: { table: TableInfo; refresh: () => void }) {
  const [view, setView] = useState<View>('rows')
  const columns = useLoad(() => loadColumns(table.schema, table.name), [table.schema, table.name])
  return (
    <div className="bench-main">
      <div className="bench-bar" style={{ paddingBottom: 0 }}>
        <h2>{table.name}</h2>
        <Tabs label="Vista de la tabla" value={view} onChange={setView} options={[['rows', 'Filas'], ['structure', 'Estructura y acceso']]} />
      </div>
      <Ready of={columns}>
        {(loaded) => view === 'rows' ? <Rows table={table} columns={loaded} /> : <Structure table={table} columns={columns} refresh={refresh} />}
      </Ready>
    </div>
  )
}

const OPERATORS: [string, string][] = [
  ['=', 'es igual a'], ['<>', 'es distinto de'], ['>', 'es mayor que'], ['>=', 'es mayor o igual a'], ['<', 'es menor que'],
  ['<=', 'es menor o igual a'], ['ilike', 'contiene'], ['is null', 'está vacío'], ['is not null', 'no está vacío'],
]
interface Condition { column: string; operator: string; value: string }

function where(conditions: Condition[], columns: ColumnInfo[]): string {
  const parts = conditions.map(({ column, operator, value }) => {
    if (operator.startsWith('is ')) return `${id(column)} ${operator}`
    if (operator === 'ilike') return `${id(column)}::text ilike ${lit(`%${value.replace(/[\\%_]/g, '\\$&')}%`)}`
    const type = columns.find((c) => c.name === column)?.type ?? 'text'
    return `${id(column)} ${operator} ${lit(value)}::${type}`
  })
  return parts.length ? ` where ${parts.join(' and ')}` : ''
}

function Rows({ table, columns }: { table: TableInfo; columns: ColumnInfo[] }) {
  const { run, busy } = useAction()
  const keys = columns.filter((c) => c.primary)
  const canEdit = editable(table) && keys.length > 0
  const target = `${id(table.schema)}.${id(table.name)}`
  const [offset, setOffset] = useState(0)
  const [sort, setSort] = useState<{ column: string; desc: boolean }>()
  const [conditions, setConditions] = useState<Condition[]>([])
  const [filtering, setFiltering] = useState(false)
  const [picked, setPicked] = useState<Set<number>>(new Set())
  const [editing, setEditing] = useState<{ row: number; column: string }>()
  const [form, setForm] = useState<Row | 'new'>()
  const [deleting, setDeleting] = useState(false)

  const order = sort
    ? ` order by t.${id(sort.column)}${sort.desc ? ' desc nulls last' : ''}`
    : keys.length ? ` order by ${keys.map((k) => `t.${id(k.name)}`).join(', ')}` : ''
  const source = `${target} as t${where(conditions, columns)}`
  // Text keeps numbers and dates exactly as Postgres prints them. The order
  // names the table because a bare name would mean the text column.
  const select = columns.map((c) => `${id(c.name)}::text as ${id(c.name)}`).join(', ')
  const rows = useLoad(
    async () => {
      const [data, total] = await Promise.all([
        sql(`select ${select || '1'} from ${source}${order} limit ${PAGE} offset ${offset}`),
        sql<{ n: number }>(`select count(*) as n from ${source}`),
      ])
      return { data, total: Number(total[0]?.n ?? 0) }
    },
    [source, order, offset],
  )
  useEffect(() => setPicked(new Set()), [rows.data])
  useEffect(() => setOffset(0), [source])

  const match = (row: Row) =>
    keys.map((k) => `${id(k.name)} = ${lit(String(row[k.name]))}::${k.type}`).join(' and ')
  const saveCell = async (row: Row, column: ColumnInfo, text: string | null) => {
    setEditing(undefined)
    if (text === row[column.name]) return
    const value = text === null ? 'null' : `${lit(text)}::${column.type}`
    if (await run(() => sql(`update ${target} set ${id(column.name)} = ${value} where ${match(row)}`), 'Cambio guardado')) rows.reload()
  }

  return (
    <>
      <div className="bench-bar">
        {editable(table) && <Button tone="main" onClick={() => setForm('new')}><Plus size={16} />Agregar fila</Button>}
        <Button onClick={() => setFiltering(!filtering)} aria-expanded={filtering}>
          <Filter size={15} />Filtrar{conditions.length > 0 && ` (${conditions.length})`}
        </Button>
        <Button onClick={() => void run(async () => {
          const data = await sql(`select ${select || '1'} from ${source}${order} limit 100000`)
          download(`${table.name}.csv`, csv(columns.map((c) => c.name), data), 'text/csv')
        })} disabled={busy}><Download size={15} />CSV</Button>
        <Button tone="quiet" aria-label="Volver a cargar" onClick={rows.reload}><RefreshCw size={16} /></Button>
        {picked.size > 0 && <Button tone="danger" onClick={() => setDeleting(true)}><Trash2 size={15} />Borrar {picked.size}</Button>}
        {editable(table) && !canEdit && <span className="hint">Sin clave primaria no se pueden editar las filas.</span>}
      </div>
      {filtering && <Filters columns={columns} value={conditions} onApply={setConditions} />}
      <Problem error={rows.error} />
      {rows.data && rows.data.data.length === 0 && (
        <Empty title={conditions.length ? 'Ninguna fila cumple el filtro' : 'La tabla está vacía'}>
          {editable(table) && !conditions.length && <Button onClick={() => setForm('new')}>Agregar fila</Button>}
        </Empty>
      )}
      {rows.data && rows.data.data.length > 0 && (
        <div className="table-wrap data" aria-busy={rows.loading}>
          <table className="table">
            <thead>
              <tr>
                {canEdit && (
                  <th>
                    <input type="checkbox" aria-label="Elegir todas" checked={picked.size === rows.data.data.length}
                      onChange={(e) => setPicked(new Set(e.target.checked ? rows.data!.data.keys() : []))} />
                  </th>
                )}
                {columns.map((c) => (
                  <th key={c.name} aria-sort={sort?.column === c.name ? (sort.desc ? 'descending' : 'ascending') : undefined}>
                    <button type="button" onClick={() => setSort(sort?.column !== c.name ? { column: c.name, desc: false } : sort.desc ? undefined : { ...sort, desc: true })}>
                      {c.name}{' '}
                      {sort?.column === c.name && (sort.desc ? <ArrowDown size={13} /> : <ArrowUp size={13} />)}
                      <small>{c.type}{c.primary && ', clave'}</small>
                    </button>
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.data.data.map((row, index) => (
                <tr key={index}>
                  {canEdit && (
                    <td>
                      <input type="checkbox" aria-label="Elegir fila" checked={picked.has(index)} onChange={() => {
                        const next = new Set(picked)
                        if (!next.delete(index)) next.add(index)
                        setPicked(next)
                      }} />
                    </td>
                  )}
                  {columns.map((c) =>
                    editing?.row === index && editing.column === c.name ? (
                      <td key={c.name} className="editing">
                        <input className="edit" autoFocus defaultValue={cell(row[c.name])} aria-label={c.name}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter') void saveCell(row, c, e.currentTarget.value)
                            if (e.key === 'Escape') setEditing(undefined)
                          }}
                          onBlur={() => setEditing(undefined)} />
                      </td>
                    ) : (
                      <td key={c.name} title={cell(row[c.name])}
                        onDoubleClick={() => {
                          if (!canEdit || c.generated) return
                          // Long or multi-line values need the full form.
                          if (cell(row[c.name]).length > 80 || cell(row[c.name]).includes('\n') || c.type === 'jsonb') setForm(row)
                          else setEditing({ row: index, column: c.name })
                        }}>
                        <Value value={row[c.name]} />
                      </td>
                    ),
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <div className="bench-foot">
        <span className="grow">
          {rows.data ? `${count(rows.data.total)} ${rows.data.total === 1 ? 'fila' : 'filas'}` : 'Cargando…'}
          {canEdit && '. Doble clic en una celda para editarla: Enter guarda, Escape cancela.'}
        </span>
        <Button disabled={offset === 0} onClick={() => setOffset(offset - PAGE)}>Anteriores</Button>
        <Button disabled={!rows.data || offset + PAGE >= rows.data.total} onClick={() => setOffset(offset + PAGE)}>Siguientes</Button>
        {canEdit && picked.size === 1 && <Button onClick={() => setForm(rows.data!.data[[...picked][0]!])}>Editar fila</Button>}
      </div>
      {form && (
        <RowForm columns={columns} row={form === 'new' ? undefined : form} onClose={() => setForm(undefined)}
          onSave={async (values) => {
            const names = Object.keys(values)
            const expression = (name: string) => {
              const value = values[name]
              return value === null || value === undefined ? 'null' : `${lit(value)}::${columns.find((c) => c.name === name)!.type}`
            }
            if (form === 'new') {
              await sql(names.length
                ? `insert into ${target} (${names.map(id).join(', ')}) values (${names.map(expression).join(', ')})`
                : `insert into ${target} default values`)
            } else if (names.length) {
              await sql(`update ${target} set ${names.map((n) => `${id(n)} = ${expression(n)}`).join(', ')} where ${match(form)}`)
            }
            rows.reload()
          }} />
      )}
      {deleting && (
        <Confirm title="Borrar filas" label={`Borrar ${picked.size}`} onClose={() => setDeleting(false)}
          action={async () => {
            await sql(`delete from ${target} where ${[...picked].map((i) => `(${match(rows.data!.data[i]!)})`).join(' or ')}`)
            rows.reload()
          }}>
          <p>Se borrarán {picked.size} filas de {table.name}. No se puede deshacer.</p>
        </Confirm>
      )}
    </>
  )
}

function Filters({ columns, value, onApply }: { columns: ColumnInfo[]; value: Condition[]; onApply: (value: Condition[]) => void }) {
  const fresh = (): Condition => ({ column: columns[0]?.name ?? '', operator: '=', value: '' })
  const [draft, setDraft] = useState(value.length ? value : [fresh()])
  const change = (index: number, patch: Partial<Condition>) => setDraft(draft.map((c, i) => (i === index ? { ...c, ...patch } : c)))
  return (
    <form className="bench-bar" onSubmit={(e) => { e.preventDefault(); onApply(draft) }}>
      {draft.map((condition, index) => (
        <span key={index} className="actions">
          <select className="input input-inline" aria-label="Columna" value={condition.column} onChange={(e) => change(index, { column: e.target.value })}>
            {columns.map((c) => <option key={c.name}>{c.name}</option>)}
          </select>
          <select className="input input-inline" aria-label="Condición" value={condition.operator} onChange={(e) => change(index, { operator: e.target.value })}>
            {OPERATORS.map(([key, label]) => <option key={key} value={key}>{label}</option>)}
          </select>
          {!condition.operator.startsWith('is ') && (
            <input className="input input-inline" aria-label="Valor" value={condition.value} onChange={(e) => change(index, { value: e.target.value })} />
          )}
          <Button tone="quiet" aria-label="Quitar condición" onClick={() => {
            const next = draft.filter((_, i) => i !== index)
            setDraft(next.length ? next : [fresh()])
            if (!next.length) onApply([])
          }}><X size={15} /></Button>
        </span>
      ))}
      <Button onClick={() => setDraft([...draft, fresh()])}>Otra condición</Button>
      <Button type="submit" tone="main">Aplicar</Button>
    </form>
  )
}

/** Values left untouched are not sent, so defaults apply. */
function RowForm({ columns, row, onClose, onSave }: { columns: ColumnInfo[]; row?: Row; onClose: () => void; onSave: (values: Record<string, string | null>) => Promise<void> }) {
  const [values, setValues] = useState<Record<string, string | null>>({})
  const set = (name: string, value: string | null) => setValues({ ...values, [name]: value })
  return (
    <Dialog title={row ? 'Editar fila' : 'Agregar fila'} onClose={onClose} submit={{ label: row ? 'Guardar cambios' : 'Agregar fila', action: () => onSave(values) }}>
      {columns.filter((c) => !c.generated).map((c) => {
        const touched = c.name in values
        const current = touched ? values[c.name] : row ? (row[c.name] as string | null) : undefined
        const props = {
          label: c.name,
          value: current ?? '',
          placeholder: current === null ? 'NULL' : !row && (c.default ?? (c.identity ? 'automático' : '')) || undefined,
          hint: (
            <span className="spread">
              <span>{c.type}{c.references && `, apunta a ${c.references}`}{!c.nullable && !c.default && !c.identity && ', obligatorio'}</span>
              {c.nullable && current !== null && <button type="button" className="btn btn-quiet" onClick={() => set(c.name, null)}>Dejar en NULL</button>}
            </span>
          ),
        }
        const options = c.type === 'boolean' ? ['true', 'false'] : c.values
        if (options) {
          return (
            <Select key={c.name} {...props} onChange={(e) => set(c.name, e.target.value)}>
              <option value="" disabled>{props.placeholder ?? 'Elija un valor'}</option>
              {options.map((option) => <option key={option}>{option}</option>)}
            </Select>
          )
        }
        const long = c.type.startsWith('json') || c.type === 'text'
        return long
          ? <div key={c.name}><LongInput {...props} onText={(text) => set(c.name, text)} /></div>
          : <Input key={c.name} {...props} onChange={(e) => set(c.name, e.target.value)} />
      })}
    </Dialog>
  )
}
function LongInput({ onText, label, hint, ...rest }: { onText: (text: string) => void; label: string; hint: React.ReactNode; value: string; placeholder?: string }) {
  return (
    <div className="field">
      <label>
        {label}
        <textarea className="input" rows={2} style={{ minHeight: 60 }} {...rest} onChange={(e) => onText(e.target.value)} />
      </label>
      <div className="hint">{hint}</div>
    </div>
  )
}

function Structure({ table, columns, refresh }: { table: TableInfo; columns: Loaded<ColumnInfo[]>; refresh: () => void }) {
  const { run, busy } = useAction()
  const [, go] = useLocation()
  const [dialog, setDialog] = useState<'column' | 'rename' | 'drop' | ColumnInfo>()
  const target = `${id(table.schema)}.${id(table.name)}`
  const owned = editable(table)
  const level: Access = table.anon ? 'read' : table.authenticated ? 'signed' : 'none'
  const constraints = useLoad(
    () => sql(`select conname as name, pg_get_constraintdef(oid) as definition from pg_constraint where conrelid = ${lit(target)}::regclass order by contype desc, conname`),
    [target],
  )
  const change = async (statement: string, done: string) => {
    if (await run(() => sql(statement), done)) {
      refresh()
      columns.reload()
      constraints.reload()
    }
  }
  return (
    <div className="page">
      <section className="section">
        <div className="spread">
          <h2>Columnas</h2>
          {owned && <Button onClick={() => setDialog('column')}><Plus size={16} />Agregar columna</Button>}
        </div>
        <Table rows={columns.data ?? []} columns={[
          { key: 'name', title: 'Nombre', render: (c) => <>{c.name} {c.primary && <Tag tone="good">clave</Tag>}</> },
          { key: 'type', title: 'Tipo', render: (c) => <code>{c.type}</code> },
          { key: 'nullable', title: 'Admite NULL', render: (c) => (c.nullable ? 'Sí' : 'No') },
          { key: 'default', title: 'Valor inicial', render: (c) => <code>{c.identity ? 'automático' : c.default}</code> },
          { key: 'references', title: 'Apunta a' },
          ...(owned ? [{ key: 'drop', title: '', render: (c: ColumnInfo) => <Button tone="quiet" aria-label={`Borrar la columna ${c.name}`} onClick={() => setDialog(c)}><Trash2 size={15} /></Button> }] : []),
        ]} />
      </section>
      {owned && (
        <section className="section">
          <h2>Acceso por la API</h2>
          <p className="hint">Los permisos deciden qué operaciones se intentan; las políticas RLS deciden sobre qué filas.</p>
          <div className="actions">
            <select className="input input-inline" aria-label="Quién llega a esta tabla" value={level} disabled={busy}
              onChange={(e) => void change(access(target, e.target.value as Access), 'Acceso actualizado')}>
              <option value="none">Nadie: solo el servidor</option>
              <option value="signed">Usuarios con sesión</option>
              <option value="read">Todos leen, usuarios con sesión escriben</option>
              <option value="all">Todos leen y escriben</option>
            </select>
            <Button disabled={busy} onClick={() => void change(`alter table ${target} ${table.rls ? 'disable' : 'enable'} row level security`, table.rls ? 'RLS desactivado' : 'RLS activado')}>
              {table.rls ? 'Desactivar RLS' : 'Activar RLS'}
            </Button>
            <Link href="/politicas">Ver políticas</Link>
          </div>
          {!table.rls && level !== 'none' && <p><Tag tone="warn">Sin RLS</Tag> Quien llegue a esta tabla ve todas sus filas.</p>}
        </section>
      )}
      <section className="section">
        <h2>Restricciones</h2>
        <Ready of={constraints}>
          {(rows) => <Table rows={rows} empty="Sin restricciones" columns={[{ key: 'name', title: 'Nombre' }, { key: 'definition', title: 'Definición', render: (r) => <code>{String(r.definition)}</code> }]} />}
        </Ready>
      </section>
      {owned && (
        <div className="actions">
          <Button onClick={() => setDialog('rename')}>Cambiar nombre</Button>
          <Button tone="danger" onClick={() => setDialog('drop')}>Borrar tabla</Button>
        </div>
      )}
      {dialog === 'column' && (
        <AddColumn onClose={() => setDialog(undefined)} onSave={async (definition) => {
          await sql(`alter table ${target} add column ${definition}`)
          columns.reload()
        }} />
      )}
      {dialog === 'rename' && (
        <Rename name={table.name} onClose={() => setDialog(undefined)} onSave={async (name) => {
          await sql(`alter table ${target} rename to ${id(name)}`)
          refresh()
          go(`/tablas/${encodeURIComponent(table.schema)}/${encodeURIComponent(name)}`)
        }} />
      )}
      {dialog === 'drop' && (
        <Confirm title={`Borrar ${table.name}`} label="Borrar tabla" type={table.name} onClose={() => setDialog(undefined)}
          action={async () => {
            await sql(`drop table ${target}`)
            refresh()
            go(`/tablas/${encodeURIComponent(table.schema)}`)
          }}>
          <p>Se pierden la tabla y todas sus filas. Si otra tabla o vista depende de ella, no se borrará nada.</p>
        </Confirm>
      )}
      {typeof dialog === 'object' && (
        <Confirm title={`Borrar la columna ${dialog.name}`} label="Borrar columna" type={dialog.name} onClose={() => setDialog(undefined)}
          action={async () => {
            await sql(`alter table ${target} drop column ${id(dialog.name)}`)
            columns.reload()
          }}>
          <p>Se pierden los valores de esta columna en todas las filas.</p>
        </Confirm>
      )}
    </div>
  )
}

function Rename({ name, onClose, onSave }: { name: string; onClose: () => void; onSave: (name: string) => Promise<void> }) {
  const [value, setValue] = useState(name)
  return (
    <Dialog title="Cambiar nombre" onClose={onClose} submit={{ label: 'Cambiar nombre', action: () => onSave(value) }}>
      <Input label="Nombre nuevo" value={value} onChange={(e) => setValue(e.target.value)} required autoFocus hint="Las aplicaciones que usen el nombre anterior dejarán de encontrarla." />
    </Dialog>
  )
}

interface Draft { name: string; type: string; initial: string; primary: boolean; required: boolean }
const define = (c: Draft) =>
  [id(c.name), c.type, c.initial === 'identity' ? 'generated by default as identity' : c.initial && `default ${c.initial}`, c.required && !c.primary && 'not null']
    .filter(Boolean).join(' ')

function AddColumn({ onClose, onSave }: { onClose: () => void; onSave: (definition: string) => Promise<void> }) {
  const [draft, setDraft] = useState<Draft>({ name: '', type: 'text', initial: '', primary: false, required: false })
  return (
    <Dialog title="Agregar columna" onClose={onClose} submit={{ label: 'Agregar columna', action: () => onSave(define(draft)) }}>
      <Input label="Nombre" value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} required autoFocus />
      <Input label="Tipo" list="types" value={draft.type} onChange={(e) => setDraft({ ...draft, type: e.target.value })} required hint="También se puede escribir uno propio, por ejemplo numeric(12,2)." />
      <datalist id="types">{TYPES.map((t) => <option key={t} value={t} />)}</datalist>
      <Input label="Valor inicial" value={draft.initial} onChange={(e) => setDraft({ ...draft, initial: e.target.value })} hint="Expresión SQL: 0, 'texto', now()…" />
      <Check label="Obligatoria" hint="Con filas existentes hace falta un valor inicial." checked={draft.required} onChange={(e) => setDraft({ ...draft, required: e.target.checked })} />
    </Dialog>
  )
}

function CreateTable({ schema, onClose, onCreated }: { schema: string; onClose: () => void; onCreated: (name: string) => void }) {
  const [name, setName] = useState('')
  const [level, setLevel] = useState<Access>('signed')
  const [rls, setRls] = useState(true)
  const [columns, setColumns] = useState<Draft[]>([
    { name: 'id', type: 'bigint', initial: 'identity', primary: true, required: true },
    { name: 'created_at', type: 'timestamptz', initial: 'now()', primary: false, required: true },
  ])
  const change = (index: number, patch: Partial<Draft>) => setColumns(columns.map((c, i) => (i === index ? { ...c, ...patch } : c)))
  const target = `${id(schema)}.${id(name)}`
  const statement = useMemo(() => {
    const primary = columns.filter((c) => c.primary).map((c) => id(c.name))
    const parts = [...columns.map(define), ...(primary.length ? [`primary key (${primary.join(', ')})`] : [])]
    return [`create table ${target} (\n  ${parts.join(',\n  ')}\n);`, rls && `alter table ${target} enable row level security;`, access(target, level)].filter(Boolean).join('\n')
  }, [columns, target, rls, level])
  return (
    <Dialog wide title="Crear tabla" onClose={onClose} submit={{ label: 'Crear tabla', action: async () => { await sql(statement); onCreated(name) } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} required autoFocus />
      <div className="stack">
        <h3>Columnas</h3>
        <datalist id="types">{TYPES.map((t) => <option key={t} value={t} />)}</datalist>
        {columns.map((c, index) => (
          <div key={index} className="column-row">
            <input className="input" aria-label="Nombre de la columna" placeholder="nombre" value={c.name} onChange={(e) => change(index, { name: e.target.value })} required />
            <input className="input" aria-label="Tipo" list="types" value={c.type} onChange={(e) => change(index, { type: e.target.value })} required />
            <input className="input" aria-label="Valor inicial" placeholder="valor inicial" value={c.initial} onChange={(e) => change(index, { initial: e.target.value })} />
            <Check label="Clave" checked={c.primary} onChange={(e) => change(index, { primary: e.target.checked })} />
            <Check label="Obligatoria" checked={c.required || c.primary} disabled={c.primary} onChange={(e) => change(index, { required: e.target.checked })} />
            <Button tone="quiet" aria-label="Quitar columna" onClick={() => setColumns(columns.filter((_, i) => i !== index))}><X size={16} /></Button>
          </div>
        ))}
        <div><Button onClick={() => setColumns([...columns, { name: '', type: 'text', initial: '', primary: false, required: false }])}><Plus size={16} />Otra columna</Button></div>
      </div>
      <Select label="Quién llega a esta tabla por la API" value={level} onChange={(e) => setLevel(e.target.value as Access)}>
        <option value="none">Nadie: solo el servidor</option>
        <option value="signed">Usuarios con sesión</option>
        <option value="read">Todos leen, usuarios con sesión escriben</option>
      </Select>
      <Check label="Activar RLS" hint="Sin políticas, nadie ve filas. Se crean después en Políticas." checked={rls} onChange={(e) => setRls(e.target.checked)} />
      <details><summary>SQL que se ejecutará</summary><pre className="block">{statement}</pre></details>
    </Dialog>
  )
}
