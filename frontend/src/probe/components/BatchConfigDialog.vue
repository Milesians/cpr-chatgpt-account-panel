<script setup lang="ts">
import type { Account, BatchUpdateAccountsPayload } from '../../api'
import type { ImportProxy } from '../../login/client'
import type { AccountLoginStatus } from '../../login/helpers'
import type { Config, CprGroup, Method, Models, SchedulePatch } from '../api'
import type { BatchSettingsResult, TriState } from '../batch-settings'
import { ZButton, ZCheckbox, ZDialog, ZInputNumber, ZSegmented, ZSelect } from '@codex-proxy/ui'
import { computed, ref, watch } from 'vue'
import { api as panelApi } from '../../api'
import { loginApi } from '../../login/client'
import { api, methodLabel } from '../api'
import { canSubmitBatchSettings, summarizeAccountSelection, summarizeAutoLoginSelection } from '../batch-settings'
import { defaultModels } from '../probe-models'

const props = defineProps<{
  accountIds: string[]
  models: Models | null
  loginInfo: Map<string, AccountLoginStatus> | null
  config?: Config | null
  accounts?: Map<string, Account>
  singleMode?: boolean
}>()
const emit = defineEmits<{
  done: [result: BatchSettingsResult]
  partialSaved: [result: BatchSettingsResult]
}>()
const open = defineModel<boolean>({ default: false })

const triOptions: { label: string, value: TriState }[] = [
  { label: '保持原值', value: 'keep' },
  { label: '开启', value: 'on' },
  { label: '关闭', value: 'off' },
]

const enableOptions: { label: string, value: TriState }[] = [
  { label: '保持原值', value: 'keep' },
  { label: '启用', value: 'on' },
  { label: '停用', value: 'off' },
]

const autoLogin = ref<TriState>('keep')
// 只有测票能自动探测
const method = ref<Method>('turnstate')
const probeEnabled = ref<TriState>('keep')
const model = ref('')
const changeInterval = ref(false)
const interval = ref(60)

// 代理、分组与状态
const proxyId = ref('__keep__')
const accountEnabled = ref<TriState>('keep')
const addGroupIds = ref<string[]>([])
const removeGroupIds = ref<string[]>([])

const proxies = ref<ImportProxy[]>([])
const loadingProxies = ref(false)
const proxiesError = ref('')
const groups = ref<CprGroup[]>([])
const loadingGroups = ref(false)
const groupsError = ref('')

const saving = ref(false)
const error = ref('')
let metaSeq = 0

const modelOptions = computed(() => {
  const ids = new Set([defaultModels[method.value], ...(props.models?.cpr ?? []), ...(props.models?.bank ?? []).map(m => m.id)])
  return [{ label: '保持各账号原模型', value: '' }, ...[...ids].sort().map(value => ({ label: value, value }))]
})

const groupOptions = computed(() => groups.value.map(g => ({
  label: g.plugin ? `${g.name}（自动分组，不可选）` : g.enabled ? g.name : `${g.name}（已停用）`,
  value: g.id,
  disabled: g.plugin,
})))

watch(addGroupIds, (next) => {
  if (!next.length || !removeGroupIds.value.length)
    return
  const added = new Set(next)
  if (removeGroupIds.value.some(id => added.has(id)))
    removeGroupIds.value = removeGroupIds.value.filter(id => !added.has(id))
})

watch(removeGroupIds, (next) => {
  if (!next.length || !addGroupIds.value.length)
    return
  const removed = new Set(next)
  if (addGroupIds.value.some(id => removed.has(id)))
    addGroupIds.value = addGroupIds.value.filter(id => !removed.has(id))
})

const autoLoginStats = computed(() => summarizeAutoLoginSelection(props.accountIds, props.loginInfo))
const accountStats = computed(() => summarizeAccountSelection(props.accountIds, props.accounts))
const hasAutoLoginChange = computed(() => autoLogin.value !== 'keep')
const hasProbeChange = computed(() => probeEnabled.value !== 'keep' || !!model.value || changeInterval.value)
const hasAccountChange = computed(() =>
  proxyId.value !== '__keep__'
  || accountEnabled.value !== 'keep'
  || addGroupIds.value.length > 0
  || removeGroupIds.value.length > 0,
)
const hasGroupConflict = computed(() => {
  const removeSet = new Set(removeGroupIds.value)
  return addGroupIds.value.some(id => removeSet.has(id))
})
const changedSections = computed(() =>
  Number(hasAutoLoginChange.value) + Number(hasProbeChange.value) + Number(hasAccountChange.value),
)
const submitState = computed(() => canSubmitBatchSettings({
  accountCount: props.accountIds.length,
  autoLogin: autoLogin.value,
  hasProbeChange: hasProbeChange.value,
  hasAccountChange: hasAccountChange.value,
  hasGroupConflict: hasGroupConflict.value,
  autoLoginStats: autoLoginStats.value,
}))

