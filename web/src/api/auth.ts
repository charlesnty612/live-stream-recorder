import { API_BASE, ApiError, get, post } from './client'
import { desktopTokenHeaders, isDesktopTokenUnauthorized, isHostGuardUnauthorized } from './desktop-token'
import type { Me } from './types'

export const getMe = () => get<Me>('/v1/me')

/**
 * 是否已经初始化过管理员。
 * 未登录时：404 = 还没注册，首屏走注册流程；401 = 已开启认证且账号已存在，走登录。
 * 这里不用统一的 request()，避免探测请求触发登录跳转。
 *
 * N10：桌面令牌层的 401 不代表「管理员已存在」——它会被误判成登录墙，把用户送进
 * 一个登不进去的页面。这种情况下直接按「已存在」也不行；抛错让上层显示令牌问题。
 */
export async function adminExists(): Promise<boolean> {
  const res = await fetch(`${API_BASE}/v1/users/biliup`, {
    credentials: 'include',
    headers: desktopTokenHeaders(),
  })
  if (res.status === 404) return false
  // BUG-45：宿主端口守卫 401（凭据过期，没经过 Node 反代）也要分流，
  // 否则会被当成「管理员已存在」把用户送进登不进去的登录页。
  if (isHostGuardUnauthorized(res)) {
    throw new ApiError(401, '连接凭据已更新，请刷新页面', 'host-expired')
  }
  if (isDesktopTokenUnauthorized(res)) {
    // 带 authSource 的 ApiError：调用方能区分「令牌问题」和「账号问题」。
    throw new ApiError(401, '桌面服务令牌无效，请重启客户端', 'desktop-token')
  }
  // BUG-45：200 = 已存在，401 = 已开启认证且账号已存在（走登录），404 = 还没注册。
  // 其余（5xx 等）不能当成「已存在」：服务不可用时原来直接返回 true，
  // 用户被送进登录页却看不出真实原因。
  if (res.status !== 200 && res.status !== 401) {
    throw new ApiError(res.status, `无法确认管理员状态（HTTP ${res.status}）`)
  }
  return true
}

export const login = (username: string, password: string, remember = true) =>
  post<void>('/v1/users/login', { username, password, remember })

export const register = (username: string, password: string) =>
  post<void>('/v1/users/register', { username, password })

export const logout = () => post<void>('/v1/logout')
