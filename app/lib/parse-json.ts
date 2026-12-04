/**
 * 成功响应取 JSON：204 / 空体时返回 `undefined`，而不是让 `res.json()` 抛
 * `SyntaxError: Unexpected end of JSON input`（见 M44）。
 *
 * 后端有的写操作成功时不返回响应体（204 或 `Content-Length: 0`）；调用方
 * （`fetcher` / `sendJson`）以前无条件 `res.json()`，会把“明明成功”报成失败，
 * SWR 还会按默认策略重试。`use-fleet.ts` 的 `send` 早已是这个做法，这里收敛成共用函数。
 */
export async function parseJsonOrUndefined(
  res: {
    status: number
    headers: { get(name: string): string | null }
    json(): Promise<unknown>
  },
): Promise<unknown> {
  if (res.status === 204) return undefined
  if (res.headers.get('content-length') === '0') return undefined
  return res.json()
}
