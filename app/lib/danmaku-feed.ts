'use client'
import { useEffect, useMemo } from 'react'
import { API_BASE, revalidateMe } from './api-streamer'
import { withDesktopTicket, hasDesktopToken } from './desktop-token'
import { reconnectDelayMs } from './reconnect'

/** SSE 里一条弹幕的形状，与后端 `DanmakuFrame` 一致 */
export interface DanmakuFrame {
  /** 直播间 id：一条 SSE 可能复用给多个直播间 */
  id: number
  kind: 'danmaku' | 'gift' | 'super_chat' | 'guard_buy'
  text: string
  name: string | null
  /** RGB 整数（白 16777215） */
  color: number
  /** Unix 毫秒 */
  ts: number
}

const KINDS: DanmakuFrame['kind'][] = ['danmaku', 'gift', 'super_chat', 'guard_buy']

/** 连续 CLOSED 达到该次数就停止自动重连，避免票据一直无效时反复打服务端。 */
export const MAX_RECONNECT_ATTEMPTS = 5

/**
 * 若干直播间共用的一条实时弹幕连接。
 *
 * 浏览器对同一主机的 HTTP/1.1 并发连接只有 6 个，监视器同屏 N 路视频已经占了 N 个，
 * 弹幕不能再每路一条——所以由页面持有一个 feed（`/v1/danmaku?ids=…`，一条 SSE），
 * 各播放器按 id 订阅自己那一路。单路弹层同样走这里（ids 只有一个）。
 */
export class DanmakuFeed {
  /** 订阅的直播间 id 集合；连接地址由它拼出。 */
  readonly ids: number[]
  private source: EventSource | null = null
  private active = false
  private listeners = new Map<number, Set<(frame: DanmakuFrame) => void>>()
  /** 票据失效后的重连定时器（N2）；close()/退订清空订阅时一起清掉。 */
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null
  /** 连续失败次数：onopen 清零，CLOSED 自增；达到上限后不再自动重连。 */
  private reconnectAttempt = 0

  /** 构造不产生副作用；`open()` 之后、有订阅者时才真正连接（StrictMode 下重复构造无害） */
  constructor(ids: number[]) {
    this.ids = ids
  }

  /** 允许连接；已有订阅者就立刻连。重新启用时恢复重连次数预算。 */
  open() {
    this.active = true
    this.reconnectAttempt = 0
    this.connectIfNeeded()
  }

  /** 连续失败触顶后由 UI 触发的显式重试（Q-F5）：恢复预算、清定时器、重连。 */
  retry() {
    this.reconnectAttempt = 0
    this.clearReconnectTimer()
    this.source?.close()
    this.source = null
    this.connectIfNeeded()
  }

  /** 是否已经因为连续失败停止自动重连：UI 据此显示「重试」入口。 */
  get exhausted(): boolean {
    return this.active && this.reconnectAttempt >= MAX_RECONNECT_ATTEMPTS
  }

  /** 断开并禁止再连；订阅者保留，`open()` 后可恢复。 */
  close() {
    this.active = false
    this.clearReconnectTimer()
    this.source?.close()
    this.source = null
  }

