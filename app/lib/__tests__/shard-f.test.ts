/**
 * 分片 F（前端）回归测试：只覆盖从页面逻辑里抽出来的纯函数，
 * 用 Node 自带的 test runner 跑，不依赖 React / SWR / 浏览器：
 *   node --test app/lib/__tests__/shard-f.test.ts
 *
 * 覆盖条目：M43（文件名模板校验）、M44（204/空体解析）、M54（错误文本折叠）、
 * M56（B 站账号失败分类）、I26（批量任务响应结构校验）、I27（退避延迟）、
 * N10（桌面令牌 401 不跳登录页）、M52（后端接受 POST 释放——路由断言）。
 * 其余条目是组件/交互逻辑，见各条目在回报里写的手动验证步骤。
 *
 * DanmakuFeed 的重连测试用 `registerHooks` 把 React / SWR / Semi UI 换成空壳，
 * 再用假 EventSource 驱动；这是唯一会 import 组件模块的用例（见文件末尾）。
 */
import { describe, beforeEach, it } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { validateFilenameTemplate } from '../filename-template.ts'
import { parseJsonOrUndefined } from '../parse-json.ts'
import { classifyBiliUserError, sanitizeErrorText } from '../safe-error.ts'
import { parseJobsPayload } from '../jobs-payload.ts'
import { reconnectDelayMs, RECONNECT_BASE_MS, RECONNECT_MAX_MS } from '../reconnect.ts'

describe('M43 validateFilenameTemplate', () => {
  it('合法模板通过：占位符 + 时间 + 字面量 %%', () => {
    assert.equal(validateFilenameTemplate('{streamer}%Y-%m-%dT%H_%M_%S'), null)
    assert.equal(validateFilenameTemplate('{streamer}_{title}_%Y'), null)
    assert.equal(validateFilenameTemplate('{streamer}100%%'), null)
    assert.equal(validateFilenameTemplate('{streamer}%s'), null)
  })
  it('空串表示不填，不校验', () => {
    assert.equal(validateFilenameTemplate(''), null)
    assert.equal(validateFilenameTemplate(null), null)
    assert.equal(validateFilenameTemplate(undefined), null)
  })
  it('不强制 {streamer}：只用时间或只用 {title} 也算合法（后端只做变量替换）', () => {
    assert.equal(validateFilenameTemplate('%Y-%m-%d'), null)
    assert.equal(validateFilenameTemplate('{title}_%Y'), null)
    // 后端 `Recorder::raw_template` 对空模板也会用「主播名 + 时间」兜底
  })
  it('支持 %Z（chrono 时区名）', () => {
    assert.equal(validateFilenameTemplate('{streamer}_%Y%Z'), null)
    assert.equal(validateFilenameTemplate('%Z'), null)
  })
  it('孤立 } 按字面量放行（后端原样保留）', () => {
    assert.equal(validateFilenameTemplate('{streamer}}_%Y'), null)
    assert.equal(validateFilenameTemplate('}%Y'), null)
  })
  it('非法时间占位符 %Q、行尾单个 % 被拦下', () => {
    assert.match(validateFilenameTemplate('{streamer}%Q') ?? '', /%Q/)
    assert.match(validateFilenameTemplate('{streamer}100%') ?? '', /%/)
    assert.match(validateFilenameTemplate('{streamer}%') ?? '', /%/)
  })
  it('未知花括号、未闭合花括号被前端拦下（后端不会拒绝，属防误填）', () => {
    assert.match(validateFilenameTemplate('{streamer}{foo}') ?? '', /foo/)
    assert.match(validateFilenameTemplate('{streamer') ?? '', /花括号/)
    // 未闭合只在成对花括号之外才算：`{streamer}` 吃掉后剩下的 `{` 才是问题
    assert.match(validateFilenameTemplate('{streamer}_{title') ?? '', /花括号/)
    // 嵌套写法 `{{streamer}` 也是手误，旧实现同样拦下，行为不变
    assert.match(validateFilenameTemplate('{{streamer}') ?? '', /花括号/)
  })
  it('web/ 镜像与 app/ 实现规则一致（两份必须同步改）', async () => {
    const mirror = await import('../../../web/src/lib/filename-template.ts')
    const cases = [
      '{streamer}%Y-%m-%dT%H_%M_%S',
      '{title}_%Y',
      '{streamer}100%%',
      '%Z',
      '{streamer}%Z',
      '{streamer}}',
      '}%Y',
      '{streamer}',
      '{streamer}_{title}',
      '%Y-%m-%d',
      '{streamer}%Q',
      '{streamer}100%',
      '{streamer}%',
      '{streamer}{foo}',
      '{unknown}}}',
      '{{streamer}',
      '',
    ]
    for (const value of cases) {
      assert.equal(
        mirror.validateFilenameTemplate(value),
        validateFilenameTemplate(value),
        `两份实现不一致：${value}`,
      )
    }
  })
})

