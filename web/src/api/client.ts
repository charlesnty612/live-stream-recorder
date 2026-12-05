/** biliup 后端的统一请求层。开发时由 Vite 代理 /v1 到 127.0.0.1:19159。 */

import {
  desktopTokenHeaders,
  isDesktopTokenUnauthorized,
  isDesktopTokenUnauthorizedByHeader,
  isHostGuardUnauthorized,
} from './desktop-token'
import { resolveSafeNext } from '@/lib/safe-next'
import { resetAuth } from '@/composables/useAuth'

export const API_BASE = import.meta.env.VITE_API_BASE ?? ''

/** 401 的来源：桌面令牌层（desktop-token）还是账号会话（session）。 */
export type AuthSource = 'desktop-token' | 'session' | 'host-expired'

export class ApiError extends Error {
  status: number
  /**
   * 仅 401 有值（N10）：桌面令牌层发来的 401 表示客户端令牌缺失/失效，
   * 不是账号会话过期——调用方应提示重启客户端，不要跳登录页。
   */
  authSource?: AuthSource
  constructor(status: number, message: string, authSource?: AuthSource) {
    super(message)
    this.status = status
    this.authSource = authSource
  }
}

function redirectToLogin() {
  if (window.location.hash.startsWith('#/login')) return
  const current = window.location.hash.replace(/^#/, '') || '/live'
  // Q-C3：next 是查询串驱动的回跳地址，必须约束成同源站内路径，避免开放重定向。
  const next = resolveSafeNext(current, window.location.origin)
  window.location.hash = `#/login?next=${encodeURIComponent(next)}`
}

/**
 * 桌面令牌失效时落到轻量的 service-error 页（N10）。桌面模式没有账号登录，跳登录页是
 * 死路；这一页不发起任何 /v1 请求，不会形成重定向循环。已在该页时不再改写地址。
 */
function redirectToServiceError(reason?: string) {
  const target = reason ? `#/service-error?reason=${encodeURIComponent(reason)}` : '#/service-error'
  if (window.location.hash !== target) window.location.hash = target
}

export async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers)
  for (const [name, value] of Object.entries(desktopTokenHeaders())) {
    headers.set(name, value)
  }
  if (init.body && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json; charset=utf-8')
  }

  const res = await fetch(API_BASE + path, {
    credentials: 'include',
    ...init,
    headers,
  })

  if (res.status === 401) {
    // 三源 401 分流：
    // ① MiniApp 宿主端口守卫 401（无 X-MiniApp-Proxy 头）——凭据过期，刷新引导，绝不跳登录
    if (isHostGuardUnauthorized(res)) {
      redirectToServiceError('host-expired')
      throw new ApiError(401, '连接凭据已更新，请刷新页面', 'host-expired')
    }
    // ② 内部 Sidecar 令牌异常（x-biliup-auth: desktop-token）——重启引擎或刷新
    if (isDesktopTokenUnauthorized(res)) {
      redirectToServiceError()
      throw new ApiError(401, '桌面服务令牌无效，请重启客户端', 'desktop-token')
    }
    // ③ 模式 B 远端 --auth 401——正常跳登录
    // BUG-23：跳登录前清空身份缓存，否则后退会绕过守卫、换账号还残留旧身份。
    resetAuth()
    redirectToLogin()
    // BUG-22：401 也要透出后端原文（例如「密码错误」「账号被锁定」），
    // 一律替换成「登录已失效」会让用户看不出真实原因。
    const detail = await res
      .clone()
      .text()
      .catch(() => '')
    let message = detail.trim()
    try {
      const json = JSON.parse(detail)
      message = json.message ?? json.error ?? message
    } catch {
      // 纯文本原样使用
    }
    throw new ApiError(401, message || '登录已失效', 'session')
  }

  if (!res.ok) {
    const text = await res.text().catch(() => '')
    let message = text.trim()
    try {
      const json = JSON.parse(text)
      message = json.message ?? json.error ?? message
    } catch {
      // 纯文本错误原样展示
    }
    throw new ApiError(res.status, message || `HTTP ${res.status}`)
  }

  if (res.status === 204) return undefined as T
  const text = await res.text()
  if (!text) return undefined as T
  try {
    return JSON.parse(text) as T
  } catch {
    return text as T
  }
}

export const get = <T>(path: string) => request<T>(path)
export const post = <T>(path: string, body?: unknown) =>
  request<T>(path, { method: 'POST', body: body === undefined ? undefined : JSON.stringify(body) })
export const put = <T>(path: string, body?: unknown) =>
  request<T>(path, { method: 'PUT', body: body === undefined ? undefined : JSON.stringify(body) })
export const del = <T>(path: string) => request<T>(path, { method: 'DELETE' })

/**
 * 用户点「重新检测」时直接探测本地服务（Q-C5）。刻意不走 request()：request 会自行跳转
 * 登录页 / service-error，这里要把结果交回页面按四种情况分别呈现。
 *
 * 分类用两种判定：显式标记最可靠；标记被旧服务端/反代剥掉时靠回退判定（全局令牌）兜底。
 * 两者都不命中的 401 才按普通账号会话失效处理。
 */
export type DesktopProbeResult = 'ok' | 'desktop-token' | 'session' | 'host-expired' | 'network'

export async function probeDesktopService(): Promise<DesktopProbeResult> {
  let res: Response
  try {
    res = await fetch(`${API_BASE}/v1/me`, {
      credentials: 'include',
      headers: desktopTokenHeaders(),
    })
  } catch {
    return 'network'
  }
  if (res.ok) return 'ok'
  if (res.status === 401) {
    if (isHostGuardUnauthorized(res)) return 'host-expired'
    if (isDesktopTokenUnauthorizedByHeader(res) || isDesktopTokenUnauthorized(res)) {
      return 'desktop-token'
    }
    return 'session'
  }
  return 'network'
}
