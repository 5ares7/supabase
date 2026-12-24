import {
  Activity, BookOpen, Code2, Database, HardDrive, House, KeyRound, LogOut, Menu, Moon, Radio, Settings,
  ShieldCheck, Sun, Table2, TerminalSquare, Timer, Users, Zap, type LucideIcon,
} from 'lucide-react'
import { lazy, Suspense, useEffect, useState, type ComponentType, type FormEvent } from 'react'
import { Link, Redirect, Route, Router, Switch, useLocation } from 'wouter'
import { json, onExpired, panel } from './api'
import { useStored } from './hooks'
import { Button, Empty, Input, Marble, Problem } from './ui'

const page = (load: () => Promise<Record<string, ComponentType>>, name: string) =>
  lazy(async () => ({ default: (await load())[name]! }))
const Home = page(() => import('./pages/Home'), 'Home')
const Tables = page(() => import('./pages/Tables'), 'Tables')
const Sql = page(() => import('./pages/Sql'), 'Sql')
const DatabasePage = page(() => import('./pages/Database'), 'DatabasePage')
const UsersPage = page(() => import('./pages/Users'), 'UsersPage')
const Policies = page(() => import('./pages/Policies'), 'Policies')
const Files = page(() => import('./pages/Files'), 'Files')
const Functions = page(() => import('./pages/Functions'), 'Functions')
const Realtime = page(() => import('./pages/Realtime'), 'Realtime')
const Automation = page(() => import('./pages/Automation'), 'Automation')
const Vault = page(() => import('./pages/Vault'), 'Vault')
const Logs = page(() => import('./pages/Logs'), 'Logs')
const Advisor = page(() => import('./pages/Advisor'), 'Advisor')
const ApiDocs = page(() => import('./pages/ApiDocs'), 'ApiDocs')
const SettingsPage = page(() => import('./pages/Settings'), 'SettingsPage')

const NAV: [string, string, LucideIcon][][] = [
  [['/', 'Inicio', House], ['/tablas', 'Tablas', Table2], ['/sql', 'SQL', TerminalSquare], ['/base', 'Base de datos', Database]],
  [
    ['/usuarios', 'Usuarios', Users], ['/politicas', 'Políticas', ShieldCheck], ['/archivos', 'Archivos', HardDrive],
    ['/funciones', 'Funciones', Code2], ['/tiempo-real', 'Tiempo real', Radio],
  ],
  [['/automatizar', 'Automatizar', Timer], ['/secretos', 'Secretos', KeyRound]],
  [['/registros', 'Registros', Activity], ['/asesor', 'Asesor', Zap], ['/api', 'API', BookOpen], ['/ajustes', 'Ajustes', Settings]],
]

export function App() {
  const [user, setUser] = useState<string | null>()
  const [theme, setTheme] = useStored('olimpo-tema', matchMedia('(prefers-color-scheme: dark)').matches ? 'oscuro' : 'claro')
  useEffect(() => {
    document.documentElement.dataset.tema = theme
  }, [theme])
  useEffect(() => {
    panel<{ username: string }>('session').then((s) => setUser(s.username), () => setUser(null))
    return onExpired(() => setUser(null))
  }, [])
  if (user === undefined) return null
  if (user === null) return <Login onDone={setUser} />
  return (
    <Router base="/panel">
      <Shell theme={theme} setTheme={setTheme} onLeave={() => setUser(null)} />
    </Router>
  )
}

