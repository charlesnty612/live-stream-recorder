import { get, post } from './client'

export type EngineState = 'ready' | 'missing' | 'downloading' | 'verifying' | 'failed' | 'unsupported'

export interface EngineStatus {
  state: EngineState
  version?: string
  path?: string
  platform: string
  bytesDownloaded?: number
  bytesTotal?: number
  speedBps?: number
  error?: string
}

/** 与 Node 侧 engine.mjs 的 ENGINE_DOWNLOAD_CONFIGURED 同步；Release 发布后由 Bunny 同时改两处。 */
export const ENGINE_DOWNLOAD_CONFIGURED = false
/** 与 Node 侧 DOWNLOAD.version 同步；仅用于「检查更新」提示。 */
export const ENGINE_VERSION = 'PENDING'

export const getEngineStatus = () => get<EngineStatus>('/miniapp/engine/status')
export const startEngineDownload = () => post<{ ok: boolean; state: EngineState; error?: string }>('/miniapp/engine/download')
export const cancelEngineDownload = () => post<{ ok: boolean; state: EngineState }>('/miniapp/engine/cancel')
