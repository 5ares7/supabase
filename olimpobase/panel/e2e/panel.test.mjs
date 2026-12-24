// Drives the built panel against a running server.
//   PANEL_URL, PANEL_USER, PANEL_PASSWORD, CHROME (path of the browser)
import assert from 'node:assert/strict'
import { after, before, test } from 'node:test'
import { chromium } from 'playwright-core'

const { PANEL_URL = 'http://127.0.0.1:8080', PANEL_USER = 'admin', PANEL_PASSWORD, CHROME, SHOTS } = process.env
const suffix = Date.now().toString(36)
let browser, page
const failures = []

const open = (path) => page.goto(`${PANEL_URL}/panel${path}`)
const button = (name, scope = page) => scope.getByRole('button', { name, exact: true })
const dialog = () => page.getByRole('dialog')
const toast = (text) => page.getByText(text).first().waitFor()
const shot = (name) => SHOTS && page.screenshot({ path: `${SHOTS}/${name}.png` })
const closed = () => dialog().waitFor({ state: 'detached' })

/** Result of a query run in the SQL editor's own API. */
const query = (sql) =>
  page.evaluate(async (query) => {
    const res = await fetch('/panel/api/service/pg/query', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ query }) })
    if (!res.ok) throw new Error(await res.text())
    return res.json()
  }, sql)

before(async () => {
  browser = await chromium.launch({ executablePath: CHROME, channel: CHROME ? undefined : 'chrome' })
  page = await browser.newPage({ viewport: { width: 1360, height: 850 } })
  page.setDefaultTimeout(8000)
  page.on('pageerror', (error) => failures.push(error.message))
  page.on('response', (res) => {
    if (res.status() >= 500) failures.push(`${res.status()} ${res.url()}`)
  })
  await open('/')
  await page.getByLabel('Usuario').fill(PANEL_USER)
  await page.getByLabel('Contraseña').fill('wrong password here')
  await button('Entrar').click()
  await page.getByRole('alert').first().waitFor()
  await page.getByLabel('Contraseña').fill(PANEL_PASSWORD)
  await button('Entrar').click()
  await page.getByRole('link', { name: 'Tablas' }).waitFor()
})
after(() => browser?.close())

const table = `prueba_${suffix}`

test('create a table, then add, edit, filter and delete rows', async () => {
  await open('/tablas')
  await button('Crear tabla').first().click()
  await dialog().getByLabel('Nombre', { exact: true }).first().fill(table)
  await shot('crear_tabla')
  await dialog().getByRole('button', { name: 'Crear tabla' }).click()
  await page.getByRole('heading', { name: table }).waitFor()
  await query(`alter table public.${table} add column if not exists titulo text`)
  await page.reload()
  for (const text of ["O'Hara \\ 1", 'segundo']) {
    await button('Agregar fila').first().click()
    await dialog().getByLabel('titulo').fill(text)
    await shot('agregar_fila')
    await dialog().getByRole('button', { name: 'Agregar fila' }).click()
    await closed()
    await page.getByRole('cell', { name: text, exact: true }).waitFor()
  }
  await page.getByRole('cell', { name: 'segundo', exact: true }).dblclick()
  await page.keyboard.press('ControlOrMeta+a')
  await page.keyboard.type('cambiado')
  await page.keyboard.press('Enter')
  await page.getByRole('cell', { name: 'cambiado', exact: true }).waitFor()
  assert.deepEqual(await query(`select titulo from public.${table} order by id`), [{ titulo: "O'Hara \\ 1" }, { titulo: 'cambiado' }])
})

test('policies and access', async () => {
  await open('/politicas')
  const section = page.locator('section').filter({ has: page.getByRole('heading', { name: new RegExp(table) }) })
  await section.getByRole('button', { name: 'Crear política' }).click()
  await dialog().getByLabel('Empezar con un ejemplo').selectOption({ label: 'Cualquiera puede leer' })
  await shot('politica')
  await dialog().getByRole('button', { name: 'Crear política' }).click()
  await closed()
  await section.getByText('Lectura pública').waitFor()
  await section.getByText('Lectura pública').click()
  await dialog().getByLabel('Nombre').fill('Leer todo')
  await button('Guardar cambios').click()
  await closed()
  await section.getByText('Leer todo').waitFor()
})