function Login({ onDone }: { onDone: (user: string) => void }) {
  const [username, setUsername] = useState('admin')
  const [password, setPassword] = useState('')
  const [error, setError] = useState<Error>()
  const [busy, setBusy] = useState(false)
  const send = async (event: FormEvent) => {
    event.preventDefault()
    setBusy(true)
    setError(undefined)
    try {
      onDone((await panel<{ username: string }>('login', json('POST', { username, password }))).username)
    } catch (failure) {
      const { status } = failure as { status?: number }
      setError(status === 401 ? new Error('El usuario o la contraseña no coinciden') : (failure as Error))
      setBusy(false)
    }
  }
  return (
    <main className="login">
      <div className="login-art"><Marble className="marble" /></div>
      <form onSubmit={send}>
        <h1>Olimpobase</h1>
        <Input label="Usuario" value={username} onChange={(e) => setUsername(e.target.value)} autoComplete="username" required />
        <Input label="Contraseña" type="password" value={password} onChange={(e) => setPassword(e.target.value)} autoComplete="current-password" required autoFocus />
        <Problem error={error} />
        <Button type="submit" tone="main" disabled={busy}>{busy ? 'Entrando…' : 'Entrar'}</Button>
      </form>
    </main>
  )
}

function Shell({ theme, setTheme, onLeave }: { theme: string; setTheme: (theme: string) => void; onLeave: () => void }) {
  const [location] = useLocation()
  const [open, setOpen] = useState(false)
  useEffect(() => setOpen(false), [location])
  const active = (path: string) => (path === '/' ? location === '/' : location === path || location.startsWith(`${path}/`))
  const title = NAV.flat().find(([path]) => active(path))?.[1]
  useEffect(() => {
    document.title = title ? `${title} | Olimpobase` : 'Olimpobase'
  }, [title])
  const dark = theme === 'oscuro'
  return (
    <div className="shell">
      <div className="menu">
        <Button tone="quiet" aria-label="Abrir el menú" aria-expanded={open} onClick={() => setOpen(!open)}><Menu size={20} /></Button>
        {title ?? 'Olimpobase'}
      </div>
      <nav className={open ? 'nav open' : 'nav'} aria-label="Secciones">
        <Link href="/" className="brand"><img src="/panel/olimpo.svg" alt="" />Olimpobase</Link>
        {NAV.map((group, index) => (
          <ul key={index}>
            {group.map(([path, label, Icon]) => (
              <li key={path}>
                <Link href={path} aria-current={active(path) ? 'page' : undefined}><Icon size={18} />{label}</Link>
              </li>
            ))}
          </ul>
        ))}
        <div className="nav-foot">
          <Button tone="quiet" aria-label={dark ? 'Usar tema claro' : 'Usar tema oscuro'} onClick={() => setTheme(dark ? 'claro' : 'oscuro')}>
            {dark ? <Sun size={18} /> : <Moon size={18} />}
          </Button>
          <Button tone="quiet" onClick={() => void panel('session', { method: 'DELETE' }).finally(onLeave)}><LogOut size={18} />Salir</Button>
        </div>
      </nav>
      <main className="main" onClick={() => open && setOpen(false)}>
        <Suspense fallback={null}>
          <Switch>
            <Route path="/" component={Home} />
            <Route path="/tablas/:schema?/:table?" component={Tables} />
            <Route path="/sql/:query?" component={Sql} />
            <Route path="/base/:tab?" component={DatabasePage} />
            <Route path="/usuarios" component={UsersPage} />
            <Route path="/politicas" component={Policies} />
            <Route path="/archivos/:bucket?" component={Files} />
            <Route path="/funciones/:slug?" component={Functions} />
            <Route path="/tiempo-real" component={Realtime} />
            <Route path="/automatizar/:tab?" component={Automation} />
            <Route path="/secretos" component={Vault} />
            <Route path="/registros" component={Logs} />
            <Route path="/asesor" component={Advisor} />
            <Route path="/api" component={ApiDocs} />
            <Route path="/ajustes" component={SettingsPage} />
            <Route path="/index.html"><Redirect to="/" /></Route>
            <Route>
              <div className="page"><Empty title="Esta página no existe"><Link href="/">Ir al inicio</Link></Empty></div>
            </Route>
          </Switch>
        </Suspense>
      </main>
    </div>
  )
}

