/** Access to the server. Every call uses the session cookie; no key is kept here. */

export class ApiFailure extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly code?: string,
    readonly hint?: string,
  ) {
    super(message)
  }
}

const expired = new Set<() => void>()
/** Called when the panel session is over, not when a service answers 401. */
export function onExpired(listener: () => void) {
  expired.add(listener)
  return () => void expired.delete(listener)
}

async function failure(res: Response): Promise<ApiFailure> {
  const text = await res.text()
  try {
    const body = JSON.parse(text)
    const message = body.message ?? body.msg ?? body.error_description ?? body.error ?? text
    return new ApiFailure(String(message), res.status, body.code, body.hint ?? undefined)
  } catch {
    return new ApiFailure(text || `El servidor respondió ${res.status}`, res.status)
  }
}

export async function panel<T>(path: string, init: RequestInit = {}): Promise<T> {
  let res: Response
  try {
    res = await fetch(`/panel/api/${path}`, init)
  } catch {
    throw new ApiFailure('No hay conexión con el servidor', 0)
  }
  if (res.headers.has('x-panel-session-ended')) expired.forEach((listener) => listener())
  if (!res.ok) throw await failure(res)
  if (res.status === 204) return undefined as T
  const type = res.headers.get('content-type') ?? ''
  return (type.includes('json') ? await res.json() : await res.text()) as T
}

export function json(method: string, body?: unknown): RequestInit {
  return { method, headers: { 'content-type': 'application/json' }, body: body === undefined ? undefined : JSON.stringify(body) }
}

/** Call one of the platform services as an administrator. */
export function service<T>(path: string, init?: RequestInit): Promise<T> {
  return panel<T>(`service/${path}`, init)
}

export type Row = Record<string, unknown>

export function sql<T = Row>(query: string, parameters: unknown[] = []): Promise<T[]> {
  return service<T[]>('pg/query', json('POST', { query, parameters }))
}

/** Quote an identifier. */
export const id = (name: string) => `"${name.replaceAll('"', '""')}"`
/** Quote a literal. */
export const lit = (value: string) => {
  const quoted = `'${value.replaceAll("'", "''")}'`
  return value.includes('\\') ? ` E${quoted.replaceAll('\\', '\\\\')}` : quoted
}
