import { get, post } from './client'
import type { SessionDetail, SessionPage } from './types'

export interface SessionQuery {
  page?: number
  page_size?: number
  streamer_id?: number
  q?: string
}

export function listSessions(query: SessionQuery = {}) {
  const params = new URLSearchParams()
  if (query.page) params.set('page', String(query.page))
  if (query.page_size) params.set('page_size', String(query.page_size))
  if (query.streamer_id) params.set('streamer_id', String(query.streamer_id))
  if (query.q?.trim()) params.set('q', query.q.trim())
  const qs = params.toString()
  return get<SessionPage>(`/v1/sessions${qs ? `?${qs}` : ''}`)
}

export const getSessionDetail = (id: number) => get<SessionDetail>(`/v1/sessions/${id}`)

/** 在录制服务所在机器上定位录像文件（桌面端用） */
export const revealRecording = (fileName: string) =>
  post<void>('/v1/files/reveal', { kind: 'recording', file_name: fileName })

/** 录像原始文件由 /static/<文件名> 提供 */
export const recordingFileUrl = (fileName: string) =>
  `/static/${encodeURIComponent(fileName)}`

/**
 * BUG-19：桌面令牌直连模式下，下载按钮是原生 `<a href>`，带不了 X-Desktop-Token，
 * 直连 /static/ 必 401。这里先换成一次性票据，把票拼进查询串再交给浏览器导航。
 * 票据 30 秒过期、一次性、绑定 method+path+query，因此只能用到这一个文件上。
 */
export async function recordingFileUrlWithTicket(fileName: string): Promise<string> {
  const path = recordingFileUrl(fileName)
  const params = new URLSearchParams({ method: 'GET', path })
  const issued = await post<{ ticket: string }>(`/v1/desktop-ticket?${params.toString()}`)
  const ticket = issued?.ticket
  if (!ticket) throw new Error('换票失败：服务未返回票据')
  return `${path}?desktop_ticket=${encodeURIComponent(ticket)}`
}

/** 弹幕密度高峰区间（与后端 auto_clip::danmaku::Peak 对齐）。 */
export interface DensityPeak {
  from_ms: number
  to_ms: number
  count: number
  baseline: number
  ratio: number
}

/** 弹幕密度（与后端 auto_clip::danmaku::Density 对齐）。 */
export interface DanmakuDensityData {
  bucket_ms: number
  counts: number[]
  baseline: number[]
  peaks: DensityPeak[]
  paid: unknown[]
  total: number
}

/** 按场次读取弹幕密度；没有弹幕文件时后端返回 density: null。 */
export function getDanmakuDensity(id: number) {
  return get<{ density: DanmakuDensityData | null }>(`/v1/sessions/${id}/danmaku-density`)
}

