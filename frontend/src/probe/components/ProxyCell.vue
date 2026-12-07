<script setup lang="ts">
import type { Account } from '../../api'
import { computed } from 'vue'
import { proxyDisplay } from '../../format'

const props = defineProps<{
  account?: Account
  supported?: boolean
  reading?: boolean
}>()

const display = computed(() => proxyDisplay(props.account?.proxy))
</script>

<template>
  <div class="proxy-cell" :data-tone="display?.tone ?? 'muted'" :title="display?.tooltip || undefined">
    <span class="proxy-mobile-label">代理</span>
    <template v-if="display">
      <span class="proxy-name"><i v-if="display.tone === 'warn'" aria-hidden="true" /><span class="truncate">{{ display.label }}</span></span>
      <span v-if="display.sublabel" class="proxy-meta">{{ display.sublabel }}</span>
    </template>
    <span v-else class="proxy-name">{{ reading && supported !== false ? '读取中…' : '—' }}</span>
  </div>
</template>
