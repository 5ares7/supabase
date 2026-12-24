import { useDeferredValue, useState } from 'react'
import { json, lit, service, sql } from '../api'
import { count, toDate, when } from '../format'
import { useLoad } from '../hooks'
import { Area, Button, Check, Confirm, CopyButton, Dialog, Input, Page, Ready, Select, Table, Tag, useAction, useToast } from '../ui'

interface User {
  id: string
  email: string | null
  phone: string | null
  created_at: string
  last_sign_in_at: string | null
  confirmed: boolean
  banned_until: string | null
  is_anonymous: boolean
  provider: string | null
  app: unknown
  user: unknown
}
const PAGE = 50
const banned = (u: User) => u.banned_until !== null && toDate(u.banned_until) > new Date()

export function UsersPage() {
  const [search, setSearch] = useState('')
  const term = useDeferredValue(search)
  const [offset, setOffset] = useState(0)
  const [creating, setCreating] = useState(false)
  const [open, setOpen] = useState<User>()
  const users = useLoad(
    async () => {
      const where = term ? `where email ilike ${lit(`%${term}%`)} or phone like ${lit(`%${term}%`)} or id::text = ${lit(term)}` : ''
      const [rows, total] = await Promise.all([
        sql<User>(`select id, email, phone, created_at, last_sign_in_at, coalesce(email_confirmed_at, phone_confirmed_at) is not null as confirmed,
          banned_until, coalesce(is_anonymous, false) as is_anonymous, raw_app_meta_data ->> 'provider' as provider,
          raw_app_meta_data as app, raw_user_meta_data as user
          from auth.users ${where} order by created_at desc limit ${PAGE} offset ${offset}`),
        sql<{ n: number }>(`select count(*) as n from auth.users ${where}`),
      ])
      return { rows, total: Number(total[0]!.n) }
    },
    [term, offset],
  )
  return (
    <Page title="Usuarios" lead="Las personas que se registran en sus aplicaciones." actions={<Button tone="main" onClick={() => setCreating(true)}>Agregar usuario</Button>}>
      <input className="input" type="search" placeholder="Buscar por correo, teléfono o id" aria-label="Buscar usuarios" value={search}
        onChange={(e) => { setSearch(e.target.value); setOffset(0) }} />
      <Ready of={users}>
        {({ rows, total }) => (
          <>
            <Table rows={rows} onRow={setOpen} empty={term ? 'Nadie coincide con la búsqueda' : 'Aún no se ha registrado nadie'} columns={[
              { key: 'email', title: 'Usuario', render: (u) => u.email ?? u.phone ?? (u.is_anonymous ? 'Anónimo' : u.id) },
              { key: 'state', title: 'Estado', render: (u) => banned(u) ? <Tag tone="bad">bloqueado</Tag> : u.confirmed || u.is_anonymous ? <Tag tone="good">activo</Tag> : <Tag tone="warn">sin confirmar</Tag> },
              { key: 'provider', title: 'Entra con', render: (u) => ({ email: 'correo', phone: 'teléfono' })[u.provider ?? ''] ?? u.provider },
              { key: 'last_sign_in_at', title: 'Última entrada', render: (u) => when(u.last_sign_in_at) || 'Nunca' },
              { key: 'created_at', title: 'Registro', render: (u) => when(u.created_at) },
            ]} />
            <div className="spread">
              <span className="hint">{count(total)} usuarios</span>
              <div className="actions">
                <Button disabled={offset === 0} onClick={() => setOffset(offset - PAGE)}>Anteriores</Button>
                <Button disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)}>Siguientes</Button>
              </div>
            </div>
          </>
        )}
      </Ready>
      {creating && <CreateUser onClose={() => setCreating(false)} onDone={users.reload} />}
      {open && <UserDialog user={open} onClose={() => setOpen(undefined)} onChange={users.reload} />}
    </Page>
  )
}

function CreateUser({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const [email, setEmail] = useState('')
  const [phone, setPhone] = useState('')
  const [password, setPassword] = useState('')
  const [invite, setInvite] = useState(false)
  const [confirm, setConfirm] = useState(true)
  const toast = useToast()
  return (
    <Dialog title="Agregar usuario" onClose={onClose} submit={{ label: invite ? 'Enviar invitación' : 'Agregar usuario', action: async () => {
      if (invite) await service('auth/v1/invite', json('POST', { email }))
      else await service('auth/v1/admin/users', json('POST', { ...(email && { email }), ...(phone && { phone }), password, email_confirm: confirm, phone_confirm: confirm }))
      toast(invite ? 'Invitación enviada' : 'Usuario agregado')
      onDone()
    } }}>
      <Input label="Correo" type="email" value={email} onChange={(e) => setEmail(e.target.value)} required={invite || !phone} autoFocus />
      <Check label="Invitar por correo" hint="La persona elige su contraseña desde el enlace." checked={invite} onChange={(e) => setInvite(e.target.checked)} />
      {!invite && (
        <>
          <Input label="Teléfono" type="tel" placeholder="+504 9999-9999" value={phone} onChange={(e) => setPhone(e.target.value)} hint="Con código de país. Puede sustituir al correo." />
          <Input label="Contraseña" type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} required />
          <Check label="Dar los datos por confirmados" checked={confirm} onChange={(e) => setConfirm(e.target.checked)} />
        </>
      )}
    </Dialog>
  )
}

