<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import {
  NButton,
  NForm,
  NFormItem,
  NIcon,
  NInput,
  NInputNumber,
  NModal,
  NSelect,
  NSwitch,
  NTag,
  useDialog,
  useMessage,
} from 'naive-ui'
import {
  AddOutline,
  CloseOutline,
  DocumentTextOutline,
  GitCompareOutline,
  PlayForwardOutline,
  RefreshOutline,
  TrashOutline,
} from '@vicons/ionicons5'
import type { LiveStreamer } from '@/api/types'
import { listStreamers } from '@/api/streamers'
import {
  createRelay,
  deleteRelay,
  getRelayLog,
  listRelays,
  restartRelay,
  updateRelay,
  type AudioMode,
  type RelayInput,
  type RelayStats,
  type RelayTask,
  type SourceMode,
  type TranscodeOptions,
  type VideoMode,
} from '@/api/relay'
import { formatBytes, formatDuration, relativeTime } from '@/lib/format'
import {
  MAX_TARGETS,
  TRANSCODE_BOUNDS,
  platforms,
  sourceModeOptions,
  videoModeOptions,
  audioModeOptions,
  heightOptions,
  fpsOptions,
} from '@/config/relay-options'

const message = useMessage()
const dialog = useDialog()

/** 弹窗里的一行目标地址。`index` 是后端给的原序号，新增行为 undefined。 */
interface TargetDraft {
  index?: number
  url: string
  enabled: boolean
}

const tasks = ref<RelayTask[]>([])
const streamers = ref<LiveStreamer[]>([])
const loading = ref(false)
const showModal = ref(false)
const saving = ref(false)
const editing = ref<RelayTask | null>(null)
const restartingId = ref<number | null>(null)

const showLog = ref(false)
const logLoading = ref(false)
const logText = ref('')
const logName = ref('')
const logTaskId = ref<number | null>(null)

const form = reactive({
  streamer_id: null as number | null,
  name: '',
  enabled: true,
  platform: 'video',
  source_mode: 'follow_recording' as SourceMode,
  video_mode: 'copy' as VideoMode,
  audio_mode: 'inherit' as AudioMode,
  transcode: {
    height: 1080,
    bitrate_kbps: 4500,
    fps: 30,
  },
  targets: [] as TargetDraft[],
})

const platformHint = computed(
  () => platforms.find((item) => item.value === form.platform)?.hint ?? '',
)
/** 带原 index 的行留空表示保留原地址；新增行仍用平台示例地址做占位。 */
function targetPlaceholder(row: TargetDraft) {
  if (row.index !== undefined) return '留空表示不修改原地址'
  return platforms.find((item) => item.value === form.platform)?.placeholder ?? ''
}
const sourceModeHint = computed(
  () => sourceModeOptions.find((item) => item.value === form.source_mode)?.hint ?? '',
)
const videoModeHint = computed(
  () => videoModeOptions.find((item) => item.value === form.video_mode)?.hint ?? '',
)
const audioModeHint = computed(
  () => audioModeOptions.find((item) => item.value === form.audio_mode)?.hint ?? '',
)
const streamerOptions = computed(() =>
  streamers.value.map((item) => ({
    label: item.remark || item.url,
    value: item.id,
  })),
)

const stateMeta: Record<string, { label: string; type: 'success' | 'warning' | 'error' | 'default' | 'info' }> = {
  relaying: { label: '转播中', type: 'success' },
  waiting: { label: '等待开播', type: 'default' },
  retrying: { label: '重试中', type: 'warning' },
  error: { label: '转播失败', type: 'error' },
  disabled: { label: '已停用', type: 'default' },
}

function metaOf(state: string) {
  return stateMeta[state] ?? { label: state, type: 'default' as const }
}

function sourceModeLabel(mode: SourceMode) {
  return sourceModeOptions.find((item) => item.value === mode)?.label ?? mode
}

function videoModeLabel(mode: VideoMode) {
  return videoModeOptions.find((item) => item.value === mode)?.label ?? mode
}

