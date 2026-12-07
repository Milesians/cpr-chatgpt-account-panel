<script setup lang="ts">
import type { CodexUsage, UsageSummary } from '../api'
import { ZButton, ZSegmented } from '@codex-proxy/ui'
import { KeyRound, RefreshCw, Sparkles } from '@lucide/vue'
import { computed, ref, watch } from 'vue'
import { api } from '../api'
import { compact, dateTime, percent, shortDate, unitNote } from '../format'
import { featureLabel, isWork, slotColour, slotOf, surfaceLabel } from '../surfaces'
import DailyChart from './DailyChart.vue'
import ShareBars from './ShareBars.vue'

const props = defineProps<{
  accountId: string
  summary: UsageSummary | null
  blocked: string | null
  active?: boolean
  canRelogin?: boolean
  canOpenAccess?: boolean
}>()
const emit = defineEmits<{
  checked: [summary: UsageSummary]
  relogin: []
  openAccess: []
}>()

const days = ref('7')
const ranges = [
  { label: '7 天', value: '7' },
  { label: '14 天', value: '14' },
  { label: '30 天', value: '30' },
]
const usage = ref<CodexUsage | null>(null)
const loading = ref(false)
const error = ref('')
const hoveredTokenIndex = ref<number | null>(null)
let loadSeq = 0

async function load() {
  const seq = ++loadSeq
  loading.value = true
  error.value = ''
  try {
    const r = await api.usage(props.accountId, Number(days.value))
    if (seq !== loadSeq)
      return
    usage.value = r.usage
    emit('checked', r.summary)
  }
  catch (e) {
    if (seq === loadSeq)
      error.value = (e as Error).message
  }
  finally {
    if (seq === loadSeq)
      loading.value = false
  }
}

watch(() => props.accountId, () => {
  loadSeq++
  usage.value = null
  error.value = ''
  loading.value = false
  hoveredTokenIndex.value = null
})

watch(
  () => [props.active, props.accountId, props.blocked] as const,
  ([isActive, , blocked]) => {
    if (isActive && !usage.value && !loading.value && !error.value && !blocked)
      void load()
  },
  { immediate: true },
)

watch(days, () => {
  if (!props.blocked)
    void load()
})

const work = computed(() => usage.value?.work ?? null)
const unit = computed(() => unitNote(usage.value?.breakdown?.unit))
const problems = computed(() => Object.entries(usage.value?.problems ?? {}).filter(([part]) => part !== 'limits'))
const partName: Record<string, string> = { tokens: '每日 Token', breakdown: '用量明细' }

const tokenDaily = computed(() => usage.value?.tokens?.daily ?? [])
const tokenMax = computed(() => Math.max(0, ...tokenDaily.value.map(d => d.tokens)))
const tokenTotal = computed(() => tokenDaily.value.reduce((s, d) => s + d.tokens, 0))
const activeTokenIndex = computed(() => {
  if (hoveredTokenIndex.value !== null && tokenDaily.value[hoveredTokenIndex.value])
    return hoveredTokenIndex.value
  return tokenDaily.value.length > 0 ? tokenDaily.value.length - 1 : null
})
const activeTokenDay = computed(() =>
  activeTokenIndex.value !== null ? tokenDaily.value[activeTokenIndex.value] ?? null : null,
)

function surfaceColour(key: string): string {
  return slotColour(slotOf(key))
}
</script>

