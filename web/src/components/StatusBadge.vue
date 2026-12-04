<script setup lang="ts">
import { computed } from 'vue'

const props = withDefaults(
  defineProps<{
    status?: string
    size?: 'sm' | 'md'
  }>(),
  { status: '', size: 'md' },
)

const meta = computed(() => {
  switch (props.status) {
    case 'Working':
      return { label: '直播中', tone: 'live', dot: true }
    case 'Pending':
      return { label: '检测中', tone: 'info', dot: false }
    case 'Pause':
      return { label: '已暂停', tone: 'warn', dot: false }
    case 'OutOfSchedule':
      return { label: '非录播时间', tone: 'muted', dot: false }
    case 'TitleExcluded':
      return { label: '标题已排除', tone: 'warn', dot: false }
    case 'StreamExpired':
      return { label: '流已过期', tone: 'warn', dot: false }
    default:
      return { label: '未开播', tone: 'muted', dot: false }
  }
})
</script>

<template>
  <span class="badge" :class="[meta.tone, size]">
    <span v-if="meta.dot" class="live-dot" />
    <span v-else class="plain-dot" />
    {{ meta.label }}
  </span>
</template>

<style scoped>
.badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  border-radius: 99px;
  font-weight: 600;
  letter-spacing: 0.2px;
  white-space: nowrap;
  border: 1px solid transparent;
}

.badge.md {
  font-size: 11.5px;
  padding: 4px 9px;
}

.badge.sm {
  font-size: 10.5px;
  padding: 3px 7px;
}

.badge.live {
  color: #ff8095;
  background: rgba(255, 77, 109, 0.1);
  border-color: rgba(255, 77, 109, 0.26);
}

.badge.info {
  color: #93dcff;
  background: rgba(125, 211, 252, 0.09);
  border-color: rgba(125, 211, 252, 0.22);
}

.badge.warn {
  color: #fcd34d;
  background: rgba(251, 191, 36, 0.09);
  border-color: rgba(251, 191, 36, 0.22);
}

.badge.muted {
  color: var(--muted);
  background: rgba(148, 197, 214, 0.06);
  border-color: var(--line);
}

.plain-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: currentColor;
  opacity: 0.75;
}
</style>
