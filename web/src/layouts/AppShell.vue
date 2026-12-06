<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useRoute } from 'vue-router'
import { NIcon, NTooltip, useMessage } from 'naive-ui'
import {
  CloudDownloadOutline,
  FilmOutline,
  GitCompareOutline,
  LogOutOutline,
  PulseOutline,
  SettingsOutline,
  VideocamOutline,
  ExpandOutline,
} from '@vicons/ionicons5'
import { useAuth } from '@/composables/useAuth'
import { getOverview } from '@/api/streamers'
import { errorMessage, isMiniApp } from '@/lib/runtime-bridge'
import {
  cancelEngineDownload,
  ENGINE_DOWNLOAD_CONFIGURED,
  getEngineStatus,
  startEngineDownload,
} from '@/api/engine'
import { engineStatus } from '@/lib/engine-state'
import EngineInstallDialog from '@/components/EngineInstallDialog.vue'
import logo from '@/assets/logo.png'

const route = useRoute()
const message = useMessage()
const { me, loadMe, signOut } = useAuth()
const version = ref('')
const online = ref(true)
const engineDialogShown = ref(false)
const enginePrompted = ref(false)
let enginePollTimer: number | undefined

const navs = [
  { name: 'live', label: '直播监控', icon: VideocamOutline, hint: '主播与录制状态' },
  { name: 'recordings', label: '录像库', icon: FilmOutline, hint: '场次与文件' },
  { name: 'relay', label: '直播转播', icon: GitCompareOutline, hint: '同步推送到视频号/抖音/快手' },
  { name: 'shortvideo', label: '作品备份', icon: CloudDownloadOutline, hint: '抖音单条视频/图集' },
  { name: 'settings', label: '录制设置', icon: SettingsOutline, hint: '保存、画质与抖音参数' },
]

const pageTitle = computed(() => navs.find((n) => n.name === route.name)?.label ?? '直播监控')
/** 桌面版默认关闭 Web 认证，此时 /v1/me 的 auth_enabled 为 false、username 为 null */
const isLocalMode = computed(() => me.value?.auth_enabled === false)
const displayName = computed(() =>
  isLocalMode.value ? '本机用户' : (me.value?.username ?? '未登录'),
)
const roleLabel = computed(() => {
  if (isLocalMode.value) return '本机模式'
  const role = me.value?.role
  if (role === 'admin') return '管理员'
  // BUG-60：后端角色字面量是 'operator'，前端原来判 'helper'，协作者永远显示不出正确标签。
  if (role === 'operator') return '协作者'
  if (role === 'viewer') return '只读'
  return role ?? ''
})

/**
 * 探测录制服务健康状态并刷新版本号。
 *
 * 抽成函数是因为它要在两个时机跑：首次挂载，以及会员激活成功后。
 * 只放 onMounted 会留下一个真实缺陷：应用先以「会员未开通」启动时，两个探测都会被
 * 403 挡下、online 置 false；用户随后激活成功，门禁收起，但侧栏与顶栏仍一直显示
 * 「录制服务未连接 / 服务离线」，直到手动重载——把已连上的服务报成掉线。
 *
 * 两个探测失败都把 online 置 false，不因为「刚激活过」就假定在线：
 * 激活成功只说明会员有效，服务是否可达仍要由真实请求回答。
 */
async function probeHealth() {
  try {
    await loadMe()
  } catch {
    // M49：loadMe 失败不再静默吞掉——服务连不上时 online 置 false，通栏提示见模板
    online.value = false
  }
  try {
    const overview = await getOverview()
    version.value = overview.version ?? ''
    online.value = true
  } catch {
    online.value = false
  }
}

onMounted(probeHealth)

function neverPromptEngine() {
  try { return localStorage.getItem('lsr-engine-never-prompt') === '1'; } catch { return false; }
}

