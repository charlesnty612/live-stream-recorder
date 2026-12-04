import { ref } from 'vue'

export type AppearanceMode = 'host' | 'classic'

const STORAGE_KEY = 'amoeba-appearance-mode'
export const APPEARANCE_CHANGED_EVENT = 'amoeba-appearance-change'

function read(): AppearanceMode {
  try {
    return localStorage.getItem(STORAGE_KEY) === 'classic' ? 'classic' : 'host'
  } catch {
    return 'host'
  }
}

export const appearance = ref<AppearanceMode>(read())

export function setAppearance(mode: AppearanceMode): void {
  appearance.value = mode
  try {
    localStorage.setItem(STORAGE_KEY, mode)
  } catch {
    // 隐私模式或存储配额满时忽略持久化失败，内存态仍生效
  }
  window.dispatchEvent(new CustomEvent<{ mode: AppearanceMode }>(APPEARANCE_CHANGED_EVENT, { detail: { mode } }))
}
