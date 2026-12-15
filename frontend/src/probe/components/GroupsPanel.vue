<script setup lang="ts">
import type { CprGroup, GroupRule, GroupSyncPreview, GroupsView, Level, Overview } from '../api'
import { ZButton, ZCheckbox, ZDialog, ZInput, ZInputNumber, ZSegmented, ZSelect, ZSwitch, ZTag } from '@codex-proxy/ui'
import { ArrowDown, ArrowUp, Plus, RefreshCw, Trash2 } from '@lucide/vue'
import { computed, onMounted, ref, shallowRef } from 'vue'
import { api } from '../api'
import { dateTime, levelLabel } from '../format'
import { analyzeGroupRules, moveRule } from '../group-rules'

const props = defineProps<{ overview?: Overview | null }>()
const emit = defineEmits<{ changed: [] }>()

interface EditableRule extends GroupRule {
  _uid: number
}

let nextUid = 1
function toEditable(rule: GroupRule): EditableRule {
  return {
    ...rule,
    levels: [...rule.levels],
    plans: rule.plans ? [...rule.plans] : [],
    _uid: nextUid++,
  }
}

function stripRule(rule: GroupRule): GroupRule {
  const base: GroupRule = {
    ...(rule.id ? { id: rule.id } : {}),
    ...(rule.group_id !== undefined ? { group_id: rule.group_id } : {}),
    name: rule.group_id === undefined ? rule.name.trim() : rule.name,
    color: rule.color,
    levels: [...rule.levels],
    plans: [...(rule.plans ?? [])],
    ...(rule.weight !== undefined ? { weight: rule.weight } : {}),
  }
  return base
}

const levels: Level[] = ['ok', 'suspect', 'degraded', 'unknown']
/** 调整记录与预览里显示邮箱或名称，不显示内部账号 ID */
function accountLabel(id: string) {
  const a = props.overview?.accounts.find(x => x.id === id)
  return a ? a.email || a.name : id
}

const colors = [
  { label: '绿', value: '#22C55EFF' },
  { label: '红', value: '#EF4444FF' },
  { label: '黄', value: '#EAB308FF' },
  { label: '蓝', value: '#3B82F6FF' },
  { label: '紫', value: '#8B5CF6FF' },
  { label: '灰', value: '#6B7280FF' },
]
// 常见的 ChatGPT 套餐；再加上 CPR 里账号现有的
const commonPlans = ['free', 'plus', 'prolite', 'pro', 'team', 'business', 'enterprise', 'edu']
const planOptions = computed(() => [...new Set([...commonPlans, ...(view.value?.plans ?? []), ...rules.value.flatMap(r => r.plans ?? [])])]
  .sort((a, b) => (a === 'unknown' ? 1 : 0) - (b === 'unknown' ? 1 : 0) || commonPlans.indexOf(a) - commonPlans.indexOf(b) || a.localeCompare(b)))
function planLabel(plan: string) {
  if (plan === 'unknown')
    return '未知'
  if (plan === 'prolite' || plan === 'pro_lite' || plan === 'pro-lite')
    return 'ProLite'
  return plan.toUpperCase()
}
const kinds = [{ label: '插件新建分组', value: 'owned' }, { label: 'CPR 现有分组', value: 'existing' }]
// 没配过时给一份建议，保存后才生效
const suggested = (): EditableRule[] => [
  toEditable({ name: '测票正常', color: '#22C55EFF', levels: ['ok'] }),
  toEditable({ name: '测票异常', color: '#EF4444FF', levels: ['suspect', 'degraded'] }),
]

const view = shallowRef<GroupsView | null>(null)
const enabled = ref(false)
const rules = ref<EditableRule[]>([])
const cprGroups = shallowRef<CprGroup[]>([])
const cprError = ref('')
const loading = ref(false)
const saving = ref(false)
const error = ref('')
const notice = ref('')

const previewOpen = ref(false)
const previewing = ref(false)
const syncingNow = ref(false)
const preview = shallowRef<GroupSyncPreview | null>(null)
const syncError = ref('')

