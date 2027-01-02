import {
  writeHeaders,
  type MarketOverride,
  type OverrideProposal,
  type OverrideRecord,
  type OverrideTarget,
  type PublishedValuation,
} from '@convex/api-client'
import { describe, expect, it } from 'vitest'
import type { BookSummary } from './books'
import { bondMoves, bookMoves, changeOf, effectOnceLanded, limitMoves, type HeldResults } from './curveMoves'
import type { LiveCurveGroup } from './curves'
import {
  curveOverrides,
  decisionRequest,
  endNowRequest,
  groupsRebuilt,
  overrideInForce,
  isSameValue,
  isWithoutIdentity,
  openProposal,
  overrideRequest,
  proposedRequest,
  targetLabel,
  trialFinding,
  triedCurve,
  type OverrideTrial,
} from './overrides'

const NOW = Date.parse('2027-01-02T12:00:00Z')
const TEN_YEAR: OverrideTarget = { kind: 'curve_node', curve_id: 'D.OIS', label: '10Y' }

const override = (overrides: Partial<MarketOverride> = {}): MarketOverride => ({
  set_id: 'DESK-CLOSE',
  target: TEN_YEAR,
  value: { value: '0.0390', unit: 'decimal_rate' },
  reason: 'source_error',
  proposed_by: 'trader-1',
  approved_by: 'trader-2',
  effective: { until: '2027-01-02T13:00:00Z' },
  ...overrides,
})

const record = (overrides?: Partial<MarketOverride>) =>
  ({ version: 3, definition: { definition: override(overrides) } }) as unknown as OverrideRecord

const proposal = (overrides?: Partial<MarketOverride>, proposedBy = 'trader-1') =>
  ({
    version: 1,
    definition: { definition: { change: { kind: 'market_override', definition: override(overrides) }, proposed_by: proposedBy } },
  }) as unknown as OverrideProposal

describe('an override', () => {
  it('is in force until it expires on the server’s clock', () => {
    const held = [record()]
    expect(overrideInForce(held, TEN_YEAR, NOW)).toBe(held[0])
    expect(overrideInForce(held, TEN_YEAR, Date.parse('2027-01-02T13:00:00Z'))).toBeUndefined()
    expect(overrideInForce(held, { ...TEN_YEAR, label: '7Y' }, NOW)).toBeUndefined()
  })

  it('is ended by its own value, expiring just after now', () => {
    expect(endNowRequest(record({ note: 'bad tick' }), NOW)).toEqual({
      set_id: 'DESK-CLOSE',
      target: TEN_YEAR,
      value: { value: '0.0390', unit: 'decimal_rate' },
      reason: 'source_error',
      note: 'bad tick',
      expires_at: '2027-01-02T12:00:02.000Z',
    })
  })

  it('is listed for the curves unless it is a bond’s level', () => {
    const level: Partial<MarketOverride> = { target: { kind: 'bond_level', instrument_id: 'BOND-001' } }
    const list = { overrides: [record(), record(level)], proposals: [proposal(level), proposal()] }
    expect(curveOverrides(list)).toEqual({ overrides: [list.overrides[0]], proposals: [list.proposals[1]] })
  })

  it('names what it replaces', () => {
    expect(targetLabel(TEN_YEAR)).toBe('10Y of D.OIS')
    expect(targetLabel({ kind: 'curve_shift', curve_id: 'D.OIS' })).toBe('shift of D.OIS')
  })
})

describe('a proposal', () => {
  it('is tried as it would be set', () => {
    const request = proposedRequest(proposal())
    expect(request.expires_at).toBe('2027-01-02T13:00:00.000Z')
    expect('note' in request).toBe(false)
  })

  it('has a note only where one is typed', () => {
    const { set_id, target, value, reason } = override()
    expect('note' in overrideRequest({ set_id, target, value, reason, note: '' }, NOW)).toBe(false)
    expect(overrideRequest({ set_id, target, value, reason, note: 'bad tick' }, NOW).note).toBe('bad tick')
  })

  it('is approved or withdrawn by its set and target, at its version', () => {
    expect(decisionRequest(proposal(), 'withdraw', 'k')).toEqual({
      path: '/api/v1/market/overrides/withdraw',
      options: {
        method: 'POST',
        body: { set_id: 'DESK-CLOSE', target: TEN_YEAR },
        headers: writeHeaders('k', 1),
      },
    })
  })

  it('stands in the way of a change to its own target alone', () => {
    const open = [proposal()]
    expect(openProposal(open, { ...TEN_YEAR })).toBe(open[0])
    expect(openProposal(open, { ...TEN_YEAR, label: '7Y' })).toBeUndefined()
  })

  it('is of the value tried only where node, value and unit are the same', () => {
    const tried = proposedRequest(proposal())
    expect(isSameValue(tried, { ...tried })).toBe(true)
    expect(isSameValue(tried, { ...tried, value: { value: '0.039', unit: 'decimal_rate' } })).toBe(false)
    expect(isSameValue(tried, { ...tried, target: { ...TEN_YEAR, curve_id: 'D.EUR' } })).toBe(false)
  })

  it('has no identity behind it under local development alone', () => {
    expect(isWithoutIdentity(proposal({}, 'local-development'))).toBe(true)
    expect(isWithoutIdentity(proposal())).toBe(false)
  })
})