let loadInFlight = false
let unmounted = false
/// BUG-42：在途期间被写操作要求刷新时置位，finally 里补发一次。
let pendingRefresh = false

async function load(silent = false) {
  // 慢请求下的在途守卫，避免并发轮询乱序覆盖；卸载后不再发请求。
  if (unmounted) return
  if (loadInFlight) {
    // BUG-42：写操作后的主动刷新不能因为轮询在途就丢掉，否则界面要等下一轮
    // 轮询（5 秒）才更新。记待刷新标记，由在途那次的 finally 补发。
    if (!silent) pendingRefresh = true
    return
  }
  loadInFlight = true
  if (!silent) loading.value = true
  try {
    tasks.value = await listRelays()
  } catch (error) {
    if (!silent) message.error(error instanceof Error ? error.message : '读取转播任务失败')
  } finally {
    loadInFlight = false
    loading.value = false
    // BUG-42：在途期间被丢弃的写后刷新，在这里补发一次最新拉取。
    if (pendingRefresh && !unmounted) {
      pendingRefresh = false
      void load(true)
    }
  }
}

async function loadStreamers() {
  try {
    streamers.value = await listStreamers()
  } catch {
    streamers.value = []
  }
}

function defaultTranscode() {
  return { height: 1080, bitrate_kbps: 4500, fps: 30 }
}

/** 校验转码区间并回读数值；越界时提示而不是静默改写。UI 控件本身仍是固定选项。 */
function readTranscode(): TranscodeOptions | null {
  const height = Number(form.transcode.height)
  const bitrate = Number(form.transcode.bitrate_kbps)
  const fps = Number(form.transcode.fps)
  const ranges = [
    { label: '分辨率', value: height, ...TRANSCODE_BOUNDS.height, unit: '' },
    { label: '码率', value: bitrate, ...TRANSCODE_BOUNDS.bitrate_kbps, unit: ' kbps' },
    { label: '帧率', value: fps, ...TRANSCODE_BOUNDS.fps, unit: '' },
  ]
  for (const item of ranges) {
    if (!Number.isFinite(item.value) || item.value < item.min || item.value > item.max) {
      message.warning(`${item.label}需在 ${item.min} - ${item.max}${item.unit} 之间`)
      return null
    }
  }
  return { height, bitrate_kbps: bitrate, fps }
}

function openAdd() {
  editing.value = null
  Object.assign(form, {
    streamer_id: null,
    name: '',
    enabled: true,
    platform: 'video',
    source_mode: 'follow_recording' as SourceMode,
    video_mode: 'copy' as VideoMode,
    audio_mode: 'inherit' as AudioMode,
    transcode: defaultTranscode(),
    targets: [{ url: '', enabled: true }] as TargetDraft[],
  })
  showModal.value = true
}

function openEdit(task: RelayTask) {
  editing.value = task
  Object.assign(form, {
    streamer_id: task.streamer_id,
    name: task.name,
    enabled: task.enabled,
    platform: 'custom',
    source_mode: task.source_mode,
    video_mode: task.video_mode,
    audio_mode: task.audio_mode,
    transcode: {
      height: task.transcode.height,
      bitrate_kbps: task.transcode.bitrate_kbps,
      fps: task.transcode.fps,
    },
    // 地址不回显：留空表示沿用该路原地址，靠 index 定位而不是位置
    targets: task.targets.map((target) => ({
      index: target.index,
      url: '',
      enabled: target.enabled,
    })),
  })
  showModal.value = true
}

function addTarget() {
  if (form.targets.length >= MAX_TARGETS) {
    message.warning(`最多 ${MAX_TARGETS} 路目标`)
    return
  }
  form.targets.push({ url: '', enabled: true })
}

function removeTarget(index: number) {
  if (form.targets.length <= 1) return
  form.targets.splice(index, 1)
}

