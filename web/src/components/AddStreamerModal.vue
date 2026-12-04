<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import {
  NButton,
  NForm,
  NFormItem,
  NInput,
  NModal,
  NSelect,
  NSpace,
  NTag,
  useMessage,
  type FormInst,
  type FormRules,
} from 'naive-ui'
import { addStreamer, listCapabilities, updateStreamer } from '@/api/streamers'
import { getStatus as fetchCaptureStatus, recordStream } from '@/api/wechat-capture'
import type { LiveStreamer, PlatformCapability } from '@/api/types'
import { validateFilenameTemplate } from '@/lib/filename-template'
import { platformName } from '@/lib/format'
import WechatCapturePanel from './WechatCapturePanel.vue'
import { isMiniApp } from '@/lib/runtime-bridge'

const props = defineProps<{
  show: boolean
  entity?: LiveStreamer | null
}>()

const emit = defineEmits<{
  (e: 'update:show', value: boolean): void
  (e: 'saved'): void
}>()

const message = useMessage()
const miniappMode = isMiniApp()
const formRef = ref<FormInst | null>(null)
const saving = ref(false)

const activeTab = ref<'manual' | 'capture'>('manual')
const captureAvailable = ref(false)
const captureWhitelist = ref<string[]>([])
const checkingCapture = ref(false)

interface StreamerForm {
  url: string
  remark: string
  filename_prefix: string
  format: string
  time_range: string
  /** 检查间隔（秒）；留空沿用全局 event_loop_interval。落库进 override.event_loop_interval */
  check_interval: string
}

const formData = ref<StreamerForm>({
  url: '',
  remark: '',
  filename_prefix: '',
  format: 'ts',
  time_range: '',
  check_interval: '',
})

/** 平台能力声明（后端表，前端只展示，不复制规则） */
const capabilities = ref<PlatformCapability[]>([])
const blockedCapabilities = computed(() => capabilities.value.filter((c) => c.blocks_probe))

const isEdit = computed(() => Boolean(props.entity))
const detected = computed(() =>
  formData.value.url.trim() ? platformName(formData.value.url.trim()) : ''
)

const formatOptions = [
  { label: 'TS（推荐，抗断流）', value: 'ts' },
  { label: 'FLV', value: 'flv' },
  { label: 'MP4', value: 'mp4' },
  { label: 'MKV', value: 'mkv' },
]

const rules: FormRules = {
  url: [
    { required: true, message: '请填写直播间地址', trigger: ['blur', 'input'] },
    {
      validator: (_rule, value: string) => {
        if (!value) return true
        const text = value.trim()
        if (!/^(https?|wxchannel-stream):\/\//i.test(text)) {
          return new Error('地址格式不正确，需要以 http://、https:// 或 wxchannel-stream:// 开头')
        }
        try {
          new URL(text)
          return true
        } catch {
          return new Error('地址格式不正确，请检查地址是否完整')
        }
      },
      trigger: ['blur'],
    },
  ],
  filename_prefix: [
    {
      // 与全局设置页同一份规则：非法占位符只会在保存时被后端笼统拒绝，
      // 在这里拦下能直接指出问题所在。留空合法（沿用全局设置）。
      validator: (_rule, value: string) => {
        const error = validateFilenameTemplate(value)
        return error ? new Error(error) : true
      },
      trigger: ['blur', 'input'],
    },
  ],
}

watch(
  () => props.show,
  visible => {
    if (!visible) return
    const entity = props.entity
    formData.value.url = entity?.url ?? ''
    formData.value.remark = entity?.remark ?? ''
    formData.value.filename_prefix = entity?.filename_prefix ?? ''
    formData.value.format = entity?.format ?? 'ts'
    formData.value.time_range = entity?.time_range ?? ''
    formData.value.check_interval = String(
      (entity?.override?.event_loop_interval as number | undefined | null) ?? '',
    )
    activeTab.value = 'manual'
    void loadCapabilities()
    if (!entity && !miniappMode) void checkCaptureAvailability()
  }
)

