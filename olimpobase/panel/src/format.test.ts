import { expect, test } from 'vitest'
import { bytes, cell, csv, toDate, when } from './format'

test('sizes', () => {
  expect(bytes(0)).toBe('0 B')
  expect(bytes(1023)).toBe('1023 B')
  expect(bytes(1536)).toBe('1.5 KB')
  expect(bytes(5 * 1024 ** 4)).toBe('5.0 TB')
})

test('dates as Postgres prints them', () => {
  expect(when(null)).toBe('')
  expect(when('2026-03-05 12:00:00.123456+00')).toMatch(/2026/)
  expect(toDate('2126-03-05 12:00:00.5+00').getUTCFullYear()).toBe(2126)
  expect(when('infinity')).toBe('infinity')
})

test('cells and CSV', () => {
  expect(cell({ a: 1 })).toBe('{"a":1}')
  expect(cell(false)).toBe('false')
  expect(csv(['a', 'b'], [{ a: 'x,"y"', b: null }, { a: 'l1\nl2', b: 0 }])).toBe('a,b\r\n"x,""y""",\r\n"l1\nl2",0')
})