describe('M44 parseJsonOrUndefined', () => {
  const headers = (length: string | null) => ({
    get: (name: string) => (name === 'content-length' ? length : null),
  })
  it('204 返回 undefined，不调 res.json()', async () => {
    let called = false
    const res = {
      status: 204,
      headers: headers(null),
      json: async () => {
        called = true
        return {}
      },
    }
    assert.equal(await parseJsonOrUndefined(res), undefined)
    assert.equal(called, false)
  })
  it('Content-Length: 0 返回 undefined', async () => {
    const res = { status: 200, headers: headers('0'), json: async () => ({}) }
    assert.equal(await parseJsonOrUndefined(res), undefined)
  })
  it('正常响应照常解析', async () => {
    const res = { status: 200, headers: headers('13'), json: async () => ({ ok: true }) }
    assert.deepEqual(await parseJsonOrUndefined(res), { ok: true })
  })
})

describe('M54 sanitizeErrorText', () => {
  it('短的纯文本原样返回', () => {
    assert.equal(sanitizeErrorText('没有权限执行此操作', 403), '没有权限执行此操作')
  })
  it('空文本回落到 HTTP 状态码', () => {
    assert.equal(sanitizeErrorText('   ', 500), 'HTTP 500')
  })
  it('超 200 字折叠成固定文案', () => {
    assert.equal(sanitizeErrorText('x'.repeat(201), 502), '服务端返回了无法识别的错误（HTTP 502）')
  })
  it('以 < 开头的疑似 HTML 折叠成固定文案', () => {
    assert.equal(
      sanitizeErrorText('<html><body>Bad Gateway</body></html>', 502),
      '服务端返回了无法识别的错误（HTTP 502）',
    )
  })
})

describe('M56 classifyBiliUserError', () => {
  it('只有明确的 401/403 语义才算 Cookie 已失效', () => {
    assert.equal(classifyBiliUserError(new Error('HTTP 401')), 'cookie-expired')
    assert.equal(classifyBiliUserError(new Error('HTTP 403')), 'cookie-expired')
    assert.equal(classifyBiliUserError(new Error('Unauthorized')), 'cookie-expired')
    assert.equal(classifyBiliUserError(new Error('没有权限执行此操作')), 'cookie-expired')
  })
  it('网络抖动 / 5xx / 结构异常一律是加载失败', () => {
    assert.equal(classifyBiliUserError(new Error('Failed to fetch')), 'load-failed')
    assert.equal(classifyBiliUserError(new Error('HTTP 500')), 'load-failed')
    assert.equal(classifyBiliUserError(new TypeError("Cannot read properties of null")), 'load-failed')
    assert.equal(classifyBiliUserError('boom'), 'load-failed')
  })
})

describe('I26 parseJobsPayload', () => {
  it('合法响应返回 jobs', () => {
    assert.deepEqual(parseJobsPayload({ jobs: [{ session_id: 1 }] }), [{ session_id: 1 }])
    assert.deepEqual(parseJobsPayload({ jobs: [] }), [])
  })
  it('畸形响应抛错（调用方走 reject 分支，不让 waiter 永久挂起）', () => {
    assert.throws(() => parseJobsPayload({}), /jobs 不是数组/)
    assert.throws(() => parseJobsPayload({ jobs: null }), /jobs 不是数组/)
    assert.throws(() => parseJobsPayload({ jobs: {} }), /jobs 不是数组/)
    assert.throws(() => parseJobsPayload(null), /不是对象/)
    assert.throws(() => parseJobsPayload({ jobs: [{ id: 1 }] }), /session_id/)
  })
})

describe('I27 reconnectDelayMs', () => {
  it('3 秒起步，上限 10 秒', () => {
    assert.equal(reconnectDelayMs(1), 3000)
    assert.equal(reconnectDelayMs(2), 6000)
    assert.equal(reconnectDelayMs(3), 9000)
    assert.equal(reconnectDelayMs(4), 10000)
    assert.equal(reconnectDelayMs(10), 10000)
    assert.equal(RECONNECT_BASE_MS, 3000)
    assert.equal(RECONNECT_MAX_MS, 10000)
  })
})

