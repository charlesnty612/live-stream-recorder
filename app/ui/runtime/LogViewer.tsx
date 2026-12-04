'use client'
import { useEffect, useState, useRef } from 'react'
import { useIsMobile } from '@/app/lib/useIsMobile'
import { Button, Spin, Typography, Tabs, TabPane, Toast } from '@douyinfe/semi-ui'
import { IconRefresh, IconClear, IconSave } from '@douyinfe/semi-icons'
import RuntimeHeader from './RuntimeHeader'
import dc from '@/app/ui/data-card.module.scss'
import { revalidateMe } from '@/app/lib/api-streamer'
import { withDesktopTicket } from '@/app/lib/desktop-token'
import { appendLogMessage } from '@/app/lib/log-buffer'
import { reconnectDelayMs } from '@/app/lib/reconnect'

// 日志内容组件
interface LogContentProps {
  logs: string[]
  isLoading: boolean
}

const LogContent = ({ logs, isLoading }: LogContentProps) => {
  // 两个 Tab 的内容都挂载着（未选中的 display: none），每个实例只管自己的容器；
  // 按 class 取第一个容器时，第二个 Tab 永远在滚那个隐藏的
  const containerRef = useRef<HTMLDivElement>(null)
  // 用户没往上翻时跟随新日志。在滚动时记下，不能等新行渲染后再量：一批到达多行就超过阈值，跟随断掉
  const followRef = useRef(true)
  const handleScroll = () => {
    const container = containerRef.current
    if (!container) return
    followRef.current = container.scrollHeight - container.scrollTop - container.clientHeight <= 50
  }

  useEffect(() => {
    // 清空 / 切换 Tab / 重连后从头跟随
    if (logs.length === 0) {
      followRef.current = true
      return
    }
    const container = containerRef.current
    if (container && followRef.current) {
      container.scrollTop = container.scrollHeight
    }
  }, [logs])

  if (isLoading) {
    return (
      <div style={{ display: 'flex', justifyContent: 'center', alignItems: 'center', height: '100%' }}>
        <Spin size="large" />
      </div>
    )
  }

  return (
    <div
      className="log-container"
      ref={containerRef}
      onScroll={handleScroll}
      style={{
        height: 'calc(100dvh - 290px)',
        minHeight: 320,
        overflow: 'auto',
        padding: 14,
        backgroundColor: 'var(--semi-color-fill-0)',
        borderRadius: 8,
        whiteSpace: 'pre-wrap',
        wordBreak: 'break-all',
        fontFamily: 'ui-monospace, SFMono-Regular, Consolas, "Liberation Mono", Menlo, monospace',
        fontSize: 12.5,
        lineHeight: 1.7,
      }}
    >
      {logs.length > 0 ? (
        logs.map((log, index) => (
          <div key={index} style={{ marginBottom: 1, color: 'var(--semi-color-text-1)' }}>
            {log}
          </div>
        ))
      ) : (
        <div style={{ color: 'var(--semi-color-text-2)', textAlign: 'center', marginTop: 24 }}>
          暂无日志内容
        </div>
      )}
    </div>
  )
}

