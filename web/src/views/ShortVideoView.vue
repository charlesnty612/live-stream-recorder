<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  NButton,
  NCheckbox,
  NIcon,
  NInput,
  NModal,
  NProgress,
  NSelect,
  NSpin,
  NTag,
  useMessage,
} from 'naive-ui'
import {
  CloudDownloadOutline,
  CopyOutline,
  DownloadOutline,
  MusicalNotesOutline,
  RefreshOutline,
  SearchOutline,
  VideocamOutline,
} from '@vicons/ionicons5'
import {
  batchShortVideo,
  cancelShortVideoTask,
  clearCookie,
  downloadShortVideo,
  enumerateShortVideo,
  getCookieStatus,
  listShortVideoTasks,
  parseShortVideo,
  retryShortVideoTask,
  setCookie,
  type CookieStatus,
  type ShortVideoTask,
  type ShortVideoView,
} from '@/api/shortvideo'
import { formatBytes, formatDateTime } from '@/lib/format'

const message = useMessage()
// M50：授权确认只存 sessionStorage——关掉标签页 / 新开会话就要重新确认，
// 不再像 localStorage 那样一次确认永久有效。注意：这仍是前端自证式确认，
// DevTools 里改 sessionStorage 就能绕过；真正防绕过需服务端在解析 / 下载接口上
// 做授权记录或限制（服务端归分片 D），前端这里只能做到部分修复。
const authorized = ref(sessionStorage.getItem('shortvideo_authorized') === '1')
const input = ref('')
const parsing = ref(false)
const result = ref<ShortVideoView | null>(null)
const quality = ref('')
const tasks = ref<ShortVideoTask[]>([])
const loadingTasks = ref(false)
const cookieOpen = ref(false)
const cookieText = ref('')
const cookieStatus = ref<CookieStatus | null>(null)
const batchInput = ref('')
const batchEntries = ref<
  Array<{ link: string; view?: ShortVideoView; error?: string; selected: boolean }>
>([])
const batchParsing = ref(false)
const batchStarting = ref(false)
const batchQuality = ref('')
const batchSource = ref('')
const enumerating = ref(false)

let timer: number | undefined

const qualityOptions = computed(() =>
  (result.value?.qualities ?? []).map((item) => ({
    label:
      item.bitrate > 0
        ? `${item.label} · ${Math.round(item.bitrate / 1000)} kbps`
        : item.label,
    value: item.label,
  })),
)

const activeTasks = computed(() => tasks.value.filter((task) => task.status === 'running' || task.status === 'pending'))

const batchQualityOptions = computed(() => {
  const view = batchEntries.value.find((entry) => entry.view?.qualities.length)?.view
  return (view?.qualities ?? []).map((item) => ({
    label:
      item.bitrate > 0
        ? `${item.label} · ${Math.round(item.bitrate / 1000)} kbps`
        : item.label,
    value: item.label,
  }))
})

function saveAuthorized(value: boolean) {
  authorized.value = value
  if (value) sessionStorage.setItem('shortvideo_authorized', '1')
  else sessionStorage.removeItem('shortvideo_authorized')
}

async function parse() {
  if (!authorized.value) {
    message.warning('请先确认内容为本人作品或已获得授权')
    return
  }
  if (!input.value.trim()) {
    message.warning('请粘贴抖音分享链接或分享文案')
    return
  }
  parsing.value = true
  result.value = null
  try {
    const parsed = await parseShortVideo(input.value.trim())
    result.value = parsed
    quality.value = parsed.qualities[0]?.label ?? ''
  } catch (error) {
    message.error(error instanceof Error ? error.message : '解析失败')
  } finally {
    parsing.value = false
  }
}

async function startDownload(parts: string[]) {
  if (!result.value) return
  if (!authorized.value) {
    message.warning('请先确认内容为本人作品或已获得授权')
    return
  }
  try {
    const response = await downloadShortVideo({
      aweme_id: result.value.aweme_id,
      quality: quality.value,
      parts,
    })
    message.success(`已创建下载任务 #${response.task_id}`)
    await loadTasks()
  } catch (error) {
    message.error(error instanceof Error ? error.message : '创建任务失败')
  }
}

