import { useEffect, useRef, useState } from 'react'
import { panel } from '../api'
import { Area, Button, Check, Empty, Input, Page, Select, Tag, useToast } from '../ui'

interface Entry { key: number; at: string; kind: string; text: string }
const KINDS: Record<string, string> = { broadcast: 'mensaje', postgres_changes: 'cambio en tabla', presence_state: 'presentes', presence_diff: 'presencia', system: 'sistema', phx_close: 'cierre', phx_error: 'error' }

export function Realtime() {
  const toast = useToast()
  const [channel, setChannel] = useState('sala')
  const [role, setRole] = useState<'anon' | 'service_role'>('service_role')
  const [table, setTable] = useState('')
  const [secret, setSecret] = useState(false)
  const [state, setState] = useState<'closed' | 'opening' | 'joined'>('closed')
  const [entries, setEntries] = useState<Entry[]>([])
  const [event, setEvent] = useState('prueba')
  const [payload, setPayload] = useState('{ "texto": "hola" }')
  const socket = useRef<WebSocket>(null)
  const refs = useRef(1)
  const topic = `realtime:${channel}`

  const add = (kind: string, content: unknown) =>
    setEntries((all) => [{ key: refs.current++, at: new Date().toLocaleTimeString('es-HN'), kind, text: JSON.stringify(content, null, 2) }, ...all.slice(0, 199)])
  const send = (name: string, content: unknown, to = topic) =>
    socket.current?.send(JSON.stringify({ topic: to, event: name, payload: content, ref: String(refs.current++), join_ref: '1' }))
  const close = () => {
    socket.current?.close()
    socket.current = null
    setState('closed')
  }
  useEffect(() => close, [])

  const open = async () => {
    setState('opening')
    setEntries([])
    try {
      const keys = await panel<{ anon: string; service_role: string }>('keys')
      const base = location.origin.replace(/^http/, 'ws')
      const ws = new WebSocket(`${base}/realtime/v1/websocket?vsn=1.0.0&apikey=${encodeURIComponent(keys[role])}`)
      socket.current = ws
      let beat: ReturnType<typeof setInterval>
      ws.onopen = () => {
        beat = setInterval(() => send('heartbeat', {}, 'phoenix'), 25_000)
        const [schema, name] = table.includes('.') ? table.split('.', 2) : ['public', table]
        send('phx_join', {
          access_token: keys[role],
          config: {
            broadcast: { self: true, ack: false }, presence: { key: 'panel' }, private: secret,
            postgres_changes: table ? [{ event: '*', schema, table: name === '*' ? undefined : name }] : [],
          },
        })
      }
      ws.onmessage = ({ data }) => {
        const message = JSON.parse(data)
        if (message.topic === 'phoenix') return
        if (message.event === 'phx_reply') {
          if (message.payload.status === 'ok') setState('joined')
          else {
            toast(`No se pudo entrar: ${JSON.stringify(message.payload.response)}`, true)
            close()
          }
          return
        }
        add(message.event, message.payload)
      }
      ws.onclose = () => {
        clearInterval(beat)
        if (socket.current === ws) {
          toast('La conexión se cerró', true)
          socket.current = null
          setState('closed')
        }
      }
    } catch (error) {
      toast((error as Error).message, true)
      setState('closed')
    }
  }

  return (
    <Page title="Tiempo real" lead="Entre a un canal como lo haría una aplicación y vea lo que recibe.">
      <form className="section" onSubmit={(e) => { e.preventDefault(); void open() }}>
        <div className="pair">
          <Input label="Canal" value={channel} onChange={(e) => setChannel(e.target.value)} disabled={state !== 'closed'} required />
          <Input label="Tabla a seguir" value={table} onChange={(e) => setTable(e.target.value)} disabled={state !== 'closed'} hint="Opcional: public.pedidos, o * para todas las de public. Debe tener activados los cambios en vivo." />
        </div>
        <div className="actions">
          <Select label="Entrar como" value={role} onChange={(e) => setRole(e.target.value as typeof role)} disabled={state !== 'closed'}>
            <option value="service_role">Servidor: ve todo</option>
            <option value="anon">Visitante sin sesión</option>
          </Select>
          <Check label="Canal privado" hint="Exige políticas en realtime.messages." checked={secret} onChange={(e) => setSecret(e.target.checked)} disabled={state !== 'closed'} />
        </div>
        <div className="actions">
          {state === 'closed' ? <Button type="submit" tone="main">Entrar al canal</Button> : <Button onClick={close}>Salir del canal</Button>}
          {state === 'joined' && <Tag tone="good">conectado</Tag>}
          {state === 'opening' && <Tag>conectando</Tag>}
        </div>
      </form>
      {state === 'joined' && (
        <form className="section" onSubmit={(e) => {
          e.preventDefault()
          try {
            send('broadcast', { type: 'broadcast', event, payload: JSON.parse(payload) })
          } catch {
            toast('El contenido no es un JSON válido', true)
          }
        }}>
          <h2>Enviar un mensaje</h2>
          <div className="pair">
            <Input label="Evento" value={event} onChange={(e) => setEvent(e.target.value)} required />
            <Area label="Contenido" value={payload} onChange={(e) => setPayload(e.target.value)} style={{ minHeight: 38 }} rows={1} />
          </div>
          <div><Button type="submit">Enviar</Button></div>
        </form>
      )}
      <section className="section">
        <h2>Recibido</h2>
        {entries.length === 0 ? <Empty title={state === 'joined' ? 'Esperando eventos' : 'Entre a un canal para ver sus eventos'} /> : entries.map((entry) => (
          <div key={entry.key} className="stack">
            <span><Tag tone={entry.kind === 'phx_error' ? 'bad' : 'plain'}>{KINDS[entry.kind] ?? entry.kind}</Tag> <span className="hint">{entry.at}</span></span>
            <pre className="block">{entry.text}</pre>
          </div>
        ))}
      </section>
    </Page>
  )
}
