/**
 * 登录回跳地址的安全解析（Q-C3）。
 *
 * `next` 来自 URL 查询串，攻击者可塞入 `//evil.com` 或 `https://evil.com/` 把登录后的
 * 用户带到站外（开放重定向）。这里把它约束成「同源、且不是登录页本身」的站内路径。
 *
 * 纯函数、无浏览器副作用，Node 测试可直接 import；origin 由调用方传入，便于测试。
 */
export function resolveSafeNext(
  raw: unknown,
  origin: string,
  fallback = '/live',
  loginPath = '/login',
): string {
  if (typeof raw !== 'string' || raw === '') return fallback
  // 协议相对地址（//evil.com）会被 new URL 当成跨源主机，先挡掉。
  if (raw.startsWith('//')) return fallback

  let parsed: URL
  try {
    parsed = new URL(raw, origin)
  } catch {
    return fallback
  }
  if (parsed.origin !== new URL(origin).origin) return fallback
  if (parsed.pathname === loginPath) return fallback

  return `${parsed.pathname}${parsed.search}${parsed.hash}`
}
