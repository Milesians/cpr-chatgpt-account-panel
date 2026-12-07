<script setup lang="ts">
import type { ApiError } from '../api'
import type { CprGroup } from '../probe/api'
import type { ImportProxy } from './client'
import type {
  LoginChoice,
  PasteReport,
  QueuedImportTask,
} from './helpers'
import { ZButton, ZSelect, ZTag } from '@codex-proxy/ui'
import {
  Check,
  Copy,
  Eraser,
  ExternalLink,
  Link2,
  Play,
  RotateCcw,
  Square,
} from '@lucide/vue'
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { canOpenExternal, openExternal } from '../api'
import { copyText, selectField } from '../clipboard'
import { api as probeApi } from '../probe/api'
import { loginApi } from './client'
import {
  buildImportQueue,
  formatImportSuccessMessage,
  formatLoginError,
  loginChoices,
  needsManualOAuth,
  resolveImportAction,
  validateSelectedImportGroups,
} from './helpers'

const emit = defineEmits<{ accountsChanged: [], openAccount: [accountId: string] }>()

interface ImportExecutionState {
  status: 'idle' | 'running' | 'ok' | 'error'
  accountId?: string
  code?: string
  message?: string
  /** 多个工作区或组织时可点选的候选 */
  choices?: LoginChoice[]
}

// null 表示尚未选择，空字符串表示明确直连。
const proxies = ref<ImportProxy[]>([])
const proxyId = ref<string | null>(null)
const loadingProxies = ref(false)
const proxiesError = ref('')

// CPR 分组（可选多选，自动分组由插件维护不可选）与自动重登开关
const groups = ref<CprGroup[]>([])
const selectedGroupIds = ref<string[]>([])
const loadingGroups = ref(false)
const groupsError = ref('')
const autoLoginEnabled = ref(false)

// 快速导入状态
const pasteText = ref('')
const includeExistingUpdates = ref(false)
const previewing = ref(false)
const previewReport = ref<PasteReport | null>(null)
const importing = ref(false)
const stopRequested = ref(false)
const importProgress = ref({ done: 0, total: 0 })
const rowStates = ref<Record<number, ImportExecutionState>>({})
const importError = ref('')
const importNotice = ref('')

// 导入行手动登录（在触发行原地展开）
const manualTarget = ref<{
  line: number
  email: string
  kind: string
  password?: string
  totp?: string
} | null>(null)
const manualAuthUrl = ref('')
const manualCallbackUrl = ref('')
const manualBusy = ref(false)
const manualCopied = ref(false)
const manualCopyFailed = ref(false)
const manualRedirectUrl = ref('')
const manualUrlInput = ref<HTMLInputElement | null>(null)
const hostOpens = canOpenExternal()
const manualError = ref('')

const importQueue = computed(() => {
  if (!previewReport.value)
    return []
  return buildImportQueue(pasteText.value, previewReport.value, includeExistingUpdates.value)
})

const importAction = computed(() => resolveImportAction({
  rawText: pasteText.value,
  report: previewReport.value,
  queueLength: importQueue.value.length,
  importing: importing.value,
  includeExistingUpdates: includeExistingUpdates.value,
}))

const failedTasks = computed(() =>
  importQueue.value.filter(task => rowStates.value[task.line]?.status === 'error'),
)
const onlyExistingPending = computed(() =>
  Boolean(previewReport.value && previewReport.value.created === 0 && previewReport.value.updated > 0 && !includeExistingUpdates.value),
)

const hasImportProgress = computed(() => importing.value || Object.keys(rowStates.value).length > 0)
const missingProxy = computed(() => proxyId.value !== null && proxyId.value !== '' && !proxies.value.some(p => p.id === proxyId.value))
const groupOptions = computed(() => groups.value.map(g => ({
  label: g.plugin ? `${g.name}（自动分组，不可选）` : g.enabled ? g.name : `${g.name}（已停用）`,
  value: g.id,
  disabled: g.plugin,
})))

function selectedEgress(): string {
  const id = proxyId.value
  if (id === null)
    throw new Error('请选择直连或一个可用的出站代理')
  if (id && !proxies.value.some(p => p.id === id && p.enabled))
    throw new Error('所选代理不可用，请重新选择出口')
  return id
}

function selectedGroups(): string[] {
  const ids = [...new Set(selectedGroupIds.value)]
  const err = validateSelectedImportGroups(ids, groups.value)
  if (err)
    throw new Error(err)
  return ids
}