async function refreshEngineStatus() {
  if (!isMiniApp()) return
  try {
    const status = await getEngineStatus()
    engineStatus.value = status
    if (!enginePrompted.value && !neverPromptEngine() && status.state !== 'ready') {
      enginePrompted.value = true
      engineDialogShown.value = true
    }
  } catch {
    engineStatus.value = null
  }
}

async function onEngineDownload() {
  engineDialogShown.value = false
  try {
    await startEngineDownload()
    await refreshEngineStatus()
  } catch (e) {
    message.error(errorMessage(e))
  }
}

function onEngineLater() {
  engineDialogShown.value = false
}

async function onEngineCancel() {
  try {
    await cancelEngineDownload()
    await refreshEngineStatus()
  } catch (e) {
    message.error(errorMessage(e))
  }
}

/**
 * 在同步点击事件中弹出独立窗口。modeChangeReloadsPage 为真时，
 * 切窗前先把当前 hash（业务草稿入口）写入 sessionStorage，
 * 切窗后按返回的 state.mode 判断是否被用户取消。
 */
function popOut() {
  if (!isMiniApp() || !window.miniapp?.window?.update) return
  const state = window.miniapp.window.getState?.()
  const needsDraft = state?.modeChangeReloadsPage === true
  if (needsDraft) {
    try {
      sessionStorage.setItem('lsr-popout-draft', window.location.hash)
    } catch {
      // 隐私模式下忽略
    }
  }
  // 必须在同步点击栈内调用，满足宿主的用户激活要求
  const pending = window.miniapp.window.update({ mode: 'window', width: 1200, height: 800 })
  void pending
    .then((next) => {
      if (needsDraft && next.mode !== 'window') {
        try {
          sessionStorage.removeItem('lsr-popout-draft')
        } catch {
          // 忽略
        }
      }
    })
    .catch((e) => {
      // Client API 拒绝按普通对象 { code, message } 分类处理
      message.error(errorMessage(e))
    })
}

/**
 * 订阅 Node 聚合的 /_miniapp/events SSE，在开播 / 录完 / 压制完成时发系统通知。
 * 权限被拒时静默降级（设置页另有引导），不影响主流程。
 */
let eventsSource: EventSource | null = null

function connectEvents() {
  if (!isMiniApp() || typeof EventSource === 'undefined') return
  try {
    eventsSource = new EventSource('/_miniapp/events')
    eventsSource.onmessage = (event) => {
      try {
        // BUG-21：events.mjs 广播的是 { type:'activity', kind, text, id }——type 恒为
        // activity，事件种类在 kind，正文在 text。原来读 type/message 必然被过滤掉。
        const payload = JSON.parse(event.data) as { type?: string; kind?: string; text?: string }
        if (payload.type && payload.type !== 'activity') return
        const kind = payload.kind ?? ''
        if (kind !== 'start' && kind !== 'end' && kind !== 'file' && kind !== 'render') return
        if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return
        const title = kind === 'start' ? '直播已开播' : kind === 'render' ? '压制完成' : '录制完成'
        new Notification(title, { body: payload.text || 'Live Stream Recorder 事件通知' })
      } catch {
        // 畸形事件忽略，不影响主流程
      }
    }
  } catch {
    // EventSource 不可用时静默降级
  }
}

onMounted(connectEvents)
onMounted(() => {
  void refreshEngineStatus()
  enginePollTimer = window.setInterval(() => { void refreshEngineStatus() }, 1500)
})
onBeforeUnmount(() => {
  eventsSource?.close()
  eventsSource = null
  if (enginePollTimer !== undefined) {
    window.clearInterval(enginePollTimer)
    enginePollTimer = undefined
  }
})

async function handleSignOut() {
  await signOut()
  message.success('已退出登录')
}
</script>

