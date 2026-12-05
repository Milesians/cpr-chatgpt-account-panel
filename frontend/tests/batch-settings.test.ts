import type { AccountLoginStatus } from '../src/login/helpers.ts'
import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  canSubmitBatchSettings,
  formatBatchSettingsNotice,
  summarizeAutoLoginSelection,
} from '../src/probe/batch-settings.ts'

function loginStatus(overrides: Partial<AccountLoginStatus>): AccountLoginStatus {
  return {
    accountId: 'acc-1',
    name: 'acc-1',
    email: 'acc-1@example.com',
    kind: 'personal',
    enabled: true,
    credentialState: 'ready',
    hasPassword: false,
    hasTotp: false,
    identity: { profile: 'chrome', deviceId: 'dev-1' },
    autoLoginEnabled: false,
    ...overrides,
  }
}

test('summarizeAutoLoginSelection distinguishes unloaded map and counts account states', () => {
  assert.equal(summarizeAutoLoginSelection(['a', 'b'], null), null)

  const map = new Map<string, AccountLoginStatus>([
    ['a', loginStatus({ accountId: 'a', hasPassword: true, autoLoginEnabled: true, enabled: true })],
    ['b', loginStatus({ accountId: 'b', hasPassword: true, autoLoginEnabled: false, enabled: false })],
    ['c', loginStatus({ accountId: 'c', hasPassword: false, autoLoginEnabled: false, enabled: true })],
  ])

  assert.deepEqual(summarizeAutoLoginSelection(['a', 'b', 'c', 'missing'], map), {
    total: 4,
    withPassword: 2,
    withoutPassword: 2,
    alreadyEnabled: 1,
    disabledWithPassword: 1,
  })
})

test('canSubmitBatchSettings handles empty selection, no changes, all missing passwords, and mixed changes', () => {
  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 0,
      autoLogin: 'on',
      hasProbeChange: true,
      autoLoginStats: null,
    }),
    { canSubmit: false },
  )

  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 2,
      autoLogin: 'keep',
      hasProbeChange: false,
      autoLoginStats: null,
    }),
    { canSubmit: false },
  )

  // 未加载登录态时不提前硬拦截，交由后端处理
  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 2,
      autoLogin: 'on',
      hasProbeChange: false,
      autoLoginStats: null,
    }),
    { canSubmit: true },
  )

  // 已加载且所选账号均无密码，仅修改自动重登开启时禁止提交
  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 2,
      autoLogin: 'on',
      hasProbeChange: false,
      autoLoginStats: {
        total: 2,
        withPassword: 0,
        withoutPassword: 2,
        alreadyEnabled: 0,
        disabledWithPassword: 0,
      },
    }),
    {
      canSubmit: false,
      disabledReason: '所选账号均未保存密码，无法开启自动重登',
    },
  )

  // 同时有测票修改时仍允许提交
  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 2,
      autoLogin: 'on',
      hasProbeChange: true,
      autoLoginStats: {
        total: 2,
        withPassword: 0,
        withoutPassword: 2,
        alreadyEnabled: 0,
        disabledWithPassword: 0,
      },
    }),
    { canSubmit: true },
  )

  // 批量关闭不依赖密码
  assert.deepEqual(
    canSubmitBatchSettings({
      accountCount: 2,
      autoLogin: 'off',
      hasProbeChange: false,
      autoLoginStats: {
        total: 2,
        withPassword: 0,
        withoutPassword: 2,
        alreadyEnabled: 0,
        disabledWithPassword: 0,
      },
    }),
    { canSubmit: true },
  )
})

test('formatBatchSettingsNotice formats single and combined results accurately', () => {
  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: true, updated: 3, changed: 2, skippedNoPassword: 0 },
    }),
    '已为 3 个账号开启自动重登',
  )

  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: true, updated: 3, changed: 2, skippedNoPassword: 1 },
    }),
    '已为 3 个账号开启自动重登，跳过 1 个未存密码的账号',
  )

  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: true, updated: 0, changed: 0, skippedNoPassword: 2 },
    }),
    '自动重登未生效：所选 2 个账号均未保存密码',
  )

  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: false, updated: 4, changed: 3, skippedNoPassword: 0 },
    }),
    '已为 4 个账号关闭自动重登',
  )

  assert.equal(
    formatBatchSettingsNotice({
      probe: { updated: 4, method: 'turnstate' },
    }),
    '已更新 4 个账号的测票配置',
  )

  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: true, updated: 3, changed: 2, skippedNoPassword: 1 },
      probe: { updated: 4, method: 'turnstate' },
    }),
    '已为 3 个账号开启自动重登（跳过 1 个未存密码的账号）；已更新 4 个账号的测票配置',
  )

  assert.equal(
    formatBatchSettingsNotice({
      autoLogin: { enabled: true, updated: 0, changed: 0, skippedNoPassword: 2 },
      probe: { updated: 2, method: 'turnstate' },
    }),
    '自动重登未生效（跳过 2 个未存密码的账号）；已更新 2 个账号的测票配置',
  )
})