/**
 * DanmakuFeed 的重连行为（N10 / I27）。
 *
 * `danmaku-feed.ts` 是客户端模块（import 了 React / SWR / Semi UI），这里用
 * `module.registerHooks` 把这几个包换成空壳，再用假的 EventSource 与假定时器驱动。
 * 老版本 Node 没有 registerHooks 时整组跳过，不误报失败。
 */
const nodeModule = (await import('node:module')) as {
  registerHooks?: (hooks: {
    resolve: (
      specifier: string,
      context: unknown,
      nextResolve: (specifier: string, context: unknown) => unknown,
    ) => unknown
  }) => void
}
const canStubModules = typeof nodeModule.registerHooks === 'function'

if (canStubModules) {
  const stub = (code: string) => ({
    url: `data:text/javascript,${encodeURIComponent(code)}`,
    shortCircuit: true,
  })
  nodeModule.registerHooks!({
    resolve(specifier, context, nextResolve) {
      if (specifier === 'react') {
        return stub('export const useEffect = () => {}; export const useMemo = (f) => f();')
      }
      if (specifier === 'swr') return stub('export const mutate = () => Promise.resolve();')
      if (specifier === '@douyinfe/semi-ui') {
        return stub('export const Toast = { warning: () => {} };')
      }
      // 组件模块内部按无扩展名相对路径 import（`./api-streamer`），Node 需要补 .ts
      if (specifier.startsWith('.') && !/\.[cm]?[jt]sx?$/.test(specifier)) {
        return nextResolve(`${specifier}.ts`, context)
      }
      return nextResolve(specifier, context)
    },
  })
}

type FakeSource = {
  url: string
  readyState: number
  closed: boolean
  onopen: (() => void) | null
  onerror: (() => void) | null
  listeners: Record<string, (e: unknown) => void>
}

const danmakuDescribe = canStubModules ? describe : describe.skip

