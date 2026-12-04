/**
 * 错误文本进界面前的收敛（见 M54 / M56）：反代 HTML 错误页、后端响应原文
 * 不能原样塞进 Toast / 报错文案。纯函数，可直接单测。
 */

/** 超过这个长度的错误文本就折叠，不在界面上全文展示。 */
export const MAX_ERROR_TEXT_LENGTH = 200

/**
 * 错误文本过长（>200 字）或以 `<` 开头疑似 HTML 时，折叠成一句
 * “服务端返回了无法识别的错误（HTTP 状态码）”，原文只写日志。
 * 短的纯文本错误原样返回。
 */
export function sanitizeErrorText(text: string, status: number): string {
  const trimmed = text.trim()
  if (!trimmed) return `HTTP ${status}`
  if (trimmed.length > MAX_ERROR_TEXT_LENGTH || trimmed.startsWith('<')) {
    console.error(
      `服务端返回了无法识别的错误（HTTP ${status}），原文已折叠，仅记日志：`,
      trimmed.slice(0, 2000),
    )
    return `服务端返回了无法识别的错误（HTTP ${status}）`
  }
  return trimmed
}

/**
 * B 站账号列表（`useBiliUsers`）的失败分类（见 M56）：
 * 只有明确的 401/403 语义才算“Cookie 已失效”；网络抖动、5xx、响应结构异常
 * 一律是“加载失败”，不要让用户按“Cookie 失效”去重登账号。
 * 默认（分不出来时）也是“加载失败”——宁可少报，不谎报。
 */
export function classifyBiliUserError(error: unknown): 'cookie-expired' | 'load-failed' {
  const message = error instanceof Error ? error.message : String(error ?? '')
  if (/(^|\D)(401|403)(\D|$)|Unauthorized|没有权限|Forbidden/i.test(message)) return 'cookie-expired'
  return 'load-failed'
}
