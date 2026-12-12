import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  attention,
  billingTag,
  credentialStateLabel,
  daysLeft,
  formatPlanName,
  formatPlanWithKind,
  graceText,
  graceTooltip,
  groupFilterOption,
  groupSearchText,
  hasGracePeriod,
  hasHighWeeklyQuota,
  hasPaymentAnomaly,
  isTeamPlan,
  isUnchecked,
  isUnqueryable,
  matchesAccountFilter,
  money,
  needsCredentialRelogin,
  normalizeGroupColor,
  paymentIssue,
  paymentTag,
  paymentText,
  proxyDisplay,
  proxyFilterOption,
  proxySearchText,
  rowAccentTone,
  shortDate,
  subscriptionBillingDateText,
  subscriptionDetailText,
  subscriptionStateOf,
  windowName,
} from '../src/format.ts'

test('payment issues, subscription-only records, and grace period text', () => {
  assert.equal(paymentIssue('Past_Due'), 'failed')
  assert.equal(paymentIssue('open'), 'due')
  assert.equal(paymentIssue('paid'), null)
  assert.equal(billingTag('succeeded'), 'success')
  assert.equal(billingTag('failed'), 'danger')
  assert.equal(billingTag('pending'), 'warning')
  assert.equal(billingTag('refunded'), 'default')
  assert.match(paymentText({
    status: 'paid',
    created_at_ms: Date.now() - 86400_000,
    checked_at_ms: Date.now() - 3600_000,
    amount: 2000,
    currency: 'USD',
    plan: 'plus',
  }), /1 小时前查/)

  const subOnly = {
    status: 'past_due',
    subscription_status: 'past_due' as const,
    checked_at_ms: Date.now() - 120_000,
    delinquent_since_ms: Date.UTC(2026, 10, 3),
    grace_ends_at_ms: Date.UTC(2026, 10, 10),
  }
  assert.match(paymentText(subOnly), /^订阅付款逾期 · 2 分钟前查$/)
  assert.equal(paymentTag(subOnly), 'danger')
  assert.equal(hasGracePeriod(subOnly), true)
  assert.match(graceText(Date.UTC(2026, 10, 10), Date.UTC(2026, 10, 6)), /宽限期至 2026\/11\/10 · 剩 4 天/)
  assert.match(graceText(Date.UTC(2026, 10, 6), Date.UTC(2026, 10, 6, 1)), /宽限期至 2026\/11\/06 · 已到期/)
  assert.match(graceTooltip(subOnly), /付款逾期宽限期截止 .*（逾期始于 2026\/11\/03）/)

  const billOnly = {
    status: 'paid',
    created_at_ms: Date.UTC(2026, 9, 25, 8, 0, 0),
    checked_at_ms: Date.UTC(2026, 10, 6, 8, 0, 0),
  }
  assert.equal(subscriptionStateOf(billOnly), undefined)
  assert.equal(subscriptionBillingDateText(billOnly), '账单日 2026/10/25')
  assert.equal(subscriptionDetailText(billOnly), '')

  const activeWithBilling = {
    ...billOnly,
    subscription_status: 'active' as const,
    subscription_expires_at_ms: Date.UTC(2026, 10, 25, 8, 0, 0),
    subscription_will_renew: true,
  }
  assert.equal(subscriptionStateOf(activeWithBilling), 'active')
  assert.equal(subscriptionBillingDateText(activeWithBilling), '账单日 2026/10/25')
  assert.equal(subscriptionDetailText(activeWithBilling), '续费日 2026/11/25')

  const cancelAtEnd = {
    ...activeWithBilling,
    subscription_will_renew: false,
  }
  assert.equal(subscriptionDetailText(cancelAtEnd), '到期日 2026/11/25')
})