/** A group with one curve at one zero rate, or not built, its ten-year node reading version `version` of the override. */
function curveGroup(groupId: string, zeroRate: number | null, version: number | null = null): LiveCurveGroup {
  const node = { label: '10Y', override: version === null ? null : { version, definition: override() }, convexity: null }
  const rates = [{ tenor: 10, zero_rate: zeroRate, forward_rate_3m: zeroRate, discount_factor: 0.7 }]
  return {
    curve_group_id: groupId,
    status: zeroRate === null ? 'failed' : 'built',
    reason: zeroRate === null ? 'cannot be fitted to 10Y' : undefined,
    curves: [{ curve_id: `D.${groupId}`, shift: null, nodes: [node], built: zeroRate === null ? null : { version: 2, rates } }],
  } as unknown as LiveCurveGroup
}

describe('a trial', () => {
  const trial = (...groups: OverrideTrial['groups']): OverrideTrial => ({ broken_group: null, groups })
  const moved = trial({ before: curveGroup('USD', 0.039), after: curveGroup('USD', 0.0401, 0) })

  it('says where the curve shown moves most', () => {
    const { text, isBroken } = trialFinding(moved, triedCurve(moved, 'D.USD'))
    expect(text).toBe('Three-month forward moves most at 10Y: +11.0 bp · Zero rate moves most at 10Y: +11.0 bp')
    expect(isBroken).toBe(false)
  })

  it('says which group it would break, and why', () => {
    const broken = { ...moved, broken_group: { curve_group_id: 'USD', reason: 'cannot be fitted to 10Y' } }
    expect(trialFinding(broken, triedCurve(broken, 'D.USD'))).toEqual({
      text: 'It would leave group USD with no curve, so it is refused: cannot be fitted to 10Y',
      isBroken: true,
    })
  })

  it('says whether it repairs a curve that is not built', () => {
    const repaired = trial({ before: curveGroup('USD', null), after: curveGroup('USD', 0.039, 0) })
    expect(trialFinding(repaired, triedCurve(repaired, 'D.USD')).text).toBe('With it the curve is built again.')
    const still = trial({ before: curveGroup('USD', null), after: curveGroup('USD', null, 0) })
    expect(trialFinding(still, triedCurve(still, 'D.USD'))).toEqual({
      text: 'Group USD is still not built: cannot be fitted to 10Y',
      isBroken: true,
    })
  })

  it('does not read a curve that takes no such value as one it does not move', () => {
    expect(trialFinding(trial(), null).text).toBe('No curve the runtime builds takes it.')
    expect(triedCurve(moved, 'D.EUR')).toBeNull()
    expect(trialFinding(moved, null).text).toBe('It does not move the curve shown.')
  })

  it('names the groups an approval rebuilds, a dependent one among them', () => {
    const both = trial(
      { before: curveGroup('USD', 0.039), after: curveGroup('USD', 0.0401, 0) },
      { before: curveGroup('EUR', 0.02), after: curveGroup('EUR', 0.021) },
    )
    expect([...groupsRebuilt(both, TEN_YEAR)]).toEqual(['USD', 'EUR'])
  })

  it('names none where no build reads the override, or none is built', () => {
    const unread = trial({ before: curveGroup('USD', 0.039), after: curveGroup('USD', 0.039) })
    expect(groupsRebuilt(unread, TEN_YEAR).size).toBe(0)
    const failed = trial({ before: curveGroup('USD', null), after: curveGroup('USD', null, 0) })
    expect(groupsRebuilt(failed, TEN_YEAR).size).toBe(0)
  })
})

