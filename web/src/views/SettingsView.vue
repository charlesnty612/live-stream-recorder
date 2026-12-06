<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import {
  NButton,
  NIcon,
  NInput,
  NInputNumber,
  NSelect,
  NSwitch,
  NSpin,
  useDialog,
  useMessage,
} from 'naive-ui'
import {
  ColorPaletteOutline,
  DocumentTextOutline,
  KeyOutline,
  RefreshOutline,
  SaveOutline,
  ServerOutline,
  VideocamOutline,
} from '@vicons/ionicons5'
import { getConfig, saveConfig } from '@/api/config'
import { get, post, put } from '@/api/client'
import {
  cancelEngineDownload,
  ENGINE_DOWNLOAD_CONFIGURED,
  getEngineStatus,
  redownloadEngine as requestEngineRedownload,
  startEngineDownload,
} from '@/api/engine'
import { engineStatus } from '@/lib/engine-state'
import type { AppConfig } from '@/api/types'
import { validateFilenameTemplate } from '@/lib/filename-template'
import { errorMessage, isMiniApp } from '@/lib/runtime-bridge'
import { appearance, setAppearance, type AppearanceMode } from '@/lib/appearance'
import {
  downloaderOptions,
  qualityOptions,
  protocolOptions,
  modeOptions,
} from '@/config/settings-options'

const message = useMessage()
const dialog = useDialog()

const raw = ref<AppConfig | null>(null)
const loading = ref(true)
const saving = ref(false)
const error = ref('')

const form = reactive({
  sync_save_dir: '',
  filename_prefix: '',
  file_size_gb: 2.5,
  segment_time: '',
  filtering_threshold: 1,
  min_free_space_gb: 0,
  checker_sleep: 10,
  downloader: 'stream-gears',
  ffmpeg_path: '',
  douyin_quality: 'origin',
  douyin_protocol: 'flv',
  douyin_true_origin: true,
  douyin_double_screen: false,
  douyin_danmaku: false,
  kuaishou_cookie: '',
})

function applyConfig(config: AppConfig) {
  form.sync_save_dir = config.sync_save_dir ?? ''
  form.filename_prefix = config.filename_prefix ?? ''
  form.file_size_gb = Number(((config.file_size ?? 2_621_440_000) / 1024 / 1024 / 1024).toFixed(3))
  form.segment_time = config.segment_time ?? ''
  form.filtering_threshold = config.filtering_threshold ?? 1
  form.min_free_space_gb = Number(((config.min_free_space ?? 0) / 1024 / 1024 / 1024).toFixed(2))
  form.checker_sleep = config.checker_sleep ?? 10
  form.downloader = config.downloader ?? 'stream-gears'
  form.ffmpeg_path = config.ffmpeg_path ?? ''
  form.douyin_quality = config.douyin_quality ?? 'origin'
  form.douyin_protocol = config.douyin_protocol ?? 'flv'
  form.douyin_true_origin = config.douyin_true_origin ?? true
  form.douyin_double_screen = config.douyin_double_screen ?? false
  form.douyin_danmaku = config.douyin_danmaku ?? false
  form.kuaishou_cookie = config.kuaishou_cookie ?? ''
}

async function load() {
  loading.value = true
  error.value = ''
  try {
    raw.value = await getConfig()
    applyConfig(raw.value)
  } catch (e) {
    error.value = e instanceof Error ? e.message : '读取配置失败'
  } finally {
    loading.value = false
  }
}

