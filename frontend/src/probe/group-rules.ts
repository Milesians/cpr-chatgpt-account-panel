import type { GroupRule, Level, OverviewAccount } from './api.ts'

export type RuleMatchAccount = Pick<OverviewAccount, 'id' | 'supported' | 'health' | 'plan_type'>

export interface RuleStats {
  matchCount: number
  weightActiveCount: number
  weightOverriddenCount: number
}

export interface WeightConflict {
  winnerIndex: number
  winnerName: string
  winnerWeight: number
  overriddenIndex: number
  overriddenName: string
  overriddenWeight: number
  shadowed: boolean
  overlapAccountCount: number
}

export interface RulesAnalysis {
  perRule: RuleStats[]
  weightConflicts: WeightConflict[]
}

/** 归一化账号类型，和后端 `plan_of` 保持一致 */
export function normalizeAccountPlan(planType: string | null | undefined): string {
  const trimmed = planType?.trim().toLowerCase() ?? ''
  return trimmed || 'unknown'
}

/** 自动分组实际使用的测票当前判定，和后端 `store::group_snapshot` 保持一致 */
export function accountVerdictLevel(account: Pick<OverviewAccount, 'health'>): Level {
  return account.health?.level ?? 'unknown'
}

export function ruleMatchesAccount(
  rule: Pick<GroupRule, 'levels' | 'plans'>,
  account: Pick<OverviewAccount, 'supported' | 'health' | 'plan_type'>,
): boolean {
  if (!account.supported || !rule.levels.length)
    return false
  if (!rule.levels.includes(accountVerdictLevel(account)))
    return false
  const plans = rule.plans ?? []
  if (!plans.length)
    return true
  return plans.includes(normalizeAccountPlan(account.plan_type))
}

export function moveRule<T>(rules: readonly T[], index: number, delta: -1 | 1): T[] {
  const nextIndex = index + delta
  if (index < 0 || index >= rules.length || nextIndex < 0 || nextIndex >= rules.length)
    return [...rules]
  const copy = [...rules]
  const [item] = copy.splice(index, 1)
  copy.splice(nextIndex, 0, item!)
  return copy
}

function plansOverlap(a: readonly string[] | undefined, b: readonly string[] | undefined): boolean {
  const pa = a ?? []
  const pb = b ?? []
  if (!pa.length || !pb.length)
    return true
  return pa.some(p => pb.includes(p))
}

function isSupersetRule(a: Pick<GroupRule, 'levels' | 'plans'>, b: Pick<GroupRule, 'levels' | 'plans'>): boolean {
  if (!b.levels.length)
    return false
  const levelsCovered = b.levels.every(l => a.levels.includes(l))
  if (!levelsCovered)
    return false
  const pa = a.plans ?? []
  const pb = b.plans ?? []
  return !pa.length || (pb.length > 0 && pb.every(p => pa.includes(p)))
}

function displayRuleName(rule: Pick<GroupRule, 'name'>, index: number): string {
  return rule.name.trim() || `规则 #${index + 1}`
}

/** 计算每条规则当前匹配的账号数、实际赢得权重的账号数，以及规则间的权重覆盖冲突 */
export function analyzeGroupRules(
  rules: readonly GroupRule[],
  accounts: readonly RuleMatchAccount[],
): RulesAnalysis {
  const supported = accounts.filter(a => a.supported)
  const perRule: RuleStats[] = rules.map(() => ({
    matchCount: 0,
    weightActiveCount: 0,
    weightOverriddenCount: 0,
  }))
  const matchedMatrix: boolean[][] = rules.map(rule => supported.map(a => ruleMatchesAccount(rule, a)))

  for (let ai = 0; ai < supported.length; ai++) {
    let winnerIdx = -1
    let winnerWeight: number | undefined
    for (let ri = 0; ri < rules.length; ri++) {
      if (!matchedMatrix[ri]![ai])
        continue
      perRule[ri]!.matchCount += 1
      const w = rules[ri]!.weight
      if (w === undefined)
        continue
      if (winnerIdx === -1) {
        winnerIdx = ri
        winnerWeight = w
        perRule[ri]!.weightActiveCount += 1
      }
      else if (winnerWeight !== w) {
        perRule[ri]!.weightOverriddenCount += 1
      }
    }
  }

  const weightConflicts: WeightConflict[] = []
  for (let i = 0; i < rules.length; i++) {
    const a = rules[i]!
    if (a.weight === undefined || !a.levels.length)
      continue
    for (let j = i + 1; j < rules.length; j++) {
      const b = rules[j]!
      if (b.weight === undefined || !b.levels.length || a.weight === b.weight)
        continue
      if (!a.levels.some(l => b.levels.includes(l)) || !plansOverlap(a.plans, b.plans))
        continue
      let overlapAccountCount = 0
      for (let ai = 0; ai < supported.length; ai++) {
        if (matchedMatrix[i]![ai] && matchedMatrix[j]![ai])
          overlapAccountCount += 1
      }
      weightConflicts.push({
        winnerIndex: i,
        winnerName: displayRuleName(a, i),
        winnerWeight: a.weight,
        overriddenIndex: j,
        overriddenName: displayRuleName(b, j),
        overriddenWeight: b.weight,
        shadowed: isSupersetRule(a, b),
        overlapAccountCount,
      })
    }
  }

  return { perRule, weightConflicts }
}
