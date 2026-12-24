const number = new Intl.NumberFormat('es-HN')
const dateTime = new Intl.DateTimeFormat('es-HN', { dateStyle: 'medium', timeStyle: 'short' })

export const count = (value: unknown) => number.format(Number(value ?? 0))

/** Postgres prints `2026-01-01 10:00:00+00`, which `Date` rejects. */
export const toDate = (value: unknown) => new Date(String(value).replace(' ', 'T').replace(/([+-]\d\d)$/, '$1:00'))

export function when(value: unknown): string {
  if (!value) return ''
  const date = toDate(value)
  return Number.isNaN(date.getTime()) ? String(value) : dateTime.format(date)
}

export function bytes(value: unknown): string {
  let size = Number(value ?? 0)
  for (const unit of ['B', 'KB', 'MB', 'GB']) {
    if (size < 1024) return `${unit === 'B' ? size : size.toFixed(1)} ${unit}`
    size /= 1024
  }
  return `${size.toFixed(1)} TB`
}

export function cell(value: unknown): string {
  if (value === null || value === undefined) return ''
  return typeof value === 'object' ? JSON.stringify(value) : String(value)
}

export function csv(columns: string[], rows: Record<string, unknown>[]): string {
  const quote = (text: string) => (/[",\n\r]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text)
  return [columns, ...rows.map((row) => columns.map((column) => cell(row[column])))]
    .map((line) => line.map(quote).join(','))
    .join('\r\n')
}

export function download(name: string, content: string | Blob, type = 'text/plain') {
  const url = URL.createObjectURL(content instanceof Blob ? content : new Blob([content], { type }))
  const link = document.createElement('a')
  link.href = url
  link.download = name
  link.click()
  setTimeout(() => URL.revokeObjectURL(url), 10_000)
}
