import { Download, Folder, Link2, Trash2, Upload } from 'lucide-react'
import { useRef, useState } from 'react'
import { Link, useLocation, useParams } from 'wouter'
import { json, panel, service } from '../api'
import { bytes, when } from '../format'
import { useLoad } from '../hooks'
import { Button, Check, Confirm, CopyButton, Dialog, Empty, Input, Ready, Table, Tag, useAction } from '../ui'
import { S3Keys } from './S3Keys'

interface Bucket { id: string; name: string; public: boolean; file_size_limit: number | null; allowed_mime_types: string[] | null }
interface Item { name: string; id: string | null; updated_at: string | null; metadata: { size?: number; mimetype?: string } | null }

const encode = (path: string) => path.split('/').map(encodeURIComponent).join('/')
const PAGE = 100

export function Files() {
  const name = useParams<{ bucket?: string }>().bucket
  const selected = name && decodeURIComponent(name)
  const [, go] = useLocation()
  const [form, setForm] = useState<Bucket | 'new'>()
  const [keys, setKeys] = useState(false)
  const buckets = useLoad(() => service<Bucket[]>('storage/v1/bucket'), [])
  const bucket = buckets.data?.find((b) => b.id === selected)
  return (
    <div className="bench">
      <aside className="bench-side">
        <h1>Archivos</h1>
        <Button onClick={() => setForm('new')}>Crear depósito</Button>
        <Ready of={buckets}>
          {(list) => list.length === 0 ? <p className="hint">Un depósito agrupa archivos con las mismas reglas.</p> : (
            <ul className="list">
              {list.map((b) => <li key={b.id}><Link href={`/archivos/${encodeURIComponent(b.id)}`} aria-current={b.id === selected ? 'page' : undefined}>{b.name}{b.public && <Tag tone="warn">público</Tag>}</Link></li>)}
            </ul>
          )}
        </Ready>
        <Button onClick={() => setKeys(true)}>Llaves S3</Button>
      </aside>
      {bucket ? <Browser key={bucket.id} bucket={bucket} onEdit={() => setForm(bucket)} onGone={() => { buckets.reload(); go('/archivos') }} /> : (
        <div className="bench-main"><Empty title={buckets.data?.length ? 'Elija un depósito' : 'Aún no hay depósitos'}><Button tone="main" onClick={() => setForm('new')}>Crear depósito</Button></Empty></div>
      )}
      {keys && <S3Keys onClose={() => setKeys(false)} />}
      {form && <BucketForm bucket={form === 'new' ? undefined : form} onClose={() => setForm(undefined)} onDone={(id) => { buckets.reload(); go(`/archivos/${encodeURIComponent(id)}`) }} />}
    </div>
  )
}

function BucketForm({ bucket, onClose, onDone }: { bucket?: Bucket; onClose: () => void; onDone: (id: string) => void }) {
  const [name, setName] = useState(bucket?.name ?? '')
  const [open, setOpen] = useState(bucket?.public ?? false)
  const [limit, setLimit] = useState(bucket?.file_size_limit ? String(bucket.file_size_limit / 1048576) : '')
  const [types, setTypes] = useState(bucket?.allowed_mime_types?.join(', ') ?? '')
  return (
    <Dialog title={bucket ? `Ajustes de ${bucket.name}` : 'Crear depósito'} onClose={onClose} submit={{ label: bucket ? 'Guardar cambios' : 'Crear depósito', action: async () => {
      const list = types.split(',').map((t) => t.trim()).filter(Boolean)
      const body = { id: bucket?.id ?? name, name, public: open, file_size_limit: limit ? Math.round(Number(limit) * 1048576) : null, allowed_mime_types: list.length ? list : null }
      await service(bucket ? `storage/v1/bucket/${encodeURIComponent(bucket.id)}` : 'storage/v1/bucket', json(bucket ? 'PUT' : 'POST', body))
      onDone(body.id)
    } }}>
      <Input label="Nombre" value={name} onChange={(e) => setName(e.target.value)} disabled={bucket !== undefined} required autoFocus />
      <Check label="Lectura pública" hint="Cualquiera con la dirección descarga los archivos, sin sesión." checked={open} onChange={(e) => setOpen(e.target.checked)} />
      <Input label="Tamaño máximo por archivo, en MB" type="number" min="0.001" step="any" value={limit} onChange={(e) => setLimit(e.target.value)} hint="Vacío usa el límite del servidor." />
      <Input label="Tipos permitidos" value={types} onChange={(e) => setTypes(e.target.value)} hint="Separados por comas: image/*, application/pdf. Vacío admite todos." />
    </Dialog>
  )
}

