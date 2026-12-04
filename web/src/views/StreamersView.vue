<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  NButton,
  NIcon,
  NInput,
  NSelect,
  NSpin,
  useDialog,
  useMessage,
} from 'naive-ui'
import {
  AddOutline,
  AlertCircleOutline,
  CloudUploadOutline,
  PulseOutline,
  RefreshOutline,
  SearchOutline,
  VideocamOutline,
} from '@vicons/ionicons5'
import StatTile from '@/components/StatTile.vue'
import StreamerCard from '@/components/StreamerCard.vue'
import AddStreamerModal from '@/components/AddStreamerModal.vue'
import EmptyState from '@/components/EmptyState.vue'
import {
  deleteStreamer,
  getOverview,
  listStreamers,
  togglePause,
} from '@/api/streamers'
import type { LiveStreamer, Overview } from '@/api/types'

const message = useMessage()
const dialog = useDialog()

const streamers = ref<LiveStreamer[]>([])
const overview = ref<Overview | null>(null)
const loading = ref(true)
const refreshing = ref(false)
const compactMode = ref(false)
const error = ref('')
const keyword = ref('')
const statusFilter = ref<'all' | 'live' | 'failed' | 'paused' | 'idle'>('all')

const showModal = ref(false)
const editing = ref<LiveStreamer | null>(null)

let timer: number | undefined

const counts = computed(() => {
  const list = streamers.value
  return {
    total: list.length,
    live: list.filter((s) => s.status === 'Working').length,
    pending: list.filter((s) => s.status === 'Pending').length,
    paused: list.filter((s) => s.status === 'Pause' || s.status === 'StreamExpired').length,
    // 查询失败：这一轮没查到开播状态（既不是未开播也不是录制中）
    probeFailed: list.filter((s) => s.status === 'ProbeFailed').length,
  }
})

const filtered = computed(() => {
  const kw = keyword.value.trim().toLowerCase()
  return streamers.value
    .filter((s) => {
      if (statusFilter.value === 'live' && s.status !== 'Working') return false
      if (statusFilter.value === 'paused' && s.status !== 'Pause' && s.status !== 'StreamExpired')
        return false
      if (statusFilter.value === 'failed' && s.status !== 'ProbeFailed') return false
      if (
        statusFilter.value === 'idle' &&
        (s.status === 'Working' ||
          s.status === 'Pause' ||
          s.status === 'StreamExpired' ||
          s.status === 'ProbeFailed')
      )
        return false
      if (!kw) return true
      return (
        s.remark.toLowerCase().includes(kw) ||
        s.url.toLowerCase().includes(kw) ||
        (s.live_streamer_name ?? '').toLowerCase().includes(kw)
      )
    })
    .sort((a, b) => {
      // 录制中 → 检测中 → 查询失败 → 其它（未开播/暂停等）
      const rank = (s: LiveStreamer) =>
        s.status === 'Working'
          ? 0
          : s.status === 'Pending'
            ? 1
            : s.status === 'ProbeFailed'
              ? 2
              : 3
      return rank(a) - rank(b) || b.id - a.id
    })
})

function updateViewport() {
  compactMode.value = window.innerWidth < 640
}

let loadInFlight = false
let unmounted = false

async function load(silent = false) {
  // 慢请求下的在途守卫，避免并发轮询乱序覆盖；卸载后不再发请求。
  if (unmounted || loadInFlight) return
  loadInFlight = true
  if (!silent) loading.value = streamers.value.length === 0
  else refreshing.value = true
  try {
    const [list, ov] = await Promise.all([listStreamers(), getOverview().catch(() => null)])
    streamers.value = list
    if (ov) overview.value = ov
    error.value = ''
  } catch (e) {
    error.value = e instanceof Error ? e.message : '加载失败'
  } finally {
    loadInFlight = false
    loading.value = false
    refreshing.value = false
  }
}

function setFilter(value: string) {
  statusFilter.value = value as typeof statusFilter.value
}