export default function LogViewer() {
  const [logs, setLogs] = useState<string[]>([])
  const [isConnected, setIsConnected] = useState(false)
  const [isLoading, setIsLoading] = useState(true)
  const [activeTab, setActiveTab] = useState('ds_update')
  // 每加一就重建一次 WebSocket(「刷新」按钮);切换 Tab 也会重建
  const [connectSeq, setConnectSeq] = useState(0)
  // 自动重连时加一，重建 WebSocket；手动刷新 / 切换 Tab 时不清它
  const [reconnectSeq, setReconnectSeq] = useState(0)
  // 正在退避重连中（页面常驻提示用）；重连失败次数（3 次后才弹 Toast）
  const [reconnecting, setReconnecting] = useState(false)
  const [reconnectAttempts, setReconnectAttempts] = useState(0)
  const failuresRef = useRef(0)
  const isMobile = useIsMobile()

  // 清空旧日志并进入加载态,在触发重连的事件里同步完成,不放在 effect 里
  const resetLogs = () => {
    setIsLoading(true)
    setLogs([])
  }
  // 手动刷新 / 切换 Tab 是一次全新的连接：清掉退避重连的计数与提示
  const resetReconnect = () => {
    failuresRef.current = 0
    setReconnecting(false)
    setReconnectAttempts(0)
  }

  // effect 只负责订阅外部系统:建立连接、把消息写进 state、清理时关闭。
  // 上一条连接由 cleanup 关闭,不再需要用 ref 手动跟踪。
  useEffect(() => {
    const isDev = process.env.NODE_ENV === 'development'
    const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
    const server = isDev
      ? process.env.NEXT_PUBLIC_API_SERVER?.replace(/^http/, 'ws')
      : `${protocol}//${window.location.host}`
    const wsUrl = `${server}/v1/ws/logs?file=${activeTab}.log`

    // N2：日志 WS 同样带不了自定义 header，先换一次性 ticket 拼到地址上。
    // 清理时必须把「还没换完票就卸载」也算进去，否则换票回来会建出一条没人关的连接。
    let disposed = false
    let socket: WebSocket | null = null
    // 切换标签、刷新、离开页面时是我们自己关的；其余的断开（含会话被收回后后端主动断开）要刷新权限点
    let closedByUs = false
    let reconnectTimer: ReturnType<typeof setTimeout> | null = null

    const onSocketClose = () => {
      setIsConnected(false)
      if (closedByUs) return
      revalidateMe()
      // I27：意外断开后退避重连（照 use-live-rates.ts 的模式：3 秒起步、上限 10 秒），
      // 而不是只等用户点“刷新”。重连失败 3 次后才弹一次 Toast，之前只在页面上常驻提示。
      failuresRef.current += 1
      const attempt = failuresRef.current
      setReconnecting(true)
      setReconnectAttempts(attempt)
      if (attempt >= 3) Toast.error(`日志连接已断开，正在第 ${attempt} 次重连`)
      reconnectTimer = setTimeout(() => setReconnectSeq((n) => n + 1), reconnectDelayMs(attempt))
    }

    const attachHandlers = (ws: WebSocket) => {
      ws.onopen = () => {
        failuresRef.current = 0
        setReconnecting(false)
        setReconnectAttempts(0)
        setIsConnected(true)
        setIsLoading(false)
        Toast.success('日志连接已建立')
      }

      ws.onmessage = (event) => {
        setLogs((prev) => appendLogMessage(prev, event.data))
      }

      ws.onerror = () => {
        // 紧接着会触发 onclose，在那里统一处理退避重连；不在这里弹 Toast，
        // 否则每次重连失败都会弹一次
        setIsLoading(false)
      }

      ws.onclose = onSocketClose
    }

    void withDesktopTicket(wsUrl).then((url) => {
      if (disposed) return
      socket = new WebSocket(url)
      attachHandlers(socket)
    })

    return () => {
      closedByUs = true
      disposed = true
      if (reconnectTimer) clearTimeout(reconnectTimer)
      socket?.close()
    }
  }, [activeTab, connectSeq, reconnectSeq])

  const handleTabChange = (key: string) => {
    resetLogs()
    resetReconnect()
    setActiveTab(key)
  }
  const handleRefresh = () => {
    resetLogs()
    resetReconnect()
    setConnectSeq((n) => n + 1)
  }
  const handleClear = () => setLogs([])

  const actions = (
    <>
      <Button icon={<IconSave />} onClick={() => (window.location.href = `/static/${activeTab}.log`)} type="primary" theme="solid" size="small">
        {isMobile ? null : '下载'}
      </Button>
      <Button icon={<IconRefresh />} onClick={handleRefresh} theme="light" size="small">
        {isMobile ? null : '刷新'}
      </Button>
      <Button icon={<IconClear />} onClick={handleClear} theme="light" size="small">
        {isMobile ? null : '清空'}
      </Button>
      <Typography.Text type={isConnected ? 'success' : 'danger'} style={{ marginLeft: 6 }}>
        {isConnected ? '● 已连接' : '○ 未连接'}
      </Typography.Text>
    </>
  )

  return (
    <>
      <RuntimeHeader active="logs" actions={actions}/>
      <div className={dc.content}>
        <div className={dc.card} style={{ padding: 16 }}>
          {!isConnected && !isLoading && (
            <div
              role="status"
              style={{
                marginBottom: 12,
                padding: '8px 12px',
                borderRadius: 6,
                backgroundColor: 'var(--semi-color-warning-light-default)',
                color: 'var(--semi-color-warning)',
                fontSize: 13,
              }}
            >
              {reconnecting
                ? `日志连接已断开，正在重连（第 ${reconnectAttempts} 次）… 也可以点右上角“刷新”立即重连`
                : '日志连接已断开，点右上角“刷新”重连'}
            </div>
          )}
          <Tabs type="line" activeKey={activeTab} onChange={handleTabChange}>
            <TabPane tab="主程序运行日志" itemKey="ds_update">
              <LogContent logs={logs} isLoading={isLoading} />
            </TabPane>
            <TabPane tab="biliup下载和上传日志" itemKey="download">
              <LogContent logs={logs} isLoading={isLoading} />
            </TabPane>
          </Tabs>
        </div>
      </div>
    </>
  )
}
