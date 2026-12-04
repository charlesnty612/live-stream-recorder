/**
 * WebSocket 断线后的退避重连延迟（见 I27；与 `use-live-rates.ts` 同一套量级）：
 * 3 秒起步，每失败一次加 3 秒，上限 10 秒。`attempt` 从 1 开始计。
 * 纯函数，可直接单测。
 */
export const RECONNECT_BASE_MS = 3000
export const RECONNECT_MAX_MS = 10000

export function reconnectDelayMs(attempt: number): number {
  return Math.min(RECONNECT_BASE_MS * Math.max(1, attempt), RECONNECT_MAX_MS)
}
