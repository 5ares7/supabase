import { useState } from 'react'
import { sql } from '../api'
import { when } from '../format'
import { useLoad } from '../hooks'
import { Button, Confirm, CopyButton, Dialog, Input, Page, Ready, Table, useAction } from '../ui'

interface Secret { id: string; name: string | null; description: string; updated_at: string }

export function Vault() {
  const { run, busy } = useAction()
  const [form, setForm] = useState<Secret | 'new'>()
  const [shown, setShown] = useState<{ name: string; value: string }>()
  const [dropping, setDropping] = useState<Secret>()
  const rows = useLoad(() => sql<Secret>('select id, name, description, updated_at from vault.secrets order by name'), [])
  return (
    <Page title="Secretos" lead="Claves que usan sus funciones SQL y tareas. Se guardan cifradas en la base; la llave está fuera de ella."
      actions={<Button tone="main" onClick={() => setForm('new')}>Agregar secreto</Button>}>
      <Ready of={rows}>
        {(list) => <Table rows={list} empty="No hay secretos guardados" columns={[
          { key: 'name', title: 'Nombre', render: (s) => s.name ?? s.id },
          { key: 'description', title: 'Descripción' },
          { key: 'updated_at', title: 'Cambiado', render: (s) => when(s.updated_at) },
          { key: 'actions', title: '', align: 'right', render: (s) => (
            <span className="actions">
              <Button disabled={busy} onClick={() => void run(async () => {
                const found = await sql<{ v: string }>('select decrypted_secret as v from vault.decrypted_secrets where id = $1', [s.id])
                setShown({ name: s.name ?? s.id, value: found[0]!.v })
              })}>Ver valor</Button>
              <Button onClick={() => setForm(s)}>Editar</Button>
              <Button onClick={() => setDropping(s)}>Borrar</Button>
            </span>
          ) },
        ]} />}
      </Ready>
      <p className="hint">Desde SQL: <code>select decrypted_secret from vault.decrypted_secrets where name = 'mi_clave'</code></p>
      {form && <SecretForm secret={form === 'new' ? undefined : form} onClose={() => setForm(undefined)} onDone={rows.reload} />}
      {shown && <Dialog title={shown.name} onClose={() => setShown(undefined)}><div className="spread"><code className="block grow">{shown.value}</code><CopyButton value={shown.value} /></div></Dialog>}
      {dropping && <Confirm title={`Borrar ${dropping.name ?? 'secreto'}`} label="Borrar secreto" onClose={() => setDropping(undefined)} action={async () => { await sql('delete from vault.secrets where id = $1', [dropping.id]); rows.reload() }}><p>Las funciones que lo usen dejarán de encontrarlo.</p></Confirm>}
    </Page>
  )
}

function SecretForm({ secret, onClose, onDone }: { secret?: Secret; onClose: () => void; onDone: () => void }) {
  const [name, setName] = useState(secret?.name ?? '')
  const [description, setDescription] = useState(secret?.description ?? '')
  const [value, setValue] = useState('')
  return (
    <Dialog title={secret ? 'Editar secreto' : 'Agregar secreto'} onClose={onClose} submit={{ label: secret ? 'Guardar cambios' : 'Agregar secreto', action: async () => {
      if (secret) await sql('select vault.update_secret($1::uuid, $2::text, $3::text, $4::text)', [secret.id, value || null, name, description])
      else await sql('select vault.create_secret($1::text, $2::text, $3::text)', [value, name, description])
      onDone()
    } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} required autoFocus />
      <Input label="Valor" type="password" value={value} onChange={(e) => setValue(e.target.value)} required={!secret} hint={secret && 'Déjelo vacío para no cambiarlo.'} />
      <Input label="Descripción" value={description} onChange={(e) => setDescription(e.target.value)} />
    </Dialog>
  )
}
