<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  NButton,
  NDrawer,
  NDrawerContent,
  NIcon,
  NInput,
  NPagination,
  NSelect,
  NSpin,
  NTag,
  useMessage,
} from 'naive-ui'
import {
  DownloadOutline,
  FilmOutline,
  FolderOpenOutline,
  RefreshOutline,
  SearchOutline,
  TimeOutline,
} from '@vicons/ionicons5'
import StatTile from '@/components/StatTile.vue'
import EmptyState from '@/components/EmptyState.vue'
import {
  getSessionDetail,
  listSessions,
  recordingFileUrl,
  revealRecording,
} from '@/api/sessions'
import { listStreamers } from '@/api/streamers'
import type { LiveStreamer, SessionDetail, SessionSummary, SegmentView } from '@/api/types'
import { formatBytes, formatDateTime, formatDuration } from '@/lib/format'
import { get } from '@/api/client'
import { getDanmakuDensity } from '@/api/sessions'
import { isMiniApp } from '@/lib/runtime-bridge'

const message = useMessage()
const miniappMode = isMiniApp()
const remoteMode = ref(false)
const compactMode = ref(false)
const agentLoading = ref(false)
const drawerWidth = computed(() => (compactMode.value ? '100%' : 600))

const items = ref<SessionSummary[]>([])
const total = ref(0)
const page = ref(1)
const pageSize = 20
const loading = ref(true)
const error = ref('')
const keyword = ref('')
const streamerId = ref<number | null>(null)
const streamers = ref<LiveStreamer[]>([])

const drawerOpen = ref(false)
const detail = ref<SessionDetail | null>(null)
const detailLoading = ref(false)

const streamerOptions = computed(() => [
  { label: '全部主播', value: 0 },
  ...streamers.value.map((s) => ({ label: s.remark || s.url, value: s.id })),
])

const pageStats = computed(() => {
  const duration = items.value.reduce((sum, s) => sum + (s.duration_ms || 0), 0)
  const bytes = items.value.reduce((sum, s) => sum + (s.bytes || 0), 0)
  const recording = items.value.filter((s) => s.recording).length
  return { duration, bytes, recording }
})

async function load() {
  loading.value = true
  error.value = ''
  try {
    const res = await listSessions({
      page: page.value,
      page_size: pageSize,
      streamer_id: streamerId.value || undefined,
      q: keyword.value || undefined,
    })
    items.value = res.items
    total.value = res.total
  } catch (e) {
    error.value = e instanceof Error ? e.message : '加载失败'
  } finally {
    loading.value = false
  }
}

let searchTimer: number | undefined
watch(keyword, () => {
  if (searchTimer) window.clearTimeout(searchTimer)
  searchTimer = window.setTimeout(() => {
    page.value = 1
    load()
  }, 380)
})

function updateViewport() {
  compactMode.value = window.innerWidth < 640
}

// M55：卸载时清掉搜索防抖定时器，否则到期回调会对已卸载的组件发一次无用请求并写已卸载的 ref
onBeforeUnmount(() => {
  if (searchTimer) window.clearTimeout(searchTimer)
  window.removeEventListener('resize', updateViewport)
})

watch(streamerId, () => {
  page.value = 1
  load()
})

watch(page, () => load())

async function openDetail(session: SessionSummary) {
  drawerOpen.value = true
  detailLoading.value = true
  detail.value = null
  try {
    detail.value = await getSessionDetail(session.id)
  } catch (e) {
    message.error(e instanceof Error ? e.message : '读取场次详情失败')
  } finally {
    detailLoading.value = false
  }
}