<template>
  <div class="shell">
    <aside class="sidebar">
      <div class="brand">
        <div class="brand-mark">
          <img :src="logo" alt="Live Stream Recorder" />
        </div>
        <div class="brand-text">
          <div class="brand-name">Live Stream Recorder</div>
          <div class="brand-sub">直播录屏助手</div>
        </div>
      </div>

      <nav class="nav">
        <router-link
          v-for="item in navs"
          :key="item.name"
          :to="{ name: item.name }"
          class="nav-item"
          active-class="active"
        >
          <n-icon :size="19" class="nav-icon"><component :is="item.icon" /></n-icon>
          <span class="nav-copy">
            <span class="nav-label">{{ item.label }}</span>
            <span class="nav-hint">{{ item.hint }}</span>
          </span>
        </router-link>
      </nav>

      <div class="side-foot">
        <div class="server-line">
          <span class="dot" :class="{ off: !online }" />
          <span>{{ online ? '录制服务已连接' : '录制服务未连接' }}</span>
          <span v-if="version" class="mono ver">v{{ version }}</span>
        </div>

        <div class="user-card">
          <div class="avatar">{{ displayName.slice(0, 1).toUpperCase() }}</div>
          <div class="user-meta">
            <div class="user-name">{{ displayName }}</div>
            <div class="user-role">{{ roleLabel }}</div>
          </div>
          <n-tooltip v-if="!isLocalMode" trigger="hover">
            <template #trigger>
              <button class="icon-btn" aria-label="退出登录" @click="handleSignOut">
                <n-icon :size="18"><LogOutOutline /></n-icon>
              </button>
            </template>
            退出登录
          </n-tooltip>
        </div>
      </div>
    </aside>

    <main class="main">
      <header class="topbar">
        <div class="crumb">
          <n-icon :size="15" class="crumb-icon"><PulseOutline /></n-icon>
          <span class="crumb-root">Live Stream Recorder</span>
          <span class="crumb-sep">/</span>
          <span class="crumb-current">{{ pageTitle }}</span>
        </div>
        <div class="top-actions">
          <n-tooltip v-if="isMiniApp()" trigger="hover">
            <template #trigger>
              <button class="icon-btn top-popout" aria-label="弹出独立窗口" @click="popOut">
                <n-icon :size="18"><ExpandOutline /></n-icon>
              </button>
            </template>
            弹出独立窗口
          </n-tooltip>
          <span class="top-status" :class="{ off: !online }">
            <span class="dot" :class="{ off: !online }" />
            {{ online ? '服务在线' : '服务离线' }}
          </span>
        </div>
      </header>

      <nav class="tab-bar" aria-label="主导航">
        <router-link
          v-for="item in navs"
          :key="'tab-' + item.name"
          :to="{ name: item.name }"
          class="tab-item"
          active-class="active"
        >
          {{ item.label }}
        </router-link>
      </nav>

      <div v-if="!online" class="offline-banner" role="alert">
        未连接录制服务：请检查后端是否运行，登录状态可能已失效
      </div>

      <div v-if="isMiniApp() && engineStatus && engineStatus.state !== 'ready'" class="engine-banner" role="alert">
        <span>未安装录播引擎，录制功能不可用</span>
        <span v-if="!ENGINE_DOWNLOAD_CONFIGURED" class="engine-banner-note">引擎下载尚未配置</span>
        <button
          v-else-if="engineStatus.state === 'missing' || engineStatus.state === 'failed'"
          class="engine-banner-action"
          type="button"
          @click="onEngineDownload"
        >立即安装</button>
        <button
          v-else-if="engineStatus.state === 'downloading' || engineStatus.state === 'verifying'"
          class="engine-banner-action"
          type="button"
          @click="onEngineCancel"
        >取消下载</button>
      </div>

      <router-view v-slot="{ Component }">
        <transition name="page-fade" mode="out-in">
          <component :is="Component" />
        </transition>
      </router-view>
    </main>

    <EngineInstallDialog
      :show="engineDialogShown"
      :status="engineStatus"
      @download="onEngineDownload"
      @later="onEngineLater"
    />
  </div>

</template>

<style scoped src="./AppShell.css"></style>