  private clearReconnectTimer() {
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer)
      this.reconnectTimer = null
    }
  }

  /** 订阅某个直播间的弹幕；返回退订函数。 */
  subscribe(id: number, listener: (frame: DanmakuFrame) => void): () => void {
    let set = this.listeners.get(id)
    if (!set) {
      set = new Set()
      this.listeners.set(id, set)
    }
    set.add(listener)
    this.connectIfNeeded()
    return () => {
      set?.delete(listener)
      if (set && set.size === 0) this.listeners.delete(id)
      // M45：最后一个订阅者离开后就断开空闲 SSE，别占着一条 HTTP/1.1 连接
      // （监视器 4 路视频 + 1 条弹幕 SSE 已占掉 5 个并发）。只关连接、不改 active，
      // 下次 subscribe 会经 connectIfNeeded 重连，语义不变。
      if (![...this.listeners.values()].some((s) => s.size > 0)) {
        this.clearReconnectTimer()
        // 订阅者全走光是一次完整的断开；下一位订阅者应拿到完整的重连预算。
        this.reconnectAttempt = 0
        this.source?.close()
        this.source = null
      }
    }
  }

  private connectIfNeeded() {
    if (!this.active || this.source || this.ids.length === 0 || typeof window === 'undefined') return
    if (![...this.listeners.values()].some((set) => set.size > 0)) return
    // N2：EventSource 既不能带 header 也不能带子协议，只能先换一次性 ticket 拼进查询串。
    // 换票是异步的；期间若被 close()/换路，下面会重新检查，避免建出多余的连接。
    const url = `${API_BASE}/v1/danmaku?ids=${this.ids.join(',')}`
    void withDesktopTicket(url).then((ticketed) => {
      if (!this.active || this.source) return
      if (![...this.listeners.values()].some((set) => set.size > 0)) return
      this.openSource(ticketed)
    })
  }

  private openSource(url: string) {
    const source = new EventSource(url, { withCredentials: true })
    const handle = (e: MessageEvent<string>) => {
      let frame: DanmakuFrame
      try {
        frame = JSON.parse(e.data)
      } catch {
        return
      }
      if (!frame.text) return
      this.listeners.get(frame.id)?.forEach((l) => l(frame))
    }
    for (const kind of KINDS) source.addEventListener(kind, handle as EventListener)
    // 连上就清零连续失败计数：只有「连续」CLOSED 才值得退避到最后放弃。
    source.onopen = () => {
      this.reconnectAttempt = 0
    }
    // 断线后浏览器会自动重连；重连被拒（401 / 403，会话失效或失去预览权限）时不再重连、状态变为 CLOSED，
    // 刷新一次权限点：失效就跳登录页，降级就收起页面
    //
    // 注意：票据是一次性的，EventSource 的自动重连会带着同一个已消费的 ticket 再打一次并被拒。
    // 所以桌面模式下 CLOSED 之后不能只刷新权限点，要换新票重建；服务器部署没有票据，
    // 保持原行为（只刷新权限点，由页面自行收起），避免对真正的会话失效无限重连。
    source.onerror = () => {
      if (source.readyState !== EventSource.CLOSED) return
      // Q-F6：迟到的 onerror 来自已被替换的旧连接时，不得再刷新权限、累加失败计数或排重连；
      // 否则旧连接的僵尸事件会白白消耗重连预算，把仍在工作的连接推到触顶。
      if (this.source !== source) return
      this.source = null
      revalidateMe()
      if (!hasDesktopToken()) return
      // 连续 CLOSED 计数：达到上限就停手，别对着一个失效令牌一直重建连接。
      this.reconnectAttempt += 1
      if (this.reconnectAttempt >= MAX_RECONNECT_ATTEMPTS) return
      this.scheduleReconnect()
    }
    this.source = source
  }

  /** 桌面模式下票据失效后重建连接；退避与 `reconnectDelayMs` 共用同一套量级。 */
  private scheduleReconnect() {
    if (!this.active || this.reconnectTimer !== null) return
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null
      this.connectIfNeeded()
    }, reconnectDelayMs(this.reconnectAttempt))
  }
}

/** 同一组 id 的稳定键，供 effect 依赖：顺序无关。 */
export function feedKey(ids: number[]): string {
  return [...ids].sort((a, b) => a - b).join(',')
}

/**
 * 按需持有一个 feed：`enabled` 且 ids 非空时连接，ids 变化（监视器换路）时换一条，
 * 关闭 / 卸载时断开。返回值给各播放器的 `danmaku.feed`。
 */
export function useDanmakuFeed(ids: number[], enabled: boolean): DanmakuFeed | null {
  const key = enabled ? feedKey(ids) : ''
  // 构造无副作用，连接在 effect 里 open() 之后才发生
  const feed = useMemo(() => (key ? new DanmakuFeed(key.split(',').map(Number)) : null), [key])
  useEffect(() => {
    feed?.open()
    return () => feed?.close()
  }, [feed])
  return feed
}