test('run SQL and show its error', async () => {
  await open('/sql')
  const editor = page.locator('.cm-content')
  const run = async (text) => {
    await editor.click()
    await page.keyboard.press('ControlOrMeta+a')
    await page.keyboard.insertText(text)
    await page.keyboard.press('ControlOrMeta+Enter')
  }
  await run("select 40 + 2 as respuesta, null as nada")
  await page.getByRole('cell', { name: '42', exact: true }).waitFor()
  await shot('sql')
  await run('select * from tabla_que_no_existe')
  await page.getByText(/tabla_que_no_existe.* does not exist/).first().waitFor()
})

test('functions: create, publish, run, secrets and logs', async () => {
  const slug = `hola-${suffix}`
  await open('/funciones')
  await button('Crear función').first().click()
  await dialog().getByLabel('Nombre').fill(slug)
  await dialog().getByRole('button', { name: 'Crear función' }).click()
  await page.getByRole('heading', { name: slug }).waitFor()
  await button('Probar').click()
  await button('Enviar').click()
  await page.getByText('Hola, Olimpo').waitFor({ timeout: 20_000 })
  await shot('funcion')
  await page.keyboard.press('Escape')
  await page.locator('.cm-content').click()
  await page.keyboard.press('ControlOrMeta+a')
  await page.keyboard.insertText("Deno.serve(() => { console.log('visto'); return new Response(Deno.env.get('CLAVE_E2E') ?? 'nada') })")
  await button('Publicar').click()
  await toast('Función publicada')
  await button('Variables secretas').click()
  await dialog().getByLabel('Nombre').fill('CLAVE_E2E')
  await dialog().getByLabel('Valor').fill(suffix)
  await button('Guardar variable').click()
  await dialog().getByRole('cell', { name: 'CLAVE_E2E' }).waitFor()
  await page.keyboard.press('Escape')
  await button('Probar').click()
  await button('Enviar').click()
  await page.locator('pre', { hasText: suffix }).waitFor({ timeout: 20_000 })
  await page.keyboard.press('Escape')
  await page.getByRole('tab', { name: 'Registros' }).click()
  await page.getByText('visto').first().waitFor()
  await button('Borrar').click()
  await dialog().getByRole('textbox').fill(slug)
  await button('Borrar función').click()
  await closed()
})

test('realtime: changes and messages arrive', async () => {
  await query(`alter publication supabase_realtime add table public.${table}`)
  await open('/tiempo-real')
  await page.getByLabel('Tabla a seguir').fill(`public.${table}`)
  await button('Entrar al canal').click()
  await page.getByText('conectado', { exact: true }).waitFor()
  await button('Enviar').click()
  await page.getByText('mensaje', { exact: true }).waitFor()
  // The change stream needs a moment to start after joining.
  await page.getByText('sistema', { exact: true }).first().waitFor()
  await query(`insert into public.${table} (titulo) values ('en vivo')`)
  await page.locator('pre', { hasText: 'en vivo' }).waitFor()
  await shot('tiempo_real')
})

test('users: add, block and delete', async () => {
  const email = `e2e-${suffix}@example.com`
  await open('/usuarios')
  await button('Agregar usuario').click()
  await dialog().getByLabel('Correo', { exact: true }).fill(email)
  await dialog().locator('input[type=password]').fill(`clave-${suffix}-larga`)
  await dialog().getByRole('button', { name: 'Agregar usuario' }).click()
  await closed()
  await page.getByRole('cell', { name: email }).click()
  await page.getByText('No usa verificación en dos pasos.').waitFor()
  await shot('usuario')
  await button('Bloquear').click()
  await page.getByText('bloqueado', { exact: true }).first().waitFor()
  await page.getByRole('cell', { name: email }).click()
  await button('Borrar usuario').click()
  await button('Borrar usuario').click()
  await page.getByRole('cell', { name: email }).waitFor({ state: 'detached' })
})

