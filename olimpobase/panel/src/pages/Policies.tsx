import { useState } from 'react'
import { id, sql } from '../api'
import { INTERNAL, schemas } from '../catalog'
import { useLoad } from '../hooks'
import { Area, Button, Check, Confirm, Dialog, Empty, Input, Page, Ready, Select, Table, Tag, useAction } from '../ui'

interface Policy { name: string; command: string; roles: string[]; permissive: boolean; using: string | null; check: string | null }
interface Target { schema: string; name: string; rls: boolean; policies: Policy[] }

const COMMANDS: Record<string, string> = { ALL: 'Todo', SELECT: 'Leer', INSERT: 'Agregar', UPDATE: 'Cambiar', DELETE: 'Borrar' }
const ROLES: Record<string, string> = { public: 'todos', anon: 'sin sesión', authenticated: 'con sesión', service_role: 'servidor' }

const TEMPLATES: { label: string; command: string; role: string; using: string; check: string; name: string }[] = [
  { label: 'Cada usuario maneja sus propias filas', name: 'Cada usuario maneja sus filas', command: 'ALL', role: 'authenticated', using: '(select auth.uid()) = user_id', check: '(select auth.uid()) = user_id' },
  { label: 'Cualquiera puede leer', name: 'Lectura pública', command: 'SELECT', role: 'public', using: 'true', check: '' },
  { label: 'Los usuarios con sesión pueden leer', name: 'Lectura con sesión', command: 'SELECT', role: 'authenticated', using: 'true', check: '' },
  { label: 'Los administradores hacen todo', name: 'Administradores', command: 'ALL', role: 'authenticated', using: `(select auth.jwt()) -> 'app_metadata' ->> 'rol' = 'admin'`, check: `(select auth.jwt()) -> 'app_metadata' ->> 'rol' = 'admin'` },
  { label: 'Archivos: cada usuario en su carpeta', name: 'Archivos propios', command: 'ALL', role: 'authenticated', using: `bucket_id = 'mi-carpeta' and (storage.foldername(name))[1] = (select auth.uid())::text`, check: `bucket_id = 'mi-carpeta' and (storage.foldername(name))[1] = (select auth.uid())::text` },
]

export function Policies() {
  const { run, busy } = useAction()
  const [schema, setSchema] = useState('public')
  const [form, setForm] = useState<{ target: Target; policy?: Policy }>()
  const [dropping, setDropping] = useState<{ target: Target; policy: Policy }>()
  const names = useLoad(schemas, [])
  const rows = useLoad(
    () => sql<Target>(`select n.nspname as schema, c.relname as name, c.relrowsecurity as rls,
        coalesce((select json_agg(json_build_object('name', p.policyname, 'command', p.cmd, 'roles', p.roles, 'permissive', p.permissive = 'PERMISSIVE',
          'using', p.qual, 'check', p.with_check) order by p.policyname) from pg_policies p where p.schemaname = n.nspname and p.tablename = c.relname), '[]') as policies
      from pg_class c join pg_namespace n on n.oid = c.relnamespace
      where n.nspname = $1 and c.relkind in ('r', 'p') and not c.relispartition order by c.relname`, [schema]),
    [schema],
  )
  // Storage and realtime are controlled with policies on their own tables.
  const offered = (names.data ?? ['public']).filter((s) => !INTERNAL.includes(s) || s === 'storage' || s === 'realtime')
  return (
    <Page title="Políticas" lead="Deciden qué filas ve y cambia cada quien. Con RLS activado y sin políticas, nadie ve nada."
      actions={
        <select className="input input-inline" aria-label="Esquema" value={schema} onChange={(e) => setSchema(e.target.value)}>
          {offered.map((s) => <option key={s}>{s}</option>)}
        </select>
      }>
      <Ready of={rows}>
        {(targets) => targets.length === 0 ? <Empty title="Este esquema no tiene tablas" /> : targets.map((target) => (
          <section key={target.name} className="section">
            <div className="spread">
              <h2>{target.name} {target.rls ? <Tag tone="good">RLS activo</Tag> : <Tag tone="warn">sin RLS</Tag>}</h2>
              <div className="actions">
                {schema !== 'storage' && schema !== 'realtime' && (
                  <Button disabled={busy} onClick={() => void run(() => sql(`alter table ${id(target.schema)}.${id(target.name)} ${target.rls ? 'disable' : 'enable'} row level security`), target.rls ? 'RLS desactivado' : 'RLS activado').then(rows.reload)}>
                    {target.rls ? 'Desactivar RLS' : 'Activar RLS'}
                  </Button>
                )}
                <Button onClick={() => setForm({ target })}>Crear política</Button>
              </div>
            </div>
            <Table rows={target.policies} empty={target.rls ? 'Sin políticas: solo el servidor ve estas filas' : 'Sin políticas'} onRow={(policy) => setForm({ target, policy })} columns={[
              { key: 'name', title: 'Nombre' },
              { key: 'command', title: 'Permite', render: (p) => <>{COMMANDS[p.command]} {!p.permissive && <Tag tone="warn">restringe</Tag>}</> },
              { key: 'roles', title: 'A quién', render: (p) => p.roles.map((r) => ROLES[r] ?? r).join(', ') },
              { key: 'using', title: 'Condición', render: (p) => <code>{p.using ?? p.check}</code> },
              { key: 'drop', title: '', align: 'right', render: (policy) => <Button onClick={(e) => { e.stopPropagation(); setDropping({ target, policy }) }}>Borrar</Button> },
            ]} />
          </section>
        ))}
      </Ready>
      {form && <PolicyForm {...form} onClose={() => setForm(undefined)} onDone={rows.reload} />}
      {dropping && (
        <Confirm title={`Borrar ${dropping.policy.name}`} label="Borrar política" onClose={() => setDropping(undefined)} action={async () => {
          await sql(`drop policy ${id(dropping.policy.name)} on ${id(dropping.target.schema)}.${id(dropping.target.name)}`)
          rows.reload()
        }}><p>Quien dependa de esta política perderá el acceso a las filas de {dropping.target.name}.</p></Confirm>
      )}
    </Page>
  )
}

