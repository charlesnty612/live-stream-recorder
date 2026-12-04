<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { NButton, NCheckbox, NInput, NSwitch, NTag, useMessage } from 'naive-ui'
import {
  getStatus as fetchStatus,
  installCert,
  listStreams as fetchStreams,
  recordStream,
  start as startCapture,
  stop as stopCapture,
  uninstallCert,
  type CaptureRecordResult,
  type CapturedStream,
  type CaptureStatus,
} from '@/api/wechat-capture'
import { formatDateTime, relativeTime } from '@/lib/format'

const emit = defineEmits<{
  (e: 'recorded', result: CaptureRecordResult): void
}>()

const message = useMessage()

const status = ref<CaptureStatus | null>(null)
const streams = ref<CapturedStream[]>([])
const available = ref(false)
const loadingStatus = ref(false)
const starting = ref(false)
const stopping = ref(false)
const refreshing = ref(false)
const installingCert = ref(false)
const uninstallingCert = ref(false)
const recordingId = ref<string | null>(null)
const showCompliance = ref(false)
const consented = ref(false)

const remarks = ref<Record<string, string>>({})
const editedIds = new Set<string>()

let pollTimer: number | undefined
let fetchingStreams = false

const certLabel = computed(() => (status.value?.cert_installed ? '已安装' : '未安装'))
const running = computed(() => Boolean(status.value?.proxy_running))
const proxyAddress = computed(() =>
  status.value?.proxy_port ? `127.0.0.1:${status.value.proxy_port}` : ''
)
const hasStreams = computed(() => streams.value.length > 0)

function errText(err: unknown): string {
  return err instanceof Error ? err.message : '操作失败'
}

function remarkOf(stream: CapturedStream): string {
  const saved = remarks.value[stream.id]
  if (saved !== undefined) return saved
  return [stream.author, stream.title].filter(Boolean).join(' / ')
}

function onRemarkInput(stream: CapturedStream, value: string) {
  remarks.value[stream.id] = value
  editedIds.add(stream.id)
}

function startPolling() {
  if (pollTimer !== undefined) return
  pollTimer = window.setInterval(() => {
    if (document.visibilityState !== 'visible') return
    if (!status.value?.proxy_running) return
    void refreshStreams()
  }, 3000)
}

function stopPolling() {
  if (pollTimer === undefined) return
  window.clearInterval(pollTimer)
  pollTimer = undefined
}

async function refreshStatus(silent = false) {
  loadingStatus.value = true
  try {
    const next = await fetchStatus()
    status.value = next
    available.value = Boolean(next?.available)
    if (available.value) startPolling()
    else stopPolling()
  } catch (err) {
    if (!silent) message.error(errText(err))
  } finally {
    loadingStatus.value = false
  }
}

async function refreshStreams(manual = false) {
  if (fetchingStreams) return
  fetchingStreams = true
  if (manual) refreshing.value = true
  try {
    const list = await fetchStreams()
    streams.value = Array.isArray(list) ? list : []
  } catch (err) {
    if (manual) message.error(errText(err))
  } finally {
    fetchingStreams = false
    if (manual) refreshing.value = false
  }
}

function onVisibilityChange() {
  if (document.visibilityState !== 'visible') return
  void refreshStatus(true)
  if (status.value?.proxy_running) void refreshStreams()
}

function onSwitchUpdate(value: boolean) {
  if (!value) {
    void doStop()
    return
  }
  // 首次开启先用面板内的勾选框做合规确认，不用一闪而过的 message。
  if (!consented.value) {
    showCompliance.value = true
    return
  }
  void doStart()
}

async function doStart() {
  starting.value = true
  try {
    if (!status.value?.cert_installed) {
      status.value = await installCert()
    }
    const next = await startCapture()
    status.value = next
    available.value = Boolean(next?.available)
    showCompliance.value = false
    message.success('嗅探已启动，打开视频号直播间播放后即可看到捕获的流')
    await refreshStreams()
  } catch (err) {
    message.error(errText(err))
  } finally {
    starting.value = false
  }
}

async function doStop() {
  stopping.value = true
  try {
    status.value = await stopCapture()
    streams.value = []
    message.success('已停止嗅探，系统代理已还原')
  } catch (err) {
    message.error(errText(err))
  } finally {
    stopping.value = false
  }
}

async function doUninstallCert() {
  uninstallingCert.value = true
  try {
    status.value = await uninstallCert()
    message.success('临时根证书已卸载')
  } catch (err) {
    message.error(errText(err))
  } finally {
    uninstallingCert.value = false
  }
}

async function onRecord(stream: CapturedStream) {
  recordingId.value = stream.id
  try {
    // 未改备注时严格只传 stream_id；用户编辑过才把备注作为 name 带给后端。
    const payload = editedIds.has(stream.id)
      ? { stream_id: stream.id, name: remarks.value[stream.id]?.trim() || null }
      : { stream_id: stream.id }
    const result = await recordStream(payload)
    emit('recorded', result)
    message.success('已加入监控，正在检测开播')
  } catch (err) {
    message.error(errText(err))
  } finally {
    recordingId.value = null
  }
}

onMounted(() => {
  document.addEventListener('visibilitychange', onVisibilityChange)
  void refreshStatus()
})

onBeforeUnmount(() => {
  stopPolling()
  document.removeEventListener('visibilitychange', onVisibilityChange)
})
</script>