let debounceTimer: ReturnType<typeof setTimeout> | null = null
let previewSeq = 0

watch(pasteText, (next) => {
  if (debounceTimer)
    clearTimeout(debounceTimer)
  const trimmed = next.trim()
  if (!trimmed) {
    previewSeq++
    previewReport.value = null
    rowStates.value = {}
    manualTarget.value = null
    importError.value = ''
    importNotice.value = ''
    return
  }
  debounceTimer = setTimeout(() => {
    runPreview(next)
  }, 400)
})

onBeforeUnmount(() => {
  if (debounceTimer)
    clearTimeout(debounceTimer)
})

function proxyLabel(p: ImportProxy): string {
  const name = p.name || p.id
  if (!p.enabled)
    return `${name}（已停用）`
  return name
}

async function loadProxies() {
  loadingProxies.value = true
  proxiesError.value = ''
  try {
    const r = await loginApi.proxies()
    proxies.value = r.proxies
    if (proxyId.value === null) {
      const best = r.proxies.find(p => p.enabled)
      proxyId.value = best?.id ?? ''
    }
  }
  catch (e) {
    proxiesError.value = (e as ApiError).message
  }
  finally {
    loadingProxies.value = false
  }
}

async function loadGroups() {
  loadingGroups.value = true
  groupsError.value = ''
  try {
    groups.value = (await probeApi.cprGroups()).groups
  }
  catch (e) {
    groupsError.value = (e as ApiError).message
  }
  finally {
    loadingGroups.value = false
  }
}

async function runPreview(text: string) {
  const seq = ++previewSeq
  previewing.value = true
  importError.value = ''
  importNotice.value = ''
  rowStates.value = {}
  manualTarget.value = null
  try {
    const r = await loginApi.paste(text, false)
    if (seq === previewSeq) {
      previewReport.value = r
    }
  }
  catch (e) {
    if (seq === previewSeq) {
      importError.value = (e as ApiError).message
    }
  }
  finally {
    if (seq === previewSeq) {
      previewing.value = false
    }
  }
}

function clearPaste() {
  if (importing.value)
    return
  pasteText.value = ''
  includeExistingUpdates.value = false
  previewReport.value = null
  rowStates.value = {}
  manualTarget.value = null
  importError.value = ''
  importNotice.value = ''
}

async function runImportTasks(queue: QueuedImportTask[]) {
  if (!queue.length) {
    importError.value = importAction.value.title ?? '没有可导入的行'
    return
  }
  let egress: string | undefined
  let groupIds: string[] = []
  try {
    if (queue.some(task => task.action === 'create')) {
      egress = selectedEgress()
      groupIds = selectedGroups()
    }
  }
  catch (e) {
    importError.value = (e as Error).message
    return
  }

  importing.value = true
  stopRequested.value = false
  importError.value = ''
  importNotice.value = ''
  importProgress.value = { done: 0, total: queue.length }

  let succeeded = 0
  let failed = 0

  for (const task of queue) {
    if (stopRequested.value)
      break
    rowStates.value[task.line] = { status: 'running' }
    try {
      await executeImportTask(task, undefined, egress, groupIds)
      succeeded += 1
    }
    catch {
      failed += 1
    }
    finally {
      importProgress.value.done += 1
    }
  }

  importing.value = false
  const stoppedText = stopRequested.value ? '（已手动停止）' : ''
  importNotice.value = `导入执行结束${stoppedText}：成功 ${succeeded} 个，失败 ${failed} 个`
  await Promise.all([loadProxies(), loadGroups()])
  emit('accountsChanged')
}

async function handleStartImport() {
  await runImportTasks(importQueue.value)
}

async function handleRetryFailed() {
  if (importing.value || !failedTasks.value.length)
    return
  await runImportTasks(failedTasks.value)
}

async function overwriteAndReloginExisting() {
  if (importing.value)
    return
  includeExistingUpdates.value = true
  await nextTick()
  await handleStartImport()
}