const groupOptions = computed(() => cprGroups.value.map(g => ({
  label: g.plugin ? `${g.name}（插件新建，不能选）` : g.enabled ? g.name : `${g.name}（已停用）`,
  value: g.id,
  disabled: g.plugin,
})))

const analysis = computed(() => analyzeGroupRules(rules.value, props.overview?.accounts ?? []))

function kind(rule: GroupRule) {
  return rule.group_id === undefined ? 'owned' : 'existing'
}
function setKind(rule: GroupRule, value: string) {
  if (value === 'existing')
    rule.group_id = ''
  else
    delete rule.group_id
}

const snapshot = (on: boolean, list: GroupRule[]) => JSON.stringify({
  on,
  list: list.map(r => ({
    ...stripRule(r),
    levels: [...r.levels].sort(),
    plans: [...(r.plans ?? [])].sort(),
    weight: r.weight ?? null,
  })),
})
const saved = ref('')
/** 和上次保存的不同才能点保存；没配过时建议的规则也算未保存 */
const dirty = computed(() => snapshot(enabled.value, rules.value) !== saved.value)

const syncDisabledReason = computed(() => {
  if (!enabled.value)
    return '请先开启“开启自动分组”'
  if (dirty.value)
    return '有未保存的修改，请先点击保存后再同步'
  if (!rules.value.length || !view.value?.rules.length)
    return '请先添加并保存至少一条自动分组规则'
  return ''
})

function fill(v: GroupsView) {
  view.value = v
  enabled.value = v.enabled
  rules.value = v.rules.length ? v.rules.map(toEditable) : suggested()
  saved.value = snapshot(v.enabled, v.rules)
}

async function loadCprGroups() {
  cprError.value = ''
  try { cprGroups.value = (await api.cprGroups()).groups }
  catch (e) { cprError.value = (e as Error).message }
}

async function load() {
  loading.value = true
  error.value = ''
  notice.value = ''
  try {
    fill(await api.groups())
    await loadCprGroups()
  }
  catch (e) { error.value = (e as Error).message }
  finally { loading.value = false }
}
onMounted(load)

function toggle(rule: GroupRule, level: Level, on: boolean) {
  rule.levels = on ? [...new Set([...rule.levels, level])] : rule.levels.filter(l => l !== level)
}
function togglePlan(rule: GroupRule, plan: string, on: boolean) {
  const plans = rule.plans ?? []
  rule.plans = on ? [...new Set([...plans, plan])] : plans.filter(p => p !== plan)
}
function toggleWeight(rule: GroupRule, on: boolean) {
  if (on)
    rule.weight = rule.weight ?? 1
  else
    delete rule.weight
}
function setWeight(rule: GroupRule, val: number) {
  const rounded = Number.isFinite(val) ? Math.round(val) : 1
  rule.weight = Math.min(100, Math.max(1, rounded))
}
function move(index: number, delta: -1 | 1) {
  rules.value = moveRule(rules.value, index, delta)
}
function add() {
  rules.value.push(toEditable({ name: '', color: '#3B82F6FF', levels: [] }))
}

async function save() {
  error.value = ''
  notice.value = ''
  if (rules.value.some(r => r.group_id === '')) {
    error.value = '请为“CPR 现有分组”的规则选择分组'
    return
  }
  saving.value = true
  try {
    const body = rules.value.map(stripRule)
    fill(await api.saveGroups(enabled.value, body))
    await loadCprGroups()
    emit('changed')
    notice.value = enabled.value
      ? '已保存；之后账号的判定或类型变化时会自动同步，如需立刻对齐全部账号可点「预览并立即同步」'
      : '已保存；自动分组关闭，分组成员和权重保持不变'
  }
  catch (e) { error.value = (e as Error).message }
  finally { saving.value = false }
}

async function openPreview() {
  error.value = ''
  notice.value = ''
  syncError.value = ''
  previewing.value = true
  try {
    preview.value = await api.previewGroups()
    previewOpen.value = true
  }
  catch (e) {
    error.value = (e as Error).message
  }
  finally {
    previewing.value = false
  }
}