function openAdd() {
  editing.value = null
  showModal.value = true
}

function openEdit(streamer: LiveStreamer) {
  editing.value = streamer
  showModal.value = true
}

async function onToggle(streamer: LiveStreamer) {
  try {
    await togglePause(streamer.id)
    const resuming = streamer.status === 'Pause' || streamer.status === 'StreamExpired'
    message.success(resuming ? '已恢复监控' : '已暂停监控')
    await load(true)
  } catch (e) {
    message.error(e instanceof Error ? e.message : '操作失败')
  }
}

function onDelete(streamer: LiveStreamer) {
  dialog.warning({
    title: '删除直播间',
    content: `确定删除「${streamer.remark || streamer.url}」？已录制的文件不会被删除。`,
    positiveText: '删除',
    negativeText: '取消',
    positiveButtonProps: { type: 'error' },
    onPositiveClick: async () => {
      try {
        await deleteStreamer(streamer.id)
        message.success('已删除')
        await load(true)
      } catch (e) {
        message.error(e instanceof Error ? e.message : '删除失败')
      }
    },
  })
}

function onVisibility() {
  if (document.visibilityState === 'visible') load(true)
}

onMounted(async () => {
  updateViewport()
  window.addEventListener('resize', updateViewport)
  await load()
  timer = window.setInterval(() => {
    if (document.visibilityState === 'visible') load(true)
  }, 10_000)
  document.addEventListener('visibilitychange', onVisibility)
})

onBeforeUnmount(() => {
  unmounted = true
  if (timer) window.clearInterval(timer)
  document.removeEventListener('visibilitychange', onVisibility)
  window.removeEventListener('resize', updateViewport)
})

const filterOptions = [
  { label: '全部', value: 'all' },
  { label: '录制中', value: 'live' },
  { label: '查询失败', value: 'failed' },
  { label: '已暂停', value: 'paused' },
  { label: '未开播', value: 'idle' },
]
</script>

<template>
  <div class="page">
    <div class="page-head">
      <div>
        <h1 class="page-title">直播监控</h1>
        <p class="page-sub">
          添加直播间后自动检测开播并录制，下播自动收尾
          <span v-if="overview?.version" class="mono version">· 服务 v{{ overview.version }}</span>
        </p>
      </div>
      <div class="toolbar">
        <n-button
          quaternary
          circle
          :loading="refreshing"
          aria-label="刷新"
          @click="load(true)"
        >
          <template #icon><n-icon><RefreshOutline /></n-icon></template>
        </n-button>
        <n-button type="primary" @click="openAdd">
          <template #icon><n-icon><AddOutline /></n-icon></template>
          添加直播间
        </n-button>
      </div>
    </div>

    <div v-if="!compactMode" class="stat-grid">
      <StatTile label="监控直播间" :value="counts.total" hint="正在值守的直播间总数" :icon="VideocamOutline" tone="accent" />
      <StatTile label="正在录制" :value="counts.live" hint="当前有直播流正在写盘" :icon="PulseOutline" tone="live" />
      <StatTile label="检测中" :value="counts.pending" hint="等待平台返回开播状态" :icon="RefreshOutline" />
      <StatTile
        label="查询失败"
        :value="counts.probeFailed"
        hint="平台没返回开播状态（不等于下播），卡片上带原因与建议"
        :icon="AlertCircleOutline"
        :tone="counts.probeFailed > 0 ? 'warn' : 'default'"
      />
      <StatTile label="上传任务" :value="overview?.uploading ?? 0" hint="已配置自动上传时显示" :icon="CloudUploadOutline" />
    </div>

    <div v-if="compactMode" class="compact-summary">
      <span>监控 <b>{{ counts.total }}</b></span>
      <span>录制中 <b>{{ counts.live }}</b></span>
      <span>检测中 <b>{{ counts.pending }}</b></span>
      <span>异常 <b>{{ counts.probeFailed }}</b></span>
    </div>

    <div class="list-bar">
      <div class="filters">
        <button
          v-for="f in filterOptions"
          :key="f.value"
          class="pill"
          :class="{ active: statusFilter === f.value }"
          @click="setFilter(f.value)"
        >
          {{ f.label }}
        </button>
      </div>
      <n-input
        v-model:value="keyword"
        class="search"
        placeholder="搜索备注、主播名或地址"
        clearable
      >
        <template #prefix><n-icon :size="16"><SearchOutline /></n-icon></template>
      </n-input>
    </div>

    <div v-if="loading" class="loading">
      <n-spin size="large" />
      <span>正在连接录制服务…</span>
    </div>

    <div v-else-if="error" class="error-panel">
      <div class="error-title">无法连接录制服务</div>
      <div class="error-msg">{{ error }}</div>
      <n-button size="small" @click="load()">重试</n-button>
    </div>

    <EmptyState
      v-else-if="streamers.length === 0"
      title="还没有添加直播间"
      description="粘贴抖音直播间地址即可开始监控。主播开播后会自动录制，下播后按场次归档。"
    >
      <n-button type="primary" @click="openAdd">
        <template #icon><n-icon><AddOutline /></n-icon></template>
        添加第一个直播间
      </n-button>
    </EmptyState>

    <template v-else>
      <div v-if="filtered.length" class="card-grid">
        <StreamerCard
          v-for="item in filtered"
          :key="item.id"
          :streamer="item"
          @toggle="onToggle"
          @edit="openEdit"
          @delete="onDelete"
        />
      </div>
      <div v-else class="no-match">
        没有匹配的直播间，换个关键词或筛选条件试试。
      </div>
    </template>

    <AddStreamerModal v-model:show="showModal" :entity="editing" @saved="load(true)" />
  </div>
