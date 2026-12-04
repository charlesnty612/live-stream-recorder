<script setup lang="ts">
import type { Component } from 'vue'
import { NIcon } from 'naive-ui'

withDefaults(
  defineProps<{
    label: string
    value: string | number
    hint?: string
    icon?: Component
    tone?: 'default' | 'live' | 'accent' | 'warn'
  }>(),
  { tone: 'default' },
)
</script>

<template>
  <div class="tile" :class="tone">
    <div class="tile-top">
      <span class="tile-label">{{ label }}</span>
      <span v-if="icon" class="tile-icon">
        <n-icon :size="17"><component :is="icon" /></n-icon>
      </span>
    </div>
    <div class="tile-value mono">{{ value }}</div>
    <div v-if="hint" class="tile-hint">{{ hint }}</div>
  </div>
</template>

<style scoped>
.tile {
  padding: 16px 17px;
  border-radius: var(--radius);
  border: 1px solid var(--line);
  background:
    linear-gradient(180deg, rgba(20, 32, 43, 0.66), rgba(13, 19, 26, 0.8));
  position: relative;
  overflow: hidden;
}

.tile::after {
  content: "";
  position: absolute;
  inset: auto -30% -70% auto;
  width: 160px;
  height: 160px;
  border-radius: 50%;
  background: radial-gradient(circle, rgba(45, 212, 191, 0.1), transparent 65%);
  pointer-events: none;
}

.tile.live::after {
  background: radial-gradient(circle, rgba(255, 77, 109, 0.14), transparent 65%);
}

.tile.warn::after {
  background: radial-gradient(circle, rgba(251, 191, 36, 0.12), transparent 65%);
}

.tile-top {
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.tile-label {
  font-size: 11.5px;
  color: var(--muted);
  letter-spacing: 0.4px;
}

.tile-icon {
  color: var(--muted-2);
}

.tile.live .tile-icon {
  color: #ff8095;
}

.tile.accent .tile-icon {
  color: var(--accent);
}

.tile-value {
  margin-top: 8px;
  font-size: 30px;
  line-height: 1;
  font-weight: 650;
  letter-spacing: -0.5px;
}

.tile.live .tile-value {
  color: #ff8095;
}

.tile.accent .tile-value {
  color: var(--accent);
}

.tile.warn .tile-value {
  color: #fcd34d;
}

.tile-hint {
  margin-top: 7px;
  font-size: 10.5px;
  color: var(--muted-2);
}
</style>
