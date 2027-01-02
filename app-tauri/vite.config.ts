import { fileURLToPath } from 'node:url'
import tailwindcss from '@tailwindcss/vite'
import vue from '@vitejs/plugin-vue'
import { defineConfig } from 'vitest/config'

export default defineConfig({
  root: fileURLToPath(new URL('./ui', import.meta.url)),
  plugins: [vue(), tailwindcss()],
  base: './',
  clearScreen: false,
  server: { port: 5183, strictPort: true },
  build: {
    outDir: fileURLToPath(new URL('./dist', import.meta.url)),
    emptyOutDir: true,
    target: 'es2022',
  },
  test: { environment: 'jsdom', include: ['src/**/*.test.ts'] },
})
