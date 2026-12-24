import { Copy, X } from 'lucide-react'
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type FormEvent,
  type InputHTMLAttributes,
  type ReactNode,
  type SelectHTMLAttributes,
  type TextareaHTMLAttributes,
} from 'react'
import { ApiFailure } from './api'
import { cell } from './format'
import type { Loaded } from './hooks'

// Buttons and fields

type Tone = 'main' | 'plain' | 'quiet' | 'danger'
export function Button({ tone = 'plain', ...rest }: ButtonHTMLAttributes<HTMLButtonElement> & { tone?: Tone }) {
  return <button type="button" {...rest} className={`btn btn-${tone} ${rest.className ?? ''}`} />
}

export function Field({ label, hint, children }: { label: string; hint?: ReactNode; children: (id: string) => ReactNode }) {
  const id = useId()
  return (
    <div className="field">
      <label htmlFor={id}>{label}</label>
      {children(id)}
      {hint && <p className="hint">{hint}</p>}
    </div>
  )
}

type Labelled = { label: string; hint?: ReactNode }
export const Input = ({ label, hint, ...rest }: InputHTMLAttributes<HTMLInputElement> & Labelled) => (
  <Field label={label} hint={hint}>{(id) => <input id={id} className="input" autoComplete="off" {...rest} />}</Field>
)
export const Area = ({ label, hint, ...rest }: TextareaHTMLAttributes<HTMLTextAreaElement> & Labelled) => (
  <Field label={label} hint={hint}>{(id) => <textarea id={id} className="input" spellCheck={false} {...rest} />}</Field>
)
export const Select = ({ label, hint, ...rest }: SelectHTMLAttributes<HTMLSelectElement> & Labelled) => (
  <Field label={label} hint={hint}>{(id) => <select id={id} className="input" {...rest} />}</Field>
)
export const Check = ({ label, hint, ...rest }: InputHTMLAttributes<HTMLInputElement> & Labelled) => (
  <label className="check">
    <input type="checkbox" {...rest} />
    <span>
      {label}
      {hint && <small>{hint}</small>}
    </span>
  </label>
)

// Feedback

export function Problem({ error }: { error: Error | undefined }) {
  if (!error) return null
  const { code, hint } = error as ApiFailure
  return (
    <div className="problem" role="alert">
      <strong>{error.message}</strong>
      {hint && <p>{hint}</p>}
      {code && <code>{code}</code>}
    </div>
  )
}

export const Empty = ({ title, children }: { title: string; children?: ReactNode }) => (
  <div className="empty">
    <h3>{title}</h3>
    {children}
  </div>
)

/** Render loaded data, or what is happening instead. */
export function Ready<T>({ of, children }: { of: Loaded<T>; children: (data: T) => ReactNode }) {
  if (of.error) return <Problem error={of.error} />
  if (of.data === undefined) return <p className="loading" role="status">Cargando…</p>
  return <>{children(of.data)}</>
}

export const Tag = ({ tone = 'plain', children }: { tone?: 'plain' | 'good' | 'warn' | 'bad'; children: ReactNode }) => (
  <span className={`tag tag-${tone}`}>{children}</span>
)

const ToastContext = createContext<(text: string, bad?: boolean) => void>(() => undefined)
export const useToast = () => useContext(ToastContext)