async function save() {
  if (!raw.value) return
  const templateError = validateFilenameTemplate(form.filename_prefix)
  if (templateError) {
    message.error(templateError)
    return
  }
  saving.value = true
  try {
    const next: AppConfig = {
      ...raw.value,
      sync_save_dir: form.sync_save_dir.trim() || null,
      filename_prefix: form.filename_prefix.trim() || null,
      file_size: Math.round(form.file_size_gb * 1024 * 1024 * 1024),
      segment_time: form.segment_time.trim() || null,
      filtering_threshold: form.filtering_threshold ?? 1,
      min_free_space:
        Math.round((form.min_free_space_gb || 0) * 1024 * 1024 * 1024) || null,
      checker_sleep: form.checker_sleep || 10,
      downloader: form.downloader,
      ffmpeg_path: form.ffmpeg_path.trim() || null,
      douyin_quality: form.douyin_quality,
      douyin_protocol: form.douyin_protocol,
      douyin_true_origin: form.douyin_true_origin,
      douyin_double_screen: form.douyin_double_screen,
      douyin_danmaku: form.douyin_danmaku,
      kuaishou_cookie: form.kuaishou_cookie.trim() || null,
    }
    const saved = await saveConfig(next)
    raw.value = saved
    applyConfig(saved)
    message.success('设置已保存并生效')
  } catch (e) {
    message.error(errorMessage(e))
  } finally {
    saving.value = false
  }
}

/** ---------- MiniApp 引擎连接模式（Node 侧接口由 Phase 1 实现，404 优雅降级） ---------- */
interface RuntimeStatus {
  mode?: string
  ready?: boolean
  pid?: number | null
  lastError?: string | null
}

/// BUG-20：持久化配置与运行时状态是两个接口，字段也不同——路径在
/// /_miniapp/connection-config（Node 侧 configStore），runtime-status 只有模式与就绪信息。
interface ConnectionConfig {
  mode?: string
  binaryPath?: string
  ffmpegPath?: string
}

const runtimeStatus = ref<RuntimeStatus | null>(null)
const engineMode = ref<'sidecar' | 'remote'>('sidecar')
const engineCliPath = ref('')
const engineFfmpegPath = ref('')
const engineLoading = ref(false)
const engineError = ref('')
const engineAvailable = ref(true)
const showManualEngineHelp = ref(false)
let enginePollTimer: number | undefined

async function loadRuntimeStatus() {
  if (!isMiniApp()) {
    engineAvailable.value = false
    engineError.value = '引擎连接模式仅在 MiniApp 中可用'
    return
  }
  engineLoading.value = true
  engineError.value = ''
  try {
    const [status, config] = await Promise.all([
      get<RuntimeStatus>('/_miniapp/runtime-status'),
      get<ConnectionConfig>('/_miniapp/connection-config'),
    ])
    runtimeStatus.value = status
    engineMode.value = config.mode === 'remote' ? 'remote' : 'sidecar'
    engineCliPath.value = config.binaryPath ?? ''
    engineFfmpegPath.value = config.ffmpegPath ?? ''
    engineAvailable.value = true
  } catch (e) {
    runtimeStatus.value = null
    engineAvailable.value = false
    engineError.value = errorMessage(e) || '读取引擎状态失败（接口尚未就绪）'
  } finally {
    engineLoading.value = false
  }
}

async function saveConnectionConfig() {
  if (!isMiniApp()) return
  engineLoading.value = true
  try {
    // BUG-20：binaryPath 不在这里提交。Node 侧 config.mjs 的 update() 会 delete safe.binaryPath
    // （Batch 0 8844fc9 的 RCE 取舍：不让 HTTP 控制面改可执行路径），发了也会被静默丢弃，
    // 而界面仍提示「已保存」就是在骗人。路径只能手改 miniapp-config.json。
    await put('/_miniapp/connection-config', {
      mode: engineMode.value,
      ffmpegPath: engineFfmpegPath.value,
    })
    message.success('引擎连接配置已保存（引擎路径不在页面里改），重启引擎后生效')
    await loadRuntimeStatus()
  } catch (e) {
    message.error(errorMessage(e))
  } finally {
    engineLoading.value = false
  }
}

async function restartEngine() {
  if (!isMiniApp()) return
  engineLoading.value = true
  try {
    await post('/_miniapp/engine/restart')
    message.success('引擎重启指令已发送')
    await loadRuntimeStatus()
  } catch (e) {
    message.error(errorMessage(e))
  } finally {
    engineLoading.value = false
  }
}