async function sendToAgent() {
  if (!miniappMode || !detail.value) return
  const composer = window.miniapp?.host?.composer
  if (!composer?.append) {
    message.error('当前宿主不支持输入框协同')
    return
  }
  agentLoading.value = true
  try {
    const session = detail.value
    const res = await getDanmakuDensity(session.id).catch(() => null)
    const density = res?.density ?? null
    const peaks = [...(density?.peaks ?? [])].sort((a, b) => b.count - a.count).slice(0, 5)
    const lines: string[] = [
      '请根据以下直播场次生成切片方案（仅处理本人或已授权内容）：',
      '标题：' + (session.title || '未命名直播'),
      '时长：' + formatDuration(session.duration_ms),
      '弹幕总数：' + String(density?.total ?? 0),
    ]
    if (peaks.length) {
      lines.push('弹幕密度 Top-5 高能区间：')
      for (const peak of peaks) {
        lines.push(
          '- ' + formatDuration(peak.from_ms) + '–' + formatDuration(peak.to_ms) +
          '：' + peak.count + ' 条（基线 ' + peak.ratio.toFixed(1) + ' 倍）',
        )
      }
    } else {
      lines.push('弹幕密度：暂无可用数据')
    }
    lines.push('请先调用 amoeba_get_danmaku_density 复核，再用 amoeba_create_clip_task 创建切片草稿。')
    await composer.append(lines.join('\n'))
    message.success('已送入输入框，确认后由 Agent 生成切片方案')
  } catch (e) {
    message.error('送入输入框失败：' + (e instanceof Error ? e.message : '未知错误'))
  } finally {
    agentLoading.value = false
  }
}
async function reveal(segment: SegmentView) {
  try {
    await revealRecording(segment.file_name)
    message.success('已在文件管理器中定位')
  } catch (e) {
    message.error(e instanceof Error ? e.message : '定位失败')
  }
}

function segmentState(state: string) {
  switch (state) {
    case 'recording':
      return { label: '录制中', type: 'error' as const }
    case 'finished':
      return { label: '已完成', type: 'success' as const }
    case 'missing':
      return { label: '文件缺失', type: 'warning' as const }
    case 'deleted':
      return { label: '已删除', type: 'default' as const }
    case 'pending_delete':
      return { label: '待清理', type: 'warning' as const }
    default:
      return { label: state, type: 'default' as const }
  }
}

onMounted(async () => {
  updateViewport()
  window.addEventListener('resize', updateViewport)
  if (miniappMode) {
    try {
      const status = await get<{ mode?: string }>('/_miniapp/runtime-status')
      remoteMode.value = status.mode === 'remote'
    } catch {
      remoteMode.value = false
    }
  }
  streamers.value = await listStreamers().catch(() => [])
  await load()
})
</script>