danmakuDescribe('DanmakuFeed 重连（N10 / I27）', () => {
  const realSetTimeout = globalThis.setTimeout
  const realEventSource = globalThis.EventSource
  const realFetch = globalThis.fetch
  const realWindow = (globalThis as { window?: unknown }).window
  let delays: number[] = []

  class FakeEventSource {
    static CLOSED = 2
    static instances: FakeSource[] = []
    readyState = 1
    closed = false
    onopen: (() => void) | null = null
    onerror: (() => void) | null = null
    listeners: Record<string, (e: unknown) => void> = {}
    url: string

    constructor(url: string) {
      this.url = url
      FakeEventSource.instances.push(this as unknown as FakeSource)
    }

    addEventListener(kind: string, fn: (e: unknown) => void) {
      this.listeners[kind] = fn
    }

    close() {
      this.readyState = FakeEventSource.CLOSED
      this.closed = true
    }
  }

  /**
   * 记录退避时长。必须在 `t.mock.timers.enable()` 之后调用：那时全局 setTimeout
   * 已经是 mock，包装一层才能既记录时长、又让 `t.mock.timers.tick()` 推进。
   */
  function captureDelays() {
    const inner = globalThis.setTimeout
    globalThis.setTimeout = ((fn: () => void, ms?: number) => {
      delays.push(ms ?? 0)
      return inner(fn, ms)
    }) as typeof setTimeout
  }

  const flush = () => new Promise<void>(resolve => setImmediate(resolve))
  const latest = () => FakeEventSource.instances[FakeEventSource.instances.length - 1]!

  function installFakes(desktopToken: string) {
    delays = []
    FakeEventSource.instances = []
    ;(globalThis as { window?: unknown }).window = { __DESKTOP_TOKEN__: desktopToken }
    globalThis.EventSource = FakeEventSource as unknown as typeof EventSource
    globalThis.fetch = (async () => ({
      ok: true,
      json: async () => ({ ticket: 'once' }),
    })) as unknown as typeof fetch
  }

  function restoreFakes() {
    globalThis.setTimeout = realSetTimeout
    globalThis.EventSource = realEventSource
    globalThis.fetch = realFetch
    ;(globalThis as { window?: unknown }).window = realWindow
  }

  async function loadFeed() {
    return (await import('../danmaku-feed.ts')) as typeof import('../danmaku-feed.ts')
  }

  beforeEach(() => {
    delays = []
  })

  it('连续 5 次 CLOSED 后停止重连，退避复用 reconnectDelayMs', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed, MAX_RECONNECT_ATTEMPTS } = await loadFeed()
      assert.equal(MAX_RECONNECT_ATTEMPTS, 5)
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()
      assert.equal(FakeEventSource.instances.length, 1)
      assert.match(latest().url, /\/v1\/danmaku\?ids=7/)

      for (let i = 0; i < 5; i++) {
        const source = latest()
        source.readyState = FakeEventSource.CLOSED
        source.onerror?.()
        if (i < 4) {
          t.mock.timers.tick(RECONNECT_MAX_MS)
          await flush()
        }
      }

      assert.deepEqual(delays, [3000, 6000, 9000, 10000], '退避应使用 reconnectDelayMs')
      // 第 5 次 CLOSED 已经到上限：不再排定时器、不再建连接
      assert.equal(FakeEventSource.instances.length, 5)
      t.mock.timers.tick(60000)
      await flush()
      assert.equal(FakeEventSource.instances.length, 5, '达到上限后不能继续重连')
    } finally {
      restoreFakes()
    }
  })

  it('onopen 清零连续失败计数', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()

      // 连续两次 CLOSED → 退避 3000、6000
      for (let i = 0; i < 2; i++) {
        latest().readyState = FakeEventSource.CLOSED
        latest().onerror?.()
        t.mock.timers.tick(RECONNECT_MAX_MS)
        await flush()
      }
      assert.deepEqual(delays, [3000, 6000])

      // 新连接建起来（onopen）后计数归零，下一次失败重新从 3000 起步
      latest().onopen?.()
      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      assert.deepEqual(delays, [3000, 6000, 3000])
    } finally {
      restoreFakes()
    }
  })

  it('close() 清掉重连定时器，之后不再建连接', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()

      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      assert.deepEqual(delays, [3000])

      feed.close()
      t.mock.timers.tick(60000)
      await flush()
      assert.equal(FakeEventSource.instances.length, 1, 'close() 之后不能再重连')
    } finally {
      restoreFakes()
    }
  })

  it('最后一个订阅者退订时同样清掉重连定时器（M45 行为不回归）', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      const unsubscribe = feed.subscribe(7, () => {})
      await flush()

      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      unsubscribe()
      t.mock.timers.tick(60000)
      await flush()
      assert.equal(FakeEventSource.instances.length, 1, '退订后不能再重连')

      // 重新订阅是一次新的会话：重连次数预算也要恢复
      feed.subscribe(7, () => {})
      await flush()
      assert.equal(FakeEventSource.instances.length, 2)
      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      assert.deepEqual(delays, [3000, 3000])
    } finally {
      restoreFakes()
    }
  })

  it('服务器部署（无桌面令牌）CLOSED 后不重连，保持原行为', async t => {
    installFakes('')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()

      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      assert.deepEqual(delays, [])
      t.mock.timers.tick(60000)
      await flush()
      assert.equal(FakeEventSource.instances.length, 1)
    } finally {
      restoreFakes()
    }
  })

  it('Q-F5：触顶后 retry() 恢复预算并重新建连', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()

      for (let i = 0; i < 5; i++) {
        latest().readyState = FakeEventSource.CLOSED
        latest().onerror?.()
        if (i < 4) {
          t.mock.timers.tick(RECONNECT_MAX_MS)
          await flush()
        }
      }
      assert.equal(FakeEventSource.instances.length, 5, '先确认已经触顶')
      assert.equal(feed.exhausted, true, '触顶后要能对外暴露，UI 才有依据显示重试')

      feed.retry()
      await flush()
      assert.equal(FakeEventSource.instances.length, 6, 'retry() 必须重建连接')
      assert.equal(feed.exhausted, false, 'retry() 之后不再处于触顶状态')

      // 预算已恢复：再失败一次从头退避 3000，而不是接着 10000。
      latest().readyState = FakeEventSource.CLOSED
      latest().onerror?.()
      assert.deepEqual(delays, [3000, 6000, 9000, 10000, 3000])
    } finally {
      restoreFakes()
    }
  })

  it('Q-F6：旧连接的迟到 onerror 不刷新权限、不累加计数、不排重连', async t => {
    installFakes('tok')
    try {
      t.mock.timers.enable({ apis: ['setTimeout'] })
      captureDelays()
      const { DanmakuFeed } = await loadFeed()
      const feed = new DanmakuFeed([7])
      feed.open()
      feed.subscribe(7, () => {})
      await flush()

      // 先让第一条连接失败 → 排一个 3000ms 的重连
      const stale = latest() as unknown as FakeSource
      stale.readyState = FakeEventSource.CLOSED
      stale.onerror?.()
      assert.deepEqual(delays, [3000])

      // 定时器到点，建出第二条连接；旧连接这时才补发一个 CLOSED 事件
      t.mock.timers.tick(3000)
      await flush()
      assert.equal(FakeEventSource.instances.length, 2)
      stale.readyState = FakeEventSource.CLOSED
      stale.onerror?.()

      // 旧事件必须完全没有副作用：不排新定时器、不把当前连接置空
      assert.deepEqual(delays, [3000], '迟到事件不能再排重连')
      assert.equal(FakeEventSource.instances.length, 2, '迟到事件不能关闭当前连接')

      // 当前连接仍按自己的计数工作：预算一共 5 次连续失败，上面那条真实失败已用掉 1 次，
      // 这里再失败 4 次正好触顶。若迟到的旧事件偷走了一次预算，第 4 次就会提前停手
      // （只会建出 4 条连接），所以 instances 与 delays 的长度就是判据。
      for (let i = 0; i < 4; i++) {
        latest().readyState = FakeEventSource.CLOSED
        latest().onerror?.()
        t.mock.timers.tick(RECONNECT_MAX_MS)
        await flush()
      }
      assert.equal(
        FakeEventSource.instances.length,
        5,
        '真实失败用满 5 次预算才触顶，旧事件不能让它提前一步',
      )
      assert.deepEqual(
        delays,
        [3000, 6000, 9000, 10000],
        '退避序列不能被旧事件多排一次',
      )
      assert.equal(feed.exhausted, true, '触顶后应如实对外暴露')
    } finally {
      restoreFakes()
    }
  })
})