/**
 * 平台能力声明：只读拉一次。失败就当没有提示（不能因为一个提示接口失败挡住新增）。
 * 用途是让用户在**保存前**知道「这个平台现在查不了开播」以及该怎么改，
 * 而不是保存后盯着一个「未开播」猜原因。
 */
async function loadCapabilities() {
  if (capabilities.value.length > 0) return
  try {
    capabilities.value = await listCapabilities()
  } catch {
    capabilities.value = []
  }
}

/**
 * 把表单拼成要提交的 override：只动 event_loop_interval，其余覆写原样保留。
 * 留空/非正数 = 删掉这一项覆写（回落到全局设置）。
 */
function withIntervalOverride(base: Record<string, unknown> | null): Record<string, unknown> | null {
  const override: Record<string, unknown> = { ...(base ?? {}) }
  const raw = formData.value.check_interval.trim()
  const seconds = Number(raw)
  if (raw && Number.isFinite(seconds) && seconds > 0) {
    override.event_loop_interval = Math.round(seconds)
  } else {
    delete override.event_loop_interval
  }
  return Object.keys(override).length > 0 ? override : null
}

/** 嗅探是否可用只用于决定是否显示页签；探测失败按不可用处理，不阻塞手动粘贴。 */
async function checkCaptureAvailability() {
  checkingCapture.value = true
  try {
    const status = await fetchCaptureStatus()
    // 服务端降级时 available 为 false 但仍会回默认白名单，这里无条件保存。
    captureWhitelist.value = Array.isArray(status?.whitelist) ? status.whitelist : []
    captureAvailable.value = Boolean(status?.available)
  } catch {
    captureWhitelist.value = []
    captureAvailable.value = false
  } finally {
    checkingCapture.value = false
  }
}

/** host 全等或以 .<entry> 结尾，大小写不敏感；空条目忽略。 */
function hostMatchesWhitelist(host: string, list: string[]): boolean {
  const lowerHost = host.toLowerCase()
  return list.some(entry => {
    const lowerEntry = entry.trim().toLowerCase()
    if (!lowerEntry) return false
    return lowerHost === lowerEntry || lowerHost.endsWith(`.${lowerEntry}`)
  })
}

/**
 * 视频号原始流：wxchannel-stream 协议，或 http(s) 的 .flv/.m3u8 直链且 host 命中白名单。
 * 白名单为空（status 探测失败）时一律返回 false，回落到 addStreamer，避免误伤其他平台。
 */
