<script setup lang="ts">
import { computed, ref } from 'vue'
import { NButton, NDropdown, NIcon, NTooltip } from 'naive-ui'
import { engineReady } from '@/lib/engine-state'
import {
  EllipsisHorizontal,
  OpenOutline,
  PauseOutline,
  PlayOutline,
} from '@vicons/ionicons5'
import StatusBadge from './StatusBadge.vue'
import type { LiveStreamer } from '@/api/types'
import { coverUrl, probeHeadline, probeTooltip } from '@/api/streamers'
import { isAllowedExternalUrl } from '@/lib/external-url'
import { formatDateTime, formatDuration, formatRate, platformName, platformTone } from '@/lib/format'
import { useNow } from '@/lib/now'

const props = defineProps<{ streamer: LiveStreamer }>()
const emit = defineEmits<{
  (e: 'toggle', streamer: LiveStreamer): void
  (e: 'edit', streamer: LiveStreamer): void
  (e: 'delete', streamer: LiveStreamer): void
}>()

const coverBroken = ref(false)
const isLive = computed(() => props.streamer.status === 'Working')
const isPaused = computed(
  () => props.streamer.status === 'Pause' || props.streamer.status === 'StreamExpired',
)
/**
 * 查询失败是并列于「未开播 / 录制中」的第三种状态：后端把失败详情放在 probe 里，
 * status 同步成 ProbeFailed。失败不代表下播，卡片上要说清原因与建议，
 * 而不是让它看起来只是在等开播。
 */
const probe = computed(() => props.streamer.probe ?? null)
const probeFailed = computed(() => Boolean(probe.value) && !isLive.value)
const probeLabel = computed(() => (probe.value ? probeHeadline(probe.value) : ''))
const probeHint = computed(() => (probe.value ? probeTooltip(probe.value) : ''))

const cover = computed(() =>
  isLive.value && props.streamer.live_cover_url && !coverBroken.value
    ? coverUrl(props.streamer.id)
    : '',
)
const title = computed(
  () => props.streamer.remark || props.streamer.live_streamer_name || '未命名直播间',
)
const sub = computed(() => props.streamer.live_streamer_name || props.streamer.url)

/** 本场已录制时长：后端每 10 秒刷新一次开录时间，这里按本地时钟逐秒往前走 */
const now = useNow()
const elapsedMs = computed(() => {
  const started = props.streamer.session_started_at
  if (!isLive.value || !started) return null
  return Math.max(0, now.value - started)
})
const startedHint = computed(() =>
  props.streamer.session_started_at
    ? `本场开录于 ${formatDateTime(props.streamer.session_started_at)}`
    : '',
)

const moreOptions = [
  { label: '编辑直播间', key: 'edit' },
  { label: '删除', key: 'delete' },
]

function onMore(key: string) {
  if (key === 'edit') emit('edit', props.streamer)
  if (key === 'delete') emit('delete', props.streamer)
}

function openRoom() {
  // 直播间可能是视频号原始流（wxchannel-stream），这是真实内部业务，放行。
  if (!isAllowedExternalUrl(props.streamer.url, true)) return
  window.open(props.streamer.url, '_blank', 'noopener')
}
</script>

