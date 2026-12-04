import { ref } from 'vue'
import { getMe, logout } from '@/api/auth'
import type { Me } from '@/api/types'

const me = ref<Me | null>(null)
const loading = ref(false)
let loaded = false

export function useAuth() {
  async function loadMe(force = false) {
    if (loaded && !force && me.value) return me.value
    loading.value = true
    try {
      me.value = await getMe()
      loaded = true
      return me.value
    } finally {
      loading.value = false
    }
  }

  async function signOut() {
    try {
      await logout()
    } finally {
      me.value = null
      loaded = false
      window.location.hash = '#/login'
    }
  }

  return { me, loading, loadMe, signOut }
}