</template>

<style scoped>
.version {
  color: var(--muted-2);
  font-size: 11px;
  margin-left: 4px;
}

.list-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 14px;
  margin: 4px 0 16px;
  flex-wrap: wrap;
}

.filters {
  display: inline-flex;
  gap: 4px;
  padding: 4px;
  border-radius: 11px;
  border: 1px solid var(--line);
  background: var(--chip-bg);
}

.pill {
  border: 0;
  background: transparent;
  color: var(--muted);
  font-family: inherit;
  font-size: 12px;
  font-weight: 600;
  padding: 6px 14px;
  border-radius: 8px;
  cursor: pointer;
  transition: all 0.16s ease;
}

.pill:hover {
  color: var(--text);
}

.pill.active {
  color: #042f2c;
  background: linear-gradient(135deg, var(--accent), var(--accent-2));
}

.search {
  width: 260px;
}

.loading {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 12px;
  padding: 90px 0;
  color: var(--muted);
  font-size: 13px;
}

.error-panel {
  padding: 28px;
  border-radius: 14px;
  border: 1px solid rgba(248, 113, 113, 0.28);
  background: rgba(248, 113, 113, 0.06);
}

.error-title {
  font-weight: 650;
  color: var(--danger-text);
}

.error-msg {
  margin: 7px 0 14px;
  font-size: 12px;
  color: var(--muted);
  word-break: break-all;
}

.no-match {
  padding: 44px 0;
  text-align: center;
  color: var(--muted);
  font-size: 13px;
}

.compact-summary {
  display: flex;
  gap: 12px;
  margin-bottom: 14px;
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 10px;
  font-size: 11px;
  color: var(--muted);
  white-space: nowrap;
  overflow: hidden;
}
.compact-summary b {
  margin-left: 3px;
  color: var(--text);
  font-family: var(--mono);
  font-weight: 600;
}
.compact-summary span:not(:last-child)::after {
  content: "·";
  margin-left: 12px;
  color: var(--muted-2);
}
@media (max-width: 720px) {
  .search {
    width: 100%;
  }
}
</style>
