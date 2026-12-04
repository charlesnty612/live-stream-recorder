import { createApp } from 'vue'
import App from './App.vue'
import { router } from './router'
import './styles/global.css'

// 桌面壳每次启动注入一个随机令牌（见 tauri-app/src-tauri/src/lib.rs）；本地服务的
// /v1 接口要求它。请求层在 api/desktop-token.ts 里统一加 X-Desktop-Token header；
// 服务器部署没有这个全局变量，保持原来的账号鉴权。
createApp(App).use(router).mount('#app')