async function executeImportTask(task: QueuedImportTask, choice?: LoginChoice, egress?: string, groupIds?: string[]) {
  try {
    const targetGroups = task.action === 'create' ? (groupIds ?? selectedGroups()) : []
    const wantAutoLogin = autoLoginEnabled.value
    const res = await loginApi.importAccount({
      email: task.email,
      password: task.password,
      ...(task.totp ? { totp: task.totp } : {}),
      kind: task.kind,
      ...(task.action === 'create' ? { proxyId: egress ?? selectedEgress() } : {}),
      ...(task.action === 'create' && targetGroups.length ? { groupIds: targetGroups } : {}),
      ...(wantAutoLogin ? { autoLoginEnabled: true } : {}),
      ...(choice?.kind === 'workspace' ? { workspaceId: choice.id } : {}),
      ...(choice?.kind === 'organization' ? { organizationId: choice.id } : {}),
      replaceExisting: task.action === 'update',
      saveCredentials: true,
    })
    rowStates.value[task.line] = {
      status: 'ok',
      accountId: res.accountId,
      message: formatImportSuccessMessage({
        action: task.action,
        accountId: res.accountId,
        groupCount: res.groupIds?.length,
        autoLoginEnabled: task.action === 'update'
          ? Boolean(wantAutoLogin && res.account?.autoLoginEnabled)
          : res.autoLoginEnabled,
        groupWarning: res.groupWarning,
      }),
    }
  }
  catch (e) {
    const err = e as ApiError
    rowStates.value[task.line] = {
      status: 'error',
      code: err.code,
      message: err.message,
      choices: loginChoices(err.details),
    }
    throw err
  }
}

/** 选了工作区或组织后重试这一行 */
async function retryWithChoice(line: number, choice: LoginChoice) {
  const task = importQueue.value.find(t => t.line === line)
  if (!task || importing.value)
    return
  rowStates.value[line] = { status: 'running' }
  try {
    await executeImportTask(task, choice)
    emit('accountsChanged')
  }
  catch {
    // 行状态里已经记下错误
  }
}

function handleStopImport() {
  stopRequested.value = true
}

async function toggleManualForImport(line: number, email: string, kind: string) {
  if (manualTarget.value?.line === line) {
    manualTarget.value = null
    return
  }
  const task = importQueue.value.find(t => t.line === line)
  manualTarget.value = { line, email, kind, password: task?.password, totp: task?.totp }
  manualAuthUrl.value = ''
  manualCallbackUrl.value = ''
  manualError.value = ''
  manualCopied.value = false
  manualCopyFailed.value = false
  manualRedirectUrl.value = ''
  let proxyId: string
  let groupIds: string[]
  try {
    proxyId = selectedEgress()
    groupIds = selectedGroups()
  }
  catch (e) {
    manualError.value = (e as Error).message
    return
  }
  manualBusy.value = true
  try {
    const r = await loginApi.oauthStart({
      email,
      kind,
      proxyId,
      ...(groupIds.length ? { groupIds } : {}),
      ...(autoLoginEnabled.value ? { autoLoginEnabled: true } : {}),
    })
    manualAuthUrl.value = r.authorizeUrl
    manualRedirectUrl.value = r.redirectUrl
  }
  catch (e) {
    manualError.value = (e as ApiError).message
  }
  finally {
    manualBusy.value = false
  }
}

async function submitManualCallback() {
  if (!manualTarget.value || !manualCallbackUrl.value.trim())
    return
  manualBusy.value = true
  manualError.value = ''
  try {
    const target = manualTarget.value
    const r = await loginApi.oauthComplete({
      email: target.email,
      kind: target.kind,
      callbackUrl: manualCallbackUrl.value.trim(),
      ...(target.password ? { password: target.password } : {}),
      ...(target.totp ? { totp: target.totp } : {}),
      ...(autoLoginEnabled.value ? { autoLoginEnabled: true } : {}),
    })
    rowStates.value[target.line] = {
      status: 'ok',
      accountId: r.accountId,
      message: formatImportSuccessMessage({
        action: 'manual',
        accountId: r.accountId,
        groupCount: r.groupIds?.length,
        autoLoginEnabled: r.autoLoginEnabled,
        groupWarning: r.groupWarning,
      }),
    }
    manualTarget.value = null
    manualAuthUrl.value = ''
    manualCallbackUrl.value = ''
    await Promise.all([loadProxies(), loadGroups()])
    emit('accountsChanged')
  }
  catch (e) {
    manualError.value = (e as ApiError).message
  }
  finally {
    manualBusy.value = false
  }
}

function onManualCallbackPaste() {
  void nextTick(() => {
    if (manualCallbackUrl.value.trim().includes('code=') && !manualBusy.value)
      void submitManualCallback()
  })
}

