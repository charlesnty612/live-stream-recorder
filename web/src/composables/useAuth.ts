import { ref } from 'vue'
import { getMe, logout } from '@/api/auth'
import type { Me } from '@/api/types'

const me = ref<Me | null>(null)
const loading = ref(false)
let loaded = false

/// BUG-23：401 重定向与换账号登录时清空模块级缓存。不清的话，会话过期跳登录页后
/// 按浏览器后退，`loaded === true` 会直接放行受保护路由；换账号登录后侧边栏也还留着
/// 旧身份。放在模块顶层导出，client.ts 在 401 分支直接调用即可。
///
/// 注意：这里确实构成 client → useAuth → api/auth → client 的模块环，本改动没有消掉它。
/// 之所以安全，是 resetAuth 为函数声明、只在 request() 运行时被调用，模块初始化阶段
/// 不触碰 api/auth 的绑定，不会踩 TDZ。
export function resetAuth() {
  me.value = null
  loaded = false
}

export function useAuth() {
  async function loadMe(force = false) {
    if (loaded && !force && me.value) return me.value
    loading.value = true
    try {
      me.value = await getMe()
      loaded = true
      return me.value
    } finally {
      loading.value = false
    }
  }

  async function signOut() {
    try {
      await logout()
    } finally {
      me.value = null
      loaded = false
      window.location.hash = '#/login'
    }
  }

  return { me, loading, loadMe, signOut }
}
