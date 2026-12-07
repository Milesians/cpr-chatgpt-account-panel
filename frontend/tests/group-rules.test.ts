import type { RuleMatchAccount } from '../src/probe/group-rules.ts'
import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  accountVerdictLevel,
  analyzeGroupRules,
  moveRule,
  normalizeAccountPlan,
  ruleMatchesAccount,
} from '../src/probe/group-rules.ts'

function acct(overrides: Partial<RuleMatchAccount> = {}): RuleMatchAccount {
  return {
    id: 'acc-1',
    supported: true,
    plan_type: 'plus',
    health: {
      level: 'ok',
      model: 'gpt-6-luna',
      candidate: null,
      streak: 0,
      changed_ms: 1,
      last_run_id: 'run-1',
      notification_pending: 0,
      notification_error: null,
      notifications_dropped: 0,
    },
    ...overrides,
  }
}

test('normalizeAccountPlan and accountVerdictLevel mirror backend rules', () => {
  assert.equal(normalizeAccountPlan(' Team '), 'team')
  assert.equal(normalizeAccountPlan('   '), 'unknown')
  assert.equal(normalizeAccountPlan(null), 'unknown')
  assert.equal(accountVerdictLevel(acct({ health: null })), 'unknown')
  assert.equal(accountVerdictLevel(acct()), 'ok')
})

test('ruleMatchesAccount respects supported flag, levels, and optional plan filters', () => {
  const teamOk = { levels: ['ok' as const], plans: ['team'] }
  const allOk = { levels: ['ok' as const] }
  const emptyRule = { levels: [] }

  assert.equal(ruleMatchesAccount(teamOk, acct({ plan_type: 'Team' })), true)
  assert.equal(ruleMatchesAccount(teamOk, acct({ plan_type: 'plus' })), false)
  assert.equal(ruleMatchesAccount(teamOk, acct({ supported: false, plan_type: 'team' })), false)
  assert.equal(ruleMatchesAccount(allOk, acct({ plan_type: null })), true)
  assert.equal(ruleMatchesAccount(allOk, acct({ health: null })), false)
  assert.equal(ruleMatchesAccount(emptyRule, acct()), false)
})

test('moveRule reorders within bounds without mutating original array', () => {
  const input = ['a', 'b', 'c']
  assert.deepEqual(moveRule(input, 0, -1), ['a', 'b', 'c'])
  assert.deepEqual(moveRule(input, 2, 1), ['a', 'b', 'c'])
  assert.deepEqual(moveRule(input, 0, 1), ['b', 'a', 'c'])
  assert.deepEqual(moveRule(input, 2, -1), ['a', 'c', 'b'])
  assert.deepEqual(input, ['a', 'b', 'c'])
})

test('analyzeGroupRules counts matches and reports weight precedence conflicts', () => {
  const accounts: RuleMatchAccount[] = [
    acct({ id: 'a1', plan_type: 'team' }),
    acct({ id: 'a2', plan_type: 'plus' }),
    acct({
      id: 'a3',
      plan_type: 'plus',
      health: {
        ...acct().health!,
        level: 'suspect',
      },
    }),
    acct({ id: 'a4', supported: false, plan_type: 'team' }),
  ]

  const rules = [
    { name: '正常权重高', color: '#22C55EFF', levels: ['ok' as const], weight: 80 },
    { name: 'Team 正常', color: '#3B82F6FF', levels: ['ok' as const], plans: ['team'], weight: 100 },
    { name: 'Plus 异常', color: '#EAB308FF', levels: ['suspect' as const], plans: ['plus'], weight: 20 },
    { name: '全部同权重无冲突', color: '#6B7280FF', levels: ['ok' as const], weight: 80 },
  ]

  const result = analyzeGroupRules(rules, accounts)
  assert.deepEqual(result.perRule, [
    { matchCount: 2, weightActiveCount: 2, weightOverriddenCount: 0 },
    { matchCount: 1, weightActiveCount: 0, weightOverriddenCount: 1 },
    { matchCount: 1, weightActiveCount: 1, weightOverriddenCount: 0 },
    { matchCount: 2, weightActiveCount: 0, weightOverriddenCount: 0 },
  ])

  assert.equal(result.weightConflicts.length, 2)
  assert.deepEqual(result.weightConflicts[0], {
    winnerIndex: 0,
    winnerName: '正常权重高',
    winnerWeight: 80,
    overriddenIndex: 1,
    overriddenName: 'Team 正常',
    overriddenWeight: 100,
    shadowed: true,
    overlapAccountCount: 1,
  })
  assert.deepEqual(result.weightConflicts[1], {
    winnerIndex: 1,
    winnerName: 'Team 正常',
    winnerWeight: 100,
    overriddenIndex: 3,
    overriddenName: '全部同权重无冲突',
    overriddenWeight: 80,
    shadowed: false,
    overlapAccountCount: 1,
  })
})
