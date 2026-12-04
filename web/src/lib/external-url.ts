/**
 * 外部链接的统一受控规则（前端 window.open / 直播间打开共用）。
 * 只放行 http、https；wxchannel-stream 仅在真实内部业务（视频号原始流）时放行。
 * 大小写 scheme 合法，编码绕过、空格/控制字符、javascript/data/file 等一律拒绝。
 *
 * 从已删除的 api/update.ts 迁移而来（非商业通用工具函数）。
 */
export function isAllowedExternalUrl(value: string, allowWxChannelStream = false): boolean {
  if (typeof value !== 'string') return false
  const text = value.trim()
  if (!text || text !== value) return false
  if (/[\u0000-\u0020\u007f]/.test(text)) return false
  const match = /^([a-z][a-z0-9+.-]*):\/\//i.exec(text)
  if (!match) return false
  const scheme = match[1].toLowerCase()
  if (scheme !== 'http' && scheme !== 'https') {
    if (!(allowWxChannelStream && scheme === 'wxchannel-stream')) return false
  }
  try {
    const parsed = new URL(text)
    return parsed.protocol === scheme + ':'
  } catch {
    return false
  }
}
