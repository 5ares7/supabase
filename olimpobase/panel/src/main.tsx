import '@fontsource-variable/commissioner'
import '@fontsource/fira-mono/400.css'
import '@fontsource/marcellus'
import { createRoot } from 'react-dom/client'
import { App } from './App'
import './styles.css'
import { Toasts } from './ui'

createRoot(document.getElementById('root')!).render(<Toasts><App /></Toasts>)