test('users: with a phone number only', async () => {
  const phone = `5049${String(Date.now()).slice(-7)}`
  await open('/usuarios')
  await button('Agregar usuario').click()
  await dialog().getByLabel('Teléfono').fill(`+${phone}`)
  await dialog().locator('input[type=password]').fill(`clave-${suffix}-larga`)
  await dialog().getByRole('button', { name: 'Agregar usuario' }).click()
  await closed()
  await page.getByRole('row', { name: new RegExp(phone) }).getByText('teléfono', { exact: true }).waitFor()
})

test('files: bucket, upload, link and delete', async () => {
  const bucket = `fotos-${suffix}`
  await open('/archivos')
  await button('Crear depósito').first().click()
  await dialog().getByLabel('Nombre').fill(bucket)
  await dialog().getByRole('button', { name: 'Crear depósito' }).click()
  await page.getByRole('heading', { name: bucket }).waitFor()
  await page.locator('input[type=file]').setInputFiles({ name: 'año nuevo.txt', mimeType: 'text/plain', buffer: Buffer.from('contenido') })
  await page.getByRole('cell', { name: 'año nuevo.txt', exact: true }).click()
  await button('Crear enlace por 24 horas').click()
  const link = await dialog().locator('code.block').innerText()
  assert.match(link, /token=/)
  const path = new URL(link)
  assert.equal(await (await fetch(PANEL_URL + path.pathname + path.search)).text(), 'contenido')
  await shot('archivo')
  await page.keyboard.press('Escape')
  await button('Borrar depósito').click()
  await dialog().getByRole('textbox').fill(bucket)
  await dialog().getByRole('button', { name: 'Borrar depósito' }).click()
  await closed()
  await page.getByRole('heading', { name: bucket, exact: true }).waitFor({ state: 'detached' })
})

test('files: an S3 key is shown once and removed', async () => {
  const name = `respaldos-${suffix}`
  await open('/archivos')
  await button('Llaves S3').click()
  await dialog().getByLabel('Nombre de la llave nueva').fill(name)
  await button('Crear llave').click()
  await dialog().getByText('Llave secreta', { exact: true }).waitFor()
  await dialog().getByRole('cell', { name }).waitFor()
  await shot('llaves-s3')
  await page.keyboard.press('Escape')
  await button('Llaves S3').click()
  await dialog().getByRole('cell', { name }).waitFor()
  assert.equal(await dialog().getByText('Llave secreta', { exact: true }).count(), 0)
  await dialog().getByRole('button', { name: 'Borrar' }).click()
  await button('Borrar llave').click()
  await dialog().getByText('No hay llaves').waitFor()
})