async function parseBatch() {
  const links = batchInput.value
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
    .slice(0, 20)
  if (!links.length) {
    message.warning('请每行粘贴一条抖音作品链接')
    return
  }
  batchParsing.value = true
  const entries: typeof batchEntries.value = []
  for (const link of links) {
    try {
      const view = await parseShortVideo(link)
      entries.push({ link, view, selected: true })
    } catch (error) {
      entries.push({
        link,
        error: error instanceof Error ? error.message : '解析失败',
        selected: false,
      })
    }
  }
  batchEntries.value = entries
  const first = entries.find((entry) => entry.view?.qualities.length)?.view
  if (first?.qualities[0]) batchQuality.value = first.qualities[0].label
  batchParsing.value = false
}

async function enumerateSource() {
  if (!authorized.value) {
    message.warning('请先确认内容为本人作品或已获得授权')
    return
  }
  if (!batchSource.value.trim()) {
    message.warning('请粘贴抖音主页或合集链接')
    return
  }
  enumerating.value = true
  try {
    const response = await enumerateShortVideo(batchSource.value.trim())
    if (!response.items.length) {
      message.warning('没有抓到作品，可能需要先在抖音完成登录/验证，或页面尚未加载完')
      return
    }
    batchEntries.value = response.items.map((item) => {
      const kind = item.kind === 'note' ? 'images' : 'video'
      return {
        link: `https://www.douyin.com/${item.kind === 'note' ? 'note' : 'video'}/${item.aweme_id}`,
        selected: true,
        view: {
          aweme_id: item.aweme_id,
          kind,
          title: item.title || item.aweme_id,
          author: '',
          sec_uid: '',
          create_time: 0,
          cover: '',
          duration_ms: 0,
          qualities: [],
          image_count: 0,
          has_audio: false,
        } as ShortVideoView,
      }
    })
    message.success(`已枚举 ${response.items.length} 条作品，请勾选后开始批量下载`)
  } catch (error) {
    message.error(error instanceof Error ? error.message : '自动枚举失败')
  } finally {
    enumerating.value = false
  }
}

async function startBatch() {
  if (!authorized.value) {
    message.warning('请先确认内容为本人作品或已获得授权')
    return
  }
  const links = batchEntries.value
    .filter((entry) => entry.selected && entry.view)
    .map((entry) => entry.link)
  if (!links.length) {
    message.warning('请至少选择一条可下载的作品')
    return
  }
  batchStarting.value = true
  try {
    const response = await batchShortVideo({
      links,
      quality: batchQuality.value || 'highest',
    })
    message.success(`已创建批量任务，共 ${response.task_ids.length} 条`)
    if (response.errors.length) message.warning(`${response.errors.length} 条失败，见任务列表`)
    await loadTasks()
  } catch (error) {
    message.error(error instanceof Error ? error.message : '批量下载失败')
  } finally {
    batchStarting.value = false
  }
}

let tasksInFlight = false
let unmounted = false

async function loadTasks() {
  // 慢请求下的在途守卫，避免并发轮询乱序覆盖；卸载后不再发请求。
  if (unmounted || tasksInFlight) return
  tasksInFlight = true
  loadingTasks.value = true
  try {
    tasks.value = await listShortVideoTasks()
  } catch {
    // 轮询失败保持上一次结果
  } finally {
    tasksInFlight = false
    loadingTasks.value = false
  }
}

async function cancelTask(task: ShortVideoTask) {
  try {
    await cancelShortVideoTask(task.id)
    await loadTasks()
  } catch (error) {
    message.error(error instanceof Error ? error.message : '取消失败')
  }
}

async function retryTask(task: ShortVideoTask) {
  try {
    await retryShortVideoTask(task.id)
    await loadTasks()
  } catch (error) {
    message.error(error instanceof Error ? error.message : '重试失败')
  }
}

