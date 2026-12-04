/**
 * 桌面壳通过 Tauri initialization_script 注入的本地服务令牌（I22）。
 *
 * 服务器部署没有 `window.__DESKTOP_TOKEN__`，返回空对象，沿用账号鉴权。
 * 用自定义 header 而不是 cookie：cookie 不区分端口，同机另一个端口的页面能读到它；
 * 自定义 header 的跨源请求会触发 preflight，别的源发不出来。
 */
export const DESKTOP_TOKEN_HEADER = 'X-Desktop-Token'

/** 服务端 401 上的来源标记（N10）：区分「桌面令牌缺失」与「账号会话失效」。 */
export const DESKTOP_AUTH_HEADER = 'x-biliup-auth'
export const DESKTOP_AUTH_VALUE = 'desktop-token'

/** Node 反代统一注入的响应头，用于区分宿主守卫 401 与后端业务 401。 */
export const MINIAPP_PROXY_HEADER = 'X-MiniApp-Proxy'

/** 桌面壳是否注入了全局令牌；与 app/lib/desktop-token.ts 的 hasDesktopToken 同形。 */
export function hasDesktopToken(): boolean {
  if (typeof window === 'undefined') return false
  return (window.__DESKTOP_TOKEN__ ?? '') !== ''
}

export function desktopTokenHeaders(): Record<string, string> {
  const token = window.__DESKTOP_TOKEN__
  return token ? { [DESKTOP_TOKEN_HEADER]: token } : {}
}

/**
 * MiniApp 宿主端口守卫 401：当前标签凭据过期/服务休眠恢复。
 * 这类响应没有经过 Node 反代，因此不带 X-MiniApp-Proxy 头。
 */
export function isHostGuardUnauthorized(res: Response): boolean {
  if (typeof window === 'undefined' || typeof window.miniapp === 'undefined') return false
  return res.status === 401 && !res.headers.has(MINIAPP_PROXY_HEADER)
}

/**
 * 401 是否只按显式标记判定（Q-C2）：必须有服务端 `x-biliup-auth: desktop-token`。
 *
 * 会员接口的 401 只能用这一个：会员「未登录」的裸 401 不能因为存在桌面全局令牌就被
 * 误判成桌面令牌层失败。带标记才说明确实是令牌层拦下来的。
 */
export function isDesktopTokenUnauthorizedByHeader(res: Response): boolean {
  return res.status === 401 && res.headers.get(DESKTOP_AUTH_HEADER) === DESKTOP_AUTH_VALUE
}

/**
 * 这个 401 是不是桌面令牌层发出来的（N10 / Q-C1）。
 *
 * 桌面模式没有账号会话，令牌缺失/失效时跳登录页是死路（登录接口同样被令牌层拦住）。
 * 因此除显式标记外，还回退到「存在全局桌面令牌」这一事实：旧服务端/反代可能剥掉标记头，
 * 此时桌面壳里的 401 依然只能按令牌层处理，不能进登录死路。
 * 调用方应据此改成明确报错，而不是重定向。
 *
 * 需要严格只认标记的场景（会员接口）请用 isDesktopTokenUnauthorizedByHeader。
 */
export function isDesktopTokenUnauthorized(res: Response): boolean {
  return isDesktopTokenUnauthorizedByHeader(res) || (res.status === 401 && hasDesktopToken())
}
