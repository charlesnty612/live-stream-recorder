<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { NButton, NCheckbox, NIcon, NInput, NSpin } from 'naive-ui'
import { LockClosedOutline, PersonOutline, ShieldCheckmarkOutline } from '@vicons/ionicons5'
import { adminExists, login, register } from '@/api/auth'
import { useAuth } from '@/composables/useAuth'
import { resolveSafeNext } from '@/lib/safe-next'
import logo from '@/assets/logo.png'
import art from '@/assets/login-art.jpg'

const route = useRoute()
const router = useRouter()
const { loadMe } = useAuth()

const checking = ref(true)
const registerMode = ref(false)
const username = ref('')
const password = ref('')
const confirm = ref('')
const remember = ref(true)
const loading = ref(false)
const error = ref('')
/** 初始化探测（adminExists）失败的原因：以前静默吞掉，用户只看到登录表单反复失败。 */
const initError = ref('')

const nextPath = computed(() =>
  resolveSafeNext(route.query.next, window.location.origin),
)

const title = computed(() => (registerMode.value ? '创建管理员账号' : '登录录屏助手'))
const subtitle = computed(() =>
  registerMode.value
    ? '首次使用，请设置一个管理账号。账号仅保存在本机录制服务中。'
    : '使用录制服务的管理员账号登录，管理监控与录像。',
)

async function submit() {
  error.value = ''
  if (!username.value.trim() || !password.value) {
    error.value = '请填写用户名和密码'
    return
  }
  if (registerMode.value && password.value !== confirm.value) {
    error.value = '两次输入的密码不一致'
    return
  }

  // BUG-22：<form @submit.prevent> 已经会处理回车；原来 <n-input> 又各绑了
  // @keyup.enter，一次回车发两个请求，输错密码按两次计、加速触发登录锁。
  // 这里再加一道在途锁，任何残留的重复触发都直接早退。
  if (loading.value) return
  loading.value = true
  try {
    if (registerMode.value) {
      await register(username.value.trim(), password.value)
    } else {
      await login(username.value.trim(), password.value, remember.value)
    }
    // BUG-23：换账号登录必须强制刷新 useAuth 的模块级缓存，否则侧边栏与守卫还在用旧身份。
    await loadMe(true)
    await router.replace(nextPath.value)
  } catch (e) {
    error.value = e instanceof Error ? e.message : '操作失败'
  } finally {
    loading.value = false
  }
}

onMounted(async () => {
  try {
    registerMode.value = !(await adminExists())
  } catch (e) {
    // 服务不可达时保持登录表单，提交时会给出明确错误；原因也要显示出来，
    // 否则桌面令牌失效时用户只会反复尝试一个注定失败的登录。
    initError.value = e instanceof Error ? e.message : '无法连接录制服务'
    registerMode.value = false
  } finally {
    checking.value = false
  }
})
</script>

<template>
  <div class="login">
    <section class="hero" :style="{ backgroundImage: `url(${art})` }">
      <div class="hero-shade" />
      <div class="hero-content">
        <div class="brand">
          <img :src="logo" alt="" class="brand-logo" />
          <div>
            <div class="brand-name">Live Stream Recorder</div>
            <div class="brand-en">Live Stream Recorder</div>
          </div>
        </div>

        <div class="hero-copy">
          <h1>不错过每一场直播</h1>
          <p>
            抖音、快手、B站、虎牙、斗鱼多平台值守。开播自动录制，断流自动重连，
            下播按场次归档。
          </p>
          <div class="hero-points">
            <span>7×24 自动监控</span>
            <span>原画直录</span>
            <span>场次归档</span>
          </div>
        </div>

        <div class="hero-foot mono">LOCAL FIRST · NO CLOUD · YOUR DATA STAYS HERE</div>
      </div>
    </section>

    <section class="form-side">
      <div class="form-card">
        <div v-if="checking" class="checking">
          <n-spin size="small" />
          <span>正在连接录制服务…</span>
        </div>

        <template v-else>
          <div class="form-head">
            <div class="kicker">
              <n-icon :size="14"><ShieldCheckmarkOutline /></n-icon>
              {{ registerMode ? '首次初始化' : '安全登录' }}
            </div>
            <h2>{{ title }}</h2>
            <p>{{ subtitle }}</p>
          </div>

          <div v-if="initError" class="init-error" role="alert">
            <div class="init-error-title">初始化检查失败</div>
            <div>{{ initError }}</div>
            <div class="init-error-hint">
              如果是桌面客户端，请关闭后重新打开；服务器部署请确认录制服务已启动。
            </div>
          </div>

          <form class="form" @submit.prevent="submit">
            <label class="field">
              <span>用户名</span>
              <n-input v-model:value="username" placeholder="admin" size="large" :input-props="{ autocomplete: 'username' }">
                <template #prefix><n-icon :size="16"><PersonOutline /></n-icon></template>
              </n-input>
            </label>

            <label class="field">
              <span>密码</span>
              <n-input
                v-model:value="password"
                type="password"
                show-password-on="click"
                placeholder="请输入密码"
                size="large"
                :input-props="{ autocomplete: registerMode ? 'new-password' : 'current-password' }"
              >
                <template #prefix><n-icon :size="16"><LockClosedOutline /></n-icon></template>
              </n-input>
            </label>

            <label v-if="registerMode" class="field">
              <span>确认密码</span>
              <n-input
                v-model:value="confirm"
                type="password"
                show-password-on="click"
                placeholder="再输入一次"
                size="large"
                :input-props="{ autocomplete: 'new-password' }"
              >
                <template #prefix><n-icon :size="16"><LockClosedOutline /></n-icon></template>
              </n-input>
            </label>

            <n-checkbox v-if="!registerMode" v-model:checked="remember">保持登录状态</n-checkbox>

            <div v-if="error" class="error">{{ error }}</div>

            <n-button type="primary" size="large" block :loading="loading" attr-type="submit">
              {{ registerMode ? '创建账号并进入' : '登录' }}
            </n-button>
          </form>

          <div class="tip">
            账号与录制数据全部保存在本机，不会上传到云端。
          </div>
        </template>
      </div>
    </section>
  </div>
