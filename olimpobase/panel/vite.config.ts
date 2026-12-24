import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

export default defineConfig({
  base: '/panel/',
  plugins: [react()],
  build: { chunkSizeWarningLimit: 900 },
  // Development: `npm run dev` with the server on port 8080.
  server: { proxy: { '/panel/api': 'http://127.0.0.1:8080', '/realtime': { target: 'ws://127.0.0.1:8080', ws: true } } },
})