async function copyManualUrl() {
  if (!manualAuthUrl.value)
    return
  manualCopied.value = await copyText(manualAuthUrl.value)
  manualCopyFailed.value = !manualCopied.value
  if (manualCopyFailed.value)
    selectField(manualUrlInput.value)
}

function openManualUrl() {
  if (!manualAuthUrl.value)
    return
  openExternal(manualAuthUrl.value).catch((e: Error) => {
    manualError.value = e.message
  })
}

onMounted(() => {
  void loadProxies()
  void loadGroups()
})
</script>

<template>
  <div class="detail-page">
    <p v-if="proxiesError" class="banner banner-error" role="alert">
      读不到 CPR 的代理：{{ proxiesError }}
    </p>
    <p v-if="groupsError" class="banner banner-warn" role="status">
      读不到 CPR 的分组：{{ groupsError }}（不影响不分组导入）
    </p>

    <section class="detail-card" aria-label="批量粘贴导入">
      <div class="detail-card-head">
        <div class="card-title-group">
          <span class="muted text-xs leading-relaxed">
            格式：<code>邮箱----密码----2FA</code>，行尾可加 <code>----team</code> 或 <code>----personal</code>（2FA 为空写 <code>邮箱----密码--------team</code>）
          </span>
        </div>
        <div class="card-actions">
          <ZButton
            size="small"
            :disabled="(!pasteText.trim() && !previewReport) || importing"
            @click="clearPaste"
          >
            <Eraser :size="13" aria-hidden="true" /> 清空
          </ZButton>
        </div>
      </div>

      <textarea
        v-model="pasteText"
        rows="6"
        class="cp-textarea font-mono"
        placeholder="user1@example.com----password123----JBSWY3DPEHPK3PXP----personal&#10;user2@example.com----password456--------team&#10;user3@example.com----password789----otpauth://totp/OpenAI:user3@example.com?secret=JBSWY3DPEHPK3PXP----个人"
        aria-label="导入账号文本"
      />

      <div class="flex flex-wrap items-center gap-3 text-xs">
        <label class="inline-flex min-w-0 max-w-full flex-wrap items-center gap-2 text-z-text-secondary">
          <span class="whitespace-nowrap">新账号出口：</span>
          <select v-model="proxyId" class="cp-select w-72 max-w-full" aria-label="新账号出口" :disabled="loadingProxies || importing">
            <option v-if="proxyId === null" :value="null" disabled>{{ loadingProxies ? '正在读取代理…' : '选择直连或代理' }}</option>
            <option value="">直连（不使用代理）</option>
            <option v-if="missingProxy" :value="proxyId" disabled>原代理已移除，请重新选择</option>
            <option v-for="p in proxies" :key="p.id" :value="p.id" :disabled="!p.enabled">
              {{ proxyLabel(p) }}
            </option>
          </select>
        </label>

        <div class="inline-flex min-w-0 max-w-full flex-wrap items-center gap-2 text-z-text-secondary">
          <span class="whitespace-nowrap">新账号分组：</span>
          <ZSelect
            v-model="selectedGroupIds"
            :options="groupOptions"
            multiple
            filterable
            clearable
            :loading="loadingGroups"
            :disabled="importing"
            :placeholder="loadingGroups ? '正在读取分组…' : groupOptions.length ? '可选，选择要加入的分组' : 'CPR 里暂无分组'"
            class="w-72 max-w-full"
            aria-label="新账号分组"
          />
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-3 text-xs">
        <div class="flex flex-wrap items-center gap-4">
          <label class="cp-check-label" title="导入成功并保存密码后，开启 401 / 令牌过期时自动重登一次">
            <input v-model="autoLoginEnabled" type="checkbox" class="cp-check" :disabled="importing">
            <span>开启 401 / 令牌过期时自动重登一次</span>
          </label>

          <label class="cp-check-label">
            <input v-model="includeExistingUpdates" type="checkbox" class="cp-check" :disabled="importing">
            <span>同时对 CPR 中已存在的同邮箱同类型账号重新登录并更新</span>
          </label>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <span v-if="previewing" class="muted">正在解析预览…</span>
          <ZButton
            v-if="!importing && failedTasks.length"
            size="small"
            @click="handleRetryFailed"
          >
            <RotateCcw :size="13" aria-hidden="true" /> 重试失败项 ({{ failedTasks.length }})
          </ZButton>
          <ZButton
            type="primary"
            size="small"
            :loading="importing"
            :disabled="importAction.disabled"
            :title="importAction.title"
            @click="handleStartImport"
          >
            <Play :size="13" aria-hidden="true" /> {{ importAction.label }}
          </ZButton>
          <ZButton
            v-if="importing"
            size="small"
            @click="handleStopImport"
          >
            <Square :size="12" aria-hidden="true" /> 停止导入 ({{ importProgress.done }}/{{ importProgress.total }})
          </ZButton>
        </div>
      </div>

      <p v-if="importError" class="banner banner-error" role="alert">
        {{ importError }}
      </p>
      <p v-if="importNotice" class="banner banner-ok" role="status">
        {{ importNotice }}
      </p>

      <template v-if="previewReport">
        <div class="preview-stats" aria-label="预览统计">
          <span class="preview-stat">
            <span>总行数</span>
            <strong>{{ previewReport.lines }}</strong>
          </span>
          <span class="preview-stat">
            <span class="state-dot ok" aria-hidden="true" />
            <span>待新建</span>
            <strong>{{ previewReport.created }}</strong>
          </span>
          <span class="preview-stat">
            <span class="state-dot work" aria-hidden="true" />
            <span>已在 CPR</span>
            <strong>{{ previewReport.updated }}</strong>
          </span>
          <span v-if="previewReport.skipped" class="preview-stat">
            <span class="state-dot warn" aria-hidden="true" />
            <span>跳过</span>
            <strong>{{ previewReport.skipped }}</strong>
          </span>
          <template v-if="onlyExistingPending">
            <span class="flex-1" />
            <ZButton
              size="small"
              type="primary"
              :disabled="importing"
              @click="overwriteAndReloginExisting"
            >
              <Play :size="13" aria-hidden="true" /> 覆盖并重登这 {{ previewReport.updated }} 个已有账号
            </ZButton>
          </template>
        </div>

        <div v-if="previewReport.items.length" class="card-list" role="list" aria-label="导入预览列表">
          <div
            class="card-head import-preview-head"
            :class="{ 'has-progress': hasImportProgress }"
            aria-hidden="true"
          >
            <span>行号</span>
            <span>邮箱</span>
            <span>类型</span>
            <span>2FA</span>
            <span>状态</span>
            <span v-if="hasImportProgress">导入进度</span>
          </div>

          <template v-for="item in previewReport.items" :key="item.line">
            <div
              role="listitem"
              class="card-row import-preview-row"
              :class="{ 'has-progress': hasImportProgress }"
            >
              <div class="font-mono font-semibold text-z-text-secondary cell-item" data-label="行号">
                #{{ item.line }}
              </div>

              <div class="min-w-0 cell-item" data-label="邮箱">
                <div class="font-semibold truncate text-z-text">{{ item.email || '—' }}</div>
              </div>

              <div class="cell-item" data-label="类型">
                <ZTag size="small" :type="item.kind === 'team' ? 'info' : 'default'">
                  {{ item.kind === 'team' ? 'Team' : '个人' }}
                </ZTag>
              </div>

              <div class="cell-item" data-label="2FA">
                <span class="text-xs" :class="item.hasTotp ? 'text-z-text font-medium' : 'muted'">
                  {{ item.hasTotp ? '含 2FA' : '无 2FA' }}
                </span>
              </div>

              <div class="cell-item" data-label="状态">
                <ZTag
                  size="small"
                  :type="item.action === 'create' ? 'success' : item.action === 'update' ? 'info' : 'warning'"
                >
                  {{ item.action === 'create' ? '待新建' : item.action === 'update' ? '已在 CPR' : '跳过' }}
                </ZTag>
                <div v-if="item.message" class="muted text-xs mt-0.5">
                  {{ item.message }}
                </div>
              </div>

              <div v-if="hasImportProgress" class="flex flex-wrap items-center gap-1.5 cell-item" data-label="导入进度">
                <template v-if="rowStates[item.line]">
                  <ZTag
                    size="small"
                    :type="rowStates[item.line]?.status === 'ok' ? 'success' : rowStates[item.line]?.status === 'error' ? 'danger' : 'default'"
                  >
                    {{
                      rowStates[item.line]?.status === 'running'
                        ? '正在登录导入…'
                        : rowStates[item.line]?.status === 'ok'
                          ? '成功'
                          : '失败'
                    }}
                  </ZTag>
                  <span class="muted text-xs">
                    {{
                      rowStates[item.line]?.status === 'error'
                        ? formatLoginError(rowStates[item.line]?.code, rowStates[item.line]?.message)
                        : rowStates[item.line]?.message
                    }}
                  </span>
                  <ZButton
                    v-if="rowStates[item.line]?.status === 'ok' && rowStates[item.line]?.accountId"
                    size="small"
                    :disabled="importing"
                    @click="emit('openAccount', rowStates[item.line]!.accountId!)"
                  >
                    查看详情
                  </ZButton>
                  <ZButton
                    v-for="c in rowStates[item.line]?.status === 'error' ? rowStates[item.line]?.choices ?? [] : []"
                    :key="c.kind + c.id"
                    size="small"
                    :disabled="importing"
                    :title="`用${c.kind === 'workspace' ? '工作区' : '组织'} ${c.id} 重试这一行`"
                    @click="retryWithChoice(item.line, c)"
                  >
                    {{ c.name || c.id }}
                  </ZButton>
                  <ZButton
                    v-if="rowStates[item.line]?.status === 'error' && needsManualOAuth(rowStates[item.line]?.code)"
                    size="small"
                    @click="toggleManualForImport(item.line, item.email, item.kind)"
                  >
                    <Link2 :size="12" aria-hidden="true" />
                    {{ manualTarget?.line === item.line ? '收起手动登录' : '浏览器手动登录' }}
                  </ZButton>
                </template>
                <span v-else class="muted text-xs">待执行</span>
              </div>
            </div>

            <!-- 触发行原地展开浏览器手动登录 -->
            <div
              v-if="manualTarget?.line === item.line"
              class="sub-panel sub-panel-inset"
              aria-label="浏览器手动登录"
            >
              <div class="detail-card-head">
                <strong class="text-xs text-z-text">
                  浏览器手动登录：{{ manualTarget.email }}（{{ manualTarget.kind === 'team' ? 'Team' : '个人' }}）
                </strong>
                <ZButton size="small" @click="manualTarget = null">
                  收起手动登录
                </ZButton>
              </div>
              <p class="muted note">
                在浏览器中打开下方授权链接并完成验证，跳转后复制 <code>{{ manualRedirectUrl || 'http://127.0.0.1:1455/auth/callback' }}?code=...&amp;state=...</code> 完整地址粘贴到下方将自动提交（浏览器会显示“无法访问此网站”，这是正常的，复制地址栏即可）。
              </p>
              <p v-if="manualError" class="banner banner-error" role="alert">
                {{ manualError }}
              </p>
              <div v-if="manualAuthUrl" class="inline-copy-row">
                <input
                  ref="manualUrlInput"
                  readonly
                  :value="manualAuthUrl"
                  class="cp-input font-mono text-xs"
                  aria-label="OAuth 授权链接"
                  @focus="($event.target as HTMLInputElement).select()"
                >
                <ZButton v-if="hostOpens" type="primary" size="small" @click="openManualUrl">
                  <ExternalLink :size="13" aria-hidden="true" />
                  打开授权链接
                </ZButton>
                <ZButton size="small" @click="copyManualUrl">
                  <Check v-if="manualCopied" :size="13" aria-hidden="true" />
                  <Copy v-else :size="13" aria-hidden="true" />
                  {{ manualCopied ? '已复制' : '复制授权链接' }}
                </ZButton>
              </div>
              <p v-if="manualCopyFailed" class="muted text-xs" role="status">
                浏览器不允许插件页面写剪贴板，链接已选中，按 Ctrl+C（Mac 上 ⌘C）复制
              </p>
              <div class="inline-copy-row">
                <input
                  v-model="manualCallbackUrl"
                  type="text"
                  class="cp-input font-mono text-xs"
                  :placeholder="`粘贴 ${manualRedirectUrl || 'http://127.0.0.1:1455/auth/callback'}?code=...&state=...（粘贴即自动提交）`"
                  aria-label="OAuth 回调链接"
                  @paste="onManualCallbackPaste"
                >
                <ZButton
                  type="primary"
                  size="small"
                  :loading="manualBusy"
                  :disabled="!manualCallbackUrl.trim()"
                  :title="!manualCallbackUrl.trim() ? '请先粘贴浏览器跳转后的回调链接' : undefined"
                  @click="submitManualCallback"
                >
                  提交回调链接
                </ZButton>
              </div>
            </div>
          </template>
        </div>
      </template>
    </section>
  </div>
</template>