async function loadMeta() {
  const seq = ++metaSeq
  loadingProxies.value = true
  loadingGroups.value = true
  proxiesError.value = ''
  groupsError.value = ''

  const loadP = loginApi.proxies()
    .then((r) => {
      if (seq === metaSeq)
        proxies.value = r.proxies
    })
    .catch((e: Error) => {
      if (seq === metaSeq)
        proxiesError.value = e.message
    })
    .finally(() => {
      if (seq === metaSeq)
        loadingProxies.value = false
    })

  const loadG = api.cprGroups()
    .then((r) => {
      if (seq === metaSeq)
        groups.value = r.groups
    })
    .catch((e: Error) => {
      if (seq === metaSeq)
        groupsError.value = e.message
    })
    .finally(() => {
      if (seq === metaSeq)
        loadingGroups.value = false
    })

  await Promise.all([loadP, loadG])
}

function reset() {
  autoLogin.value = 'keep'
  probeEnabled.value = 'keep'
  model.value = ''
  changeInterval.value = false
  interval.value = 60
  proxyId.value = '__keep__'
  accountEnabled.value = 'keep'
  addGroupIds.value = []
  removeGroupIds.value = []
  error.value = ''
}

watch(open, (value) => {
  if (value) {
    reset()
    void loadMeta()
  }
})

async function save() {
  if (!submitState.value.canSubmit || saving.value)
    return
  saving.value = true
  error.value = ''

  const wantAutoLogin = hasAutoLoginChange.value
  const wantProbe = hasProbeChange.value
  const wantAccount = hasAccountChange.value
  const result: BatchSettingsResult = {}
  const succeededLabels: string[] = []
  const failedMessages: string[] = []

  if (wantAutoLogin) {
    try {
      const res = await loginApi.batchAutoLogin(props.accountIds, autoLogin.value === 'on')
      result.autoLogin = {
        enabled: res.enabled,
        updated: res.updated,
        changed: res.changed,
        skippedNoPassword: res.skippedNoPassword,
      }
      succeededLabels.push('自动重登')
    }
    catch (e) {
      failedMessages.push(`自动重登：${(e as Error).message}`)
    }
  }

  if (wantProbe) {
    const patch: SchedulePatch = {}
    if (probeEnabled.value !== 'keep')
      patch.enabled = probeEnabled.value === 'on'
    if (model.value)
      patch.model = model.value
    if (changeInterval.value)
      patch.interval_minutes = interval.value
    try {
      const res = await api.batchSchedule(props.accountIds, method.value, patch)
      result.probe = { updated: res.updated, method: method.value }
      succeededLabels.push('自动测票')
    }
    catch (e) {
      failedMessages.push(`自动测票：${(e as Error).message}`)
    }
  }

  if (wantAccount) {
    const payload: BatchUpdateAccountsPayload = { accountIds: props.accountIds }
    let proxyLabel: string | undefined
    if (proxyId.value !== '__keep__') {
      payload.outboundProxyId = proxyId.value
      proxyLabel = proxyId.value === ''
        ? '直连'
        : (proxies.value.find(p => p.id === proxyId.value)?.name || proxyId.value)
    }
    if (accountEnabled.value !== 'keep')
      payload.enabled = accountEnabled.value === 'on'
    if (addGroupIds.value.length)
      payload.addGroupIds = [...new Set(addGroupIds.value)]
    if (removeGroupIds.value.length)
      payload.removeGroupIds = [...new Set(removeGroupIds.value)]

    try {
      const res = await panelApi.batchUpdateAccounts(payload)
      result.account = {
        updated: res.updated,
        ...(proxyLabel !== undefined ? { proxyLabel } : {}),
        ...(accountEnabled.value !== 'keep' ? { enabled: accountEnabled.value === 'on' } : {}),
        ...(payload.addGroupIds?.length ? { addedGroups: payload.addGroupIds.length } : {}),
        ...(payload.removeGroupIds?.length ? { removedGroups: payload.removeGroupIds.length } : {}),
        groupsChanged: res.groupsChanged,
      }
      succeededLabels.push('代理、分组与状态')
    }
    catch (e) {
      failedMessages.push(`代理、分组与状态：${(e as Error).message}`)
    }
  }

  saving.value = false

  if (!failedMessages.length) {
    open.value = false
    emit('done', result)
    return
  }

  if (succeededLabels.length) {
    if (result.autoLogin)
      autoLogin.value = 'keep'
    if (result.probe) {
      probeEnabled.value = 'keep'
      model.value = ''
      changeInterval.value = false
    }
    if (result.account) {
      proxyId.value = '__keep__'
      accountEnabled.value = 'keep'
      addGroupIds.value = []
      removeGroupIds.value = []
    }
    emit('partialSaved', result)
    error.value = `已保存${succeededLabels.join('、')}，但部分设置保存失败：${failedMessages.join('；')}`
    return
  }

  error.value = failedMessages.join('；')
}
</script>