<template>
  <div class="page">
    <div class="page-head">
      <div>
        <h1 class="page-title">录像库</h1>
        <p class="page-sub">按场次归档的录制文件，可直接下载或在文件夹中定位</p>
      </div>
      <div class="toolbar">
        <n-button quaternary circle :loading="loading" aria-label="刷新" @click="load">
          <template #icon><n-icon><RefreshOutline /></n-icon></template>
        </n-button>
      </div>
    </div>

    <div v-if="!compactMode" class="stat-grid">
      <StatTile label="场次总数" :value="total" hint="所有已归档的直播场次" :icon="FilmOutline" tone="accent" />
      <StatTile label="本页录制中" :value="pageStats.recording" hint="仍在写入的场次" tone="live" />
      <StatTile label="本页时长" :value="formatDuration(pageStats.duration)" hint="当前页 20 场累计" :icon="TimeOutline" />
      <StatTile label="本页大小" :value="formatBytes(pageStats.bytes)" hint="当前页 20 场累计" :icon="DownloadOutline" />
    </div>

    <div v-if="compactMode" class="compact-summary">
      <span>场次 <b>{{ total }}</b></span>
      <span>录制中 <b>{{ pageStats.recording }}</b></span>
      <span>时长 <b>{{ formatDuration(pageStats.duration) }}</b></span>
      <span>大小 <b>{{ formatBytes(pageStats.bytes) }}</b></span>
    </div>

    <div class="list-bar">
      <n-select
        v-model:value="streamerId"
        class="filter"
        :options="streamerOptions"
        placeholder="全部主播"
      />
      <n-input v-model:value="keyword" class="search" placeholder="搜索场次标题或主播" clearable>
        <template #prefix><n-icon :size="16"><SearchOutline /></n-icon></template>
      </n-input>
    </div>

    <div v-if="loading" class="loading"><n-spin size="large" /></div>

    <div v-else-if="error" class="error-panel">
      <div class="error-title">录像列表加载失败</div>
      <div class="error-msg">{{ error }}</div>
      <n-button size="small" @click="load">重试</n-button>
    </div>

    <EmptyState
      v-else-if="items.length === 0"
      title="还没有录像"
      description="当监控中的主播开播并完成录制后，这里会按场次出现录像记录。"
      compact
    />

    <template v-else>
      <div class="table panel">
        <div class="thead row">
          <span>场次</span>
          <span>主播</span>
          <span>开始时间</span>
          <span>时长</span>
          <span>大小</span>
          <span>分段</span>
          <span>状态</span>
        </div>
        <button
          v-for="item in items"
          :key="item.id"
          class="row body-row"
          @click="openDetail(item)"
        >
          <span class="cell-title">
            <span class="title-text">{{ item.title || '未命名直播' }}</span>
            <span class="title-sub mono">#{{ item.id }}</span>
          </span>
          <span class="cell-muted">{{ item.streamer_name || '—' }}</span>
          <span class="cell-muted mono">{{ formatDateTime(item.started_at) }}</span>
          <span class="mono">{{ formatDuration(item.duration_ms) }}</span>
          <span class="mono">{{ formatBytes(item.bytes) }}</span>
          <span class="mono">{{ item.segment_count }}</span>
          <span>
            <n-tag v-if="item.recording" size="small" type="error" :bordered="false" round>
              <span class="rec-tag"><span class="live-dot" />录制中</span>
            </n-tag>
            <n-tag v-else size="small" :bordered="false" round>已结束</n-tag>
          </span>
        </button>
      </div>

      <div class="pager">
        <n-pagination
          v-model:page="page"
          :page-size="pageSize"
          :item-count="total"
          :page-slot="7"
        />
      </div>
    </template>

    <n-drawer v-model:show="drawerOpen" :width="drawerWidth" placement="right">
      <n-drawer-content closable>
        <template #header>
          <div class="drawer-title">场次详情</div>
        </template>

        <div v-if="detailLoading" class="loading"><n-spin /></div>

        <div v-else-if="detail" class="detail">
          <h3 class="detail-title">{{ detail.title || '未命名直播' }}</h3>
          <div class="detail-meta">
            <span>{{ detail.streamer_name || '未知主播' }}</span>
            <span class="mono">{{ formatDateTime(detail.started_at) }}</span>
            <span>{{ formatDuration(detail.duration_ms) }}</span>
            <span>{{ formatBytes(detail.bytes) }}</span>
          </div>

          <div class="detail-label">分段文件（{{ detail.segments.length }}）</div>
          <div v-if="detail.segments.length" class="segments">
            <div v-for="seg in detail.segments" :key="seg.id" class="segment">
              <div class="seg-main">
                <div class="seg-name mono">{{ seg.file_name }}</div>
                <div class="seg-sub">
                  <n-tag size="tiny" :type="segmentState(seg.state).type" :bordered="false">
                    {{ segmentState(seg.state).label }}
                  </n-tag>
                  <span>{{ formatDuration((seg.end_ms ?? seg.start_ms) - seg.start_ms) }}</span>
                  <span>{{ formatBytes(seg.bytes) }}</span>
                  <span class="mono">{{ seg.container }}</span>
                </div>
              </div>
              <div class="seg-actions">
                <n-button v-if="!remoteMode" size="tiny" secondary @click="reveal(seg)">
                  <template #icon><n-icon><FolderOpenOutline /></n-icon></template>
                  定位
                </n-button>
                <n-button
                  size="tiny"
                  secondary
                  tag="a"
                  :href="recordingFileUrl(seg.file_name)"
                  :target="miniappMode ? undefined : '_blank'"
                  :download="miniappMode ? seg.file_name : undefined"
                  rel="noopener"
                >
                  <template #icon><n-icon><DownloadOutline /></n-icon></template>
                  下载
                </n-button>
              </div>
            </div>
          </div>
          <div v-else class="no-seg">这一场还没有可读的分段文件。</div>

          <div v-if="miniappMode" class="agent-row">
            <n-button size="small" secondary type="primary" :loading="agentLoading" @click="sendToAgent">
              <template #icon><n-icon><FilmOutline /></n-icon></template>
              交给 Agent 生成切片方案
            </n-button>
          </div>

          <template v-if="detail.gaps.length">
            <div class="detail-label">断流缺口</div>
            <div v-for="(gap, i) in detail.gaps" :key="i" class="gap">
              {{ formatDuration(gap.from_ms) }} → {{ formatDuration(gap.to_ms) }}
              （{{ formatDuration(gap.to_ms - gap.from_ms) }}）
            </div>
          </template>
        </div>
      </n-drawer-content>
    </n-drawer>
  </div>
</template>

