<script setup lang="ts">
import type { DegradedSignOutPlan, DegradedSignOutView, Overview } from '../api'
import { ZButton, ZCheckbox, ZSwitch, ZTag } from '@codex-proxy/ui'
import { computed, onMounted, ref, shallowRef } from 'vue'
import { api } from '../api'
import { dateTime, levelLabel } from '../format'

const props = defineProps<{ overview?: Overview | null }>()
const emit = defineEmits<{ changed: [] }>()

const planChoices: { value: DegradedSignOutPlan, label: string, shortLabel: string }[] = [
  { value: 'prolite', label: 'ProLite 账号', shortLabel: 'ProLite' },
  { value: 'pro', label: 'Pro 账号', shortLabel: 'Pro' },
]

function normalizePlan(plan: string | null | undefined): DegradedSignOutPlan | null {
  const lower = (plan ?? '').trim().toLowerCase()
  if (lower === 'prolite' || lower === 'pro_lite' || lower === 'pro-lite')
    return 'prolite'
  if (lower === 'pro')
    return 'pro'
  return null
}

function planLabel(plan: string): string {
  const normalized = normalizePlan(plan)
  if (normalized === 'prolite')
    return 'ProLite'
  if (normalized === 'pro')
    return 'Pro'
  return plan ? plan.toUpperCase() : '未知'
}

function accountLabel(id: string): string {
  const a = props.overview?.accounts.find(x => x.id === id)
  return a ? a.email || a.name : id
}

const view = shallowRef<DegradedSignOutView | null>(null)
const enabled = ref(false)
const plans = ref<DegradedSignOutPlan[]>([])
const loading = ref(false)
const saving = ref(false)
const error = ref('')
const notice = ref('')

const snapshot = (on: boolean, list: string[]) => JSON.stringify({
  on,
  list: [...new Set(list)].sort(),
})
const saved = ref('')
const dirty = computed(() => snapshot(enabled.value, plans.value) !== saved.value)

const accountCounts = computed(() => {
  const counts: Record<DegradedSignOutPlan, number> = { prolite: 0, pro: 0 }
  for (const a of props.overview?.accounts ?? []) {
    if (!a.supported || !a.enabled)
      continue
    const normalized = normalizePlan(a.plan_type)
    if (normalized)
      counts[normalized]++
  }
  return counts
})

const matchedTotal = computed(() =>
  plans.value.reduce((sum, p) => sum + (accountCounts.value[p] ?? 0), 0),
)

const missingPlans = computed(() => enabled.value && plans.value.length === 0)

function fill(v: DegradedSignOutView) {
  view.value = v
  enabled.value = v.enabled
  const normalized = v.plans
    .map(normalizePlan)
    .filter((p): p is DegradedSignOutPlan => p !== null)
  plans.value = [...new Set(normalized)]
  saved.value = snapshot(v.enabled, plans.value)
}

async function load() {
  loading.value = true
  error.value = ''
  notice.value = ''
  try {
    fill(await api.degradedSignOut())
  }
  catch (e) {
    error.value = (e as Error).message
  }
  finally {
    loading.value = false
  }
}
onMounted(load)

function togglePlan(plan: DegradedSignOutPlan, on: boolean) {
  plans.value = on
    ? [...new Set([...plans.value, plan])]
    : plans.value.filter(p => p !== plan)
}

async function save() {
  error.value = ''
  notice.value = ''
  if (missingPlans.value) {
    error.value = '开启前请至少选择一种账号类型（ProLite 或 Pro）'
    return
  }
  saving.value = true
  try {
    fill(await api.saveDegradedSignOut(enabled.value, plans.value))
    emit('changed')
    notice.value = enabled.value
      ? '已保存；之后新确认降智的命中账号将自动登出所有设备'
      : '已保存；判定降智自动登出已关闭'
  }
  catch (e) {
    error.value = (e as Error).message
  }
  finally {
    saving.value = false
  }
}
</script>

