<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  NConfigProvider,
  NDialogProvider,
  NMessageProvider,
  NNotificationProvider,
  darkTheme,
  lightTheme,
  zhCN,
  enUS,
  dateZhCN,
  dateEnUS,
  type GlobalThemeOverrides,
} from 'naive-ui'
import { appearance } from '@/lib/appearance'

const darkOverrides: GlobalThemeOverrides = {
  common: {
    primaryColor: '#2DD4BF',
    primaryColorHover: '#5EEAD4',
    primaryColorPressed: '#14B8A6',
    primaryColorSuppl: '#2DD4BF',
    infoColor: '#7DD3FC',
    successColor: '#34D399',
    warningColor: '#FBBF24',
    errorColor: '#F87171',
    borderRadius: '10px',
    fontFamily:
      '"Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", "Noto Sans SC", sans-serif',
    bodyColor: '#070b0f',
    cardColor: '#0f1720',
    modalColor: '#0f1720',
    popoverColor: '#111c26',
    tableColor: '#0f1720',
    inputColor: 'rgba(7, 11, 15, 0.6)',
    borderColor: 'rgba(148, 197, 214, 0.14)',
    dividerColor: 'rgba(148, 197, 214, 0.12)',
    textColorBase: '#E8F2F6',
    textColor1: '#E8F2F6',
    textColor2: '#B7CBD5',
    textColor3: '#8BA3B0',
  },
  Button: { borderRadiusMedium: '9px', fontWeight: '600' },
  Card: { borderRadius: '14px' },
  Modal: { borderRadius: '16px' },
  Input: { borderRadius: '9px' },
  Tag: { borderRadius: '7px' },
}

/** 宿主跟随模式下的浅色主题覆盖，与 :root[data-theme="light"] CSS 变量配套。 */
const lightOverrides: GlobalThemeOverrides = {
  common: {
    primaryColor: '#0D9488',
    primaryColorHover: '#14B8A6',
    primaryColorPressed: '#0F766E',
    primaryColorSuppl: '#0D9488',
    infoColor: '#0284C7',
    successColor: '#059669',
    warningColor: '#D97706',
    errorColor: '#DC2626',
    borderRadius: '10px',
    fontFamily:
      '"Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", "Noto Sans SC", sans-serif',
    bodyColor: '#F5F7FA',
    cardColor: '#FFFFFF',
    modalColor: '#FFFFFF',
    popoverColor: '#FFFFFF',
    tableColor: '#FFFFFF',
    inputColor: '#FFFFFF',
    borderColor: 'rgba(15, 23, 42, 0.12)',
    dividerColor: 'rgba(15, 23, 42, 0.10)',
    textColorBase: '#1E293B',
    textColor1: '#1E293B',
    textColor2: '#475569',
    textColor3: '#64748B',
  },
  Button: { borderRadiusMedium: '9px', fontWeight: '600' },
  Card: { borderRadius: '14px' },
  Modal: { borderRadius: '16px' },
  Input: { borderRadius: '9px' },
  Tag: { borderRadius: '7px' },
}

const hostTheme = ref<'light' | 'dark' | null>(null)
const hostLanguage = ref<string>('zh-CN')

/** 固定阿米巴经典暗色时忽略宿主浅色通知；跟随宿主时实时同步。 */
const effectiveDark = computed(() => appearance.value === 'classic' || hostTheme.value === 'dark')
const effectiveTheme = computed(() => (effectiveDark.value ? darkTheme : lightTheme))
const effectiveOverrides = computed(() => (effectiveDark.value ? darkOverrides : lightOverrides))
const isEnglish = computed(() => hostLanguage.value.toLowerCase().startsWith('en'))
const effectiveLocale = computed(() => {
  if (appearance.value === 'classic') return zhCN
  return isEnglish.value ? enUS : zhCN
})
const effectiveDateLocale = computed(() => {
  if (appearance.value === 'classic') return dateZhCN
  return isEnglish.value ? dateEnUS : dateZhCN
})

watch(
  effectiveDark,
  (dark) => {
    document.documentElement.dataset.theme = dark ? 'dark' : 'light'
  },
  { immediate: true },
)

let unsubUi: (() => void) | void
let unsubFiles: (() => void) | void

/**
 * 收到宿主 fileHandlers 投递的文件后：写入 sessionStorage 暂存，
 * 调用 Node 登记接口（Phase 1 契约：404/不可用时静默降级），再跳录像库。
 */
function registerOpenedFiles(payload: { handlerId: string; files: unknown }) {
  try {
    sessionStorage.setItem('miniapp-opened-files', JSON.stringify(payload))
  } catch {
    // 隐私模式下 sessionStorage 不可用时忽略，跳转本身不依赖它
  }
  const token = window.__DESKTOP_TOKEN__
  void fetch('/_miniapp/opened-file', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json; charset=utf-8',
      ...(token ? { 'X-Desktop-Token': token } : {}),
    },
    body: JSON.stringify(payload),
  }).catch(() => {})
  window.location.hash = '#/recordings'
}

function detachHostSubscriptions() {
  unsubUi?.()
  unsubFiles?.()
  unsubUi = undefined
  unsubFiles = undefined
}

onMounted(() => {
  const bridge = window.miniapp
  if (bridge?.host?.ui?.subscribe) {
    unsubUi = bridge.host.ui.subscribe((state) => {
      if (state.theme === 'light' || state.theme === 'dark') hostTheme.value = state.theme
      if (state.language) hostLanguage.value = state.language
    })
  }
  if (bridge?.files?.subscribe) {
    unsubFiles = bridge.files.subscribe((payload) => registerOpenedFiles(payload))
  }
  window.addEventListener('pagehide', detachHostSubscriptions)
})

onBeforeUnmount(() => {
  detachHostSubscriptions()
  window.removeEventListener('pagehide', detachHostSubscriptions)
})
</script>

<template>
  <n-config-provider
    :theme="effectiveTheme"
    :theme-overrides="effectiveOverrides"
    :locale="effectiveLocale"
    :date-locale="effectiveDateLocale"
  >
    <n-message-provider>
      <n-dialog-provider>
        <n-notification-provider>
          <router-view />
        </n-notification-provider>
      </n-dialog-provider>
    </n-message-provider>
  </n-config-provider>
</template>
