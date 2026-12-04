import { del, get, post } from './client'

export interface QualityView {
  label: string
  gear: string
  bitrate: number
  width: number | null
  height: number | null
}

export interface ShortVideoView {
  aweme_id: string
  kind: 'video' | 'images'
  title: string
  author: string
  sec_uid: string
  create_time: number
  cover: string
  duration_ms: number
  qualities: QualityView[]
  image_count: number
  has_audio: boolean
}

export interface ShortVideoTaskItem {
  seq: number
  kind: 'video' | 'image' | 'audio' | string
  label: string
  file_path: string | null
  status: 'pending' | 'running' | 'done' | 'failed' | string
  bytes: number
  error: string | null
}

export interface ShortVideoTask {
  id: number
  aweme_id: string
  kind: string
  title: string
  author: string
  quality: string
  parts: string[]
  status: 'pending' | 'running' | 'done' | 'failed' | 'cancelled' | string
  total: number
  done: number
  bytes: number
  error: string | null
  batch_id?: number | null
  batch_title?: string | null
  created_at: number
  updated_at: number
  items: ShortVideoTaskItem[]
}

export interface ShortVideoHistory {
  aweme_id: string
  kind: string
  quality: string
  title: string
  author: string
  file_path: string
  downloaded_at: number
}

export interface CookieStatus {
  has_cookie: boolean
  has_ttwid: boolean
  has_uifid: boolean
  updated_at: number | null
}

export const parseShortVideo = (text: string) =>
  post<ShortVideoView>('/v1/shortvideo/parse', { text })

export const downloadShortVideo = (payload: {
  aweme_id: string
  quality?: string
  parts: string[]
}) => post<{ task_id: number }>('/v1/shortvideo/download', payload)

export interface EnumerateItem {
  aweme_id: string
  kind: string
  title: string
}

export const enumerateShortVideo = (url: string) =>
  post<{ items: EnumerateItem[]; count: number }>('/v1/shortvideo/enumerate', { url })

export const batchShortVideo = (payload: {
  links: string[]
  quality?: string
  parts?: string[]
}) =>
  post<{ batch_id: number; task_ids: number[]; errors: string[] }>(
    '/v1/shortvideo/batch',
    payload,
  )

export const listShortVideoTasks = () => get<ShortVideoTask[]>('/v1/shortvideo/tasks')
export const cancelShortVideoTask = (id: number) =>
  post<ShortVideoTask>(`/v1/shortvideo/tasks/${id}/cancel`)
export const retryShortVideoTask = (id: number) =>
  post<ShortVideoTask>(`/v1/shortvideo/tasks/${id}/retry`)
export const listShortVideoHistory = () => get<ShortVideoHistory[]>('/v1/shortvideo/history')

export const getCookieStatus = () => get<CookieStatus>('/v1/shortvideo/cookie')
export const setCookie = (cookie: string) => post<CookieStatus>('/v1/shortvideo/cookie', { cookie })
export const clearCookie = () => del<CookieStatus>('/v1/shortvideo/cookie')
