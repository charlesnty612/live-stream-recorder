import { API_BASE, ApiError, del, get, post, put } from './client'
import {
  desktopTokenHeaders,
  isDesktopTokenUnauthorized,
  isHostGuardUnauthorized,
} from './desktop-token'

/** 源方式：跟随录制（跟着录制作业走）或独立拉流（自己解析直链，不录制也推）。 */
export type SourceMode = 'follow_recording' | 'standalone'
/** 视频方式：原样转发或转码兼容。 */
export type VideoMode = 'copy' | 'transcode'
/** 音频方式：跟随源或补静音。 */
export type AudioMode = 'inherit' | 'silent'

export interface TranscodeOptions {
  height: number
  bitrate_kbps: number
  fps: number
}

export interface RelayStats {
  uptime_ms: number
  bytes: number
  kbps: number
  drop_frames: number
  speed: number
}

/** 单路目标的展示视图：只给脱敏地址，统计是这一路自己的推流进程。 */
export interface RelayTargetView {
  index: number
  host: string
  enabled: boolean
  state: string
  message: string | null
  since: number | null
  stats: RelayStats
}

export interface RelayTask {
  id: number
  name: string
  streamer_id: number
  streamer_name: string
  enabled: boolean
  source_mode: SourceMode
  video_mode: VideoMode
  audio_mode: AudioMode
  transcode: TranscodeOptions
  /** disabled / waiting / relaying / retrying / error */
  state: string
  /** 后端保留的兼容字段：第一个目标的脱敏地址。界面不渲染，声明出来避免后续误用报错。 */
  target_host?: string
  message: string | null
  since: number | null
  created_at: number
  targets: RelayTargetView[]
  stats: RelayStats
}

export interface RelayTargetInput {
  /** 编辑时带上原目标序号，后端据此保留原地址；新增行不带 index。 */
  index?: number
  url: string
  enabled: boolean
}

export interface RelayInput {
  name: string
  streamer_id: number
  /**
   * 目标地址列表。编辑时 `url` 留空表示保留该路原地址，
   * 由 `index` 指明保留哪一路，避免删中间行时错位。
   */
  targets: RelayTargetInput[]
  source_mode: SourceMode
  video_mode: VideoMode
  audio_mode: AudioMode
  transcode: TranscodeOptions
  enabled: boolean
}

export const listRelays = () => get<RelayTask[]>('/v1/relay')
export const createRelay = (payload: RelayInput) => post<RelayTask>('/v1/relay', payload)
export const updateRelay = (id: number, payload: RelayInput) =>
  put<RelayTask>(`/v1/relay/${id}`, payload)
export const deleteRelay = (id: number) => del<void>(`/v1/relay/${id}`)
export const restartRelay = (id: number) => post<void>(`/v1/relay/${id}/restart`)

/**
 * 任务日志是纯文本。`client.ts` 的请求层会把响应体按 JSON 解析，日志不是 JSON，
 * 所以这里直接 fetch 同源请求，保留原始文本。
 */
export async function getRelayLog(id: number): Promise<string> {
  const res = await fetch(`${API_BASE}/v1/relay/${id}/log`, {
    credentials: 'include',
    headers: desktopTokenHeaders(),
  })
  if (!res.ok) {
    const text = await res.text().catch(() => '')
    let reason = text.trim()
    try {
      const json = JSON.parse(text) as { message?: string; error?: string }
      reason = json.message ?? json.error ?? reason
    } catch {
      // 纯文本错误原样展示
    }
    // N10：这里直接 fetch，绕过了 client.ts 的 401 处理，来源标记要自己补上，
    // 免得调用方把桌面令牌失效当成账号会话过期。
    if (res.status === 401) {
      // BUG-45：宿主端口守卫 401 既不是桌面令牌也不是账号会话，要单独分流。
      const authSource = isHostGuardUnauthorized(res)
        ? 'host-expired'
        : isDesktopTokenUnauthorized(res)
          ? 'desktop-token'
          : 'session'
      throw new ApiError(401, reason || '登录已失效', authSource)
    }
    throw new ApiError(res.status, reason || `HTTP ${res.status}`)
  }
  return res.text()
}