function isWechatStream(url: string): boolean {
  const lower = url.trim().toLowerCase()
  if (lower.startsWith('wxchannel-stream://')) return true
  if (miniappMode) return false
  if (!/^https?:\/\//.test(lower)) return false
  if (!/\.flv(?:[?#]|$)/.test(lower) && !/\.m3u8(?:[?#]|$)/.test(lower)) return false
  if (captureWhitelist.value.length === 0) return false
  try {
    return hostMatchesWhitelist(new URL(lower).hostname, captureWhitelist.value)
  } catch {
    return false
  }
}

function close() {
  emit('update:show', false)
}

async function submit() {
  try {
    await formRef.value?.validate()
  } catch {
    return
  }

  saving.value = true
  try {
    const url = formData.value.url.trim()
    const remark = formData.value.remark.trim()
    if (props.entity) {
      await updateStreamer({
        ...props.entity,
        url,
        remark,
        filename_prefix: formData.value.filename_prefix.trim() || null,
        format: formData.value.format || null,
        time_range: formData.value.time_range.trim() || null,
        override: withIntervalOverride(props.entity.override),
      })
      message.success('直播间已更新')
    } else if (isWechatStream(url)) {
      await recordStream({ url, name: remark || null })
      message.success('已加入监控，正在检测开播')
    } else {
      await addStreamer({
        url,
        remark: remark || platformName(url) + '直播间',
        filename_prefix: formData.value.filename_prefix.trim() || null,
        format: formData.value.format || null,
        time_range: formData.value.time_range.trim() || null,
        override: withIntervalOverride(null),
      })
      message.success('直播间已添加，正在检测开播状态')
    }
    emit('saved')
    close()
  } catch (error) {
    message.error(error instanceof Error ? error.message : '保存失败')
  } finally {
    saving.value = false
  }
}

function onRecorded() {
  emit('saved')
  close()
}
</script>

<template>
  <n-modal
    :show="show"
    preset="card"
    :style="{ width: '580px', maxWidth: '92vw' }"
    :bordered="false"
    :mask-closable="!saving"
    @update:show="(v: boolean) => emit('update:show', v)"
  >
    <template #header>
      <div class="modal-head">
        <div>
          <div class="modal-title">{{ isEdit ? '编辑直播间' : '添加直播间' }}</div>
          <div class="modal-sub">
            {{
              isEdit
                ? '修改后会在下一次检测周期生效'
                : '支持抖音、快手、B站、虎牙、斗鱼等平台的直播间地址'
            }}
          </div>
        </div>
        <n-tag v-if="detected" size="small" round :bordered="false" type="success">
          已识别 {{ detected }}
        </n-tag>
      </div>
    </template>

    <template v-if="!isEdit">
      <div v-if="miniappMode" class="desktop-hint">
        视频号请直接粘贴直播流地址；自动嗅探请改用桌面客户端。
      </div>
      <div v-if="!miniappMode && !checkingCapture && !captureAvailable" class="desktop-hint">
        自动嗅探仅支持桌面端，服务端部署请直接粘贴流地址
      </div>
      <div v-if="!miniappMode" class="mode-switch">
        <button
          class="mode-pill"
          :class="{ active: activeTab === 'manual' }"
          @click="activeTab = 'manual'"
        >
          手动粘贴流地址
        </button>
        <button
          v-if="captureAvailable"
          class="mode-pill"
          :class="{ active: activeTab === 'capture' }"
          @click="activeTab = 'capture'"
        >
          自动嗅探（桌面端）
        </button>
      </div>
    </template>

    <WechatCapturePanel
      v-if="!miniappMode && !isEdit && activeTab === 'capture' && captureAvailable"
      @recorded="onRecorded"
    />
    <n-form
      v-else
      ref="formRef"
      :model="formData"
      :rules="rules"
      label-placement="top"
      require-mark-placement="right-hanging"
    >
      <n-form-item label="直播间地址" path="url">
        <n-input
          :value="formData.url"
          placeholder="https://live.douyin.com/123456789"
          clearable
          @update:value="(v: string) => (formData.url = v)"
        />
        <template #feedback>
          <div class="hint">
            抖音/快手/B站/虎牙/斗鱼/六间房可直接粘贴直播间地址；抖音分享短链会自动换成长期房间地址。
            在场的分享链接只对应这一场直播，链接失效后需要粘贴主播当前开播时的新链接
          </div>
          <div class="hint">
            视频号请粘贴 *.flv / *.m3u8
            流地址（可从视频号助手或抓包工具获取）；视频号直链必须是视频号 CDN 域名，其他平台的
            .flv/.m3u8 直链照旧直接添加
          </div>
        </template>
      </n-form-item>

      <n-space :size="14" class="form-row" style="width: 100%">
        <n-form-item label="备注名称" path="remark" style="flex: 1">
          <n-input
            :value="formData.remark"
            placeholder="例如：某某主播"
            clearable
            @update:value="(v: string) => (formData.remark = v)"
          />
        </n-form-item>
        <n-form-item label="录制格式" path="format" style="width: 190px">
          <n-select
            :value="formData.format"
            :options="formatOptions"
            @update:value="(v: string | null) => (formData.format = v ?? '')"
          />
        </n-form-item>
      </n-space>

      <n-form-item label="文件名前缀" path="filename_prefix">
        <n-input
          :value="formData.filename_prefix"
          placeholder="可选，例如 {streamer}_%Y-%m-%d_%H-%M-%S；留空使用全局设置"
          clearable
          @update:value="(v: string) => (formData.filename_prefix = v)"
        />
      </n-form-item>

      <n-form-item label="录制时间段" path="time_range">
        <n-input
          :value="formData.time_range"
          placeholder="可选，例如 20:00:00-23:59:59；留空表示全天监控"
          clearable
          @update:value="(v: string) => (formData.time_range = v)"
        />
      </n-form-item>

      <n-form-item label="检查间隔（秒）" path="check_interval">
        <n-input
          :value="formData.check_interval"
          placeholder="可选，例如 30；留空沿用全局设置"
          clearable
          @update:value="(v: string) => (formData.check_interval = v)"
        />
        <template #feedback>
          <div class="hint">
            多久查一次这个房间有没有开播（默认沿用全局设置）。查询连续失败时监控会在此基础上
            自动退避（1x→2x→4x→8x 封顶），不会把失败当成下播。
          </div>
        </template>
      </n-form-item>

      <div v-if="blockedCapabilities.length" class="capability-note">
        <div class="capability-title">这些平台当前无法检测开播（合规限制）</div>
        <ul class="capability-list">
          <li v-for="cap in blockedCapabilities" :key="cap.platform">
            <strong>{{ cap.platform }}</strong
            >：{{ cap.detail }}
          </li>
        </ul>
        <div class="capability-hint">
          仍可添加，但房间会显示「查询失败」并给出原因；要真正录制请改用受支持平台，
          或按平台官方授权链路接入。
        </div>
      </div>
    </n-form>

    <template #footer>
      <div class="modal-foot">
        <n-button quaternary :disabled="saving" @click="close">取消</n-button>
        <n-button
          v-if="isEdit || activeTab === 'manual'"
          type="primary"
          :loading="saving"
          @click="submit"
        >
          {{ isEdit ? '保存修改' : '开始监控' }}
        </n-button>
      </div>
    </template>
  </n-modal>
</template>

<style scoped>
.capability-note {
  margin: 4px 0 14px;
  padding: 11px 13px;
  border-radius: 10px;
  border: 1px solid rgba(251, 191, 36, 0.26);
  background: rgba(251, 191, 36, 0.07);
  font-size: 12px;
  line-height: 1.65;
}

.capability-title {
  font-weight: 650;
  color: #fcd34d;
  margin-bottom: 4px;
}

.capability-list {
  margin: 0;
  padding-left: 16px;
  color: var(--muted);
}

.capability-hint {
  margin-top: 6px;
  color: var(--muted-2);
}
.modal-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
}

.modal-title {
  font-size: 17px;
  font-weight: 650;
}

.modal-sub {
  margin-top: 4px;
  font-size: 11.5px;
  color: var(--muted);
}

.hint {
  font-size: 11px;
  color: var(--muted-2);
}

.desktop-hint {
  margin-bottom: 10px;
  padding: 9px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: rgba(251, 191, 36, 0.06);
  font-size: 11.5px;
  color: var(--muted);
}

.mode-switch {
  display: inline-flex;
  gap: 4px;
  padding: 4px;
  margin-bottom: 14px;
  border: 1px solid var(--line);
  border-radius: 11px;
  background: rgba(13, 19, 26, 0.6);
}

.mode-pill {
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

.mode-pill:hover {
  color: var(--text);
}

.mode-pill.active {
  color: #042f2c;
  background: linear-gradient(135deg, var(--accent), var(--accent-2));
}

.modal-foot {
  display: flex;
  justify-content: flex-end;
  gap: 10px;
}

@media (max-width: 639px) {
  .form-row {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .form-row > * {
    width: 100% !important;
  }
}
</style>
