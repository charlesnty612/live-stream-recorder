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