<style scoped>
.list-bar {
  display: flex;
  gap: 10px;
  justify-content: flex-end;
  margin-bottom: 14px;
}

.filter {
  width: 200px;
}

.search {
  width: 260px;
}

.loading {
  display: grid;
  place-items: center;
  padding: 70px 0;
}

.table {
  overflow: hidden;
}

.row {
  display: grid;
  grid-template-columns: minmax(220px, 2.2fr) 1.1fr 1.3fr 0.8fr 0.8fr 0.5fr 0.8fr;
  gap: 12px;
  align-items: center;
  padding: 11px 16px;
  text-align: left;
}

.thead {
  font-size: 10.5px;
  letter-spacing: 0.6px;
  color: var(--muted-2);
  text-transform: uppercase;
  border-bottom: 1px solid var(--line);
  background: rgba(148, 197, 214, 0.03);
}

.body-row {
  width: 100%;
  border: 0;
  border-bottom: 1px solid rgba(148, 197, 214, 0.07);
  background: transparent;
  color: var(--text);
  font-family: inherit;
  font-size: 12.5px;
  cursor: pointer;
  transition: background 0.14s ease;
}

.body-row:last-child {
  border-bottom: 0;
}

.body-row:hover {
  background: rgba(45, 212, 191, 0.045);
}

.cell-title {
  display: flex;
  align-items: baseline;
  gap: 8px;
  min-width: 0;
}

.title-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-weight: 550;
}

.title-sub {
  font-size: 10px;
  color: var(--muted-2);
}

.cell-muted {
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.rec-tag {
  display: inline-flex;
  align-items: center;
  gap: 5px;
}

.pager {
  display: flex;
  justify-content: flex-end;
  margin-top: 16px;
}

.drawer-title {
  font-size: 15px;
  font-weight: 650;
}

.detail-title {
  margin: 0 0 8px;
  font-size: 17px;
}

.detail-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
  color: var(--muted);
  font-size: 12px;
  padding-bottom: 16px;
  border-bottom: 1px solid var(--line);
}

.detail-label {
  margin: 18px 0 10px;
  font-size: 11px;
  letter-spacing: 0.6px;
  color: var(--muted-2);
  text-transform: uppercase;
}

.segments {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.segment {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 12px;
  border-radius: 10px;
  border: 1px solid var(--line);
  background: rgba(148, 197, 214, 0.03);
}

.seg-main {
  min-width: 0;
}

.seg-name {
  font-size: 11.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.seg-sub {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-top: 6px;
  font-size: 10.5px;
  color: var(--muted);
}

.seg-actions {
  display: flex;
  gap: 6px;
  flex: none;
}

.no-seg,
.gap {
  font-size: 12px;
  color: var(--muted);
}

.gap {
  padding: 6px 0;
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
}

@media (max-width: 1080px) {
  .row {
    grid-template-columns: minmax(180px, 2fr) 1fr 1.2fr 0.8fr 0.8fr;
  }
  .row > :nth-child(6),
  .row > :nth-child(7) {
    display: none;
  }
}

@media (max-width: 720px) {
  .filter,
  .search {
    width: 100%;
  }
  .list-bar {
    flex-direction: column;
  }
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
.agent-row {
  display: flex;
  justify-content: flex-end;
  margin-top: 16px;
}

@media (max-width: 639px) {
  .thead {
    display: none;
  }
  .row.body-row {
    grid-template-columns: 1fr;
    gap: 6px;
    margin-bottom: 10px;
    padding: 12px;
    border: 1px solid var(--line);
    border-radius: 12px;
    background: rgba(148, 197, 214, 0.03);
  }
  .body-row > :nth-child(6),
  .body-row > :nth-child(7) {
    display: none;
  }
  .body-row > :nth-child(2)::before { content: "主播："; color: var(--muted-2); }
  .body-row > :nth-child(3)::before { content: "时间："; color: var(--muted-2); }
  .body-row > :nth-child(4)::before { content: "时长："; color: var(--muted-2); }
  .body-row > :nth-child(5)::before { content: "大小："; color: var(--muted-2); }
  .cell-title {
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
  }
  .pager {
    justify-content: center;
  }
  .detail-meta {
    gap: 8px;
  }
  .segment {
    flex-direction: column;
    align-items: stretch;
  }
  .seg-actions {
    justify-content: flex-end;
  }
}
</style>
