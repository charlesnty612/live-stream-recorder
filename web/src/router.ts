import { createRouter, createWebHashHistory, type RouteRecordRaw } from 'vue-router'
import { useAuth } from '@/composables/useAuth'
import { ApiError } from '@/api/client'
import { resolveSafeNext } from '@/lib/safe-next'

const routes: RouteRecordRaw[] = [
  {
    path: '/login',
    name: 'login',
    component: () => import('@/views/LoginView.vue'),
    meta: { public: true },
  },
  {
    // N10：桌面令牌层 401 的落点。桌面模式没有账号登录，跳登录页是死路；
    // 这里只提示重启客户端，不渲染导航、不发起任何 /v1 请求。
    path: '/service-error',
    name: 'service-error',
    component: () => import('@/views/ServiceErrorView.vue'),
    meta: { public: true },
  },
  {
    path: '/',
    component: () => import('@/layouts/AppShell.vue'),
    children: [
      { path: '', redirect: '/live' },
      { path: 'live', name: 'live', component: () => import('@/views/StreamersView.vue') },
      { path: 'recordings', name: 'recordings', component: () => import('@/views/RecordingsView.vue') },
      { path: 'relay', name: 'relay', component: () => import('@/views/RelayView.vue') },
      { path: 'shortvideo', name: 'shortvideo', component: () => import('@/views/ShortVideoView.vue') },
      { path: 'settings', name: 'settings', component: () => import('@/views/SettingsView.vue') },
    ],
  },
  { path: '/:pathMatch(.*)*', redirect: '/live' },
]

export const router = createRouter({
  // hash 路由：biliup 的静态托管没有 SPA fallback，用 hash 最稳，也方便 Tauri 内嵌
  history: createWebHashHistory(),
  routes,
})

/**
 * Q-C3：两处登录回跳都经过这里，统一用 resolveSafeNext 约束 next。
 * vue-router 的 fullPath 正常情况下是站内路径，但万一命中 /login 会形成登录自环，
 * 这里一并兜住。
 */
function toLogin(to: { fullPath: string }) {
  const redirect = { path: '/login', query: { next: to.fullPath } }
  redirect.query.next = resolveSafeNext(redirect.query.next, window.location.origin)
  return redirect
}

// M49 路由守卫：非 public 路由先 loadMe()（带缓存，见 useAuth 的 loaded 标志），
// 未登录直接去 /login，不再先渲染导航与视图骨架、再由各视图的 401 跳转登录。
// 服务端连不上（非 401）时不拦：放行后 AppShell 会把 online 置 false 并展示通栏提示。
//
// N10：401 分两种来源。桌面令牌层的 401 不是账号失效，去 /service-error 提示重启；
// 账号会话的 401 才去登录页，并把当前地址带进 next，登录后回到原页面。
router.beforeEach(async (to) => {
  if (to.meta.public) return true
  try {
    const { me, loadMe } = useAuth()
    await loadMe()
    if (me.value) return true
  } catch (e) {
    if (e instanceof ApiError && e.status === 401) {
      if (e.authSource === 'host-expired') return { path: '/service-error', query: { reason: 'host-expired' } }
      if (e.authSource === 'desktop-token') return '/service-error'
      return toLogin(to)
    }
    return true
  }
  return toLogin(to)
})