function PolicyForm({ target, policy, onClose, onDone }: { target: Target; policy?: Policy; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState(policy?.name ?? '')
  const [command, setCommand] = useState(policy?.command ?? 'ALL')
  const [roles, setRoles] = useState(policy?.roles ?? ['authenticated'])
  const [using, setUsing] = useState(policy?.using ?? '')
  const [check, setCheck] = useState(policy?.check ?? '')
  const reads = command !== 'INSERT'
  const writes = command === 'ALL' || command === 'INSERT' || command === 'UPDATE'
  const relation = `${id(target.schema)}.${id(target.name)}`
  const quote = (role: string) => (role === 'public' ? 'public' : id(role))
  const statement = [
    policy && `drop policy ${id(policy.name)} on ${relation};`,
    `create policy ${id(name)} on ${relation}${policy && !policy.permissive ? ' as restrictive' : ''} for ${command.toLowerCase()} to ${roles.map(quote).join(', ')}${reads && using ? ` using (${using})` : ''}${writes && check ? ` with check (${check})` : ''};`,
  ].filter(Boolean).join('\n')
  return (
    <Dialog wide title={policy ? 'Editar política' : `Crear política en ${target.name}`} onClose={onClose}
      submit={{ label: policy ? 'Guardar cambios' : 'Crear política', disabled: roles.length === 0, action: async () => { await sql(statement); onDone() } }}>
      {!policy && (
        <Select label="Empezar con un ejemplo" defaultValue="" onChange={(e) => {
          const t = TEMPLATES[Number(e.target.value)]!
          setName(t.name); setCommand(t.command); setRoles([t.role]); setUsing(t.using); setCheck(t.check)
        }}>
          <option value="" disabled>Elija un ejemplo</option>
          {TEMPLATES.map((t, i) => <option key={t.label} value={i}>{t.label}</option>)}
        </Select>
      )}
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} required maxLength={63} />
      <div className="pair">
        <Select label="Permite" value={command} onChange={(e) => setCommand(e.target.value)}>
          {Object.entries(COMMANDS).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
        </Select>
        <div className="field">
          <span>A quién</span>
          <div className="actions">
            {[...new Set([...Object.keys(ROLES).slice(0, 3), ...roles])].map((role) => (
              <Check key={role} label={ROLES[role] ?? role} checked={roles.includes(role)} onChange={(e) => setRoles(e.target.checked ? [...roles, role] : roles.filter((r) => r !== role))} />
            ))}
          </div>
        </div>
      </div>
      {reads && <Area label="Filas que alcanza" hint="Expresión SQL que debe cumplir la fila existente." value={using} onChange={(e) => setUsing(e.target.value)} />}
      {writes && <Area label="Filas que puede dejar escritas" hint="Expresión que debe cumplir la fila nueva. Vacía usa la condición anterior." value={check} onChange={(e) => setCheck(e.target.value)} required={command === 'INSERT'} />}
      <details><summary>SQL que se ejecutará</summary><pre className="block">{statement}</pre></details>
    </Dialog>
  )
}