describe('N10 401 认证来源', () => {
  const webSrc = (relative: string) =>
    readFileSync(fileURLToPath(new URL(`../../../${relative}`, import.meta.url)), 'utf8')

  it('isDesktopTokenUnauthorized 只认桌面令牌层的 401', async () => {
    const { isDesktopTokenUnauthorized } = await import('../desktop-token.ts')
    const headers = (value: string | null) => ({ get: () => value })
    const res = (status: number, value: string | null) =>
      ({ status, headers: headers(value) }) as Response
    assert.equal(isDesktopTokenUnauthorized(res(401, 'desktop-token')), true)
    assert.equal(isDesktopTokenUnauthorized(res(401, null)), false)
    assert.equal(isDesktopTokenUnauthorized(res(403, 'desktop-token')), false)
  })

  /**
   * Q-F3：换票 helper 必须可重入——原地址已带票时只能留下本次的新票。
   * 服务端取查询串里的第一个 `desktop_ticket`，重复包装会让旧票顶掉新票并 401。
   */
  it('withDesktopTicket 不叠加旧 desktop_ticket，且换票查询不含旧票', async () => {
    const realFetch = globalThis.fetch
    const realWindow = (globalThis as { window?: unknown }).window
    const seen: string[] = []
    try {
      ;(globalThis as { window?: unknown }).window = { __DESKTOP_TOKEN__: 'tok' }
      globalThis.fetch = (async (input: string) => {
        seen.push(String(input))
        return { ok: true, json: async () => ({ ticket: 'new' }) }
      }) as unknown as typeof fetch

      const { withDesktopTicket } = await import('../desktop-token.ts')
      const result = await withDesktopTicket('/v1/danmaku?ids=1&desktop_ticket=old')
      const params = new URLSearchParams(result.slice(result.indexOf('?') + 1))
      assert.deepEqual(params.getAll('desktop_ticket'), ['new'], '只保留本次的新票')
      assert.equal(params.get('ids'), '1', '其它参数原样保留')
      assert.equal(seen.length, 1)
      const issued = new URL(seen[0]!, 'http://127.0.0.1')
      assert.equal(issued.searchParams.get('path'), '/v1/danmaku')
      assert.equal(
        issued.searchParams.get('query'),
        'ids=1',
        '换票绑定的是去掉旧票后的查询串，不能把旧票带进去',
      )
    } finally {
      globalThis.fetch = realFetch
      ;(globalThis as { window?: unknown }).window = realWindow
    }
  })

  /** Q-F3：没有桌面令牌时 helper 完全不动地址（服务器部署保持原行为）。 */
  it('withDesktopTicket 在无桌面令牌时原样返回', async () => {
    const realWindow = (globalThis as { window?: unknown }).window
    try {
      ;(globalThis as { window?: unknown }).window = {}
      const { withDesktopTicket } = await import('../desktop-token.ts')
      const url = '/v1/danmaku?ids=1&desktop_ticket=old'
      assert.equal(await withDesktopTicket(url), url)
    } finally {
      ;(globalThis as { window?: unknown }).window = realWindow
    }
  })

  it('web 请求层给 401 标注来源：桌面令牌 vs 会话', () => {
    const client = webSrc('web/src/api/client.ts')
    assert.match(client, /authSource\?: AuthSource/)
    assert.match(client, /'桌面服务令牌无效，请重启客户端', 'desktop-token'/)
    assert.match(client, /'登录已失效', 'session'/)
    // 桌面令牌 401 不能走登录页：落到 service-error，且该页自身不再发请求
    assert.match(client, /function redirectToServiceError\(\)/)
    assert.match(client, /redirectToServiceError\(\)[\s\S]{0,120}desktop-token/)
  })

  it('router 守卫：桌面令牌 401 去 /service-error，会话 401 带 next 回登录页', () => {
    const router = webSrc('web/src/router.ts')
    assert.match(router, /path: '\/service-error'/)
    assert.match(router, /e\.authSource === 'desktop-token'\) return '\/service-error'/)
    assert.match(router, /path: '\/login', query: \{ next: to\.fullPath \}/)
    // hash 路由不能改成 history 模式（后端静态托管没有 SPA fallback）
    assert.match(router, /createWebHashHistory\(\)/)
  })

  it('LoginView 把 adminExists 初始化错误展示出来，不再静默吞掉', () => {
    const login = webSrc('web/src/views/LoginView.vue')
    assert.match(login, /const initError = ref\(''\)/)
    assert.match(login, /initError\.value = e instanceof Error \? e\.message : '无法连接录制服务'/)
    assert.match(login, /v-if="initError" class="init-error"/)
  })
})