export function Toasts({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<{ key: number; text: string; bad: boolean }[]>([])
  const next = useRef(0)
  const show = useCallback((text: string, bad = false) => {
    const key = next.current++
    setItems((all) => [...all.slice(-3), { key, text, bad }])
    setTimeout(() => setItems((all) => all.filter((item) => item.key !== key)), bad ? 9000 : 4000)
  }, [])
  return (
    <ToastContext value={show}>
      {children}
      <div className="toasts" aria-live="polite">
        {items.map((item) => (
          <div key={item.key} className={item.bad ? 'toast toast-bad' : 'toast'}>{item.text}</div>
        ))}
      </div>
    </ToastContext>
  )
}

/** Run an action, report the result and tell whether it is still running. */
export function useAction() {
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  const run = useCallback(
    async (action: () => Promise<unknown>, done?: string) => {
      setBusy(true)
      try {
        await action()
        if (done) toast(done)
        return true
      } catch (error) {
        toast((error as Error).message, true)
        return false
      } finally {
        setBusy(false)
      }
    },
    [toast],
  )
  return { run, busy }
}

export function CopyButton({ value, label = 'Copiar' }: { value: string; label?: string }) {
  const toast = useToast()
  return (
    <Button
      tone="quiet"
      aria-label={label}
      title={label}
      onClick={() =>
        // Only available over HTTPS or on localhost.
        navigator.clipboard
          ? navigator.clipboard.writeText(value).then(() => toast('Copiado'), () => toast('El navegador no permitió copiar', true))
          : toast('Para copiar hace falta HTTPS; seleccione el texto a mano', true)
      }
    >
      <Copy size={15} />
    </Button>
  )
}

// Dialogs

export function Dialog(props: {
  title: string
  onClose: () => void
  children: ReactNode
  wide?: boolean
  /** Turns the content into a form. */
  submit?: { label: string; action: () => Promise<unknown> | unknown; tone?: Tone; disabled?: boolean }
}) {
  const ref = useRef<HTMLDialogElement>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<Error>()
  useEffect(() => ref.current?.showModal(), [])
  const send = async (event: FormEvent) => {
    event.preventDefault()
    if (!props.submit || busy) return
    setBusy(true)
    setError(undefined)
    try {
      await props.submit.action()
      props.onClose()
    } catch (failure) {
      setError(failure as Error)
      setBusy(false)
    }
  }
  return (
    <dialog ref={ref} className={props.wide ? 'dialog dialog-wide' : 'dialog'} onClose={props.onClose} aria-label={props.title}>
      <form onSubmit={send}>
        <header>
          <h2>{props.title}</h2>
          <Button tone="quiet" aria-label="Cerrar" onClick={() => ref.current?.close()}><X size={18} /></Button>
        </header>
        <div className="dialog-body">
          {props.children}
          <Problem error={error} />
        </div>
        {props.submit && (
          <footer>
            <Button onClick={() => ref.current?.close()}>Cancelar</Button>
            <Button type="submit" tone={props.submit.tone ?? 'main'} disabled={busy || props.submit.disabled}>
              {busy ? 'Un momento…' : props.submit.label}
            </Button>
          </footer>
        )}
      </form>
    </dialog>
  )
}

/** Confirmation for actions that destroy data. */
export function Confirm(props: { title: string; children: ReactNode; label: string; action: () => Promise<unknown>; onClose: () => void; type?: string }) {
  const [typed, setTyped] = useState('')
  return (
    <Dialog
      title={props.title}
      onClose={props.onClose}
      submit={{ label: props.label, action: props.action, tone: 'danger', disabled: props.type !== undefined && typed !== props.type }}
    >
      <div className="prose">{props.children}</div>
      {props.type !== undefined && (
        <Input label={`Escriba ${props.type} para confirmar`} value={typed} onChange={(e) => setTyped(e.target.value)} autoFocus />
      )}
    </Dialog>
  )
}

// Layout

export const Page = ({ title, lead, actions, children }: { title: string; lead?: ReactNode; actions?: ReactNode; children: ReactNode }) => (
  <div className="page">
    <header className="page-head">
      <div>
        <h1>{title}</h1>
        {lead && <p>{lead}</p>}
      </div>
      {actions && <div className="actions">{actions}</div>}
    </header>
    {children}
  </div>
)

export function Tabs<T extends string>({ value, options, onChange, label }: { value: T; options: [T, string][]; onChange: (value: T) => void; label: string }) {
  return (
    <div className="tabs" role="tablist" aria-label={label}>
      {options.map(([key, text]) => (
        <button key={key} type="button" role="tab" aria-selected={key === value} onClick={() => onChange(key)}>{text}</button>
      ))}
    </div>
  )
}

export interface Column<T> {
  key: string
  title: ReactNode
  render?: (row: T) => ReactNode
  align?: 'right'
}

/** Read-only table. */
export function Table<T extends object>({ rows, columns, onRow, empty = 'No hay nada que mostrar' }: { rows: T[]; columns: Column<T>[]; onRow?: (row: T) => void; empty?: string }) {
  if (rows.length === 0) return <Empty title={empty} />
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>{columns.map((column) => <th key={column.key} className={column.align}>{column.title}</th>)}</tr>
        </thead>
        <tbody>
          {rows.map((row, index) => (
            <tr key={index} onClick={onRow && (() => onRow(row))} className={onRow && 'clickable'}>
              {columns.map((column) => (
                <td key={column.key} className={column.align}>
                  {column.render ? column.render(row) : cell((row as Record<string, unknown>)[column.key])}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

/** Results of an arbitrary query. */
export function Results({ rows }: { rows: Record<string, unknown>[] }) {
  const columns = useMemo(() => Object.keys(rows[0] ?? {}), [rows])
  if (rows.length === 0) return <Empty title="La consulta terminó sin devolver filas" />
  return (
    <div className="table-wrap data">
      <table className="table">
        <thead><tr>{columns.map((column) => <th key={column}>{column}</th>)}</tr></thead>
        <tbody>
          {rows.slice(0, 1000).map((row, index) => (
            <tr key={index}>
              {columns.map((column) => <td key={column} title={cell(row[column])}><Value value={row[column]} /></td>)}
            </tr>
          ))}
        </tbody>
      </table>
      {rows.length > 1000 && <p className="hint">Se muestran 1000 de {rows.length} filas. Descargue el CSV para verlas todas.</p>}
    </div>
  )
}

export const Value = ({ value }: { value: unknown }) =>
  value === null || value === undefined ? <span className="null">NULL</span> : <>{cell(value).slice(0, 300)}</>

/** Teal marble with a gold vein. The one ornament of the panel. */
export function Marble({ className }: { className?: string }) {
  const id = useId().replace(/[^a-z0-9]/gi, '')
  return (
    <svg className={className} aria-hidden="true" preserveAspectRatio="none">
      <filter id={id} x="0" y="0" width="100%" height="100%" colorInterpolationFilters="sRGB">
        <feTurbulence type="fractalNoise" baseFrequency="0.0032 0.0075" numOctaves="6" seed="11" />
        <feColorMatrix values="2.6 0 0 0 -0.8  2.6 0 0 0 -0.8  2.6 0 0 0 -0.8  0 0 0 0 1" />
        <feComponentTransfer>
          <feFuncR type="table" tableValues=".03 .04 .05 .07 .05 .05 .08 .85 .10 .16 .13 .10 .08 .22 .16 .09 .05" />
          <feFuncG type="table" tableValues=".12 .16 .20 .27 .22 .22 .30 .60 .32 .48 .44 .36 .30 .58 .47 .33 .22" />
          <feFuncB type="table" tableValues=".12 .17 .22 .28 .24 .24 .31 .19 .33 .45 .43 .37 .32 .59 .46 .34 .24" />
        </feComponentTransfer>
      </filter>
      <rect width="100%" height="100%" filter={`url(#${id})`} />
    </svg>
  )
}