async function submit() {
  const streamerId = form.streamer_id
  if (!streamerId) {
    message.warning('请选择源直播间')
    return
  }
  if (!form.targets.length) {
    message.warning('至少保留一路推流地址')
    return
  }
  if (form.targets.length > MAX_TARGETS) {
    message.warning(`最多 ${MAX_TARGETS} 路目标`)
    return
  }
  const transcode = readTranscode()
  if (!transcode) return
  for (const row of form.targets) {
    const url = row.url.trim()
    if (!url) {
      // 只有带原 index 的行留空才表示保留原地址；新增行必须填地址
      if (row.index !== undefined) continue
      message.warning('请填写推流地址')
      return
    }
    if (!/^rtmps?:\/\//i.test(url)) {
      message.warning('推流地址需以 rtmp:// 或 rtmps:// 开头')
      return
    }
  }

  const payload: RelayInput = {
    name: form.name.trim(),
    streamer_id: streamerId,
    targets: form.targets.map((row) => ({
      index: row.index,
      url: row.url.trim(),
      enabled: row.enabled,
    })),
    source_mode: form.source_mode,
    video_mode: form.video_mode,
    audio_mode: form.audio_mode,
    transcode,
    enabled: form.enabled,
  }

  saving.value = true
  try {
    if (editing.value) {
      await updateRelay(editing.value.id, payload)
      message.success('转播任务已更新')
    } else {
      await createRelay(payload)
      message.success('转播任务已添加，开播后自动推送')
    }
    showModal.value = false
    await load(true)
  } catch (error) {
    message.error(error instanceof Error ? error.message : '保存失败')
  } finally {
    saving.value = false
  }
}

/** 启停开关：其余字段原样带回；带 index 的空地址表示保留对应原地址。 */
// BUG-43：启停按钮连点会发出两次相反方向的更新，状态回弹。按 id 防重入。
const toggling = ref<Set<number>>(new Set())

async function toggle(task: RelayTask) {
  if (toggling.value.has(task.id)) return
  toggling.value.add(task.id)
  try {
    await updateRelay(task.id, {
      name: task.name,
      streamer_id: task.streamer_id,
      targets: task.targets.map((target) => ({
        index: target.index,
        url: '',
        enabled: target.enabled,
      })),
      source_mode: task.source_mode,
      video_mode: task.video_mode,
      audio_mode: task.audio_mode,
      transcode: task.transcode,
      enabled: !task.enabled,
    })
    await load(true)
  } catch (error) {
    message.error(error instanceof Error ? error.message : '操作失败')
  } finally {
    toggling.value.delete(task.id)
  }
}

async function restart(task: RelayTask) {
  restartingId.value = task.id
  try {
    await restartRelay(task.id)
    message.success('已重启转播')
    await load(true)
  } catch (error) {
    message.error(error instanceof Error ? error.message : '重启失败')
  } finally {
    restartingId.value = null
  }
}

function remove(task: RelayTask) {
  dialog.warning({
    title: '删除转播任务',
    content: `确定删除「${task.name}」？正在转播的推送会立即停止，录像不受影响。`,
    positiveText: '删除',
    negativeText: '取消',
    positiveButtonProps: { type: 'error' },
    onPositiveClick: async () => {
      try {
        await deleteRelay(task.id)
        message.success('已删除')
        await load(true)
      } catch (error) {
        message.error(error instanceof Error ? error.message : '删除失败')
      }
    },
  })
}

async function loadLog(id: number) {
  logLoading.value = true
  try {
    logText.value = await getRelayLog(id)
  } catch (error) {
    logText.value = error instanceof Error ? error.message : '读取日志失败'
  } finally {
    logLoading.value = false
  }
}

function openLog(task: RelayTask) {
  logName.value = task.name
  logTaskId.value = task.id
  showLog.value = true
  void loadLog(task.id)
}

function refreshLog() {
  if (logTaskId.value === null) return
  void loadLog(logTaskId.value)
}

