import type { Account } from '../api.ts'
import type { AccountLoginStatus } from '../login/helpers.ts'
import type { Method } from './api.ts'

export type TriState = 'keep' | 'on' | 'off'

export interface BatchAutoLoginStats {
  total: number
  withPassword: number
  withoutPassword: number
  alreadyEnabled: number
  disabledWithPassword: number
}

export interface BatchAccountStats {
  total: number
  disabled: number
  proxyWarning: number
}

export interface BatchSettingsResult {
  autoLogin?: {
    enabled: boolean
    updated: number
    changed: number
    skippedNoPassword: number
  }
  probe?: {
    updated: number
    method: Method
  }
  account?: {
    updated: number
    proxyLabel?: string
    enabled?: boolean
    addedGroups?: number
    removedGroups?: number
    groupsChanged?: number
  }
}

/** 汇总所选账号的密码保存与自动重登现状；loginInfo 尚未加载时返回 null。 */
export function summarizeAutoLoginSelection(
  accountIds: string[],
  loginInfo: Map<string, AccountLoginStatus> | null,
): BatchAutoLoginStats | null {
  if (loginInfo === null)
    return null

  let withPassword = 0
  let withoutPassword = 0
  let alreadyEnabled = 0
  let disabledWithPassword = 0

  for (const id of accountIds) {
    const info = loginInfo.get(id)
    const hasPassword = Boolean(info?.hasPassword)
    if (hasPassword) {
      withPassword += 1
      if (info?.enabled === false)
        disabledWithPassword += 1
    }
    else {
      withoutPassword += 1
    }
    if (info?.autoLoginEnabled)
      alreadyEnabled += 1
  }

  return {
    total: accountIds.length,
    withPassword,
    withoutPassword,
    alreadyEnabled,
    disabledWithPassword,
  }
}

/** 汇总所选账号当前的停用数量与绑定代理异常数量；accounts 尚未加载时返回 null。 */
export function summarizeAccountSelection(
  accountIds: string[],
  accounts: Map<string, Account> | null | undefined,
): BatchAccountStats | null {
  if (!accounts)
    return null

  let disabled = 0
  let proxyWarning = 0
  for (const id of accountIds) {
    const account = accounts.get(id)
    if (!account)
      continue
    if (!account.enabled)
      disabled += 1
    const p = account.proxy
    if (p?.kind === 'missing' || (p?.kind === 'saved' && p.enabled === false))
      proxyWarning += 1
  }

  return {
    total: accountIds.length,
    disabled,
    proxyWarning,
  }
}

/** 判断统一批量设置弹窗的主提交按钮是否可提交。 */
export function canSubmitBatchSettings(input: {
  accountCount: number
  autoLogin: TriState
  hasProbeChange: boolean
  hasAccountChange?: boolean
  hasGroupConflict?: boolean
  autoLoginStats: BatchAutoLoginStats | null
}): { canSubmit: boolean, disabledReason?: string } {
  if (input.accountCount <= 0)
    return { canSubmit: false }

  if (input.hasGroupConflict) {
    return {
      canSubmit: false,
      disabledReason: '同一个分组不能同时选择加入和移出',
    }
  }

  const hasAccountChange = Boolean(input.hasAccountChange)
  if (input.autoLogin === 'keep' && !input.hasProbeChange && !hasAccountChange)
    return { canSubmit: false }

  if (
    input.autoLogin === 'on'
    && !input.hasProbeChange
    && !hasAccountChange
    && input.autoLoginStats !== null
    && input.autoLoginStats.withPassword === 0
  ) {
    return {
      canSubmit: false,
      disabledReason: '所选账号均未保存密码，无法开启自动重登',
    }
  }

  return { canSubmit: true }
}

/** 生成批量设置完成后的汇总提示文案。 */
export function formatBatchSettingsNotice(result: BatchSettingsResult): string {
  const parts: string[] = []
  const hasOtherChanges = Boolean(result.probe || result.account)
  if (result.autoLogin) {
    const { enabled, updated, skippedNoPassword } = result.autoLogin
    if (enabled) {
      if (updated === 0 && skippedNoPassword > 0) {
        parts.push(
          hasOtherChanges
            ? `自动重登未生效（跳过 ${skippedNoPassword} 个未存密码的账号）`
            : `自动重登未生效：所选 ${skippedNoPassword} 个账号均未保存密码`,
        )
      }
      else if (skippedNoPassword > 0) {
        parts.push(
          hasOtherChanges
            ? `已为 ${updated} 个账号开启自动重登（跳过 ${skippedNoPassword} 个未存密码的账号）`
            : `已为 ${updated} 个账号开启自动重登，跳过 ${skippedNoPassword} 个未存密码的账号`,
        )
      }
      else {
        parts.push(`已为 ${updated} 个账号开启自动重登`)
      }
    }
    else {
      parts.push(`已为 ${updated} 个账号关闭自动重登`)
    }
  }
  if (result.probe) {
    parts.push(`已更新 ${result.probe.updated} 个账号的测票配置`)
  }
  if (result.account) {
    const { updated, proxyLabel, enabled, addedGroups, removedGroups, groupsChanged } = result.account
    if (proxyLabel !== undefined) {
      parts.push(
        proxyLabel === '直连'
          ? `已将 ${updated} 个账号切换为直连`
          : `已将 ${updated} 个账号代理切为「${proxyLabel}」`,
      )
    }
    if (enabled !== undefined) {
      parts.push(enabled ? `已启用 ${updated} 个账号` : `已停用 ${updated} 个账号`)
    }
    if (addedGroups || removedGroups) {
      parts.push(
        (groupsChanged ?? 0) > 0
          ? `已调整 ${groupsChanged} 个账号的分组`
          : '所选账号分组无需变更',
      )
    }
  }
  return parts.join('；')
}