test('plan formatting and kind labels', () => {
  assert.equal(formatPlanName('plus'), 'Plus')
  assert.equal(formatPlanName('prolite'), 'ProLite')
  assert.equal(formatPlanName('pro_lite'), 'ProLite')
  assert.equal(formatPlanName('PRO'), 'Pro')
  assert.equal(formatPlanName('team'), 'Team')
  assert.equal(formatPlanName('business'), 'Business')
  assert.equal(formatPlanName('enterprise'), 'Enterprise')
  assert.equal(formatPlanName('edu'), 'Edu')
  assert.equal(formatPlanName('free'), 'Free')
  assert.equal(formatPlanName('free_workspace'), 'Free Workspace')
  assert.equal(formatPlanName('CUSTOM_PLAN'), 'Custom Plan')
  assert.equal(formatPlanName('CustomTier'), 'CustomTier')

  assert.equal(isTeamPlan('team'), true)
  assert.equal(isTeamPlan('business'), true)
  assert.equal(isTeamPlan('plus'), false)

  assert.equal(formatPlanWithKind('team', 'team'), 'Team')
  assert.equal(formatPlanWithKind('business', 'team'), 'Business')
  assert.equal(formatPlanWithKind('plus', 'personal'), 'Plus · 个人')
  assert.equal(formatPlanWithKind('pro', 'personal'), 'Pro · 个人')
  assert.equal(formatPlanWithKind(null, 'personal'), '个人')
})

test('credential_state mapping', () => {
  assert.equal(credentialStateLabel('ready'), '凭据有效')
  assert.equal(credentialStateLabel('expired'), '已过期')
  assert.equal(credentialStateLabel('banned'), '已封禁')
  assert.equal(credentialStateLabel('invalid'), '凭据无效')
  assert.equal(credentialStateLabel('missing'), '缺少凭据')
  assert.equal(credentialStateLabel('unconfigured'), '未配置凭据')
  assert.equal(credentialStateLabel('revoked'), '已吊销')
  assert.equal(credentialStateLabel(''), '状态未知')
  assert.equal(credentialStateLabel('other_state'), '状态异常')
})

test('needsCredentialRelogin check', () => {
  assert.equal(needsCredentialRelogin({ credential_state: 'ready', blocker: null } as any), false)
  assert.equal(needsCredentialRelogin({ credential_state: 'expired', blocker: null } as any), true)
  assert.equal(needsCredentialRelogin({ credential_state: 'ready', blocker: { code: 'token_expired', message: 'x' } } as any), true)
  assert.equal(needsCredentialRelogin({ credential_state: 'ready', blocker: { code: 'account_unavailable', message: 'x' } } as any), false)
})

test('money in the smallest unit', () => {
  assert.match(money(2000, 'USD'), /20\.00/)
  assert.match(money(3000, 'JPY'), /3,000/)
  assert.equal(money(undefined, 'USD'), '—')
})

test('window names follow length, not position', () => {
  assert.equal(windowName(300), '5 小时')
  assert.equal(windowName(10080), '每周')
  assert.equal(windowName(1440), '1 天')
  assert.equal(windowName(0), '额度')
})

test('dates', () => {
  assert.equal(shortDate('2026-11-06'), '11/6')
  assert.equal(daysLeft(Date.now() + 1.5 * 86400000), 2)
  assert.equal(daysLeft(Date.now() - 1000), 0)
})

test('grace period or nearly full week sorts first, then unchecked; work usage is not special', () => {
  const base = { checked_at_ms: 1, days: 7, surfaces: [], windows: [] as [number, number][], problems: [] }
  const acct = (usage: any, payment: any = null) => ({ usage, payment }) as any
  assert.equal(attention(acct(base, { status: 'paid', checked_at_ms: 1, grace_ends_at_ms: 1_900_000_000_000 })), 0)
  assert.equal(attention(acct({ ...base, windows: [[10080, 95]] })), 0)
  assert.equal(attention(acct(null)), 1)
  assert.equal(attention(acct({ ...base, error: { code: 'x', message: 'y' } })), 1)
  assert.equal(attention(acct({ ...base, work: { total: 1, share: 0.1, days_with_use: 1, surfaces: [] } })), 2)
  assert.equal(attention(acct(base)), 2)
})

