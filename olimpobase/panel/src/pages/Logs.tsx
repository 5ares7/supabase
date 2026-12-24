import { useDeferredValue, useEffect, useState } from 'react'
import { lit, sql } from '../api'
import { when } from '../format'
import { useLoad } from '../hooks'
import { Button, Check, Page, Ready, Table, Tag } from '../ui'

const SERVICES: [string, string][] = [['', 'Todos los servicios'], ['rest', 'Datos (REST)'], ['graphql', 'Datos (GraphQL)'], ['auth', 'Usuarios'], ['storage', 'Archivos'], ['realtime', 'Tiempo real'], ['functions', 'Funciones'], ['admin', 'Administración']]
const STATES: [string, string][] = [['', 'Cualquier resultado'], ['status < 400', 'Correctas'], ['status between 400 and 499', 'Rechazadas (4xx)'], ['status >= 500', 'Con error del servidor (5xx)']]
const SPANS: [string, string][] = [['1 hour', 'Última hora'], ['24 hours', 'Últimas 24 horas'], ['7 days', 'Últimos 7 días']]

export function Logs() {
  const [service, setService] = useState('')
  const [state, setState] = useState('')
  const [span, setSpan] = useState('24 hours')
  const [search, setSearch] = useState('')
  const term = useDeferredValue(search)
  const [live, setLive] = useState(false)
  const rows = useLoad(
    () => sql(`select at, service, method, path, status, duration_ms, host(ip) as ip, request_id from olimpo.request_logs
      where at > now() - interval '${span}' ${service && `and service = ${lit(service)}`} ${state && `and ${state}`}
      ${term && `and (path ilike ${lit(`%${term}%`)} or request_id = ${lit(term)} or host(ip) = ${lit(term)})`}
      order by at desc limit 200`),
    [service, state, span, term],
  )
  useEffect(() => {
    if (!live) return
    const timer = setInterval(rows.reload, 3000)
    return () => clearInterval(timer)
  }, [live, rows.reload])
  const options = (list: [string, string][]) => list.map(([value, label]) => <option key={value} value={value}>{label}</option>)
  return (
    <Page title="Registros" lead="Cada petición que atendió el servidor en los últimos siete días. Los parámetros no se guardan.">
      <div className="actions">
        <select className="input input-inline" aria-label="Servicio" value={service} onChange={(e) => setService(e.target.value)}>{options(SERVICES)}</select>
        <select className="input input-inline" aria-label="Resultado" value={state} onChange={(e) => setState(e.target.value)}>{options(STATES)}</select>
        <select className="input input-inline" aria-label="Periodo" value={span} onChange={(e) => setSpan(e.target.value)}>{options(SPANS)}</select>
        <input className="input input-inline" type="search" placeholder="Ruta, IP o número de petición" aria-label="Buscar" value={search} onChange={(e) => setSearch(e.target.value)} />
        <Check label="En vivo" checked={live} onChange={(e) => setLive(e.target.checked)} />
        <Button onClick={rows.reload}>Actualizar</Button>
      </div>
      <Ready of={rows}>
        {(list) => <Table rows={list} empty="Ninguna petición coincide" columns={[
          { key: 'at', title: 'Hora', render: (r) => when(r.at) },
          { key: 'service', title: 'Servicio', render: (r) => SERVICES.find(([s]) => s === r.service)?.[1] ?? String(r.service) },
          { key: 'path', title: 'Petición', render: (r) => <code>{String(r.method)} {String(r.path)}</code> },
          { key: 'status', title: 'Resultado', render: (r) => <Tag tone={Number(r.status) >= 500 ? 'bad' : Number(r.status) >= 400 ? 'warn' : 'good'}>{String(r.status)}</Tag> },
          { key: 'duration_ms', title: 'Tardó', align: 'right', render: (r) => `${r.duration_ms} ms` },
          { key: 'ip', title: 'IP' },
        ]} />}
      </Ready>
    </Page>
  )
}