interface Priced {
  clean?: string
  version?: number
  seconds?: number
  curveId?: string
}

/** A result on version `version` of a curve; with no version, one that failed for want of its curve. */
function priced({ clean = '100', version, seconds = 0, curveId = 'D.OIS' }: Priced): PublishedValuation {
  const isFailed = version === undefined
  return {
    result: {
      status: isFailed ? 'Failed' : 'Complete',
      results: isFailed ? {} : { clean_price_mid: { value: { value: clean, unit: 'price_per_100' } } },
      provenance: {
        calculated_at: new Date(NOW + seconds * 1000).toISOString(),
        input_versions: isFailed ? [] : [{ kind: 'curve', id: curveId, version }],
      },
    },
    last_good: { result: { results: { clean_price_mid: { value: { value: '99', unit: 'price_per_100' } } } } },
  } as unknown as PublishedValuation
}

function book(seconds: number, marketValue: string | null, limits: BookSummary['limits'] = []): BookSummary {
  const risk = marketValue === null ? { status: 'unknown' } : { status: 'known', value: marketValue }
  return {
    evaluated_at: new Date(NOW + seconds * 1000).toISOString(),
    currency: 'USD',
    risk: { status: 'measured', market_value: risk, dv01: { status: 'known', value: '10' } },
    limit_set_version: 4,
    limits,
  } as unknown as BookSummary
}

const held = (valuations: Record<string, PublishedValuation>, summaries: Record<string, BookSummary> = {}): HeldResults => ({
  at: NOW,
  valuations: new Map(Object.entries(valuations)),
  summaries: new Map(Object.entries(summaries)),
})

const builtGroup = (version: number) =>
  ({
    curve_group_id: 'USD',
    curves: [
      {
        curve_id: 'D.OIS',
        shift: null,
        nodes: [{ label: '10Y', override: version < 2 ? null : { version: 3, definition: override() }, convexity: null }],
        built: { version },
      },
    ],
  }) as unknown as LiveCurveGroup

/** Follow an approval whose build is version 2, each look 50 ms after the last and reading one of `steps` further on. */
async function follow(before: HeldResults, steps: HeldResults[], groups: LiveCurveGroup[][] = [[builtGroup(2)]]) {
  let step = 0
  let groupReads = 0
  const at = <T,>(rows: T[]) => rows[Math.min(step, rows.length - 1)] as T
  const effect = await effectOnceLanded(before, new Set(['USD']), record(), {
    groups: () => {
      groupReads += 1
      return Promise.resolve(at(groups))
    },
    held: () => at(steps),
    pause: () => {
      step += 1
      return Promise.resolve()
    },
    now: () => step * 50,
  })
  return { ...effect, step, groupReads }
}