/** ---------- 录播引擎按需安装（本机接口，不静默下载） ---------- */
function engineStatusText(state?: string): string {
  switch (state) {
    case 'ready': return '已就绪'
    case 'downloading': return '下载中'
    case 'verifying': return '校验中'
    case 'failed': return '校验失败'
    case 'unsupported': return '当前系统不支持'
    case 'missing': return '未安装'
    default: return '未知'
  }
}

function formatEngineBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB']
  let n = value
  let i = 0
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i += 1 }
  return n.toFixed(i === 0 ? 0 : 1) + ' ' + units[i]
}

function enginePercent(): number {
  const total = engineStatus.value?.bytesTotal ?? 0
  const done = engineStatus.value?.bytesDownloaded ?? 0
  if (!total || total <= 0) return 0
  return Math.min(100, Math.max(0, Math.round(done * 100 / total)))
}

function engineSpeed(): string {
  const bps = engineStatus.value?.speedBps ?? 0
  return bps > 0 ? formatEngineBytes(bps) + '/s' : '—'
}

async function refreshEngineStatus() {
  if (!isMiniApp()) return
  try {
    engineStatus.value = await getEngineStatus()
  } catch {
    engineStatus.value = null
  }
}

async function installEngine() {
  try {
    const result = await startEngineDownload()
    if (!result.ok && result.error) message.error(result.error)
    await refreshEngineStatus()
  } catch (e) {
    message.error(errorMessage(e))
  }
}

async function cancelDownload() {
  try {
    await cancelEngineDownload()
    await refreshEngineStatus()
  } catch (e) {
    message.error(errorMessage(e))
  }
}

async function redownloadEngine() {
  dialog.warning({
    title: '重新下载录播引擎',
    content: '这会重新下载并替换当前引擎，下载和校验完成前不会移除现有引擎。继续吗？',
    positiveText: '重新下载',
    negativeText: '取消',
    onPositiveClick: async () => {
      try {
        const result = await requestEngineRedownload()
        if (!result.ok && result.error) message.error(result.error)
        await refreshEngineStatus()
      } catch (e) {
        message.error(errorMessage(e))
      }
    },
  })
}

/** ---------- 纯本地诊断日志（无外传） ---------- */
const diagnosticText = ref('')
const diagnosticLoading = ref(false)
const diagnosticError = ref('')
const showDiagnostics = ref(false)

interface DiagnosticLine {
  ts?: string
  level?: string
  message?: string
  fields?: string
}

function formatDiagnosticLine(line: DiagnosticLine): string {
  const ts = typeof line?.ts === 'string' ? line.ts : ''
  const level = typeof line?.level === 'string' ? line.level : 'info'
  const message = typeof line?.message === 'string' ? line.message : ''
  const fields = typeof line?.fields === 'string' && line.fields ? ' ' + line.fields : ''
  return (ts ? ts + ' ' : '') + '[' + level + '] ' + message + fields
}

/// BUG-20：诊断面板读的是 Node 侧脱敏日志环（/_miniapp/diagnostics 返回
/// { lines: [{ ts, level, message, fields }] }），runtime-status 只有 lastError。
/// 非 MiniApp 环境没有这个接口，直接给出不可用提示，不发必然 404 的请求。
async function loadDiagnostics() {
  diagnosticError.value = ''
  if (!isMiniApp()) {
    diagnosticText.value = ''
    diagnosticError.value = '诊断日志仅在 MiniApp 中可用'
    return
  }
  diagnosticLoading.value = true
  try {
    const [diag, status] = await Promise.all([
      get<{ lines?: DiagnosticLine[] }>('/_miniapp/diagnostics'),
      get<RuntimeStatus>('/_miniapp/runtime-status').catch(() => null),
    ])
    const lines = Array.isArray(diag?.lines) ? diag.lines : []
    if (lines.length) {
      diagnosticText.value = lines.map(formatDiagnosticLine).join('\n')
    } else if (status?.lastError) {
      diagnosticText.value = '最近错误：' + status.lastError
    } else {
      diagnosticText.value = '暂无最近错误记录'
    }
  } catch (e) {
    diagnosticError.value = errorMessage(e)
    diagnosticText.value = ''
  } finally {
    diagnosticLoading.value = false
  }
}