<template>
  <section class="detail-card" aria-labelledby="usage-title">
    <div class="detail-card-head">
      <div class="card-title-group">
        <h3 id="usage-title" class="card-title">
          官方用量
        </h3>
        <span v-if="usage" class="muted">查询于 {{ dateTime(usage.checked_at_ms) }}</span>
        <span v-else-if="summary" class="muted">上次列表查询：{{ dateTime(summary.checked_at_ms) }}（近 {{ summary.days }} 天）</span>
      </div>
      <div class="card-actions">
        <ZSegmented v-model="days" :options="ranges" size="small" aria-label="天数" />
        <ZButton
          :type="usage || loading ? undefined : 'primary'"
          size="small"
          :loading="loading"
          :disabled="!!blocked"
          :title="blocked ?? (usage ? '重新读取官方用量' : '读取 ChatGPT 官方用量')"
          @click="load"
        >
          <RefreshCw v-if="usage || loading" :size="13" aria-hidden="true" />
          <Sparkles v-else :size="13" aria-hidden="true" />
          {{ usage || loading ? '刷新' : '查询用量' }}
        </ZButton>
      </div>
    </div>

    <p class="muted note">
      经账号绑定的代理读取 ChatGPT 官方用量，不消耗额度，打开或切换天数时自动刷新。
    </p>

    <div v-if="blocked" class="banner banner-warn flex flex-wrap items-center justify-between gap-2" role="status">
      <span>{{ blocked }}</span>
      <div v-if="canRelogin || canOpenAccess" class="inline-flex flex-wrap items-center gap-2">
        <ZButton v-if="canRelogin" type="primary" size="small" @click="emit('relogin')">
          <KeyRound :size="13" aria-hidden="true" /> 免输重登
        </ZButton>
        <ZButton v-if="canOpenAccess" size="small" @click="emit('openAccess')">
          去重新登录
        </ZButton>
      </div>
    </div>
    <p v-if="error" class="banner banner-error" role="alert">
      {{ error }}
    </p>

    <div v-if="loading && !usage" class="inline-loading">
      正在读取官方用量…
    </div>

    <template v-if="usage">
      <p v-if="work && work.total > 0" class="work-inline-note">
        <i class="swatch" style="background: var(--series-6)" aria-hidden="true" />
        <span>
          Work 位置明细：{{ work.surfaces.map(s => `${surfaceLabel(s.key)} ${compact(s.value)}`).join('、') || '—' }}
          · 最近一次 {{ work.last_day ? shortDate(work.last_day) : '—' }}
        </span>
      </p>
      <p v-else-if="!work" class="banner banner-warn">
        用量明细未读到，判断不了 Work 有没有用量
      </p>

      <template v-if="usage.breakdown">
        <DailyChart :days="usage.breakdown.days" :unit="unit" />
        <div class="share-grid">
          <ShareBars title="使用位置" :items="usage.breakdown.surfaces" :label="surfaceLabel" :colour="surfaceColour" />
          <ShareBars title="发起方式" :items="usage.breakdown.features" :label="featureLabel" />
          <ShareBars title="模型" :items="usage.breakdown.models" :label="k => k" />
        </div>
        <p v-if="usage.breakdown.surfaces.some(s => isWork(s.key))" class="muted note">
          Work 的几个位置（Work、Work 网页、Work 桌面版、Work 移动端）在图上合成一种颜色。
        </p>
        <p v-if="usage.breakdown.updated_at_ms" class="muted note">
          ChatGPT 的统计更新于 {{ dateTime(usage.breakdown.updated_at_ms) }}，单位：{{ unit }}
        </p>
      </template>

      <figure v-if="usage.tokens" class="trend-chart tokens" aria-label="每日 Token">
        <div class="trend-head">
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-semibold text-z-text">每日 Token</span>
            <span class="muted">
              区间合计 {{ compact(tokenTotal) }}
              <template v-if="usage.tokens.lifetime !== undefined"> · 累计 {{ compact(usage.tokens.lifetime) }}</template>
              <template v-if="usage.tokens.threads !== undefined"> · {{ usage.tokens.threads }} 个对话</template>
            </span>
          </div>
          <span v-if="activeTokenDay" class="font-mono text-z-xs text-z-text">
            <strong>{{ activeTokenDay.date }}</strong> · {{ compact(activeTokenDay.tokens) }} Token
            <template v-if="tokenTotal > 0">
              （占区间 {{ percent(activeTokenDay.tokens / tokenTotal, 0) }}）
            </template>
          </span>
        </div>

        <div class="trend-bars is-compact" @mouseleave="hoveredTokenIndex = null">
          <button
            v-for="(d, idx) in tokenDaily"
            :key="d.date"
            type="button"
            class="trend-bar"
            :class="{ 'is-active': activeTokenIndex === idx }"
            :aria-label="`${d.date}：${compact(d.tokens)} Token`"
            @mouseenter="hoveredTokenIndex = idx"
            @focus="hoveredTokenIndex = idx"
            @click="hoveredTokenIndex = idx"
          >
            <span
              class="trend-bar-stack"
              :style="{ height: `${tokenMax ? Math.max(d.tokens > 0 ? 8 : 0, (d.tokens / tokenMax) * 100) : 0}%` }"
            >
              <i
                class="trend-bar-seg"
                :style="{ flexGrow: 1, background: activeTokenIndex === idx ? 'var(--series-1)' : 'var(--z-color-text-tertiary)' }"
              />
            </span>
          </button>
        </div>

        <div v-if="tokenDaily.length" class="trend-axis">
          <span>{{ shortDate(tokenDaily[0]!.date) }}</span>
          <span v-if="tokenDaily.length > 2">{{ shortDate(tokenDaily[Math.floor(tokenDaily.length / 2)]!.date) }}</span>
          <span>{{ shortDate(tokenDaily[tokenDaily.length - 1]!.date) }}</span>
        </div>
      </figure>

      <ul v-if="problems.length" class="problems">
        <li v-for="[part, msg] in problems" :key="part">
          {{ partName[part] ?? part }}未读到：{{ msg }}
        </li>
      </ul>
    </template>
  </section>
</template>