describe('Q-C1/C2 桌面 401 来源回退与会员隔离', () => {
  const headers = (value: string | null) => ({ get: () => value })
  const res = (status: number, value: string | null) =>
    ({ status, headers: headers(value) }) as Response

  function withToken(token: string | undefined, fn: () => void) {
    const realWindow = (globalThis as { window?: unknown }).window
    try {
      ;(globalThis as { window?: unknown }).window = token === undefined ? undefined : { __DESKTOP_TOKEN__: token }
      fn()
    } finally {
      ;(globalThis as { window?: unknown }).window = realWindow
    }
  }

  const webToken = () => import('../../../web/src/api/desktop-token.ts')

  it('无全局 token + 401 带标记 → true', async () => {
    const { isDesktopTokenUnauthorized } = await webToken()
    withToken(undefined, () => {
      assert.equal(isDesktopTokenUnauthorized(res(401, 'desktop-token')), true)
    })
  })

  it('有全局 token + 401 无标记 → true（回退，标记被剥掉时也不能进登录死路）', async () => {
    const { isDesktopTokenUnauthorized } = await webToken()
    withToken('tok', () => {
      assert.equal(isDesktopTokenUnauthorized(res(401, null)), true)
    })
  })

  it('有全局 token + 403 → false', async () => {
    const { isDesktopTokenUnauthorized } = await webToken()
    withToken('tok', () => {
      assert.equal(isDesktopTokenUnauthorized(res(403, 'desktop-token')), false)
    })
  })

  it('无全局 token + 401 无标记 → false', async () => {
    const { isDesktopTokenUnauthorized } = await webToken()
    withToken(undefined, () => {
      assert.equal(isDesktopTokenUnauthorized(res(401, null)), false)
    })
  })

  it('仅标记判定：有全局 token + 401 无标记 → false（会员接口专用）', async () => {
    const { isDesktopTokenUnauthorizedByHeader } = await webToken()
    withToken('tok', () => {
      assert.equal(isDesktopTokenUnauthorizedByHeader(res(401, null)), false)
      assert.equal(isDesktopTokenUnauthorizedByHeader(res(401, 'desktop-token')), true)
    })
  })
})