function exportDiagnostics() {
  if (!diagnosticText.value) return
  const blob = new Blob([diagnosticText.value], { type: 'text/plain;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = 'live-stream-recorder-diagnostics.txt'
  a.click()
  URL.revokeObjectURL(url)
}

async function sendDiagnosticsToAgent() {
  const text = diagnosticText.value.trim()
  if (!text) return
  const bridge = window.miniapp
  if (!bridge?.host?.composer?.append) {
    message.warning('当前环境不支持交给 Agent 诊断')
    return
  }
  try {
    await bridge.host.composer.append('请帮我诊断 Live Stream Recorder 的以下问题：\n' + text)
    message.success('已送入输入框，请确认后发送')
  } catch (e) {
    message.error(errorMessage(e))
  }
}

/** ---------- 外观主题偏好 ---------- */
const appearanceOptions: Array<{ label: string; value: AppearanceMode }> = [
  { label: '跟随宿主（默认）', value: 'host' },
  { label: '固定经典暗色', value: 'classic' },
]

function updateAppearance(value: AppearanceMode) {
  setAppearance(value)
  message.success(value === 'classic' ? '已固定经典暗色' : '已切换为跟随宿主主题')
}

/** ---------- 系统通知权限引导 ---------- */
const notificationState = ref<NotificationPermission | 'unsupported'>('default')
function checkNotification() {
  notificationState.value = typeof Notification === 'undefined' ? 'unsupported' : Notification.permission
}
async function requestNotification() {
  if (typeof Notification === 'undefined') return
  try {
    notificationState.value = await Notification.requestPermission()
  } catch {
    // 用户拒绝或浏览器不支持时静默降级
  }
}

onMounted(() => {
  void load()
  void loadRuntimeStatus()
  void refreshEngineStatus()
  void loadDiagnostics()
  checkNotification()
  enginePollTimer = window.setInterval(() => { void refreshEngineStatus() }, 1500)
})
onBeforeUnmount(() => {
  if (enginePollTimer !== undefined) {
    window.clearInterval(enginePollTimer)
    enginePollTimer = undefined
  }
})
</script>

<template>
  <div class="page">
    <div class="page-head">
      <div>
        <h1 class="page-title">录制设置</h1>
        <p class="page-sub">修改后立即作用于后续录制，正在录制的直播间会在下一段生效</p>
      </div>
      <div class="toolbar">
        <n-button :disabled="loading || saving" @click="load">重新读取</n-button>
        <n-button type="primary" :loading="saving" :disabled="loading || !raw" @click="save">
          <template #icon><n-icon><SaveOutline /></n-icon></template>
          保存设置
        </n-button>
      </div>
    </div>

    <div v-if="loading" class="loading"><n-spin size="large" /></div>

    <div v-else-if="error" class="error-panel">
      <div class="error-title">配置读取失败</div>
      <div class="error-msg">{{ error }}</div>
      <n-button size="small" @click="load">重试</n-button>
    </div>

    <div v-else class="sections">
      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon accent"><n-icon :size="17"><ServerOutline /></n-icon></span>
          <div>
            <h2>存储与文件</h2>
            <p>录像保存位置、命名与分段策略</p>
          </div>
        </header>
        <div class="fields">
          <label class="field wide">
            <span>额外保存目录 <em>sync_save_dir</em></span>
            <n-input v-model:value="form.sync_save_dir" placeholder="例如 D:\\录像（留空使用服务默认目录）" />
          </label>
          <label class="field wide">
            <span>文件名前缀 <em>filename_prefix</em></span>
            <n-input v-model:value="form.filename_prefix" placeholder="可选，例如 {streamer}_%Y-%m-%d_%H-%M-%S" />
            <small>支持 {streamer} / {title} / {url} 与时间占位符；字面量 % 写成 %%。</small>
          </label>
          <label class="field">
            <span>分段大小（GB）</span>
            <n-input-number v-model:value="form.file_size_gb" :min="0.1" :max="200" :step="0.5" style="width: 100%">
              <template #suffix>GB</template>
            </n-input-number>
          </label>
          <label class="field">
            <span>分段时间 <em>segment_time</em></span>
            <n-input v-model:value="form.segment_time" placeholder="例如 00:30:00，留空不按时长分段" />
            <small>实际以关键帧对齐为准，可能比设置值略长。</small>
          </label>
          <label class="field">
            <span>碎片过滤阈值（MB）</span>
            <n-input-number v-model:value="form.filtering_threshold" :min="0" :max="1000" style="width: 100%">
              <template #suffix>MB</template>
            </n-input-number>
            <small>小于该大小的录像段会被当作碎片删除；0 表示不过滤。</small>
          </label>
          <label class="field">
            <span>磁盘最低可用空间 <em>min_free_space</em></span>
            <n-input-number v-model:value="form.min_free_space_gb" :min="0" :max="500" :step="1" style="width: 100%">
              <template #suffix>GB</template>
            </n-input-number>
            <small>可用空间低于该值时按最旧优先删除已录完分段；0 = 不启用。</small>
          </label>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon cyan"><n-icon :size="17"><VideocamOutline /></n-icon></span>
          <div>
            <h2>监控与下载</h2>
            <p>开播检测频率和录制引擎</p>
          </div>
        </header>
        <div class="fields">
          <label class="field">
            <span>检测间隔（秒）</span>
            <n-input-number v-model:value="form.checker_sleep" :min="3" :max="600" style="width: 100%">
              <template #suffix>秒</template>
            </n-input-number>
            <small>过短容易被平台限流，建议 10–30 秒。</small>
          </label>
          <label class="field">
            <span>下载器</span>
            <n-select v-model:value="form.downloader" :options="downloaderOptions" />
          </label>
          <label class="field wide">
            <span>外部转码工具路径（录制引擎）</span>
            <n-input v-model:value="form.ffmpeg_path" placeholder="留空自动查找 PATH" />
          </label>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon live"><n-icon :size="17"><VideocamOutline /></n-icon></span>
          <div>
            <h2>抖音专用</h2>
            <p>画质、协议与真原画开关</p>
          </div>
        </header>
        <div class="fields">
          <label class="field">
            <span>录制画质</span>
            <n-select v-model:value="form.douyin_quality" :options="qualityOptions" />
          </label>
          <label class="field">
            <span>直播协议</span>
            <n-select v-model:value="form.douyin_protocol" :options="protocolOptions" />
          </label>
          <div class="field switch-field">
            <span>真原画 <em>douyin_true_origin</em></span>
            <n-switch v-model:value="form.douyin_true_origin" />
            <small>绕过“假原画”，优先取 HEVC 原始码流。</small>
          </div>
          <div class="field switch-field">
            <span>双屏 / 连屏直播</span>
            <n-switch v-model:value="form.douyin_double_screen" />
            <small>合演、连麦场景开启。</small>
          </div>
          <div class="field switch-field">
            <span>录制弹幕 <em>douyin_danmaku</em></span>
            <n-switch v-model:value="form.douyin_danmaku" />
            <small>同时保存直播间聊天与礼物消息。</small>
          </div>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon live"><n-icon :size="17"><KeyOutline /></n-icon></span>
          <div>
            <h2>快手专用</h2>
            <p>Cookie 可选，遇到“请求过快”时再填</p>
          </div>
        </header>
        <div class="fields">
          <label class="field wide">
            <span>登录 Cookie <em>kuaishou_cookie</em></span>
            <n-input v-model:value="form.kuaishou_cookie" type="textarea" :autosize="{ minRows: 2, maxRows: 4 }" placeholder="留空则匿名访问；被限流时从浏览器复制完整 Cookie 粘进来" />
            <small>只在本机保存。</small>
          </label>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon muted"><n-icon :size="17"><ServerOutline /></n-icon></span>
          <div>
            <h2>当前运行信息</h2>
            <p>只读，来自录制服务</p>
          </div>
        </header>
        <div class="readonly">
          <div><span>并发录制池</span><b class="mono">{{ raw?.pool1_size ?? '—' }} / {{ raw?.pool2_size ?? '—' }}</b></div>
          <div><span>线程数</span><b class="mono">{{ raw?.threads ?? '—' }}</b></div>
          <div><span>投稿后保留</span><b class="mono">{{ raw?.retention_hours ? raw.retention_hours + ' 小时' : '0（不额外延迟）' }}</b></div>
          <div><span>合并阈值</span><b class="mono">{{ raw?.live_merge_minutes ?? '—' }} 分钟</b></div>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon cyan"><n-icon :size="17"><VideocamOutline /></n-icon></span>
          <div>
            <h2>录播引擎安装</h2>
            <p>引擎不随包分发，按需下载并校验；不会静默下载或更新</p>
          </div>
        </header>
        <div class="engine-install">
          <div class="engine-status-row">
            <span>状态</span>
            <b>{{ engineStatusText(engineStatus?.state) }}</b>
          </div>
          <div v-if="engineStatus?.state === 'ready'" class="readonly engine-detail">
            <div><span>版本</span><b class="mono">{{ engineStatus.version || '—' }}</b></div>
            <div><span>路径</span><b class="mono">{{ engineStatus.path || '—' }}</b></div>
          </div>
          <div v-if="engineStatus?.error" class="inline-hint">{{ engineStatus.error }}</div>
          <div v-if="engineStatus?.notice" class="inline-hint">{{ engineStatus.notice }}</div>
          <div v-if="!ENGINE_DOWNLOAD_CONFIGURED" class="inline-hint">引擎下载尚未配置</div>
          <div
            v-if="engineStatus?.state === 'downloading' || engineStatus?.state === 'verifying'"
            class="engine-progress"
          >
            <div class="progress-track"><div class="progress-fill" :style="{ width: enginePercent() + '%' }" /></div>
            <span class="mono">{{ enginePercent() }}%</span>
            <span class="mono">{{ formatEngineBytes(engineStatus?.bytesDownloaded || 0) }} / {{ formatEngineBytes(engineStatus?.bytesTotal || 0) }}</span>
            <span class="mono">{{ engineSpeed() }}</span>
          </div>
          <div class="support-actions">
            <n-button v-if="!ENGINE_DOWNLOAD_CONFIGURED" type="primary" disabled>下载引擎</n-button>
            <n-button v-else-if="engineStatus?.state === 'missing'" type="primary" @click="installEngine">下载引擎</n-button>
            <n-button v-else-if="engineStatus?.state === 'failed'" type="primary" @click="installEngine">重新下载</n-button>
            <n-button v-else-if="engineStatus?.state === 'ready'" @click="redownloadEngine">重新下载</n-button>
            <n-button
              v-else-if="engineStatus?.state === 'downloading' || engineStatus?.state === 'verifying'"
              @click="cancelDownload"
            >取消</n-button>
            <n-button quaternary @click="showManualEngineHelp = !showManualEngineHelp">手动安装说明</n-button>
          </div>
          <ol v-if="showManualEngineHelp" class="manual-list">
            <li>把引擎可执行文件放到插件数据目录的 <code>bin/</code> 子目录。</li>
            <li>或在配置里指定引擎可执行文件的路径。</li>
            <li>或把引擎可执行文件所在目录加入系统 PATH。</li>
          </ol>
        </div>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon accent"><n-icon :size="17"><ServerOutline /></n-icon></span>
          <div>
            <h2>MiniApp 引擎连接模式</h2>
            <p>选择内置 Sidecar 或外部常驻服务，配置引擎与工具路径</p>
          </div>
        </header>
        <div class="fields">
          <label class="field wide">
            <span>运行模式</span>
            <n-select v-model:value="engineMode" :options="modeOptions" :disabled="!engineAvailable" />
          </label>
          <label class="field wide">
            <span>引擎命令行路径（只读）</span>
            <n-input
              :value="engineCliPath"
              readonly
              placeholder="留空自动探测 PATH"
              :disabled="!engineAvailable"
            />
            <small class="inline-hint">
              引擎路径不在页面里改：控制接口按 RCE 取舍拒绝改写可执行路径（发了也会被丢弃）。
              要换二进制请直接编辑数据目录下的 <code>miniapp-config.json</code> 的 <code>binaryPath</code> 字段。
            </small>
          </label>
          <label class="field wide">
            <span>外部转码工具路径（Sidecar）</span>
            <n-input v-model:value="engineFfmpegPath" placeholder="留空使用系统 PATH" :disabled="!engineAvailable" />
          </label>
        </div>
        <div class="support-actions">
          <n-button :loading="engineLoading" @click="loadRuntimeStatus">
            <template #icon><n-icon><RefreshOutline /></n-icon></template>
            刷新状态
          </n-button>
          <n-button type="primary" :loading="engineLoading" :disabled="!engineAvailable" @click="saveConnectionConfig">
            <template #icon><n-icon><SaveOutline /></n-icon></template>
            保存配置
          </n-button>
          <n-button :loading="engineLoading" :disabled="!engineAvailable" @click="restartEngine">
            重启引擎
          </n-button>
          <n-button quaternary @click="showDiagnostics = !showDiagnostics">
            <template #icon><n-icon><DocumentTextOutline /></n-icon></template>
            {{ showDiagnostics ? '收起诊断日志' : '查看诊断日志' }}
          </n-button>
        </div>
        <div v-if="engineError" class="inline-hint">{{ engineError }}</div>
        <div v-if="runtimeStatus" class="readonly engine-status">
          <div><span>引擎模式</span><b class="mono">{{ runtimeStatus.mode ?? '—' }}</b></div>
          <div><span>就绪状态</span><b>{{ runtimeStatus.ready ? '已就绪' : '未就绪' }}</b></div>
          <div><span>进程 PID</span><b class="mono">{{ runtimeStatus.pid ?? '—' }}</b></div>
        </div>

        <div v-if="showDiagnostics" class="diagnostic-block">
          <p class="support-note">纯本地脱敏诊断信息，不会上传到任何服务器。</p>
          <div v-if="diagnosticError" class="inline-error">{{ diagnosticError }}</div>
          <div v-if="diagnosticLoading" class="inline-hint">读取中…</div>
          <pre v-else class="diag-preview">{{ diagnosticText || '暂无诊断信息' }}</pre>
          <div class="support-actions">
            <n-button size="small" :disabled="!diagnosticText" @click="exportDiagnostics">本地导出</n-button>
            <n-button size="small" :disabled="!diagnosticText" @click="sendDiagnosticsToAgent">交给 Agent 诊断</n-button>
          </div>
        </div>

        <p class="support-note">
          通知权限：
          <template v-if="notificationState === 'granted'">已开启，开播 / 录完 / 压制完成会收到系统通知。</template>
          <template v-else-if="notificationState === 'denied'">已被浏览器关闭，设置页无法重新开启；请在宿主通知设置中恢复。</template>
          <template v-else-if="notificationState === 'unsupported'">当前环境不支持系统通知。</template>
          <template v-else>
            <n-button size="tiny" quaternary @click="requestNotification">开启系统通知</n-button>
          </template>
        </p>
      </section>

      <section class="section panel">
        <header class="sec-head">
          <span class="sec-icon cyan"><n-icon :size="17"><ColorPaletteOutline /></n-icon></span>
          <div>
            <h2>外观主题偏好</h2>
            <p>跟随宿主或固定经典暗色</p>
          </div>
        </header>
        <div class="fields">
          <label class="field wide">
            <span>主题模式</span>
            <n-select
              :value="appearance"
              :options="appearanceOptions"
              @update:value="updateAppearance"
            />
            <small>「跟随宿主」会实时同步宿主的明暗主题与中英文语言；「固定经典暗色」始终使用原版深色主题。</small>
          </label>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped src="./SettingsView.css"></style>