/** 已推时长：优先用统计里的运行时长，回退到状态里的 since。 */
function pushedText(task: RelayTask) {
  const uptime = task.stats?.uptime_ms ?? 0
  const ms = uptime > 0 ? uptime : task.since ? Date.now() - task.since : 0
  if (ms <= 0) return ''
  return `已推 ${formatDuration(ms)}`
}

/** 统计全为 0 或缺失时不渲染，避免出现 0.0 Mbps 这种没有信息量的行。 */
function hasStats(stats: RelayStats | null | undefined): stats is RelayStats {
  if (!stats) return false
  return (
    stats.uptime_ms > 0 ||
    stats.bytes > 0 ||
    stats.kbps > 0 ||
    stats.drop_frames > 0 ||
    stats.speed > 0
  )
}

/** 只拼有值的段，码率为 0 时不输出「0.0 Mbps」；没有任何有效段时返回空。 */
function statsParts(stats: RelayStats, withSpeed: boolean) {
  const parts: string[] = []
  if (stats.kbps > 0) parts.push(`码率 ${(stats.kbps / 1000).toFixed(1)} Mbps`)
  if (stats.bytes > 0) parts.push(`已推 ${formatBytes(stats.bytes)}`)
  if (stats.drop_frames > 0) parts.push(`丢帧 ${stats.drop_frames}`)
  else if (parts.length) parts.push('丢帧 0')
  if (withSpeed && stats.speed > 0) parts.push(`速度 ${stats.speed.toFixed(2)}x`)
  return parts
}

/** 任务级汇总：后端给的是所有目标的合计。 */
function taskStatsText(stats: RelayStats | null) {
  if (!hasStats(stats)) return ''
  return statsParts(stats, true).join(' · ')
}

/** 单路统计：这一路推流进程自己的数据。 */
function targetStatsText(stats: RelayStats) {
  if (!hasStats(stats)) return ''
  return statsParts(stats, false).join(' · ')
}

let timer: number | undefined
function onVisibility() {
  if (document.visibilityState === 'visible') load(true)
}

onMounted(async () => {
  await Promise.all([load(), loadStreamers()])
  // BUG-40：首屏请求返回前可能已被卸载；此时再注册定时器/监听器会永久泄漏。
  if (unmounted) return
  timer = window.setInterval(() => {
    if (document.visibilityState === 'visible') load(true)
  }, 5_000)
  document.addEventListener('visibilitychange', onVisibility)
})

onBeforeUnmount(() => {
  unmounted = true
  if (timer) window.clearInterval(timer)
  document.removeEventListener('visibilitychange', onVisibility)
})
</script>

