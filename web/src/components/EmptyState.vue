<script setup lang="ts">
import emptyArt from '@/assets/empty-live.jpg'

withDefaults(
  defineProps<{
    title: string
    description?: string
    compact?: boolean
  }>(),
  { compact: false },
)
</script>

<template>
  <div class="empty" :class="{ compact }">
    <img class="art" :src="emptyArt" alt="" />
    <div class="copy">
      <h3>{{ title }}</h3>
      <p v-if="description">{{ description }}</p>
      <div class="actions">
        <slot />
      </div>
    </div>
  </div>
</template>

<style scoped>
.empty {
  display: flex;
  flex-direction: column;
  align-items: center;
  text-align: center;
  gap: 14px;
  padding: 44px 20px 52px;
  border: 1px dashed var(--line-strong);
  border-radius: 18px;
  background:
    radial-gradient(600px 200px at 50% 0%, rgba(45, 212, 191, 0.05), transparent 70%),
    rgba(13, 19, 26, 0.5);
}

.empty.compact {
  padding: 28px 20px 32px;
}

.art {
  width: min(420px, 78%);
  border-radius: 14px;
  opacity: 0.92;
  filter: saturate(0.95);
  mask-image: linear-gradient(180deg, #000 72%, transparent 100%);
}

.compact .art {
  width: min(260px, 62%);
}

.copy h3 {
  margin: 0;
  font-size: 16px;
  font-weight: 650;
}

.copy p {
  margin: 6px auto 0;
  max-width: 420px;
  color: var(--muted);
  font-size: 12.5px;
  line-height: 1.65;
}

.actions {
  margin-top: 14px;
  display: flex;
  justify-content: center;
  gap: 10px;
}
</style>