<template>
  <article class="card fade-up" :class="{ live: isLive }">
    <div class="cover" :class="platformTone(streamer.url)">
      <img
        v-if="cover"
        class="cover-img"
        :src="cover"
        alt=""
        @error="coverBroken = true"
      />
      <div v-else class="cover-fallback">
        <span class="platform-glyph">{{ platformName(streamer.url) }}</span>
      </div>

      <div class="cover-shade" />
      <div class="cover-top">
        <StatusBadge v-if="!probeFailed" :status="streamer.status" size="sm" />
        <span v-else class="probe-badge" :title="probeHint">
          {{ probeLabel }} ×{{ probe!.failures }}
        </span>
        <span class="platform-chip">{{ platformName(streamer.url) }}</span>
      </div>

      <div class="cover-bottom">
        <div class="cover-title">{{ title }}</div>
        <div class="cover-sub">{{ sub }}</div>
      </div>
    </div>

    <div class="body">
      <div class="meta-row">
        <div class="meta">
          <span class="meta-label">格式</span>
          <span class="meta-value mono">{{ streamer.format || 'ts' }}</span>
        </div>
        <div class="meta">
          <span class="meta-label">实时码率</span>
          <span class="meta-value mono" :class="{ hot: isLive }">
            {{ isLive ? formatRate(streamer.live_bytes_per_sec) : '—' }}
          </span>
        </div>
        <div class="meta" :title="startedHint">
          <span class="meta-label">已录制</span>
          <span class="meta-value mono">
            {{ elapsedMs != null ? formatDuration(Math.max(elapsedMs, 1000)) : '—' }}
          </span>
        </div>
        <div class="meta">
          <span class="meta-label">场次</span>
          <span class="meta-value mono">{{ streamer.session_id ?? '—' }}</span>
        </div>
        <div class="meta" :title="`开播检查间隔（秒）。连续查询失败会在此基础上按 1x→2x→4x→8x 退避`">
          <span class="meta-label">间隔</span>
          <span class="meta-value mono" :class="{ hot: probeFailed }">
            {{ streamer.check_interval_secs ? `${streamer.check_interval_secs}s` : '—' }}
          </span>
        </div>
      </div>

      <div v-if="probeFailed" class="probe-note" :title="probeHint">
        <span class="probe-dot" />
        <span class="probe-text">{{ probeLabel }}：{{ probe!.message }}</span>
      </div>
      <div v-if="probeFailed && probe!.hint" class="probe-advice">{{ probe!.hint }}</div>

      <div class="actions">
        <n-button
          size="small"
          :type="isPaused ? 'primary' : 'default'"
          secondary
          class="main-action"
          :disabled="!engineReady"
          @click="emit('toggle', streamer)"
        >
          <template #icon>
            <n-icon><PlayOutline v-if="isPaused" /><PauseOutline v-else /></n-icon>
          </template>
          {{ isPaused ? '恢复监控' : '暂停监控' }}
        </n-button>

        <n-tooltip trigger="hover">
          <template #trigger>
            <button class="ghost-btn" aria-label="打开直播间" @click="openRoom">
              <n-icon :size="17"><OpenOutline /></n-icon>
            </button>
          </template>
          在浏览器打开直播间
        </n-tooltip>

        <n-dropdown :options="moreOptions" trigger="click" @select="onMore">
          <button class="ghost-btn" aria-label="更多操作">
            <n-icon :size="18"><EllipsisHorizontal /></n-icon>
          </button>
        </n-dropdown>
      </div>
    </div>
  </article>
</template>

<style scoped>
.probe-badge {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  border-radius: 99px;
  font-size: 10.5px;
  font-weight: 600;
  padding: 3px 8px;
  color: #fcd34d;
  background: rgba(251, 191, 36, 0.12);
  border: 1px solid rgba(251, 191, 36, 0.28);
  white-space: nowrap;
}

.probe-note {
  display: flex;
  align-items: flex-start;
  gap: 6px;
  margin: 0 16px 8px;
  padding: 8px 10px;
  border-radius: 9px;
  border: 1px solid rgba(251, 191, 36, 0.22);
  background: rgba(251, 191, 36, 0.06);
  font-size: 11.5px;
  line-height: 1.55;
  color: #fcd34d;
}

.probe-text {
  word-break: break-word;
}

.probe-advice {
  margin: -2px 16px 10px;
  font-size: 11px;
  line-height: 1.5;
  color: var(--muted);
}

.probe-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: #fbbf24;
  margin-top: 5px;
  flex: none;
}

.card {
  border-radius: 16px;
  overflow: hidden;
  border: 1px solid var(--line);
  background: linear-gradient(180deg, rgba(20, 32, 43, 0.78), rgba(12, 18, 25, 0.92));
  transition: transform 0.18s ease, border-color 0.18s ease, box-shadow 0.18s ease;
}

