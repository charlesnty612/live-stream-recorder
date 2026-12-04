import { del, get, post, put } from './client'
import type { LiveStreamer, NewStreamer, Overview, PlatformCapability, ProbeStatus } from './types'

export const listStreamers = () => get<LiveStreamer[]>('/v1/streamers')
export const getOverview = () => get<Overview>('/v1/overview')

/** 平台能力声明（后端的一张表，前端不复制规则，避免两边漂移） */
export const listCapabilities = () => get<PlatformCapability[]>('/v1/streamers/capabilities')

/** 查询失败状态的短标签：三态里「查询失败」该怎么称呼 */
export function probeHeadline(probe: ProbeStatus): string {
  return probe.kind === 'capability_unavailable' ? '平台能力不可用' : '查询失败'
}

/** 悬停提示：原因 + 可执行建议 + 退避窗口 */
export function probeTooltip(probe: ProbeStatus): string {
  const parts = [probe.message]
  if (probe.hint) parts.push(`建议：${probe.hint}`)
  parts.push(`已连续失败 ${probe.failures} 次，约每 ${probe.retry_in_secs} 秒重试一次`)
  return parts.join('\n')
}

export const addStreamer = (payload: NewStreamer) => post<LiveStreamer>('/v1/streamers', payload)
export const updateStreamer = (payload: LiveStreamer) => put<LiveStreamer>('/v1/streamers', payload)
export const deleteStreamer = (id: number) => del<void>(`/v1/streamers/${id}`)
export const togglePause = (id: number) => put<void>(`/v1/streamers/${id}/pause`)

/** 直播中的封面/头像走后端代理，避开 CDN 防盗链 */
export const coverUrl = (id: number) => `/v1/streamers/${id}/cover`
export const avatarUrl = (id: number) => `/v1/streamers/${id}/avatar`