test('account filter classification and row accent tones', () => {
  const baseUsage = { checked_at_ms: 1, days: 7, surfaces: [], windows: [] as [number, number][], problems: [] }
  const workAcct = {
    id: 'a1',
    usage: { ...baseUsage, work: { total: 12, share: 0.35, days_with_use: 3, surfaces: [] } },
    payment: { status: 'paid', created_at_ms: 1, checked_at_ms: 1 },
  } as any
  const failedAcct = {
    id: 'a2',
    usage: { ...baseUsage, work: { total: 0, share: 0, days_with_use: 0, surfaces: [] } },
    payment: { status: 'past_due', created_at_ms: 1, checked_at_ms: 1 },
  } as any
  const usageErrorAcct = {
    id: 'a_err',
    usage: { ...baseUsage, error: { code: 'oauth_unauthorized', message: '查询失败' } },
    payment: null,
  } as any
  const quota90Acct = {
    id: 'a3',
    quota: { windows: [{ window_seconds: 604800, used_percent: 92 }] },
    usage: null,
    payment: null,
  } as any
  const blockedAcct = {
    id: 'a4',
    blocker: { code: 'token_expired', message: '令牌已过期' },
    usage: null,
    payment: null,
  } as any

  const paidButGraceAcct = {
    id: 'a_grace',
    usage: baseUsage,
    payment: { status: 'paid', created_at_ms: 1, checked_at_ms: 1, subscription_status: 'past_due', grace_ends_at_ms: 1_900_000_000_000 },
  } as any

  assert.equal(matchesAccountFilter(workAcct, 'payment'), false)
  assert.equal(matchesAccountFilter(workAcct, 'grace'), false)
  assert.equal(rowAccentTone(workAcct), 'none')

  assert.equal(hasGracePeriod(paidButGraceAcct), true)
  assert.equal(hasPaymentAnomaly(paidButGraceAcct), true)
  assert.equal(matchesAccountFilter(paidButGraceAcct, 'grace'), true)
  assert.equal(matchesAccountFilter(paidButGraceAcct, 'payment'), true)
  assert.equal(rowAccentTone(paidButGraceAcct), 'bad')

  assert.equal(hasPaymentAnomaly(failedAcct), true)
  assert.equal(matchesAccountFilter(failedAcct, 'payment'), true)
  assert.equal(rowAccentTone(failedAcct), 'bad')

  assert.equal(rowAccentTone(usageErrorAcct), 'bad')

  assert.equal(hasHighWeeklyQuota(quota90Acct), true)
  assert.equal(isUnchecked(quota90Acct), true)
  assert.equal(matchesAccountFilter(quota90Acct, 'quota90'), true)
  assert.equal(matchesAccountFilter(quota90Acct, 'unchecked'), true)
  assert.equal(rowAccentTone(quota90Acct), 'warn')

  assert.equal(isUnqueryable(blockedAcct), true)
  assert.equal(isUnchecked(blockedAcct), false)
  assert.equal(matchesAccountFilter(blockedAcct, 'blocked'), true)
  assert.equal(rowAccentTone(blockedAcct), 'warn')
})

