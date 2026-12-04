/**
 * 运行环境桥接层：统一探测 MiniApp / Tauri / 普通 Web 三种运行环境。
 *
 * 严格遵守 MiniApp 页面 Client API 规范：
 * - 不声明顶层同名变量 'miniapp'，一律通过 window.miniapp 访问；
 * - 异步错误按普通对象 { code, message } 分类处理，不使用 instanceof Error。
 */

export function isMiniApp(): boolean {
  return typeof window !== 'undefined' && typeof window.miniapp !== 'undefined'
}

/** 极简探测，不再依赖已删除的 api/update.ts。 */
export function isTauri(): boolean {
  if (typeof window === 'undefined') return false
  return Boolean(
    (window as Window & { __TAURI__?: { core?: { invoke?: unknown } } }).__TAURI__?.core?.invoke,
  )
}

export function isWeb(): boolean {
  return !isMiniApp() && !isTauri()
}

/** 从未知异步错误中取 code；Client API 拒绝时是普通对象而非 Error 实例。 */
export function errorCode(e: unknown): string {
  if (e && typeof e === 'object' && 'code' in e) {
    return String((e as { code: unknown }).code)
  }
  return ''
}

/** 从未知异步错误中取 message。 */
export function errorMessage(e: unknown): string {
  if (e && typeof e === 'object' && 'message' in e) {
    return String((e as { message: unknown }).message)
  }
  if (typeof e === 'string') return e
  if (e instanceof Error) return e.message
  return '未知错误'
}

/** MiniApp Client API 权限类错误码。 */
export function isPermissionError(e: unknown): boolean {
  const code = errorCode(e)
  return code === 'NOT_PERMITTED' || code === 'PERMISSION_DENIED'
}