function Browser({ bucket, onEdit, onGone }: { bucket: Bucket; onEdit: () => void; onGone: () => void }) {
  const { run, busy } = useAction()
  const [prefix, setPrefix] = useState('')
  const [search, setSearch] = useState('')
  const [offset, setOffset] = useState(0)
  const [open, setOpen] = useState<Item>()
  const [dropping, setDropping] = useState<Item | 'bucket'>()
  const [progress, setProgress] = useState('')
  const picker = useRef<HTMLInputElement>(null)
  const root = `storage/v1/object/${encodeURIComponent(bucket.id)}`
  const items = useLoad(
    () => service<Item[]>(`storage/v1/object/list/${encodeURIComponent(bucket.id)}`, json('POST', { prefix, search, limit: PAGE, offset, sortBy: { column: 'name', order: 'asc' } })),
    [prefix, search, offset],
  )
  const enter = (next: string) => { setPrefix(next); setSearch(''); setOffset(0) }
  const upload = (files: File[]) => run(async () => {
    try {
      for (const [index, file] of files.entries()) {
        setProgress(`Subiendo ${index + 1} de ${files.length}…`)
        await service(`${root}/${encode(prefix + file.name)}`, { method: 'POST', body: file, headers: { 'content-type': file.type || 'application/octet-stream', 'x-upsert': 'true' } })
      }
    } finally {
      setProgress('')
      items.reload()
    }
  }, files.length === 1 ? 'Archivo subido' : `${files.length} archivos subidos`)
  const parts = prefix.split('/').filter(Boolean)
  return (
    <div className="bench-main" onDragOver={(e) => e.preventDefault()} onDrop={(e) => { e.preventDefault(); if (e.dataTransfer.files.length) void upload([...e.dataTransfer.files]) }}>
      <div className="bench-bar">
        <h2>{bucket.name}</h2>
        <nav className="actions grow" aria-label="Carpetas">
          {parts.length > 0 && <Button tone="quiet" onClick={() => enter('')}>Raíz</Button>}
          {parts.map((part, i) => <Button key={i} tone="quiet" onClick={() => enter(`${parts.slice(0, i + 1).join('/')}/`)}>/ {part}</Button>)}
        </nav>
        <input className="input input-inline" type="search" placeholder="Buscar aquí" aria-label="Buscar en esta carpeta" value={search} onChange={(e) => { setSearch(e.target.value); setOffset(0) }} />
        <input ref={picker} type="file" multiple hidden onChange={(e) => { const files = [...(e.target.files ?? [])]; e.target.value = ''; if (files.length) void upload(files) }} />
        <Button tone="main" disabled={busy} onClick={() => picker.current?.click()}><Upload size={15} />{progress || 'Subir archivos'}</Button>
        <Button onClick={onEdit}>Ajustes</Button>
        <Button tone="quiet" aria-label="Borrar depósito" onClick={() => setDropping('bucket')}><Trash2 size={16} /></Button>
      </div>
      <Ready of={items}>
        {(list) => list.length === 0 ? <Empty title={search ? 'Nada coincide con la búsqueda' : 'Esta carpeta está vacía'}><p>Arrastre archivos hasta aquí o use Subir archivos.</p></Empty> : (
          <Table rows={list} onRow={(item) => (item.id ? setOpen(item) : enter(`${prefix}${item.name}/`))} columns={[
            { key: 'name', title: 'Nombre', render: (i) => (i.id ? i.name : <span className="actions"><Folder size={16} />{i.name}</span>) },
            { key: 'type', title: 'Tipo', render: (i) => i.metadata?.mimetype },
            { key: 'size', title: 'Tamaño', align: 'right', render: (i) => (i.id ? bytes(i.metadata?.size) : '') },
            { key: 'updated_at', title: 'Cambiado', render: (i) => when(i.updated_at) },
            { key: 'drop', title: '', align: 'right', render: (i) => i.id && <Button tone="quiet" aria-label={`Borrar ${i.name}`} onClick={(e) => { e.stopPropagation(); setDropping(i) }}><Trash2 size={15} /></Button> },
          ]} />
        )}
      </Ready>
      <div className="bench-foot">
        <span className="grow">{bucket.public ? 'Lectura pública' : 'Privado: el acceso lo deciden las políticas de storage.objects'}</span>
        <Button disabled={offset === 0} onClick={() => setOffset(offset - PAGE)}>Anteriores</Button>
        <Button disabled={(items.data?.length ?? 0) < PAGE} onClick={() => setOffset(offset + PAGE)}>Siguientes</Button>
      </div>
      {open && <FileDialog bucket={bucket} path={prefix + open.name} item={open} onClose={() => setOpen(undefined)} />}
      {dropping === 'bucket' && (
        <Confirm title={`Borrar ${bucket.name}`} label="Borrar depósito" type={bucket.name} onClose={() => setDropping(undefined)} action={async () => {
          await service(`storage/v1/bucket/${encodeURIComponent(bucket.id)}/empty`, json('POST', {}))
          await service(`storage/v1/bucket/${encodeURIComponent(bucket.id)}`, json('DELETE', {}))
          onGone()
        }}><p>Se borran el depósito y todos sus archivos. No se puede deshacer.</p></Confirm>
      )}
      {typeof dropping === 'object' && (
        <Confirm title={`Borrar ${dropping.name}`} label="Borrar archivo" onClose={() => setDropping(undefined)} action={async () => {
          await service(root, json('DELETE', { prefixes: [prefix + dropping.name] }))
          items.reload()
        }}><p>No se puede deshacer.</p></Confirm>
      )}
    </div>
  )
}