<template>
  <div class="flex flex-col gap-4 text-z-sm">
    <p class="m-0 text-z-text-secondary">
      当启用账号的<strong>测票当前判定</strong>（单次确认即生效）变为<strong>降智</strong>，且账号类型命中下方条件时，自动执行「登出所有设备」（连同 CPR 当前会话一起登出）。
    </p>

    <div class="flex flex-wrap items-center gap-3">
      <ZSwitch v-model="enabled" label="开启判定降智自动登出所有设备" :disabled="saving || loading" />
      <span v-if="overview" class="rule-stat-pill" title="按当前列表中启用且支持探测的账号统计">
        当前命中 {{ matchedTotal }} 个启用账号
      </span>
    </div>

    <div v-if="loading && !view" class="text-z-text-tertiary">正在读取…</div>

    <div class="flex flex-col gap-2 rounded-z border border-z-border-secondary p-3">
      <div class="flex flex-wrap items-center gap-3">
        <span class="text-z-xs font-medium text-z-text-secondary">账号类型条件</span>
        <ZCheckbox
          v-for="item in planChoices"
          :key="item.value"
          :model-value="plans.includes(item.value)"
          :label="overview ? `${item.label}（${accountCounts[item.value]}）` : item.label"
          :disabled="saving || loading"
          @update:model-value="(on: boolean) => togglePlan(item.value, on)"
        />
      </div>
      <p v-if="missingPlans" class="m-0 text-z-xs text-z-warning-text">
        请至少选择一种账号类型（ProLite 账号或 Pro 账号）后再保存开启。
      </p>
      <p v-else class="m-0 text-z-xs text-z-text-tertiary">
        可单选或多选；仅对命中上述类型、且在 CPR 处于启用状态的账号生效。
      </p>
    </div>

    <div v-if="overview && (!overview.config.probe_enabled || !overview.config.probe_maintenance_enabled)" class="flex flex-col gap-1 rounded-z bg-z-warning-container px-3 py-2 text-z-xs text-z-warning-on-container">
      <span v-if="!overview.config.probe_enabled">提示：插件设置里的「发出真实探测」尚未开启，目前不会产生新的测票判定。</span>
      <span v-if="!overview.config.probe_maintenance_enabled">提示：插件设置里的「运行探测后台任务」尚未开启；当前仅手动测票确认降智时触发，开启后台任务后自动测票也会生效。</span>
    </div>

    <ul class="m-0 flex list-disc flex-col gap-1 pl-4 text-z-xs text-z-text-tertiary">
      <li>开启后仅对之后<strong>新确认</strong>变为降智的账号生效，不会回溯历史上已处于降智状态的账号；同一降智周期最多自动登出一次。</li>
      <li>自动登出所有设备后，CPR 当前令牌会同步失效，且<strong>不会自动重登</strong>；同时会取消该账号后续的后台自动重登，直到手动重新登录写回新凭据后恢复。</li>
      <li>若在插件设置中开启了 TG 状态通知，自动登出完成或失败后都会发送通知。</li>
    </ul>

    <div v-if="view?.status.records?.length" class="flex flex-col gap-1">
      <div class="flex flex-wrap items-center gap-2">
        <span class="text-z-xs font-medium text-z-text-secondary">最近的自动登出记录</span>
        <span v-if="view.status.updated_ms" class="text-z-xs text-z-text-tertiary">更新于 {{ dateTime(view.status.updated_ms) }}</span>
      </div>
      <ul class="m-0 flex max-h-48 list-none flex-col gap-1.5 overflow-auto p-0 text-z-xs text-z-text-tertiary">
        <li v-for="(r, i) in view.status.records" :key="`${r.account_id}-${r.at_ms}-${i}`" class="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
          <span>{{ dateTime(r.at_ms) }}</span>
          <ZTag size="small" :type="r.success ? 'success' : 'danger'">{{ r.success ? '已登出' : '失败' }}</ZTag>
          <span class="text-z-text-secondary" :title="r.account_id">{{ accountLabel(r.account_id) }}</span>
          <span class="account-plan">{{ planLabel(r.plan) }}</span>
          <span>· {{ levelLabel[r.from] }} → 降智（{{ r.model }}）</span>
          <template v-if="r.success">
            <span v-if="r.signed_out > 0">· 登出 {{ r.signed_out }} 台<template v-if="r.cpr_voided">（CPR 令牌已失效）</template></span>
            <span v-else-if="r.cpr_voided">· 已请求登出所有设备（CPR 令牌已失效）</span>
            <span v-else>· 当前无在线设备</span>
          </template>
          <span v-else-if="r.error" class="text-z-warning-text">· {{ r.error }}</span>
        </li>
      </ul>
    </div>

    <p v-if="error" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-error-on-container" role="alert">{{ error }}</p>
    <p v-if="notice" class="m-0 text-z-xs text-z-success" role="status">{{ notice }}</p>

    <div class="flex flex-wrap items-center gap-3">
      <ZButton
        type="primary"
        :loading="saving"
        :disabled="loading || !dirty || missingPlans"
        @click="save"
      >
        {{ dirty || saving ? '保存配置' : '已保存' }}
      </ZButton>
      <span v-if="dirty && view" class="text-z-xs text-z-text-tertiary">有未保存的修改</span>
    </div>
  </div>
</template>