async function copyPath(path: string | null) {
  if (!path) return
  try {
    await navigator.clipboard.writeText(path)
    message.success('路径已复制')
  } catch {
    message.error('复制失败，请手动选择路径')
  }
}

async function loadCookie() {
  try {
    cookieStatus.value = await getCookieStatus()
  } catch {
    cookieStatus.value = null
  }
}

async function saveCookie() {
  if (!cookieText.value.trim()) {
    message.warning('请粘贴 Cookie')
    return
  }
  try {
    cookieStatus.value = await setCookie(cookieText.value.trim())
    cookieText.value = ''
    message.success('Cookie 已保存')
  } catch (error) {
    message.error(error instanceof Error ? error.message : '保存失败')
  }
}

async function removeCookie() {
  try {
    cookieStatus.value = await clearCookie()
    message.success('Cookie 已清除')
  } catch (error) {
    message.error(error instanceof Error ? error.message : '清除失败')
  }
}

function statusMeta(status: string) {
  switch (status) {
    case 'running':
      return { label: '下载中', type: 'info' as const }
    case 'pending':
      return { label: '排队中', type: 'default' as const }
    case 'done':
      return { label: '已完成', type: 'success' as const }
    case 'failed':
      return { label: '失败', type: 'error' as const }
    case 'cancelled':
      return { label: '已取消', type: 'warning' as const }
    default:
      return { label: status, type: 'default' as const }
  }
}