test('proxy display, filter option, and search text', () => {
  assert.equal(proxyDisplay(null), null)
  assert.equal(proxyFilterOption(undefined), null)
  assert.equal(proxySearchText(null), '')

  const direct = { kind: 'direct' as const }
  assert.deepEqual(proxyDisplay(direct), {
    label: '直连',
    sublabel: '',
    tone: 'muted',
    tooltip: '未绑定代理（走默认出口）',
  })
  assert.deepEqual(proxyFilterOption(direct), { value: '__direct__', label: '直连' })
  assert.equal(proxySearchText(direct), '直连')

  const savedEnabled = {
    kind: 'saved' as const,
    id: 'p1',
    name: '美国住宅-LAX',
    endpoint: 'socks5h://198.51.100.12:1080',
    enabled: true,
  }
  assert.deepEqual(proxyDisplay(savedEnabled), {
    label: '美国住宅-LAX',
    sublabel: 'socks5h://198.51.100.12:1080',
    tone: 'normal',
    tooltip: '绑定代理：美国住宅-LAX（socks5h://198.51.100.12:1080）',
  })
  assert.deepEqual(proxyFilterOption(savedEnabled), {
    value: 'saved:p1',
    label: '美国住宅-LAX',
  })
  assert.match(proxySearchText(savedEnabled), /美国住宅-LAX/)
  assert.match(proxySearchText(savedEnabled), /198\.51\.100\.12:1080/)

  const savedDisabled = {
    kind: 'saved' as const,
    id: 'p2',
    name: '日本节点-TYO',
    endpoint: 'http://203.0.113.8:8080',
    enabled: false,
  }
  assert.deepEqual(proxyDisplay(savedDisabled), {
    label: '日本节点-TYO',
    sublabel: '已停用 · 走默认出口',
    tone: 'warn',
    tooltip: '绑定代理「日本节点-TYO」已停用，当前请求走默认出口（http://203.0.113.8:8080）',
  })
  assert.deepEqual(proxyFilterOption(savedDisabled), {
    value: 'saved:p2',
    label: '日本节点-TYO（已停用）',
  })

  const savedDegraded = {
    kind: 'saved' as const,
    id: 'p3',
    endpoint: 'http://10.0.0.1:8080',
  }
  assert.deepEqual(proxyDisplay(savedDegraded), {
    label: 'http://10.0.0.1:8080',
    sublabel: '',
    tone: 'normal',
    tooltip: '绑定代理：http://10.0.0.1:8080',
  })

  const missing = {
    kind: 'missing' as const,
    id: 'p_gone',
    endpoint: 'http://198.51.100.99:8888',
    enabled: false,
  }
  assert.deepEqual(proxyDisplay(missing), {
    label: 'http://198.51.100.99:8888',
    sublabel: '代理已移除',
    tone: 'warn',
    tooltip: '原绑定代理已移除（http://198.51.100.99:8888） · ID: p_gone',
  })
  assert.deepEqual(proxyFilterOption(missing), {
    value: 'missing:p_gone',
    label: 'http://198.51.100.99:8888（已移除）',
  })

  const inline = {
    kind: 'inline' as const,
    endpoint: 'http://192.0.2.44:7890',
  }
  assert.deepEqual(proxyDisplay(inline), {
    label: 'http://192.0.2.44:7890',
    sublabel: '自定义地址',
    tone: 'normal',
    tooltip: '自定义代理地址：http://192.0.2.44:7890',
  })
  assert.deepEqual(proxyFilterOption(inline), {
    value: 'inline:http://192.0.2.44:7890',
    label: 'http://192.0.2.44:7890（自定义）',
  })
})

test('group color validation, filter option, and search text', () => {
  assert.equal(normalizeGroupColor(' #22C55EFF '), '#22C55EFF')
  assert.equal(normalizeGroupColor('#abc'), '#abc')
  assert.equal(normalizeGroupColor('#123456'), '#123456')
  assert.equal(normalizeGroupColor('red'), null)
  assert.equal(normalizeGroupColor('url(javascript:alert(1))'), null)
  assert.equal(normalizeGroupColor(''), null)

  assert.equal(groupSearchText(null), '')
  assert.equal(groupSearchText([
    { id: 'grp_1', name: ' 主力池 ', color: '#22C55EFF', enabled: true },
    { id: 'grp_2', name: '备用组', color: '#3B82F6FF', enabled: false },
  ]), '主力池 备用组')

  assert.deepEqual(groupFilterOption({
    id: ' grp_1 ',
    name: ' 主力池 ',
    enabled: true,
  }), { value: 'group:grp_1', label: '主力池' })
  assert.deepEqual(groupFilterOption({
    id: 'grp_2',
    name: '备用组',
    enabled: false,
  }), { value: 'group:grp_2', label: '备用组（已停用）' })
})
