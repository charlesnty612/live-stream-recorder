/**
 * 桌面壳注入的本地服务令牌（I22）与浏览器原生传输的一次性票据（N2）。
 *
 * 与 `web/src/api/desktop-token.ts` 同形：桌面壳通过 Tauri initialization_script 注入
 * `window.__DESKTOP_TOKEN__`，服务器部署没有它，所有函数退化成空操作，沿用账号鉴权。
 *
 * WebSocket / EventSource 无法带自定义 header，所以先经普通 fetch（带令牌）换一张
 * 绑定到目标请求的一次性 ticket，再用 `?desktop_ticket=` 建连。**绝不把长期令牌放进 URL。**
 *
 * 换票地址由目标 URL 自身推出（同一台服务器），因此这里不依赖 `API_BASE`，
 * 也避免和 `api-streamer` 形成循环引用。
 */

export const DESKTOP_TOKEN_HEADER = 'X-Desktop-Token'

export function desktopToken(): string {
  if (typeof window === 'undefined') return ''
  // 壳注入的全局量不在 Next 的 DOM 类型里，用局部扩展读，避免污染全局 Window 声明。
  return (window as Window & { __DESKTOP_TOKEN__?: string }).__DESKTOP_TOKEN__ ?? ''
}

export function desktopTokenHeaders(): Record<string, string> {
  const token = desktopToken()
  return token ? { [DESKTOP_TOKEN_HEADER]: token } : {}
}

export function hasDesktopToken(): boolean {
  return desktopToken() !== ''
}

/** 目标请求的路径部分；票据绑 path + 查询串（不含 `desktop_ticket` 本身）。 */
function requestPath(url: string): string {
  const parsed = new URL(url, 'http://127.0.0.1')
  return parsed.pathname
}

/**
 * 目标请求的查询串（不含 `?` 与已存在的 `desktop_ticket`）。
 *
 * 票据绑定的是这个查询串的规范化形式，所以必须原样转交：重建连接时若 `ids`/`file`/
 * `session` 变了，服务端会拒绝那张票——这正是我们想要的，别在这里悄悄改写目标。
 */
function requestQuery(url: string): string {
  const parsed = new URL(url, 'http://127.0.0.1')
  const params = new URLSearchParams(parsed.search)
  params.delete('desktop_ticket')
  return params.toString()
}

/** 换票端点与目标 URL 同源同主机（ws→http、wss→https）。 */
function ticketEndpoint(url: string): string {
  const parsed = new URL(url, 'http://127.0.0.1')
  const protocol = parsed.protocol === 'wss:' || parsed.protocol === 'https:' ? 'https:' : 'http:'
  return `${protocol}//${parsed.host}/v1/desktop-ticket`
}

/**
 * 去掉 URL 里所有已存在的 `desktop_ticket`（Q-F3）。
 *
 * 换票结果每次都是新票，若原地址已经带票，直接追加会得到
 * `?desktop_ticket=old&desktop_ticket=new`：服务端取第一个（旧票）消费，新票反而失效。
 * 这里按原始字符串重建，不经过 `new URL(url, base).toString()`——那会把相对地址、
 * `ws:`/`wss:` 协议和尾斜杠改写成别的东西。
 */
function stripDesktopTicket(url: string): string {
  const hashAt = url.indexOf('#')
  const hash = hashAt >= 0 ? url.slice(hashAt) : ''
  const withoutHash = hashAt >= 0 ? url.slice(0, hashAt) : url
  const queryAt = withoutHash.indexOf('?')
  if (queryAt < 0) return url
  const base = withoutHash.slice(0, queryAt)
  const params = new URLSearchParams(withoutHash.slice(queryAt + 1))
  params.delete('desktop_ticket')
  const search = params.toString()
  return `${base}${search ? `?${search}` : ''}${hash}`
}

/**
 * 给即将建连的 WS / SSE 地址换一张一次性票据。
 *
 * 没有桌面令牌（服务器部署）或换票失败时原样返回地址：服务端没开令牌层，URL 不用带票；
 * 真被拒也应由后续 401 走正常错误路径，而不是在这里静默改写地址。
 *
 * Q-F3：换票前先清掉旧票，保证结果里只有本次的新票（helper 必须可重入）。
 */
export async function withDesktopTicket(url: string, method = 'GET'): Promise<string> {
  if (!hasDesktopToken()) return url
  // 绑定与追加都基于清理后的地址：旧票既不参与 query 校验，也不会残留在结果里。
  const target = stripDesktopTicket(url)
  const ticket = await fetchDesktopTicket(
    ticketEndpoint(target),
    method,
    requestPath(target),
    requestQuery(target),
  )
  if (!ticket) return url
  const separator = target.includes('?') ? '&' : '?'
  return `${target}${separator}desktop_ticket=${encodeURIComponent(ticket)}`
}

/** 换票；失败返回 null，由调用方决定是退避重试还是降级。 */
export async function fetchDesktopTicket(
  endpoint: string,
  method: string,
  path: string,
  query = '',
): Promise<string | null> {
  try {
    const params = `method=${encodeURIComponent(method)}&path=${encodeURIComponent(path)}`
    const target = query ? `${params}&query=${encodeURIComponent(query)}` : params
    const res = await fetch(`${endpoint}?${target}`, {
      method: 'POST',
      credentials: 'include',
      headers: desktopTokenHeaders(),
    })
    if (!res.ok) return null
    const body = (await res.json()) as { ticket?: string }
    return typeof body.ticket === 'string' && body.ticket ? body.ticket : null
  } catch {
    return null
  }
}

/** 401 是否来自桌面令牌层（N10）。命中时不该跳登录页——桌面模式没有账号登录可走。 */
export function isDesktopTokenUnauthorized(res: Response): boolean {
  return res.status === 401 && res.headers.get('x-biliup-auth') === 'desktop-token'
}