function duration(ms: number) {
  if (!ms) return '—'
  const total = Math.floor(ms / 1000)
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, '0')}`
}

onMounted(async () => {
  await Promise.all([loadTasks(), loadCookie()])
  timer = window.setInterval(() => {
    if (document.visibilityState === 'visible') {
      if (activeTasks.value.length > 0 || tasks.value.some((task) => task.status === 'pending')) loadTasks()
    }
  }, 2000)
})

onBeforeUnmount(() => {
  unmounted = true
  if (timer) window.clearInterval(timer)
})
</script>

<template>
  <div class="page">
    <div class="page-head">
      <div>
        <h1 class="page-title">作品备份</h1>
        <p class="page-sub">抖音单条视频、图集、原声下载 · 仅限本人作品或已获授权的内容</p>
      </div>
      <div class="toolbar">
        <n-tag size="small" round :bordered="false" :type="cookieStatus?.has_cookie ? 'success' : 'default'">
          {{ cookieStatus?.has_cookie ? 'Cookie 已导入' : '自动签名' }}
        </n-tag>
        <n-button quaternary size="small" @click="cookieOpen = true">Cookie 设置</n-button>
      </div>
    </div>

    <section class="hero panel">
      <div class="hero-line">
        <n-icon :size="18" class="hero-icon"><CloudDownloadOutline /></n-icon>
        <span>粘贴抖音分享链接或整段分享文案</span>
      </div>
      <n-input
        v-model:value="input"
        type="textarea"
        :autosize="{ minRows: 2, maxRows: 4 }"
        placeholder="例如：7.43 复制打开抖音，看看【...】 https://v.douyin.com/xxxxxx/"
        :disabled="!authorized"
      />
      <div class="hero-foot">
        <n-checkbox :checked="authorized" @update:checked="saveAuthorized">
          我确认这是本人作品，或已取得权利人授权，仅用于个人备份
        </n-checkbox>
        <n-button type="primary" :loading="parsing" :disabled="!authorized" @click="parse">
          <template #icon><n-icon><SearchOutline /></n-icon></template>
          解析
        </n-button>
      </div>
    </section>

    <n-spin v-if="parsing" size="large" class="loading" />

    <section v-else-if="result" class="result panel fade-up">
      <div class="result-main">
        <img v-if="result.cover" class="cover" :src="result.cover" alt="" referrerpolicy="no-referrer" />
        <div v-else class="cover placeholder"><n-icon :size="30"><VideocamOutline /></n-icon></div>
        <div class="meta">
          <div class="title-row">
            <h2>{{ result.title }}</h2>
            <n-tag size="small" :bordered="false" :type="result.kind === 'images' ? 'warning' : 'info'">
              {{ result.kind === 'images' ? `图集 ${result.image_count} 张` : '视频' }}
            </n-tag>
          </div>
          <div class="sub">
            <span>{{ result.author }}</span>
            <span class="mono">{{ result.aweme_id }}</span>
            <span v-if="result.duration_ms">时长 {{ duration(result.duration_ms) }}</span>
            <span v-if="result.create_time">{{ formatDateTime(result.create_time * 1000) }}</span>
          </div>
          <div class="actions">
            <template v-if="result.kind === 'video'">
              <n-select
                v-model:value="quality"
                class="quality"
                :options="qualityOptions"
                placeholder="选择画质"
              />
              <n-button type="primary" @click="startDownload(['video'])">
                <template #icon><n-icon><DownloadOutline /></n-icon></template>
                下载视频
              </n-button>
            </template>
            <template v-else>
              <n-button type="primary" @click="startDownload(['images'])">
                <template #icon><n-icon><DownloadOutline /></n-icon></template>
                下载全部图片
              </n-button>
            </template>
            <n-button v-if="result.has_audio" secondary @click="startDownload(['audio'])">
              <template #icon><n-icon><MusicalNotesOutline /></n-icon></template>
              下载音频
            </n-button>
          </div>
        </div>
      </div>
    </section>

    <section class="batch panel">
      <div class="section-head">
        <h2>批量链接</h2>
        <span class="batch-hint">一行一条，最多 20 条；主页/合集请先展开成作品链接</span>
      </div>
      <div class="batch-source">
        <n-input
          v-model:value="batchSource"
          placeholder="粘贴抖音主页或合集链接，桌面版自动枚举"
          clearable
        />
        <n-button :loading="enumerating" :disabled="!authorized" @click="enumerateSource">
          自动枚举
        </n-button>
      </div>
      <p class="batch-tip">
        桌面版会用隐藏浏览器抓取作品；服务器部署不支持自动枚举，请直接粘贴作品链接。
      </p>
      <n-input
        v-model:value="batchInput"
        type="textarea"
        :autosize="{ minRows: 3, maxRows: 8 }"
        placeholder="https://www.douyin.com/video/...&#10;https://www.douyin.com/video/..."
        :disabled="!authorized"
      />
      <div class="batch-actions">
        <n-button :loading="batchParsing" :disabled="!authorized" @click="parseBatch">
          解析链接
        </n-button>
        <n-select
          v-if="batchQualityOptions.length"
          v-model:value="batchQuality"
          class="quality"
          :options="batchQualityOptions"
        />
        <n-button
          type="primary"
          :loading="batchStarting"
          :disabled="!authorized || !batchEntries.some((entry) => entry.selected && entry.view)"
          @click="startBatch"
        >
          开始批量下载
        </n-button>
      </div>
      <div v-if="batchEntries.length" class="batch-list">
        <label v-for="(entry, index) in batchEntries" :key="index" class="batch-entry">
          <n-checkbox v-model:checked="entry.selected" :disabled="!entry.view" />
          <img
            v-if="entry.view?.cover"
            :src="entry.view.cover"
            alt=""
            referrerpolicy="no-referrer"
          />
          <span class="batch-meta">
            <span class="batch-title">{{ entry.view?.title || entry.link }}</span>
            <span class="batch-sub">
              {{ entry.view?.author || '' }}
              <span v-if="entry.view?.kind === 'images'">
                · 图集 {{ entry.view.image_count }} 张
              </span>
              <span v-if="entry.error" class="batch-error">· {{ entry.error }}</span>
            </span>
          </span>
        </label>
      </div>
    </section>

    <section class="tasks">
      <div class="section-head">
        <h2>下载任务</h2>
        <n-button quaternary circle :loading="loadingTasks" aria-label="刷新" @click="loadTasks">
          <template #icon><n-icon><RefreshOutline /></n-icon></template>
        </n-button>
      </div>

      <div v-if="tasks.length === 0" class="empty">还没有下载任务。解析作品后点击下载即可。</div>

      <article v-for="task in tasks" :key="task.id" class="task panel">
        <div class="task-head">
          <div class="task-title">
            <span class="mono task-id">#{{ task.id }}</span>
            <span>{{ task.title }}</span>
            <n-tag size="tiny" :type="statusMeta(task.status).type" :bordered="false">
              {{ statusMeta(task.status).label }}
            </n-tag>
            <n-tag v-if="task.batch_id" size="tiny" :bordered="false">
              {{ task.batch_title || '批量' }}
            </n-tag>
          </div>
          <div class="task-actions">
            <n-button
              v-if="task.status === 'running' || task.status === 'pending'"
              size="tiny"
              quaternary
              @click="cancelTask(task)"
            >
              取消
            </n-button>
            <n-button
              v-if="task.status === 'failed' || task.status === 'cancelled'"
              size="tiny"
              quaternary
              @click="retryTask(task)"
            >
              重试
            </n-button>
          </div>
        </div>
        <div class="task-progress">
          <n-progress
            type="line"
            :percentage="task.total ? Math.round((task.done / task.total) * 100) : 0"
            :status="task.status === 'failed' ? 'error' : task.status === 'done' ? 'success' : 'default'"
            :show-indicator="false"
          />
          <span class="task-numbers">
            {{ task.done }}/{{ task.total }} · {{ formatBytes(task.bytes) }}
          </span>
        </div>
        <div v-if="task.error" class="task-error">{{ task.error }}</div>
        <div class="items">
          <div v-for="item in task.items" :key="item.seq" class="item">
            <span class="item-label">{{ item.label }}</span>
            <span class="item-status" :class="item.status">
              {{ statusMeta(item.status).label }}
              <template v-if="item.bytes"> · {{ formatBytes(item.bytes) }}</template>
            </span>
            <span v-if="item.file_path" class="item-path mono">{{ item.file_path }}</span>
            <n-button v-if="item.file_path" size="tiny" quaternary @click="copyPath(item.file_path)">
              <template #icon><n-icon><CopyOutline /></n-icon></template>
              复制路径
            </n-button>
            <span v-if="item.error" class="item-error">{{ item.error }}</span>
          </div>
        </div>
      </article>
    </section>

    <n-modal v-model:show="cookieOpen" preset="card" :style="{ width: '560px', maxWidth: '92vw' }">
      <template #header>抖音 Cookie（可选）</template>
      <p class="cookie-hint">
        通常不需要手动导入。遇到 403、需要登录态或批量受限时，可从浏览器开发者工具复制
        `www.douyin.com` 的 Cookie 粘贴到这里。Cookie 只保存在本机，不会回显。
      </p>
      <div class="cookie-status">
        <span>状态：{{ cookieStatus?.has_cookie ? '已导入' : '未导入' }}</span>
        <span v-if="cookieStatus?.updated_at">更新于 {{ formatDateTime(cookieStatus.updated_at * 1000) }}</span>
      </div>
      <n-input
        v-model:value="cookieText"
        type="textarea"
        :autosize="{ minRows: 4, maxRows: 8 }"
        placeholder="ttwid=...; UIFID=..."
      />
      <div class="cookie-actions">
        <n-button quaternary @click="removeCookie">清除 Cookie</n-button>
        <n-button type="primary" @click="saveCookie">保存 Cookie</n-button>
      </div>
    </n-modal>
  </div>
</template>

<style scoped>
.hero {
  padding: 18px;
  margin-bottom: 18px;
}

.hero-line {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12.5px;
  color: var(--muted);
  margin-bottom: 10px;
}

.hero-icon {
  color: var(--accent);
}

.hero-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 14px;
  margin-top: 12px;
  flex-wrap: wrap;
}

.hero-foot :deep(.n-checkbox__label) {
  font-size: 11.5px;
  color: var(--muted);
}

.loading {
  display: grid;
  place-items: center;
  padding: 60px 0;
}

.result {
  padding: 18px;
  margin-bottom: 22px;
}

.result-main {
  display: flex;
  gap: 18px;
}

.cover {
  width: 168px;
  aspect-ratio: 9 / 16;
  object-fit: cover;
  border-radius: 12px;
  background: #0a1118;
  flex: none;
}

.cover.placeholder {
  display: grid;
  place-items: center;
  color: var(--muted-2);
}

.meta {
  min-width: 0;
  flex: 1;
  display: flex;
  flex-direction: column;
  justify-content: center;
  gap: 10px;
}

.title-row {
  display: flex;
  align-items: flex-start;
  gap: 10px;
}

.title-row h2 {
  margin: 0;
  font-size: 17px;
  line-height: 1.5;
  overflow: hidden;
  text-overflow: ellipsis;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}

.sub {
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
  font-size: 11.5px;
  color: var(--muted);
}

.actions {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
  margin-top: 4px;
}

.quality {
  width: 210px;
}

.tasks {
  margin-top: 8px;
}

.section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 12px;
}

.section-head h2 {
  margin: 0;
  font-size: 15px;
  font-weight: 650;
}

.empty {
  padding: 34px 0;
  text-align: center;
  color: var(--muted);
  font-size: 12.5px;
}

.task {
  padding: 14px 16px;
  margin-bottom: 10px;
}

.task-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}

.task-title {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
  font-size: 13px;
  font-weight: 550;
}

.task-id {
  color: var(--muted-2);
  font-size: 11px;
}

.task-actions {
  display: flex;
  gap: 4px;
  flex: none;
}

.task-progress {
  display: flex;
  align-items: center;
  gap: 12px;
  margin-top: 10px;
}

.task-progress :deep(.n-progress) {
  flex: 1;
}

.task-numbers {
  font-size: 11px;
  color: var(--muted);
  font-family: var(--mono);
  flex: none;
}

.task-error {
  margin-top: 8px;
  font-size: 11.5px;
  color: var(--danger-text);
}

.items {
  margin-top: 10px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.item {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
  font-size: 11px;
  color: var(--muted);
  padding: 5px 8px;
  border-radius: 7px;
  background: rgba(148, 197, 214, 0.03);
}

.item-label {
  color: var(--text);
  min-width: 60px;
}

.item-status.done {
  color: var(--ok);
}

.item-status.failed {
  color: var(--danger);
}

.item-path {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 52%;
}

.item-error {
  color: var(--danger-text);
}

.cookie-hint {
  margin: 0 0 12px;
  font-size: 11.5px;
  line-height: 1.7;
  color: var(--muted);
}

.cookie-status {
  display: flex;
  gap: 14px;
  font-size: 11.5px;
  color: var(--muted);
  margin-bottom: 10px;
}

.cookie-actions {
  display: flex;
  justify-content: flex-end;
  gap: 10px;
  margin-top: 12px;
}

.batch {
  padding: 18px;
  margin-bottom: 22px;
}

.batch-hint {
  font-size: 11px;
  color: var(--muted-2);
}

.batch-source {
  display: flex;
  gap: 10px;
  margin-bottom: 8px;
}

.batch-tip {
  margin: 0 0 10px;
  font-size: 10.5px;
  color: var(--muted-2);
  line-height: 1.6;
}

.batch-actions {
  display: flex;
  align-items: center;
  gap: 10px;
  margin-top: 12px;
  flex-wrap: wrap;
}

.batch-list {
  margin-top: 12px;
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 320px;
  overflow: auto;
}

.batch-entry {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 8px 10px;
  border-radius: 9px;
  background: rgba(148, 197, 214, 0.03);
  cursor: pointer;
}

.batch-entry img {
  width: 38px;
  height: 50px;
  object-fit: cover;
  border-radius: 6px;
  background: #0a1118;
  flex: none;
}

.batch-meta {
  display: flex;
  flex-direction: column;
  gap: 3px;
  min-width: 0;
}

.batch-title {
  font-size: 12px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.batch-sub {
  font-size: 10.5px;
  color: var(--muted);
}

.batch-error {
  color: var(--danger-text);
}

@media (max-width: 720px) {
  .result-main {
    flex-direction: column;
  }
  .cover {
    width: 130px;
  }
  .item-path {
    max-width: 100%;
  }
}
</style>