<template>
  <div class="capture-panel">
    <div class="status-bar">
      <div class="status-left">
        <div class="status-row">
          <span class="status-label">证书状态</span>
          <n-tag
            size="small"
            round
            :bordered="false"
            :type="status?.cert_installed ? 'success' : 'warning'"
          >
            {{ certLabel }}
          </n-tag>
          <n-button
            v-if="status?.cert_installed"
            quaternary
            size="tiny"
            :loading="uninstallingCert"
            @click="doUninstallCert"
          >
            卸载证书
          </n-button>
        </div>
        <div class="status-row">
          <span class="status-label">自动嗅探</span>
          <n-switch
            size="small"
            :value="running"
            :loading="starting || stopping || loadingStatus"
            :disabled="!available"
            @update:value="onSwitchUpdate"
          />
          <span v-if="running && proxyAddress" class="proxy mono">{{ proxyAddress }}</span>
          <span v-else class="status-hint">{{ available ? '未运行' : '仅桌面端可用' }}</span>
        </div>
      </div>
      <n-button
        v-if="running"
        type="error"
        secondary
        size="small"
        :loading="stopping"
        @click="doStop"
      >
        停止并还原网络
      </n-button>
    </div>

    <div v-if="status?.last_error" class="last-error">{{ status.last_error }}</div>

    <div v-if="showCompliance" class="compliance">
      <div class="compliance-title">开启自动嗅探前请确认</div>
      <ol class="compliance-list">
        <li>仅用于录制本人或已获授权的内容</li>
        <li>会在本机安装临时自签根证书</li>
        <li>仅解密视频号相关域名，其余流量透传，关闭即自动还原系统代理</li>
      </ol>
      <n-checkbox v-model:checked="consented" size="small">我已阅读并确认以上说明</n-checkbox>
      <div class="compliance-actions">
        <n-button size="small" quaternary :disabled="starting" @click="showCompliance = false">
          取消
        </n-button>
        <n-button
          size="small"
          type="primary"
          :disabled="!consented"
          :loading="starting"
          @click="doStart"
        >
          确认并启动
        </n-button>
      </div>
    </div>

    <div class="list-bar">
      <span class="list-title">捕获到的流</span>
      <n-button size="tiny" quaternary :loading="refreshing" @click="refreshStreams(true)">
        刷新
      </n-button>
    </div>

    <div v-if="!hasStreams" class="empty">
      进入视频号直播间并播放后回到本页，捕获到的流会出现在这里
    </div>
    <div v-else class="stream-list">
      <div v-for="stream in streams" :key="stream.id" class="stream-item">
        <div class="stream-head">
          <span class="time" :title="formatDateTime(stream.captured_at)">
            {{ relativeTime(stream.captured_at) }}
          </span>
          <n-tag
            size="small"
            round
            :bordered="false"
            :type="stream.protocol === 'flv' ? 'success' : 'info'"
          >
            {{ stream.protocol.toUpperCase() }}
          </n-tag>
          <n-tag v-if="stream.quality_hint" size="small" :bordered="false">
            {{ stream.quality_hint }}
          </n-tag>
          <span class="host" :title="stream.host">{{ stream.host }}</span>
          <n-button
            size="small"
            type="primary"
            secondary
            :loading="recordingId === stream.id"
            @click="onRecord(stream)"
          >
            一键录制
          </n-button>
        </div>
        <div class="remark-row">
          <n-input
            size="small"
            :value="remarkOf(stream)"
            placeholder="备注（主播 / 标题）"
            clearable
            @update:value="(v: string) => onRemarkInput(stream, v)"
          />
        </div>
        <div class="url mono">{{ stream.url_preview }}</div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.capture-panel {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.status-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 14px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: rgba(15, 23, 32, 0.6);
}

.status-left {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.status-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.status-label {
  min-width: 52px;
  font-size: 11px;
  color: var(--muted);
}

.proxy {
  font-size: 12px;
  color: var(--accent);
}

.status-hint {
  font-size: 11px;
  color: var(--muted-2);
}

.last-error {
  padding: 8px 12px;
  border: 1px solid rgba(248, 113, 113, 0.28);
  border-radius: 10px;
  background: rgba(248, 113, 113, 0.06);
  color: #fca5a5;
  font-size: 11.5px;
  word-break: break-all;
}

.compliance {
  padding: 14px;
  border: 1px solid var(--line-strong);
  border-radius: 12px;
  background: rgba(20, 32, 43, 0.55);
}

.compliance-title {
  margin-bottom: 8px;
  font-size: 13px;
  font-weight: 650;
}

.compliance-list {
  margin: 0 0 10px;
  padding-left: 20px;
  font-size: 11.5px;
  line-height: 1.8;
  color: var(--muted);
}

.compliance-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  margin-top: 12px;
}

.list-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.list-title {
  font-size: 12px;
  font-weight: 650;
}

.empty {
  padding: 28px 18px;
  text-align: center;
  font-size: 11.5px;
  line-height: 1.7;
  color: var(--muted);
  border: 1px dashed var(--line-strong);
  border-radius: 12px;
}

.stream-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
  max-height: 340px;
  overflow-y: auto;
}

.stream-item {
  padding: 12px 14px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: rgba(15, 23, 32, 0.6);
}

.stream-head {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.time {
  font-size: 11px;
  color: var(--muted-2);
}

.host {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11px;
  color: var(--muted);
}

.remark-row {
  margin-top: 10px;
}

.url {
  margin-top: 8px;
  font-family: var(--mono);
  font-size: 11px;
  color: var(--muted-2);
  word-break: break-all;
}
</style>
