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
import logo from '@/assets/logo.png'

const route = useRoute()
const message = useMessage()
const { me, loadMe, signOut } = useAuth()
const version = ref('')
const online = ref(true)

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
  if (role === 'helper') return '协作者'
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
      sessionStorage.setItem('amoeba-popout-draft', window.location.hash)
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
          sessionStorage.removeItem('amoeba-popout-draft')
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
        const payload = JSON.parse(event.data) as { type?: string; message?: string }
        const kind = payload.type ?? ''
        if (kind !== 'start' && kind !== 'end' && kind !== 'file' && kind !== 'render') return
        if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return
        const title = kind === 'start' ? '直播已开播' : kind === 'render' ? '压制完成' : '录制完成'
        new Notification(title, { body: payload.message || '阿米巴录播工作台事件通知' })
      } catch {
        // 畸形事件忽略，不影响主流程
      }
    }
  } catch {
    // EventSource 不可用时静默降级
  }
}

onMounted(connectEvents)
onBeforeUnmount(() => {
  eventsSource?.close()
  eventsSource = null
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
          <img :src="logo" alt="阿米巴" />
        </div>
        <div class="brand-text">
          <div class="brand-name">阿米巴</div>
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
          <span class="crumb-root">阿米巴</span>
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

      <router-view v-slot="{ Component }">
        <transition name="page-fade" mode="out-in">
          <component :is="Component" />
        </transition>
      </router-view>
    </main>
  </div>

</template>

<style scoped>
.shell {
  display: flex;
  min-height: 100vh;
  position: relative;
  z-index: 1;
}

.sidebar {
  width: 238px;
  flex: none;
  display: flex;
  flex-direction: column;
  gap: 18px;
  padding: 22px 16px 18px;
  background: linear-gradient(180deg, rgba(12, 19, 26, 0.92), rgba(8, 13, 18, 0.96));
  border-right: 1px solid var(--line);
  position: sticky;
  top: 0;
  height: 100vh;
  backdrop-filter: blur(12px);
}

.brand {
  display: flex;
  align-items: center;
  gap: 11px;
  padding: 2px 6px 6px;
}

.brand-mark {
  width: 42px;
  height: 42px;
  border-radius: 12px;
  overflow: hidden;
  border: 1px solid rgba(45, 212, 191, 0.28);
  box-shadow: 0 6px 22px rgba(45, 212, 191, 0.18);
  background: #070b0f;
}

.brand-mark img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.brand-text {
  line-height: 1.2;
}

.brand-name {
  font-size: 17px;
  font-weight: 700;
  letter-spacing: 0.5px;
}

.brand-sub {
  font-size: 11px;
  color: var(--muted);
  letter-spacing: 1.6px;
  margin-top: 3px;
}

.nav {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin-top: 4px;
}

.nav-item {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 11px 12px;
  border-radius: 11px;
  color: var(--muted);
  border: 1px solid transparent;
  transition: all 0.18s ease;
}

.nav-item:hover {
  color: var(--text);
  background: rgba(148, 197, 214, 0.06);
}

.nav-item.active {
  color: var(--text);
  background: linear-gradient(90deg, rgba(45, 212, 191, 0.14), rgba(45, 212, 191, 0.03));
  border-color: rgba(45, 212, 191, 0.22);
}

.nav-item.active .nav-icon {
  color: var(--accent);
}

.nav-copy {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.nav-label {
  font-size: 13.5px;
  font-weight: 600;
}

.nav-hint {
  font-size: 10.5px;
  color: var(--muted-2);
  letter-spacing: 0.2px;
}

.nav-item.active .nav-hint {
  color: rgba(45, 212, 191, 0.62);
}

.side-foot {
  margin-top: auto;
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.server-line {
  display: flex;
  align-items: center;
  gap: 7px;
  font-size: 11px;
  color: var(--muted);
  padding: 9px 11px;
  border-radius: 9px;
  background: rgba(148, 197, 214, 0.05);
  border: 1px solid var(--line);
}

.dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--ok);
  box-shadow: 0 0 8px rgba(52, 211, 153, 0.8);
}

.dot.off {
  background: var(--danger);
  box-shadow: 0 0 8px rgba(248, 113, 113, 0.7);
}

.ver {
  margin-left: auto;
  color: var(--muted-2);
  font-size: 10px;
}

.user-card {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px;
  border-radius: 12px;
  background: rgba(20, 32, 43, 0.6);
  border: 1px solid var(--line);
}

.avatar {
  width: 32px;
  height: 32px;
  border-radius: 9px;
  display: grid;
  place-items: center;
  font-size: 13px;
  font-weight: 700;
  color: #052e2b;
  background: linear-gradient(135deg, var(--accent), var(--accent-2));
}

.user-meta {
  min-width: 0;
  flex: 1;
}

.user-name {
  font-size: 12.5px;
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.user-role {
  font-size: 10.5px;
  color: var(--muted-2);
  margin-top: 1px;
}

.icon-btn {
  width: 30px;
  height: 30px;
  display: grid;
  place-items: center;
  border-radius: 8px;
  border: 1px solid transparent;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
  transition: all 0.16s ease;
}

.icon-btn:hover {
  color: var(--text);
  background: rgba(148, 197, 214, 0.09);
  border-color: var(--line);
}

.tab-bar {
  display: none;
}

.top-popout {
  border: 1px solid var(--line);
}

.main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
}

.topbar {
  height: 58px;
  flex: none;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 30px;
  border-bottom: 1px solid var(--line);
  background: var(--overlay-soft);
  backdrop-filter: blur(14px);
  position: sticky;
  top: 0;
  z-index: 10;
}

.crumb {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  color: var(--muted);
}

.crumb-icon {
  color: var(--accent);
}

.crumb-root {
  color: var(--muted-2);
}

.crumb-sep {
  color: var(--muted-2);
}

.crumb-current {
  color: var(--text);
  font-weight: 600;
}

.top-status {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  font-size: 11px;
  color: var(--muted);
  padding: 6px 10px;
  border-radius: 99px;
  border: 1px solid var(--line);
  background: rgba(148, 197, 214, 0.04);
}

.top-status.off {
  color: var(--danger-text);
  border-color: rgba(248, 113, 113, 0.25);
}

.offline-banner {
  margin: 16px 30px 0;
  padding: 10px 14px;
  border-radius: 9px;
  border: 1px solid rgba(248, 113, 113, 0.35);
  background: rgba(248, 113, 113, 0.12);
  color: var(--danger-text);
  font-size: 12.5px;
}

.page-fade-enter-active,
.page-fade-leave-active {
  transition: opacity 0.16s ease, transform 0.16s ease;
}
.page-fade-enter-from {
  opacity: 0;
  transform: translateY(4px);
}
.page-fade-leave-to {
  opacity: 0;
  transform: translateY(-3px);
}

@media (max-width: 640px) {
  .shell {
    display: block;
  }
  .sidebar {
    display: none;
  }
  .tab-bar {
    display: flex;
    gap: 4px;
    overflow-x: auto;
    padding: 8px 12px;
    border-bottom: 1px solid var(--line);
    background: var(--overlay-strong);
    scrollbar-width: none;
  }
  .tab-bar::-webkit-scrollbar {
    display: none;
  }
  .tab-item {
    flex: none;
    padding: 7px 12px;
    border-radius: 99px;
    font-size: 12px;
    color: var(--muted);
    white-space: nowrap;
    border: 1px solid transparent;
  }
  .tab-item.active {
    color: var(--accent);
    background: rgba(45, 212, 191, 0.1);
    border-color: rgba(45, 212, 191, 0.25);
  }
  .topbar {
    padding: 0 12px;
    height: 52px;
  }
  .crumb-root,
  .crumb-sep,
  .top-status {
    display: none;
  }
  .offline-banner {
    margin: 10px 12px 0;
  }
}

@media (max-width: 900px) {
  .sidebar {
    width: 74px;
    padding: 18px 10px;
  }
  .brand-text,
  .nav-copy,
  .side-foot .server-line span:not(.dot),
  .user-meta,
  .icon-btn {
    display: none;
  }
  .nav-item {
    justify-content: center;
  }
  .user-card {
    justify-content: center;
  }
  .topbar {
    padding: 0 18px;
  }
}
</style>