function FileDialog({ bucket, path, item, onClose }: { bucket: Bucket; path: string; item: Item; onClose: () => void }) {
  const { run, busy } = useAction()
  const [link, setLink] = useState('')
  const file = `${encodeURIComponent(bucket.id)}/${encode(path)}`
  const source = `/panel/api/service/storage/v1/object/authenticated/${file}`
  const type = item.metadata?.mimetype ?? ''
  return (
    <Dialog wide title={item.name} onClose={onClose}>
      {/^image\/(png|jpeg|gif|webp|avif)$/.test(type) && <img src={source} alt="" style={{ maxWidth: '100%', maxHeight: '50dvh', objectFit: 'contain', justifySelf: 'center' }} />}
      {type.startsWith('video/') && <video src={source} controls style={{ maxWidth: '100%', maxHeight: '50dvh' }} />}
      {type.startsWith('audio/') && <audio src={source} controls />}
      <dl className="facts">
        <dt>Ruta</dt><dd><code>{path}</code> <CopyButton value={path} /></dd>
        <dt>Tipo</dt><dd>{type}</dd>
        <dt>Tamaño</dt><dd>{bytes(item.metadata?.size)}</dd>
        <dt>Cambiado</dt><dd>{when(item.updated_at)}</dd>
      </dl>
      <div className="actions">
        <a className="btn btn-plain" href={source} download={item.name}><Download size={15} />Descargar</a>
        <Button disabled={busy} onClick={() => void run(async () => {
          const { url } = await panel<{ url: string }>('keys')
          if (bucket.public) return setLink(`${url}/storage/v1/object/public/${file}`)
          const signed = await service<{ signedURL: string }>(`storage/v1/object/sign/${file}`, json('POST', { expiresIn: 86_400 }))
          setLink(new URL(`${url}/storage/v1${signed.signedURL}`).href)
        })}><Link2 size={15} />{bucket.public ? 'Ver dirección pública' : 'Crear enlace por 24 horas'}</Button>
      </div>
      {link && <div className="spread"><code className="block grow">{link}</code><CopyButton value={link} /></div>}
    </Dialog>
  )
}
