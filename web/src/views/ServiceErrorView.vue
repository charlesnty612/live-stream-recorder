<script setup lang="ts">
import { computed, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { NButton, NIcon } from 'naive-ui'
import { RefreshOutline, WarningOutline } from '@vicons/ionicons5'
import { probeDesktopService } from '@/api/client'
import { resolveSafeNext } from '@/lib/safe-next'

/**
 * N10：桌面令牌层 401 的轻量落点。
 *
 * 桌面壳每次启动注入一个随机令牌（见 `tauri-app/src-tauri/src/lib.rs`），令牌缺失/失效时
 * 所有 `/v1` 请求都会 401。这不是「账号失效」——桌面模式没有账号登录可走，跳登录页是死路。
 * 这里只提示重启客户端，且刻意不在挂载时发起任何请求、不渲染导航（`meta.public` 让守卫跳过）。
 * 只有用户点「重新检测」才主动探测一次 /v1/me（Q-C5）。
 */
const route = useRoute()
const router = useRouter()
const rechecking = ref(false)
const message = ref('')
const isHostExpired = computed(() => route.query.reason === 'host-expired')

function reloadPage() {
  window.location.reload()
}

async function retry() {
  if (rechecking.value) return
  rechecking.value = true
  message.value = ''
  try {
    const result = await probeDesktopService()
    if (result === 'ok') {
      const next = resolveSafeNext(route.query.next, window.location.origin)
      await router.replace(next)
      return
    }
    if (result === 'host-expired') {
      message.value = '连接凭据已更新，请刷新页面。'
    } else if (result === 'desktop-token') {
      message.value = '令牌仍无效，请完全关闭客户端后重新打开。'
    } else if (result === 'session') {
      message.value = '当前是账号会话失效，请重新登录。'
    } else {
      message.value = '无法连接本地录制服务，请确认服务已启动。'
    }
  } finally {
    rechecking.value = false
  }
}
</script>

<template>
  <div class="service-error">
    <div class="card" role="alert">
      <div class="kicker">
        <n-icon :size="15"><WarningOutline /></n-icon>
        本地服务未就绪
      </div>
      <template v-if="isHostExpired">
        <h1>连接凭据已更新</h1>
        <p>
          宿主服务的访问凭据在页面打开后发生了更新（通常是服务重启或休眠恢复）。
          请刷新当前页面以取得新的凭据，无需重新登录。
        </p>
        <div v-if="message" class="result" role="status">{{ message }}</div>
        <div class="actions">
          <n-button type="primary" size="large" @click="reloadPage">
            <template #icon><n-icon><RefreshOutline /></n-icon></template>
            刷新页面
          </n-button>
          <n-button size="large" :loading="rechecking" @click="retry">重新检测</n-button>
        </div>
        <p class="foot mono">HOST CREDENTIAL EXPIRED · RELOAD PAGE</p>
      </template>
      <template v-else>
        <h1>桌面服务令牌无效</h1>
        <p>
          客户端与本地录制服务之间的令牌已失效（通常是客户端重启或升级后残留的旧页面）。
          请关闭并重新打开客户端，不要在当前页面继续操作。
        </p>
        <div v-if="message" class="result" role="status">{{ message }}</div>
        <div class="actions">
          <n-button type="primary" size="large" :loading="rechecking" @click="retry">
            <template #icon><n-icon><RefreshOutline /></n-icon></template>
            重新检测
          </n-button>
        </div>
        <p class="foot mono">DESKTOP TOKEN INVALID · RESTART THE APP</p>
      </template>
    </div>
  </div>
</template>

<style scoped>
.service-error {
  min-height: 100vh;
  display: grid;
  place-items: center;
  padding: 24px;
  position: relative;
  z-index: 1;
  background: rgba(7, 11, 15, 0.6);
}

.card {
  width: min(460px, 100%);
  padding: 28px 30px 24px;
  border-radius: var(--radius);
  border: 1px solid var(--line);
  background: var(--panel);
  box-shadow: 0 24px 60px rgba(0, 0, 0, 0.45);
}

.kicker {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 10.5px;
  letter-spacing: 1px;
  color: var(--warn);
  text-transform: uppercase;
}

.card h1 {
  margin: 10px 0 0;
  font-size: 24px;
  font-weight: 680;
  letter-spacing: -0.3px;
}

.card p {
  margin: 12px 0 0;
  font-size: 12.5px;
  line-height: 1.75;
  color: var(--muted);
}

.result {
  margin-top: 16px;
  padding: 9px 12px;
  border-radius: 9px;
  font-size: 12px;
  line-height: 1.6;
  color: #fcd34d;
  background: rgba(251, 191, 36, 0.08);
  border: 1px solid rgba(251, 191, 36, 0.24);
}

.actions {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  margin-top: 22px;
}

.foot {
  margin-top: 26px;
  font-size: 9.5px;
  letter-spacing: 2px;
  color: var(--muted-2);
}
</style>
