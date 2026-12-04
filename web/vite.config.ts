import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import { fileURLToPath, URL } from 'node:url'
import { readFileSync } from 'node:fs'

// 构建期注入版本号：后端 update_state 不可用时前端仍能显示真实版本，而不是「未知」。
const pkg = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8'))

export default defineConfig({
  plugins: [vue()],
  define: {
    __APP_VERSION__: JSON.stringify(pkg.version),
  },
  // 相对路径：既能在 biliup 根路径托管，也能被 Tauri 内嵌加载
  base: process.env.VITE_BASE || './',
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  build: {
    // biliup 的 rust-embed 在编译期读取仓库根目录的 out/
    outDir: '../out',
    emptyOutDir: true,
  },
  server: {
    port: 5173,
    proxy: {
      '/v1': {
        target: 'http://127.0.0.1:19159',
        changeOrigin: true,
        ws: true,
      },
      '/static': {
        target: 'http://127.0.0.1:19159',
        changeOrigin: true,
      },
    },
  },
})