describe('Q-C3 resolveSafeNext 安全回跳', () => {
  const resolve = async () => (await import('../../../web/src/lib/safe-next.ts')).resolveSafeNext
  const origin = 'http://127.0.0.1:19159'

  it('同源站内路径原样返回（含 query/hash）', async () => {
    const f = await resolve()
    assert.equal(f('/live?x=1#y', origin), '/live?x=1#y')
    assert.equal(f('/recordings', origin), '/recordings')
  })
  it('协议相对 / 绝对跨源地址回落到 /live', async () => {
    const f = await resolve()
    assert.equal(f('//evil.com', origin), '/live')
    assert.equal(f('https://evil.com/', origin), '/live')
  })
  it('登录页本身回落，避免登录自环', async () => {
    const f = await resolve()
    assert.equal(f('/login', origin), '/live')
  })
  it('非字符串、null、数组一律回落', async () => {
    const f = await resolve()
    assert.equal(f('', origin), '/live')
    assert.equal(f(null, origin), '/live')
    assert.equal(f(['/live'], origin), '/live')
  })
})

describe('Q-C2/C5 源码断言', () => {
  const webSrc = (relative: string) =>
    readFileSync(fileURLToPath(new URL(`../../../${relative}`, import.meta.url)), 'utf8')

  it('membership.ts 不含回退版判定，只用仅标记版，且不走 request()', () => {
    const membership = webSrc('web/src/api/membership.ts')
    assert.doesNotMatch(membership, /isDesktopTokenUnauthorized\(/)
    assert.match(membership, /isDesktopTokenUnauthorizedByHeader/)
    // 不 import request，也不在代码里调用它（注释里提到「不走 request()」不算）
    assert.doesNotMatch(membership, /import\s*\{[^}]*\brequest\b[^}]*\}\s*from\s*'\.\/client'/)
    assert.doesNotMatch(membership, /\bawait\s+request\s*</)
  })
  it('ServiceErrorView 的 retry 不再只有 window.location.reload()', () => {
    const view = webSrc('web/src/views/ServiceErrorView.vue')
    assert.doesNotMatch(view, /window\.location\.reload\(\)/)
    assert.match(view, /probeDesktopService\(\)/)
    assert.match(view, /rechecking/)
  })
  it('LoginView 的 nextPath 不再只用 startsWith(\'/\')', () => {
    const login = webSrc('web/src/views/LoginView.vue')
    assert.doesNotMatch(login, /value\.startsWith\('\/'\)/)
    assert.match(login, /resolveSafeNext\(route\.query\.next, window\.location\.origin\)/)
  })
})

describe('M29 安装包哈希复制', () => {
  it('SettingsView 的 full_sha256 有复制按钮与成功/失败反馈', () => {
    const settings = readFileSync(
      fileURLToPath(new URL('../../../web/src/views/SettingsView.vue', import.meta.url)),
      'utf8',
    )
    assert.match(settings, /navigator\.clipboard\.writeText\(sha\)/)
    assert.match(settings, /shaCopied \? '已复制' : '复制'/)
    assert.match(settings, /message\.success\('已复制安装包 SHA-256'\)/)
    assert.match(settings, /message\.error\('复制失败，请手动选中哈希复制'\)/)
    // 复制反馈的定时器要在卸载时清掉，别在已销毁的组件上改状态
    assert.match(settings, /if \(shaCopiedTimer !== null\) window\.clearTimeout\(shaCopiedTimer\)/)
  })
})

describe('M52 后端接受 POST 释放', () => {
  it('/v1/streamers/{id}/live 路由同时注册了 DELETE 与 POST（sendBeacon 发 POST 才有效）', () => {
    // 路由在 crates/biliup-cli/src/server/router.rs；若有人删掉 .post，
    // 页面关闭时的 sendBeacon 释放会静默失败，预览路数要靠 45 秒租约过期回收。
    const routerPath = fileURLToPath(
      new URL('../../../crates/biliup-cli/src/server/router.rs', import.meta.url),
    )
    const router = readFileSync(routerPath, 'utf8')
    const route = router.match(/"\/v1\/streamers\/\{id\}\/live"[\s\S]*?\.post\(release_live_stream\)/)
    assert.ok(route, '路由未给 /v1/streamers/{id}/live 注册 POST release_live_stream')
    assert.match(route[0], /\.delete\(release_live_stream\)/)
  })
})
