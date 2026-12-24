import { useState } from 'react'
import { json, panel } from '../api'
import { when } from '../format'
import { useLoad } from '../hooks'
import { Button, Confirm, CopyButton, Dialog, Input, Ready, Table, useAction } from '../ui'

interface Key { id: string; name: string; access_key: string; created_at: string; last_used_at: string | null }

/** Keys for programs that speak S3: backups, rclone, SDKs. */
export function S3Keys({ onClose }: { onClose: () => void }) {
  const { run, busy } = useAction()
  const [name, setName] = useState('')
  const [created, setCreated] = useState<Key & { secret_key: string }>()
  const [dropping, setDropping] = useState<Key>()
  const keys = useLoad(() => panel<Key[]>('s3-keys'), [])
  const settings = useLoad(() => panel<{ general: { OB_EXTERNAL_URL: string } }>('settings'), [])
  if (dropping) {
    return (
      <Confirm title={`Borrar ${dropping.name}`} label="Borrar llave" onClose={() => setDropping(undefined)} action={async () => { await panel(`s3-keys/${dropping.id}`, { method: 'DELETE' }); keys.reload() }}>
        <p>Los programas que la usen dejarán de entrar de inmediato.</p>
      </Confirm>
    )
  }
  const facts: [string, string][] = [
    ['Dirección', `${settings.data?.general.OB_EXTERNAL_URL ?? ''}/storage/v1/s3`], ['Región', 'local'],
    ...(created ? [['Llave de acceso', created.access_key], ['Llave secreta', created.secret_key]] as [string, string][] : []),
  ]
  return (
    <Dialog wide title="Llaves S3" onClose={onClose}>
      <p className="hint">Para programas que usan S3. Una llave ve todos los depósitos, sin pasar por las políticas.</p>
      <dl className="facts">
        {facts.map(([label, value]) => <div key={label} style={{ display: 'contents' }}><dt>{label}</dt><dd><code>{value}</code> <CopyButton value={value} /></dd></div>)}
      </dl>
      {created && <p role="status">Copie ahora la llave secreta: no se vuelve a mostrar.</p>}
      <div className="actions">
        <Input label="Nombre de la llave nueva" value={name} onChange={(e) => setName(e.target.value)} placeholder="respaldos" />
        <Button tone="main" disabled={busy || !name.trim()} onClick={() => void run(async () => {
          setCreated(await panel<Key & { secret_key: string }>('s3-keys', json('POST', { name: name.trim() })))
          setName('')
          keys.reload()
        }, 'Llave creada')}>Crear llave</Button>
      </div>
      <Ready of={keys}>
        {(list) => <Table rows={list} empty="No hay llaves" columns={[
          { key: 'name', title: 'Nombre' },
          { key: 'access_key', title: 'Llave de acceso', render: (k) => <code>{k.access_key}</code> },
          { key: 'last_used_at', title: 'Último uso', render: (k) => when(k.last_used_at) || 'Nunca' },
          { key: 'id', title: '', align: 'right', render: (k) => <Button onClick={() => setDropping(k)}>Borrar</Button> },
        ]} />}
      </Ready>
    </Dialog>
  )
}