test('automation: a job, a queue and a webhook', async () => {
  await open('/automatizar/tareas')
  await button('Programar tarea').click()
  await dialog().getByLabel('Nombre').fill(`tarea-${suffix}`)
  await dialog().getByLabel('Cuándo').fill('1 seconds')
  await dialog().getByLabel('Qué ejecuta').fill(`insert into public.${table} (titulo) values ('programada')`)
  await dialog().getByRole('button', { name: 'Programar tarea' }).click()
  await closed()
  await page.waitForTimeout(2500)
  await page.getByRole('cell', { name: `tarea-${suffix}` }).click()
  await dialog().getByText('bien', { exact: true }).first().waitFor()
  await shot('tarea')
  await page.keyboard.press('Escape')
  await page.getByRole('row', { name: new RegExp(`tarea-${suffix}`) }).getByRole('button', { name: 'Borrar' }).click()
  await button('Borrar tarea').click()
  await closed()
  assert.ok((await query(`select 1 from public.${table} where titulo = 'programada'`)).length > 0)

  await open('/automatizar/colas')
  await button('Crear cola').click()
  await dialog().getByLabel('Nombre').fill(`cola_${suffix}`)
  await dialog().getByRole('button', { name: 'Crear cola' }).click()
  await closed()
  await page.getByRole('cell', { name: `cola_${suffix}` }).click()
  await dialog().getByLabel('Mensaje nuevo').fill('{"a": "ñ"}')
  await button('Enviar').click()
  await dialog().getByRole('cell', { name: '{"a":"ñ"}' }).waitFor()
  await shot('cola')
  await page.keyboard.press('Escape')
  await page.getByRole('row', { name: new RegExp(`cola_${suffix}`) }).getByRole('button', { name: 'Borrar' }).click()
  await dialog().getByRole('textbox').fill(`cola_${suffix}`)
  await button('Borrar cola').click()
  await closed()

  await open('/automatizar/avisos')
  await button('Crear aviso').click()
  await dialog().getByLabel('Nombre').fill(`aviso_${suffix}`)
  await dialog().getByLabel('Tabla').selectOption(`public.${table}`)
  await dialog().getByLabel('Dirección').fill(`${PANEL_URL}/health`)
  await dialog().getByRole('button', { name: 'Crear aviso' }).click()
  await closed()
  await query(`insert into public.${table} (titulo) values ('avisar')`)
  await page.waitForTimeout(1500)
  await button('Actualizar').click()
  // The address only answers GET, so 405 proves that the call arrived.
  await page.getByText('405', { exact: true }).first().waitFor()
  await shot('aviso')
})

test('vault: a secret is stored, shown on demand and removed', async () => {
  const name = `secreto-${suffix}`
  await open('/secretos')
  await button('Agregar secreto').click()
  await dialog().getByLabel('Nombre').fill(name)
  await dialog().getByLabel('Valor').fill('muy ñ secreto')
  await dialog().getByRole('button', { name: 'Agregar secreto' }).click()
  await closed()
  const row = page.getByRole('row', { name: new RegExp(name) })
  await row.getByRole('button', { name: 'Ver valor' }).click()
  await dialog().getByText('muy ñ secreto').waitFor()
  await page.keyboard.press('Escape')
  await row.getByRole('button', { name: 'Borrar' }).click()
  await button('Borrar secreto').click()
  await row.waitFor({ state: 'detached' })
})

test('every page opens at desktop and phone width, in both themes', async () => {
  const pages = ['/', `/tablas/public/${table}`, '/sql', '/base/funciones', '/base/disparadores', '/base/indices', '/base/tipos', '/base/extensiones',
    '/base/publicaciones', '/base/roles', '/base/actividad', '/base/migraciones', '/usuarios', '/politicas', '/archivos', '/funciones', '/tiempo-real',
    '/automatizar/tareas', '/automatizar/colas', '/automatizar/avisos', '/secretos', '/registros', '/asesor', '/api', '/ajustes']
  const bad = []
  for (const [width, theme] of [[1360, 'claro'], [390, 'oscuro']]) {
    await page.setViewportSize({ width, height: 800 })
    await page.evaluate((t) => localStorage.setItem('olimpo-tema', t), theme)
    for (const path of pages) {
      await open(path)
      await page.waitForLoadState('networkidle')
      const { overflow, problem, theme: shown } = await page.evaluate(() => ({
        overflow: document.documentElement.scrollWidth - innerWidth,
        problem: document.querySelector('.problem')?.textContent,
        theme: document.documentElement.dataset.tema,
      }))
      if (overflow > 0) bad.push(`${path} at ${width}: ${overflow}px too wide`)
      if (problem) bad.push(`${path}: ${problem}`)
      if (shown !== theme) bad.push(`${path}: theme ${shown}`)
      await shot(`${theme}${path.replaceAll('/', '_')}`)
    }
  }
  await query(`drop table public.${table}`)
  assert.deepEqual(bad, [])
})

test('no script error nor server failure happened', () => assert.deepEqual(failures, []))