async function confirmSync() {
  if (!preview.value || syncingNow.value)
    return
  syncError.value = ''
  syncingNow.value = true
  try {
    const res = await api.syncGroups()
    fill(res.view)
    await loadCprGroups()
    previewOpen.value = false
    emit('changed')
    const warnText = res.warnings.length ? `（${res.warnings.length} 条提示）` : ''
    notice.value = res.affected_accounts > 0
      ? `已完成立即同步：更新 ${res.affected_accounts} 个账号（加入 ${res.add_count} 次，移出 ${res.remove_count} 次，权重调整 ${res.weight_change_count} 个）${warnText}`
      : `已完成立即同步：全部 ${res.total_accounts} 个可探测账号已对齐，无需修改${warnText}`
  }
  catch (e) {
    syncError.value = (e as Error).message
  }
  finally {
    syncingNow.value = false
  }
}
</script>

<template>
  <div class="flex flex-col gap-4 text-z-sm">
    <p class="m-0 text-z-text-secondary">
      按每个账号的<strong>测票当前判定</strong>（单次疑似/降智立即移出原分组并记录快照，连续 3 次恢复正常后自动退回异常组并还原原先的 CPR 分组与权重）和账号类型自动同步 CPR 分组与调度权重，Client Key 绑定对应分组或按权重分发流量即可优先调度正常账号。
    </p>
    <ZSwitch v-model="enabled" label="开启自动分组" :disabled="saving || loading || syncingNow" />
    <div v-if="loading && !view" class="text-z-text-tertiary">正在读取…</div>
    <div v-for="(rule, i) in rules" :key="rule._uid" class="flex flex-col gap-2 rounded-z border border-z-border-secondary p-3" :data-rule="rule.id ?? 'new'">
      <div class="flex flex-wrap items-center gap-2">
        <span class="rule-order-badge">#{{ i + 1 }}</span>
        <ZSegmented v-if="!rule.id" :model-value="kind(rule)" :options="kinds" size="small" :disabled="saving || syncingNow" :aria-label="`第 ${i + 1} 个分组的类型`" @update:model-value="(v: string) => setKind(rule, v)" />
        <span v-else class="text-z-xs text-z-text-tertiary">{{ kind(rule) === 'owned' ? '插件新建分组' : 'CPR 现有分组' }}</span>
        <span v-if="overview" class="rule-stat-pill" title="按当前列表账号的测票当前判定和套餐统计（不含不支持探测的账号）">当前匹配 {{ analysis.perRule[i]?.matchCount ?? 0 }} 个账号</span>
        <span
          v-if="overview && rule.weight !== undefined && (analysis.perRule[i]?.weightOverriddenCount ?? 0) > 0"
          class="rule-stat-pill is-warn"
          title="多条带权重规则同时命中时，列表中靠前的规则优先级更高"
        >权重生效 {{ analysis.perRule[i]?.weightActiveCount ?? 0 }} · 被覆盖 {{ analysis.perRule[i]?.weightOverriddenCount ?? 0 }}</span>
        <span v-else-if="overview && rule.weight !== undefined && (analysis.perRule[i]?.matchCount ?? 0) > 0" class="rule-stat-pill is-accent">权重生效 {{ analysis.perRule[i]?.weightActiveCount ?? 0 }}</span>
        <span class="flex-1" />
        <div class="flex items-center gap-1">
          <button
            type="button" class="rule-icon-btn" :disabled="saving || syncingNow || i === 0" :aria-label="`上移规则 ${rule.name || i + 1}`"
            title="上移（提高权重优先级）" @click="move(i, -1)"
          >
            <ArrowUp :size="14" aria-hidden="true" />
          </button>
          <button
            type="button" class="rule-icon-btn" :disabled="saving || syncingNow || i === rules.length - 1" :aria-label="`下移规则 ${rule.name || i + 1}`"
            title="下移（降低权重优先级）" @click="move(i, 1)"
          >
            <ArrowDown :size="14" aria-hidden="true" />
          </button>
          <button type="button" class="rule-icon-btn is-danger" :disabled="saving || syncingNow" :aria-label="`删除分组 ${rule.name || i + 1}`" @click="rules.splice(i, 1)">
            <Trash2 :size="14" aria-hidden="true" /> 删除
          </button>
        </div>
      </div>
      <div v-if="kind(rule) === 'owned' && rule.id" class="flex flex-wrap items-center gap-2">
        <span class="inline-block size-3 shrink-0 rounded-full" :style="{ backgroundColor: rule.color }" aria-hidden="true" />
        <span class="font-medium">{{ rule.name }}</span>
        <span class="text-z-xs text-z-text-tertiary">名称和颜色在 CPR 的分组管理里改</span>
      </div>
      <div v-else-if="kind(rule) === 'owned'" class="flex flex-wrap items-center gap-2">
        <ZInput v-model="rule.name" placeholder="分组名" class="min-w-40 flex-1" :disabled="saving || !!rule.id" :aria-label="`第 ${i + 1} 个分组的名称`" />
        <span class="inline-block size-3 shrink-0 rounded-full" :style="{ backgroundColor: rule.color }" aria-hidden="true" />
        <ZSelect v-model="rule.color" :options="colors" class="w-24" :disabled="saving || !!rule.id" :aria-label="`第 ${i + 1} 个分组的颜色`" />
      </div>
      <div v-else class="flex flex-col gap-1">
        <ZSelect v-if="!rule.id" v-model="rule.group_id" :options="groupOptions" filterable placeholder="选择 CPR 分组" :disabled="saving" :aria-label="`第 ${i + 1} 个规则的 CPR 分组`" />
        <span v-else class="flex items-center gap-2"><span class="inline-block size-3 rounded-full" :style="{ backgroundColor: rule.color }" aria-hidden="true" />{{ rule.name }}</span>
        <span class="text-z-xs text-z-text-tertiary">经 CPR 管理接口调整：只在判定或类型变化（或手动同步）时加入或移出该规则对应分组，原有手动分组保留</span>
      </div>
      <div class="flex flex-wrap items-center gap-3">
        <span class="text-z-xs text-z-text-secondary">判定为</span>
        <ZCheckbox v-for="l in levels" :key="l" :model-value="rule.levels.includes(l)" :label="levelLabel[l]" :disabled="saving || syncingNow" @update:model-value="(on: boolean) => toggle(rule, l, on)" />
        <span class="text-z-xs text-z-text-tertiary">的账号进这个组</span>
      </div>
      <div class="flex flex-wrap items-center gap-3">
        <span class="text-z-xs text-z-text-secondary">账号类型</span>
        <ZCheckbox v-for="p in planOptions" :key="p" :model-value="(rule.plans ?? []).includes(p)" :label="planLabel(p)" :disabled="saving || syncingNow" @update:model-value="(on: boolean) => togglePlan(rule, p, on)" />
        <span class="text-z-xs text-z-text-tertiary">{{ rule.plans?.length ? '两个条件都符合才进组' : '不选表示全部类型' }}</span>
      </div>
      <div class="flex flex-wrap items-center gap-3">
        <span class="text-z-xs text-z-text-secondary">调度权重</span>
        <ZCheckbox :model-value="rule.weight !== undefined" label="入组时设置账号权重" :disabled="saving || syncingNow" @update:model-value="(on: boolean) => toggleWeight(rule, on)" />
        <ZInputNumber
          v-if="rule.weight !== undefined"
          :model-value="rule.weight"
          :min="1"
          :max="100"
          :step="1"
          :precision="0"
          size="small"
          class="w-32"
          :disabled="saving || syncingNow"
          :aria-label="`第 ${i + 1} 条规则的账号权重`"
          @update:model-value="(v: number) => setWeight(rule, v)"
        />
        <span class="text-z-xs text-z-text-tertiary">{{ rule.weight !== undefined ? '范围 1–100；离开规则且未命中其他带权重规则时保留当前权重' : '不勾选则保持账号现有权重不变' }}</span>
      </div>
      <p v-if="rule.id && view?.status.rules[rule.id]" class="m-0 text-z-xs" :class="view.status.rules[rule.id]!.error ? 'text-z-warning-text' : 'text-z-text-tertiary'">
        <template v-if="view.status.rules[rule.id]!.error">{{ view.status.rules[rule.id]!.error }}</template>
        <template v-else>CPR 分组“{{ view.status.rules[rule.id]!.group_name }}”</template>
      </p>
      <p v-else-if="!rule.id && kind(rule) === 'owned'" class="m-0 text-z-xs text-z-text-tertiary">保存后在 CPR 新建这个空分组，之后账号条件变化或手动同步时调整成员</p>
    </div>

    <div v-if="analysis.weightConflicts.length" class="rule-conflict-banner" role="status">
      <div class="font-medium">检测到重叠规则均设置了权重（按从上到下顺序取第一条命中的权重生效）</div>
      <ul class="m-0 flex list-disc flex-col gap-1 pl-4 text-z-xs">
        <li v-for="(c, idx) in analysis.weightConflicts" :key="idx">
          #{{ c.winnerIndex + 1 }}「{{ c.winnerName }}」(权重 {{ c.winnerWeight }}) 优先于 #{{ c.overriddenIndex + 1 }}「{{ c.overriddenName }}」(权重 {{ c.overriddenWeight }}) · {{ c.shadowed ? '条件完全覆盖后者' : '部分条件重叠' }}<template v-if="c.overlapAccountCount"> · 当前重叠 {{ c.overlapAccountCount }} 个账号</template>
        </li>
      </ul>
    </div>

    <p v-if="cprError" class="m-0 rounded-z bg-z-warning-container px-3 py-2 text-z-warning-on-container">读不到 CPR 的分组：{{ cprError }}</p>
    <div class="flex flex-wrap items-center gap-3">
      <ZButton size="small" :disabled="saving || syncingNow || rules.length >= (view?.max_rules ?? 8)" @click="add">
        <Plus :size="14" aria-hidden="true" /> 添加分组
      </ZButton>
      <span v-if="view?.status.synced_ms" class="text-z-xs text-z-text-tertiary">上次同步 {{ dateTime(view.status.synced_ms) }}</span>
    </div>
    <p class="m-0 text-z-xs text-z-text-tertiary">
      后台只在账号的测票当前判定或账号类型变化时增量调整，不会主动覆盖 CPR 里的手动改动；如需按现有判定与套餐立刻对齐全量账号（含新建规则或补齐历史账号），保存后点击「预览并立即同步」。不支持探测的账号不处理。
    </p>
    <div v-if="view?.status.changes?.length" class="flex flex-col gap-1">
      <span class="text-z-xs font-medium text-z-text-secondary">最近的调整</span>
      <ul class="m-0 flex max-h-40 list-none flex-col gap-1 overflow-auto p-0 text-z-xs text-z-text-tertiary">
        <li v-for="(c, i) in view.status.changes" :key="i" class="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
          <span>{{ dateTime(c.at_ms) }}</span>
          <ZTag v-if="c.source === 'manual'" size="small">手动同步</ZTag>
          <span class="text-z-text-secondary" :title="c.account_id">{{ accountLabel(c.account_id) }}</span>
          <span>· {{ c.from === c.to ? levelLabel[c.to] : `${levelLabel[c.from]} → ${levelLabel[c.to]}` }}</span>
          <template v-if="c.from_plan && c.to_plan && c.from_plan !== c.to_plan">
            <span>· 套餐 {{ planLabel(c.from_plan) }} → {{ planLabel(c.to_plan) }}</span>
          </template>
          <template v-if="c.added.length"><span>· 加入 {{ c.added.join('、') }}</span></template>
          <template v-if="c.removed.length"><span>· 移出 {{ c.removed.join('、') }}</span></template>
          <template v-if="c.weight_to !== undefined"><span>· 权重 {{ c.weight_from ?? '原值' }} → {{ c.weight_to }}</span></template>
          <template v-if="!c.added.length && !c.removed.length && c.weight_to === undefined"><span>· 没有分组或权重需要变</span></template>
        </li>
      </ul>
    </div>
    <p v-if="view?.status.error" class="m-0 rounded-z bg-z-warning-container px-3 py-2 text-z-warning-on-container">{{ view.status.error }}</p>
    <p v-if="error" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-error-on-container" role="alert">{{ error }}</p>
    <p v-if="notice" class="m-0 text-z-xs text-z-success" role="status">{{ notice }}</p>
    <div class="flex flex-wrap items-center gap-3">
      <ZButton type="primary" :loading="saving" :disabled="loading || syncingNow || !dirty" @click="save">{{ dirty || saving ? '保存自动分组' : '已保存' }}</ZButton>
      <ZButton
        :loading="previewing"
        :disabled="loading || saving || syncingNow || !!syncDisabledReason"
        :title="syncDisabledReason || '只读预览当前所有可探测账号的分组和权重变更，确认后立即执行同步'"
        @click="openPreview"
      >
        <RefreshCw :size="14" aria-hidden="true" /> 预览并立即同步
      </ZButton>
      <span v-if="dirty && view" class="text-z-xs text-z-text-tertiary">有未保存的修改</span>
    </div>

    <ZDialog
      v-model="previewOpen"
      title="预览立即同步"
      width="44rem"
      :close-on-click-modal="!syncingNow"
      :close-on-press-escape="!syncingNow"
      :before-close="() => !syncingNow"
    >
      <div v-if="preview" class="flex flex-col gap-3 text-z-sm">
        <div class="sync-preview-summary">
          <div class="sync-summary-tile"><span>检查账号</span><strong class="tabular-nums">{{ preview.total_accounts }}</strong></div>
          <div class="sync-summary-tile"><span>待调整</span><strong class="tabular-nums">{{ preview.affected_accounts }}</strong></div>
          <div class="sync-summary-tile"><span>加 / 移出</span><strong class="tabular-nums">+{{ preview.add_count }} / -{{ preview.remove_count }}</strong></div>
          <div class="sync-summary-tile"><span>权重调整</span><strong class="tabular-nums">{{ preview.weight_change_count }}</strong></div>
        </div>
        <div v-if="preview.warnings.length" class="rule-conflict-banner">
          <ul class="m-0 flex list-disc flex-col gap-1 pl-4 text-z-xs">
            <li v-for="(w, wi) in preview.warnings" :key="wi">{{ w }}</li>
          </ul>
        </div>
        <p v-if="!preview.items.length" class="m-0 rounded-z bg-z-fill-quaternary px-3 py-4 text-center text-z-xs text-z-text-secondary">
          所有可探测账号当前的分组和权重都已符合规则，无需调整。
        </p>
        <ul v-else class="batch-list sync-preview-list">
          <li v-for="item in preview.items" :key="item.account_id" class="sync-preview-item">
            <div class="flex flex-wrap items-center gap-2">
              <span class="font-medium text-z-text" :title="item.account_id">{{ accountLabel(item.account_id) }}</span>
              <span class="account-plan">{{ planLabel(item.plan) }}</span>
              <span class="probe-verdict-pill text-z-xs" :data-state="item.level">
                <i class="probe-state-dot" :data-state="item.level" aria-hidden="true" />
                {{ levelLabel[item.level] }}
              </span>
            </div>
            <div class="flex flex-wrap items-center gap-1.5 text-z-xs">
              <span v-for="g in item.added" :key="`add-${g}`" class="sync-diff-chip is-add">+ {{ g }}</span>
              <span v-for="g in item.removed" :key="`rm-${g}`" class="sync-diff-chip is-remove">- {{ g }}</span>
              <span v-if="item.weight_to !== undefined" class="sync-diff-chip is-weight">权重 {{ item.weight_from ?? 1 }} → {{ item.weight_to }}</span>
            </div>
          </li>
        </ul>
        <p class="m-0 text-z-xs text-z-text-tertiary">
          只会调整当前规则涉及的分组与命中权重规则的账号，手动加的其他分组及未命中权重规则账号的原权重保持不变。
        </p>
        <p v-if="syncError" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-error-on-container" role="alert">{{ syncError }}</p>
      </div>
      <template #footer>
        <ZButton :disabled="syncingNow" @click="previewOpen = false">{{ preview?.items.length ? '取消' : '关闭' }}</ZButton>
        <ZButton type="primary" :loading="syncingNow" :disabled="!preview?.items.length" @click="confirmSync">
          {{ syncingNow ? '同步中…' : `确认同步 ${preview?.affected_accounts ?? 0} 个账号` }}
        </ZButton>
      </template>
    </ZDialog>
  </div>
</template>