const LINKS = { magiclink: 'Entrar sin contraseña', recovery: 'Cambiar la contraseña' }

function UserDialog({ user, onClose, onChange }: { user: User; onClose: () => void; onChange: () => void }) {
  const { run, busy } = useAction()
  const [app, setApp] = useState(JSON.stringify(user.app ?? {}, null, 2))
  const [meta, setMeta] = useState(JSON.stringify(user.user ?? {}, null, 2))
  const [password, setPassword] = useState('')
  const [kind, setKind] = useState<keyof typeof LINKS>('magiclink')
  const [link, setLink] = useState('')
  const [deleting, setDeleting] = useState(false)
  const path = `auth/v1/admin/users/${user.id}`
  const update = (body: object) => service(path, json('PUT', body)).then(onChange)
  const factors = useLoad(() => service<{ id: string; friendly_name?: string; factor_type: string; status: string }[]>(`${path}/factors`), [user.id])
  if (deleting) {
    return (
      <Confirm title="Borrar usuario" label="Borrar usuario" onClose={onClose} action={async () => { await service(path, json('DELETE', {})); onChange() }}>
        <p>{user.email ?? user.phone ?? user.id} perderá el acceso. Las filas de sus tablas que lo mencionen siguen la regla de su clave foránea.</p>
      </Confirm>
    )
  }
  return (
    <Dialog wide title={user.email ?? user.phone ?? 'Usuario'} onClose={onClose} submit={{ label: 'Guardar cambios', action: () => {
      const parse = (label: string, text: string) => {
        try {
          return JSON.parse(text)
        } catch {
          throw new Error(`${label} no es un JSON válido`)
        }
      }
      return update({ app_metadata: parse('Datos del sistema', app), user_metadata: parse('Datos del usuario', meta), ...(password && { password }) })
    } }}>
      <dl className="facts">
        <dt>Id</dt><dd><code>{user.id}</code> <CopyButton value={user.id} /></dd>
        <dt>Registro</dt><dd>{when(user.created_at)}</dd>
        <dt>Última entrada</dt><dd>{when(user.last_sign_in_at) || 'Nunca'}</dd>
      </dl>
      <div className="pair">
        <Area label="Datos del sistema" hint="Solo los cambia el servidor. Úselos para permisos." value={app} onChange={(e) => setApp(e.target.value)} />
        <Area label="Datos del usuario" hint="El propio usuario puede cambiarlos." value={meta} onChange={(e) => setMeta(e.target.value)} />
      </div>
      <Input label="Contraseña nueva" type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} hint="Déjela vacía para no cambiarla." />
      <Ready of={factors}>
        {(list) => list.length === 0 ? <p className="hint">No usa verificación en dos pasos.</p> : (
          <Table rows={list} columns={[
            { key: 'friendly_name', title: 'Verificación en dos pasos', render: (f) => f.friendly_name || f.factor_type },
            { key: 'status', title: 'Estado', render: (f) => (f.status === 'verified' ? <Tag tone="good">activa</Tag> : <Tag>sin terminar</Tag>) },
            { key: 'id', title: '', align: 'right', render: (f) => <Button disabled={busy} onClick={() => void run(() => service(`${path}/factors/${f.id}`, { method: 'DELETE' }), 'Verificación quitada').then(factors.reload)}>Quitar</Button> },
          ]} />
        )}
      </Ready>
      {user.email && (
        <div className="stack">
          <div className="actions">
            <Select label="Crear un enlace para" value={kind} onChange={(e) => { setKind(e.target.value as keyof typeof LINKS); setLink('') }}>
              {Object.entries(LINKS).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
            </Select>
            <Button disabled={busy} onClick={() => void run(async () => {
              setLink((await service<{ action_link: string }>('auth/v1/admin/generate_link', json('POST', { type: kind, email: user.email }))).action_link)
            })}>Crear enlace</Button>
          </div>
          {link && <div className="spread"><code className="block grow">{link}</code><CopyButton value={link} /></div>}
        </div>
      )}
      <div className="actions">
        <Button disabled={busy} onClick={() => void run(() => update({ ban_duration: banned(user) ? 'none' : '876000h' }), banned(user) ? 'Usuario desbloqueado' : 'Usuario bloqueado').then((ok) => ok && onClose())}>
          {banned(user) ? 'Desbloquear' : 'Bloquear'}
        </Button>
        <Button tone="danger" onClick={() => setDeleting(true)}>Borrar usuario</Button>
      </div>
    </Dialog>
  )
}
