import { computed, ref } from 'vue'
import type { EngineStatus } from '@/api/engine'

/** 引擎状态在 AppShell 与设置页之间共享；录制入口据此置灰。 */
export const engineStatus = ref<EngineStatus | null>(null)
export const engineReady = computed(() => engineStatus.value?.state === 'ready')
