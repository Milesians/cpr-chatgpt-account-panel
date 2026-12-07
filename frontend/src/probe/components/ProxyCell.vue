<script setup lang="ts">
import type { Account } from '../../api'
import { computed } from 'vue'
import { proxyDisplay } from '../../format'

const props = defineProps<{
  account?: Account
  supported?: boolean
  reading?: boolean
  active?: boolean
}>()
const emit = defineEmits<{ filter: [] }>()

const display = computed(() => proxyDisplay(props.account?.proxy))
</script>

<template>
  <button
    v-if="display"
    type="button"
    class="proxy-cell is-clickable"
    :data-tone="display.tone"
    :data-active="active || undefined"
    :aria-pressed="active"
    :title="`${display.tooltip}（${active ? '再次点击取消代理筛选' : '点击按此代理筛选'}）`"
    @click="emit('filter')"
  >
    <span class="proxy-mobile-label">代理</span>
    <span class="proxy-name"><i v-if="display.tone === 'warn'" aria-hidden="true" /><span class="truncate">{{ display.label }}</span></span>
    <span v-if="display.sublabel" class="proxy-meta">{{ display.sublabel }}</span>
  </button>
  <div v-else class="proxy-cell" data-tone="muted">
    <span class="proxy-mobile-label">代理</span>
    <span class="proxy-name">{{ reading && supported !== false ? '读取中…' : '—' }}</span>
  </div>
</template>
