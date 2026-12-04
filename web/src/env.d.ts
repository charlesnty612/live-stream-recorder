/** vite.config.ts 的 define 在构建期注入的版本号（与根 package.json 同步）。 */
declare const __APP_VERSION__: string

/** MiniApp 页面 Client API（通过 window.miniapp 访问，不声明顶层同名变量）。 */
interface MiniAppWindowState {
  mode: string
  modeChangeReloadsPage?: boolean
}

interface MiniAppBridge {
  host?: {
    ui?: {
      subscribe(callback: (state: { theme?: string; language?: string }) => void): (() => void) | void
    }
    composer?: {
      append(text: string): Promise<void>
    }
  }
  files?: {
    subscribe(callback: (payload: { handlerId: string; files: unknown }) => void): (() => void) | void
  }
  window?: {
    update(options: { mode: string; width?: number; height?: number }): Promise<MiniAppWindowState>
    getState?(): MiniAppWindowState
  }
}

interface Window {
  __DESKTOP_TOKEN__?: string
  miniapp?: MiniAppBridge
}