.card:hover {
  transform: translateY(-2px);
  border-color: var(--line-strong);
  box-shadow: 0 16px 38px rgba(0, 0, 0, 0.32);
}

.card.live {
  border-color: rgba(255, 77, 109, 0.24);
  box-shadow: 0 0 0 1px rgba(255, 77, 109, 0.05), 0 18px 40px rgba(255, 77, 109, 0.07);
}

.cover {
  position: relative;
  aspect-ratio: 16 / 9;
  overflow: hidden;
  background: #0a1118;
}

.cover-img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
  transform: scale(1.01);
}

.cover-fallback {
  position: absolute;
  inset: 0;
  display: grid;
  place-items: center;
  background:
    radial-gradient(400px 160px at 20% 0%, rgba(45, 212, 191, 0.22), transparent 65%),
    radial-gradient(360px 200px at 100% 100%, rgba(125, 211, 252, 0.12), transparent 60%),
    linear-gradient(135deg, #0d1b22, #0a1017);
}

.cover-fallback.douyin,
.cover-fallback.kuaishou,
.cover-fallback.bilibili,
.cover-fallback.huya,
.cover-fallback.douyu {
  background:
    radial-gradient(420px 180px at 18% 0%, rgba(45, 212, 191, 0.2), transparent 65%),
    radial-gradient(360px 220px at 100% 100%, rgba(125, 211, 252, 0.1), transparent 60%),
    linear-gradient(135deg, #0d1b22, #0a1017);
}

.platform-glyph {
  font-size: 30px;
  font-weight: 800;
  letter-spacing: 2px;
  color: rgba(232, 242, 246, 0.14);
  transform: rotate(-6deg);
  user-select: none;
}

.cover-shade {
  position: absolute;
  inset: 0;
  background:
    linear-gradient(180deg, rgba(5, 8, 11, 0.1) 0%, rgba(5, 8, 11, 0) 38%, rgba(5, 8, 11, 0.86) 100%);
}

.cover-top {
  position: absolute;
  top: 10px;
  left: 10px;
  right: 10px;
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.platform-chip {
  font-size: 10.5px;
  color: rgba(232, 242, 246, 0.86);
  padding: 3px 8px;
  border-radius: 99px;
  background: rgba(7, 11, 15, 0.62);
  border: 1px solid rgba(232, 242, 246, 0.14);
  backdrop-filter: blur(8px);
}

.cover-bottom {
  position: absolute;
  left: 12px;
  right: 12px;
  bottom: 10px;
}

.cover-title {
  font-size: 15px;
  font-weight: 650;
  text-shadow: 0 2px 12px rgba(0, 0, 0, 0.55);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.cover-sub {
  margin-top: 2px;
  font-size: 10.5px;
  color: rgba(232, 242, 246, 0.62);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.body {
  padding: 13px 14px 14px;
}

.meta-row {
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  gap: 6px;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--line);
}

.meta {
  display: flex;
  flex-direction: column;
  gap: 3px;
  min-width: 0;
}

.meta-label {
  font-size: 10px;
  color: var(--muted-2);
  letter-spacing: 0.3px;
}

.meta-value {
  font-size: 12px;
  color: var(--text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.meta-value.hot {
  color: #ff9db0;
}

.actions {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-top: 12px;
}

.main-action {
  flex: 1;
}

.ghost-btn {
  width: 32px;
  height: 32px;
  display: grid;
  place-items: center;
  border-radius: 9px;
  border: 1px solid var(--line);
  background: rgba(148, 197, 214, 0.04);
  color: var(--muted);
  cursor: pointer;
  transition: all 0.16s ease;
}

.ghost-btn:hover {
  color: var(--text);
  border-color: var(--line-strong);
  background: rgba(148, 197, 214, 0.09);
}
</style>
