import { onBeforeUnmount, onMounted, ref } from 'vue'

/** 所有卡片共用的秒级时钟，避免一张卡片一个定时器；没人订阅时自动停掉。 */
const now = ref(Date.now())
let timer: number | undefined
let subscribers = 0

export function useNow() {
  onMounted(() => {
    subscribers += 1
    if (timer === undefined) {
      now.value = Date.now()
      timer = window.setInterval(() => {
        now.value = Date.now()
      }, 1000)
    }
  })
  onBeforeUnmount(() => {
    subscribers -= 1
    if (subscribers <= 0 && timer !== undefined) {
      window.clearInterval(timer)
      timer = undefined
      subscribers = 0
    }
  })
  return now
}