<template>
  <ZDialog
    v-model="open"
    :title="singleMode ? '账号设置' : '批量设置'"
    width="42rem"
    :close-on-click-modal="!saving"
    :close-on-press-escape="!saving"
    :before-close="() => !saving"
  >
    <div class="flex flex-col gap-4 text-z-sm">
      <div class="flex flex-col gap-1">
        <p class="m-0 text-z-text-secondary">
          <template v-if="singleMode">
            只修改下方指定的项目，其他设置保持当前账号原值。
          </template>
          <template v-else>
            已选择 {{ accountIds.length }} 个账号。只修改下方指定的项目，其他设置保持各账号原值。
          </template>
        </p>
        <p v-if="autoLoginStats || accountStats" class="m-0 text-z-xs text-z-text-tertiary">
          <template v-if="autoLoginStats">
            已存密码 {{ autoLoginStats.withPassword }} 个 · 当前已开自动重登 {{ autoLoginStats.alreadyEnabled }} 个
          </template>
          <template v-if="accountStats?.disabled">
            <template v-if="autoLoginStats"> · </template>已停用 {{ accountStats.disabled }} 个
          </template>
          <template v-if="accountStats?.proxyWarning">
            <template v-if="autoLoginStats || accountStats?.disabled"> · </template>代理异常 {{ accountStats.proxyWarning }} 个
          </template>
          <template v-if="changedSections">
            <template v-if="autoLoginStats || accountStats?.disabled || accountStats?.proxyWarning"> · </template>已修改 {{ changedSections }} 项
          </template>
        </p>
      </div>

      <section class="batch-section" :data-dirty="hasAutoLoginChange || undefined">
        <div class="batch-section-head">
          <h3 class="batch-section-title">自动重登</h3>
          <span v-if="hasAutoLoginChange" class="batch-dirty-badge">已修改</span>
        </div>
        <label class="flex flex-col gap-2">
          <span class="font-medium">401 / 令牌过期时自动重登一次</span>
          <ZSegmented v-model="autoLogin" :options="triOptions" aria-label="批量自动重登开关" :disabled="saving" />
        </label>
        <template v-if="autoLogin === 'on'">
          <template v-if="autoLoginStats">
            <p v-if="autoLoginStats.withPassword === 0" class="m-0 text-z-xs text-z-warning-text">
              所选 {{ accountIds.length }} 个账号均未保存密码，无法开启自动重登。
            </p>
            <p v-else-if="autoLoginStats.withoutPassword > 0" class="m-0 text-z-xs text-z-warning-text">
              将跳过 {{ autoLoginStats.withoutPassword }} 个未存密码的账号，为其余 {{ autoLoginStats.withPassword }} 个账号开启自动重登。
            </p>
            <p v-if="autoLoginStats.disabledWithPassword > 0" class="m-0 text-z-xs text-z-text-tertiary">
              其中 {{ autoLoginStats.disabledWithPassword }} 个账号在 CPR 已停用，重新启用后才会自动重登。
            </p>
          </template>
          <p v-if="config && !config.probe_maintenance_enabled" class="m-0 text-z-xs text-z-text-tertiary">
            提示：插件设置里的「运行探测后台任务」尚未开启，开启后自动重登才会实际执行。
          </p>
        </template>
        <p v-else-if="autoLogin === 'off'" class="m-0 text-z-xs text-z-text-tertiary">
          关闭后，这些账号在凭据过期或遇 401 时不再自动尝试登录。
        </p>
        <p v-else class="m-0 text-z-xs text-z-text-tertiary">
          需已保存密码；同一份失效凭据最多自动尝试登录一次。
        </p>
      </section>

      <section class="batch-section" :data-dirty="hasProbeChange || undefined">
        <div class="batch-section-head">
          <h3 class="batch-section-title">自动测票</h3>
          <span v-if="hasProbeChange" class="batch-dirty-badge">已修改</span>
        </div>
        <label class="flex flex-col gap-2">
          <span class="font-medium">自动探测</span>
          <ZSegmented v-model="probeEnabled" :options="triOptions" aria-label="批量自动探测开关" :disabled="saving" />
        </label>
        <label class="flex flex-col gap-2">
          <span class="font-medium">探测模型</span>
          <ZSelect v-model="model" :options="modelOptions" filterable :disabled="saving" aria-label="批量探测模型" />
          <span class="text-z-xs text-z-text-tertiary">{{ methodLabel[method] }}默认模型：{{ defaultModels[method] }}</span>
        </label>
        <div class="flex flex-wrap items-center gap-3">
          <ZCheckbox v-model="changeInterval" label="修改自动探测间隔" :disabled="saving" />
          <ZInputNumber v-if="changeInterval" v-model="interval" :min="1" :max="10080" unit="分钟" :disabled="saving" aria-label="批量探测间隔" />
        </div>
        <p v-if="probeEnabled === 'on' && config && (!config.probe_maintenance_enabled || !config.probe_enabled)" class="m-0 text-z-xs text-z-text-tertiary">
          提示：插件设置里需同时开启「运行探测后台任务」和「发出真实探测」，自动测票才会实际执行。
        </p>
      </section>

      <section class="batch-section" :data-dirty="hasAccountChange || undefined">
        <div class="batch-section-head">
          <h3 class="batch-section-title">代理、分组与状态</h3>
          <span v-if="hasAccountChange" class="batch-dirty-badge">已修改</span>
        </div>

        <p v-if="proxiesError" class="m-0 text-z-xs text-z-warning-text">
          读不到 CPR 代理：{{ proxiesError }}
        </p>
        <p v-if="groupsError" class="m-0 text-z-xs text-z-warning-text">
          读不到 CPR 分组：{{ groupsError }}
        </p>

        <div class="form-grid">
          <label class="form-field">
            <span class="font-medium text-z-text">绑定代理</span>
            <select v-model="proxyId" class="cp-select" aria-label="批量绑定代理" :disabled="saving || loadingProxies">
              <option value="__keep__">保持各账号原代理</option>
              <option value="">直连（不使用代理）</option>
              <option v-for="p in proxies" :key="p.id" :value="p.id" :disabled="!p.enabled">
                {{ p.name || p.id }}{{ p.enabled ? '' : '（已停用）' }}
              </option>
            </select>
          </label>

          <div class="form-field">
            <span class="font-medium text-z-text">账号状态</span>
            <ZSegmented v-model="accountEnabled" :options="enableOptions" aria-label="批量账号状态" :disabled="saving" />
          </div>

          <div class="form-field">
            <span class="font-medium text-z-text">加入分组</span>
            <ZSelect
              v-model="addGroupIds"
              :options="groupOptions"
              multiple
              filterable
              clearable
              :loading="loadingGroups"
              :disabled="saving"
              :placeholder="loadingGroups ? '正在读取分组…' : groupOptions.length ? '可选，选择要加入的分组' : 'CPR 里暂无分组'"
              aria-label="批量加入分组"
            />
          </div>

          <div class="form-field">
            <span class="font-medium text-z-text">移出分组</span>
            <ZSelect
              v-model="removeGroupIds"
              :options="groupOptions"
              multiple
              filterable
              clearable
              :loading="loadingGroups"
              :disabled="saving"
              :placeholder="loadingGroups ? '正在读取分组…' : groupOptions.length ? '可选，选择要移出的分组' : 'CPR 里暂无分组'"
              aria-label="批量移出分组"
            />
          </div>
        </div>

        <p class="m-0 text-z-xs text-z-text-tertiary">
          分组调整采用增量方式，保留各账号原有的其他分组及自动分组。
        </p>
      </section>

      <p v-if="error" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-error-on-container" role="alert">
        {{ error }}
      </p>
    </div>
    <template #footer>
      <ZButton :disabled="saving" @click="open = false">取消</ZButton>
      <ZButton type="primary" :loading="saving" :disabled="!submitState.canSubmit" :title="submitState.disabledReason" @click="save">
        {{ singleMode ? '保存设置' : `应用到 ${accountIds.length} 个账号` }}
      </ZButton>
    </template>
  </ZDialog>
</template>
