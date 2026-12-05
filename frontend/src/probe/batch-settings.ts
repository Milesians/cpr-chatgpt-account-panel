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

/** 判断统一批量设置弹窗的主提交按钮是否可提交。 */
export function canSubmitBatchSettings(input: {
  accountCount: number
  autoLogin: TriState
  hasProbeChange: boolean
  autoLoginStats: BatchAutoLoginStats | null
}): { canSubmit: boolean, disabledReason?: string } {
  if (input.accountCount <= 0)
    return { canSubmit: false }

  if (input.autoLogin === 'keep' && !input.hasProbeChange)
    return { canSubmit: false }

  if (
    input.autoLogin === 'on'
    && !input.hasProbeChange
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
  if (result.autoLogin) {
    const { enabled, updated, skippedNoPassword } = result.autoLogin
    if (enabled) {
      if (updated === 0 && skippedNoPassword > 0) {
        parts.push(
          result.probe
            ? `自动重登未生效（跳过 ${skippedNoPassword} 个未存密码的账号）`
            : `自动重登未生效：所选 ${skippedNoPassword} 个账号均未保存密码`,
        )
      }
      else if (skippedNoPassword > 0) {
        parts.push(
          result.probe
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
  return parts.join('；')
}
