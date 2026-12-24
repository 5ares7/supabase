import { afterEach, expect, test, vi } from 'vitest'
import { ApiFailure, id, lit, onExpired, panel, sql } from './api'

const answer = (status: number, body: string, type = 'application/json') =>
  vi.stubGlobal('fetch', vi.fn(async () => new Response(status === 204 ? null : body, { status, headers: { 'content-type': type } })))

afterEach(() => vi.unstubAllGlobals())

test('quotes identifiers and literals', () => {
  expect(id('mi "tabla"')).toBe('"mi ""tabla"""')
  expect(lit("O'Hara")).toBe("'O''Hara'")
  expect(lit("a\\' or 1=1")).toBe(" E'a\\\\'' or 1=1'")
})

test('sends SQL with its parameters', async () => {
  answer(200, '[{"n":1}]')
  expect(await sql('select $1 as n', [1])).toEqual([{ n: 1 }])
  const [path, init] = vi.mocked(fetch).mock.calls[0]!
  expect(path).toBe('/panel/api/service/pg/query')
  expect(JSON.parse(String(init!.body))).toEqual({ query: 'select $1 as n', parameters: [1] })
})

test('reads the message of every service', async () => {
  answer(400, '{"msg":"correo inválido","code":"validation_failed"}')
  await expect(panel('x')).rejects.toMatchObject({ message: 'correo inválido', status: 400, code: 'validation_failed' })
  answer(502, '')
  await expect(panel('x')).rejects.toThrow('El servidor respondió 502')
  vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('network') }))
  await expect(panel('x')).rejects.toBeInstanceOf(ApiFailure)
})

test('announces an ended session, but not a 401 from a service', async () => {
  const listener = vi.fn()
  const stop = onExpired(listener)
  answer(401, '{"message":"no"}')
  await expect(panel('service/auth/v1/user')).rejects.toThrow('no')
  expect(listener).not.toHaveBeenCalled()
  vi.stubGlobal('fetch', vi.fn(async () => new Response('{}', { status: 401, headers: { 'x-panel-session-ended': '1' } })))
  await expect(panel('keys')).rejects.toBeInstanceOf(ApiFailure)
  expect(listener).toHaveBeenCalledOnce()
  stop()
})

test('an empty answer has no body', async () => {
  answer(204, '')
  expect(await panel('x')).toBeUndefined()
})