</template>

<style scoped>
.login {
  min-height: 100vh;
  display: grid;
  grid-template-columns: 1.05fr 0.95fr;
  position: relative;
  z-index: 1;
}

.hero {
  position: relative;
  background-size: cover;
  background-position: center;
  border-right: 1px solid var(--line);
  overflow: hidden;
}

.hero-shade {
  position: absolute;
  inset: 0;
  background:
    linear-gradient(180deg, rgba(5, 9, 12, 0.24), rgba(5, 9, 12, 0.82)),
    linear-gradient(90deg, rgba(5, 9, 12, 0.1), rgba(5, 9, 12, 0.55));
}

.hero-content {
  position: relative;
  z-index: 1;
  height: 100%;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 40px 46px;
}

.brand {
  display: flex;
  align-items: center;
  gap: 12px;
}

.brand-logo {
  width: 44px;
  height: 44px;
  border-radius: 12px;
  border: 1px solid rgba(45, 212, 191, 0.3);
}

.brand-name {
  font-size: 16px;
  font-weight: 700;
  letter-spacing: 0.4px;
}

.brand-en {
  margin-top: 3px;
  font-size: 9px;
  letter-spacing: 3px;
  color: rgba(232, 242, 246, 0.45);
  font-family: var(--mono);
}

.hero-copy h1 {
  margin: 0;
  font-size: 42px;
  line-height: 1.15;
  letter-spacing: -0.5px;
  font-weight: 700;
}

.hero-copy p {
  margin: 16px 0 0;
  max-width: 440px;
  color: rgba(232, 242, 246, 0.7);
  font-size: 13.5px;
  line-height: 1.8;
}

.hero-points {
  display: flex;
  gap: 8px;
  margin-top: 22px;
  flex-wrap: wrap;
}

.hero-points span {
  font-size: 11px;
  color: rgba(232, 242, 246, 0.8);
  border: 1px solid rgba(232, 242, 246, 0.16);
  background: rgba(7, 11, 15, 0.42);
  padding: 5px 11px;
  border-radius: 99px;
  backdrop-filter: blur(6px);
}

.hero-foot {
  font-size: 9.5px;
  letter-spacing: 2px;
  color: rgba(232, 242, 246, 0.32);
}

.form-side {
  display: grid;
  place-items: center;
  padding: 40px 24px;
  background: rgba(7, 11, 15, 0.6);
}

.form-card {
  width: min(380px, 100%);
}

.checking {
  display: flex;
  align-items: center;
  gap: 10px;
  color: var(--muted);
  font-size: 13px;
}

.kicker {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 10.5px;
  letter-spacing: 1px;
  color: var(--accent);
  text-transform: uppercase;
}

.form-head h2 {
  margin: 10px 0 0;
  font-size: 26px;
  font-weight: 680;
  letter-spacing: -0.3px;
}

.form-head p {
  margin: 9px 0 0;
  font-size: 12.5px;
  line-height: 1.7;
  color: var(--muted);
}

.form {
  margin-top: 28px;
  display: flex;
  flex-direction: column;
  gap: 15px;
}

.field {
  display: flex;
  flex-direction: column;
  gap: 7px;
}

.field > span {
  font-size: 11.5px;
  color: var(--muted);
}

.error {
  padding: 9px 12px;
  border-radius: 9px;
  font-size: 12px;
  color: #fca5a5;
  background: rgba(248, 113, 113, 0.08);
  border: 1px solid rgba(248, 113, 113, 0.22);
}

/* 初始化探测失败：与提交错误分开，避免用户以为是自己填错了账号密码。 */
.init-error {
  margin-top: 16px;
  padding: 10px 12px;
  border-radius: 9px;
  font-size: 12px;
  line-height: 1.65;
  color: #fcd34d;
  background: rgba(251, 191, 36, 0.08);
  border: 1px solid rgba(251, 191, 36, 0.24);
}

.init-error-title {
  font-weight: 600;
  margin-bottom: 2px;
}

.init-error-hint {
  margin-top: 4px;
  font-size: 11px;
  color: var(--muted);
}

.tip {
  margin-top: 22px;
  font-size: 10.5px;
  line-height: 1.7;
  color: var(--muted-2);
  text-align: center;
}

@media (max-width: 980px) {
  .login {
    grid-template-columns: 1fr;
  }
  .hero {
    display: none;
  }
}
</style>