describe('what follows an approval', () => {
  it('is held once every bond on the curve names the new build', async () => {
    const before = held({ A: priced({ version: 1 }), B: priced({ version: 1 }) })
    const half = held({ A: priced({ clean: '99', version: 2, seconds: 1 }), B: priced({ version: 1 }) })
    const landed = held({ A: priced({ clean: '99', version: 2, seconds: 1 }), B: priced({ clean: '98', version: 2, seconds: 1 }) })
    const effect = await follow(before, [before, half, landed], [[builtGroup(1)], [builtGroup(2)]])
    expect([effect.hasLanded, effect.step]).toEqual([true, 2])
    expect(effect.bonds.moved.map((bond) => bond.instrumentId)).toEqual(['B', 'A'])
  })

  it('reads the curves when a result names a new build, and seldom until one does', async () => {
    const before = held({ A: priced({ version: 1 }) })
    const landed = held({ A: priced({ version: 2, seconds: 1 }) })
    expect((await follow(before, [before, before, before, landed])).groupReads).toBe(1)
    const { groupReads, step } = await follow(before, [before], [[builtGroup(1)]])
    expect([groupReads <= 10, step * 50 >= 5000]).toEqual([true, true])
  })

  it('does not wait for a bond on another curve', async () => {
    const other = priced({ version: 7, curveId: 'D.EUR' })
    const landed = held({ A: priced({ version: 2, seconds: 1 }), E: other })
    expect((await follow(held({ A: priced({ version: 1 }), E: other }), [landed])).step).toBe(0)
  })

  it('waits for a book to be evaluated on the new results', async () => {
    const valuations = { A: priced({ version: 2, seconds: 1 }) }
    const steps = [held(valuations, { IG: book(0, '100') }), held(valuations, { IG: book(2, '99') })]
    const effect = await follow(held({ A: priced({ version: 1 }) }, { IG: book(0, '100') }), steps)
    expect([effect.books.length, effect.booksBehind]).toEqual([1, []])
  })

  it('does not wait on while the feed prices the bonds again', async () => {
    const at = (seconds: number) =>
      held({ A: priced({ version: 2, seconds }) }, { IG: book(seconds - 0.1, '99') })
    const effect = await follow(held({ A: priced({ version: 1 }) }, { IG: book(0, '100') }), [at(1), at(2), at(3), at(4)])
    expect([effect.step, effect.booksBehind]).toEqual([1, []])
  })

  it('names a book not evaluated since, and waits a second for it at most', async () => {
    const steps = [held({ A: priced({ version: 2, seconds: 1 }) }, { EUR: book(0, '100') })]
    const effect = await follow(held({ A: priced({ version: 1 }) }, { EUR: book(0, '100') }), steps)
    expect([effect.hasLanded, effect.booksBehind, effect.step * 50]).toEqual([true, ['EUR'], 1000])
  })

  it('waits for each bond that failed while its curve was not built', async () => {
    const before = held({ A: priced({}), LATER: priced({}) })
    const first = held({ A: priced({ version: 2, seconds: 1 }), LATER: priced({}) })
    const both = held({ A: priced({ version: 2, seconds: 1 }), LATER: priced({ version: 2, seconds: 1 }) })
    const effect = await follow(before, [before, first, both])
    expect([effect.hasLanded, effect.bonds.moved.length]).toEqual([true, 2])
  })

  it('says so when results never move to the new build', async () => {
    const before = held({ A: priced({ version: 1 }) })
    const effect = await follow(before, [before])
    expect([effect.hasLanded, effect.step * 50 <= 6100]).toEqual([false, true])
  })
})

describe('what an approval moved', () => {
  const curves = new Map([['D.OIS', 2]])

  it('is the bonds on the curve whose price or yield moved, the most first', () => {
    const before = held({
      A: priced({ clean: '100', version: 1 }),
      B: priced({ clean: '90', version: 1 }),
      C: priced({ clean: '80', version: 1 }),
      E: priced({ clean: '70', version: 1, curveId: 'D.EUR' }),
    })
    const after = held({
      A: priced({ clean: '100.1', version: 2 }),
      B: priced({ clean: '89', version: 2 }),
      C: priced({ clean: '80', version: 2 }),
      E: priced({ clean: '71', version: 2, curveId: 'D.EUR' }),
    })
    const { moved, unmovedCount } = bondMoves(before, after, curves)
    expect(moved.map((bond) => bond.instrumentId)).toEqual(['B', 'A'])
    expect(unmovedCount).toBe(1)
  })

  it('shows a bond that had failed as priced from nothing, never from its last good value', () => {
    const [bond] = bondMoves(held({ A: priced({}) }), held({ A: priced({ clean: '96.5', version: 2 }) }), curves).moved
    expect(bond?.status).toEqual({ before: 'Failed', after: 'Complete' })
    expect(bond?.cleanPrice).toEqual({ before: null, after: 96.5 })
    expect(bond && changeOf(bond.cleanPrice)).toBeNull()
  })

  it('is each book whose value moved, one that had none first', () => {
    const before = held({}, { IG: book(0, '100'), HY: book(0, null), FLAT: book(0, '5') })
    const after = held({}, { IG: book(1, '90'), HY: book(1, '40'), FLAT: book(1, '5') })
    expect(bookMoves(before, after).map(({ bookId, marketValue }) => [bookId, changeOf(marketValue)])).toEqual([
      ['HY', null],
      ['IG', -10],
    ])
  })

  it('is each limit whose value or status moved, and counts the rest', () => {
    const before = held({}, {
      IG: book(0, '100', [
        { limit_id: 'MV', status: 'within', value: '100' },
        { limit_id: 'DV01', status: 'within', value: '10' },
      ]),
    })
    const after = held({}, {
      IG: book(1, '120', [
        { limit_id: 'MV', status: 'warning', value: '120' },
        { limit_id: 'DV01', status: 'within', value: '10' },
      ]),
    })
    expect(limitMoves(before, after)).toEqual({
      moved: [{ bookId: 'IG', setVersion: 4, limitId: 'MV', value: { before: '100', after: '120' }, status: { before: 'within', after: 'warning' } }],
      unmovedCount: 1,
    })
  })
})
