<script setup lang="ts">
import { ref } from 'vue'
import { NButton, NCheckbox } from 'naive-ui'
import { ENGINE_DOWNLOAD_CONFIGURED, type EngineStatus } from '@/api/engine'

const props = defineProps<{ show: boolean; status: EngineStatus | null }>()
const emit = defineEmits<{ (e: 'download'): void; (e: 'later'): void }>()
const never = ref(false)
const manual = ref(false)

function remember() {
  if (!never.value) return
  try { localStorage.setItem('lsr-engine-never-prompt', '1'); } catch { /* ignore */ }
}
function later() { remember(); emit('later') }
function download() { remember(); emit('download') }
</script>

<template>
  <n-modal :show="props.show" preset="card" :bordered="false" style="width: 620px; max-width: 92vw"
    title="安装录播引擎">
    <div class="engine-dialog">
      <p>录播引擎不随包分发：社区限制单文件 16 MiB，引擎约 103 MB。</p>
      <p>点击下载后，将从本项目发布页下载 Windows x64 版。</p>
      <p>下载完成后会校验 SHA-256，校验不通过不会安装。</p>
      <div v-if="!ENGINE_DOWNLOAD_CONFIGURED" class="hint">引擎下载尚未配置</div>
      <div v-else-if="props.status?.state === 'unsupported'" class="hint">当前系统暂无引擎版本，请按手动方式安装。</div>
      <div v-else-if="props.status?.error" class="hint">{{ props.status.error }}</div>
      <ol v-if="manual" class="manual-list">
        <li>把引擎可执行文件放到插件数据目录的 <code>bin/</code> 子目录。</li>
        <li>或在配置里指定引擎可执行文件的路径。</li>
        <li>或把引擎可执行文件所在目录加入系统 PATH。</li>
      </ol>
      <div class="dialog-actions">
        <n-checkbox v-model:checked="never">不再提示</n-checkbox>
        <span class="spacer" />
        <n-button quaternary @click="manual = !manual">
          {{ manual ? '收起手动说明' : '我自己安装' }}
        </n-button>
        <n-button quaternary @click="later">稍后再说</n-button>
        <n-button
          type="primary"
          :disabled="!ENGINE_DOWNLOAD_CONFIGURED || props.status?.state === 'unsupported'"
          @click="download"
        >
          下载并安装
        </n-button>
      </div>
    </div>
  </n-modal>
</template>

<style scoped>
.engine-dialog p { margin: 6px 0; line-height: 1.7; font-size: 13px; }
.hint { margin: 10px 0; color: var(--warning, #f0b429); font-size: 12px; }
.manual-list { margin: 8px 0; padding-left: 20px; font-size: 12px; line-height: 1.8; }
.dialog-actions { display: flex; align-items: center; gap: 10px; margin-top: 14px; }
.spacer { flex: 1; }
</style>
