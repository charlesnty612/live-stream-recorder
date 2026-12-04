/** 微信视频号直播流嗅探接口封装；后端 7 条路由已注册，本文件按当前生产契约封装。 */
import { ApiError, get, post } from './client'

export interface CaptureStatus {
  available: boolean
  cert_installed: boolean
  proxy_running: boolean
  proxy_port: number | null
  ca_path: string | null
  whitelist: string[]
  last_error: string | null
}

export interface CapturedStream {
  id: string
  url: string
  url_preview: string
  protocol: 'flv' | 'hls' | string
  title: string | null
  author: string | null
  host: string
  quality_hint: string | null
  captured_at: number
  estimated_ttl_secs: number | null
  content_type: string | null
}

export interface CaptureRecordPayload {
  stream_id?: string
  url?: string
  title?: string | null
  name?: string | null
}

export interface CaptureRecordResult {
  streamer_id: number
  url: string
  remark: string
}

/**
 * client.ts 已兜住 { error } 与纯文本；证书接口还可能回 { detail }，
 * 这里补一层消息归一化，并保留原 status / authSource 以沿用 401 约定。
 */
function detailFromBody(raw: string): string | null {
  const text = raw.trim()
  if (!text.startsWith('{')) return null
  try {
    const parsed: unknown = JSON.parse(text)
    if (!parsed || typeof parsed !== 'object') return null
    const body = parsed as { detail?: unknown; error?: unknown; message?: unknown }
    const candidate = body.detail ?? body.error ?? body.message
    return typeof candidate === 'string' && candidate.trim() ? candidate : null
  } catch {
    return null
  }
}

async function call<T>(invoke: () => Promise<T>): Promise<T> {
  try {
    return await invoke()
  } catch (err) {
    if (err instanceof ApiError) {
      const detail = detailFromBody(err.message)
      if (detail) throw new ApiError(err.status, detail, err.authSource)
    }
    throw err
  }
}

export const getStatus = () => call(() => get<CaptureStatus>('/v1/wechat-capture/status'))
export const listStreams = () => call(() => get<CapturedStream[]>('/v1/wechat-capture/streams'))
export const installCert = () => call(() => post<CaptureStatus>('/v1/wechat-capture/cert/install'))
export const uninstallCert = () =>
  call(() => post<CaptureStatus>('/v1/wechat-capture/cert/uninstall'))
export const start = () => call(() => post<CaptureStatus>('/v1/wechat-capture/start'))
export const stop = () => call(() => post<CaptureStatus>('/v1/wechat-capture/stop'))
export const recordStream = (payload: CaptureRecordPayload) =>
  call(() => post<CaptureRecordResult>('/v1/wechat-capture/record', payload))
