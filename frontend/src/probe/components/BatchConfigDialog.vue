<script setup lang="ts">
import type { AccountLoginStatus } from '../../login/helpers'
import type { Config, Method, Models, SchedulePatch } from '../api'
import type { BatchSettingsResult, TriState } from '../batch-settings'
import { ZButton, ZCheckbox, ZDialog, ZInputNumber, ZSegmented, ZSelect } from '@codex-proxy/ui'
import { computed, ref, watch } from 'vue'
import { loginApi } from '../../login/client'
import { api, methodLabel } from '../api'
import { canSubmitBatchSettings, summarizeAutoLoginSelection } from '../batch-settings'
import { defaultModels } from '../probe-models'

const props = defineProps<{
  accountIds: string[]
  models: Models | null
  loginInfo: Map<string, AccountLoginStatus> | null
  config?: Config | null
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

const autoLogin = ref<TriState>('keep')
// 只有测票能自动探测
const method = ref<Method>('turnstate')
const probeEnabled = ref<TriState>('keep')
const model = ref('')
const changeInterval = ref(false)
const interval = ref(60)
const saving = ref(false)
const error = ref('')

const modelOptions = computed(() => {
  const ids = new Set([defaultModels[method.value], ...(props.models?.cpr ?? []), ...(props.models?.bank ?? []).map(m => m.id)])
  return [{ label: '保持各账号原模型', value: '' }, ...[...ids].sort().map(value => ({ label: value, value }))]
})

const autoLoginStats = computed(() => summarizeAutoLoginSelection(props.accountIds, props.loginInfo))
const hasAutoLoginChange = computed(() => autoLogin.value !== 'keep')
const hasProbeChange = computed(() => probeEnabled.value !== 'keep' || !!model.value || changeInterval.value)
const changedSections = computed(() => Number(hasAutoLoginChange.value) + Number(hasProbeChange.value))
const submitState = computed(() => canSubmitBatchSettings({
  accountCount: props.accountIds.length,
  autoLogin: autoLogin.value,
  hasProbeChange: hasProbeChange.value,
  autoLoginStats: autoLoginStats.value,
}))

function reset() {
  autoLogin.value = 'keep'
  probeEnabled.value = 'keep'
  model.value = ''
  changeInterval.value = false
  interval.value = 60
  error.value = ''
}

watch(open, (value) => {
  if (value)
    reset()
})

async function save() {
  if (!submitState.value.canSubmit || saving.value)
    return
  saving.value = true
  error.value = ''

  const wantAutoLogin = hasAutoLoginChange.value
  const wantProbe = hasProbeChange.value
  const result: BatchSettingsResult = {}
  let autoLoginErr = ''
  let probeErr = ''

  if (wantAutoLogin) {
    try {
      const res = await loginApi.batchAutoLogin(props.accountIds, autoLogin.value === 'on')
      result.autoLogin = {
        enabled: res.enabled,
        updated: res.updated,
        changed: res.changed,
        skippedNoPassword: res.skippedNoPassword,
      }
    }
    catch (e) {
      autoLoginErr = (e as Error).message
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
    }
    catch (e) {
      probeErr = (e as Error).message
    }
  }

  saving.value = false

  if (!autoLoginErr && !probeErr) {
    open.value = false
    emit('done', result)
    return
  }

  if (result.autoLogin || result.probe) {
    if (result.autoLogin)
      autoLogin.value = 'keep'
    if (result.probe) {
      probeEnabled.value = 'keep'
      model.value = ''
      changeInterval.value = false
    }
    emit('partialSaved', result)
    error.value = result.autoLogin
      ? `自动重登已保存，但自动测票保存失败：${probeErr}`
      : `自动测票已保存，但自动重登保存失败：${autoLoginErr}`
    return
  }

  error.value = [autoLoginErr, probeErr].filter(Boolean).join('；')
}
</script>

<template>
  <ZDialog v-model="open" title="批量设置" width="36rem" :close-on-click-modal="!saving" :close-on-press-escape="!saving" :before-close="() => !saving">
    <div class="flex flex-col gap-4 text-z-sm">
      <div class="flex flex-col gap-1">
        <p class="m-0 text-z-text-secondary">
          已选择 {{ accountIds.length }} 个账号。只修改下方指定的项目，其他设置保持各账号原值。
        </p>
        <p v-if="autoLoginStats" class="m-0 text-z-xs text-z-text-tertiary">
          已存密码 {{ autoLoginStats.withPassword }} 个 · 当前已开自动重登 {{ autoLoginStats.alreadyEnabled }} 个<template v-if="changedSections"> · 已修改 {{ changedSections }} 项</template>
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

      <p v-if="error" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-error-on-container" role="alert">
        {{ error }}
      </p>
    </div>
    <template #footer>
      <ZButton :disabled="saving" @click="open = false">取消</ZButton>
      <ZButton type="primary" :loading="saving" :disabled="!submitState.canSubmit" :title="submitState.disabledReason" @click="save">
        应用到 {{ accountIds.length }} 个账号
      </ZButton>
    </template>
  </ZDialog>
</template>