<template>
  <div class="page">
    <div class="page-head">
      <div>
        <h1 class="page-title">直播转播</h1>
        <p class="page-sub">每个目标一个独立推流进程，各自拉源、各自重连；任一路失败不影响其他路</p>
      </div>
      <div class="toolbar">
        <n-button quaternary circle :loading="loading" aria-label="刷新" @click="load()">
          <template #icon><n-icon><RefreshOutline /></n-icon></template>
        </n-button>
        <n-button type="primary" @click="openAdd">
          <template #icon><n-icon><AddOutline /></n-icon></template>
          添加转播
        </n-button>
      </div>
    </div>

    <div class="notice">
      <n-icon :size="16"><GitCompareOutline /></n-icon>
      <span>
        转播是「拉流 → 转发，不修改画面」：每个目标一个独立推流进程，各自拉源、各自重连；任一路失败不影响其他路。只转播本人或已授权内容；推流地址含密钥，请勿外传。
      </span>
    </div>

    <div v-if="tasks.length" class="relay-list">
      <article
        v-for="task in tasks"
        :key="task.id"
        class="relay-card"
        :class="{ active: task.state === 'relaying' }"
      >
        <div class="relay-main">
          <div class="relay-title-row">
            <span class="relay-title">{{ task.name }}</span>
            <n-tag size="small" round :bordered="false" :type="metaOf(task.state).type">
              {{ metaOf(task.state).label }}
            </n-tag>
            <span v-if="pushedText(task)" class="relay-since mono">{{ pushedText(task) }}</span>
          </div>

          <div v-if="taskStatsText(task.stats)" class="relay-stats mono">
            <span class="stats-label">汇总</span>
            {{ taskStatsText(task.stats) }}
          </div>

          <div class="relay-meta">
            <span class="relay-from">来源：{{ task.streamer_name }}</span>
            <n-tag size="tiny" round :bordered="false" type="info">
              {{ sourceModeLabel(task.source_mode) }}
            </n-tag>
            <n-tag size="tiny" round :bordered="false">
              {{ videoModeLabel(task.video_mode) }}
            </n-tag>
            <span class="relay-created">创建于 {{ relativeTime(task.created_at) }}</span>
          </div>

          <ul class="target-list">
            <li v-for="target in task.targets" :key="target.index" class="target-row">
              <span class="target-host mono" :title="target.host">→ {{ target.host }}</span>
              <n-tag size="tiny" round :bordered="false" :type="metaOf(target.state).type">
                {{ metaOf(target.state).label }}
              </n-tag>
              <span v-if="target.message" class="target-message">{{ target.message }}</span>
              <span v-if="targetStatsText(target.stats)" class="target-stats mono">
                {{ targetStatsText(target.stats) }}
              </span>
            </li>
            <li v-if="!task.targets.length" class="target-row target-empty">没有目标地址</li>
          </ul>

          <div v-if="task.message" class="relay-message">{{ task.message }}</div>
        </div>

        <div class="relay-actions">
          <n-switch :value="task.enabled" size="small" @update:value="toggle(task)">
            <template #checked>启用</template>
            <template #unchecked>停用</template>
          </n-switch>
          <n-button size="small" quaternary @click="openEdit(task)">编辑</n-button>
          <n-button size="small" quaternary @click="openLog(task)">
            <template #icon><n-icon><DocumentTextOutline /></n-icon></template>
            日志
          </n-button>
          <n-button
            size="small"
            quaternary
            :loading="restartingId === task.id"
            @click="restart(task)"
          >
            <template #icon><n-icon><PlayForwardOutline /></n-icon></template>
            重启
          </n-button>
          <n-button size="small" quaternary type="error" @click="remove(task)">
            <template #icon><n-icon><TrashOutline /></n-icon></template>
            删除
          </n-button>
        </div>
      </article>
    </div>

    <div v-else class="empty">
      <div class="empty-title">还没有转播任务</div>
      <div class="empty-sub">
        先在「直播监控」添加直播间，再创建转播；「独立拉流」不需要录制。每个目标一个独立推流进程，各自拉源、各自重连；任一路失败不影响其他路。
      </div>
      <n-button type="primary" @click="openAdd">添加转播</n-button>
    </div>

    <n-modal
      v-model:show="showModal"
      preset="card"
      :style="{ width: '680px', maxWidth: '92vw' }"
      :bordered="false"
      :mask-closable="!saving"
    >
      <template #header>
        <div>
          <div class="modal-title">{{ editing ? '编辑转播任务' : '添加转播任务' }}</div>
          <div class="modal-sub">每个目标一个独立推流进程，各自拉源、各自重连；任一路失败不影响其他路</div>
        </div>
      </template>

      <n-form label-placement="top">
        <n-form-item label="源直播间">
          <n-select
            v-model:value="form.streamer_id"
            :options="streamerOptions"
            filterable
            placeholder="选择一个已在监控的直播间"
          />
        </n-form-item>

        <n-form-item label="源方式">
          <n-select
            v-model:value="form.source_mode"
            :options="sourceModeOptions.map(({ value, label }) => ({ value, label }))"
          />
          <template #feedback>
            <span class="hint">{{ sourceModeHint }}</span>
          </template>
        </n-form-item>

        <n-form-item label="目标平台">
          <n-select
            v-model:value="form.platform"
            :options="platforms.map(({ value, label }) => ({ value, label }))"
          />
          <template #feedback>
            <span class="hint">{{ platformHint }}</span>
          </template>
        </n-form-item>

        <n-form-item label="推流地址（含推流码）">
          <div class="target-editor">
            <div v-for="(row, index) in form.targets" :key="index" class="target-edit-row">
              <n-input
                v-model:value="row.url"
                :placeholder="targetPlaceholder(row)"
                class="target-input"
                clearable
              />
              <n-switch v-model:value="row.enabled" size="small">
                <template #checked>推送</template>
                <template #unchecked>停推</template>
              </n-switch>
              <n-button
                size="small"
                quaternary
                circle
                aria-label="删除这一路"
                :disabled="form.targets.length <= 1"
                @click="removeTarget(index)"
              >
                <template #icon><n-icon><CloseOutline /></n-icon></template>
              </n-button>
            </div>
            <n-button
              size="small"
              dashed
              :disabled="form.targets.length >= MAX_TARGETS"
              @click="addTarget"
            >
              <template #icon><n-icon><AddOutline /></n-icon></template>
              添加一路目标
            </n-button>
            <span v-if="form.targets.length >= MAX_TARGETS" class="hint target-limit">
              最多 {{ MAX_TARGETS }} 路目标
            </span>
          </div>
          <template #feedback>
            <span class="hint">整段粘贴；保存后界面只显示到 app 名，密钥会隐去；最多 {{ MAX_TARGETS }} 路</span>
          </template>
        </n-form-item>

        <n-form-item label="视频方式">
          <n-select
            v-model:value="form.video_mode"
            :options="videoModeOptions.map(({ value, label }) => ({ value, label }))"
          />
          <template #feedback>
            <span class="hint">{{ videoModeHint }}</span>
          </template>
        </n-form-item>

        <n-form-item v-if="form.video_mode === 'transcode'" label="转码参数">
          <div class="transcode-grid">
            <div class="transcode-cell">
              <span class="transcode-label">分辨率</span>
              <n-select v-model:value="form.transcode.height" :options="heightOptions" />
            </div>
            <div class="transcode-cell">
              <span class="transcode-label">码率（kbps）</span>
              <n-input-number
                v-model:value="form.transcode.bitrate_kbps"
                :min="1000"
                :max="12000"
                :step="500"
              />
            </div>
            <div class="transcode-cell">
              <span class="transcode-label">帧率</span>
              <n-select v-model:value="form.transcode.fps" :options="fpsOptions" />
            </div>
          </div>
        </n-form-item>

        <n-form-item label="音频方式">
          <n-select
            v-model:value="form.audio_mode"
            :options="audioModeOptions.map(({ value, label }) => ({ value, label }))"
          />
          <template #feedback>
            <span class="hint">{{ audioModeHint }}</span>
          </template>
        </n-form-item>

        <n-form-item label="任务名称">
          <n-input v-model:value="form.name" placeholder="可选，例如：视频号同步" clearable />
        </n-form-item>

        <n-form-item label="启用">
          <n-switch v-model:value="form.enabled" />
        </n-form-item>
      </n-form>

      <template #footer>
        <div class="modal-foot">
          <n-button quaternary :disabled="saving" @click="showModal = false">取消</n-button>
          <n-button type="primary" :loading="saving" @click="submit">
            {{ editing ? '保存修改' : '开始转播' }}
          </n-button>
        </div>
      </template>
    </n-modal>

    <n-modal
      v-model:show="showLog"
      preset="card"
      :style="{ width: '760px', maxWidth: '92vw' }"
      :bordered="false"
    >
      <template #header>
        <div class="log-head">
          <div>
            <div class="modal-title">转播日志</div>
            <div class="modal-sub">{{ logName }}</div>
          </div>
          <n-button size="small" quaternary :loading="logLoading" @click="refreshLog">
            <template #icon><n-icon><RefreshOutline /></n-icon></template>
            刷新
          </n-button>
        </div>
      </template>

      <pre class="log-view">{{ logText || '暂无日志' }}</pre>
    </n-modal>
  </div>
</template>

<style scoped src="./RelayView.css"></style>
