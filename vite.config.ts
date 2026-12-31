import { fileURLToPath, URL } from 'node:url'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

const root = fileURLToPath(new URL('.', import.meta.url))

export default defineConfig({
  root: 'src/renderer',
  plugins: [react()],
  resolve: {
    alias: {
      '@modules': fileURLToPath(new URL('./src/modules', import.meta.url))
    }
  },
  clearScreen: false,
  server: {
    host: '127.0.0.1',
    port: 1420,
    strictPort: true
  },
  build: {
    outDir: fileURLToPath(new URL('./out-tauri', import.meta.url)),
    emptyOutDir: true,
    target: 'safari15'
  }
})
